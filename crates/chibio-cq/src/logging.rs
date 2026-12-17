//! Logging of the stack's processes (docs/rpc-methods.md, "Caveat: logging
//! under locks"; docs/design.md, "Logging").
//!
//! The processes log through `tracing`, also while they hold locks and on
//! the dispatcher thread, so logging must never block. Every thread sends
//! its own records, on the calling thread, with no writer thread:
//!
//! * **Journal** (a process whose stderr is the journal, i.e. a systemd
//!   service): each event is ONE datagram in journald's native protocol to
//!   `/run/systemd/journal/socket`, sent with `MSG_DONTWAIT`. A unix
//!   datagram is sent whole or not at all, so records of different threads
//!   never mix. When the journal's queue is full (`EAGAIN`) or the send
//!   fails otherwise, the record is dropped and counted; before the next
//!   record that gets through goes one line saying how many were dropped.
//!   One socket per process, opened at start-up, shared by all threads
//!   without a lock. A record over [`MAX_DATAGRAM`] has its message cut.
//! * **Text** (no journal: dev runs, `cargo test`, the testkit's stacks):
//!   one text line per event, written synchronously to stderr, with the
//!   fields (`script=… device=…`), see [`format_text`].
//!
//! Which of the two is chosen once, by [`init`].
//!
//! Journal fields: `MESSAGE`, `PRIORITY` (from the level),
//! `SYSLOG_IDENTIFIER` (the binary), `TARGET`, `CODE_FILE`, `CODE_LINE`,
//! every field of the event and of its spans uppercased (`script` ->
//! `SCRIPT`), and the per-process fields given to [`init`] (a reactor
//! process: `DEVICE=<id>`). So `journalctl SCRIPT=thermostat DEVICE=M0`
//! shows one script's lines.
//!
//! ```no_run
//! chibio_cq::logging::init("info", &[("device", "M0")]);
//! tracing::info!(script = "thermostat", "logged without blocking");
//! ```
//!
//! [`capture`] collects records in memory, for tests.

use std::fmt::Write as _;
use std::io::{self, Write as _};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixDatagram;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record as SpanRecord};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::registry::LookupSpan;

/// journald's socket for the native protocol.
pub const JOURNAL_SOCKET: &str = "/run/systemd/journal/socket";

/// The largest datagram sent: a record over it has its message cut. Well
/// below the default socket send buffer, so a send never fails for size.
pub const MAX_DATAGRAM: usize = 32 * 1024;

/// A field value other than the message is cut to this many bytes.
pub const MAX_FIELD: usize = 4096;

/// One log record: an event, with the fields of its spans.
#[derive(Clone, Debug, PartialEq)]
pub struct Record {
    /// The event's level.
    pub level: Level,
    /// The event's target (a module path, or one the call names).
    pub target: String,
    /// The source file of the call.
    pub file: Option<String>,
    /// Its line.
    pub line: Option<u32>,
    /// The message (field `message`).
    pub message: String,
    /// The event's fields, after those of its spans (root first), as
    /// named in the code (`script`, `handler`, ...).
    pub fields: Vec<(String, String)>,
}

impl Record {
    /// The value of field `name` (the last one, if it occurs twice).
    pub fn field(&self, name: &str) -> Option<&str> {
        self.fields.iter().rev().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }
}

// ---------------------------------------------------------------------------
// Collecting a record
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Collect {
    message: String,
    fields: Vec<(String, String)>,
}

impl Visit for Collect {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message.push_str(value);
        } else {
            self.fields.push((field.name().to_string(), value.to_string()));
        }
    }
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(self.message, "{value:?}");
        } else {
            self.fields.push((field.name().to_string(), format!("{value:?}")));
        }
    }
}

/// The fields of a span, kept in its extensions.
struct SpanFields(Vec<(String, String)>);

fn on_new_span<S>(attrs: &Attributes<'_>, id: &Id, ctx: &Context<'_, S>)
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    if let Some(span) = ctx.span(id) {
        let mut c = Collect::default();
        attrs.record(&mut c);
        if !c.message.is_empty() {
            c.fields.push(("message".into(), c.message));
        }
        span.extensions_mut().insert(SpanFields(c.fields));
    }
}

