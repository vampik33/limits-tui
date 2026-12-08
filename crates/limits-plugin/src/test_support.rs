//! Helpers shared by the tests of this crate and of every provider crate
//! (feature `test-support`).

use std::time::Duration;

/// Longest a kill waits for the child before leaving its reap to a reaper
/// thread (`Children::reap_killed`).
pub const REAP_WAIT: Duration = crate::child::REAP_WAIT;
/// Most bytes of a bounded child's output kept.
pub const OUTPUT_CAP: usize = crate::child::OUTPUT_CAP;

/// A registry of children of its own, leaked: what it spawns is not killed on
/// quit, and a program it counts as stuck is refused only by it, so a test
/// that leaves its child to a reaper thread doesn't refuse that program to
/// other tests.
pub fn isolated_children() -> &'static crate::child::Children {
    Box::leak(Box::new(crate::child::Children::new()))
}

/// A child forked by one test thread inherits another thread's script while it
/// is still open for writing, and exec'ing that script then fails with
/// ETXTBSY. Script writes hold this exclusively, forks hold it shared, so no
/// fork overlaps an open script. Shared by every probe's tests.
pub static SCRIPTS: std::sync::RwLock<()> = std::sync::RwLock::new(());

/// Whether `cond` holds within `tries` checks 50 ms apart. Shared by every
/// probe's tests.
pub fn wait_until(tries: u32, mut cond: impl FnMut() -> bool) -> bool {
    (0..tries).any(|_| {
        let met = cond();
        if !met {
            std::thread::sleep(Duration::from_millis(50));
        }
        met
    })
}

/// Per-test temp dir, removed on drop.
pub struct Scratch(pub std::path::PathBuf);

impl Scratch {
    /// A fresh dir only we can use: created here (never one that already
    /// exists, which another user could have planted in a shared /tmp),
    /// mode 0700, with a random suffix so planting can't block it either.
    pub fn new(test: &str) -> Self {
        use std::hash::BuildHasher;
        use std::os::unix::fs::DirBuilderExt;
        let random = std::collections::hash_map::RandomState::new().hash_one(test);
        let dir = std::env::temp_dir().join(format!("limits-tui-{}-{test}-{random:016x}", std::process::id()));
        std::fs::DirBuilder::new().mode(0o700).create(&dir).expect("create the scratch dir");
        Self(dir)
    }

    pub fn path(&self, name: &str) -> std::path::PathBuf {
        self.0.join(name)
    }

    /// Make a FIFO `name` and return its path.
    pub fn fifo(&self, name: &str) -> std::path::PathBuf {
        use std::os::unix::ffi::OsStrExt;
        let path = self.path(name);
        let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).expect("a scratch path has no NUL");
        // SAFETY: `c_path` is a valid NUL-terminated string for the call.
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0, "mkfifo {}", path.display());
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `f`'s result, or a panic if it takes more than 5 s (a read that blocks
/// fails the test instead of hanging it).
pub fn promptly<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(Duration::from_secs(5)).expect("blocked for more than 5 s")
}

/// A fresh sleep argument to find a test's processes by: GNU sleep adds its
/// arguments, so the fraction changes nothing.
pub fn sleep_token(test: &str) -> String {
    use std::hash::BuildHasher;
    let random = std::collections::hash_map::RandomState::new().hash_one(test) % 1_000_000_000;
    format!("0.000{random:09}")
}

/// How `pid`, a child of ours, ended, read without reaping it; None while
/// it runs.
pub fn unreaped_exit_status(pid: libc::pid_t) -> Option<std::process::ExitStatus> {
    read_exit_status(pid, libc::WNOHANG)
}

/// `unreaped_exit_status` once `pid` has exited: blocks until then, so
/// it returns as soon as the child exits, with no poll to wait out. None
/// only if `pid` is no child of ours to wait on.
fn wait_unreaped_exit_status(pid: libc::pid_t) -> Option<std::process::ExitStatus> {
    read_exit_status(pid, 0)
}

