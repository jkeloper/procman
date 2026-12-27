// What starting, stopping and restarting scripts does to real processes.

use crate::commands::port::{kill_port, list_ports};
use crate::commands::pty::PtyManager;
use crate::config_store::ConfigStore;
use crate::events::UiEvents;
use crate::free_orphaned_ports;
use crate::origin::Origin;
use crate::quit::stop_all_scripts;
use crate::state::AppState;
use crate::test_support::{call_from_page, port, save_in_editor, server_command, wait_until, Lab};
use crate::types::{AutoRestartPolicy, Group, GroupMember, LogStream, Script};
use serde_json::json;
use std::cell::Cell;
use std::future::Future;
use std::net::TcpListener;
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinHandle;

async fn start_in_terminal(lab: &Lab, state: &AppState, id: &str) -> Result<Terminal, String> {
    let terminals = PtyManager::new(UiEvents::none());
    let started = terminals.start_script("lab".into(), id.into(), 80, 24, state, &lab.pm);
    let id = started.await?.id;
    Ok(Terminal { terminals, id })
}

#[derive(Clone)]
struct Terminal {
    terminals: PtyManager,
    id: String,
}

impl Terminal {
    fn type_in(&self, text: &str) {
        self.terminals.write(&self.id, text).unwrap();
    }

    async fn stop(&self, lab: &Lab) -> Result<(), String> {
        self.terminals.kill(&self.id, true, &lab.pm).await
    }

    /// What the Restart button of the terminal view does.
    async fn restart(&self, id: &str, lab: &Lab, state: &AppState) -> Result<(), String> {
        self.terminals.kill(&self.id, false, &lab.pm).await?;
        let terminals = &self.terminals;
        let start = terminals.start_script("lab".into(), id.into(), 80, 24, state, &lab.pm);
        start.await.map(|_| ())
    }

    fn shown(&self) -> String {
        self.terminals.snapshot(&self.id).concat()
    }
}

// ---- Only what procman started may be ended -------------------------------------------------

/// All of these share one folder, as the scripts of one project do.
#[tokio::test]
async fn stopping_a_script_leaves_the_other_servers_in_its_folder_running() {
    let lab = Lab::new();
    let web = lab.start_server("web").await;
    let api = lab.start_server("api").await;
    let by_hand = lab.start_by_hand("by-hand", lab.dir.path()).await;

    lab.pm.kill("web").await.unwrap();

    assert!(web.goes_down().await, "the script's own server must stop");
    assert!(api.stays_up().await, "nobody stopped the other script");
    assert!(by_hand.is_up(), "procman did not start this server");
}

#[tokio::test]
async fn stopping_a_script_ends_the_daemon_it_detached() {
    let lab = Lab::new();
    let detach = server_command(&lab.report("daemon"), "STAND_IN_BEHIND=daemon");
    let build = lab.script("build", &format!("{detach}; sleep 30"));
    lab.pm.spawn(&build, lab.cwd()).await.unwrap();
    let daemon = lab.server("daemon").await;

    lab.pm.kill("build").await.unwrap();

    assert!(daemon.goes_down().await, "the daemon came from this script");
}

/// The views share one port scan for a moment, but that does not show it yet.
#[tokio::test]
async fn stopping_a_script_ends_a_daemon_that_has_only_just_started() {
    let lab = Lab::new();
    let detach = server_command(&lab.report("daemon"), "STAND_IN_BEHIND=daemon");
    let command = format!("until [ -e go ]; do sleep 0.01; done; {detach}; sleep 30");
    let build = lab.script("build", &command);
    lab.pm.spawn(&build, lab.cwd()).await.unwrap();
    list_ports().await.unwrap();
    std::fs::write(lab.dir.path().join("go"), "").unwrap();
    let daemon = lab.server("daemon").await;

    lab.pm.kill("build").await.unwrap();

    assert!(daemon.goes_down().await, "the daemon came from this script");
}

#[tokio::test]
async fn stopping_a_script_in_a_terminal_ends_the_daemon_it_detached() {
    let lab = Lab::new();
    let detach = server_command(&lab.report("daemon"), "STAND_IN_BEHIND=daemon");
    let build = lab.script("build", &format!("{detach}; sleep 30"));
    let state = lab.state(lab.config(vec![build]));
    start_in_terminal(&lab, &state, "build").await.unwrap();
    let daemon = lab.server("daemon").await;

    lab.pm.kill("build").await.unwrap();

    assert!(daemon.goes_down().await, "the daemon came from this script");
}

/// A shell with job control gives each of its jobs a process group, as if it had been typed.
#[tokio::test]
async fn stopping_a_script_in_a_terminal_ends_what_a_shell_in_it_left_in_the_background() {
    let lab = Lab::new();
    let server = server_command(&lab.report("server"), "");
    let web = lab.script("web", &format!("bash -c \"set -m; {server} &\"; sleep 30"));
    let state = lab.state(lab.config(vec![web]));
    start_in_terminal(&lab, &state, "web").await.unwrap();
    let server = lab.server("server").await;

    lab.pm.kill("web").await.unwrap();

    assert!(server.goes_down().await, "the script started it");
}

/// Such a helper looks like something that the user started in a Gradle daemon.
#[tokio::test]
async fn stopping_a_script_ends_its_daemon_with_a_helper_that_gets_few_variables() {
    let lab = Lab::new();
    let extra = "STAND_IN_BEHIND=daemon STAND_IN_ALSO_RUNS=helper";
    let detach = server_command(&lab.report("daemon"), extra);
    let web = lab.script("web", &format!("{detach}; sleep 30"));
    lab.pm.spawn(&web, lab.cwd()).await.unwrap();
    let daemon = lab.server("daemon").await;

    lab.pm.kill("web").await.unwrap();

    assert!(daemon.goes_down().await, "the daemon came from this script");
}

/// A Gradle daemon outlives procman, and then runs the script for the next one.
#[tokio::test]
async fn stopping_a_script_ends_its_daemon_that_an_earlier_procman_started() {
    let lab = Lab::new();
    let (_, note) = Origin::env_for("api");
    let extra = format!(
        "PROCMAN_STARTED_BY=1:1:api STAND_IN_BEHIND=daemon \
         STAND_IN_ALSO_RUNS=server STAND_IN_ITS_NOTE={note}"
    );
    let daemon = server_command(&lab.report("daemon"), &extra);
    let api = lab.script("api", &format!("{daemon}; sleep 30"));
    lab.pm.spawn(&api, lab.cwd()).await.unwrap();
    let (daemon, server) = (lab.server("daemon").await, lab.server("server").await);

    lab.pm.kill("api").await.unwrap();

    assert!(server.goes_down().await, "this run started it");
    assert!(daemon.goes_down().await, "it serves this script only");
}

/// For example the shared adb server, which moves to "/".
#[tokio::test]
async fn stopping_a_script_leaves_a_shared_tool_it_woke_up_running() {
    let lab = Lab::new();
    let detach = server_command(&lab.report("tool"), "STAND_IN_BEHIND=daemon");
    let build = lab.script("build", &format!("(cd / && {detach}); sleep 30"));
    lab.pm.spawn(&build, lab.cwd()).await.unwrap();
    let tool = lab.server("tool").await;

    lab.pm.kill("build").await.unwrap();

    assert!(tool.stays_up().await, "other work may depend on this tool");
}

/// A Gradle daemon is started by one script and then also runs the others of its project, and what
/// the user starts with `./gradlew` in a terminal.
#[tokio::test]
async fn stopping_a_script_leaves_its_daemon_running_while_it_serves_somebody_else() {
    let (_, note) = Origin::env_for("worker");
    for (other, note) in [
        ("worker", format!("STAND_IN_ITS_NOTE={note}")),
        ("by-hand", String::new()),
    ] {
        let lab = Lab::new();
        let extra = format!("STAND_IN_BEHIND=daemon STAND_IN_ALSO_RUNS={other} {note}");
        let daemon = server_command(&lab.report("daemon"), &extra);
        let api = lab.script("api", &format!("{daemon}; sleep 30"));
        lab.pm.spawn(&api, lab.cwd()).await.unwrap();
        let (daemon, server) = (lab.server("daemon").await, lab.server(other).await);

        lab.pm.kill("api").await.unwrap();

        assert!(server.stays_up().await, "nobody stopped {other}");
        assert!(daemon.is_up(), "{other} runs in it");
    }
}

