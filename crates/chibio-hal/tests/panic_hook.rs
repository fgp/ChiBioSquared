//! The HAL's panic hook (`chibio_hal::panic`): a panic in a `hal-*` thread
//! aborts the process even when stderr blocks (a stalled journald).
//!
//! The test runs itself again as a child (`CHILD` set) whose stderr is a
//! full pipe nobody reads: every blocking write to it would hang.

use std::io::Write as _;
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const CHILD: &str = "CHIBIO_PANIC_HOOK_CHILD";

fn child() -> ! {
    let _log = chibio_cq::logging::init("info");
    chibio_hal::panic::install_hook();
    let t = std::thread::Builder::new()
        .name("hal-safety".into())
        .spawn(|| panic!("a bug in hal-safety"))
        .unwrap();
    let _ = t.join();
    // Not reached when the hook aborts.
    std::process::exit(0);
}

/// A pipe whose buffer is full; returns (read end, write end). The write
/// end blocks.
fn full_pipe() -> (OwnedFd, OwnedFd) {
    let mut fds = [0; 2];
    // SAFETY: pipe into a live array of two fds.
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    // SAFETY: both fds were just created and are owned here.
    let (r, w) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    let mut f = std::fs::File::from(w);
    let fd = std::os::fd::AsRawFd::as_raw_fd(&f);
    // SAFETY: fcntl on a live fd.
    unsafe {
        let fl = libc::fcntl(fd, libc::F_GETFL);
        libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
    }
    let chunk = [b'x'; 4096];
    while f.write(&chunk).is_ok() {}
    // Blocking again: the child's writes would wait for a reader.
    // SAFETY: fcntl on a live fd.
    unsafe {
        let fl = libc::fcntl(fd, libc::F_GETFL);
        libc::fcntl(fd, libc::F_SETFL, fl & !libc::O_NONBLOCK);
    }
    (r, OwnedFd::from(f))
}

#[test]
fn a_hal_thread_panic_aborts_while_stderr_blocks() {
    if std::env::var_os(CHILD).is_some() {
        child();
    }
    let (_read_end, write_end) = full_pipe();
    let mut c = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "a_hal_thread_panic_aborts_while_stderr_blocks", "--test-threads=1", "--nocapture"])
        .env(CHILD, "1")
        .stdout(Stdio::null())
        .stderr(Stdio::from(write_end))
        .spawn()
        .unwrap();
    let start = Instant::now();
    let status = loop {
        if let Some(s) = c.try_wait().unwrap() {
            break s;
        }
        if start.elapsed() > Duration::from_secs(10) {
            let _ = c.kill();
            let _ = c.wait();
            panic!("the panicking HAL thread did not abort: blocked on stderr");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(status.signal(), Some(libc::SIGABRT), "{status:?}");
}

#[test]
fn only_hal_threads_abort() {
    use chibio_hal::panic::aborts;
    for n in ["hal-safety", "hal-watchdog", "hal-maint", "hal-exec-M0"] {
        assert!(aborts(n), "{n}");
    }
    for n in ["cq-dispatch", "cq-dispatch-ext", "main", "log-writer", "<unnamed>"] {
        assert!(!aborts(n), "{n}");
    }
}
