// Helpers for tests that start real child processes.
//
// The dev server a script runs is played by this test binary, started again with only the
// `stand_in_server` test selected. That needs no other program on the machine, and unlike Apple's
// own binaries its environment can be read back.

use crate::commands::pty::PtyManager;
use crate::events::UiEvents;
use crate::process::{ProcessManager, RuntimeStatus};
use crate::runtime_state::RuntimeStore;
use crate::state::AppState;
use crate::types::{AppConfig, PortSpec, Project, Script};
use std::io::ErrorKind::{ConnectionRefused, ConnectionReset};
use std::net::{TcpListener, TcpStream};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::{parent_id, CommandExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::test::{get_ipc_response, mock_builder, mock_context, noop_assets, INVOKE_KEY};

/// How long a stand-in runs before it ends itself, so a failing test leaves nothing behind for
/// longer than that.
const STAND_IN_LIFETIME: Duration = Duration::from_secs(60);

/// A home folder without shell start-up files.
pub(crate) fn empty_home() -> String {
    let home = std::env::temp_dir().join("procman-test-home");
    std::fs::create_dir_all(&home).unwrap();
    home.display().to_string()
}

pub(crate) struct Server {
    pub(crate) pid: u32,
    pub(crate) port: u16,
}

impl Server {
    pub(crate) fn is_up(&self) -> bool {
        let answer = TcpStream::connect(("127.0.0.1", self.port));
        if let Err(error) = &answer {
            // A connection is reset if the server ends just then. Any other error, such as having
            // no free port to ask from, tells nothing about the server.
            let is_down = matches!(error.kind(), ConnectionRefused | ConnectionReset);
            assert!(is_down, "{error}");
        }
        answer.is_ok()
    }

    pub(crate) async fn stays_up(&self) -> bool {
        tokio::time::sleep(Duration::from_millis(300)).await;
        self.is_up()
    }

    pub(crate) async fn goes_down(&self) -> bool {
        wait_until(|| !self.is_up()).await
    }
}

/// One project folder and a process manager without a window.
pub(crate) struct Lab {
    pub(crate) dir: tempfile::TempDir,
    pub(crate) pm: ProcessManager,
    pub(crate) terminals: PtyManager,
    ui: UiEvents,
    /// Both are ended when the test is over, passed or not.
    servers: Mutex<Vec<u32>>,
    children: Mutex<Vec<Child>>,
}

impl Lab {
    pub(crate) fn new() -> Self {
        // Resolved, because macOS reports the folder of a process without links, and /var is one.
        let temp = std::env::temp_dir().canonicalize().unwrap();
        let dir = tempfile::tempdir_in(temp).unwrap();
        let runtime = RuntimeStore::load(dir.path().join("runtime.json")).unwrap();
        let ui = UiEvents::none();
        Self {
            dir,
            pm: ProcessManager::new(ui.clone(), runtime),
            terminals: PtyManager::new(UiEvents::none()),
            ui,
            servers: Mutex::new(Vec::new()),
            children: Mutex::new(Vec::new()),
        }
    }

    /// What a page has heard about the scripts, in order.
    pub(crate) fn statuses(&self) -> Vec<String> {
        self.heard("process://status", "status")
    }

    /// What a page has heard about their stops, in order.
    pub(crate) fn shutdown_phases(&self) -> Vec<String> {
        self.heard("process://shutdown", "phase")
    }

    fn heard(&self, event: &str, field: &str) -> Vec<String> {
        let events = self.ui.reported(event);
        let value = |event: &serde_json::Value| event[field].as_str().unwrap().to_string();
        events.iter().map(value).collect()
    }

    pub(crate) fn cwd(&self) -> Option<String> {
        Some(self.dir.path().display().to_string())
    }

    pub(crate) fn script(&self, id: &str, command: &str) -> Script {
        Script {
            id: id.into(),
            name: id.into(),
            command: command.into(),
            ports: Vec::new(),
            auto_restart: false,
            auto_restart_policy: None,
            env_file: None,
            schedule: None,
            depends_on: Vec::new(),
        }
    }

    /// A config whose only project is this folder.
    pub(crate) fn config(&self, scripts: Vec<Script>) -> AppConfig {
        AppConfig {
            projects: vec![Project {
                id: "lab".into(),
                name: "lab".into(),
                path: self.dir.path().display().to_string(),
                scripts,
            }],
            ..AppConfig::default()
        }
    }

    pub(crate) fn state(&self, config: AppConfig) -> AppState {
        AppState {
            config_path: self.dir.path().join("config.yaml"),
            config: tokio::sync::Mutex::new(config),
        }
    }

    pub(crate) fn has(&self, file: &str) -> bool {
        self.dir.path().join(file).exists()
    }

    /// Start a script that runs a server, and wait until the server listens.
    pub(crate) async fn start_server(&self, id: &str) -> Server {
        let command = server_command(&self.report(id), "");
        self.pm
            .spawn(&self.script(id, &command), self.cwd())
            .await
            .unwrap();
        self.server(id).await
    }

    /// A server the user started: procman knows nothing about it.
    pub(crate) async fn start_by_hand(&self, name: &str, cwd: &Path) -> Server {
        self.start_by_hand_as(name, cwd, "").await
    }

    pub(crate) async fn start_by_hand_as(&self, name: &str, cwd: &Path, extra: &str) -> Server {
        let child = Command::new("/bin/sh")
            .args(["-c", &server_command(&self.report(name), extra)])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .current_dir(cwd)
            .spawn()
            .unwrap();
        self.children.lock().unwrap().push(child);
        self.server(name).await
    }

    /// Another procman process, running a script `id` in this folder.
    pub(crate) async fn start_other_procman(&self, id: &str) -> (u32, Server) {
        self.start_other_procman_as(id, "").await
    }

    pub(crate) async fn start_other_procman_as(&self, id: &str, extra: &str) -> (u32, Server) {
        self.other_procman(id, extra, "piped").await
    }

    /// Here it runs the script in a terminal.
    pub(crate) async fn start_other_procman_with_a_terminal(
        &self,
        id: &str,
        extra: &str,
    ) -> (u32, Server) {
        self.other_procman(id, extra, "terminal").await
    }

    async fn other_procman(&self, id: &str, extra: &str, how: &str) -> (u32, Server) {
        let procman = stand_in("stand_in_procman")
            .env("STAND_IN_PROCMAN", id)
            .env("STAND_IN_EXTRA", extra)
            .env("STAND_IN_HOW", how)
            // It is killed in the end and cannot remove the folder it makes for itself.
            .env("TMPDIR", self.dir.path())
            .current_dir(self.dir.path())
            .spawn()
            .unwrap();
        let pid = procman.id();
        self.children.lock().unwrap().push(procman);
        (pid, self.server(id).await)
    }

    /// The file a stand-in writes its pid and port to.
    pub(crate) fn report(&self, name: &str) -> PathBuf {
        self.dir.path().join(format!("{name}.report"))
    }

    /// Wait for a stand-in's report.
    pub(crate) async fn server(&self, name: &str) -> Server {
        let report = self.report(name);
        assert!(
            wait_until(|| report.exists()).await,
            "{name} did not start listening"
        );
        let text = std::fs::read_to_string(&report).unwrap();
        let (pid, port) = text.split_once(' ').unwrap();
        let server = Server {
            pid: pid.parse().unwrap(),
            port: port.parse().unwrap(),
        };
        self.servers.lock().unwrap().push(server.pid);
        server
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        self.pm.runtime_store().close();
        for process in self.pm.list() {
            if process.status == RuntimeStatus::Running {
                unsafe { libc::killpg(process.pid as i32, libc::SIGKILL) };
            }
        }
        for pid in self.servers.lock().unwrap().drain(..) {
            unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        }
        for mut child in self.children.lock().unwrap().drain(..) {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

pub(crate) fn port(number: u16) -> PortSpec {
    PortSpec {
        name: "http".into(),
        number,
        bind: "127.0.0.1".into(),
        optional: false,
        note: None,
    }
}

/// Gives up before the scripts of these tests end by themselves, which takes 30 s. Otherwise a
/// script that nobody has stopped looks like one that was.
pub(crate) async fn wait_until(mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        if Instant::now() > deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    true
}

/// Save `changes` to a script the way `updateScript` in tauri.ts does.
pub(crate) fn save_in_editor(
    lab: &Lab,
    state: &Arc<AppState>,
    script_id: &str,
    changes: serde_json::Value,
) {
    let args = serde_json::json!({ "projectId": "lab", "id": script_id, "patch": changes });
    call_from_page(lab, state, "update_script", args);
}

/// Call a command the way the page does, through Tauri's own IPC. Returns what the page gets.
pub(crate) fn call_from_page(
    lab: &Lab,
    state: &Arc<AppState>,
    command: &str,
    args: serde_json::Value,
) -> serde_json::Value {
    let app = mock_builder()
        .enable_macos_default_menu(false)
        .manage(Arc::clone(state))
        .manage(lab.pm.clone())
        .manage(Arc::clone(lab.pm.runtime_store()))
        .manage(lab.terminals.clone())
        .invoke_handler(tauri::generate_handler![
            crate::commands::create_script,
            crate::commands::update_script,
            crate::commands::delete_script,
            crate::commands::delete_project,
            crate::commands::check_port_conflicts,
            crate::commands::spawn_process,
            crate::commands::kill_process,
            crate::commands::stop_script_graceful,
            crate::commands::dismiss_process,
            crate::commands::stop_group,
            crate::commands::kill_pty
        ])
        .build(mock_context(noop_assets()))
        .unwrap();
    let window = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
        .build()
        .unwrap();
    let request = tauri::webview::InvokeRequest {
        cmd: command.into(),
        callback: tauri::ipc::CallbackFn(0),
        error: tauri::ipc::CallbackFn(1),
        url: "tauri://localhost".parse().unwrap(),
        body: tauri::ipc::InvokeBody::Json(args),
        headers: Default::default(),
        invoke_key: INVOKE_KEY.to_string(),
    };
    let answer = get_ipc_response(&window, request).expect("the command must succeed");
    answer.deserialize().unwrap()
}

/// The shell command that runs a stand-in server. `extra` goes in front, e.g. more variables.
pub(crate) fn server_command(report: &Path, extra: &str) -> String {
    format!(
        "{extra} STAND_IN_REPORT='{}' '{}' --exact test_support::stand_in_server",
        report.display(),
        std::env::current_exe().unwrap().display()
    )
}

/// This test binary, running only the given stand-in.
fn stand_in(name: &str) -> Command {
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", &format!("test_support::{name}")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd
}

/// Does nothing in a normal test run. With `STAND_IN_REPORT` set, it is a server: it listens on a
/// free port and writes "pid port" to that file. `STAND_IN_BEHIND` names what stands between the
/// script and the server, from the outside in.
#[test]
#[allow(clippy::zombie_processes)] // the detached copy is meant to outlive this process
fn stand_in_server() {
    let Some(report) = std::env::var_os("STAND_IN_REPORT").map(PathBuf::from) else {
        return;
    };
    std::thread::spawn(|| {
        std::thread::sleep(STAND_IN_LIFETIME);
        std::process::exit(0);
    });
    let behind = std::env::var("STAND_IN_BEHIND").unwrap_or_default();
    let (layer, rest) = behind.split_once(' ').unwrap_or((&behind, ""));
    let mut inner = stand_in("stand_in_server");
    inner.env("STAND_IN_BEHIND", rest);
    match layer {
        // All of these start the rest in a session of its own. A Gradle daemon is adopted by
        // launchd then, but Playwright waits for the server it starts. So does Turborepo, which
        // passes on only the variables it knows.
        "daemon" | "detached" | "runner" => {
            unsafe {
                inner.pre_exec(|| match libc::setsid() {
                    -1 => Err(std::io::Error::last_os_error()),
                    _ => Ok(()),
                });
            }
            if layer == "runner" {
                inner.env_remove("PROCMAN_STARTED_BY");
            }
            // They have sockets as well, but nobody can ask them for something.
            let _sockets = UnixStream::pair().unwrap();
            let mut inner = inner.spawn().unwrap();
            if layer != "daemon" {
                inner.wait().unwrap();
            }
        }
        // An app that `open` starts is adopted, too, but shares one session with all other apps.
        "opened" => {
            inner.process_group(0).spawn().unwrap();
        }
        // pm2 and VS Code give what they run the environment of whoever asked for it.
        "asked" => {
            let _requests = socket_file();
            inner.env_remove("PROCMAN_STARTED_BY");
            inner.spawn().unwrap().wait().unwrap();
        }
        // An editor, tmux or overmind: a terminal that has the environment of its opener. tmux
        // ignores these signals. It resets SIGTSTP for what it runs, but not the other two. With
        // `screen` it is the other way round.
        "terminal" | "screen" => {
            let _requests = socket_file();
            let ignore = |signal| unsafe {
                libc::signal(signal, libc::SIG_IGN);
            };
            let handed_on = match layer {
                "terminal" => vec![libc::SIGTTIN, libc::SIGTTOU],
                _ => vec![libc::SIGTSTP],
            };
            handed_on.into_iter().for_each(ignore);
            let pty = portable_pty::native_pty_system();
            let pty = pty.openpty(portable_pty::PtySize::default()).unwrap();
            let mut command = portable_pty::CommandBuilder::new(inner.get_program());
            command.args(inner.get_args());
            command.cwd(std::env::current_dir().unwrap());
            command.env("STAND_IN_BEHIND", rest);
            // While its output is not read, macOS does not let a program in a terminal end.
            let mut output = pty.master.try_clone_reader().unwrap();
            std::thread::spawn(move || std::io::copy(&mut output, &mut std::io::sink()));
            let mut inner = pty.slave.spawn_command(command).unwrap();
            ignore(libc::SIGTSTP);
            inner.wait().unwrap();
        }
        // The environment of Apple's shell is hidden, but this argument looks like a part of it.
        "shell" => {
            let mut shell = Command::new("/bin/sh");
            shell.args(["-c", r#"PATH=$PATH:bin; "$0" "$@"; true"#]);
            shell.arg(inner.get_program()).args(inner.get_args());
            panic!("{}", shell.env("STAND_IN_BEHIND", rest).exec());
        }
        // A command the user typed. An interactive shell gives each one a group of its own.
        "typed" | "typed-behind" | "typed-and-left" => {
            let typed = match layer {
                "typed" => r#""$0" "$@"; true"#,
                "typed-behind" => r#"("$0" "$@" &)"#,
                _ => r#""$0" "$@" &!"#,
            };
            let mut shell = Command::new("/bin/zsh");
            shell.args(["-f", "-i", "-c", typed]);
            shell.arg(inner.get_program()).args(inner.get_args());
            shell.env("STAND_IN_BEHIND", rest).status().unwrap();
            // The shell was one inside another, and the terminal stays open.
            while layer != "typed" && !has_ended(&report) {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        // air and watchexec do that as well, to be able to restart it.
        "watched" => {
            inner.process_group(0).spawn().unwrap().wait().unwrap();
        }
        // nginx, PostgreSQL and Redis write their title over their environment.
        "titled" => {
            std::env::vars_os().for_each(|(name, _)| overwrite(&name));
            serve(&report)
        }
        // Runs for a server, and listens to nobody itself.
        "helper" => {
            while parent_id() != 1 {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        _ => serve(&report),
    }
}

/// Whether a server has come up and gone again.
fn has_ended(report: &Path) -> bool {
    let report = std::fs::read_to_string(report).unwrap_or_default();
    let pid = report.split_once(' ').and_then(|(pid, _)| pid.parse().ok());
    pid.is_some_and(|pid| unsafe { libc::kill(pid, 0) } != 0)
}

/// Where other programs can ask this one for something.
fn socket_file() -> UnixListener {
    UnixListener::bind(format!("{}.sock", std::process::id())).unwrap()
}

/// Clear a variable where the process got it from its parent, which is where others read it.
fn overwrite(name: &std::ffi::OsStr) {
    let name = std::ffi::CString::new(name.as_encoded_bytes()).unwrap();
    unsafe {
        let value = libc::getenv(name.as_ptr());
        let start = value.sub(name.count_bytes() + 1);
        libc::memset(start.cast(), 0, libc::strlen(start));
    }
}

#[allow(clippy::zombie_processes)] // the other server ends together with this one
fn serve(report: &Path) {
    // Like many servers, it has a child that has ended and that it has not asked for yet, and a
    // helper that this child has left behind.
    let mut helper = Command::new("/bin/sh");
    helper.args(["-c", "sleep 5 >/dev/null 2>&1 &"]);
    helper.spawn().unwrap();
    // A Gradle daemon runs the servers of other scripts, too, and those that the user starts by
    // hand, each with the environment of whoever asked for it.
    if let Ok(name) = std::env::var("STAND_IN_ALSO_RUNS") {
        let mut other = stand_in("stand_in_server");
        other.env_remove("STAND_IN_ALSO_RUNS").env(
            "STAND_IN_REPORT",
            report.with_file_name(format!("{name}.report")),
        );
        match std::env::var("STAND_IN_ITS_NOTE") {
            Ok(note) => other.env("PROCMAN_STARTED_BY", note),
            Err(_) => other.env_remove("PROCMAN_STARTED_BY"),
        };
        if name == "helper" {
            other.env("STAND_IN_BEHIND", "helper");
        }
        other.spawn().unwrap();
    }
    if std::env::var_os("STAND_IN_CLEANS_UP").is_some() {
        let cleaned_up = report.with_file_name("cleaned-up");
        std::thread::spawn(|| {
            tokio::runtime::Runtime::new()
                .unwrap()
                .block_on(async move {
                    let kind = tokio::signal::unix::SignalKind::terminate();
                    tokio::signal::unix::signal(kind).unwrap().recv().await;
                    // A second signal ends it at once.
                    unsafe { libc::signal(libc::SIGTERM, libc::SIG_DFL) };
                    tokio::time::sleep(Duration::from_millis(1800)).await;
                    std::fs::write(cleaned_up, "").unwrap();
                    std::process::exit(0);
                });
        });
        // Until the handler is in place, the signal would just end this process.
        std::thread::sleep(Duration::from_millis(100));
    }
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let partial = report.with_extension("partial");
    std::fs::write(&partial, format!("{} {port}", std::process::id())).unwrap();
    std::fs::rename(&partial, report).unwrap();
    // Accept every connection: once the queue is full, a live server looks dead to `is_up`.
    for connection in listener.incoming() {
        drop(connection);
    }
}

/// Does nothing in a normal test run. With `STAND_IN_PROCMAN` set, it is another procman: it runs
/// one script, a server, in the current folder and stays.
#[test]
fn stand_in_procman() {
    let Ok(id) = std::env::var("STAND_IN_PROCMAN") else {
        return;
    };
    let extra = std::env::var("STAND_IN_EXTRA").unwrap();
    let cwd = std::env::current_dir().unwrap();
    let report = cwd.join(format!("{id}.report"));
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let lab = Lab::new();
        let script = lab.script(&id, &server_command(&report, &extra));
        let cwd = cwd.display().to_string();
        if std::env::var("STAND_IN_HOW").unwrap() == "terminal" {
            let mut config = lab.config(vec![script]);
            config.projects[0].path = cwd;
            let state = lab.state(config);
            let start = lab
                .terminals
                .start_script("lab".into(), id, 80, 24, &state, &lab.pm);
            start.await.unwrap();
        } else {
            lab.pm.spawn(&script, Some(cwd)).await.unwrap();
        }
        tokio::time::sleep(STAND_IN_LIFETIME).await;
    });
}
