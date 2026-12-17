//! `logs` (docs/rpc-methods.md, "Manager"): pages of the systemd journal,
//! read with `journalctl -o json` as a subprocess (the binaries are static
//! musl: no libsystemd).
//!
//! A query becomes a [`JournalRead`] ([`plan`]): journal matches (the
//! scope's units, `DEVICE`, `SCRIPT`, the process), the priority, where to
//! start and which way. A [`LogSource`] runs it and yields the entries as
//! JSON lines ([`JournalCtl`]; tests use a fake). [`read_page`] reads them
//! on the request's own task (the subprocess's pipe is async), filters the
//! text, and stops at the first of: `limit` entries, [`REPLY_BUDGET`]
//! bytes, [`MAX_SCAN`] entries read, [`SCAN_TIME`] (going newer with a
//! wait: the wait, then [`IDLE`] after the first entry). The subprocess is
//! killed when the page is done.

use std::fmt::Debug;
use std::io;
use std::path::PathBuf;
use std::pin::Pin;
use std::process::Stdio;
use std::time::Duration;

use chibio_api::control::{ControlError, ControlResult};
use chibio_api::limits::cut_text;
use chibio_api::logs::{
    DEFAULT_LOG_ENTRIES, LogDirection, LogEntry, LogPage, LogQuery, LogScope, MAX_LOG_ENTRIES, MAX_LOG_FIELD_VALUE,
    MAX_LOG_FIELDS, MAX_LOG_MESSAGE, MAX_LOG_WAIT,
};
use chibio_cq::MonoNs;
use serde_json::{Map, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader, Lines};
use tokio::time::Instant;

/// The stack's units (scope [`LogScope::Chibiosq`]).
pub const STACK_UNITS: &[&str] = &["chibiosq.service", "chibiosq-web.service"];

/// The most entries one page reads (matching or not).
pub const MAX_SCAN: usize = 20_000;
/// The longest a page reads (without a wait).
pub const SCAN_TIME: Duration = Duration::from_secs(2);
/// Going newer with a wait: after the first entry, how long to wait for
/// more before answering.
pub const IDLE: Duration = Duration::from_millis(200);
/// The entries of one answer, in JSON bytes (at least one entry).
pub const REPLY_BUDGET: usize = 128 * 1024;

/// What to read from the journal.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct JournalRead {
    /// `FIELD=value` matches: one field's values are alternatives, the
    /// fields must all match (journalctl's rule).
    pub matches: Vec<(String, String)>,
    /// Priority 0..=this.
    pub max_priority: Option<u8>,
    /// Start after this cursor (excluded).
    pub after_cursor: Option<String>,
    /// Start at this realtime (µs), without a cursor.
    pub since_us: Option<i64>,
    /// Newest first.
    pub reverse: bool,
    /// Keep waiting for new entries at the end.
    pub follow: bool,
}

/// The query as a journal read; `None` if nothing can match (a unit
/// outside the scope).
pub fn plan(q: &LogQuery, follow: bool, now_us: i64) -> Option<JournalRead> {
    let mut matches = Vec::new();
    let unit = q.process.as_deref().filter(|p| p.ends_with(".service"));
    match (q.scope, unit) {
        (LogScope::Chibiosq, Some(u)) if !STACK_UNITS.contains(&u) => return None,
        (_, Some(u)) => matches.push(("_SYSTEMD_UNIT".to_string(), u.to_string())),
        (LogScope::Chibiosq, None) => {
            matches.extend(STACK_UNITS.iter().map(|u| ("_SYSTEMD_UNIT".to_string(), u.to_string())))
        }
        (LogScope::All, None) => {}
    }
    if let (Some(p), None) = (nonempty(&q.process), unit) {
        matches.push(("SYSLOG_IDENTIFIER".to_string(), p.to_string()));
    }
    if let Some(d) = nonempty(&q.device) {
        matches.push(("DEVICE".to_string(), d.to_string()));
    }
    if let Some(s) = nonempty(&q.script) {
        matches.push(("SCRIPT".to_string(), s.to_string()));
    }
    let reverse = q.direction == LogDirection::Older;
    let after_cursor = nonempty(&q.cursor).map(str::to_string);
    let since_us = match (&after_cursor, reverse) {
        (None, false) => Some(q.since_us.unwrap_or(now_us)),
        _ => None,
    };
    Some(JournalRead {
        matches,
        max_priority: q.max_priority.map(|p| p.min(7)),
        after_cursor,
        since_us,
        reverse,
        follow: follow && !reverse,
    })
}

