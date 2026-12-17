//! Child processes: spawning with the parent pipe, exit detection,
//! signals, back-off, and the leftovers of an earlier supervisor.
//!
//! Children run in their own process group, so a Ctrl-C in the terminal
//! reaches only the supervisor, which then stops them in order (reactors
//! first, then the datalogger, then the HAL). Every child gets the read end
//! of the supervisor's pipe on fd 3 (`--parent-pipe 3`,
//! `chibio_cq::parent_pipe`): if the supervisor dies, each child sees end
//! of file there and shuts down as on SIGTERM (proposal 7). Nothing is
//! adopted: a new supervisor ends what an earlier one left
//! ([`end_leftover`]) and starts every process afresh.

use std::os::fd::RawFd;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use chibio_cq::parent_pipe::{CHILD_FD, ParentPipe};

/// A running child, spawned by this supervisor.
pub struct Proc(Child);

pub use sys::proc_cmdline;
use sys::proc_stat;

fn describe(status: ExitStatus) -> String {
    match (status.code(), status.signal()) {
        (Some(c), _) => format!("exit code {c}"),
        // The kernel's real-time limit (proposal 10) kills with these.
        (None, Some(s @ (libc::SIGKILL | libc::SIGXCPU))) => {
            format!("killed by signal {s}; may be the real-time limit: 1 s without blocking")
        }
        (None, Some(s)) => format!("killed by signal {s}"),
        _ => format!("{status}"),
    }
}

impl Proc {
    /// Spawns `program args…` in its own process group, stdin from
    /// `/dev/null`, stdout/stderr inherited (journald in production),
    /// `NO_COLOR=1` (plain log lines). With `pipe` (the read end of the
    /// supervisor's pipe) the child gets it as fd 3 and `--parent-pipe 3`.
    /// With `own_session` (the non-real-time children, datalogger and
    /// manager) it runs in a session of its own (`setsid`, also a process
    /// group of its own): the kernel gives it an autogroup of its own, so
    /// the stack's ordinary threads don't share one CFS weight with it
    /// (proposal 3.2, 10; collector proposal 3.7). With `cgroup` (a
    /// `cgroup.procs` file, [`ReactorCgroups::prepare`](crate::cgroup::ReactorCgroups::prepare))
    /// it moves into that cgroup before exec.
    pub fn spawn(
        program: &Path,
        args: &[String],
        pipe: Option<RawFd>,
        own_session: bool,
        cgroup: Option<std::ffi::CString>,
    ) -> std::io::Result<Proc> {
        let mut cmd = Command::new(program);
        cmd.args(args).env("NO_COLOR", "1").stdin(Stdio::null());
        if own_session {
            // SAFETY: setsid is async-signal-safe.
            unsafe {
                cmd.pre_exec(|| {
                    if libc::setsid() < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                })
            };
        } else {
            cmd.process_group(0);
        }
        if let Some(fd) = pipe {
            cmd.arg("--parent-pipe").arg(CHILD_FD.to_string());
            // SAFETY: the closure only calls dup2/fcntl (async-signal-safe).
            unsafe { cmd.pre_exec(move || ParentPipe::install_in_child(fd)) };
        }
        if let Some(procs) = cgroup {
            // SAFETY: `enter` only calls open/write/close.
            unsafe { cmd.pre_exec(move || crate::cgroup::enter(&procs)) };
        }
        Ok(Proc(cmd.spawn()?))
    }

    pub fn pid(&self) -> u32 {
        self.0.id()
    }

    /// `Some(description)` once the process has exited (and is reaped).
    pub fn try_exited(&mut self) -> Option<String> {
        match self.0.try_wait() {
            Ok(Some(st)) => Some(describe(st)),
            Ok(None) => None,
            Err(e) => Some(format!("wait failed: {e}")),
        }
    }

    pub fn signal(&self, sig: libc::c_int) {
        signal_pid(self.pid(), sig);
    }

