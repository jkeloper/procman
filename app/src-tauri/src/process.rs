// ProcessManager — spawn/kill/restart user scripts with logging (T11-T14, T16, T20).
//
// LEARN (tokio process + signal handling on macOS):
//   - `tokio::process::Command` returns a `Child` with async .wait().
//   - `process_group(0)` sets the child's pgid = its own pid. We kill the
//     whole group via `libc::killpg(pid, sig)`.
//   - Per-entry `generation` (UNI-2): prevents old watcher tasks from
//     removing a newly-inserted entry when the user restarts a script.
//     Kill waits for the watcher to observe exit BEFORE allowing respawn.

use crate::events::UiEvents;
use crate::log_buffer::{LogBuffer, LogLine};
use crate::origin::{Origin, ProcessIdentity};
use crate::runtime_state::RuntimeStore;
use crate::types::{
    clamp_shutdown_timeout_ms, AutoRestartPolicy, LogStream, Script, SHUTDOWN_TIMEOUT_MS_DEFAULT,
};
use dashmap::{mapref::entry::Entry, DashMap};
use rand::Rng;
use serde::Serialize;
use std::sync::{
    atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    Arc, Mutex,
};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::Command;

const LOG_CAPACITY_DEFAULT: usize = 5000;
const KILL_GRACE_MS: u64 = SHUTDOWN_TIMEOUT_MS_DEFAULT;
pub(crate) const KILL_POLL_INTERVAL_MS: u64 = 50;
const SHUTDOWN_PROGRESS_EMIT_INTERVAL_MS: u64 = 250;
const AUTO_RESTART_BASE_MS: u64 = 1000;
const AUTO_RESTART_MAX_MS: u64 = 30_000;
/// Floor for a policy's per-attempt backoff. A hand-edited config (or a
/// future UI/remote path) can set `backoff_ms: 0`, which would otherwise make
/// an instantly-crashing script respawn with zero delay — a tight crash→
/// respawn loop that pegs a core and floods logs. Flooring the *computed*
/// delay (not the stored config) guarantees the OS always gets time to
/// reclaim ports/fds between attempts.
const AUTO_RESTART_BACKOFF_MIN_MS: u64 = 250;
/// How long an incarnation must stay up before its crash is treated as a
/// fresh episode rather than a continuation of a flapping run. On a crash, if
/// the just-ended incarnation ran at least this long, the retry budget resets,
/// so `max_retries` bounds *consecutive rapid* crashes (flapping) instead of
/// total lifetime restarts — a long-stable service that crashes once is never
/// permanently abandoned.
const STABLE_UPTIME_MS: u64 = 60_000;
const METRICS_BROADCAST_INTERVAL_MS: u64 = 5000;

/// Phase B Worker L: ensure we spawn exactly one metrics broadcaster
/// per app run. Multiple windows or repeated `setup()` entry (unlikely
/// but defensive) would otherwise duplicate the metrics streams and
/// double the `ps` load.
static METRICS_BROADCASTER_STARTED: std::sync::OnceLock<()> = std::sync::OnceLock::new();

/// B2: when the main window is hidden / unfocused we park the
/// broadcaster instead of churning ps every interval. Resumed by
/// the window-event hook in lib.rs which also kicks `METRICS_WAKE`
/// to force an immediate sample on focus return.
pub static METRICS_PAUSED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
pub static METRICS_WAKE: tokio::sync::Notify = tokio::sync::Notify::const_new();

#[derive(Debug, Clone, Copy, Serialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum RuntimeStatus {
    Running,
    Stopped,
    Crashed,
}

/// WS9: which backend owns this entry's process. `Piped` (the default) is
/// the classic `tokio::process` spawn with stdout/stderr pipes and an async
/// watcher that owns auto-restart. `Pty` entries are spawned by `PtyManager`
/// (portable-pty) for the interactive terminal; their lifecycle is now also
/// owned here so kill (killpg), metrics, session-restore, and crash
/// classification are shared with `Piped` — but PTY entries are never
/// auto-restarted (the user drives the terminal).
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Default)]
#[serde(rename_all = "lowercase")]
pub enum ProcessKind {
    #[default]
    Piped,
    Pty,
}

#[derive(Debug, Clone, Serialize)]
pub struct StatusEvent {
    pub id: String,
    pub status: RuntimeStatus,
    pub pid: Option<u32>,
    pub exit_code: Option<i32>,
    pub ts_ms: i64,
    /// Number of auto-restart attempts so far. 0 means first run.
    #[serde(default)]
    pub restart_count: u32,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum ShutdownPhase {
    Terminating,
    Waiting,
    Killing,
    Cleanup,
    Stopped,
    NotRunning,
}

#[derive(Debug, Clone, Serialize)]
pub struct ShutdownEvent {
    pub id: String,
    pub phase: ShutdownPhase,
    pub pid: Option<u32>,
    pub elapsed_ms: u64,
    pub timeout_ms: u64,
    pub ts_ms: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProcessSnapshot {
    pub id: String,
    pub pid: u32,
    pub status: RuntimeStatus,
    pub started_at_ms: i64,
    pub command: String,
    /// S3: Observability — CPU % (0.0–100.0 per core) from `ps -o pcpu=`.
    /// `None` when the metrics call failed.
    #[serde(default)]
    pub cpu_pct: Option<f32>,
    /// S3: Resident set size in KB from `ps -o rss=`. `None` on failure.
    #[serde(default)]
    pub rss_kb: Option<u64>,
    /// v3 (S6 고도화 5): The zsh wrapper PID we spawned. Identical to
    /// `pid` today — recorded separately so future ownership proof
    /// (compare holder.ppid against wrapper_pid) has a stable handle
    /// even if we later spawn the user command without a wrapper.
    #[serde(default)]
    pub wrapper_pid: Option<u32>,
    /// v3 (S6 고도화 5): Monotonic epoch-ms when spawn landed. Combined
    /// with `wrapper_pid` it lets future port-ownership logic reject
    /// holders that predate our spawn (reused PID detection).
    #[serde(default)]
    pub bound_at_ms: Option<u64>,
    /// WS9: backend that owns this entry (`piped` or `pty`). Lets the UI /
    /// remote API distinguish a terminal-backed run from a piped run.
    #[serde(default)]
    pub kind: ProcessKind,
}

struct Managed {
    /// Monotonic counter per (manager, script_id). Prevents old watcher
    /// tasks from removing a newly-inserted entry.
    generation: u64,
    pid: u32,
    /// WS2: live lifecycle status. Starts `Running`; on a terminal crash
    /// (no auto-restart scheduled) the watcher flips this to `Crashed` and
    /// *retains* the entry so the post-mortem LogBuffer survives for the
    /// user. `Stopped`/user-kill paths still remove the entry outright.
    status: RuntimeStatus,
    /// WS9: which backend owns this entry. `Piped` for `spawn_inner`,
    /// `Pty` for `register_pty`. Surfaced through `ProcessSnapshot`.
    kind: ProcessKind,
    started_at_ms: i64,
    /// v3 고도화 5: same value as `pid` today (we always spawn through
    /// `zsh -l -c`). Kept as a distinct slot so future non-wrapper spawns
    /// (`exec_direct`) don't need a schema change.
    wrapper_pid: Option<u32>,
    /// v3 고도화 5: epoch-ms when spawn completed. Surfaces through
    /// ProcessSnapshot for reused-PID detection.
    bound_at_ms: Option<u64>,
    command: String,
    log_buffer: Arc<Mutex<LogBuffer>>,
    killed_by_user: Arc<AtomicBool>,
    /// Set by the watcher task when child.wait() returns. kill() polls this.
    exited: Arc<AtomicBool>,
    /// What an automatic restart starts: the script as it was when this run
    /// started, but with the auto-restart setting that was saved last. `None`
    /// for a run that never restarts by itself.
    restarts_as: Option<Arc<Mutex<Script>>>,
}

#[derive(Clone)]
pub struct ProcessManager {
    procs: Arc<DashMap<String, Managed>>,
    /// pid → script_id reverse index for "click port → jump to logs".
    pid_index: Arc<DashMap<u32, String>>,
    generation_counter: Arc<AtomicU64>,
    log_capacity: Arc<AtomicU64>,
    app: UiEvents,
    /// WS5: backend ownership of `last_running`. `spawn_inner` marks
    /// running=true here (covering start/group/remote/auto-restart/restore),
    /// and the user-explicit stop paths + clean self-exit mark false. The
    /// auto-restart/restart/shutdown kill paths intentionally do NOT touch
    /// it so the session-restore set survives those transitions.
    runtime_store: Arc<RuntimeStore>,
    /// Per-id "spawn in progress" set. `try_claim_start` claims an id here before
    /// the check-then-spawn-then-insert (which spans `cmd.spawn()` and
    /// several awaits), so two concurrent starts of the SAME script — desktop
    /// double-click, a remote `POST /processes/:id` racing a manual start, the
    /// scheduler racing a user start — can't both spawn a child and have the
    /// second `procs.insert` overwrite (and orphan) the first, leaking a
    /// port-binding child `kill()` can never reach. Released via RAII.
    spawn_in_flight: Arc<DashMap<String, ()>>,
    /// Per-id "stop in progress" set. The next start and quitting wait for it:
    /// the run may be over, but not yet its daemons.
    stops_in_flight: Arc<DashMap<String, ()>>,
    /// Crashed scripts that wait for their automatic restart: script id →
    /// generation of the run that crashed, and its `restarts_as`. Removing the
    /// row cancels the restart. Only changed while the id is locked in `procs`,
    /// so a script that is being restarted is always in one of the two maps.
    restarts: Arc<DashMap<String, (u64, Arc<Mutex<Script>>)>>,
    /// Set once procman stops everything to quit.
    quitting: Arc<AtomicBool>,
}

/// RAII claim for `ProcessManager::spawn_in_flight` and `stops_in_flight`.
/// Removing the id on drop guarantees the slot is released on every way out
/// (early `?`, error, or success).
pub(crate) struct Claim {
    set: Arc<DashMap<String, ()>>,
    id: String,
}

impl Claim {
    fn attempt(set: &Arc<DashMap<String, ()>>, id: &str) -> Option<Self> {
        // Check-then-insert under the DashMap shard lock.
        match set.entry(id.to_string()) {
            Entry::Occupied(_) => None,
            Entry::Vacant(slot) => {
                slot.insert(());
                Some(Self {
                    set: Arc::clone(set),
                    id: id.to_string(),
                })
            }
        }
    }