fn on_record<S>(id: &Id, values: &SpanRecord<'_>, ctx: &Context<'_, S>)
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    if let Some(span) = ctx.span(id) {
        let mut c = Collect::default();
        values.record(&mut c);
        let mut ext = span.extensions_mut();
        if let Some(f) = ext.get_mut::<SpanFields>() {
            f.0.extend(c.fields);
        }
    }
}

fn collect<S>(event: &Event<'_>, ctx: &Context<'_, S>) -> Record
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    let mut fields = Vec::new();
    if let Some(scope) = ctx.event_scope(event) {
        for span in scope.from_root() {
            if let Some(f) = span.extensions().get::<SpanFields>() {
                fields.extend(f.0.iter().cloned());
            }
        }
    }
    let mut c = Collect::default();
    event.record(&mut c);
    fields.extend(c.fields);
    let m = event.metadata();
    Record {
        level: *m.level(),
        target: m.target().to_string(),
        file: m.file().map(str::to_string),
        line: m.line(),
        message: c.message,
        fields,
    }
}

// ---------------------------------------------------------------------------
// The journal's native protocol
// ---------------------------------------------------------------------------

/// The journal's priority (syslog level) of a `tracing` level.
pub fn priority(level: &Level) -> u8 {
    match *level {
        Level::ERROR => 3,
        Level::WARN => 4,
        Level::INFO => 6,
        _ => 7,
    }
}

/// A journal field name for a `tracing` field name: uppercased, other
/// characters than A-Z, 0-9 and `_` replaced by `_`, without leading `_`
/// or digits (journald reserves `_` for its own fields), at most 64
/// characters. `None` if nothing is left.
pub fn journal_name(name: &str) -> Option<String> {
    let s: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { '_' })
        .collect();
    let s = s.trim_start_matches(|c: char| c == '_' || c.is_ascii_digit());
    if s.is_empty() {
        return None;
    }
    Some(s[..s.len().min(64)].to_string())
}

fn put_field(buf: &mut Vec<u8>, name: &str, value: &[u8]) {
    buf.extend_from_slice(name.as_bytes());
    if value.contains(&b'\n') {
        // The length-prefixed form: name, newline, the length as 64-bit
        // little endian, the value, newline.
        buf.push(b'\n');
        buf.extend_from_slice(&(value.len() as u64).to_le_bytes());
        buf.extend_from_slice(value);
    } else {
        buf.push(b'=');
        buf.extend_from_slice(value);
    }
    buf.push(b'\n');
}