/// Two procmans can run the same project, which has one Gradle daemon.
#[tokio::test]
async fn stopping_a_script_leaves_its_daemon_running_while_it_serves_another_procman() {
    let lab = Lab::new();
    let save_note = "echo $PROCMAN_STARTED_BY > note;";
    let (_other, _) = lab.start_other_procman_as("api", save_note).await;
    let extra = "STAND_IN_BEHIND=daemon STAND_IN_ALSO_RUNS=theirs STAND_IN_ITS_NOTE=$(cat note)";
    let daemon = server_command(&lab.report("daemon"), extra);
    let api = lab.script("api", &format!("{daemon}; sleep 30"));
    lab.pm.spawn(&api, lab.cwd()).await.unwrap();
    let (daemon, theirs) = (lab.server("daemon").await, lab.server("theirs").await);

    lab.pm.kill("api").await.unwrap();

    assert!(theirs.stays_up().await, "the other procman still runs it");
    assert!(daemon.is_up(), "the other procman's server runs in it");
}

/// What the user types may be the server itself, in the background too, or a tool that gives its
/// server a terminal (Turborepo, Nx), a session (Playwright, Firebase) or a process group (air) of
/// its own.
const TYPED: [&str; 6] = [
    "typed",
    "typed-behind",
    "typed-and-left",
    "typed terminal",
    "typed detached",
    "typed watched",
];

/// Editors and tmux hand the environment they were started with on to their terminals.
#[tokio::test]
async fn stopping_a_script_leaves_a_server_running_that_the_user_started_in_its_editor() {
    for typed in TYPED {
        let lab = Lab::new();
        let extra = format!("STAND_IN_BEHIND='daemon terminal {typed}'");
        let editor = server_command(&lab.report("by-hand"), &extra);
        let web = lab.script("web", &format!("{editor}; sleep 30"));
        lab.pm.spawn(&web, lab.cwd()).await.unwrap();
        let by_hand = lab.server("by-hand").await;

        lab.pm.kill("web").await.unwrap();

        assert!(by_hand.stays_up().await, "{typed}: not procman's server");
    }
}

/// Unlike a Gradle daemon, they need no port for that.
#[tokio::test]
async fn stopping_a_script_leaves_a_server_running_that_an_app_it_opened_runs_for_the_user() {
    for opened in ["daemon", "opened"] {
        let lab = Lab::new();
        let extra = format!("STAND_IN_BEHIND='{opened} asked'");
        let app = server_command(&lab.report("by-hand"), &extra);
        let web = lab.script("web", &format!("{app}; sleep 30"));
        lab.pm.spawn(&web, lab.cwd()).await.unwrap();
        let by_hand = lab.server("by-hand").await;

        lab.pm.kill("web").await.unwrap();

        assert!(by_hand.stays_up().await, "{opened}: not procman's server");
    }
}

/// `overmind start` and `tmux new -d 'pnpm dev'` give it a terminal. There, Turborepo starts it
/// without the variable, and nginx overwrites the variable. A script can also detach Turborepo,
/// or a launcher that starts it like a job of a shell and is gone.
#[tokio::test]
async fn stopping_a_script_ends_a_server_that_a_daemon_runs_for_it() {
    for behind in [
        "terminal",
        "terminal runner",
        "terminal titled",
        "terminal shell titled",
        "terminal watched",
        "terminal watched runner",
        "screen watched",
        "runner",
        "opened",
    ] {
        let lab = Lab::new();
        let extra = format!("STAND_IN_BEHIND='daemon {behind}'");
        let tmux = server_command(&lab.report("pane"), &extra);
        let web = lab.script("web", &format!("{tmux}; sleep 30"));
        lab.pm.spawn(&web, lab.cwd()).await.unwrap();
        let pane = lab.server("pane").await;

        lab.pm.kill("web").await.unwrap();

        assert!(pane.goes_down().await, "{behind}: the script started it");
    }
}

/// The start-up clean-up looks at declared ports only, so it may have missed this one.
#[tokio::test]
async fn stopping_a_script_ends_what_a_killed_procman_left_behind_of_it() {
    let lab = Lab::new();
    let (procman, left_behind) = lab.start_other_procman("web").await;
    unsafe { libc::kill(procman as i32, libc::SIGKILL) };
    let web = lab.script("web", &server_command(&lab.report("second"), ""));
    lab.pm.spawn(&web, lab.cwd()).await.unwrap();
    lab.server("second").await;

    lab.pm.kill("web").await.unwrap();

    assert!(left_behind.goes_down().await, "it is this script's server");
}

#[tokio::test]
async fn restarting_a_script_leaves_whoever_holds_its_port_running() {
    let lab = Lab::new();
    let elsewhere = tempfile::tempdir().unwrap();
    for (name, folder) in [("here", lab.dir.path()), ("elsewhere", elsewhere.path())] {
        let by_hand = lab.start_by_hand(name, folder).await;
        let mut web = lab.script("web", "sleep 30");
        web.ports = vec![port(by_hand.port)];

        lab.pm
            .restart_with_timeout(&web, lab.cwd(), 1500)
            .await
            .unwrap();

        assert!(by_hand.stays_up().await, "{name}: not procman's server");
    }
}

/// The user quit procman the normal way and then started the same server in a terminal.
#[tokio::test]
async fn starting_procman_leaves_a_server_started_by_hand_running() {
    let lab = Lab::new();
    let by_hand = lab.start_by_hand("by-hand", lab.dir.path()).await;
    let mut web = lab.script("web", "pnpm dev");
    web.ports = vec![port(by_hand.port)];

    free_orphaned_ports(&["web".into()], &lab.config(vec![web])).await;

    assert!(
        by_hand.stays_up().await,
        "procman did not start this server"
    );
}

#[tokio::test]
async fn starting_a_second_procman_leaves_the_first_ones_servers_running() {
    let lab = Lab::new();
    let (_first, server) = lab.start_other_procman("web").await;
    let mut web = lab.script("web", "pnpm dev");
    web.ports = vec![port(server.port)];

    free_orphaned_ports(&["web".into()], &lab.config(vec![web])).await;

    assert!(server.stays_up().await, "the first procman still runs it");

    let same_script = lab.script("web", &server_command(&lab.report("second"), ""));
    lab.pm.spawn(&same_script, lab.cwd()).await.unwrap();
    let second = lab.server("second").await;
    lab.pm.kill("web").await.unwrap();

    assert!(
        second.goes_down().await,
        "this procman's own copy must stop"
    );
    assert!(server.stays_up().await, "the first procman still runs it");
}

/// What the start-up clean-up is for.
#[tokio::test]
async fn starting_procman_ends_what_a_killed_procman_left_behind() {
    let lab = Lab::new();
    let (procman, server) = lab.start_other_procman("web").await;
    unsafe { libc::kill(procman as i32, libc::SIGKILL) };
    assert!(
        server.stays_up().await,
        "a killed procman cleans up nothing"
    );
    let mut web = lab.script("web", "pnpm dev");
    web.ports = vec![port(server.port)];

    free_orphaned_ports(&["web".into()], &lab.config(vec![web])).await;

    assert!(server.goes_down().await, "the port must be free again");
}

/// uvicorn and gunicorn outlive it, because they take the hang-up of their terminal as "reload".
#[tokio::test]
async fn starting_procman_ends_what_a_killed_procman_left_behind_in_a_terminal() {
    let lab = Lab::new();
    let hang_up = "trap '' HUP;";
    let (procman, server) = lab
        .start_other_procman_with_a_terminal("web", hang_up)
        .await;
    unsafe { libc::kill(procman as i32, libc::SIGKILL) };
    assert!(server.stays_up().await, "the hang-up does not end it");
    let mut web = lab.script("web", "uvicorn app:app --workers 2");
    web.ports = vec![port(server.port)];

    free_orphaned_ports(&["web".into()], &lab.config(vec![web])).await;

    assert!(server.goes_down().await, "the port must be free again");
}