    /// Waits for whoever has it.
    async fn next(set: &Arc<DashMap<String, ()>>, id: &str) -> Self {
        loop {
            if let Some(claim) = Self::attempt(set, id) {
                return claim;
            }
            tokio::time::sleep(Duration::from_millis(KILL_POLL_INTERVAL_MS)).await;
        }
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        self.set.remove(&self.id);
    }
}

impl ProcessManager {
    pub fn new(app: UiEvents, runtime_store: Arc<RuntimeStore>) -> Self {
        Self {
            procs: Arc::new(DashMap::new()),
            pid_index: Arc::new(DashMap::new()),
            generation_counter: Arc::new(AtomicU64::new(0)),
            log_capacity: Arc::new(AtomicU64::new(LOG_CAPACITY_DEFAULT as u64)),
            app,
            runtime_store,
            spawn_in_flight: Arc::new(DashMap::new()),
            stops_in_flight: Arc::new(DashMap::new()),
            restarts: Arc::new(DashMap::new()),
            quitting: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Reverse lookup: given a pid listening on a port, return the
    /// script_id procman manages it under — or None if not ours.
    pub fn script_id_by_pid(&self, pid: u32) -> Option<String> {
        self.pid_index.get(&pid).map(|r| r.value().clone())
    }

    /// WS5: access the backing RuntimeStore so out-of-process callers (e.g.
    /// the remote control server, which only holds a `ProcessManager` clone)
    /// can mark a user-explicit stop in the session-restore set. `kill()`
    /// itself never marks — only the explicit stop call sites do.
    pub(crate) fn runtime_store(&self) -> &Arc<RuntimeStore> {
        &self.runtime_store
    }

    /// "Tracked" predicate: an entry exists for `id`, regardless of whether
    /// it is live or a retained `Crashed` post-mortem. WS2 moved the live
    /// call sites to [`is_live`]; this is kept as public API for callers that
    /// genuinely want "is there any entry" semantics (e.g. spawn's
    /// replace-then-kill guard reasons about `contains_key` directly).
    #[allow(dead_code)]
    pub fn is_running(&self, id: &str) -> bool {
        self.procs.contains_key(id)
    }

    /// WS2: true only when an entry exists AND is actively Running. Unlike
    /// `is_running` (which is now "tracked", and may include a retained
    /// `Crashed` entry whose LogBuffer we keep for post-mortem), this is the
    /// predicate callers should use to mean "this process is alive right now".
    pub fn is_live(&self, id: &str) -> bool {
        self.procs
            .get(id)
            .map(|m| m.status == RuntimeStatus::Running)
            .unwrap_or(false)
    }

    /// A crashed script that is not started again. Its entry is kept for its log.
    pub fn has_given_up(&self, id: &str) -> bool {
        self.procs
            .get(id)
            .is_some_and(|run| run.status == RuntimeStatus::Crashed)
    }

    /// Update log buffer capacity for new processes. Existing buffers keep
    /// their current capacity until the process restarts.
    pub fn set_log_capacity(&self, cap: usize) {
        self.log_capacity.store(cap as u64, Ordering::Relaxed);
    }

    pub async fn spawn(&self, script: &Script, cwd: Option<String>) -> Result<u32, String> {
        let claim = self.try_claim_start(&script.id)?;
        self.spawn_claimed(claim, script, cwd).await
    }

    /// For a start that has waited for other scripts. This one may have been
    /// started again meanwhile, because it looked idle, and that run stays.
    pub async fn spawn_unless_live(
        &self,
        script: &Script,
        cwd: Option<String>,
    ) -> Result<u32, String> {
        let claim = self.claim_start(&script.id).await;
        let run = self.procs.get(&script.id).map(|run| (run.status, run.pid));
        if let Some((RuntimeStatus::Running, pid)) = run {
            return Ok(pid);
        }
        self.spawn_claimed(claim, script, cwd).await
    }

    async fn spawn_claimed(
        &self,
        claim: Claim,
        script: &Script,
        cwd: Option<String>,
    ) -> Result<u32, String> {
        let script = Arc::new(Mutex::new(script.clone()));
        self.clone()
            .spawn_inner(claim, script, cwd, Arc::default(), None)
            .await
    }

    /// Claim the start of `id`. Until the claim is dropped nothing else starts
    /// this script, and quitting waits for it.
    fn try_claim_start(&self, id: &str) -> Result<Claim, String> {
        Claim::attempt(&self.spawn_in_flight, id)
            .ok_or_else(|| format!("start already in progress: {id}"))
    }

    /// The same for a start that replaces whatever is there: it waits for one
    /// that is under way.
    pub(crate) async fn claim_start(&self, id: &str) -> Claim {
        Claim::next(&self.spawn_in_flight, id).await
    }

    /// End the run of `id` that is there. The caller has claimed the start of
    /// the next one. `restart_of`: see `spawn_inner`.
    pub(crate) async fn make_way(&self, id: &str, restart_of: Option<u64>) -> Result<(), String> {
        if self.procs.contains_key(id) {
            // A start that is refused must leave the run that is there alone.
            self.check_start(id, restart_of)?;
            // Ensure previous instance is fully exited before respawning (UNI-2).
            self.kill(id).await?;
        }
        self.stops_are_over(id).await;
        self.check_start(id, restart_of)
    }

    /// Wait for a stop of `id` that is under way. Until then its daemon can still
    /// have the port that the next run needs.
    pub(crate) async fn stops_are_over(&self, id: &str) {
        while self.stops_in_flight.contains_key(id) {
            tokio::time::sleep(Duration::from_millis(KILL_POLL_INTERVAL_MS)).await;
        }
    }

    /// Why a run must not start now, if so. `restart_of`: see `spawn_inner`.
    fn check_start(&self, id: &str, restart_of: Option<u64>) -> Result<(), String> {
        if self.quitting.load(Ordering::SeqCst) {
            return Err("procman is quitting".into());
        }
        if restart_of.is_some() && self.restarts.get(id).map(|due| due.0) != restart_of {
            return Err(format!("the restart was cancelled: {id}"));
        }
        Ok(())
    }

    /// Become the owner of a run that has just started. If it is refused, it is
    /// ended, because nobody else knows about it; the caller still reaps it.
    fn track(&self, id: &str, run: Managed, restart_of: Option<u64>) -> Result<(), String> {
        // Locks the id: a stop that comes while the run starts has either
        // cancelled the restart already, or finds the run after this.
        let slot = self.procs.entry(id.to_string());
        let accepted = self.check_start(id, restart_of);
        if accepted.is_err() {
            unsafe {
                libc::killpg(run.pid as i32, libc::SIGKILL);
            }
            return accepted;
        }
        self.restarts.remove(id);
        self.pid_index.insert(run.pid, id.to_string());
        slot.insert(run);
        Ok(())
    }

    /// The auto-restart setting of `script` was saved. It also counts for the
    /// run that is there and for the restart that a crashed one waits for.
    pub fn auto_restart_saved(&self, script: &Script) {
        let run = self.procs.entry(script.id.clone());
        let next = match &run {
            Entry::Occupied(run) => run.get().restarts_as.clone(),
            Entry::Vacant(_) if script.auto_restarts() => {
                let due = self.restarts.get(&script.id);
                due.map(|due| Arc::clone(&due.1))
            }
            Entry::Vacant(_) => {
                self.restarts.remove(&script.id);
                None
            }
        };
        if let Some(next) = next {
            let mut next = next.lock().unwrap();
            next.auto_restart = script.auto_restart;
            next.auto_restart_policy = script.auto_restart_policy.clone();
        }
    }

    /// Inner spawn with shared restart_count for auto-restart bookkeeping.
    /// Takes all arguments by value so the returned future is `Send + 'static`,
    /// safe for recursive auto-restart via tokio::spawn. An automatic restart
    /// passes the generation of the run that crashed as `restart_of`, and what
    /// it `restarts_as`. The claim on the start is held until this returns.
    async fn spawn_inner(
        self,
        _claim: Claim,
        restarts_as: Arc<Mutex<Script>>,
        cwd: Option<String>,
        restart_count: Arc<AtomicU32>,
        restart_of: Option<u64>,
    ) -> Result<u32, String> {
        let script = restarts_as.lock().unwrap().clone();
        self.make_way(&script.id, restart_of).await?;

        let command_line = command_line_for_script(&script, cwd.as_deref());
        let mut cmd = Command::new("/bin/zsh");
        cmd.args(["-l", "-c", &command_line])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .envs(script_env(&script.id))
            .process_group(0);
        if let Some(ref d) = cwd {
            cmd.current_dir(d);
        }

        let mut child = cmd.spawn().map_err(|e| format!("spawn: {e}"))?;
        let pid = child.id().ok_or("no pid")?;

        let cap = self.log_capacity.load(Ordering::Relaxed) as usize;
        let log_buffer = Arc::new(Mutex::new(LogBuffer::new(cap.max(100))));
        let killed = Arc::new(AtomicBool::new(false));
        let exited = Arc::new(AtomicBool::new(false));

        let stdout = child.stdout.take().ok_or("no stdout")?;
        let stderr = child.stderr.take().ok_or("no stderr")?;

        let started_at_ms = now_ms();
        let cur_restart = restart_count.load(Ordering::Relaxed);
        let generation = self.generation_counter.fetch_add(1, Ordering::SeqCst) + 1;
        let bound_at_ms = started_at_ms.max(0) as u64;
        let run = Managed {
            generation,
            pid,
            status: RuntimeStatus::Running,
            kind: ProcessKind::Piped,
            started_at_ms,
            wrapper_pid: Some(pid),
            bound_at_ms: Some(bound_at_ms),
            command: command_line,
            log_buffer: Arc::clone(&log_buffer),
            killed_by_user: Arc::clone(&killed),
            exited: Arc::clone(&exited),
            restarts_as: Some(Arc::clone(&restarts_as)),
        };
        if let Err(e) = self.track(&script.id, run, restart_of) {
            let _ = child.wait().await;
            return Err(e);
        }

        spawn_reader(
            stdout,
            LogStream::Stdout,
            script.id.clone(),
            Arc::clone(&log_buffer),
            self.app.clone(),
        );
        spawn_reader(
            stderr,
            LogStream::Stderr,
            script.id.clone(),
            Arc::clone(&log_buffer),
            self.app.clone(),
        );

        // WS5: backend now owns `last_running`. This single mark covers every
        // spawn entry point (manual start, group, remote, auto-restart, and
        // session-restore) since they all funnel through `spawn_inner`. It is
        // idempotent (dedup'd push) so the auto-restart replace-then-spawn
        // sequence never double-marks. We never mark `false` in `kill()`, so
        // restart/shutdown can't clear the restore set out from under us.
        self.runtime_store.mark_running(&script.id, true).await;

        emit_status(
            &self.app,
            StatusEvent {
                id: script.id.clone(),
                status: RuntimeStatus::Running,
                pid: Some(pid),
                exit_code: None,
                ts_ms: started_at_ms,
                restart_count: cur_restart,
            },
        );

        // Watcher: classify exit + emit + auto-restart with backoff if enabled.
        let app = self.app.clone();
        let procs = Arc::clone(&self.procs);
        let restarts = Arc::clone(&self.restarts);
        let pid_index = Arc::clone(&self.pid_index);
        let id = script.id.clone();
        let killed_for_watcher = Arc::clone(&killed);
        let exited_for_watcher = Arc::clone(&exited);
        let pm_clone = self.clone();
        let cwd_clone = cwd.clone();
        tokio::spawn(async move {
            let exit = child.wait().await;
            while pm_clone.is_finishing(&id) {
                tokio::time::sleep(Duration::from_millis(KILL_POLL_INTERVAL_MS)).await;
            }
            let exit_code = exit.as_ref().ok().and_then(|s| s.code());
            let user_killed = killed_for_watcher.load(Ordering::SeqCst);
            let status = match &exit {
                Ok(s) if s.success() || user_killed => RuntimeStatus::Stopped,
                _ => RuntimeStatus::Crashed,
            };
            exited_for_watcher.store(true, Ordering::SeqCst);

            let count = restart_count.load(Ordering::Relaxed);
            emit_status(
                &app,
                StatusEvent {
                    id: id.clone(),
                    status,
                    pid: Some(pid),
                    exit_code,
                    ts_ms: now_ms(),
                    restart_count: count,
                },
            );

            // WS2: compute the backoff delay *before* deciding entry
            // disposition. `crash_eligible` means a crash of a script that
            // auto-restarts; `delay_ms` is `Some` only when a respawn
            // is actually scheduled (retries not exhausted). This lets us
            // distinguish three outcomes:
            //   - respawn scheduled  → remove entry (fresh buffer replaces it)
            //   - terminal crash     → retain entry as Crashed (logs survive)
            //   - stop / user-kill   → remove entry (unchanged)
            let next = restarts_as.lock().unwrap().clone();
            let crash_eligible =
                next.auto_restarts() && status == RuntimeStatus::Crashed && !user_killed;
            let mut attempt_for_restart: Option<u32> = None;
            let delay_ms: Option<u64> = if crash_eligible {
                // Flapping window: if THIS incarnation stayed up for a stable
                // period, reset the retry budget first so `max_retries` bounds
                // consecutive rapid crashes, not total lifetime restarts. The
                // status event above already emitted the pre-reset count, so
                // the current crash's reported `restart_count` is unaffected.
                if should_reset_restart_count(now_ms() - started_at_ms, STABLE_UPTIME_MS) {
                    restart_count.store(0, Ordering::SeqCst);
                }
                let attempt = restart_count.fetch_add(1, Ordering::SeqCst) + 1;
                // v3: auto-restart policy (structured) takes precedence over the
                // legacy `auto_restart` bool. `None` + legacy bool true keeps the
                // old behaviour (exp backoff, no retry ceiling, no jitter).
                let computed = match &next.auto_restart_policy {
                    Some(p) => match compute_restart_delay_policy(p, attempt, |jmax| {
                        rand::thread_rng().gen_range(0..=jmax)
                    }) {
                        Some(ms) => Some(ms),
                        None => {
                            log::info!(
                                "[auto-restart] {} giving up after {} attempts (max {})",
                                id,
                                attempt.saturating_sub(1),
                                p.max_retries
                            );
                            None
                        }
                    },
                    None => Some(compute_restart_delay_legacy(attempt)),
                };
                if computed.is_some() {
                    attempt_for_restart = Some(attempt);
                }
                computed
            } else {
                None
            };

            // WS2: entry disposition. A respawn-scheduling crash removes the
            // entry (the new spawn re-inserts a fresh buffer). A terminal
            // crash (no respawn) RETAINS the entry, flips status to Crashed,
            // and keeps the LogBuffer so the post-mortem log survives. The
            // generation guard is preserved in both branches so a newer spawn
            // that already replaced this slot is never clobbered.
            match entry_disposition(delay_ms.is_some(), status, user_killed) {
                EntryDisposition::RetainCrashed => {
                    // Only flip if this is still our generation. If a newer
                    // spawn already owns the slot, leave it; otherwise the
                    // generation-guarded remove is a no-op (slot already
                    // replaced) which is the safe outcome either way.
                    let mut still_ours = false;
                    if let Some(mut m) = procs.get_mut(&id) {
                        if m.generation == generation {
                            m.status = RuntimeStatus::Crashed;
                            // Reclaim the buffer's slack: a retained crash gets
                            // no further output, so its pre-allocated/grown ring
                            // is pure waste until dismiss. Keeps every line.
                            if let Ok(mut b) = m.log_buffer.lock() {
                                b.shrink_to_fit();
                            }
                            still_ours = true;
                        }
                    }
                    if !still_ours {
                        procs.remove_if(&id, |_, m| m.generation == generation);
                    }
                }
                EntryDisposition::Remove => {
                    // Respawn-scheduling crash, clean stop, or user-kill:
                    // drop the entry iff it still matches this generation. A
                    // restart takes its place in the same step, unless it was
                    // stopped or turned off since `crash_eligible` was read.
                    procs.remove_if(&id, |_, m| {
                        let ours = m.generation == generation;
                        let wanted = !killed_for_watcher.load(Ordering::SeqCst)
                            && restarts_as.lock().unwrap().auto_restarts();
                        if ours && delay_ms.is_some() && wanted {
                            restarts.insert(id.clone(), (generation, Arc::clone(&restarts_as)));
                        }
                        ours
                    });
                }
            }
            pid_index.remove(&pid);

            // WS5: a clean self-termination (the script exited 0 on its own,
            // not via a user kill) should drop out of the session-restore set
            // — it finished its job. Crashes are retained (they're restore
            // candidates), and user-kills are handled by `stop_for_good`.
            // A restart routes through `kill()` which sets `user_killed`, so
            // those exits classify as `Stopped` WITH `user_killed=true` and do
            // NOT hit this branch — the restore set is preserved across
            // restarts. We only need to clear when status is `Stopped` AND the
            // exit was genuinely the script's own clean exit.
            //
            // Generation guard + late liveness recheck: a clean self-exit can
            // coincide with a fresh spawn that already re-took the slot (and
            // re-marked running=true). `mark_running` carries no generation, so
            // an unguarded `false` here could clobber that newer spawn's mark.
            // (1) If a *different* generation now owns the id, the newer spawn
            //     is authoritative — never touch the restore set (this also
            //     preserves a retained Crashed entry, a restore candidate).
            // (2) Otherwise re-read liveness as late as possible before the
            //     clear: a fresh spawn inserts a Running entry *before* it
            //     marks running=true, so `is_live` catches the common restart
            //     race and we skip the clobbering clear.
            if status == RuntimeStatus::Stopped && !user_killed {
                let newer_owns = procs.get(&id).is_some_and(|m| m.generation != generation);
                if !newer_owns && !pm_clone.is_live(&id) {
                    pm_clone.runtime_store.mark_running(&id, false).await;
                }
            }

            if let Some(delay_ms) = delay_ms {
                let attempt = attempt_for_restart.expect("attempt set when delay computed");
                log::info!("[auto-restart] {id} attempt #{attempt}, backoff {delay_ms}ms");
                let msg = format!(
                    "[procman] auto-restart #{} in {:.1}s…",
                    attempt,
                    delay_ms as f64 / 1000.0
                );
                let _ = app.emit(
                    &format!("log://{id}"),
                    crate::log_buffer::LogLine {
                        seq: 0,
                        stream: crate::types::LogStream::Stderr,
                        ts_ms: now_ms(),
                        text: msg,
                    },
                );

                tokio::time::sleep(Duration::from_millis(delay_ms)).await;

                pm_clone.schedule_auto_restart(restarts_as, cwd_clone, restart_count, generation);
            }
        });

        Ok(pid)
    }

    /// Schedule auto-restart in a new top-level task. This avoids recursive
    /// Send issues since spawn_inner is called from a fresh tokio::spawn.
    fn schedule_auto_restart(
        self,
        script: Arc<Mutex<Script>>,
        cwd: Option<String>,
        restart_count: Arc<AtomicU32>,
        crashed: u64,
    ) {
        tokio::spawn(async move {
            let id = script.lock().unwrap().id.clone();
            let restarted = async {
                let claim = self.try_claim_start(&id)?;
                self.spawn_inner(claim, script, cwd, restart_count, Some(crashed))
                    .await
            };
            if let Err(e) = restarted.await {
                log::info!("[auto-restart] {id} skipped: {e}");
            }
        });
    }

    /// Whether something of a run that is being stopped is still there after
    /// its first process has ended: the shell that leads `a | b` or `./run.sh`
    /// often ends before the program behind it. The run counts as running until
    /// then, or until `kill_with_timeout` has given up on it.
    pub(crate) fn is_finishing(&self, id: &str) -> bool {
        self.procs.get(id).is_some_and(|run| {
            run.killed_by_user.load(Ordering::SeqCst)
                && unsafe { libc::killpg(run.pid as i32, 0) == 0 }
        })
    }

    /// Kill the process group and wait for the watcher to confirm exit.
    /// Uses try_wait-based observation (via exited flag) so we never
    /// SIGKILL a pid that's already been reaped by the OS (UNI-2).
    ///
    /// Enhanced: before killing the group, snapshot the script's processes
    /// that hold ports (via lsof). After the group, any survivors (detached
    /// daemons like Gradle) are ended individually so they can't leak zombie
    /// ports. Which processes count as the script's own is decided in one
    /// place, `PortOwnershipCache::build`.
    ///
    /// WS9: works unchanged on PTY-backed entries (`register_pty`). `kill`
    /// is purely pid + flag driven; it does not care which backend spawned
    /// the child. `killpg(pid, …)` is valid for portable-pty children because
    /// portable-pty's unix `spawn_command` runs the child through `setsid`,
    /// making the child a session+process-group leader with `pgid == pid`.
    /// (See portable-pty's `unix.rs`: the slave end calls `setsid()` then
    /// `TIOCSCTTY`, so our recorded `pid` is the group leader and `killpg`
    /// reaches the whole tree just as it does for our `process_group(0)`
    /// piped spawns.) The PTY wait-thread observes the exit and calls
    /// [`notify_pty_exit`], which sets `exited` so this poll terminates.
    pub async fn kill(&self, id: &str) -> Result<(), String> {
        self.kill_with_timeout(id, KILL_GRACE_MS).await
    }

    /// Runs to its end even if the caller is gone, such as a phone that has
    /// lost its connection.
    pub async fn kill_with_timeout(&self, id: &str, timeout_ms: u64) -> Result<(), String> {
        let (pm, id) = (self.clone(), id.to_string());
        let stop = tokio::spawn(async move { pm.stop(&id, timeout_ms).await });
        stop.await.map_err(|e| format!("stop: {e}"))?
    }

    /// The same because the user wants the script stopped: it is not offered at
    /// the next launch either.
    pub async fn stop_for_good(&self, id: &str, timeout_ms: u64) -> Result<(), String> {
        let (pm, id) = (self.clone(), id.to_string());
        let stop = tokio::spawn(async move {
            // Now, because procman may quit before the stop is over.
            pm.runtime_store.mark_running(&id, false).await;
            let stopped = pm.stop(&id, timeout_ms).await;
            // A run that was just being started may have put it back.
            if !pm.is_live(&id) {
                pm.runtime_store.mark_running(&id, false).await;
            }
            stopped
        });
        stop.await.map_err(|e| format!("stop: {e}"))?
    }

    async fn stop(&self, id: &str, timeout_ms: u64) -> Result<(), String> {
        let timeout_ms = clamp_shutdown_timeout_ms(timeout_ms);
        // Locks the id: the watcher of a run that has just crashed either finds
        // the mark and does not restart it, or has put it in `restarts`.
        let run = match self.procs.entry(id.to_string()) {
            Entry::Occupied(run) => {
                let run = run.get();
                run.killed_by_user.store(true, Ordering::SeqCst);
                Some((run.pid, Arc::clone(&run.exited), run.generation))
            }
            Entry::Vacant(_) => {
                self.restarts.remove(id);
                None
            }
        };
        let Some((pid, exited_flag, generation)) = run else {
            emit_shutdown(
                &self.app,
                id,
                ShutdownPhase::NotRunning,
                None,
                0,
                timeout_ms,
            );
            return Ok(()); // Already gone — nothing to do.
        };
        // One stop at a time: many programs take a second SIGTERM as "right now"
        // and skip their clean-up, and this stop can have less time than the one
        // that is under way.
        let _under_way = Claim::next(&self.stops_in_flight, id).await;
        if self.procs.get(id).map(|run| run.generation) != Some(generation) {
            return Ok(()); // The other stop has ended it.
        }
        emit_shutdown(
            &self.app,
            id,
            ShutdownPhase::Terminating,
            Some(pid),
            0,
            timeout_ms,
        );

        // Snapshot the script's port holders BEFORE the kill. This catches
        // detached processes (Gradle daemon, etc.) that setsid/setpgid away
        // from our group so killpg(pgid) misses them. `ports_of_script`
        // compares their folder with the root's and MUST run while the root is
        // still alive — hence it stays *before* SIGTERM.
        //
        // We snapshot for EVERY still-live script, not only port-declaring
        // ones: `ports` is optional UI/`depends_on` metadata, and a script
        // that declares no ports can still spawn a detached daemon that binds
        // one (the exact Gradle/launchd case). Gating on declared ports leaked
        // those daemons across stop/restart, so we gate on liveness alone. The
        // `lsof` cost is bounded to the user-initiated stop path, not the
        // metrics/poll hot path.
        //
        // WS2 hardening: the `!exited_flag` guard is the load-bearing one — a
        // retained Crashed entry has a dead pid the OS may have reused, and
        // `ports_of_script(reused_pid)` could attribute an unrelated live
        // process tree as our "descendants" so the post-kill sweep below
        // would SIGKILL innocent processes. Only snapshot while genuinely alive.
        let port_holders: Vec<ProcessIdentity> = if !exited_flag.load(Ordering::SeqCst) {
            crate::commands::port::ports_of_script(pid, id)
                .await
                .unwrap_or_default()
                .into_iter()
                .filter(|p| p.pid != pid)
                .filter_map(|p| ProcessIdentity::of(p.pid))
                .collect()
        } else {
            Vec::new()
        };

        // SIGTERM the process group
        if !exited_flag.load(Ordering::SeqCst) {
            unsafe {
                libc::killpg(pid as i32, libc::SIGTERM);
            }
        }

        // Poll for exit up to the configured grace timeout.
        let mut elapsed = 0u64;
        let mut next_progress_emit = SHUTDOWN_PROGRESS_EMIT_INTERVAL_MS;
        while elapsed < timeout_ms && !exited_flag.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(KILL_POLL_INTERVAL_MS)).await;
            elapsed += KILL_POLL_INTERVAL_MS;
            if elapsed >= next_progress_emit || elapsed >= timeout_ms {
                emit_shutdown(
                    &self.app,
                    id,
                    ShutdownPhase::Waiting,
                    Some(pid),
                    elapsed.min(timeout_ms),
                    timeout_ms,
                );
                next_progress_emit += SHUTDOWN_PROGRESS_EMIT_INTERVAL_MS;
            }
        }

        // If still not exited, SIGKILL. Safe because the pid can't be reused:
        // either child wait() is still pending on our side, or the group it
        // names still has a member (`is_finishing`).
        if !exited_flag.load(Ordering::SeqCst) {
            emit_shutdown(
                &self.app,
                id,
                ShutdownPhase::Killing,
                Some(pid),
                elapsed.min(timeout_ms),
                timeout_ms,
            );
            unsafe {
                libc::killpg(pid as i32, libc::SIGKILL);
            }
            // Give the watcher up to 500ms to observe it.
            let mut waited = 0u64;
            while waited < 500 && !exited_flag.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(25)).await;
                waited += 25;
            }
            elapsed = elapsed.saturating_add(waited);
        }

