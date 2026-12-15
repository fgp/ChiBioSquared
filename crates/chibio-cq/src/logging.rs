//! A log writer that never blocks the thread that logs
//! (docs/rpc-methods.md, "Caveat: logging under locks").
//!
//! The stack's processes log through `tracing` while they hold locks, and on
//! the dispatcher thread. A subscriber that writes to stderr synchronously
//! stalls those threads whenever the log's reader (journald) stalls. With
//! [`NonBlocking`] the logging thread only formats the line and hands it to
//! a background thread (`log-writer`) through a bounded queue. When the
//! queue is full the line is dropped and counted; once the writer has caught
//! up it writes one line saying how many were dropped.
//!
//! A line that cannot be written (stderr closed, a full disk behind it) is
//! dropped as well: the writer ignores write errors, and the subscriber
//! does not report its own errors (`log_internal_errors(false)`), because
//! `eprintln!` panics when stderr fails, and a panic in some threads aborts
//! the process (docs/design.md 7.3).
//!
//! ```no_run
//! let _guard = chibio_cq::logging::init("info");
//! tracing::info!("logged without blocking");
//! // Dropping the guard at the end of `main` flushes what is queued.
//! ```

use std::io::{self, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError, TrySendError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tracing_subscriber::fmt::MakeWriter;

/// Default queue length, in lines: a burst of this many lines is absorbed
/// while the output stalls.
pub const DEFAULT_CAPACITY: usize = 4096;

/// How long [`WriterGuard`]'s drop waits for the queue to be written.
pub const FLUSH_TIMEOUT: Duration = Duration::from_secs(1);

/// How often the writer looks for drops to report while no line arrives.
const IDLE_CHECK: Duration = Duration::from_millis(200);

enum Msg {
    Line(Vec<u8>),
    Flush(SyncSender<()>),
}

#[derive(Default)]
struct Counters {
    /// Dropped since the last report.
    pending: AtomicU64,
    /// Dropped since the start.
    total: AtomicU64,
}

/// The non-blocking writer: a [`MakeWriter`] for `tracing_subscriber::fmt`.
/// Cheap to clone; clones share the queue.
#[derive(Clone)]
pub struct NonBlocking {
    tx: SyncSender<Msg>,
    counters: Arc<Counters>,
}

impl std::fmt::Debug for NonBlocking {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NonBlocking").field("dropped_total", &self.dropped_total()).finish()
    }
}