/// Turborepo hands on only the variables it knows, so the server has no proof of its own. Such a
/// tool can also be a server itself.
#[tokio::test]
async fn starting_procman_ends_a_left_behind_server_whose_parent_has_the_proof() {
    for behind in ["runner", "daemon runner", "detached asked"] {
        let lab = Lab::new();
        let extra = format!("mkdir -p apps/web && cd apps/web && STAND_IN_BEHIND='{behind}'");
        let (procman, server) = lab.start_other_procman_as("web", &extra).await;
        unsafe { libc::kill(procman as i32, libc::SIGKILL) };
        let mut web = lab.script("web", "turbo run dev");
        web.ports = vec![port(server.port)];

        free_orphaned_ports(&["web".into()], &lab.config(vec![web])).await;

        assert!(server.goes_down().await, "{behind}: the port must be free");
    }
}

/// Opened from the Dock, procman has no LANG, and `lsof` then writes such a name as escapes.
#[tokio::test]
async fn starting_procman_ends_what_was_left_behind_in_a_folder_with_a_korean_name() {
    let lab = Lab::new();
    let extra = "mkdir '웹 앱' && cd '웹 앱' &&";
    let (procman, server) = lab.start_other_procman_as("web", extra).await;
    unsafe { libc::kill(procman as i32, libc::SIGKILL) };
    let mut web = lab.script("web", "pnpm dev");
    web.ports = vec![port(server.port)];
    let mut config = lab.config(vec![web]);
    config.projects[0].path.push_str("/웹 앱");

    free_orphaned_ports(&["web".into()], &config).await;

    assert!(server.goes_down().await, "the port must be free again");
}

#[tokio::test]
async fn starting_procman_leaves_a_server_running_that_the_user_started_in_its_editor() {
    for typed in TYPED {
        let lab = Lab::new();
        let extra = format!("STAND_IN_BEHIND='daemon terminal {typed}'");
        let (procman, by_hand) = lab.start_other_procman_as("web", &extra).await;
        unsafe { libc::kill(procman as i32, libc::SIGKILL) };
        let mut web = lab.script("web", "code . && pnpm dev");
        web.ports = vec![port(by_hand.port)];

        free_orphaned_ports(&["web".into()], &lab.config(vec![web])).await;

        assert!(by_hand.stays_up().await, "{typed}: not procman's server");
    }
}

#[tokio::test]
async fn starting_procman_leaves_a_server_running_that_a_daemon_of_a_script_runs_for_the_user() {
    let lab = Lab::new();
    let extra = "STAND_IN_BEHIND=daemon STAND_IN_ALSO_RUNS=by-hand";
    let (procman, _daemon) = lab.start_other_procman_as("web", extra).await;
    let by_hand = lab.server("by-hand").await;
    unsafe { libc::kill(procman as i32, libc::SIGKILL) };
    let mut web = lab.script("web", "./gradlew bootRun");
    web.ports = vec![port(by_hand.port)];

    free_orphaned_ports(&["web".into()], &lab.config(vec![web])).await;

    assert!(by_hand.stays_up().await, "not procman's server");
}

/// For example a container VM that publishes the script's port among others.
#[tokio::test]
async fn starting_procman_leaves_a_shared_tool_running_that_a_script_woke_up() {
    let lab = Lab::new();
    let extra = "cd / && STAND_IN_BEHIND=daemon";
    let (procman, tool) = lab.start_other_procman_as("db", extra).await;
    unsafe { libc::kill(procman as i32, libc::SIGKILL) };
    let mut db = lab.script("db", "docker compose up");
    db.ports = vec![port(tool.port)];

    free_orphaned_ports(&["db".into()], &lab.config(vec![db])).await;

    assert!(tool.stays_up().await, "other work may depend on this tool");
}

/// An editor that a script opened hands the script's environment on to its terminals, so a server
/// the user starts there looks like something that script left behind.
#[tokio::test]
async fn starting_procman_leaves_what_came_from_a_different_script_running() {
    let lab = Lab::new();
    let (procman, server) = lab.start_other_procman("editor").await;
    unsafe { libc::kill(procman as i32, libc::SIGKILL) };
    let mut web = lab.script("web", "pnpm dev");
    web.ports = vec![port(server.port)];

    free_orphaned_ports(&["web".into()], &lab.config(vec![web])).await;

    assert!(
        server.stays_up().await,
        "it is not a leftover of this script"
    );
}

/// The user asked for exactly that, so it does not matter who started the holder.
#[tokio::test]
async fn killing_a_port_ends_whoever_holds_it() {
    let lab = Lab::new();
    let elsewhere = tempfile::tempdir().unwrap();
    let ignores_the_signal = "trap '' TERM;";
    let by_hand = lab
        .start_by_hand_as("by-hand", elsewhere.path(), ignores_the_signal)
        .await;

    kill_port(by_hand.port).await.unwrap();

    assert!(by_hand.goes_down().await);
    let unused = TcpListener::bind("127.0.0.1:0").unwrap().local_addr();
    assert!(kill_port(unused.unwrap().port()).await.is_err());
}

// ---- Quitting -------------------------------------------------------------------------------

/// Runs until it is told to stop, then runs `clean_up`. `<id>.ready` and `<id>.stopping` are
/// files that show how far it is. Ends by itself after some 30 s, in case the test is interrupted.
fn runs_until_stopped(id: &str, clean_up: &str) -> String {
    format!(
        "trap 'touch {id}.stopping; {clean_up}; exit 0' TERM; touch {id}.ready; \
         for i in {{1..600}}; do sleep 0.05; done"
    )
}

/// Longer than the default stop time, shorter than the one these tests configure.
/// A second signal would end the `sleep`.
const SLOW_CLEAN_UP: &str = "sleep 1.8 && touch cleaned-up";

#[tokio::test]
async fn quitting_gives_a_script_the_configured_time_to_finish() {
    let lab = Lab::new();
    let script = lab.script("db", &runs_until_stopped("db", SLOW_CLEAN_UP));
    lab.pm.spawn(&script, lab.cwd()).await.unwrap();
    assert!(wait_until(|| lab.has("db.ready")).await);
    let mut config = lab.config(vec![script]);
    config.settings.shutdown_timeout_ms = 5000;

    stop_all_scripts(&lab.state(config), &lab.pm).await;

    assert!(lab.has("cleaned-up"), "the script was cut off");
}

#[tokio::test]
async fn quitting_gives_a_script_in_a_terminal_the_configured_time_to_finish() {
    let lab = Lab::new();
    let script = lab.script("db", &runs_until_stopped("db", SLOW_CLEAN_UP));
    let mut config = lab.config(vec![script]);
    config.settings.shutdown_timeout_ms = 5000;
    let state = lab.state(config);
    start_in_terminal(&lab, &state, "db").await.unwrap();
    assert!(wait_until(|| lab.has("db.ready")).await);

    stop_all_scripts(&state, &lab.pm).await;

    assert!(lab.has("cleaned-up"), "the script was cut off");
}

/// `a & wait`, `a | b` and `./run.sh` are led by a shell that ends as soon as it is told to stop.
fn behind_a_shell(program: &str) -> String {
    format!("( {program} ) & wait")
}

#[tokio::test]
async fn quitting_waits_for_a_program_whose_shell_ends_first() {
    let lab = Lab::new();
    let program = runs_until_stopped("db", SLOW_CLEAN_UP);
    let script = lab.script("db", &behind_a_shell(&program));
    lab.pm.spawn(&script, lab.cwd()).await.unwrap();
    assert!(wait_until(|| lab.has("db.ready")).await);
    let mut config = lab.config(vec![script]);
    config.settings.shutdown_timeout_ms = 5000;

    stop_all_scripts(&lab.state(config), &lab.pm).await;

    assert!(lab.has("cleaned-up"), "procman did not wait for it");
}

/// Adds a line to `alive` every 0.05 s and cannot be told to stop. Ends by itself after some 20 s.
const DEAF: &str = "trap '' TERM HUP; for i in {1..400}; do echo >> alive; sleep 0.05; done";

/// Nobody would end it later: procman does not list it any more.
#[tokio::test]
async fn quitting_ends_a_program_that_ignores_the_signal_after_its_shell_has_ended() {
    for in_terminal in [false, true] {
        let lab = Lab::new();
        let script = lab.script("worker", &behind_a_shell(DEAF));
        let state = lab.state(lab.config(vec![script.clone()]));
        if in_terminal {
            start_in_terminal(&lab, &state, "worker").await.unwrap();
        } else {
            lab.pm.spawn(&script, lab.cwd()).await.unwrap();
        }
        assert!(wait_until(|| lab.has("alive")).await);

        let alive = lab.dir.path().join("alive");
        let lines = || std::fs::read(&alive).unwrap().len();
        let before = lines();

        stop_all_scripts(&state, &lab.pm).await;

        // Not measured with a clock, because a busy computer slows both down.
        assert!(lines() - before < 120, "it got far more than 1.5 s");
        std::fs::remove_file(&alive).unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!lab.has("alive"), "left behind, in_terminal: {in_terminal}");
    }
}