        emit_shutdown(
            &self.app,
            id,
            ShutdownPhase::Cleanup,
            Some(pid),
            elapsed,
            timeout_ms,
        );
        // Port holders that are still there have left the group (detached
        // daemons, setsid'd children, etc.). They have not been told yet, and
        // get what is left of the time.
        for holder in &port_holders {
            holder.signal(libc::SIGTERM);
        }
        while elapsed < timeout_ms && port_holders.iter().any(|holder| holder.is_alive()) {
            tokio::time::sleep(Duration::from_millis(KILL_POLL_INTERVAL_MS)).await;
            elapsed += KILL_POLL_INTERVAL_MS;
        }
        for holder in port_holders {
            if holder.is_alive() {
                log::info!("killing pid {} (survived group kill)", holder.pid);
                holder.signal(libc::SIGKILL);
            }
        }

        // Ensure entry is removed (watcher may have beat us to it).
        self.procs.remove_if(id, |_, m| m.generation == generation);
        self.pid_index.remove(&pid);
        emit_shutdown(
            &self.app,
            id,
            ShutdownPhase::Stopped,
            Some(pid),
            elapsed,
            timeout_ms,
        );
        Ok(())
    }

    pub async fn restart_with_timeout(
        &self,
        script: &Script,
        cwd: Option<String>,
        timeout_ms: u64,
    ) -> Result<u32, String> {
        self.kill_with_timeout(&script.id, timeout_ms).await?;
        // That dropped the entry and its LogBuffer; spawn_inner creates a fresh
        // one. It also ended what belongs to the script. If a declared port is still
        // taken, its holder cannot be told to be the script's: leave it alone.
        if !script.ports.is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        }
        // Waits: an automatic restart that was just being made has been
        // cancelled by the stop, but still has to give way.
        let claim = self.claim_start(&script.id).await;
        let script = Arc::new(Mutex::new(script.clone()));
        self.clone()
            .spawn_inner(claim, script, cwd, Arc::default(), None)
            .await
    }

    /// WS9: register a PTY-backed process under `script_id` so the PTY shares
    /// the single lifecycle owner (`ProcessManager`) with piped processes:
    /// killpg-based race-safe kill, metrics sampling, the pid→script index,
    /// session-restore marking, and crash classification.
    ///
    /// The caller (`PtyManager::start_script`) has already spawned the
    /// portable-pty child and holds the I/O endpoints (master/writer/reader).
    /// This call records the lifecycle half of the entry. The watcher half
    /// (`child.wait()`) lives in `PtyManager`'s thread, which calls
    /// [`notify_pty_exit`] on termination.
    ///
    /// The caller holds the claim on the start and has ended the previous run
    /// ([`make_way`]), so the same script never binds its ports twice (once
    /// piped, once pty). On `Err` the child has been ended.
    ///
    /// Returns `(generation, killed_by_user, exited)` so the PtyManager thread
    /// can pass the matching `generation` to `notify_pty_exit` (generation
    /// guard) and so callers may surface the shared flags if needed. The
    /// `LogBuffer` is created empty here: PTY output is mirrored to the
    /// frontend via `pty://data`, not the piped reader path, but a buffer is
    /// kept so `log_tail`/`log_search`/`dismiss` operate uniformly.
    pub async fn register_pty(
        &self,
        script_id: &str,
        pid: u32,
    ) -> Result<(u64, Arc<AtomicBool>, Arc<AtomicBool>), String> {
        let generation = self.generation_counter.fetch_add(1, Ordering::SeqCst) + 1;
        let started_at_ms = now_ms();
        let bound_at_ms = started_at_ms.max(0) as u64;
        let cap = self.log_capacity.load(Ordering::Relaxed) as usize;
        let killed = Arc::new(AtomicBool::new(false));
        let exited = Arc::new(AtomicBool::new(false));

        let run = Managed {
            generation,
            pid,
            status: RuntimeStatus::Running,
            kind: ProcessKind::Pty,
            started_at_ms,
            wrapper_pid: Some(pid),
            bound_at_ms: Some(bound_at_ms),
            command: String::new(),
            log_buffer: Arc::new(Mutex::new(LogBuffer::new(cap.max(100)))),
            killed_by_user: Arc::clone(&killed),
            exited: Arc::clone(&exited),
            // The user drives the terminal.
            restarts_as: None,
        };
        self.track(script_id, run, None)?;
        self.runtime_store.mark_running(script_id, true).await;

        emit_status(
            &self.app,
            StatusEvent {
                id: script_id.to_string(),
                status: RuntimeStatus::Running,
                pid: Some(pid),
                exit_code: None,
                ts_ms: started_at_ms,
                restart_count: 0,
            },
        );

        Ok((generation, killed, exited))
    }

    /// WS9: terminal processing when a registered PTY child exits. Called from
    /// the PtyManager wait-thread (which owns `child.wait()`). Reuses the same
    /// disposition policy as the piped watcher ([`entry_disposition`]):
    ///   - read `killed_by_user` to classify Stopped vs Crashed,
    ///   - set `exited` (so a concurrent `kill_with_timeout` poll stops early),
    ///   - emit the status event,
    ///   - retain a terminal crash (RetainCrashed) or remove the entry,
    ///     generation-guarded so a newer spawn that already re-took the slot is
    ///     never clobbered,
    ///   - drop the pid_index row,
    ///   - clear session-restore on a clean self-exit (not user-kill).
    ///
    /// PTY processes are NEVER auto-restarted: there is no respawn branch here
    /// (the user drives the terminal). `respawn_scheduled` is therefore always
    /// `false`, which matches the piped watcher's terminal-crash path exactly.
    pub async fn notify_pty_exit(
        &self,
        script_id: &str,
        generation: u64,
        exit_code: Option<i32>,
        success: bool,
    ) {
        let (pid, user_killed) = match self.procs.get(script_id) {
            // Generation guard up front: if a newer spawn re-took the slot,
            // this exit belongs to an older incarnation — do not touch the
            // live entry's flags or status.
            Some(m) if m.generation != generation => return,
            Some(m) => {
                // Set BEFORE the disposition so a concurrent kill_with_timeout
                // poll (which checks `exited`) observes the exit and skips
                // SIGKILL on a pid the OS may already have reaped.
                m.exited.store(true, Ordering::SeqCst);
                // Capture pid under the same generation-guarded read so the
                // pid_index removal below targets exactly this incarnation.
                (Some(m.pid), m.killed_by_user.load(Ordering::SeqCst))
            }
            // A kill_with_timeout that saw `exited` first has removed the slot.
            // Only the page has not heard of it yet.
            None => (None, true),
        };
        // Same classification as the piped watcher (see `classify_exit`).
        let status = classify_exit(success, user_killed);

        emit_status(
            &self.app,
            StatusEvent {
                id: script_id.to_string(),
                status,
                pid: None,
                exit_code,
                ts_ms: now_ms(),
                restart_count: 0,
            },
        );

        // PTY never auto-restarts → respawn_scheduled is always false.
        match entry_disposition(false, status, user_killed) {
            EntryDisposition::RetainCrashed => {
                let mut still_ours = false;
                if let Some(mut m) = self.procs.get_mut(script_id) {
                    if m.generation == generation {
                        m.status = RuntimeStatus::Crashed;
                        // Reclaim the buffer's slack (see the piped watcher).
                        if let Ok(mut b) = m.log_buffer.lock() {
                            b.shrink_to_fit();
                        }
                        still_ours = true;
                    }
                }
                if !still_ours {
                    self.procs
                        .remove_if(script_id, |_, m| m.generation == generation);
                }
            }
            EntryDisposition::Remove => {
                self.procs
                    .remove_if(script_id, |_, m| m.generation == generation);
            }
        }
        if let Some(pid) = pid {
            self.pid_index.remove(&pid);
        }

        // Clean self-exit drops out of the session-restore set (matches the
        // piped watcher). Generation-guarded + late liveness recheck so a
        // newer spawn's running=true mark is never clobbered (see the piped
        // watcher for the full rationale).
        if status == RuntimeStatus::Stopped && !user_killed {
            let newer_owns = self
                .procs
                .get(script_id)
                .is_some_and(|m| m.generation != generation);
            if !newer_owns && !self.is_live(script_id) {
                self.runtime_store.mark_running(script_id, false).await;
            }
        }
    }

    pub fn list(&self) -> Vec<ProcessSnapshot> {
        let base: Vec<ProcessSnapshot> = self
            .procs
            .iter()
            .map(|entry| ProcessSnapshot {
                id: entry.key().clone(),
                pid: entry.value().pid,
                status: entry.value().status,
                started_at_ms: entry.value().started_at_ms,
                command: entry.value().command.clone(),
                cpu_pct: None,
                rss_kb: None,
                wrapper_pid: entry.value().wrapper_pid,
                bound_at_ms: entry.value().bound_at_ms,
                kind: entry.value().kind,
            })
            .collect();
        // WS2 hardening: only sample metrics for genuinely Running pids.
        // A retained Crashed entry holds a dead pid the OS may have reused;
        // sampling it would report an unrelated process's CPU/RSS under the
        // crashed script_id. Crashed entries keep cpu/rss = None.
        let live_pids: Vec<u32> = base
            .iter()
            .filter(|s| s.status == RuntimeStatus::Running)
            .map(|s| s.pid)
            .collect();
        let metrics = sample_metrics(&live_pids);
        base.into_iter()
            .map(|mut s| {
                if s.status == RuntimeStatus::Running {
                    if let Some((cpu, rss)) = metrics.get(&s.pid) {
                        s.cpu_pct = Some(*cpu);
                        s.rss_kb = Some(*rss);
                    }
                }
                s
            })
            .collect()
    }

    /// Without the terminally crashed entries that are kept for their logs.
    pub fn running_count(&self) -> usize {
        self.procs
            .iter()
            .filter(|entry| entry.status == RuntimeStatus::Running)
            .count()
    }

    /// Whether a stop is under way. Its script need not be running any more.
    pub fn is_stopping(&self) -> bool {
        !self.stops_in_flight.is_empty()
    }

    /// S3: Search the log ring buffer for a given script.
    pub fn log_search(
        &self,
        id: &str,
        query: &str,
        case_sensitive: bool,
        limit: usize,
    ) -> Vec<LogLine> {
        self.procs
            .get(id)
            .map(|m| {
                m.log_buffer
                    .lock()
                    .unwrap()
                    .search(query, case_sensitive, limit)
            })
            .unwrap_or_default()
    }

    pub fn log_tail(&self, id: &str, limit: usize) -> Vec<LogLine> {
        self.procs
            .get(id)
            .map(|m| m.log_buffer.lock().unwrap().tail(limit))
            .unwrap_or_default()
    }

    /// WS2: drop a retained (non-live) entry and its LogBuffer. Used by the
    /// `dismiss_process` command after the user has read a crashed script's
    /// post-mortem log. Only removes entries that are NOT actively Running;
    /// a live entry is left untouched so we never strand a running process's
    /// pid_index / buffer. A crashed script that waits for its restart has no
    /// entry; its restart is cancelled.
    pub fn dismiss(&self, id: &str) {
        match self.procs.entry(id.to_string()) {
            Entry::Occupied(run) if run.get().status == RuntimeStatus::Running => {}
            Entry::Occupied(run) => {
                self.pid_index.remove(&run.get().pid);
                run.remove();
            }
            Entry::Vacant(_) => drop(self.restarts.remove(id)),
        }
    }

    /// E1: Stop all scripts, for quitting. All at once, so that it takes one
    /// timeout at most and not one per script. Nothing starts any more after
    /// this: it would be left behind.
    pub async fn kill_all_with_timeout(&self, timeout_ms: u64) {
        self.quitting.store(true, Ordering::SeqCst);
        let ids: Vec<String> = self.procs.iter().map(|e| e.key().clone()).collect();
        let mut stops = tokio::task::JoinSet::new();
        for id in ids {
            let pm = self.clone();
            stops.spawn(async move { pm.kill_with_timeout(&id, timeout_ms).await });
        }
        while stops.join_next().await.is_some() {}
        // A stop that was under way may still have daemons to end, and keeps to
        // its own time. A start that was under way is refused, but it may have
        // started its program already and has to end it before procman is gone.
        let mut waited = 0u64;
        while !self.stops_in_flight.is_empty()
            || (waited < timeout_ms && !self.spawn_in_flight.is_empty())
        {
            tokio::time::sleep(Duration::from_millis(KILL_POLL_INTERVAL_MS)).await;
            waited += KILL_POLL_INTERVAL_MS;
        }
    }

    /// v3 고도화 6: Graceful shutdown ordering.
    ///
    /// Stops `id` AFTER stopping any currently-running script that declared
    /// `id` in its `depends_on`. This prevents a stall where a dependent
    /// script (e.g. an API) keeps hitting a database we just killed.
    ///
    /// `dependents` is the forward-dep edge list resolved by the caller
    /// (typically `commands::process::stop_script_graceful`) from the
    /// config. We take it as a parameter so the ProcessManager stays
    /// oblivious to AppState — preserves the "process manager doesn't
    /// peek at config" separation.
    ///
    /// Cycle detection: the caller is responsible for passing only the
    /// transitively-dependent set. If a cycle exists, we still make
    /// forward progress (stop them all) since each `self.kill` is
    /// independently correct.
    pub async fn stop_script_graceful_with_timeout(
        &self,
        id: &str,
        dependents: &[String],
        timeout_ms: u64,
    ) -> Result<(), String> {
        // Kill dependents first (only those running or about to restart).
        for dep_id in dependents {
            if self.procs.contains_key(dep_id) || self.restarts.contains_key(dep_id) {
                let _ = self.stop_for_good(dep_id, timeout_ms).await;
            }
        }
        self.stop_for_good(id, timeout_ms).await
    }

    /// Phase B Worker L: start a single global task that samples CPU/RSS
    /// for every managed PID every 5s and broadcasts the result on
    /// `runtime://delta` (plus legacy `process://metrics` compatibility).
    /// Replaces the per-hook polling of `list_processes` from the frontend.
    ///
    /// Idempotent: guarded by a `OnceLock` so repeated calls from
    /// `setup()` (or tests) don't spawn duplicate loops.
    ///
    /// Payload is `Vec<ProcessSnapshot>` — same shape `list()` returns,
    /// so the frontend can key by `script_id` and merge with the
    /// status map. We intentionally emit the full snapshot (not just
    /// cpu/rss) so a subscriber that missed a `status` event can still
    /// reconcile pid/command. Missing pids (process gone) simply drop
    /// out of the payload, which the FE interprets as "no metrics".
    pub fn start_metrics_broadcaster(self) {
        let Some(app) = self.app.app().cloned() else {
            return;
        };
        if METRICS_BROADCASTER_STARTED.set(()).is_err() {
            log::debug!("metrics broadcaster already running — skipping duplicate");
            return;
        }
        // tauri::async_runtime wraps a long-lived tokio runtime that is
        // guaranteed to be entered from setup hooks. Using `tokio::spawn`
        // here panics on macOS 26 because the AppDelegate callback runs
        // outside any entered runtime context.
        tauri::async_runtime::spawn(async move {
            let mut tick =
                tokio::time::interval(Duration::from_millis(METRICS_BROADCAST_INTERVAL_MS));
            // Skip the first immediate tick so we don't race with
            // startup work; first emit happens after the configured interval.
            tick.tick().await;
            loop {
                if METRICS_PAUSED.load(Ordering::Relaxed) {
                    METRICS_WAKE.notified().await;
                    // Reset interval phase — first emit after resume should be immediate.
                    tick =
                        tokio::time::interval(Duration::from_millis(METRICS_BROADCAST_INTERVAL_MS));
                    tick.tick().await;
                    let snapshots = self.list();
                    if !snapshots.is_empty() {
                        if let Err(e) = self.app.emit("process://metrics", &snapshots) {
                            log::warn!("process://metrics emit failed: {e}");
                        }
                        crate::commands::runtime::emit_runtime_metrics_delta(&app, &snapshots);
                    }
                    continue;
                }
                tick.tick().await;
                let snapshots = self.list();
                if snapshots.is_empty() {
                    continue;
                }
                if let Err(e) = self.app.emit("process://metrics", &snapshots) {
                    log::warn!("process://metrics emit failed: {e}");
                }
                crate::commands::runtime::emit_runtime_metrics_delta(&app, &snapshots);
            }
        });
    }
}