fn nonempty(s: &Option<String>) -> Option<&str> {
    s.as_deref().map(str::trim).filter(|s| !s.is_empty())
}

/// Reads a journal: yields its entries as `journalctl -o json` lines.
pub trait LogSource: Send + Sync + Debug {
    fn open(&self, read: &JournalRead) -> io::Result<JournalLines>;
}

/// The lines of one read; the subprocess (if any) is killed when dropped.
pub struct JournalLines {
    lines: Lines<BufReader<Pin<Box<dyn AsyncRead + Send>>>>,
    _child: Option<tokio::process::Child>,
}

impl JournalLines {
    /// Lines from `reader` (tests).
    pub fn from_reader(reader: impl AsyncRead + Send + 'static) -> JournalLines {
        JournalLines { lines: BufReader::new(Box::pin(reader) as Pin<Box<dyn AsyncRead + Send>>).lines(), _child: None }
    }

    async fn next(&mut self) -> io::Result<Option<String>> {
        self.lines.next_line().await
    }
}

/// `journalctl` as a subprocess.
#[derive(Clone, Debug)]
pub struct JournalCtl {
    /// The program (default `journalctl`, from `PATH`).
    pub program: PathBuf,
}

impl Default for JournalCtl {
    fn default() -> Self {
        JournalCtl { program: PathBuf::from("journalctl") }
    }
}

impl JournalCtl {
    /// The arguments of `read`.
    pub fn args(read: &JournalRead) -> Vec<String> {
        let mut a = vec!["--output=json".to_string(), "--no-pager".to_string(), "--quiet".to_string()];
        if read.reverse {
            a.push("--reverse".to_string());
        }
        if read.follow {
            a.push("--follow".to_string());
            a.push("--no-tail".to_string());
        }
        if let Some(c) = &read.after_cursor {
            a.push(format!("--after-cursor={c}"));
        }
        if let Some(t) = read.since_us {
            a.push(format!("--since=@{}.{:06}", t.div_euclid(1_000_000), t.rem_euclid(1_000_000)));
        }
        if let Some(p) = read.max_priority {
            a.push(format!("--priority=0..{p}"));
        }
        a.extend(read.matches.iter().map(|(f, v)| format!("{f}={v}")));
        a
    }
}

impl LogSource for JournalCtl {
    fn open(&self, read: &JournalRead) -> io::Result<JournalLines> {
        let mut child = tokio::process::Command::new(&self.program)
            .args(Self::args(read))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let out = child.stdout.take().ok_or_else(|| io::Error::other("journalctl: no stdout"))?;
        let mut l = JournalLines::from_reader(out);
        l._child = Some(child);
        Ok(l)
    }
}

/// A journal field as text: a string, bytes (lossy), the first of several
/// values.
fn field(o: &Map<String, Value>, name: &str) -> Option<String> {
    text(o.get(name)?)
}

fn text(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Array(a) if a.iter().all(Value::is_u64) => {
            let b: Vec<u8> = a.iter().filter_map(Value::as_u64).map(|x| x as u8).collect();
            Some(String::from_utf8_lossy(&b).into_owned())
        }
        Value::Array(a) => a.first().and_then(text),
        _ => None,
    }
}

/// Fields taken out of an entry, or the journal's own besides `_…`.
const KNOWN: &[&str] = &[
    "MESSAGE",
    "PRIORITY",
    "SYSLOG_IDENTIFIER",
    "DEVICE",
    "SCRIPT",
    "SYSLOG_FACILITY",
    "SYSLOG_PID",
    "SYSLOG_TIMESTAMP",
];