/// The question names this number. A script that has given up is only there for its log.
#[tokio::test]
async fn quitting_asks_about_what_runs_piped_and_in_a_terminal() {
    let lab = Lab::new();
    let state = lab.state(lab.config(vec![lab.script("terminal", "sleep 30")]));
    start_in_terminal(&lab, &state, "terminal").await.unwrap();
    for (id, command) in [("piped", "sleep 30"), ("given-up", "exit 1")] {
        let script = lab.script(id, command);
        lab.pm.spawn(&script, lab.cwd()).await.unwrap();
    }
    assert!(wait_until(|| lab.pm.has_given_up("given-up")).await);

    assert_eq!(lab.pm.running_count(), 2);
}

/// Only a stop waits for the rest: a script may be there to start something and be done.
#[tokio::test]
async fn a_script_that_ends_by_itself_is_over_while_something_it_started_goes_on() {
    let lab = Lab::new();
    let helper = "touch helper.ready; sleep 5; touch helper.done";
    let script = lab.script("setup", &format!("( {helper} ) & sleep 0.3"));
    lab.pm.spawn(&script, lab.cwd()).await.unwrap();
    assert!(wait_until(|| lab.has("helper.ready")).await);

    assert!(wait_until(|| !lab.pm.is_live("setup")).await);
    assert!(!lab.has("helper.done"));
}

/// It has not got the signal that ended the script.
#[tokio::test]
async fn quitting_gives_a_daemon_that_left_the_script_the_configured_time_to_finish() {
    let lab = Lab::new();
    let extra = "STAND_IN_BEHIND=daemon STAND_IN_CLEANS_UP=1";
    let daemon = server_command(&lab.report("db"), extra);
    let script = lab.script("db", &format!("{daemon}; sleep 30"));
    lab.pm.spawn(&script, lab.cwd()).await.unwrap();
    lab.server("db").await;
    let mut config = lab.config(vec![script]);
    config.settings.shutdown_timeout_ms = 5000;

    stop_all_scripts(&lab.state(config), &lab.pm).await;

    assert!(lab.has("cleaned-up"), "the daemon was cut off");
}

#[tokio::test]
async fn stopping_a_script_ends_its_daemon_even_if_that_ignores_the_signal() {
    let lab = Lab::new();
    let extra = "trap '' TERM; STAND_IN_BEHIND=daemon";
    let daemon = server_command(&lab.report("daemon"), extra);
    let build = lab.script("build", &format!("({daemon}); sleep 30"));
    lab.pm.spawn(&build, lab.cwd()).await.unwrap();
    let daemon = lab.server("daemon").await;

    lab.pm.kill("build").await.unwrap();

    assert!(daemon.goes_down().await, "nobody would end it later");
}

/// Quit at some `moment` of a stop that has more time than is configured.
async fn quit_during_a_stop(moment: fn(&Lab) -> bool) {
    let lab = Lab::new();
    let script = start_with_a_daemon_that_cleans_up(&lab, str::to_string).await;
    let mut config = lab.config(vec![script]);
    config.settings.shutdown_timeout_ms = 250;
    let state = lab.state(config);

    let pm = lab.pm.clone();
    let stop = tokio::spawn(async move { pm.kill_with_timeout("db", 5000).await });
    assert!(wait_until(|| moment(&lab)).await);
    assert!(lab.pm.is_stopping(), "the window must wait for it");
    stop_all_scripts(&state, &lab.pm).await;

    assert_eq!(cleaned_up(&lab), [true, true]);
    stop.await.unwrap().unwrap();
    assert!(!lab.pm.is_stopping());
}

fn the_script_cleans_up(lab: &Lab) -> bool {
    lab.has("db.stopping")
}

fn only_the_daemon_is_left(lab: &Lab) -> bool {
    !lab.pm.is_live("db")
}

/// Many programs take a second signal as "right now": `docker compose up`, servers that use
/// `process.once`. Here, the script and its daemon do.
#[tokio::test(flavor = "multi_thread")]
async fn quitting_does_not_cut_short_a_stop_that_is_under_way() {
    quit_during_a_stop(the_script_cleans_up).await;
}

/// Nobody would end it later.
#[tokio::test(flavor = "multi_thread")]
async fn quitting_waits_for_a_stop_that_still_has_to_end_a_daemon() {
    quit_during_a_stop(only_the_daemon_is_left).await;
}

/// Such as a phone that has lost its connection. A later stop cannot make up for it: once the
/// shell has ended, nothing leads to the daemon any more.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_is_carried_out_even_if_whoever_asked_for_it_is_gone() {
    let lab = Lab::new();
    start_with_a_daemon_that_cleans_up(&lab, behind_a_shell).await;

    let before_the_daemon_is_told = wait_until(|| lab.has("db.stopping"));
    tokio::select! {
        _ = lab.pm.kill_with_timeout("db", 5000) => {}
        _ = before_the_daemon_is_told => {}
    }

    assert!(wait_until(|| cleaned_up(&lab) == [true, true]).await);
}

fn group_all(scripts: &[&str]) -> Group {
    let member = |id: &&str| GroupMember {
        project_id: "lab".into(),
        script_id: id.to_string(),
    };
    Group {
        id: "all".into(),
        name: "all".into(),
        members: scripts.iter().map(member).collect(),
    }
}

/// What the next launch would find if procman ended now.
struct NextLaunch {
    scripts: Vec<String>,
    offered: Vec<String>,
}

impl NextLaunch {
    async fn of(lab: &Lab, state: &AppState) -> Self {
        let saved = ConfigStore::load(&state.config_path).unwrap();
        let scripts = saved.projects.into_iter().flat_map(|p| p.scripts);
        Self {
            scripts: scripts.map(|s| s.id).collect(),
            offered: lab.pm.runtime_store().snapshot().await.last_running,
        }
    }
}

/// The first is while `command` waits for `slow` to stop. Then the user starts `db` again, and
/// the second is when the command is over. `slow` and `web` depend on `db`.
async fn next_launches(command: &'static str, args: serde_json::Value) -> [NextLaunch; 2] {
    let lab = Arc::new(Lab::new());
    let db = lab.script("db", "sleep 30");
    let until_told = "until [ -e go ]; do sleep 0.02; done";
    let mut slow = lab.script("slow", &runs_until_stopped("slow", until_told));
    let mut web = lab.script("web", "sleep 30");
    slow.depends_on = vec!["db".into()];
    web.depends_on = vec!["db".into()];
    for script in [&db, &slow, &web] {
        lab.pm.spawn(script, lab.cwd()).await.unwrap();
    }
    assert!(wait_until(|| lab.has("slow.ready")).await);
    let mut config = lab.config(vec![db.clone(), slow, web]);
    config.settings.shutdown_timeout_ms = 10_000;
    config.groups = vec![group_all(&["db", "web", "slow"])];
    ConfigStore::save(&config, &lab.dir.path().join("config.yaml")).unwrap();
    let state = Arc::new(lab.state(config));

    let (page, its_state) = (Arc::clone(&lab), Arc::clone(&state));
    let stop =
        tokio::task::spawn_blocking(move || call_from_page(&page, &its_state, command, args));
    assert!(wait_until(|| lab.has("slow.stopping")).await);
    let meanwhile = NextLaunch::of(&lab, &state).await;
    lab.pm.spawn(&db, lab.cwd()).await.unwrap();
    std::fs::write(lab.dir.path().join("go"), "").unwrap();

    stop.await.unwrap();
    [meanwhile, NextLaunch::of(&lab, &state).await]
}

/// Not only when the stop is over: procman may quit, or a phone hang up, before that.
#[tokio::test(flavor = "multi_thread")]
async fn a_script_that_is_told_to_stop_is_not_offered_at_the_next_launch() {
    let (one, with_dependents, group) = tokio::join!(
        next_launches("kill_process", json!({ "scriptId": "slow" })),
        next_launches("stop_script_graceful", json!({ "scriptId": "db" })),
        next_launches("stop_group", json!({ "id": "all" })),
    );
    assert_eq!(one.map(|next| next.offered), [["db", "web"]; 2]);
    assert_eq!(with_dependents.map(|next| next.offered), [[""; 0]; 2]);
    assert_eq!(group.map(|next| next.offered), [[""; 0]; 2]);
}

