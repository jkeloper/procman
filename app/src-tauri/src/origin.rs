// Proof of origin: which procman started a process, and for which script.
//
// Every script starts with one extra environment variable, and everything it starts inherits it.
// That is the only link left once a server detaches from the script's process tree (Gradle and
// Maven daemons), so it decides whether procman may end such a process. Working in the same folder
// or listening on the same port proves nothing: the user's own servers do both.
//
// The environment cannot be read for Apple's own binaries, for other users' processes, and for
// programs that overwrite it to change their title (nginx, PostgreSQL, Redis). They have no proof
// and are left alone; if they hold a script's port, that shows up as a port conflict.

use std::ffi::{c_int, OsString};
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;
use std::sync::OnceLock;

const STARTED_BY: &str = "PROCMAN_STARTED_BY";
/// `NODEV`, the controlling terminal of a process that has none.
const NO_TERMINAL: u32 = u32::MAX;

/// One particular process. The OS reuses pids, but not together with a start time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProcessIdentity {
    pub(crate) pid: u32,
    started_us: u64,
}

impl ProcessIdentity {
    /// `None` if there is no such process, if it has exited, or if it belongs to another user.
    pub(crate) fn of(pid: u32) -> Option<Self> {
        let info = bsd_info(pid)?;
        Some(Self {
            pid,
            started_us: info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec,
        })
    }

    fn this_process() -> Self {
        static THIS: OnceLock<ProcessIdentity> = OnceLock::new();
        *THIS.get_or_init(|| Self::of(std::process::id()).expect("own process is readable"))
    }

    pub(crate) fn is_alive(self) -> bool {
        Self::of(self.pid) == Some(self)
    }