/// One `journalctl -o json` line as an entry and its cursor.
pub fn parse_entry(line: &str) -> Option<(LogEntry, String)> {
    let Value::Object(o) = serde_json::from_str::<Value>(line).ok()? else { return None };
    let cursor = field(&o, "__CURSOR")?;
    let time_us = field(&o, "__REALTIME_TIMESTAMP").and_then(|t| t.parse().ok()).unwrap_or(0);
    let unit = field(&o, "_SYSTEMD_UNIT");
    let process = field(&o, "SYSLOG_IDENTIFIER").or_else(|| unit.clone()).or_else(|| field(&o, "_COMM")).unwrap_or_default();
    let mut message = field(&o, "MESSAGE").unwrap_or_default();
    cut_text(&mut message, MAX_LOG_MESSAGE);
    let fields = o
        .iter()
        .filter(|(k, _)| !k.starts_with('_') && !KNOWN.contains(&k.as_str()))
        .filter_map(|(k, v)| {
            let mut v = text(v)?;
            cut_text(&mut v, MAX_LOG_FIELD_VALUE);
            Some((k.clone(), v))
        })
        .take(MAX_LOG_FIELDS)
        .collect();
    let entry = LogEntry {
        time_us,
        priority: field(&o, "PRIORITY").and_then(|p| p.parse().ok()),
        process,
        unit,
        device: field(&o, "DEVICE"),
        script: field(&o, "SCRIPT"),
        message,
        fields,
    };
    Some((entry, cursor))
}

/// The current realtime in µs.
pub fn now_us() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_micros() as i64)
}

/// One `logs` answer (see the module docs): `max_wait` (at most
/// [`MAX_LOG_WAIT`], never past `deadline`) applies going newer.
pub async fn read_page(
    source: &dyn LogSource,
    q: &LogQuery,
    max_wait: Duration,
    deadline: MonoNs,
) -> ControlResult<LogPage> {
    let now = now_us();
    let limit = q.limit.unwrap_or(DEFAULT_LOG_ENTRIES).clamp(1, MAX_LOG_ENTRIES) as usize;
    let newer = q.direction == LogDirection::Newer;
    // Answer a little before the deadline, so the answer arrives.
    let room = deadline.remaining().saturating_sub(Duration::from_millis(500));
    let wait = if newer { max_wait.min(MAX_LOG_WAIT).min(room) } else { Duration::ZERO };
    let given = nonempty(&q.cursor).map(str::to_string);
    let Some(read) = plan(q, !wait.is_zero(), now) else {
        return Ok(LogPage { entries: Vec::new(), older: None, newer: given, now_us: now });
    };
    let mut lines = source
        .open(&read)
        .map_err(|e| ControlError::Unavailable { message: format!("can't read the journal: {e}") })?;
    let start = Instant::now();
    let scan_until = start + SCAN_TIME.min(room).max(wait);
    let text = nonempty(&q.text).map(str::to_lowercase);
    let (mut entries, mut bytes, mut scanned) = (Vec::new(), 0usize, 0usize);
    let (mut first, mut last) = (None, None);
    let mut eof = false;
    loop {
        let until = if read.follow && !entries.is_empty() { scan_until.min(Instant::now() + IDLE) } else { scan_until };
        let line = match tokio::time::timeout_at(until, lines.next()).await {
            Err(_) => break,
            Ok(Ok(Some(l))) => l,
            Ok(Ok(None)) => {
                eof = true;
                break;
            }
            Ok(Err(e)) => {
                if scanned == 0 {
                    return Err(ControlError::Unavailable { message: format!("can't read the journal: {e}") });
                }
                break;
            }
        };
        let Some((entry, cursor)) = parse_entry(&line) else { continue };
        scanned += 1;
        if first.is_none() {
            first = Some(cursor.clone());
        }
        last = Some(cursor);
        if text.as_ref().is_none_or(|t| entry.message.to_lowercase().contains(t)) {
            let size = serde_json::to_vec(&entry).map_or(0, |b| b.len());
            if !entries.is_empty() && bytes + size > REPLY_BUDGET {
                // Not taken (nor skipped): the next page starts at it.
                last = entries.last().map(|(_, c): &(LogEntry, String)| c.clone());
                break;
            }
            bytes += size;
            entries.push((entry, last.clone().unwrap_or_default()));
        }
        if entries.len() >= limit || scanned >= MAX_SCAN {
            break;
        }
    }
    drop(lines);
    let mut entries: Vec<LogEntry> = entries.into_iter().map(|(e, _)| e).collect();
    let page = if read.reverse {
        entries.reverse();
        LogPage {
            entries,
            older: if eof { None } else { last },
            newer: first.or(given),
            now_us: now,
        }
    } else {
        LogPage { entries, older: first.or_else(|| given.clone()), newer: last.or(given), now_us: now }
    };
    Ok(page)
}