/// How `pid`, a child of ours, ended, read by waitid with `flags` added
/// to WEXITED | WNOWAIT, which leaves it to be reaped by its owner.
fn read_exit_status(pid: libc::pid_t, flags: libc::c_int) -> Option<std::process::ExitStatus> {
    use std::os::unix::process::ExitStatusExt;
    // SAFETY: an all-zero siginfo_t is a valid value for waitid to fill in.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    loop {
        // SAFETY: `info` is a valid, writable siginfo_t; WNOWAIT leaves
        // the child to be reaped by its owner.
        let rc =
            unsafe { libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, libc::WEXITED | libc::WNOWAIT | flags) };
        if rc == 0 {
            break;
        }
        if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return None;
        }
    }
    // SAFETY: waitid succeeded; with WNOHANG, si_pid stays 0 until the
    // child has exited.
    if unsafe { info.si_pid() } == 0 {
        return None;
    }
    // SAFETY: the child has exited, so `info` is its SIGCHLD siginfo,
    // which sets si_status.
    let status = unsafe { info.si_status() };
    // As waitpid would report it.
    let raw = match info.si_code {
        libc::CLD_EXITED => (status & 0xff) << 8,
        libc::CLD_KILLED => status,
        libc::CLD_DUMPED => status | 0x80,
        _ => return None,
    };
    Some(std::process::ExitStatus::from_raw(raw))
}

/// On another thread: wait for the pid `pid` gives, a child of ours, to
/// exit, read how it ended without reaping it, then drop `release`, a hold
/// on its reap, so no reap can take the status first. Sends the status and
/// when the exit was seen (never before it happened), or None if there is
/// no pid or it can't be waited on. Blocked until the exit, it adds no
/// poll to the reap it holds.
pub fn observe_exit(
    pid: impl FnOnce() -> Option<libc::pid_t> + Send + 'static,
    release: std::sync::mpsc::Sender<()>,
) -> std::sync::mpsc::Receiver<Option<(std::process::ExitStatus, std::time::Instant)>> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let exit = pid().and_then(wait_unreaped_exit_status).map(|status| (status, std::time::Instant::now()));
        drop(release);
        let _ = tx.send(exit);
    });
    rx
}

/// Whether `pid` is a zombie child of ours: exited, not reaped yet.
pub fn is_our_zombie(pid: libc::pid_t) -> bool {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    // "pid (comm) state ppid ...": comm may hold anything, so count fields
    // after its last ')'.
    let fields: Vec<&str> = stat.rsplit_once(')').map_or("", |(_, rest)| rest).split_whitespace().collect();
    fields.first() == Some(&"Z") && fields.get(1).and_then(|p| p.parse().ok()) == Some(std::process::id())
}

/// Pids of live (not zombie) processes whose command line has `token`.
pub fn live_with(token: &str) -> Vec<String> {
    let Ok(dir) = std::fs::read_dir("/proc") else { return Vec::new() };
    dir.filter_map(|e| e.ok())
        .filter(|e| {
            let path = e.path();
            let cmdline = std::fs::read(path.join("cmdline")).unwrap_or_default();
            let stat = std::fs::read_to_string(path.join("stat")).unwrap_or_default();
            String::from_utf8_lossy(&cmdline).contains(token) && !stat.contains(") Z ")
        })
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect()
}

/// Holds `path` (and its symlink target, as it is now) as if an earlier read
/// of it were stuck, until dropped; None if that read is already held.
pub fn claim_read(path: &std::path::Path) -> Option<impl Sized> {
    let slot = crate::HelperSlot::new(path)?;
    Some((slot, crate::Claimed::new(crate::Claim::Read(path.to_path_buf(), crate::link_target(path)))?))
}

/// JSON number tokens an f64 can't tell from a nearby int (a rounded
/// fraction, one past either i64 bound) and the i64 bounds written with
/// exponents, each with what json_int reads from it. For the raw-reply
/// tests of every json_int caller.
pub const EDGE_INT_TOKENS: [(&str, Option<i64>); 7] = [
    ("1800000000.00000000000000001", None),
    ("-9223372036854775809", None),
    ("9223372036854775808", None),
    ("-9.223372036854775809e18", None),
    ("9.223372036854775808e18", None),
    ("9.223372036854775807e18", Some(i64::MAX)),
    ("-9.223372036854775808e18", Some(i64::MIN)),
];