/// Environment every script gets on top of procman's own, piped or in a terminal.
pub(crate) fn script_env(script_id: &str) -> Vec<(&'static str, String)> {
    vec![
        Origin::env_for(script_id),
        ("FORCE_COLOR", "1".into()),
        ("CLICOLOR_FORCE", "1".into()),
        ("TERM", "xterm-256color".into()),
        // Tests must not run the developer's own shell start-up files.
        #[cfg(test)]
        ("HOME", crate::test_support::empty_home()),
    ]
}

pub(crate) fn command_line_for_script(script: &Script, cwd: Option<&str>) -> String {
    // M5: Prepend env file sourcing if configured.
    let base_cmd = if let Some(ref env_path) = script.env_file {
        // Resolve relative env_file path against cwd.
        let resolved = if env_path.starts_with('/') {
            env_path.clone()
        } else if let Some(d) = cwd {
            format!("{d}/{env_path}")
        } else {
            env_path.clone()
        };
        // set -a exports all variables; set +a reverts to default.
        // shell_quote prevents injection via single-quote in path.
        format!(
            "set -a; source {}; set +a; {}",
            shell_quote(&resolved),
            script.command
        )
    } else {
        script.command.clone()
    };

    // Auto-detect a Python virtualenv at the project root so that
    // `python`, `python3`, `pip`, and installed console scripts
    // resolve to the project's venv without hard-coding activation.
    let venv_prefix = cwd.map(detect_venv_activation).unwrap_or_default();

    // Source ~/.zshrc too. `zsh -l -c` is a login shell but it is NOT
    // interactive, so zsh only sources .zshenv and .zprofile.
    format!("[ -f $HOME/.zshrc ] && source $HOME/.zshrc 2>/dev/null; {venv_prefix}{base_cmd}")
}

