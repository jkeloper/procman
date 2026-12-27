// Proof of origin: which procman started a process, and for which script.
//
// Every script starts with one extra environment variable, and everything it starts inherits it.
// That is the only link left once a server detaches from the script's process tree, as a Gradle
// daemon does, so it decides whether procman may end such a process. Working in the same folder or
// listening on the same port proves nothing: the user's own servers do both.
//
// The environment cannot be read for Apple's own binaries, for other users' processes, and for
// programs that overwrite it to change their title (nginx, PostgreSQL, Redis, Puma). They have no
// proof of their own; if there is none further up either, they are left alone. If they hold a
// script's port, that shows up as a port conflict.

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
    /// parent counts for what runs below it. It does not if that parent takes requests from
    /// anybody: a Gradle daemon and VS Code give what they run the environment of whoever asked,
    /// so a server without the variable was started by hand.
    pub(crate) fn of(pid: u32) -> Option<Self> {
        let parent = |pid: &u32| Some(Process::of(*pid)?.parent);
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
                return (!lacks_the_variable || !takes_requests(pid)).then_some(origin);
            }
            // Without a HOME, the environment is hidden. PATH would not do, because it can also be
            // an argument, as in `sh -c "PATH=… server"`.
            lacks_the_variable |= variable(&args, "HOME").is_some();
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

/// What macOS tells about every process. Of one that belongs to another user it tells no more, and
/// `screen` puts one between itself and what it runs: `login`, which belongs to root.
struct Process {
    parent: u32,
    group: u32,
    terminal: u32,
    ignored_signals: u32,
}

impl Process {
    fn of(pid: u32) -> Option<Self> {
        // The libc crate lacks `struct kinfo_proc` from macOS's sys/sysctl.h. It has 648 bytes.
        let mib = [
            libc::CTL_KERN,
            libc::KERN_PROC,
            libc::KERN_PROC_PID,
            pid as c_int,
        ];
        let info = sysctl(mib, 648)?;
        let field = |offset| Some(u32::from_ne_bytes(*info.get(offset..)?.first_chunk()?));
        Some(Self {
            ignored_signals: field(232)?, // kp_proc.p_sigignore
            parent: field(560)?,          // kp_eproc.e_ppid
            group: field(564)?,           // kp_eproc.e_pgid
            terminal: field(572)?,        // kp_eproc.e_tdev
        })
    }

    fn ignores(&self, signal: c_int) -> bool {
        self.ignored_signals & (1 << (signal - 1)) != 0
    }
}

/// Whether a process was started by hand: in a terminal, an interactive shell gives every command a
/// process group. Editors and tmux hand the environment they were started with on to such shells,
/// so there it does not tell who started something. The terminals that procman gives its scripts
/// do not count, nor does the one that procman itself has while it is being developed.
fn is_shell_job(pid: u32) -> bool {
    let Some(process) = Process::of(pid) else {
        return false;
    };
    let session_of = |pid| unsafe { libc::getsid(pid as c_int) as u32 };
    let parent_of = |pid| Process::of(pid).map(|process| process.parent);
    let (procman, session) = (std::process::id(), session_of(pid));
    let in_procmans_terminal =
        session == session_of(procman) || parent_of(session) == Some(procman);
    // The first group of a session comes with it. Tools that restart a server, such as air, make
    // groups as well. If whoever made one is gone, it may have been a shell.
    let made_by_a_shell = |group| {
        let maker = parent_of(group).filter(|maker| *maker != 1);
        group != session && maker.and_then(is_interactive_shell).unwrap_or(true)
    };
    process.terminal != NO_TERMINAL && !in_procmans_terminal && made_by_a_shell(process.group)
}

/// Such a shell ignores both of these signals (measured: zsh, bash, sh, dash and tcsh; ksh handles
/// SIGTSTP). One of them tells nothing, because it can be handed on to whatever is run: tmux does
/// that with SIGTTOU, and `screen` with SIGTSTP.
fn is_interactive_shell(pid: u32) -> Option<bool> {
    let process = Process::of(pid)?;
    Some(process.ignores(libc::SIGTSTP) && process.ignores(libc::SIGTTOU))
}

/// Whether anybody can ask a process for something: it has left whoever started it, and listens on
/// a port or on a socket file.
fn takes_requests(pid: u32) -> bool {
    let Some(info) = bsd_info(pid).filter(|info| info.pbi_ppid == 1) else {
        return false;
    };
    let no_file: libc::proc_fdinfo = unsafe { std::mem::zeroed() };
    let mut files = vec![no_file; info.pbi_nfiles as usize];
    let (to, size) = (
        files.as_mut_ptr().cast(),
        files.len() * size_of_val(&no_file),
    );
    unsafe { libc::proc_pidinfo(pid as c_int, libc::PROC_PIDLISTFDS, 0, to, size as c_int) };
    let is_socket = |file: &&libc::proc_fdinfo| file.proc_fdtype == libc::PROX_FDTYPE_SOCKET as u32;
    let mut sockets = files.iter().filter(is_socket);
    sockets.any(|socket| is_listening(pid, socket.proc_fd))
}

fn is_listening(pid: u32, socket: c_int) -> bool {
    // The libc crate lacks `struct socket_fdinfo` from macOS's sys/proc_info.h. It has 792 bytes,
    // with the options of the socket (`psi.soi_options`) in the two from 188 on.
    const PROC_PIDFDSOCKETINFO: c_int = 3;
    let mut info = [0u8; 792];
    let to = info.as_mut_ptr().cast();
    unsafe { libc::proc_pidfdinfo(pid as c_int, socket, PROC_PIDFDSOCKETINFO, to, 792) };
    c_int::from(u16::from_ne_bytes([info[188], info[189]])) & libc::SO_ACCEPTCONN != 0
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
    let len = unsafe { libc::sysconf(libc::_SC_ARG_MAX) } as usize;
    sysctl([libc::CTL_KERN, libc::KERN_PROCARGS2, pid as c_int], len)
}

/// What the system tells about `mib`, which is at most `len` bytes long.
fn sysctl<const N: usize>(mut mib: [c_int; N], mut len: usize) -> Option<Vec<u8>> {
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

    /// Such as `login`, through which `screen` starts everything, and as launchd.
    #[test]
    fn the_parent_of_a_process_of_another_user_is_known() {
        assert_eq!(Process::of(1).unwrap().parent, 0);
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
