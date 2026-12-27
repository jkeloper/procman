// Helpers for tests that start real child processes.
//
// The dev server a script runs is played by this test binary, started again with only the
// `stand_in_server` test selected. That needs no other program on the machine, and unlike Apple's
// own binaries its environment can be read back.

use crate::events::UiEvents;
use crate::process::{ProcessManager, RuntimeStatus};
use crate::runtime_state::RuntimeStore;
use crate::state::AppState;
use crate::types::{AppConfig, PortSpec, Project, Script};
use std::net::{TcpListener, TcpStream};
use std::os::unix::process::CommandExt;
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
        TcpStream::connect(("127.0.0.1", self.port)).is_ok()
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
    /// Both are ended when the test is over, passed or not.
    servers: Mutex<Vec<u32>>,
    children: Mutex<Vec<Child>>,
}

impl Lab {
    pub(crate) fn new() -> Self {
        // Resolved, because `lsof` reports resolved folders and /var is a link on macOS.
        let temp = std::env::temp_dir().canonicalize().unwrap();
        let dir = tempfile::tempdir_in(temp).unwrap();
        let runtime = RuntimeStore::load(dir.path().join("runtime.json")).unwrap();
        Self {
            dir,
            pm: ProcessManager::new(UiEvents::none(), runtime),
            servers: Mutex::new(Vec::new()),
            children: Mutex::new(Vec::new()),
        }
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

    /// A server the user started in a terminal: procman knows nothing about it.
    pub(crate) async fn start_by_hand(&self, name: &str, cwd: &Path) -> Server {
        let child = stand_in("stand_in_server")
            .env("STAND_IN_REPORT", self.report(name))
            .current_dir(cwd)
            .spawn()
            .unwrap();
        self.children.lock().unwrap().push(child);
        self.server(name).await
    }

    /// Another procman process, running a script `id` in this folder.
    pub(crate) async fn start_other_procman(&self, id: &str) -> (u32, Server) {
        let procman = stand_in("stand_in_procman")
            .env("STAND_IN_PROCMAN", id)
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

    /// Wait for a stand-in's report, and until a port scan shows it: scans are cached briefly.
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
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let ports = crate::commands::port::list_ports().await.unwrap();
            if ports.iter().any(|p| p.pid == server.pid) {
                return server;
            }
            assert!(Instant::now() < deadline, "{name} is missing from the scan");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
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

pub(crate) async fn wait_until(mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        if Instant::now() > deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    true
}

/// Save `changes` to a script the way `updateScript` in tauri.ts does, through Tauri's own IPC.
pub(crate) fn save_in_editor(
    lab: &Lab,
    state: &Arc<AppState>,
    script_id: &str,
    changes: serde_json::Value,
) {
    let app = mock_builder()
        .enable_macos_default_menu(false)
        .manage(Arc::clone(state))
        .manage(lab.pm.clone())
        .invoke_handler(tauri::generate_handler![
            crate::commands::script::update_script
        ])
        .build(mock_context(noop_assets()))
        .unwrap();
    let window = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
        .build()
        .unwrap();
    let request = tauri::webview::InvokeRequest {
        cmd: "update_script".into(),
        callback: tauri::ipc::CallbackFn(0),
        error: tauri::ipc::CallbackFn(1),
        url: "tauri://localhost".parse().unwrap(),
        body: tauri::ipc::InvokeBody::Json(serde_json::json!({
            "projectId": "lab", "id": script_id, "patch": changes,
        })),
        headers: Default::default(),
        invoke_key: INVOKE_KEY.to_string(),
    };
    get_ipc_response(&window, request).expect("the command must succeed");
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
/// free port and writes "pid port" to that file.
#[test]
#[allow(clippy::zombie_processes)] // the detached copy is meant to outlive this process
fn stand_in_server() {
    let Some(report) = std::env::var_os("STAND_IN_REPORT").map(PathBuf::from) else {
        return;
    };
    if std::env::var_os("STAND_IN_DETACH").is_some() {
        // What a Gradle daemon does: a session of its own, adopted by launchd.
        let mut daemon = stand_in("stand_in_server");
        daemon.env_remove("STAND_IN_DETACH");
        unsafe {
            daemon.pre_exec(|| match libc::setsid() {
                -1 => Err(std::io::Error::last_os_error()),
                _ => Ok(()),
            });
        }
        daemon.spawn().unwrap();
        return;
    }
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let partial = report.with_extension("partial");
    std::fs::write(&partial, format!("{} {port}", std::process::id())).unwrap();
    std::fs::rename(&partial, &report).unwrap();
    std::thread::spawn(|| {
        std::thread::sleep(STAND_IN_LIFETIME);
        std::process::exit(0);
    });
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
    let cwd = std::env::current_dir().unwrap();
    let report = cwd.join(format!("{id}.report"));
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let lab = Lab::new();
        let script = lab.script(&id, &server_command(&report, ""));
        let cwd = Some(cwd.display().to_string());
        lab.pm.spawn(&script, cwd).await.unwrap();
        tokio::time::sleep(STAND_IN_LIFETIME).await;
    });
}