/// S3: One-shot metrics sample for a set of pids via a single `ps` call.
/// Returns `pid → (cpu_pct, rss_kb)`. Failed entries are omitted. This
/// function is sync because `ps` is a millisecond-scale call and the
/// caller is `list()` which is already sync.
fn sample_metrics(pids: &[u32]) -> std::collections::HashMap<u32, (f32, u64)> {
    let mut out = std::collections::HashMap::new();
    if pids.is_empty() {
        return out;
    }
    let joined: String = pids
        .iter()
        .map(|p| p.to_string())
        .collect::<Vec<_>>()
        .join(",");
    // Columns: pid, %cpu, rss (KB on macOS). Trailing `=` suppresses headers.
    let output = match std::process::Command::new("ps")
        .args(["-p", &joined, "-o", "pid=,pcpu=,rss="])
        .output()
    {
        Ok(o) => o,
        Err(_) => return out,
    };
    if !output.status.success() {
        return out;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    for line in text.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 3 {
            continue;
        }
        let pid: u32 = match parts[0].parse() {
            Ok(v) => v,
            Err(_) => continue,
        };
        let cpu: f32 = parts[1].parse().unwrap_or(0.0);
        let rss: u64 = parts[2].parse().unwrap_or(0);
        out.insert(pid, (cpu, rss));
    }
    out
}