/// The terminal view has a Stop button of its own.
#[tokio::test]
async fn a_script_that_is_stopped_in_its_terminal_is_not_offered_at_the_next_launch() {
    let lab = Lab::new();
    let state = lab.state(lab.config(vec![lab.script("web", "sleep 30")]));
    let terminal = start_in_terminal(&lab, &state, "web").await.unwrap();
    let offered = async || lab.pm.runtime_store().snapshot().await.last_running;
    assert_eq!(offered().await, ["web"]);

    terminal.stop(&lab).await.unwrap();

    assert!(!lab.pm.is_live("web"));
    assert_eq!(offered().await, [""; 0]);
}

#[tokio::test]
async fn a_script_that_is_stopped_in_its_terminal_gets_time_to_finish() {
    let lab = Lab::new();
    let script = runs_until_stopped("web", "sleep 0.7 && touch cleaned-up");
    let state = lab.state(lab.config(vec![lab.script("web", &script)]));
    let terminal = start_in_terminal(&lab, &state, "web").await.unwrap();
    assert!(wait_until(|| lab.has("web.ready")).await);

    terminal.stop(&lab).await.unwrap();

    assert!(lab.has("cleaned-up"), "the script was cut off");
}

/// Its Restart button stops the script, too, but only to start it again.
#[tokio::test]
async fn a_script_whose_restart_in_its_terminal_fails_is_offered_at_the_next_launch() {
    let lab = Lab::new();
    let state = lab.state(lab.config(vec![lab.script("web", "sleep 30")]));
    let terminal = start_in_terminal(&lab, &state, "web").await.unwrap();
    let gone = lab.dir.path().join("gone").display().to_string();
    state.config.lock().await.projects[0].path = gone;

    let restarted = terminal.restart("web", &lab, &state).await;

    assert!(restarted.is_err(), "there is no folder to run in");
    assert!(!lab.pm.is_live("web"), "it runs on without its terminal");
    let offered = lab.pm.runtime_store().snapshot().await.last_running;
    assert_eq!(offered, ["web"]);
}