/// A journal in memory, with journalctl's selection rules (tests, and the
/// tests of other crates).
#[derive(Debug, Default)]
pub struct FakeJournal {
    entries: std::sync::Mutex<Vec<Map<String, Value>>>,
    /// The followers' pipes: entries added later are written to them.
    followers: std::sync::Mutex<Vec<(JournalRead, tokio::io::DuplexStream)>>,
    /// Every read, in order.
    pub reads: std::sync::Mutex<Vec<JournalRead>>,
}

impl FakeJournal {
    /// Adds an entry: `fields` plus `__CURSOR` (`c<n>`) and
    /// `__REALTIME_TIMESTAMP` (`time_us`). Followers whose read it
    /// matches get it.
    pub fn push(&self, time_us: i64, fields: &[(&str, &str)]) {
        let mut es = self.entries.lock().unwrap();
        let mut o = Map::new();
        o.insert("__CURSOR".into(), Value::String(format!("c{:06}", es.len())));
        o.insert("__REALTIME_TIMESTAMP".into(), Value::String(time_us.to_string()));
        for (k, v) in fields {
            o.insert(k.to_string(), Value::String(v.to_string()));
        }
        let line = format!("{}\n", Value::Object(o.clone()));
        for (r, w) in self.followers.lock().unwrap().iter_mut() {
            if Self::selects(r, &o) {
                // (The test runtime reads the other end; the pipe is large.)
                let _ = futures::executor::block_on(tokio::io::AsyncWriteExt::write_all(w, line.as_bytes()));
            }
        }
        es.push(o);
    }

    fn selects(r: &JournalRead, o: &Map<String, Value>) -> bool {
        let mut fields: Vec<&str> = r.matches.iter().map(|(f, _)| f.as_str()).collect();
        fields.dedup();
        let matched = fields.iter().all(|f| {
            let v = field(o, f);
            r.matches.iter().any(|(g, x)| g == f && v.as_deref() == Some(x))
        });
        let prio = r.max_priority.is_none_or(|m| field(o, "PRIORITY").and_then(|p| p.parse::<u8>().ok()).is_some_and(|p| p <= m));
        let since = r
            .since_us
            .is_none_or(|t| field(o, "__REALTIME_TIMESTAMP").and_then(|x| x.parse::<i64>().ok()).is_some_and(|x| x >= t));
        matched && prio && since
    }
}