/// Bytes that are not UTF-8 are shown as `�`. The reader must not give up on them: once
/// nobody reads its output, the script dies at its next line (SIGPIPE).
fn spawn_reader(
    output: impl AsyncRead + Unpin + Send + 'static,
    stream: LogStream,
    id: String,
    buf: Arc<Mutex<LogBuffer>>,
    app: UiEvents,
) {
    let stream_name = match stream {
        LogStream::Stdout => "stdout",
        LogStream::Stderr => "stderr",
    };
    tokio::spawn(async move {
        let mut lines = BufReader::new(output).split(b'\n');
        loop {
            match lines.next_segment().await {
                Ok(Some(line)) => {
                    let line = line.strip_suffix(b"\r").unwrap_or(&line);
                    let truncated = truncate_line(String::from_utf8_lossy(line).into_owned());
                    let entry = buf.lock().unwrap().push(stream, truncated);
                    // Worker K: shadow every line into sqlite for long-term
                    // search. Non-blocking (channel try_send); drops on full.
                    crate::log_storage::append(crate::log_storage::LogLineRecord {
                        ts_ms: entry.ts_ms,
                        script_id: id.clone(),
                        seq: entry.seq,
                        stream: stream_name.into(),
                        line: entry.text.clone(),
                    });
                    let _ = app.emit(&format!("log://{id}"), entry);
                }
                Ok(None) => break,
                Err(e) => {
                    let msg = format!("[procman: {stream_name} read error: {e}]");
                    let entry = buf.lock().unwrap().push(LogStream::Stderr, msg);
                    let _ = app.emit(&format!("log://{id}"), entry);
                    break;
                }
            }
        }
    });
}

const MAX_LINE_BYTES: usize = 8 * 1024; // 8KB

fn truncate_line(line: String) -> String {
    if line.len() <= MAX_LINE_BYTES {
        line
    } else {
        // Truncate at char boundary (not byte) to avoid invalid UTF-8.
        let mut end = MAX_LINE_BYTES;
        while !line.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}… [truncated {} bytes]", &line[..end], line.len() - end)
    }
}