/// The start puts the script into that list after the stop has taken it out. `then` happens to
/// whoever asked for the stop.
async fn stop_while_it_starts(then: fn(&JoinHandle<Result<(), String>>)) {
    let lab = Lab::new();
    let list = lab.pm.runtime_store();
    let saving = list.being_saved().await;

    let (pm, again) = (lab.pm.clone(), lab.pm.clone());
    let stop = tokio::spawn(async move { pm.stop_for_good("api", 1000).await });
    tokio::task::yield_now().await;
    let (script, cwd) = (lab.script("api", "sleep 30"), lab.cwd());
    let start = tokio::spawn(async move { again.spawn(&script, cwd).await });
    assert!(wait_until(|| lab.pm.is_live("api")).await);
    then(&stop);
    drop(saving);

    start.await.unwrap().unwrap();
    assert!(wait_until(|| !lab.pm.is_live("api")).await, "still running");
    let not_offered = async {
        while !list.snapshot().await.last_running.is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let waited = tokio::time::timeout(Duration::from_secs(5), not_offered).await;
    assert!(waited.is_ok(), "offered at the next launch");
}

#[tokio::test]
async fn a_script_that_is_stopped_while_it_starts_is_not_offered_at_the_next_launch() {
    stop_while_it_starts(|_| {}).await;
}

/// Such as a phone that has lost its connection.
#[tokio::test]
async fn a_script_that_is_stopped_while_it_starts_stays_stopped_if_whoever_asked_is_gone() {
    stop_while_it_starts(JoinHandle::abort).await;
}

/// Its scripts are stopped, too, and procman may quit before that is over.
#[tokio::test(flavor = "multi_thread")]
async fn what_is_deleted_is_gone_at_the_next_launch() {
    let (script, project) = tokio::join!(
        next_launches("delete_script", json!({ "projectId": "lab", "id": "slow" })),
        next_launches("delete_project", json!({ "id": "lab" })),
    );
    for next in &script {
        assert_eq!(next.scripts, ["db", "web"]);
        assert_eq!(next.offered, ["db", "web"]);
    }
    assert_eq!(project.each_ref().map(|next| &next.scripts), [&[""; 0]; 2]);
    assert_eq!(project[1].offered, ["db"], "only what was started again");
}

/// What the page gets for `command` at some `moment` of a stop.
async fn ask_during_a_stop(
    command: &'static str,
    declares_the_port: bool,
    moment: fn(&Lab) -> bool,
) -> serde_json::Value {
    let lab = Lab::new();
    let mut script = start_with_a_daemon_that_cleans_up(&lab, str::to_string).await;
    script.command = "sleep 30".into();
    if declares_the_port {
        script.ports.push(port(lab.server("db").await.port));
    }
    let state = Arc::new(lab.state(lab.config(vec![script])));

    let pm = lab.pm.clone();
    let stop = tokio::spawn(async move { pm.kill_with_timeout("db", 5000).await });
    assert!(wait_until(|| moment(&lab)).await);
    // The page also looks at the ports, and what it sees is kept for a moment.
    let look = tokio::spawn(async {
        loop {
            let _ = list_ports().await;
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    });
    let db = json!({ "projectId": "lab", "scriptId": "db" });
    let answer = call_from_page(&lab, &state, command, db);

    look.abort();
    assert_eq!(cleaned_up(&lab), [true, true], "{command} did not wait");
    stop.await.unwrap().unwrap();
    answer
}

/// Its daemon holds the port until then. That is no conflict with somebody else.
#[tokio::test(flavor = "multi_thread")]
async fn a_start_waits_for_a_stop_that_is_under_way() {
    let ask = |command, declares_the_port, moment| {
        tokio::spawn(ask_during_a_stop(command, declares_the_port, moment))
    };
    let (early, late, with_a_port, conflicts) = tokio::join!(
        ask("spawn_process", false, the_script_cleans_up),
        ask("spawn_process", false, only_the_daemon_is_left),
        ask("spawn_process", true, only_the_daemon_is_left),
        ask("check_port_conflicts", true, only_the_daemon_is_left),
    );
    for started in [early, late, with_a_port] {
        assert!(started.unwrap().is_number());
    }
    assert_eq!(conflicts.unwrap(), json!([]));
}

/// The script and its daemon each need a moment to finish once they are told to stop. `shape`
/// says how the script starts its program.
async fn start_with_a_daemon_that_cleans_up(lab: &Lab, shape: fn(&str) -> String) -> Script {
    let extra = "STAND_IN_BEHIND=daemon STAND_IN_CLEANS_UP=1";
    let daemon = server_command(&lab.report("db"), extra);
    let program = runs_until_stopped("db", "sleep 0.5 && touch program-cleaned-up");
    let script = lab.script("db", &format!("{daemon}; {}", shape(&program)));
    lab.pm.spawn(&script, lab.cwd()).await.unwrap();
    lab.server("db").await;
    assert!(wait_until(|| lab.has("db.ready")).await);
    script
}

fn cleaned_up(lab: &Lab) -> [bool; 2] {
    ["program-cleaned-up", "cleaned-up"].map(|file| lab.has(file))
}

/// Refusing the start must not cut the stop short.
#[tokio::test]
async fn a_start_while_quitting_does_not_take_time_away_from_the_script() {
    let lab = Lab::new();
    let script = lab.script("db", &runs_until_stopped("db", SLOW_CLEAN_UP));
    lab.pm.spawn(&script, lab.cwd()).await.unwrap();
    assert!(wait_until(|| lab.has("db.ready")).await);
    let mut config = lab.config(vec![script.clone()]);
    config.settings.shutdown_timeout_ms = 5000;
    let state = lab.state(config);

    let starts = async {
        assert!(wait_until(|| lab.has("db.stopping")).await);
        tokio::join!(
            async { lab.pm.spawn(&script, lab.cwd()).await.is_err() },
            async { start_in_terminal(&lab, &state, "db").await.is_err() },
            async {
                let restart = lab.pm.restart_with_timeout(&script, lab.cwd(), 5000);
                restart.await.is_err()
            },
        )
    };
    let ((), refused) = tokio::join!(stop_all_scripts(&state, &lab.pm), starts);

    assert_eq!(refused, (true, true, true));
    assert!(lab.has("cleaned-up"), "the script was cut off");
}

/// Most dev servers never read what is typed, and a terminal takes in only about 1 KB of lines.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quitting_works_while_a_program_does_not_read_what_is_typed() {
    let lab = Lab::new();
    let web = lab.script("web", "sleep 30; touch ended-by-itself");
    let state = lab.state(lab.config(vec![web]));
    let terminal = start_in_terminal(&lab, &state, "web").await.unwrap();
    for _ in 0..3 {
        let terminal = terminal.clone();
        tokio::spawn(async move { terminal.type_in(&"a pasted line\n".repeat(200)) });
    }
    // Not with tokio's timers: they stand still if typing blocks its threads.
    std::thread::sleep(Duration::from_millis(200));

    stop_all_scripts(&state, &lab.pm).await;

    assert!(
        !lab.has("ended-by-itself"),
        "quitting waits until the program reads"
    );
}

/// One after the other would add up the stop times and hold up a log-out.
#[tokio::test]
async fn quitting_stops_all_scripts_at_the_same_time() {
    let lab = Lab::new();
    // Each one finishes only after the other one was told to stop, too.
    let waits_for = |id: &str, other: &str| {
        let clean_up =
            format!("until [ -e {other}.stopping ]; do sleep 0.05; done; touch {id}.done");
        lab.script(id, &runs_until_stopped(id, &clean_up))
    };
    let web = waits_for("web", "api");
    let api = waits_for("api", "web");
    for script in [&web, &api] {
        lab.pm.spawn(script, lab.cwd()).await.unwrap();
    }
    assert!(wait_until(|| lab.has("web.ready") && lab.has("api.ready")).await);

    stop_all_scripts(&lab.state(lab.config(vec![web, api])), &lab.pm).await;

    let finished = (lab.has("web.done"), lab.has("api.done"));
    assert_eq!(finished, (true, true), "one had to wait for the other");
}

// ---- Output ---------------------------------------------------------------------------------

#[tokio::test]
async fn what_is_typed_reaches_the_program_in_order() {
    let lab = Lab::new();
    let ask = lab.script("ask", "read line; echo $line > answer");
    let state = lab.state(lab.config(vec![ask]));
    let terminal = start_in_terminal(&lab, &state, "ask").await.unwrap();

    for typed in ["he", "llo", "\n"] {
        terminal.type_in(typed);
    }

    let answer = lab.dir.path().join("answer");
    assert!(wait_until(|| std::fs::read_to_string(&answer).is_ok_and(|a| a == "hello\n")).await);
}

#[tokio::test]
async fn output_that_is_not_utf8_is_shown_and_the_script_runs_on() {
    let lab = Lab::new();
    let print = r"printf 'caf\xe9\n'; printf 'dos\r\n'; sleep 0.2; echo next";
    let script = lab.script(
        "legacy",
        &format!("{print}; ({print}) >&2; touch reached-end; sleep 30"),
    );

    lab.pm.spawn(&script, lab.cwd()).await.unwrap();

    let shown = |stream| -> Vec<String> {
        let lines = lab.pm.log_tail("legacy", 100).into_iter();
        let lines = lines.filter(|line| line.stream == stream);
        lines.map(|line| line.text).collect()
    };
    wait_until(|| lab.has("reached-end") && shown(LogStream::Stderr).len() == 3).await;
    assert_eq!(shown(LogStream::Stdout), ["caf\u{fffd}", "dos", "next"]);
    assert_eq!(shown(LogStream::Stderr), ["caf\u{fffd}", "dos", "next"]);
    assert!(lab.has("reached-end") && lab.pm.is_live("legacy"));
}

#[tokio::test]
async fn output_that_is_not_utf8_is_shown_in_a_terminal_and_the_script_runs_on() {
    let lab = Lab::new();
    let print = r"printf 'caf\xe9\n'; sleep 0.2; echo next; sleep 30";
    let state = lab.state(lab.config(vec![lab.script("legacy", print)]));

    let terminal = start_in_terminal(&lab, &state, "legacy").await.unwrap();

    let shows = |text| terminal.shown().contains(text);
    assert!(wait_until(|| shows("caf\u{fffd}\r\nnext\r\n")).await);
    assert!(lab.pm.is_live("legacy"));
}

// ---- Automatic restart ----------------------------------------------------------------------

/// How long the scripts below wait before they restart.
const BACKOFF_MS: u32 = 500;

/// Counts its starts in a file and crashes, until it was started `crashes` + 1 times.
fn crashes(lab: &Lab, crashes: usize) -> Script {
    let mut script = lab.script(
        "api",
        &format!("echo start >> starts; [ $(wc -l < starts) -gt {crashes} ] && sleep 30; exit 1"),
    );
    script.auto_restart_policy = Some(AutoRestartPolicy {
        enabled: true,
        max_retries: 5,
        backoff_ms: BACKOFF_MS,
        jitter_ms: 0,
    });
    script
}

fn starts(lab: &Lab) -> usize {
    let log = std::fs::read_to_string(lab.dir.path().join("starts"));
    log.map_or(0, |log| log.lines().count())
}

/// Start a script that always crashes, and wait until it waits for its restart.
async fn wait_for_restart(lab: &Lab) {
    lab.pm.spawn(&crashes(lab, 99), lab.cwd()).await.unwrap();
    assert!(wait_until(|| starts(lab) == 1 && !lab.pm.is_live("api")).await);
}

/// A restart that was due has happened when this returns, however slow the machine is: another
/// script that crashes only now has restarted by then.
async fn past_the_backoff() {
    let other = Lab::new();
    other
        .pm
        .spawn(&crashes(&other, 1), other.cwd())
        .await
        .unwrap();
    assert!(wait_until(|| starts(&other) == 2).await);
}

#[tokio::test]
async fn a_crashed_script_restarts() {
    let lab = Lab::new();
    lab.pm.spawn(&crashes(&lab, 1), lab.cwd()).await.unwrap();

    assert!(wait_until(|| starts(&lab) == 2).await);
    assert!(lab.pm.is_live("api"));
}

/// The signal ends it, but a crash would bring a notification and an automatic restart.
#[tokio::test]
async fn a_running_script_that_is_stopped_has_not_crashed() {
    let lab = Lab::new();
    lab.pm.spawn(&crashes(&lab, 0), lab.cwd()).await.unwrap();
    assert!(wait_until(|| starts(&lab) == 1).await);

    lab.pm.kill("api").await.unwrap();

    assert_eq!(lab.statuses(), ["running", "stopped"]);
    past_the_backoff().await;
    assert_eq!(starts(&lab), 1);
}

/// Or a build would run over and over.
#[tokio::test]
async fn a_script_that_has_done_its_work_is_not_restarted() {
    let lab = Lab::new();
    let mut build = crashes(&lab, 99);
    build.command = "echo start >> starts".into();

    lab.pm.spawn(&build, lab.cwd()).await.unwrap();

    assert!(wait_until(|| starts(&lab) == 1 && !lab.pm.is_live("api")).await);
    past_the_backoff().await;
    assert_eq!(starts(&lab), 1);
}

/// How often a script starts that crashes and, while it waits for its restart, is stopped by
/// `command`.
async fn starts_despite(command: &str, args: serde_json::Value) -> usize {
    let lab = Lab::new();
    wait_for_restart(&lab).await;
    let mut config = lab.config(vec![crashes(&lab, 99)]);
    config.groups = vec![group_all(&["api"])];

    call_from_page(&lab, &Arc::new(lab.state(config)), command, args);

    past_the_backoff().await;
    starts(&lab)
}

#[tokio::test]
async fn a_script_that_waits_for_its_restart_can_be_stopped_in_every_way() {
    let api = json!({ "scriptId": "api" });
    let started = tokio::join!(
        starts_despite("kill_process", api.clone()),
        starts_despite("stop_script_graceful", api.clone()),
        starts_despite("dismiss_process", api),
        starts_despite("stop_group", json!({ "id": "all" })),
        starts_despite("delete_script", json!({ "projectId": "lab", "id": "api" })),
        starts_despite("delete_project", json!({ "id": "lab" })),
    );
    assert_eq!(started, (1, 1, 1, 1, 1, 1));
}

/// "Stop all" cannot tell a script that waits for its restart from one that has given up.
#[tokio::test]
async fn stopping_a_script_that_has_given_up_leaves_it_as_it_is() {
    let lab = Lab::new();
    let script = lab.script("api", "echo the reason; exit 3");
    lab.pm.spawn(&script, lab.cwd()).await.unwrap();
    assert!(wait_until(|| !lab.pm.is_live("api")).await);

    let state = Arc::new(lab.state(lab.config(vec![script])));
    call_from_page(&lab, &state, "kill_process", json!({ "scriptId": "api" }));

    let log = lab.pm.log_tail("api", 10).into_iter().map(|line| line.text);
    assert_eq!(log.collect::<Vec<_>>(), ["the reason"]);
    assert_eq!(
        lab.pm.runtime_store().snapshot().await.last_running,
        ["api"]
    );
}

/// It fails because another member is stopped first, such as its database.
#[tokio::test(flavor = "multi_thread")]
async fn a_member_that_gives_up_during_a_group_stop_is_stopped_like_the_others() {
    let lab = Arc::new(Lab::new());
    let until_told = "until [ -e go ]; do sleep 0.02; done";
    let db = lab.script("db", &runs_until_stopped("db", until_told));
    let mut api = crashes(&lab, 99);
    api.command = "until [ -e db.stopping ]; do sleep 0.02; done; exit 1".into();
    api.auto_restart_policy.as_mut().unwrap().max_retries = 1;
    for script in [&db, &api] {
        lab.pm.spawn(script, lab.cwd()).await.unwrap();
    }
    assert!(wait_until(|| lab.has("db.ready")).await);
    let mut config = lab.config(vec![db, api]);
    config.settings.shutdown_timeout_ms = 10_000;
    config.groups = vec![group_all(&["api", "db"])];
    let state = Arc::new(lab.state(config));

    let page = Arc::clone(&lab);
    let all = json!({ "id": "all" });
    let stop =
        tokio::task::spawn_blocking(move || call_from_page(&page, &state, "stop_group", all));
    assert!(wait_until(|| lab.pm.has_given_up("api")).await);
    std::fs::write(lab.dir.path().join("go"), "").unwrap();
    stop.await.unwrap();

    let left = lab.pm.list().into_iter().map(|run| (run.id, run.status));
    assert_eq!(left.collect::<Vec<_>>(), []);
    let offered = lab.pm.runtime_store().snapshot().await.last_running;
    assert_eq!(offered, [""; 0]);
}

#[tokio::test]
async fn dismissing_leaves_a_running_script_alone() {
    let lab = Lab::new();
    let script = lab.script("api", "sleep 30");
    lab.pm.spawn(&script, lab.cwd()).await.unwrap();

    lab.pm.dismiss("api");

    assert!(lab.pm.is_live("api"));
}

/// The restart that was waiting before the manual start must not come back after the stop.
#[tokio::test]
async fn stopping_a_script_started_by_hand_while_it_waited_keeps_it_stopped() {
    let lab = Lab::new();
    wait_for_restart(&lab).await;
    lab.pm
        .spawn(&lab.script("api", "sleep 30"), lab.cwd())
        .await
        .unwrap();

    lab.pm.kill("api").await.unwrap();

    past_the_backoff().await;
    assert_eq!(starts(&lab), 1);
}

/// The same with a start in a terminal, which ends by itself.
#[tokio::test]
async fn a_run_in_a_terminal_replaces_the_restart_that_was_waiting() {
    let lab = Lab::new();
    wait_for_restart(&lab).await;
    let state = lab.state(lab.config(vec![lab.script("api", "true")]));
    start_in_terminal(&lab, &state, "api").await.unwrap();
    assert!(wait_until(|| !lab.pm.is_live("api")).await);

    past_the_backoff().await;
    assert_eq!(starts(&lab), 1);
}

/// A script has one run at a time, however it is started. As a server with a fixed port does,
/// this one gives up while another one is there.
#[tokio::test]
async fn a_run_in_a_terminal_replaces_the_one_that_is_running() {
    let lab = Lab::new();
    let run = runs_until_stopped("db", "rmdir port");
    let script = lab.script("db", &format!("mkdir port || exit 1; {run}"));
    lab.pm.spawn(&script, lab.cwd()).await.unwrap();
    assert!(wait_until(|| lab.has("db.ready")).await);
    std::fs::remove_file(lab.dir.path().join("db.ready")).unwrap();

    let state = lab.state(lab.config(vec![script]));
    start_in_terminal(&lab, &state, "db").await.unwrap();

    assert!(lab.has("db.stopping"), "the first run must be stopped");
    assert!(
        wait_until(|| lab.has("db.ready")).await,
        "nothing runs now: the new run started before the first one was gone"
    );
    assert!(lab.pm.is_live("db"));
}

/// Do `action` while another start of `api` is just being made, for example an automatic restart.
/// Whether it waited for that.
async fn waits_for_a_start(lab: &Lab, action: impl Future<Output = ()>) -> bool {
    // An action that does not wait must be through before the start is, even on a busy computer.
    // Ending a run would take it too long.
    lab.pm.kill("api").await.unwrap();
    let finished = Cell::new(false);
    let start = async {
        let _claim = lab.pm.claim_start("api").await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        finished.set(true);
    };
    let action = async {
        action.await;
        finished.get()
    };
    tokio::join!(start, action).1
}

/// A restart must not be refused because of it, a terminal must not start a second run, and
/// quitting must not leave its program behind.
#[tokio::test]
async fn restarting_opening_a_terminal_and_quitting_wait_for_a_start_that_is_under_way() {
    let lab = Lab::new();
    let script = lab.script("api", "sleep 30");
    let state = lab.state(lab.config(vec![script.clone()]));

    let restart = async {
        let restart = lab.pm.restart_with_timeout(&script, lab.cwd(), 1000);
        restart.await.unwrap();
    };
    assert!(waits_for_a_start(&lab, restart).await, "restart");
    let terminal = async {
        start_in_terminal(&lab, &state, "api").await.unwrap();
    };
    assert!(waits_for_a_start(&lab, terminal).await, "terminal");
    let quit = stop_all_scripts(&state, &lab.pm);
    assert!(waits_for_a_start(&lab, quit).await, "quit");
}

/// It looks idle meanwhile, for example after "Start all" in the restore dialog.
#[tokio::test(flavor = "multi_thread")]
async fn a_script_that_is_started_again_while_it_waits_for_another_one_starts_once() {
    let lab = Arc::new(Lab::new());
    let db = lab.script("db", "sleep 30");
    let mut api = lab.script("api", "sleep 30");
    api.depends_on = vec![db.id.clone()];
    let state = Arc::new(lab.state(lab.config(vec![db.clone(), api])));
    let start = || {
        let (page, state) = (Arc::clone(&lab), Arc::clone(&state));
        let api = json!({ "projectId": "lab", "scriptId": "api" });
        tokio::task::spawn_blocking(move || call_from_page(&page, &state, "spawn_process", api))
    };

    // Each looks at the other script every 0.5 s, and here not at the same time.
    let first = start();
    tokio::time::sleep(Duration::from_millis(250)).await;
    let second = start();
    tokio::time::sleep(Duration::from_millis(350)).await;
    assert!(!lab.pm.is_live("api"), "what it needs is not there yet");
    lab.pm.spawn(&db, lab.cwd()).await.unwrap();

    assert_eq!(first.await.unwrap(), second.await.unwrap(), "the same run");
}

#[tokio::test]
async fn a_crashed_script_that_needs_another_one_can_be_started_again() {
    let lab = Lab::new();
    let db = lab.script("db", "sleep 30");
    let mut api = crashes(&lab, 1);
    api.auto_restart_policy = None;
    api.depends_on = vec![db.id.clone()];
    for script in [&db, &api] {
        lab.pm.spawn(script, lab.cwd()).await.unwrap();
    }
    assert!(wait_until(|| lab.pm.has_given_up("api")).await);

    let state = Arc::new(lab.state(lab.config(vec![db, api])));
    let api = json!({ "projectId": "lab", "scriptId": "api" });
    call_from_page(&lab, &state, "spawn_process", api);

    assert!(wait_until(|| starts(&lab) == 2).await);
    assert!(lab.pm.is_live("api"));
}

/// For example by a double click. The second one waits, and then finds the first.
#[tokio::test(flavor = "multi_thread")]
async fn a_terminal_that_is_opened_twice_at_once_is_one_terminal() {
    let lab = Lab::new();
    let state = Arc::new(lab.state(lab.config(vec![lab.script("api", "sleep 30")])));
    let terminals = PtyManager::new(UiEvents::none());
    let open = || {
        let (terminals, state, pm) = (terminals.clone(), Arc::clone(&state), lab.pm.clone());
        tokio::spawn(async move {
            let opened = terminals.start_script("lab".into(), "api".into(), 80, 24, &state, &pm);
            opened.await.unwrap().id
        })
    };

    let (first, second) = tokio::join!(open(), open());

    assert_eq!(first.unwrap(), second.unwrap());
}

#[tokio::test]
async fn turning_auto_restart_off_cancels_the_restart_that_is_waiting() {
    let lab = Lab::new();
    wait_for_restart(&lab).await;
    let state = Arc::new(lab.state(lab.config(vec![crashes(&lab, 99)])));

    let off = json!({ "autoRestart": false, "autoRestartPolicy": null });
    save_in_editor(&lab, &state, "api", off);

    past_the_backoff().await;
    assert_eq!(starts(&lab), 1);
}

/// Save another auto-restart setting for a script while it runs. After that it crashes, each time
/// it is started. Returns how often it was started when procman has given it up.
async fn starts_after_saving(
    before: (bool, Option<AutoRestartPolicy>),
    now: serde_json::Value,
) -> usize {
    let lab = Lab::new();
    let mut script = crashes(&lab, 99);
    script.command = format!(
        "until [ -e crash ]; do sleep 0.05; done; {}",
        script.command
    );
    (script.auto_restart, script.auto_restart_policy) = before;
    let state = Arc::new(lab.state(lab.config(vec![script.clone()])));
    lab.pm.spawn(&script, lab.cwd()).await.unwrap();

    save_in_editor(&lab, &state, "api", now);
    std::fs::write(lab.dir.path().join("crash"), "").unwrap();

    starts_before_giving_up(&lab).await
}

async fn starts_before_giving_up(lab: &Lab) -> usize {
    assert!(wait_until(|| lab.pm.has_given_up("api")).await);
    starts(lab)
}

#[tokio::test]
async fn turning_auto_restart_on_or_off_counts_for_the_script_that_is_running() {
    let twice = json!({ "enabled": true, "max_retries": 2, "backoff_ms": 250, "jitter_ms": 0 });
    let policy = Some(AutoRestartPolicy::default());
    let starts = tokio::join!(
        starts_after_saving((true, None), json!({ "autoRestart": false })),
        starts_after_saving((false, policy), json!({ "autoRestartPolicy": null })),
        starts_after_saving((false, None), json!({ "autoRestartPolicy": twice })),
    );
    assert_eq!(starts, (1, 1, 3));
}

/// A script that crashes at once waits most of the time.
#[tokio::test]
async fn a_restart_policy_counts_for_the_script_that_waits_for_its_restart() {
    let lab = Lab::new();
    wait_for_restart(&lab).await;
    let state = Arc::new(lab.state(lab.config(vec![crashes(&lab, 99)])));

    let once = json!({ "enabled": true, "max_retries": 1, "backoff_ms": 250, "jitter_ms": 0 });
    save_in_editor(&lab, &state, "api", json!({ "autoRestartPolicy": once }));

    assert_eq!(starts_before_giving_up(&lab).await, 2);
}

/// Stopping a script stops the ones that depend on it, too.
#[tokio::test]
async fn stopping_a_script_stops_a_dependent_that_waits_for_its_restart() {
    let lab = Lab::new();
    wait_for_restart(&lab).await;

    lab.pm
        .stop_script_graceful_with_timeout("db", &["api".into()], 1000)
        .await
        .unwrap();

    past_the_backoff().await;
    assert_eq!(starts(&lab), 1);
}

// ---- Starting while procman quits -----------------------------------------------------------
//
// Quitting takes as long as the slowest script. What starts meanwhile would be left behind.

/// Start a script that needs a second to stop.
async fn start_slow(lab: &Lab) {
    let slow = lab.script("slow", &runs_until_stopped("slow", "sleep 1"));
    lab.pm.spawn(&slow, lab.cwd()).await.unwrap();
    assert!(wait_until(|| lab.has("slow.ready")).await);
}

#[tokio::test]
async fn no_script_restarts_while_procman_quits() {
    let lab = Lab::new();
    start_slow(&lab).await;
    wait_for_restart(&lab).await;

    stop_all_scripts(&lab.state(lab.config(vec![])), &lab.pm).await;

    past_the_backoff().await;
    assert_eq!(starts(&lab), 1);
}

#[tokio::test]
async fn no_script_starts_while_procman_quits() {
    let lab = Lab::new();
    start_slow(&lab).await;
    let state = lab.state(lab.config(vec![]));
    let start_late = async {
        assert!(wait_until(|| lab.has("slow.stopping")).await);
        let late = lab.script("late", "touch late.started; sleep 30");
        lab.pm.spawn(&late, lab.cwd()).await
    };

    let ((), late) = tokio::join!(stop_all_scripts(&state, &lab.pm), start_late);

    assert!(late.is_err());
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!lab.has("late.started"), "a script was left behind");
    assert_eq!(lab.pm.running_count(), 0);
}