impl LogSource for FakeJournal {
    fn open(&self, read: &JournalRead) -> io::Result<JournalLines> {
        self.reads.lock().unwrap().push(read.clone());
        let es = self.entries.lock().unwrap();
        let mut idx: Vec<usize> = (0..es.len()).collect();
        if read.reverse {
            idx.reverse();
        }
        if let Some(c) = &read.after_cursor {
            let Some(p) = idx.iter().position(|&i| field(&es[i], "__CURSOR").as_deref() == Some(c)) else {
                return Err(io::Error::other("no such cursor"));
            };
            idx.drain(..=p);
        }
        let out: String = idx
            .into_iter()
            .filter(|&i| Self::selects(read, &es[i]))
            .map(|i| format!("{}\n", Value::Object(es[i].clone())))
            .collect();
        let head = std::io::Cursor::new(out.into_bytes());
        if read.follow {
            let (w, r) = tokio::io::duplex(1 << 20);
            self.followers.lock().unwrap().push((read.clone(), w));
            Ok(JournalLines::from_reader(tokio::io::AsyncReadExt::chain(head, r)))
        } else {
            Ok(JournalLines::from_reader(head))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn far() -> MonoNs {
        MonoNs::after(Duration::from_secs(60))
    }

    const DEV: &str = "M0-abcd0000";

    /// Ten entries: even ones of the reactor process (with a device), odd
    /// ones of the hal; every third a warning; one of another unit.
    fn journal() -> FakeJournal {
        let j = FakeJournal::default();
        for i in 0..10 {
            let msg = format!("message {i}");
            let prio = if i % 3 == 0 { "4" } else { "6" };
            if i % 2 == 0 {
                j.push(1000 + i, &[
                    ("_SYSTEMD_UNIT", "chibiosq.service"),
                    ("SYSLOG_IDENTIFIER", "chibio-reactor"),
                    ("DEVICE", DEV),
                    ("SCRIPT", "thermostat"),
                    ("PRIORITY", prio),
                    ("MESSAGE", &msg),
                    ("TARGET", "chibio_script"),
                ]);
            } else {
                j.push(1000 + i, &[
                    ("_SYSTEMD_UNIT", "chibiosq.service"),
                    ("SYSLOG_IDENTIFIER", "chibio-hal"),
                    ("PRIORITY", prio),
                    ("MESSAGE", &msg),
                ]);
            }
        }
        j.push(2000, &[("_SYSTEMD_UNIT", "ssh.service"), ("_COMM", "sshd"), ("MESSAGE", "login"), ("PRIORITY", "6")]);
        j
    }

    fn msgs(p: &LogPage) -> Vec<&str> {
        p.entries.iter().map(|e| e.message.as_str()).collect()
    }

    #[test]
    fn filters_become_journal_matches() {
        let q = LogQuery {
            process: Some("chibio-hal".into()),
            device: Some(DEV.into()),
            script: Some(" ".into()),
            max_priority: Some(9),
            ..LogQuery::default()
        };
        let r = plan(&q, true, 5).unwrap();
        assert_eq!(r.max_priority, Some(7));
        assert!(r.reverse && !r.follow && r.since_us.is_none());
        let args = JournalCtl::args(&r);
        assert_eq!(args, [
            "--output=json",
            "--no-pager",
            "--quiet",
            "--reverse",
            "--priority=0..7",
            "_SYSTEMD_UNIT=chibiosq.service",
            "_SYSTEMD_UNIT=chibiosq-web.service",
            "SYSLOG_IDENTIFIER=chibio-hal",
            &format!("DEVICE={DEV}"),
        ]);
        // All: no unit match; a unit as the process.
        let q = LogQuery { scope: LogScope::All, process: Some("ssh.service".into()), ..LogQuery::default() };
        assert_eq!(plan(&q, false, 0).unwrap().matches, [("_SYSTEMD_UNIT".to_string(), "ssh.service".to_string())]);
        // A unit outside the stack's scope matches nothing.
        let q = LogQuery { process: Some("ssh.service".into()), ..LogQuery::default() };
        assert_eq!(plan(&q, false, 0), None);
        let q = LogQuery { process: Some("chibiosq-web.service".into()), ..LogQuery::default() };
        assert_eq!(plan(&q, false, 0).unwrap().matches.len(), 1);
        // Newer: after the cursor, else since (else now); a follow.
        let q = LogQuery { direction: LogDirection::Newer, cursor: Some("c1".into()), ..LogQuery::default() };
        let r = plan(&q, true, 5).unwrap();
        assert!(r.follow && !r.reverse && r.since_us.is_none());
        assert_eq!(
            JournalCtl::args(&r)[3..5],
            ["--follow".to_string(), "--no-tail".to_string()]
        );
        assert!(JournalCtl::args(&r).contains(&"--after-cursor=c1".to_string()));
        let q = LogQuery { direction: LogDirection::Newer, ..LogQuery::default() };
        assert_eq!(plan(&q, false, 1_500_000_123).unwrap().since_us, Some(1_500_000_123));
        assert!(JournalCtl::args(&plan(&q, false, 1_500_000_123).unwrap()).contains(&"--since=@1500.000123".to_string()));
    }

    #[test]
    fn parses_journal_json() {
        let l = r#"{"__CURSOR":"s=1;i=2","__REALTIME_TIMESTAMP":"1700000000123456","PRIORITY":"3",
            "_SYSTEMD_UNIT":"chibiosq.service","_COMM":"chibio-hal","MESSAGE":[104,105,255],
            "SYSLOG_IDENTIFIER":"chibio-hal","TARGET":"chibio_hal","CODE_LINE":"12","_PID":"5"}"#;
        let (e, c) = parse_entry(l).unwrap();
        assert_eq!(c, "s=1;i=2");
        assert_eq!(e.time_us, 1_700_000_000_123_456);
        assert_eq!(e.priority, Some(3));
        assert_eq!(e.process, "chibio-hal");
        assert_eq!(e.unit.as_deref(), Some("chibiosq.service"));
        assert_eq!(e.message, "hi\u{fffd}");
        assert_eq!(e.fields.keys().collect::<Vec<_>>(), ["CODE_LINE", "TARGET"]);
        // A plain line under a unit: no identifier, the unit is the process.
        let (e, _) = parse_entry(r#"{"__CURSOR":"x","_SYSTEMD_UNIT":"a.service","MESSAGE":"m"}"#).unwrap();
        assert_eq!((e.process.as_str(), e.priority, e.device), ("a.service", None, None));
        assert!(parse_entry("not json").is_none());
        // A long message is cut.
        let long = format!(r#"{{"__CURSOR":"x","MESSAGE":"{}"}}"#, "a".repeat(MAX_LOG_MESSAGE * 2));
        assert_eq!(parse_entry(&long).unwrap().0.message.len(), MAX_LOG_MESSAGE);
    }

    #[tokio::test]
    async fn pages_back_in_time_with_cursors() {
        let j = journal();
        let q = LogQuery { limit: Some(4), ..LogQuery::default() };
        let p = read_page(&j, &q, Duration::ZERO, far()).await.unwrap();
        // The stack's scope: not the ssh entry. Oldest first.
        assert_eq!(msgs(&p), ["message 6", "message 7", "message 8", "message 9"]);
        assert_eq!(p.newer.as_deref(), Some("c000009"));
        assert_eq!(p.older.as_deref(), Some("c000006"));
        let p2 = read_page(&j, &LogQuery { cursor: p.older.clone(), ..q.clone() }, Duration::ZERO, far()).await.unwrap();
        assert_eq!(msgs(&p2), ["message 2", "message 3", "message 4", "message 5"]);
        let p3 = read_page(&j, &LogQuery { cursor: p2.older.clone(), ..q.clone() }, Duration::ZERO, far()).await.unwrap();
        assert_eq!(msgs(&p3), ["message 0", "message 1"]);
        assert_eq!(p3.older, None, "the start is reached");
        // Scope all: the ssh entry, its unit as the process.
        let p = read_page(&j, &LogQuery { scope: LogScope::All, limit: Some(1), ..LogQuery::default() }, Duration::ZERO, far())
            .await
            .unwrap();
        assert_eq!(p.entries[0].process, "ssh.service");
    }

    #[tokio::test]
    async fn filters_select_entries() {
        let j = journal();
        let page = |q: LogQuery| {
            let j = &j;
            async move { read_page(j, &q, Duration::ZERO, far()).await.unwrap() }
        };
        let p = page(LogQuery { process: Some("chibio-hal".into()), ..LogQuery::default() }).await;
        assert_eq!(msgs(&p), ["message 1", "message 3", "message 5", "message 7", "message 9"]);
        let p = page(LogQuery { max_priority: Some(4), ..LogQuery::default() }).await;
        assert_eq!(msgs(&p), ["message 0", "message 3", "message 6", "message 9"]);
        let p = page(LogQuery { device: Some(DEV.into()), script: Some("thermostat".into()), ..LogQuery::default() }).await;
        assert_eq!(p.entries.len(), 5);
        assert_eq!(p.entries[0].device.as_deref(), Some(DEV));
        assert_eq!(p.entries[0].script.as_deref(), Some("thermostat"));
        assert_eq!(p.entries[0].fields.get("TARGET").map(String::as_str), Some("chibio_script"));
        let p = page(LogQuery { text: Some("MESSAGE 7".into()), ..LogQuery::default() }).await;
        assert_eq!(msgs(&p), ["message 7"]);
        // The text filter reads past what doesn't match: the cursors are the
        // read's.
        let p = page(LogQuery { text: Some("nothing".into()), ..LogQuery::default() }).await;
        assert!(p.entries.is_empty());
        assert_eq!((p.older, p.newer.as_deref()), (None, Some("c000009")));
    }

    #[tokio::test]
    async fn a_reply_fits_its_budget() {
        let j = FakeJournal::default();
        let big = "x".repeat(MAX_LOG_MESSAGE);
        for i in 0..100 {
            j.push(i, &[("_SYSTEMD_UNIT", "chibiosq.service"), ("MESSAGE", &big)]);
        }
        let q = LogQuery { limit: Some(1000), ..LogQuery::default() };
        let p = read_page(&j, &q, Duration::ZERO, far()).await.unwrap();
        let n = p.entries.len();
        assert!(n > 1 && n < 100, "{n}");
        assert!(serde_json::to_vec(&p.entries).unwrap().len() <= REPLY_BUDGET + 64);
        // The next page starts right after the last one taken.
        let p2 = read_page(&j, &LogQuery { cursor: p.older, ..q }, Duration::ZERO, far()).await.unwrap();
        assert_eq!(p2.entries.last().unwrap().time_us, p.entries[0].time_us - 1);
    }

    #[tokio::test]
    async fn newer_follows_and_waits() {
        let j = std::sync::Arc::new(journal());
        let q = LogQuery { direction: LogDirection::Newer, cursor: Some("c000008".into()), ..LogQuery::default() };
        // Without a wait: what is there.
        let p = read_page(j.as_ref(), &q, Duration::ZERO, far()).await.unwrap();
        assert_eq!(msgs(&p), ["message 9"]);
        assert_eq!(p.newer.as_deref(), Some("c000009"));
        // Waiting: nothing comes, the same cursor after the wait.
        let q = LogQuery { cursor: p.newer.clone(), ..q };
        let t = Instant::now();
        let p = read_page(j.as_ref(), &q, Duration::from_millis(300), far()).await.unwrap();
        assert!(p.entries.is_empty() && t.elapsed() >= Duration::from_millis(300));
        assert_eq!(p.newer.as_deref(), Some("c000009"));
        assert!(j.reads.lock().unwrap().last().unwrap().follow);
        // An entry that comes during the wait is answered at once.
        let j2 = j.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            j2.push(3000, &[("_SYSTEMD_UNIT", "chibiosq-web.service"), ("MESSAGE", "late")]);
        });
        let t = Instant::now();
        let p = read_page(j.as_ref(), &q, Duration::from_secs(5), far()).await.unwrap();
        assert_eq!(msgs(&p), ["late"]);
        assert!(t.elapsed() < Duration::from_secs(2));
        // Without a cursor: from `since_us`.
        let q = LogQuery { direction: LogDirection::Newer, since_us: Some(1008), ..LogQuery::default() };
        let p = read_page(j.as_ref(), &q, Duration::ZERO, far()).await.unwrap();
        assert_eq!(msgs(&p), ["message 8", "message 9", "late"]);
    }

    #[tokio::test]
    async fn the_wait_ends_before_the_deadline() {
        let j = journal();
        let q = LogQuery { direction: LogDirection::Newer, cursor: Some("c000009".into()), ..LogQuery::default() };
        let t = Instant::now();
        let p = read_page(&j, &q, Duration::from_secs(10), MonoNs::after(Duration::from_millis(800))).await.unwrap();
        assert!(p.entries.is_empty());
        assert!(t.elapsed() < Duration::from_millis(700), "{:?}", t.elapsed());
    }

    /// A fake `journalctl` program: its arguments and its output.
    #[tokio::test]
    async fn runs_journalctl() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let prog = d.path().join("journalctl");
        let args = d.path().join("args");
        std::fs::write(
            &prog,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\n\
                 echo '{{\"__CURSOR\":\"b\",\"__REALTIME_TIMESTAMP\":\"2\",\"MESSAGE\":\"second\",\"SYSLOG_IDENTIFIER\":\"chibio-hal\"}}'\n\
                 echo '{{\"__CURSOR\":\"a\",\"__REALTIME_TIMESTAMP\":\"1\",\"MESSAGE\":\"first\"}}'\n",
                args.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&prog, std::fs::Permissions::from_mode(0o755)).unwrap();
        let src = JournalCtl { program: prog };
        let p = read_page(&src, &LogQuery { process: Some("chibio-hal".into()), ..LogQuery::default() }, Duration::ZERO, far())
            .await
            .unwrap();
        assert_eq!(msgs(&p), ["first", "second"]);
        assert_eq!((p.older, p.newer.as_deref()), (None, Some("b")));
        let a = std::fs::read_to_string(&args).unwrap();
        assert!(a.contains("--reverse\n") && a.contains("SYSLOG_IDENTIFIER=chibio-hal\n"), "{a}");
        // No such program: Unavailable.
        let src = JournalCtl { program: d.path().join("none") };
        let e = read_page(&src, &LogQuery::default(), Duration::ZERO, far()).await.unwrap_err();
        assert!(matches!(e, ControlError::Unavailable { .. }), "{e:?}");
    }
}