    /// Polls for exit for up to `timeout`.
    pub fn wait_timeout(&mut self, timeout: Duration) -> Option<String> {
        let t0 = Instant::now();
        loop {
            if let Some(d) = self.try_exited() {
                return Some(d);
            }
            if t0.elapsed() >= timeout {
                return None;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// SIGTERM, wait up to `grace`, then SIGKILL (and wait briefly).
    pub fn terminate(&mut self, grace: Duration) -> String {
        if let Some(d) = self.try_exited() {
            return d;
        }
        self.signal(libc::SIGTERM);
        if let Some(d) = self.wait_timeout(grace) {
            return d;
        }
        tracing::warn!(pid = self.pid(), "did not exit within {grace:?} after SIGTERM: SIGKILL");
        self.kill()
    }

    /// SIGKILL and wait (up to 5 s).
    pub fn kill(&mut self) -> String {
        self.signal(libc::SIGKILL);
        self.wait_timeout(Duration::from_secs(5)).unwrap_or_else(|| "did not die after SIGKILL".into())
    }
}

fn signal_pid(pid: u32, sig: libc::c_int) {
    let pid = pid as libc::pid_t;
    if pid > 0 {
        // SAFETY: plain kill(2).
        unsafe { libc::kill(pid, sig) };
    }
}

/// Whether the process `pid` that started at `start` is still there.
fn running(pid: u32, start: Option<u64>) -> bool {
    match proc_stat(pid) {
        None | Some(('Z', _)) => false,
        Some((_, st)) => start.is_none_or(|s| s == st),
    }
}

fn wait_gone(pid: u32, start: Option<u64>, timeout: Duration) -> bool {
    let t0 = Instant::now();
    while running(pid, start) {
        if t0.elapsed() >= timeout {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    true
}

/// Ends a process an earlier supervisor left behind (`what` for the log),
/// before this one starts its own (proposal 7, outside systemd). One
/// started with a parent pipe has seen its end of file and is shutting
/// down: it gets `wait` to finish by itself (a second SIGTERM would hurry
/// it). Then, or at once for one started by hand, SIGTERM, `grace`,
/// SIGKILL.
pub fn end_leftover(what: &str, pid: u32, wait: Duration, grace: Duration) {
    let start = proc_stat(pid).map(|s| s.1);
    let piped = proc_cmdline(pid).is_some_and(|c| c.contains("--parent-pipe"));
    tracing::warn!(pid, "{what} left by an earlier supervisor is still running: ending it");
    if piped && wait_gone(pid, start, wait) {
        tracing::info!(pid, "{what} has stopped by itself");
        return;
    }
    signal_pid(pid, libc::SIGTERM);
    if wait_gone(pid, start, grace) {
        tracing::info!(pid, "{what} stopped after SIGTERM");
        return;
    }
    tracing::warn!(pid, "{what} did not stop within {grace:?} after SIGTERM: SIGKILL");
    signal_pid(pid, libc::SIGKILL);
    wait_gone(pid, start, Duration::from_secs(5));
}

/// Exponential back-off for respawns: 1 s, 2 s, 4 s, … up to `max`; reset
/// once a child has run for `stable`.
#[derive(Clone, Debug)]
pub struct Backoff {
    pub attempt: u32,
    pub max: Duration,
    pub stable: Duration,
}

impl Backoff {
    pub fn new(max: Duration) -> Self {
        Backoff {
            attempt: 0,
            max,
            stable: Duration::from_secs(60),
        }
    }

    /// The delay before the next spawn, given how long the child ran.
    pub fn next_delay(&mut self, ran_for: Duration) -> Duration {
        if ran_for >= self.stable {
            self.attempt = 0;
        }
        let d = Duration::from_secs(1u64 << self.attempt.min(16)).min(self.max);
        self.attempt += 1;
        d
    }

    pub fn reset(&mut self) {
        self.attempt = 0;
    }
}

/// Process queries on Linux.
#[cfg(target_os = "linux")]
mod sys {
    /// `(state, starttime)` from `/proc/<pid>/stat`.
    pub fn proc_stat(pid: u32) -> Option<(char, u64)> {
        let s = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let rest = &s[s.rfind(')')? + 1..];
        let mut f = rest.split_whitespace();
        let state = f.next()?.chars().next()?;
        // fields after the state: ppid(4) … starttime is field 22 overall, i.e.
        // the 20th after the state.
        let start = f.nth(18)?.parse().ok()?;
        Some((state, start))
    }

    /// The command line of `pid` (arguments joined with spaces).
    pub fn proc_cmdline(pid: u32) -> Option<String> {
        let b = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
        Some(
            b.split(|c| *c == 0)
                .map(|a| String::from_utf8_lossy(a).into_owned())
                .collect::<Vec<_>>()
                .join(" "),
        )
    }

}

/// Process queries on macOS (for development; production runs on Linux).
#[cfg(target_os = "macos")]
mod sys {
    /// `(state, start time)` of `pid`, or `None` if it is gone or a zombie.
    /// The state is `Z` for a process that is about to become a zombie.
    pub fn proc_stat(pid: u32) -> Option<(char, u64)> {
        // SAFETY: proc_bsdinfo is plain data, for which all zeros is valid.
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        // SAFETY: proc_pidinfo with a buffer of the size passed.
        let n = unsafe {
            libc::proc_pidinfo(
                pid as libc::c_int,
                libc::PROC_PIDTBSDINFO,
                0,
                (&mut info as *mut libc::proc_bsdinfo).cast(),
                size,
            )
        };
        if n != size {
            return None;
        }
        let state = if info.pbi_status == libc::SZOMB { 'Z' } else { 'R' };
        Some((state, info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec))
    }

    /// The command line of `pid` (arguments joined with spaces).
    pub fn proc_cmdline(pid: u32) -> Option<String> {
        let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as libc::c_int];
        let mut sysctl = |buf: *mut libc::c_void, len: &mut usize| {
            // SAFETY: sysctl with a valid mib; `buf` is null (only the size
            // is wanted) or has `len` bytes.
            let r = unsafe {
                libc::sysctl(mib.as_mut_ptr(), 3, buf, len, std::ptr::null_mut(), 0)
            };
            (r == 0).then_some(())
        };
        let mut len = 0;
        sysctl(std::ptr::null_mut(), &mut len)?;
        let mut buf = vec![0u8; len];
        sysctl(buf.as_mut_ptr().cast(), &mut len)?;
        buf.truncate(len);
        // argc, the path of the executable, NULs, the arguments, the environment.
        let (argc, rest) = buf.split_first_chunk::<4>()?;
        let argc = usize::try_from(i32::from_ne_bytes(*argc)).ok()?;
        let path_end = rest.iter().position(|c| *c == 0)?;
        let args = &rest[path_end..];
        let args = &args[args.iter().position(|c| *c != 0)?..];
        Some(
            args.split(|c| *c == 0)
                .take(argc)
                .map(|a| String::from_utf8_lossy(a).into_owned())
                .collect::<Vec<_>>()
                .join(" "),
        )
    }

}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_grows_and_resets() {
        let mut b = Backoff::new(Duration::from_secs(10));
        let short = Duration::from_secs(1);
        let v: Vec<u64> = (0..6).map(|_| b.next_delay(short).as_secs()).collect();
        assert_eq!(v, [1, 2, 4, 8, 10, 10]);
        assert_eq!(b.next_delay(Duration::from_secs(61)).as_secs(), 1);
    }

    #[test]
    fn exit_detection_and_termination() {
        let mut p = Proc::spawn(Path::new("/bin/sleep"), &["30".into()], None, false, None).unwrap();
        assert!(p.try_exited().is_none());
        // (right after the fork the child may not have exec'd yet)
        let t0 = Instant::now();
        while !proc_cmdline(p.pid()).unwrap_or_default().contains("sleep 30") {
            assert!(t0.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(p.terminate(Duration::from_secs(5)).contains("signal 15"));
    }

    /// The child gets the read end on fd 3 and `--parent-pipe 3`; it sees
    /// end of file when the supervisor's pipe closes.
    #[test]
    #[cfg(target_os = "linux")]
    fn the_child_sees_the_parent_pipe_close() {
        let pipe = ParentPipe::new().unwrap();
        // `cat <&3` ends at the pipe's end of file; the extra arguments go
        // to $0 and $1.
        let mut p = Proc::spawn(Path::new("/bin/sh"), &["-c".into(), "cat <&3; echo \"$1 $2\" >&2".into()], Some(pipe.read_fd()), false, None)
            .unwrap();
        std::thread::sleep(Duration::from_millis(300));
        assert!(p.try_exited().is_none(), "the child waits while the pipe is open");
        assert!(proc_cmdline(p.pid()).unwrap().trim_end().ends_with("--parent-pipe 3"));
        drop(pipe);
        let d = p.wait_timeout(Duration::from_secs(5)).expect("the child ends at the end of file");
        assert_eq!(d, "exit code 0");
    }

    #[test]
    fn a_leftover_started_by_hand_is_terminated() {
        let mut p = Proc::spawn(Path::new("/bin/sleep"), &["30".into()], None, false, None).unwrap();
        let pid = p.pid();
        let t0 = Instant::now();
        while !proc_cmdline(pid).unwrap_or_default().contains("sleep 30") {
            assert!(t0.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(10));
        }
        let reaper = std::thread::spawn(move || p.wait_timeout(Duration::from_secs(20)));
        let t0 = Instant::now();
        end_leftover("test", pid, Duration::from_secs(30), Duration::from_secs(5));
        assert!(t0.elapsed() < Duration::from_secs(5), "no wait for one without a parent pipe");
        assert!(reaper.join().unwrap().is_some());
    }
}
