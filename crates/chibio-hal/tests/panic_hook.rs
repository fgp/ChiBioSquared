//! The HAL's panic hook (`chibio_hal::panic`): a panic in a `hal-*` thread
//! aborts the process even when stderr blocks (a stalled journald). So
//! does a stalled `hal-safety` (the watchdog thread checks its heartbeat).
//!
//! Each test runs itself again as a child (`CHILD` set to what it should
//! do) whose stderr is a full pipe nobody reads: every blocking write to it
//! would hang. Its log goes to a stalled journal: a datagram socket of its
//! own that nobody reads, filled up first (as in production, records are
//! sent without blocking and dropped).

use std::io::Write as _;
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const CHILD: &str = "CHIBIO_PANIC_HOOK_CHILD";
/// Where the child binds its stand-in journal.
const JOURNAL: &str = "CHIBIO_PANIC_HOOK_JOURNAL";

fn child(what: &str) -> ! {
    let path = std::path::PathBuf::from(std::env::var_os(JOURNAL).expect("the journal's path"));
    let journal = std::os::unix::net::UnixDatagram::bind(&path).expect("binding the stand-in journal");
    // Full: nothing reads it.
    let tx = std::os::unix::net::UnixDatagram::unbound().unwrap();
    tx.set_nonblocking(true).unwrap();
    while tx.send_to(&[b'x'; 1024], &path).is_ok() {}
    let layer = chibio_cq::logging::StackLayer::journal_at(&path, "panic-hook-test", &[]).unwrap();
    chibio_cq::logging::init_layer("info", layer);
    std::mem::forget(journal);
    chibio_hal::panic::install_hook();
    match what {
        "panic" => {
            let t = std::thread::Builder::new()
                .name("hal-safety".into())
                .spawn(|| panic!("a bug in hal-safety"))
                .unwrap();
            let _ = t.join();
        }
        "stall" => stalled_safety_thread(),
        _ => unreachable!("{what}"),
    }
    // Not reached when the hook aborts.
    std::process::exit(0);
}

/// A HAL core (simulator) whose `hal-safety` never gets to its loop: the
/// thread's start hook blocks it. Returns after 30 s if nothing aborted.
fn stalled_safety_thread() {
    use std::sync::Arc;

    use chibio_api::hal::HalConfig;
    use chibio_api::ids::Slot;
    use chibio_clock::SystemClock;
    use chibio_hal_core::{HalCore, HalCoreOptions, ThreadHook};
    use chibio_sim::{ReactorConfig, SimBuilder};

    let sim = SimBuilder::new(SystemClock::shared()).reactor(Slot::M0, ReactorConfig::default()).build();
    let mut cfg = HalConfig::default();
    cfg.safety.powercycle_off_s = Duration::from_millis(100);
    cfg.watchdog.boot_wait = Duration::from_millis(100);
    let opts = HalCoreOptions {
        thread_start: ThreadHook(Some(Arc::new(|name: &str| {
            if name == "hal-safety" {
                loop {
                    std::thread::sleep(Duration::from_secs(3600));
                }
            }
        }))),
        ..HalCoreOptions::default()
    };
    let _core = HalCore::start(Arc::new(sim), SystemClock::shared(), cfg, opts).expect("HAL core");
    std::thread::sleep(Duration::from_secs(30));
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

/// Runs test `name` again as a child doing `what`, with a full pipe as
/// its stderr; its exit status, and how long it ran. Kills it after
/// `limit`.
fn run_child(name: &str, what: &str, limit: Duration) -> (std::process::ExitStatus, Duration) {
    let (_read_end, write_end) = full_pipe();
    let dir = tempfile::tempdir().unwrap();
    let mut c = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--test-threads=1", "--nocapture"])
        .env(CHILD, what)
        .env(JOURNAL, dir.path().join("journal.sock"))
        .stdout(Stdio::null())
        .stderr(Stdio::from(write_end))
        .spawn()
        .unwrap();
    let start = Instant::now();
    loop {
        if let Some(s) = c.try_wait().unwrap() {
            return (s, start.elapsed());
        }
        if start.elapsed() > limit {
            let _ = c.kill();
            let s = c.wait().unwrap();
            return (s, start.elapsed());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_hal_thread_panic_aborts_while_stderr_blocks() {
    if let Some(what) = std::env::var_os(CHILD) {
        child(what.to_str().unwrap());
    }
    let (status, _) =
        run_child("a_hal_thread_panic_aborts_while_stderr_blocks", "panic", Duration::from_secs(10));
    assert_eq!(status.signal(), Some(libc::SIGABRT), "the panicking HAL thread did not abort: {status:?}");
}

#[test]
fn a_stalled_safety_thread_aborts_the_hal() {
    if let Some(what) = std::env::var_os(CHILD) {
        child(what.to_str().unwrap());
    }
    let (status, took) = run_child("a_stalled_safety_thread_aborts_the_hal", "stall", Duration::from_secs(20));
    assert_eq!(status.signal(), Some(libc::SIGABRT), "a stalled hal-safety did not abort the HAL: {status:?}");
    // Start-up (0.2 s), then the limit: 1 s + the safety tick (250 ms).
    assert!(took >= Duration::from_millis(1400), "aborted after {took:?}");
}

#[test]
fn only_hal_threads_abort() {
    use chibio_hal::panic::aborts;
    for n in ["hal-safety", "hal-watchdog", "hal-maint", "hal-exec-M0"] {
        assert!(aborts(n), "{n}");
    }
    for n in ["cq-dispatch", "cq-dispatch-ext", "main", "<unnamed>"] {
        assert!(!aborts(n), "{n}");
    }
}