fn cut(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// One record as a datagram of journald's native protocol, at most `max`
/// bytes (the message is cut to fit; the other values are cut to
/// [`MAX_FIELD`]). `process`: the per-process fields (journal names).
pub fn encode_journal(r: &Record, ident: &str, process: &[(String, String)], max: usize) -> Vec<u8> {
    let mut buf = Vec::with_capacity(256 + r.message.len());
    put_field(&mut buf, "PRIORITY", priority(&r.level).to_string().as_bytes());
    put_field(&mut buf, "SYSLOG_IDENTIFIER", cut(ident, MAX_FIELD).as_bytes());
    put_field(&mut buf, "TARGET", cut(&r.target, MAX_FIELD).as_bytes());
    if let Some(f) = &r.file {
        put_field(&mut buf, "CODE_FILE", cut(f, MAX_FIELD).as_bytes());
    }
    if let Some(l) = r.line {
        put_field(&mut buf, "CODE_LINE", l.to_string().as_bytes());
    }
    for (n, v) in process {
        // An event field of the same name and value is not repeated.
        if !r.fields.iter().any(|(en, ev)| ev == v && journal_name(en).as_deref() == Some(n)) {
            put_field(&mut buf, n, cut(v, MAX_FIELD).as_bytes());
        }
    }
    for (n, v) in &r.fields {
        if let Some(n) = journal_name(n) {
            put_field(&mut buf, &n, cut(v, MAX_FIELD).as_bytes());
        }
    }
    // MESSAGE last, cut to what is left ("MESSAGE", newline, length,
    // newline: 17 bytes of framing at most).
    let room = max.saturating_sub(buf.len() + 17);
    put_field(&mut buf, "MESSAGE", cut(&r.message, room).as_bytes());
    buf
}

// ---------------------------------------------------------------------------
// Text lines
// ---------------------------------------------------------------------------

/// Whether a text value is written quoted (Rust string syntax).
fn needs_quotes(v: &str) -> bool {
    v.is_empty() || v.chars().any(|c| c.is_whitespace() || c.is_control() || matches!(c, '"' | '{' | '}' | '=' | '\\'))
}

/// One record as a text line (with a newline), the fallback without a
/// journal:
///
/// `2026-12-17T10:00:00.123456Z  WARN chibio-control chibio_control::runtime::host{device=M0 script=od handler=tick}: handler failed: ...`
///
/// time, level, identifier, target, then the per-process fields and the
/// record's fields in braces (`name=value`, the value quoted with Rust
/// string syntax when it holds spaces, quotes, braces, `=` or `\`), then
/// the message (which may span lines). [`parse_text`] reads it back.
pub fn format_text(r: &Record, ident: &str, process: &[(String, String)]) -> String {
    let mut s = String::with_capacity(128 + r.message.len());
    let _ = tracing_subscriber::fmt::time::FormatTime::format_time(
        &tracing_subscriber::fmt::time::SystemTime,
        &mut tracing_subscriber::fmt::format::Writer::new(&mut s),
    );
    let _ = write!(s, " {:>5} {ident} {}", r.level, r.target);
    let mut first = true;
    let own = process
        .iter()
        .map(|(n, v)| (n.to_ascii_lowercase(), v.clone()))
        .filter(|(n, v)| !r.fields.iter().any(|(en, ev)| en == n && ev == v));
    for (n, v) in own.chain(r.fields.iter().cloned()) {
        s.push(if first { '{' } else { ' ' });
        first = false;
        if needs_quotes(&v) {
            let _ = write!(s, "{n}={v:?}");
        } else {
            let _ = write!(s, "{n}={v}");
        }
    }
    if !first {
        s.push('}');
    }
    s.push_str(": ");
    s.push_str(&r.message);
    s.push('\n');
    s
}

/// A text log line read back: what [`format_text`] wrote.
#[derive(Clone, Debug, PartialEq)]
pub struct TextLine {
    /// The time stamp, as written (RFC 3339, UTC).
    pub time: String,
    /// The level.
    pub level: Level,
    /// The process (`SYSLOG_IDENTIFIER`).
    pub ident: String,
    /// The `tracing` target.
    pub target: String,
    /// The per-process fields, then the record's.
    pub fields: Vec<(String, String)>,
    /// The message; lines after the first are the continuation lines.
    pub message: String,
}

impl TextLine {
    /// The value of field `name` (the last one, if it occurs twice).
    pub fn field(&self, name: &str) -> Option<&str> {
        self.fields.iter().rev().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }
}

/// Reads the text lines of a log (the output of [`format_text`], maybe
/// mixed with other output). A line that is not a record continues the
/// message of the record before it (a multi-line message); lines before
/// the first record are skipped.
pub fn parse_text(log: &str) -> Vec<TextLine> {
    let mut out: Vec<TextLine> = Vec::new();
    for l in log.lines() {
        match parse_line(l) {
            Some(t) => out.push(t),
            None => {
                if let Some(last) = out.last_mut() {
                    last.message.push('\n');
                    last.message.push_str(l);
                }
            }
        }
    }
    out
}

fn parse_line(l: &str) -> Option<TextLine> {
    let (time, rest) = l.split_once(' ')?;
    // An RFC 3339 time: 2026-12-17T10:00:00.123456Z
    if time.len() < 20 || time.as_bytes()[4] != b'-' || time.as_bytes()[10] != b'T' {
        return None;
    }
    let rest = rest.trim_start();
    let (level, rest) = rest.split_once(' ')?;
    let level: Level = level.parse().ok()?;
    let (ident, rest) = rest.split_once(' ')?;
    // The target (a module path, with `::`) ends at the fields or at ": ".
    let end = match (rest.find('{'), rest.find(": ")) {
        (Some(a), Some(b)) => a.min(b),
        (a, b) => a.or(b)?,
    };
    let target = &rest[..end];
    let mut rest = &rest[end..];
    let mut fields = Vec::new();
    if let Some(r) = rest.strip_prefix('{') {
        let mut r = r;
        loop {
            let eq = r.find('=')?;
            let name = r[..eq].to_string();
            r = &r[eq + 1..];
            let value;
            if r.starts_with('"') {
                let (v, n) = unquote(r)?;
                value = v;
                r = &r[n..];
            } else {
                let e = r.find([' ', '}'])?;
                value = r[..e].to_string();
                r = &r[e..];
            }
            fields.push((name, value));
            if let Some(x) = r.strip_prefix(' ') {
                r = x;
            } else {
                r = r.strip_prefix('}')?;
                break;
            }
        }
        rest = r;
    }
    let message = rest.strip_prefix(": ")?.to_string();
    Some(TextLine { time: time.to_string(), level, ident: ident.to_string(), target: target.to_string(), fields, message })
}

/// A Rust-quoted string at the start of `s` (as `{:?}` writes it): the
/// value and the bytes it took.
fn unquote(s: &str) -> Option<(String, usize)> {
    let mut out = String::new();
    let mut it = s.char_indices().skip(1);
    while let Some((i, c)) = it.next() {
        match c {
            '"' => return Some((out, i + 1)),
            '\\' => {
                let (_, e) = it.next()?;
                match e {
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    '0' => out.push('\0'),
                    'u' => {
                        // \u{XXXX}
                        let mut hex = String::new();
                        for (_, h) in it.by_ref() {
                            match h {
                                '{' => {}
                                '}' => break,
                                h => hex.push(h),
                            }
                        }
                        out.push(char::from_u32(u32::from_str_radix(&hex, 16).ok()?)?);
                    }
                    e => out.push(e),
                }
            }
            c => out.push(c),
        }
    }
    None
}

// ---------------------------------------------------------------------------
// The layer
// ---------------------------------------------------------------------------

enum Output {
    Journal { sock: OwnedFd, addr: libc::sockaddr_un, addr_len: libc::socklen_t },
    Text,
}

/// The `tracing` layer of the stack's processes: each event goes out on
/// the calling thread, to the journal or as a text line on stderr (see the
/// module docs).
pub struct StackLayer {
    out: Output,
    ident: String,
    /// Per-process fields, journal names.
    process: Vec<(String, String)>,
    /// Records dropped since the last report.
    pending: AtomicU64,
    /// Records dropped since the start.
    total: Arc<AtomicU64>,
}

impl StackLayer {
    /// Sends to the journal socket at `path` (a test binds its own).
    pub fn journal_at(path: &Path, ident: &str, process: &[(&str, &str)]) -> io::Result<StackLayer> {
        use std::os::unix::ffi::OsStrExt;
        let sock = OwnedFd::from(UnixDatagram::unbound()?);
        // SAFETY: an all-zero sockaddr_un is valid.
        let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
        let p = path.as_os_str().as_bytes();
        if p.len() >= addr.sun_path.len() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "socket path too long"));
        }
        for (d, s) in addr.sun_path.iter_mut().zip(p) {
            *d = *s as libc::c_char;
        }
        let addr_len = (std::mem::size_of::<libc::sa_family_t>() + p.len() + 1) as libc::socklen_t;
        Ok(StackLayer::new(Output::Journal { sock, addr, addr_len }, ident, process))
    }

    /// Writes text lines to stderr.
    pub fn text(ident: &str, process: &[(&str, &str)]) -> StackLayer {
        StackLayer::new(Output::Text, ident, process)
    }

    fn new(out: Output, ident: &str, process: &[(&str, &str)]) -> StackLayer {
        StackLayer {
            out,
            ident: ident.to_string(),
            process: process.iter().filter_map(|(n, v)| Some((journal_name(n)?, v.to_string()))).collect(),
            pending: AtomicU64::new(0),
            total: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Whether records go to the journal.
    pub fn is_journal(&self) -> bool {
        matches!(self.out, Output::Journal { .. })
    }

    /// A counter of the records dropped since the start (journal only).
    pub fn dropped(&self) -> Arc<AtomicU64> {
        self.total.clone()
    }

    fn send(&self, sock: &OwnedFd, addr: &libc::sockaddr_un, addr_len: libc::socklen_t, d: &[u8]) -> bool {
        // SAFETY: sendto on a live socket with a buffer and address that
        // outlive the call.
        let n = unsafe {
            libc::sendto(
                sock.as_raw_fd(),
                d.as_ptr().cast(),
                d.len(),
                libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
                (addr as *const libc::sockaddr_un).cast(),
                addr_len,
            )
        };
        n >= 0
    }

    fn write(&self, r: &Record) {
        match &self.out {
            Output::Text => {
                let line = format_text(r, &self.ident, &self.process);
                // Errors are ignored: there is nowhere left to report them
                // (and `eprintln!` would panic).
                let _ = io::stderr().lock().write_all(line.as_bytes());
            }
            Output::Journal { sock, addr, addr_len } => {
                let n = self.pending.swap(0, Ordering::Relaxed);
                if n > 0 {
                    let note = Record {
                        level: Level::WARN,
                        target: module_path!().to_string(),
                        file: None,
                        line: None,
                        message: format!("{n} log records dropped (the journal's socket was full)"),
                        fields: vec![("dropped".into(), n.to_string())],
                    };
                    let d = encode_journal(&note, &self.ident, &self.process, MAX_DATAGRAM);
                    if !self.send(sock, addr, *addr_len, &d) {
                        self.pending.fetch_add(n, Ordering::Relaxed);
                    }
                }
                let d = encode_journal(r, &self.ident, &self.process, MAX_DATAGRAM);
                if !self.send(sock, addr, *addr_len, &d) {
                    self.pending.fetch_add(1, Ordering::Relaxed);
                    self.total.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }
}

impl<S> Layer<S> for StackLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        on_new_span(attrs, id, &ctx);
    }
    fn on_record(&self, id: &Id, values: &SpanRecord<'_>, ctx: Context<'_, S>) {
        on_record(id, values, &ctx);
    }
    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        self.write(&collect(event, &ctx));
    }
}

/// Whether stderr is the journal: systemd sets `JOURNAL_STREAM`
/// (`<dev>:<inode>`) for a service whose output goes there; a child that
/// inherits stderr inherits it too. A process whose stderr was redirected
/// (a test's log file) has another device and inode.
fn stderr_is_journal() -> bool {
    let Some(v) = std::env::var_os("JOURNAL_STREAM") else {
        return false;
    };
    let Some((dev, ino)) = v.to_str().and_then(|s| s.split_once(':')) else {
        return false;
    };
    // SAFETY: an all-zero stat is valid.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: fstat of fd 2 into a live stat.
    if unsafe { libc::fstat(2, &mut st) } != 0 {
        return false;
    }
    dev.parse::<u64>().ok() == Some(st.st_dev as u64) && ino.parse::<u64>().ok() == Some(st.st_ino as u64)
}

fn ident() -> String {
    std::env::args_os()
        .next()
        .and_then(|a| Path::new(&a).file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "chibio".into())
}

/// Installs the global `tracing` subscriber of a stack process, filtered
/// by `RUST_LOG` or else `default_filter` (`info`, or an `EnvFilter`
/// string). Records go to the journal if stderr is the journal and its
/// socket is there, else as text lines to stderr. `process`: fields on
/// every record (`[("device", "M0")]` in a reactor process). If a global
/// subscriber is already set, this one is not installed.
pub fn init(default_filter: &str, process: &[(&str, &str)]) {
    let ident = ident();
    let layer = if stderr_is_journal() && Path::new(JOURNAL_SOCKET).exists() {
        StackLayer::journal_at(Path::new(JOURNAL_SOCKET), &ident, process)
            .unwrap_or_else(|_| StackLayer::text(&ident, process))
    } else {
        StackLayer::text(&ident, process)
    };
    init_layer(default_filter, layer);
}

/// Like [`init`], with the given layer (a test sends to its own socket:
/// [`StackLayer::journal_at`]).
pub fn init_layer(default_filter: &str, layer: StackLayer) {
    use tracing_subscriber::layer::SubscriberExt as _;
    use tracing_subscriber::util::SubscriberInitExt as _;
    use tracing_subscriber::EnvFilter;
    let filter = EnvFilter::try_from_default_env()
        .or_else(|_| EnvFilter::try_new(default_filter))
        .unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::registry().with(filter).with(layer).try_init();
}

/// The name of this program (`SYSLOG_IDENTIFIER`).
pub fn program_name() -> String {
    ident()
}

/// Wraps a thread's body so that it logs to the `tracing` dispatcher of
/// the thread that spawns it. Without a thread-local dispatcher (the
/// processes) that is the global one anyway; a test that captures the
/// records of its own runtime ([`capture`]) gets those of the runtime's
/// threads, too.
pub fn inherit<R>(f: impl FnOnce() -> R) -> impl FnOnce() -> R {
    let d = tracing::dispatcher::get_default(|d| d.clone());
    move || tracing::dispatcher::with_default(&d, f)
}

/// Collecting records in memory, for tests: `let (d, logs) =
/// capture::dispatch(); tracing::dispatcher::with_default(&d, || ...)`.
/// Threads see it if they are spawned through [`inherit`].
pub mod capture {
    use std::sync::{Arc, Mutex};

    use tracing::{Event, Level, Subscriber};
    use tracing_subscriber::layer::{Context, Layer};
    use tracing_subscriber::registry::LookupSpan;

    use super::Record;

    /// The records captured so far (shared).
    #[derive(Clone, Debug, Default)]
    pub struct Captured(Arc<Mutex<Vec<Record>>>);

    impl Captured {
        /// Everything captured so far.
        pub fn all(&self) -> Vec<Record> {
            self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
        }
        /// The records with field `name` equal to `value`.
        pub fn with(&self, name: &str, value: &str) -> Vec<Record> {
            self.all().into_iter().filter(|r| r.field(name) == Some(value)).collect()
        }
        /// Records from `skip` on (for reading them incrementally).
        pub fn since(&self, skip: usize) -> Vec<Record> {
            self.0.lock().unwrap_or_else(|e| e.into_inner()).iter().skip(skip).cloned().collect()
        }
    }

    /// The layer: records at `max` and more severe.
    pub struct CaptureLayer {
        /// Where the records go.
        pub logs: Captured,
        /// The least severe level kept.
        pub max: Level,
    }

    impl<S> Layer<S> for CaptureLayer
    where
        S: Subscriber + for<'a> LookupSpan<'a>,
    {
        fn on_new_span(&self, attrs: &tracing::span::Attributes<'_>, id: &tracing::span::Id, ctx: Context<'_, S>) {
            super::on_new_span(attrs, id, &ctx);
        }
        fn on_record(&self, id: &tracing::span::Id, values: &tracing::span::Record<'_>, ctx: Context<'_, S>) {
            super::on_record(id, values, &ctx);
        }
        fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
            if *event.metadata().level() <= self.max {
                let r = super::collect(event, &ctx);
                self.logs.0.lock().unwrap_or_else(|e| e.into_inner()).push(r);
            }
        }
    }

    /// A dispatcher capturing records at INFO and more severe.
    pub fn dispatch() -> (tracing::Dispatch, Captured) {
        use tracing_subscriber::layer::SubscriberExt as _;
        let logs = Captured::default();
        let s = tracing_subscriber::registry().with(CaptureLayer { logs: logs.clone(), max: Level::INFO });
        (tracing::Dispatch::new(s), logs)
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use tracing_subscriber::layer::SubscriberExt as _;

    use super::*;

    /// A bound datagram socket standing in for journald.
    fn journal() -> (tempfile::TempDir, std::path::PathBuf, UnixDatagram) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.sock");
        let rx = UnixDatagram::bind(&path).unwrap();
        (dir, path, rx)
    }

    /// Splits a datagram into its fields (both forms).
    fn decode(mut d: &[u8]) -> Vec<(String, Vec<u8>)> {
        let mut out = Vec::new();
        while !d.is_empty() {
            let nl = d.iter().position(|&b| b == b'\n').unwrap();
            let line = &d[..nl];
            if let Some(eq) = line.iter().position(|&b| b == b'=') {
                out.push((String::from_utf8(line[..eq].to_vec()).unwrap(), line[eq + 1..].to_vec()));
                d = &d[nl + 1..];
            } else {
                let name = String::from_utf8(line.to_vec()).unwrap();
                let len = u64::from_le_bytes(d[nl + 1..nl + 9].try_into().unwrap()) as usize;
                let v = d[nl + 9..nl + 9 + len].to_vec();
                assert_eq!(d[nl + 9 + len], b'\n');
                out.push((name, v));
                d = &d[nl + 10 + len..];
            }
        }
        out
    }

    fn get<'a>(f: &'a [(String, Vec<u8>)], n: &str) -> Option<&'a str> {
        f.iter().find(|(k, _)| k == n).map(|(_, v)| std::str::from_utf8(v).unwrap())
    }

    fn recv(rx: &UnixDatagram) -> Vec<(String, Vec<u8>)> {
        let mut buf = vec![0u8; 256 * 1024];
        rx.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let n = rx.recv(&mut buf).unwrap();
        decode(&buf[..n])
    }

    #[test]
    fn records_go_to_the_journal_with_their_fields() {
        let (_dir, path, rx) = journal();
        let layer = StackLayer::journal_at(&path, "chibio-control", &[("device", "M0")]).unwrap();
        let s = tracing_subscriber::registry().with(layer);
        tracing::subscriber::with_default(s, || {
            let span = tracing::info_span!("run", handler = "tick");
            let _g = span.enter();
            tracing::warn!(script = "thermostat", line = 3, "handler failed: boom");
            tracing::error!(script = "od", "first\nsecond");
            tracing::debug!(device = "M0", "dup");
        });
        let f = recv(&rx);
        assert_eq!(get(&f, "MESSAGE"), Some("handler failed: boom"));
        assert_eq!(get(&f, "PRIORITY"), Some("4"));
        assert_eq!(get(&f, "SYSLOG_IDENTIFIER"), Some("chibio-control"));
        assert_eq!(get(&f, "TARGET"), Some(module_path!()));
        assert!(get(&f, "CODE_FILE").unwrap().ends_with("logging.rs"));
        assert!(get(&f, "CODE_LINE").unwrap().parse::<u32>().is_ok());
        assert_eq!(get(&f, "SCRIPT"), Some("thermostat"));
        assert_eq!(get(&f, "HANDLER"), Some("tick"));
        assert_eq!(get(&f, "LINE"), Some("3"));
        assert_eq!(get(&f, "DEVICE"), Some("M0"));
        // Multi-line: the length-prefixed form.
        let f = recv(&rx);
        assert_eq!(get(&f, "MESSAGE"), Some("first\nsecond"));
        assert_eq!(get(&f, "PRIORITY"), Some("3"));
        // The event's own DEVICE is not doubled by the process field.
        let f = recv(&rx);
        assert_eq!(get(&f, "PRIORITY"), Some("7"));
        assert_eq!(f.iter().filter(|(k, _)| k == "DEVICE").count(), 1);
    }

    #[test]
    fn field_names() {
        assert_eq!(journal_name("script").as_deref(), Some("SCRIPT"));
        assert_eq!(journal_name("exp_t").as_deref(), Some("EXP_T"));
        assert_eq!(journal_name("a.b-c").as_deref(), Some("A_B_C"));
        assert_eq!(journal_name("_secret").as_deref(), Some("SECRET"));
        assert_eq!(journal_name("9lives").as_deref(), Some("LIVES"));
        assert_eq!(journal_name("__"), None);
        assert_eq!(journal_name(&"x".repeat(100)).unwrap().len(), 64);
    }

    #[test]
    fn a_long_record_is_cut_not_split() {
        let r = Record {
            level: Level::INFO,
            target: "t".into(),
            file: None,
            line: None,
            message: "ä".repeat(MAX_DATAGRAM),
            fields: vec![("big".into(), "y".repeat(3 * MAX_FIELD))],
        };
        let d = encode_journal(&r, "x", &[], MAX_DATAGRAM);
        assert!(d.len() <= MAX_DATAGRAM, "{}", d.len());
        let f = decode(&d);
        let m = get(&f, "MESSAGE").unwrap();
        assert!(m.len() > MAX_DATAGRAM / 2 && m.chars().all(|c| c == 'ä'));
        assert_eq!(get(&f, "BIG").unwrap().len(), MAX_FIELD);
        // And it is sent as one datagram.
        let (_dir, path, rx) = journal();
        let layer = StackLayer::journal_at(&path, "x", &[]).unwrap();
        tracing::subscriber::with_default(tracing_subscriber::registry().with(layer), || {
            tracing::info!("{}", "z".repeat(4 * MAX_DATAGRAM));
        });
        let f = recv(&rx);
        assert!(get(&f, "MESSAGE").unwrap().len() > MAX_DATAGRAM / 2);
    }

    #[test]
    fn a_full_journal_drops_and_counts_without_blocking() {
        let (_dir, path, rx) = journal();
        // Small, and nothing reads: the queue fills (net.unix.max_dgram_qlen
        // or the buffer).
        let fd = rx.as_raw_fd();
        let small: libc::c_int = 4096;
        // SAFETY: setsockopt on a live socket with an int value.
        unsafe {
            libc::setsockopt(fd, libc::SOL_SOCKET, libc::SO_RCVBUF, (&small as *const libc::c_int).cast(), 4);
        }
        let layer = StackLayer::journal_at(&path, "x", &[]).unwrap();
        let dropped = layer.dropped();
        let start = Instant::now();
        let d = tracing::Dispatch::new(tracing_subscriber::registry().with(layer));
        tracing::dispatcher::with_default(&d, || {
            for i in 0..2000 {
                tracing::info!("line {i}");
            }
        });
        assert!(start.elapsed() < Duration::from_secs(5), "blocked: {:?}", start.elapsed());
        let n = dropped.load(Ordering::Relaxed);
        assert!(n > 0, "nothing dropped");
        // Read what got through; the next record carries the count.
        rx.set_nonblocking(true).unwrap();
        let mut buf = vec![0u8; 64 * 1024];
        let mut got = 0;
        while rx.recv(&mut buf).is_ok() {
            got += 1;
        }
        assert_eq!(got + n, 2000);
        rx.set_nonblocking(false).unwrap();
        tracing::dispatcher::with_default(&d, || tracing::info!("after"));
        let f = recv(&rx);
        assert_eq!(get(&f, "MESSAGE"), Some(format!("{n} log records dropped (the journal's socket was full)").as_str()));
        assert_eq!(get(&f, "DROPPED"), Some(n.to_string().as_str()));
        assert_eq!(get(&f, "PRIORITY"), Some("4"));
        assert_eq!(get(&recv(&rx), "MESSAGE"), Some("after"));
    }

    #[test]
    fn text_lines_carry_the_fields_and_read_back() {
        let r = Record {
            level: Level::WARN,
            target: "chibio_control::runtime::host".into(),
            file: None,
            line: None,
            message: "handler failed: x = {1}\nat line 3".into(),
            fields: vec![("script".into(), "od".into()), ("handler".into(), "on tick".into()), ("q".into(), "a\"}=".into())],
        };
        let t = format_text(&r, "chibio-control", &[("DEVICE".into(), "M0".into())]);
        assert!(t.contains(" WARN chibio-control chibio_control::runtime::host{device=M0 script=od handler=\"on tick\" q="), "{t}");
        let log = format!("noise before\n{t}not a record\n");
        let p = parse_text(&log);
        assert_eq!(p.len(), 1, "{p:?}");
        let l = &p[0];
        assert_eq!(l.level, Level::WARN);
        assert_eq!(l.ident, "chibio-control");
        assert_eq!(l.target, "chibio_control::runtime::host");
        assert_eq!(l.field("device"), Some("M0"));
        assert_eq!(l.field("script"), Some("od"));
        assert_eq!(l.field("handler"), Some("on tick"));
        assert_eq!(l.field("q"), Some("a\"}="));
        assert_eq!(l.message, "handler failed: x = {1}\nat line 3\nnot a record");
        // Without fields.
        let r = Record { fields: vec![], message: "plain: x".into(), ..r };
        let p = parse_text(&format_text(&r, "x", &[]));
        assert_eq!(p[0].message, "plain: x");
        assert!(p[0].fields.is_empty());
    }

    #[test]
    fn capture_and_inherit() {
        let (d, logs) = capture::dispatch();
        tracing::dispatcher::with_default(&d, || {
            tracing::warn!(script = "a", "in the test thread");
            std::thread::spawn(inherit(|| tracing::error!(script = "b", "in a child thread"))).join().unwrap();
            tracing::debug!("not captured");
        });
        let all = logs.all();
        assert_eq!(all.len(), 2, "{all:?}");
        assert_eq!(logs.with("script", "b")[0].message, "in a child thread");
    }
}
