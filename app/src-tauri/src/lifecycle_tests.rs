// What starting, stopping and restarting scripts does to real processes.

use crate::free_orphaned_ports;
use crate::test_support::{port, server_command, Lab};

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
    let detach = server_command(&lab.report("daemon"), "STAND_IN_DETACH=1");
    let build = lab.script("build", &format!("{detach}; sleep 30"));
    lab.pm.spawn(&build, lab.cwd()).await.unwrap();
    let daemon = lab.server("daemon").await;

    lab.pm.kill("build").await.unwrap();

    assert!(daemon.goes_down().await, "the daemon came from this script");
}

/// For example the shared adb server, which moves to "/".
#[tokio::test]
async fn stopping_a_script_leaves_a_shared_tool_it_woke_up_running() {
    let lab = Lab::new();
    let detach = server_command(&lab.report("tool"), "STAND_IN_DETACH=1");
    let build = lab.script("build", &format!("(cd / && {detach}); sleep 30"));
    lab.pm.spawn(&build, lab.cwd()).await.unwrap();
    let tool = lab.server("tool").await;

    lab.pm.kill("build").await.unwrap();

    assert!(tool.stays_up().await, "other work may depend on this tool");
}

#[tokio::test]
async fn restarting_a_script_leaves_whoever_holds_its_port_running() {
    let lab = Lab::new();
    let elsewhere = tempfile::tempdir().unwrap();
    let by_hand = lab.start_by_hand("by-hand", elsewhere.path()).await;
    let mut web = lab.script("web", "sleep 30");
    web.ports = vec![port(by_hand.port)];

    lab.pm
        .restart_with_timeout(&web, lab.cwd(), 1500)
        .await
        .unwrap();

    assert!(
        by_hand.stays_up().await,
        "procman did not start this server"
    );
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