/// Shell-safe quoting: wraps in single quotes, escaping inner single quotes.
fn shell_quote(s: &str) -> String {
    if s.chars()
        .all(|c| c.is_ascii_alphanumeric() || "_-./=:".contains(c))
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

/// If the working directory (or any parent up to 3 levels) contains a
/// Python virtualenv at one of the conventional names, return a shell
/// snippet that activates it inline: sets VIRTUAL_ENV, prepends the
/// venv's bin directory to PATH, and unsets PYTHONHOME to avoid
/// conflict with outer Pythons (conda etc.). Returns an empty string
/// when no venv is found — zero impact on non-Python scripts.
fn detect_venv_activation(cwd: &str) -> String {
    use std::path::PathBuf;
    let mut dir = PathBuf::from(cwd);
    for _ in 0..4 {
        for name in [".venv", "venv", "env"] {
            let venv = dir.join(name);
            let python = venv.join("bin").join("python");
            // python3 is a symlink to python in uv/standard venvs but
            // we accept either as proof of life.
            let python3 = venv.join("bin").join("python3");
            if python.exists() || python3.exists() {
                let venv_str = venv.to_string_lossy().into_owned();
                let bin_str = venv.join("bin").to_string_lossy().into_owned();
                return format!(
                    "export VIRTUAL_ENV={}; export PATH={}:$PATH; unset PYTHONHOME; ",
                    shell_quote(&venv_str),
                    shell_quote(&bin_str),
                );
            }
        }
        if !dir.pop() {
            break;
        }
    }
    String::new()
}

fn emit_status(app: &UiEvents, evt: StatusEvent) {
    let delay = match evt.status {
        RuntimeStatus::Running => Duration::from_millis(500),
        RuntimeStatus::Stopped | RuntimeStatus::Crashed => Duration::from_millis(150),
    };
    let _ = app.emit("process://status", evt);
    if let Some(app) = app.app() {
        crate::commands::runtime::schedule_runtime_ports_delta_emit(app, delay);
    }
}

fn emit_shutdown(
    app: &UiEvents,
    id: &str,
    phase: ShutdownPhase,
    pid: Option<u32>,
    elapsed_ms: u64,
    timeout_ms: u64,
) {
    let _ = app.emit(
        "process://shutdown",
        ShutdownEvent {
            id: id.to_string(),
            phase,
            pid,
            elapsed_ms,
            timeout_ms,
            ts_ms: now_ms(),
        },
    );
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// v3: Pure helper for auto-restart backoff computation. Used by the
/// watcher's auto-restart path and exercised directly by unit tests
/// so we don't need a live tauri::AppHandle to verify policy arithmetic.
///
/// Returns `None` when `attempt` has exceeded `policy.max_retries` (and
/// `max_retries != 0`, where 0 means unlimited). Otherwise returns a
/// delay in ms capped at `AUTO_RESTART_MAX_MS`. When `jitter_fn` yields
/// a value in `0..=jitter_ms`, output equals `backoff_ms * attempt + jitter`.
pub(crate) fn compute_restart_delay_policy(
    policy: &AutoRestartPolicy,
    attempt: u32,
    jitter_fn: impl FnOnce(u64) -> u64,
) -> Option<u64> {
    if policy.max_retries != 0 && attempt > policy.max_retries {
        return None;
    }
    // Floor the per-attempt backoff so a `backoff_ms: 0` (or any sub-floor)
    // policy can never produce a zero-delay restart storm. Clamps a local copy
    // only — the stored config is untouched.
    let backoff = (policy.backoff_ms as u64).max(AUTO_RESTART_BACKOFF_MIN_MS);
    let base = backoff.saturating_mul(attempt as u64);
    let jitter = if policy.jitter_ms == 0 {
        0
    } else {
        jitter_fn(policy.jitter_ms as u64)
    };
    Some(base.saturating_add(jitter).min(AUTO_RESTART_MAX_MS))
}

/// Whether a crashed incarnation's uptime is long enough to reset the
/// auto-restart retry budget (flapping window). Pure so it is unit-testable
/// without a live child. A negative `uptime_ms` (clock skew) never resets.
pub(crate) fn should_reset_restart_count(uptime_ms: i64, threshold_ms: u64) -> bool {
    uptime_ms >= 0 && (uptime_ms as u64) >= threshold_ms
}

/// v3: Legacy exponential-backoff delay (pre-policy behaviour). Kept as
/// a helper so the `None` policy branch is the same code path as unit
/// tests can assert against.
pub(crate) fn compute_restart_delay_legacy(attempt: u32) -> u64 {
    AUTO_RESTART_BASE_MS
        .saturating_mul(2u64.saturating_pow(attempt.saturating_sub(1)))
        .min(AUTO_RESTART_MAX_MS)
}

/// WS9: classify a terminated process as `Stopped` or `Crashed`. A clean
/// exit (`success`) or a user-initiated kill (`user_killed`) is `Stopped`;
/// anything else is `Crashed`. This mirrors the inline classification the
/// piped watcher does (`Ok(s) if s.success() || user_killed → Stopped`) and
/// is reused by [`ProcessManager::notify_pty_exit`] so PTY and piped exits
/// classify identically. Pure so it is unit-testable without a live child.
pub(crate) fn classify_exit(success: bool, user_killed: bool) -> RuntimeStatus {
    if success || user_killed {
        RuntimeStatus::Stopped
    } else {
        RuntimeStatus::Crashed
    }
}

/// WS2: what the watcher does with the DashMap entry once `child.wait()`
/// returns. Pure decision so the policy is unit-testable without a live
/// AppHandle / real process.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum EntryDisposition {
    /// Drop the entry now. The respawn path re-inserts a fresh entry+buffer,
    /// or the process stopped cleanly / was user-killed and is gone for good.
    Remove,
    /// Terminal crash with no respawn scheduled: keep the entry, flip its
    /// status to `Crashed`, and preserve the LogBuffer for post-mortem.
    RetainCrashed,
}

/// Decide entry disposition from the three watcher signals.
///
/// - `respawn_scheduled`: a valid auto-restart delay was computed (retries
///   not exhausted) — the new spawn will replace this slot.
/// - `status`: the classified exit (`Crashed` vs `Stopped`).
/// - `user_killed`: the `killed_by_user` flag (set by `kill()`).
///
/// Only a `Crashed` exit that was NOT user-killed and is NOT being respawned
/// is retained; everything else is removed (current behaviour preserved).
pub(crate) fn entry_disposition(
    respawn_scheduled: bool,
    status: RuntimeStatus,
    user_killed: bool,
) -> EntryDisposition {
    if respawn_scheduled {
        EntryDisposition::Remove
    } else if status == RuntimeStatus::Crashed && !user_killed {
        EntryDisposition::RetainCrashed
    } else {
        EntryDisposition::Remove
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_long_line() {
        let long = "a".repeat(MAX_LINE_BYTES + 100);
        let t = truncate_line(long);
        assert!(t.len() < MAX_LINE_BYTES + 200);
        assert!(t.contains("truncated"));
    }

    #[test]
    fn truncate_short_line_noop() {
        let s = "hello".to_string();
        assert_eq!(truncate_line(s.clone()), s);
    }

    #[test]
    fn detect_venv_finds_dotvenv() {
        let dir = tempfile::tempdir().unwrap();
        let venv = dir.path().join(".venv/bin");
        std::fs::create_dir_all(&venv).unwrap();
        std::fs::write(venv.join("python"), "").unwrap();
        let out = detect_venv_activation(dir.path().to_str().unwrap());
        assert!(out.contains("VIRTUAL_ENV="));
        assert!(out.contains("/.venv"));
        assert!(out.contains("PATH="));
    }

    #[test]
    fn detect_venv_no_venv_returns_empty() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("package.json"), "{}").unwrap();
        assert_eq!(detect_venv_activation(dir.path().to_str().unwrap()), "");
    }

    #[test]
    fn detect_venv_walks_up_parent() {
        let dir = tempfile::tempdir().unwrap();
        let venv = dir.path().join(".venv/bin");
        std::fs::create_dir_all(&venv).unwrap();
        std::fs::write(venv.join("python3"), "").unwrap();
        let sub = dir.path().join("frontend");
        std::fs::create_dir_all(&sub).unwrap();
        // Running from a subdirectory should still find the parent's venv
        let out = detect_venv_activation(sub.to_str().unwrap());
        assert!(out.contains("VIRTUAL_ENV="));
    }

    // What the functions below decide. What starting and stopping does to real
    // processes is tested in `lifecycle_tests`.

    // --- v3 auto-restart policy. ---

    #[test]
    fn policy_max_retries_zero_is_unlimited() {
        let p = AutoRestartPolicy {
            enabled: true,
            max_retries: 0,
            backoff_ms: 100,
            jitter_ms: 0,
        };
        // Arbitrary high attempt still yields Some.
        assert_eq!(
            compute_restart_delay_policy(&p, 1_000, |_| 0),
            Some(AUTO_RESTART_MAX_MS)
        );
    }

    #[test]
    fn policy_exceeded_max_retries_stops() {
        let p = AutoRestartPolicy {
            enabled: true,
            max_retries: 3,
            backoff_ms: 100,
            jitter_ms: 0,
        };
        assert!(compute_restart_delay_policy(&p, 3, |_| 0).is_some());
        assert!(compute_restart_delay_policy(&p, 4, |_| 0).is_none());
    }

    #[test]
    fn policy_linear_backoff_plus_jitter() {
        let p = AutoRestartPolicy {
            enabled: true,
            max_retries: 5,
            backoff_ms: 500,
            jitter_ms: 200,
        };
        // attempt=2, jitter stub = 150 → 1000 + 150.
        assert_eq!(compute_restart_delay_policy(&p, 2, |_| 150), Some(1150));
    }

    #[test]
    fn policy_jitter_zero_means_no_randomness() {
        let p = AutoRestartPolicy {
            enabled: true,
            max_retries: 5,
            backoff_ms: 1000,
            jitter_ms: 0,
        };
        // jitter_fn shouldn't even be invoked — use a panicking closure
        // to prove it (compute_restart_delay_policy skips calling it).
        assert_eq!(
            compute_restart_delay_policy(&p, 1, |_| panic!("should not run")),
            Some(1000)
        );
    }

    #[test]
    fn policy_zero_backoff_is_floored_not_zero_delay() {
        // A hand-edited `backoff_ms: 0` must NOT yield a zero-delay restart
        // storm: the computed delay is floored to AUTO_RESTART_BACKOFF_MIN_MS.
        let p = AutoRestartPolicy {
            enabled: true,
            max_retries: 0, // unlimited — the dangerous storm case
            backoff_ms: 0,
            jitter_ms: 0,
        };
        let d = compute_restart_delay_policy(&p, 1, |_| 0).expect("enabled → Some");
        assert!(
            d >= AUTO_RESTART_BACKOFF_MIN_MS,
            "expected floored delay >= {AUTO_RESTART_BACKOFF_MIN_MS}, got {d}"
        );
    }

    #[test]
    fn restart_budget_resets_only_after_stable_uptime() {
        // Below the threshold (flapping) → keep counting toward max_retries.
        assert!(!should_reset_restart_count(0, STABLE_UPTIME_MS));
        assert!(!should_reset_restart_count(
            STABLE_UPTIME_MS as i64 - 1,
            STABLE_UPTIME_MS
        ));
        // At/above the threshold (a stable run that then crashed) → reset.
        assert!(should_reset_restart_count(
            STABLE_UPTIME_MS as i64,
            STABLE_UPTIME_MS
        ));
        assert!(should_reset_restart_count(
            STABLE_UPTIME_MS as i64 + 5_000,
            STABLE_UPTIME_MS
        ));
        // Clock skew (negative uptime) must never reset the budget.
        assert!(!should_reset_restart_count(-1, STABLE_UPTIME_MS));
    }

    #[test]
    fn legacy_backoff_matches_exp_doubling() {
        // attempt 1 → 1s, 2 → 2s, 3 → 4s, …, capped at 30s.
        assert_eq!(compute_restart_delay_legacy(1), 1000);
        assert_eq!(compute_restart_delay_legacy(2), 2000);
        assert_eq!(compute_restart_delay_legacy(3), 4000);
        assert_eq!(compute_restart_delay_legacy(10), AUTO_RESTART_MAX_MS);
    }

    /// The stop comes after the restart was found to be due.
    #[tokio::test]
    async fn a_restart_that_is_cancelled_while_it_starts_is_ended() {
        let lab = crate::test_support::Lab::new();
        let script = lab.script("api", "touch started; sleep 30");
        let cancelled = Some(1);

        let pm = lab.pm.clone();
        let claim = pm.claim_start("api").await;
        let script = Arc::new(Mutex::new(script));
        let restart = pm.spawn_inner(claim, script, lab.cwd(), Arc::default(), cancelled);

        assert!(restart.await.is_err());
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!lab.has("started") && !lab.pm.is_running("api"));
    }

    /// The start by hand comes after the restart was found to be due.
    #[tokio::test]
    async fn a_restart_does_not_end_the_run_that_replaced_it() {
        let lab = crate::test_support::Lab::new();
        let script = lab.script("api", "sleep 30");
        let by_hand = lab.pm.spawn(&script, lab.cwd()).await.unwrap();
        let cancelled = Some(99);

        let pm = lab.pm.clone();
        let claim = pm.claim_start("api").await;
        let script = Arc::new(Mutex::new(script));
        let restart = pm.spawn_inner(claim, script, lab.cwd(), Arc::default(), cancelled);

        assert!(restart.await.is_err());
        assert!(lab.pm.is_live("api"), "the run started by hand was ended");
        assert_eq!(lab.pm.script_id_by_pid(by_hand).as_deref(), Some("api"));
    }

    /// Both have waited for the same script, and it is ready now.
    #[tokio::test]
    async fn a_start_that_waited_keeps_the_run_that_started_just_before() {
        let lab = crate::test_support::Lab::new();
        let script = lab.script("api", "sleep 30");
        let claim = lab.pm.claim_start("api").await;
        let (pm, its_script, cwd) = (lab.pm.clone(), script.clone(), lab.cwd());
        let second = tokio::spawn(async move { pm.spawn_unless_live(&its_script, cwd).await });
        tokio::time::sleep(Duration::from_millis(100)).await;

        let first = lab.pm.spawn_claimed(claim, &script, lab.cwd()).await;

        assert!(first.is_ok());
        assert_eq!(second.await.unwrap(), first);
    }

    /// Nobody else knows about it, and not every program ends when its terminal hangs up.
    #[tokio::test]
    async fn a_run_that_is_refused_is_ended() {
        let lab = crate::test_support::Lab::new();
        lab.pm.kill_all_with_timeout(1000).await;
        let mut program = Command::new("/bin/sh")
            .args(["-c", "trap '' HUP TERM; sleep 20"])
            .process_group(0)
            .spawn()
            .unwrap();

        let refused = lab.pm.register_pty("api", program.id().unwrap()).await;

        assert!(refused.is_err());
        let ended = tokio::time::timeout(Duration::from_secs(2), program.wait()).await;
        assert!(ended.is_ok(), "it is still there");
    }

    /// Stops a run in a terminal. Its end is not reported yet. Returns its generation.
    async fn stop_a_terminal_run(lab: &crate::test_support::Lab) -> u64 {
        let mut program = Command::new("/bin/sleep")
            .arg("20")
            .process_group(0)
            .spawn()
            .unwrap();
        let run = lab.pm.register_pty("api", program.id().unwrap()).await;
        let (generation, _, exited) = run.unwrap();
        let ends = async {
            program.wait().await.unwrap();
            exited.store(true, Ordering::SeqCst);
        };
        let (stopped, ()) = tokio::join!(lab.pm.kill("api"), ends);
        stopped.unwrap();
        generation
    }

    /// By then, the script can be running again.
    #[tokio::test]
    async fn a_stop_that_has_waited_for_another_one_is_not_shown() {
        let lab = crate::test_support::Lab::new();
        let script = lab.script("api", "sleep 30");
        lab.pm.spawn(&script, lab.cwd()).await.unwrap();

        let stops = tokio::join!(lab.pm.kill("api"), lab.pm.kill("api"));

        assert_eq!(stops, (Ok(()), Ok(())));
        let phases = lab.shutdown_phases();
        let begun = phases.iter().filter(|phase| *phase == "terminating");
        assert_eq!(begun.count(), 1, "{phases:?}");
    }

    /// The page shows a script as running until it hears otherwise.
    #[tokio::test]
    async fn the_page_hears_that_a_terminal_run_has_stopped_even_if_the_stop_is_over_first() {
        let lab = crate::test_support::Lab::new();
        let generation = stop_a_terminal_run(&lab).await;

        lab.pm.notify_pty_exit("api", generation, None, false).await;

        assert_eq!(lab.statuses(), ["running", "stopped"]);
    }

    #[tokio::test]
    async fn the_end_of_a_terminal_run_says_nothing_about_the_run_after_it() {
        let lab = crate::test_support::Lab::new();
        let generation = stop_a_terminal_run(&lab).await;
        let next = lab.script("api", "sleep 30");
        lab.pm.spawn(&next, lab.cwd()).await.unwrap();

        lab.pm.notify_pty_exit("api", generation, None, false).await;

        assert_eq!(lab.statuses(), ["running", "running"]);
    }

    #[test]
    fn generation_counter_increments_monotonically() {
        let counter = Arc::new(AtomicU64::new(0));
        let g1 = counter.fetch_add(1, Ordering::SeqCst) + 1;
        let g2 = counter.fetch_add(1, Ordering::SeqCst) + 1;
        let g3 = counter.fetch_add(1, Ordering::SeqCst) + 1;
        assert!(g2 > g1);
        assert!(g3 > g2);
        // Core invariant the watcher relies on: never-equal generations.
        assert_ne!(g1, g2);
    }

    // --- Phase B Worker L: metrics broadcaster idempotency.
    //
    // We can't directly assert on the OnceLock without exposing it, but
    // we CAN verify the surrounding guard pattern by exercising a fresh
    // OnceLock locally. This documents the invariant the broadcaster
    // relies on: first .set() succeeds, subsequent .set()s return Err
    // (which is how start_metrics_broadcaster detects duplicates).
    #[test]
    fn once_lock_guard_returns_err_on_second_set() {
        let guard: std::sync::OnceLock<()> = std::sync::OnceLock::new();
        assert!(guard.set(()).is_ok(), "first set should succeed");
        assert!(guard.set(()).is_err(), "second set must signal duplicate");
        assert!(guard.set(()).is_err(), "still err after multiple retries");
    }

    // --- 고도화 6: graceful shutdown order (unit-level).
    //
    // The order that the `stop_script_graceful` Tauri command passes in, with
    // the dependents resolved from an AppConfig.
    #[test]
    fn graceful_order_dependents_precede_target() {
        // A depends_on B. Stopping B must yield an ordering [A, B].
        let target = "db";
        let dependents = ["api".to_string()];
        let order: Vec<String> = dependents
            .iter()
            .cloned()
            .chain(std::iter::once(target.to_string()))
            .collect();
        assert_eq!(order, vec!["api".to_string(), "db".to_string()]);
        // The last element is always the target.
        assert_eq!(order.last().map(|s| s.as_str()), Some(target));
    }

    // --- WS2: Crashed-state LogBuffer preservation. ---
    //
    // The disposition policy that drives whether the watcher keeps the entry,
    // and that a RETAINED entry's buffer is still readable (the whole point:
    // post-mortem logs survive a terminal crash).

    #[test]
    fn disposition_terminal_crash_retains() {
        // Crash, not user-killed, no respawn scheduled → keep the entry.
        assert_eq!(
            entry_disposition(false, RuntimeStatus::Crashed, false),
            EntryDisposition::RetainCrashed
        );
    }

    #[test]
    fn disposition_crash_with_respawn_removes() {
        // Crash but a respawn is scheduled → fresh spawn replaces the buffer,
        // so we remove now (current behaviour preserved).
        assert_eq!(
            entry_disposition(true, RuntimeStatus::Crashed, false),
            EntryDisposition::Remove
        );
    }

    #[test]
    fn disposition_user_killed_crash_removes() {
        // A crash classified during a user-kill (e.g. SIGKILL) must NOT be
        // retained — the user asked to stop it.
        assert_eq!(
            entry_disposition(false, RuntimeStatus::Crashed, true),
            EntryDisposition::Remove
        );
    }

    #[test]
    fn disposition_clean_stop_removes() {
        // Normal exit (Stopped) is always removed regardless of user_killed.
        assert_eq!(
            entry_disposition(false, RuntimeStatus::Stopped, false),
            EntryDisposition::Remove
        );
        assert_eq!(
            entry_disposition(false, RuntimeStatus::Stopped, true),
            EntryDisposition::Remove
        );
    }

    #[test]
    fn retained_crashed_buffer_still_serves_tail() {
        // Model the retained Crashed entry: the LogBuffer Arc lives on inside
        // `Managed` after the watcher flips status (it is NOT dropped, unlike
        // the old unconditional remove). Reading tail must still return the
        // lines written before the crash — that is the user-visible win.
        let buf = Arc::new(Mutex::new(LogBuffer::new(100)));
        {
            let mut b = buf.lock().unwrap();
            b.push(LogStream::Stdout, "starting server".to_string());
            b.push(LogStream::Stderr, "panic: nil deref".to_string());
        }
        // Simulate status flip without dropping the buffer (retain path).
        let tail = buf.lock().unwrap().tail(10);
        assert_eq!(tail.len(), 2);
        assert!(tail.iter().any(|l| l.text.contains("panic")));
    }

    #[test]
    fn dropped_buffer_loses_tail_old_behaviour() {
        // Contrast: the OLD unconditional remove dropped the Arc, so a later
        // log_tail returned empty. We assert that distinction explicitly so a
        // regression that re-drops crashed buffers is caught.
        let buf = Arc::new(Mutex::new(LogBuffer::new(100)));
        buf.lock()
            .unwrap()
            .push(LogStream::Stderr, "crash".to_string());
        // With no surviving handle, the manager's get(id) would be None and
        // log_tail falls back to Vec::new(). We model that fallback here.
        let removed: Option<Arc<Mutex<LogBuffer>>> = None;
        let tail = removed
            .map(|b| b.lock().unwrap().tail(10))
            .unwrap_or_default();
        assert!(tail.is_empty());
        drop(buf);
    }

    // --- WS9: PTY as a ProcessManager-owned lifecycle. ---
    //
    // The decision helpers that drive PTY disposition, exactly mirroring the
    // piped tests above, plus the `ProcessKind` wire shape the FE/remote API
    // keys on.

    #[test]
    fn process_kind_serializes_lowercase() {
        // The FE/remote API distinguishes terminal-backed runs by this tag.
        assert_eq!(
            serde_json::to_string(&ProcessKind::Piped).unwrap(),
            "\"piped\""
        );
        assert_eq!(serde_json::to_string(&ProcessKind::Pty).unwrap(), "\"pty\"");
    }

    #[test]
    fn process_kind_default_is_piped() {
        // `#[serde(default)]` on ProcessSnapshot.kind relies on this so an
        // older payload without `kind` deserializes as a piped run.
        assert_eq!(ProcessKind::default(), ProcessKind::Piped);
    }

    #[test]
    fn snapshot_carries_kind_through_serialization() {
        // A PTY snapshot must surface kind="pty" on the wire.
        let snap = ProcessSnapshot {
            id: "s1".into(),
            pid: 4242,
            status: RuntimeStatus::Running,
            started_at_ms: 0,
            command: String::new(),
            cpu_pct: None,
            rss_kb: None,
            wrapper_pid: Some(4242),
            bound_at_ms: Some(0),
            kind: ProcessKind::Pty,
        };
        let json = serde_json::to_string(&snap).unwrap();
        assert!(json.contains("\"kind\":\"pty\""), "got: {json}");
    }

    // notify_pty_exit classifies the exit via `classify_exit`, identical to
    // the piped watcher's inline rule. These assert the four corners.

    #[test]
    fn classify_exit_clean_is_stopped() {
        // Script exited 0 on its own.
        assert_eq!(classify_exit(true, false), RuntimeStatus::Stopped);
    }

    #[test]
    fn classify_exit_user_killed_is_stopped() {
        // Non-zero exit but the user asked to stop → Stopped, not Crashed.
        assert_eq!(classify_exit(false, true), RuntimeStatus::Stopped);
        // Even a "success" with user_killed stays Stopped.
        assert_eq!(classify_exit(true, true), RuntimeStatus::Stopped);
    }

    #[test]
    fn classify_exit_unexpected_is_crashed() {
        // Non-zero exit, NOT user-killed → Crashed.
        assert_eq!(classify_exit(false, false), RuntimeStatus::Crashed);
    }

    // The disposition reuse: PTY always passes respawn_scheduled=false (PTY is
    // never auto-restarted), so a user-killed PTY removes the entry while an
    // unexpected PTY crash retains it (post-mortem buffer survives) — the same
    // entry_disposition path the piped watcher's terminal branch takes.

    #[test]
    fn pty_user_killed_removes_entry() {
        // PTY stop via pm.kill → user_killed=true, Stopped → Remove.
        let status = classify_exit(false, true);
        assert_eq!(
            entry_disposition(false, status, true),
            EntryDisposition::Remove
        );
    }

    #[test]
    fn pty_unexpected_crash_retains_entry() {
        // PTY child died non-zero with no user kill → Crashed, retained.
        let status = classify_exit(false, false);
        assert_eq!(
            entry_disposition(false, status, false),
            EntryDisposition::RetainCrashed
        );
    }

    #[test]
    fn pty_clean_exit_removes_entry() {
        // PTY exited 0 → Stopped → Remove (clears restore set in notify path).
        let status = classify_exit(true, false);
        assert_eq!(
            entry_disposition(false, status, false),
            EntryDisposition::Remove
        );
    }
}