    /// Does nothing if the process has ended, even if its pid is in use again.
    pub(crate) fn signal(self, signal: c_int) {
        if self.is_alive() {
            unsafe { libc::kill(self.pid as i32, signal) };
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Origin {
    procman: ProcessIdentity,
    pub(crate) script_id: String,
}

impl Origin {
    /// The variable that marks everything `script_id` starts as ours.
    pub(crate) fn env_for(script_id: &str) -> (&'static str, String) {
        let ProcessIdentity { pid, started_us } = ProcessIdentity::this_process();
        (STARTED_BY, format!("{pid}:{started_us}:{script_id}"))
    }

    /// What started a process, if that can be proven.
    ///
    /// Task runners like Turborepo pass on only the variables they know, so the variable of a
    /// parent counts for what runs below it. It does not if the parent is a daemon: Gradle's gives
    /// what it runs the environment of whoever asked for it, so a server without the variable was
    /// started by hand.
    pub(crate) fn of(pid: u32) -> Option<Self> {
        let parent = |pid: &u32| Some(bsd_info(*pid)?.pbi_ppid);
        let up_to_procman: Vec<u32> = std::iter::successors(Some(pid), parent)
            .take_while(|pid| *pid > 1 && *pid != std::process::id())
            .collect();
        if up_to_procman.iter().any(|pid| is_shell_job(*pid)) {
            return None;
        }
        let mut lacks_the_variable = false;
        for pid in up_to_procman {
            let args = read_args_and_env(pid).unwrap_or_default();
            if let Some(origin) = variable(&args, STARTED_BY).and_then(Self::parse) {
                return (!lacks_the_variable || !is_daemon(pid)).then_some(origin);
            }
            // Without a PATH, the environment is hidden.
            lacks_the_variable |= variable(&args, "PATH").is_some();
        }
        None
    }

    fn parse(value: &str) -> Option<Self> {
        let mut parts = value.splitn(3, ':');
        Some(Self {
            procman: ProcessIdentity {
                pid: parts.next()?.parse().ok()?,
                started_us: parts.next()?.parse().ok()?,
            },
            script_id: parts.next()?.to_string(),
        })
    }

    pub(crate) fn is_this_procman(&self) -> bool {
        self.procman == ProcessIdentity::this_process()
    }

    pub(crate) fn is_left_behind(&self) -> bool {
        !self.procman.is_alive()
    }
}

/// Whether a process was started by hand: an interactive shell gives every command a process group
/// of its own. Editors and tmux hand the environment they were started with on to such shells, so
/// there it does not tell who started something. procman's own terminal does not count; it has one
/// while it is being developed.
fn is_shell_job(pid: u32) -> bool {
    let (Some(info), Some(procman)) = (bsd_info(pid), bsd_info(std::process::id())) else {
        return false;
    };
    ![NO_TERMINAL, procman.e_tdev].contains(&info.e_tdev) && info.pbi_pgid != session_of(pid)
}

/// Whether a process has left whoever started it for good.
fn is_daemon(pid: u32) -> bool {
    bsd_info(pid).is_some_and(|info| info.pbi_ppid == 1) && session_of(pid) == pid
}

fn session_of(pid: u32) -> u32 {
    unsafe { libc::getsid(pid as c_int) as u32 }
}

/// The folder a process works in, without links. Unlike `lsof`, this does not depend on LANG.
pub(crate) fn folder_of(pid: u32) -> Option<PathBuf> {
    let info: libc::proc_vnodepathinfo = pid_info(pid, libc::PROC_PIDVNODEPATHINFO)?;
    let path = info.pvi_cdir.vip_path.as_flattened().iter();
    let path: Vec<u8> = path.map(|c| *c as u8).take_while(|c| *c != 0).collect();
    (!path.is_empty()).then(|| OsString::from_vec(path).into())
}

fn bsd_info(pid: u32) -> Option<libc::proc_bsdinfo> {
    pid_info(pid, libc::PROC_PIDTBSDINFO)
}

/// `T` is the plain C struct that belongs to `flavor`.
fn pid_info<T>(pid: u32, flavor: c_int) -> Option<T> {
    let mut info: T = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of_val(&info) as c_int;
    let read = unsafe { libc::proc_pidinfo(pid as c_int, flavor, 0, (&raw mut info).cast(), size) };
    (read == size).then_some(info)
}

/// The value of a variable in what `read_args_and_env` returns.
fn variable<'a>(args_and_env: &'a [u8], name: &str) -> Option<&'a str> {
    // Look at every string instead of skipping `argc` arguments: programs that shorten their
    // title (node, npm) blank out part of the arguments. The environment comes last.
    let value = |entry: &'a [u8]| entry.strip_prefix(name.as_bytes())?.strip_prefix(b"=");
    let entries = args_and_env.split(|byte| *byte == 0);
    std::str::from_utf8(entries.filter_map(value).next_back()?).ok()
}

/// `argc`, the executable's path, the arguments and the environment, separated by NUL bytes.
fn read_args_and_env(pid: u32) -> Option<Vec<u8>> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as c_int];
    let mut len = unsafe { libc::sysconf(libc::_SC_ARG_MAX) } as usize;
    let mut buf = vec![0u8; len];
    let failed = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as u32,
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    buf.truncate(len);
    (failed == 0).then_some(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reused_pid_is_another_process() {
        let this = ProcessIdentity::this_process();
        assert!(this.is_alive());
        let earlier = ProcessIdentity {
            started_us: this.started_us - 1,
            ..this
        };
        assert!(!earlier.is_alive());
    }

    #[test]
    fn origin_survives_the_round_trip_through_the_environment() {
        // Ids are UUIDs today, but config.yaml is hand-edited.
        for script_id in ["6f1c", "web:dev", "한글 id"] {
            let (_, value) = Origin::env_for(script_id);
            let origin = Origin::parse(&value).unwrap();
            assert_eq!(origin.script_id, script_id);
            assert!(origin.is_this_procman());
            assert!(!origin.is_left_behind());
        }
        assert_eq!(Origin::parse("someone else's value"), None);
    }
}