/// It has to wait for the run that is there, and meanwhile procman begins to quit.
#[tokio::test]
async fn a_start_in_a_terminal_that_is_refused_leaves_nothing_behind() {
    let lab = Lab::new();
    start_slow(&lab).await;
    let state = lab.state(lab.config(vec![lab.script("slow", DEAF)]));
    let quit = async {
        assert!(wait_until(|| lab.has("slow.stopping")).await);
        stop_all_scripts(&state, &lab.pm).await;
    };

    let (started, ()) = tokio::join!(start_in_terminal(&lab, &state, "slow"), quit);

    assert!(started.is_err());
    let _ = std::fs::remove_file(lab.dir.path().join("alive"));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!lab.has("alive"), "the program is still there");
}

// ---- A project folder that is gone ----------------------------------------------------------

/// A terminal falls back to the home folder, and the command would run there.
#[tokio::test]
async fn a_script_whose_folder_is_gone_does_not_run_in_a_terminal() {
    let lab = Lab::new();
    lab.pm
        .spawn(&lab.script("clean", "sleep 30"), lab.cwd())
        .await
        .unwrap();
    let ran = lab.dir.path().join("ran");
    let clean = lab.script("clean", &format!("touch '{}'", ran.display()));
    std::fs::write(lab.dir.path().join("a-file"), "").unwrap();

    for not_a_folder in ["gone", "a-file"] {
        let path = lab.dir.path().join(not_a_folder).display().to_string();
        let mut config = lab.config(vec![clean.clone()]);
        config.projects[0].path = path.clone();

        let started = start_in_terminal(&lab, &lab.state(config), "clean").await;

        let error = started.err().expect("there is no folder to run in");
        assert!(error.contains(&path), "{error}");
    }

    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!ran.exists());
    assert!(lab.pm.is_live("clean"), "the run there was must stay");
}

/// Ending the run that is there takes a while.
#[tokio::test]
async fn a_script_whose_folder_goes_away_before_it_can_start_does_not_run_in_a_terminal() {
    let lab = Lab::new();
    let folder = lab.dir.path().join("project");
    std::fs::create_dir(&folder).unwrap();
    let path = folder.display().to_string();
    let moves_it = runs_until_stopped("clean", &format!("mv '{path}' '{path}-old'"));
    let moves_it = lab.script("clean", &moves_it);
    lab.pm.spawn(&moves_it, Some(path.clone())).await.unwrap();
    assert!(wait_until(|| folder.join("clean.ready").exists()).await);
    let ran = lab.dir.path().join("ran");
    let clean = lab.script("clean", &format!("touch '{}'", ran.display()));
    let mut config = lab.config(vec![clean]);
    config.projects[0].path = path.clone();

    let started = start_in_terminal(&lab, &lab.state(config), "clean").await;

    let error = started
        .err()
        .expect("there is no folder to run in any more");
    assert!(error.contains(&path), "{error}");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!ran.exists());
}