impl NonBlocking {
    /// A writer whose lines go to `out` on a background thread
    /// (`log-writer`), through a queue of `capacity` lines.
    pub fn new<W: Write + Send + 'static>(out: W, capacity: usize) -> io::Result<(NonBlocking, WriterGuard)> {
        let (tx, rx) = mpsc::sync_channel(capacity.max(1));
        let counters = Arc::new(Counters::default());
        let c = counters.clone();
        std::thread::Builder::new().name("log-writer".into()).spawn(move || write_loop(rx, out, &c))?;
        Ok((NonBlocking { tx: tx.clone(), counters }, WriterGuard { tx }))
    }

    /// Lines dropped since the start because the queue was full.
    pub fn dropped_total(&self) -> u64 {
        self.counters.total.load(Ordering::Relaxed)
    }

    fn send(&self, line: Vec<u8>) {
        match self.tx.try_send(Msg::Line(line)) {
            Ok(()) => {}
            // Full: the output is stalled. Disconnected: the writer is gone
            // (it never exits while a sender lives, but don't block anyway).
            Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => {
                self.counters.pending.fetch_add(1, Ordering::Relaxed);
                self.counters.total.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

/// One event's line, collected while `fmt` writes it and queued when it is
/// dropped (at the end of the event), so a line is never split.
pub struct LineWriter<'a> {
    buf: Vec<u8>,
    nb: &'a NonBlocking,
}

impl Write for LineWriter<'_> {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for LineWriter<'_> {
    fn drop(&mut self) {
        if !self.buf.is_empty() {
            self.nb.send(std::mem::take(&mut self.buf));
        }
    }
}

impl<'a> MakeWriter<'a> for NonBlocking {
    type Writer = LineWriter<'a>;
    fn make_writer(&'a self) -> LineWriter<'a> {
        LineWriter { buf: Vec::with_capacity(256), nb: self }
    }
}

/// Flushes the queue when dropped (waiting at most [`FLUSH_TIMEOUT`], so a
/// stalled output can't hold up the exit). Keep it until the end of `main`.
pub struct WriterGuard {
    tx: SyncSender<Msg>,
}

impl WriterGuard {
    /// Waits until everything queued so far is written, at most `timeout`.
    /// `false` if it wasn't.
    pub fn flush(&self, timeout: Duration) -> bool {
        let until = Instant::now() + timeout;
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        let mut msg = Msg::Flush(ack_tx);
        loop {
            match self.tx.try_send(msg) {
                Ok(()) => break,
                Err(TrySendError::Disconnected(_)) => return false,
                Err(TrySendError::Full(m)) => {
                    if Instant::now() >= until {
                        return false;
                    }
                    msg = m;
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        }
        ack_rx.recv_timeout(until.saturating_duration_since(Instant::now())).is_ok()
    }
}

impl Drop for WriterGuard {
    fn drop(&mut self) {
        self.flush(FLUSH_TIMEOUT);
    }
}

impl std::fmt::Debug for WriterGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("WriterGuard")
    }
}

fn write_loop<W: Write>(rx: Receiver<Msg>, mut out: W, counters: &Counters) {
    // Write errors are ignored: there is nowhere left to report them.
    let handle = |m: Msg, out: &mut W| match m {
        Msg::Line(l) => {
            let _ = out.write_all(&l);
        }
        Msg::Flush(ack) => {
            report_drops(out, counters);
            let _ = out.flush();
            let _ = ack.try_send(());
        }
    };
    loop {
        match rx.recv_timeout(IDLE_CHECK) {
            Ok(m) => handle(m, &mut out),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        // Take what is queued; once the queue is empty the writer has
        // caught up, and the drops are reported after the lines that were
        // queued before them.
        loop {
            match rx.try_recv() {
                Ok(m) => handle(m, &mut out),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    report_drops(&mut out, counters);
                    let _ = out.flush();
                    return;
                }
            }
        }
        report_drops(&mut out, counters);
        let _ = out.flush();
    }
    report_drops(&mut out, counters);
    let _ = out.flush();
}

fn report_drops<W: Write>(out: &mut W, counters: &Counters) {
    let n = counters.pending.swap(0, Ordering::Relaxed);
    if n > 0 {
        let _ = writeln!(out, " WARN chibio_cq::logging: {n} log lines dropped (the log output was blocked)");
    }
}

/// Installs the global `tracing` subscriber of a stack process: `fmt`
/// without colours, filtered by `RUST_LOG` or else `default_filter`
/// (`info`, or an `EnvFilter` string), writing to stderr through
/// [`NonBlocking`]. Returns the guard to keep until the end of `main`. If a
/// global subscriber is already set, this one is not installed.
pub fn init(default_filter: &str) -> WriterGuard {
    use tracing_subscriber::EnvFilter;
    let filter = EnvFilter::try_from_default_env()
        .or_else(|_| EnvFilter::try_new(default_filter))
        .unwrap_or_else(|_| EnvFilter::new("info"));
    let (writer, guard) = match NonBlocking::new(io::stderr(), DEFAULT_CAPACITY) {
        Ok(w) => w,
        Err(e) => {
            // No thread: there is no non-blocking writer to give. Logging
            // still goes somewhere, synchronously. (Not `eprintln!`, which
            // panics if stderr cannot be written.)
            let _ = writeln!(io::stderr(), "cannot start the log writer thread ({e}); logging synchronously");
            let _ = tracing_subscriber::fmt()
                .log_internal_errors(false)
                .with_env_filter(filter)
                .with_ansi(false)
                .with_writer(io::stderr)
                .try_init();
            let (tx, _rx) = mpsc::sync_channel(1);
            return WriterGuard { tx };
        }
    };
    let _ = tracing_subscriber::fmt()
        .log_internal_errors(false)
        .with_env_filter(filter)
        .with_ansi(false)
        .with_writer(writer)
        .try_init();
    guard
}

#[cfg(test)]
mod tests {
    use std::sync::{Condvar, Mutex};

    use super::*;

    /// An output that blocks every write until released, and keeps what it
    /// got.
    #[derive(Clone, Default)]
    struct Stalled {
        got: Arc<Mutex<Vec<u8>>>,
        gate: Arc<(Mutex<bool>, Condvar)>,
    }

    impl Stalled {
        fn release(&self) {
            *self.gate.0.lock().unwrap() = true;
            self.gate.1.notify_all();
        }
        fn text(&self) -> String {
            String::from_utf8(self.got.lock().unwrap().clone()).unwrap()
        }
    }

    impl Write for Stalled {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            let mut open = self.gate.0.lock().unwrap();
            while !*open {
                open = self.gate.1.wait(open).unwrap();
            }
            self.got.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn drops_instead_of_blocking_and_reports_once_recovered() {
        let out = Stalled::default();
        let (nb, guard) = NonBlocking::new(out.clone(), 8).unwrap();
        let subscriber = tracing_subscriber::fmt().with_ansi(false).with_writer(nb.clone()).finish();
        let start = Instant::now();
        tracing::subscriber::with_default(subscriber, || {
            for i in 0..100 {
                tracing::info!("line {i}");
            }
        });
        // The output was stalled the whole time, yet logging returned.
        assert!(start.elapsed() < Duration::from_secs(2), "logging blocked: {:?}", start.elapsed());
        let dropped = nb.dropped_total();
        assert!(dropped >= 100 - 10, "only {dropped} dropped");
        assert!(out.text().is_empty());

        out.release();
        assert!(guard.flush(Duration::from_secs(5)));
        let text = out.text();
        let written = text.lines().filter(|l| l.contains("line ")).count() as u64;
        assert_eq!(written + dropped, 100, "{text}");
        // Exactly one report, after the lines that were queued before the
        // drops, with the count.
        let reports: Vec<&str> = text.lines().filter(|l| l.contains("log lines dropped")).collect();
        assert_eq!(reports, vec![format!(" WARN chibio_cq::logging: {dropped} log lines dropped (the log output was blocked)").as_str()]);
        assert!(text.trim_end().ends_with("(the log output was blocked)"), "{text}");

        // Recovered: lines go through again, no new report.
        let subscriber = tracing_subscriber::fmt().with_ansi(false).with_writer(nb.clone()).finish();
        tracing::subscriber::with_default(subscriber, || tracing::info!("after"));
        assert!(guard.flush(Duration::from_secs(5)));
        let text = out.text();
        assert!(text.lines().last().unwrap().contains("after"), "{text}");
        assert_eq!(text.matches("log lines dropped").count(), 1);
    }

    #[test]
    fn a_line_is_queued_whole_per_event() {
        let out = Stalled::default();
        out.release();
        let (nb, guard) = NonBlocking::new(out.clone(), 16).unwrap();
        {
            let mut w = nb.make_writer();
            w.write_all(b"one ").unwrap();
            w.write_all(b"event\n").unwrap();
        }
        assert!(guard.flush(Duration::from_secs(5)));
        assert_eq!(out.text(), "one event\n");
        assert_eq!(nb.dropped_total(), 0);
    }

    #[test]
    fn flush_gives_up_on_a_stalled_output() {
        let out = Stalled::default();
        let (nb, guard) = NonBlocking::new(out.clone(), 4).unwrap();
        nb.make_writer().write_all(b"x\n").unwrap();
        let start = Instant::now();
        assert!(!guard.flush(Duration::from_millis(100)));
        assert!(start.elapsed() < Duration::from_secs(2));
        out.release();
    }
}
