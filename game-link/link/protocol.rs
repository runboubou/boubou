//! One single-line snapshot per direction. Only a new, coherent publication renews a lease.
use super::app::Button;
use boubou_runtime::realtime::Response;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json, ser::CharEscape};
use std::{
    collections::VecDeque,
    fs::File,
    io::{self, Read},
    path::Path,
    time::{Duration, Instant},
};

pub(super) const APP_BYTES: usize = 4 << 20;
pub(super) const HOST_BYTES: usize = 128 << 10;
pub(super) const MAX: u64 = (1 << 53) - 1;
const PREFIX: usize = 256;
const STALLED: Duration = Duration::from_secs(10);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Frame {
    v: u8,
    pub load: String,
    pub host: String,
    #[serde(rename = "pub")]
    pub publication: u64,
    pub through: u64,
    pub cut: u64,
    pub state: Input,
    pub records: VecDeque<Value>,
    pub config: Option<Value>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(super) struct Input {
    pub paused: bool,
    #[serde(default)]
    pub leave: bool,
    #[serde(default)]
    pub input: u64,
    pub key: Option<Button>,
    pub grant: Option<String>,
}

#[derive(Deserialize)]
#[serde(tag = "type", deny_unknown_fields, rename_all = "snake_case")]
pub(super) enum Request {
    Press {
        key: Button,
        grant: String,
        up: u64,
        at: u64,
    },
    Reply {
        response: Value,
        source: Option<u64>,
        #[serde(default)]
        background: bool,
        timeout_ms: Option<u64>,
    },
    Record {
        user_text: Option<String>,
        item: Option<Value>,
        after: Option<String>,
        source: Option<u64>,
    },
    Cancel {
        request: u64,
    },
    Report(super::report::Report),
}

/// The file envelope rejects an ineligible background request before reporting
/// errors inside the response, even when both are malformed.
pub(super) fn reply(
    mut raw: Value,
    source: Option<u64>,
    background: bool,
    timeout_ms: Option<u64>,
) -> Result<Response, &'static str> {
    if background
        && (source.is_some()
            || raw["conversation"] != "none"
            || raw
                .get("output_modalities")
                .is_some_and(|v| *v != json!(["text"])))
    {
        return Err("background");
    }
    if timeout_ms.is_some_and(|ms| !background || !(1..=MAX).contains(&ms)) {
        return Err("timeout_ms");
    }
    // The mailbox has no follow-up messages to complete a line.
    if raw["say"].is_object() {
        return Err("say");
    }
    // File results use sequence numbers. Keep metadata out of the session's
    // event queue but let Response reject invalid values as usual.
    if let Some(Value::Object(metadata)) = raw.get_mut("metadata") {
        metadata.clear();
    }
    Response::try_from(raw)
}

fn open(path: &Path) -> io::Result<File> {
    let mut options = File::options();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.read(true).open(path)?;
    let meta = file.metadata()?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::ErrorKind::InvalidData.into());
        }
    }
    if !meta.is_file() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(file)
}

fn prefix(load: &str, publication: u64, host: &str) -> String {
    format!(r#"{{"v":3,"load":"{load}","pub":{publication},"host":"{host}","#)
}

fn id(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

impl Frame {
    pub(super) fn idle(&self) -> bool {
        self.records.is_empty()
            && self.state.input == 0
            && self.state.key.is_none()
            && self.state.grant.is_none()
    }

    fn decode(bytes: &[u8], header: &[u8]) -> Option<Self> {
        if bytes.len() > APP_BYTES
            || !bytes
                .strip_suffix(b"\n")?
                .iter()
                .all(|b| (b' '..=b'~').contains(b))
        {
            return None;
        }
        let (value, None) = boubou_runtime::parse_json(bytes).ok()? else {
            return None;
        };
        let frame: Self = serde_json::from_value(value).ok()?;
        if frame.v != 3
            || !id(&frame.load)
            || !(frame.host.is_empty() || id(&frame.host))
            || !(1..=MAX).contains(&frame.publication)
            || frame.through > MAX
            || frame.cut > MAX
            || frame.state.input > MAX
            || (frame.state.leave
                && (frame.host.is_empty() || frame.config.is_some() || !frame.idle()))
            || !header.starts_with(prefix(&frame.load, frame.publication, &frame.host).as_bytes())
        {
            return None;
        }
        let mut last = None;
        for record in &frame.records {
            let n = record.get("seq")?.as_u64()?;
            if !(1..=MAX).contains(&n) || last.is_some_and(|i| n != i + 1) {
                return None;
            }
            last = Some(n);
        }
        Some(frame)
    }

    /// Writers truncate in place. A second open checks the publishing identity after
    /// the last byte. Both prefix reads must reach the delimiter in one operation.
    pub(super) fn read(path: &Path, seen: &mut String) -> Option<Self> {
        let mut file = open(path).ok()?;
        let mut start = [0; PREFIX];
        let first = file.read(&mut start).ok()?;
        if first == 0 || !seen.is_empty() && start[..first].starts_with(seen.as_bytes()) {
            return None;
        }
        let mut line = start[..first].to_vec();
        file.take((APP_BYTES + 1 - first) as u64)
            .read_to_end(&mut line)
            .ok()?;
        let mut verify = [0; PREFIX];
        let second = open(path).ok()?.read(&mut verify).ok()?;
        let shared = first.min(second);
        if start[..shared] != verify[..shared] {
            return None;
        }
        let frame = Self::decode(&line, &start[..shared])?;
        *seen = prefix(&frame.load, frame.publication, &frame.host);
        Some(frame)
    }
}

pub(super) struct Caption {
    pub request: u64,
    text: String,
}

impl Caption {
    pub fn new(request: u64) -> Self {
        Self {
            request,
            text: String::new(),
        }
    }

    pub fn append(&mut self, delta: &str) {
        if self.text.len() < HOST_BYTES {
            self.text.push_str(delta);
        }
    }

    // A caption yields to durable records. Keep the longest prefix of whole
    // characters that fits, including each escape and both halves of a pair.
    fn encode(&self, space: usize) -> Option<String> {
        let mut value = format!(r#","caption":{{"request":{},"text":"#, self.request);
        let mut left = space.checked_sub(value.len() + 3)?;
        let mut end = self.text.len();
        for (offset, c) in self.text.char_indices() {
            let size = match c {
                '"' | '\\' | '\n' | '\t' | '\r' => 2,
                ' '..='~' => 1,
                other => 6 * other.len_utf16(),
            };
            if size > left {
                end = offset;
                break;
            }
            left -= size;
        }
        if end == 0 {
            return None;
        }
        value += &ascii(&self.text[..end]);
        value.push('}');
        Some(value)
    }
}

/// Messages enter the outbox once. Receipt advances only over records published
/// in this binding. Until then their exact encodings survive every heartbeat.
#[derive(Default)]
pub(super) struct Outbox {
    records: VecDeque<String>,
    bytes: usize,
    ack: u64,
    published: u64,
    progress: Option<Instant>,
    room: usize,
}

// Reserve both hexadecimal components of a Realtime position as its
// process identifier and counter grow. Never interpret a received position.
fn widest_position() -> String {
    format!("p_{0:x}_{0:x}", u64::MAX)
}

/// Worst-case compact result, including a position and exact Lua counters.
pub(super) fn failure_bytes() -> usize {
    static BYTES: std::sync::LazyLock<usize> = std::sync::LazyLock::new(|| {
        ascii(&json!({"seq":MAX,"request":MAX,"type":"done","position":widest_position(),
            "status":"refused","admitted":false,"code":"insufficient_capacity","field":"context_budget.total_tokens",
            "minimum":u32::MAX,"maximum":u32::MAX})).len()+1
    });
    *BYTES
}

impl Outbox {
    /// Maximum encoded record length (excluding `"seq":...,`) that fits in a
    /// worst-case host snapshot, or `None` if even a minimal failure cannot fit.
    pub fn room(load: &str, host: &str, mut state: Value) -> Option<usize> {
        state["position"] = widest_position().into();
        state["foreground"] = MAX.into();
        state["playing"] = false.into();
        state["playback"] = "unavailable".into();
        state["voice"] = false.into();
        if state["session"].get("stt").is_some() {
            state["input"] = MAX.into();
            state["source"] = MAX.into();
            state["armed"] = false.into();
            state["grant"] = "x".repeat(24).into();
            state["mic"] = json!({"request":MAX,"status":"preparing"});
        }
        let envelope = header(load, MAX, host, MAX, MAX, &state);
        let framing = format!(r#","records":["seq":{MAX},]}}"#);
        let room = HOST_BYTES.checked_sub(envelope.len() + framing.len() + 1)?;
        (room >= failure_bytes()).then_some(room)
    }

    /// Reserve the widest possible control snapshot for this session, including
    /// sequence growth and a key grant even when no microphone is available yet.
    pub fn configure(&mut self, load: &str, host: &str, state: Value) -> bool {
        let Some(room) = Self::room(load, host, state) else {
            self.room = 0;
            return false;
        };
        self.room = room;
        true
    }

    pub fn acknowledge(&mut self, through: u64, now: Instant) -> bool {
        if through < self.ack || through > self.published {
            return false;
        }
        if through > self.ack {
            while self.ack < through {
                self.bytes -= self.records.pop_front().unwrap().len() + 1;
                self.ack += 1;
            }
            self.progress = (!self.records.is_empty()).then_some(now);
        }
        true
    }

    pub fn stalled(&self, now: Instant) -> bool {
        self.progress
            .is_some_and(|since| now.duration_since(since) >= STALLED)
    }

    pub fn queued(&self) -> usize {
        self.bytes
    }

    /// Whether any record has yet to enter a snapshot.
    pub fn unpublished(&self) -> bool {
        self.ack + (self.records.len() as u64) > self.published
    }

    pub fn push(&mut self, request: u64, mut value: Value, now: Instant) -> bool {
        value["request"] = request.into();
        value.as_object_mut().unwrap().retain(|_, v| !v.is_null());
        let mut record = ascii(&value);
        let fits = record.len() <= self.room;
        if !fits {
            // Never publish a partial tool batch. A committed edit stays committed.
            let mut failure = if value["type"] == "playback" {
                value.as_object_mut().unwrap().remove("text");
                value
            } else {
                json!({"request":request,"type":"done","status":"failed",
                    "admitted":value["admitted"].as_bool().unwrap_or(true),"position":value.get("position")})
            };
            failure["code"] = "result_too_large".into();
            failure["field"] = "output".into();
            failure.as_object_mut().unwrap().retain(|_, v| !v.is_null());
            record = ascii(&failure);
        }
        self.bytes += record.len() + 1;
        self.records.push_back(record);
        self.progress.get_or_insert(now);
        fits
    }

    /// Add the sequence at publication, once. The body is already ASCII JSON.
    pub fn snapshot(&mut self, mut head: String, caption: Option<&Caption>) -> Option<String> {
        let at = head.len();
        head.push_str(",\"records\":[");
        if head.len() + 3 > HOST_BYTES {
            return None;
        }
        for (index, record) in self.records.iter_mut().enumerate() {
            let seq = self.ack + index as u64 + 1;
            if seq > MAX {
                return None;
            }
            let number = format!(r#""seq":{seq},"#);
            let extra = if seq > self.published {
                number.len()
            } else {
                0
            };
            let separator = usize::from(index > 0);
            if head.len() + separator + record.len() + extra + 3 > HOST_BYTES {
                if index == 0 {
                    return None;
                }
                break;
            }
            if extra > 0 {
                record.insert_str(1, &number);
                self.bytes += extra;
                self.published = seq;
            }
            if index != 0 {
                head.push(',');
            }
            head += record;
        }
        head.push_str("]}\n");
        if let Some(caption) = caption.and_then(|c| c.encode(HOST_BYTES - head.len())) {
            head.insert_str(at - 1, &caption);
        }
        Some(head)
    }
}

pub(super) fn header(
    load: &str,
    publication: u64,
    host: &str,
    through: u64,
    cut: u64,
    state: &Value,
) -> String {
    format!(
        r#"{}"through":{through},"cut":{cut},"state":{}"#,
        prefix(load, publication, host),
        ascii(state)
    )
}

pub(super) fn refusal(code: &str, field: &str) -> Value {
    json!({"type":"done","admitted":false,"status":"refused","code":code,"field":field})
}

pub(super) fn rejection(code: &str, field: &str, range: Option<(u32, u32)>) -> Value {
    let mut result = refusal(code, field);
    if let Some((min, max)) = range {
        result["minimum"] = min.into();
        result["maximum"] = max.into();
    }
    result
}

/// Compact JSON in ASCII: every character outside 0x20 to 0x7E other than line feed, carriage
/// return and tab becomes `\u` and four lowercase hex digits, a surrogate pair above U+FFFF.
pub fn ascii(value: &(impl Serialize + ?Sized)) -> String {
    struct Ascii;
    impl serde_json::ser::Formatter for Ascii {
        fn write_string_fragment<W: ?Sized + io::Write>(
            &mut self,
            writer: &mut W,
            fragment: &str,
        ) -> io::Result<()> {
            if fragment.is_ascii() && !fragment.contains('\x7f') {
                return writer.write_all(fragment.as_bytes());
            }
            for c in fragment.chars() {
                if c.is_ascii() && c != '\x7f' {
                    writer.write_all(&[c as u8])?;
                } else {
                    for unit in c.encode_utf16(&mut [0; 2]) {
                        write!(writer, "\\u{unit:04x}")?;
                    }
                }
            }
            Ok(())
        }

        fn write_char_escape<W: ?Sized + io::Write>(
            &mut self,
            writer: &mut W,
            escape: CharEscape,
        ) -> io::Result<()> {
            match escape {
                CharEscape::Backspace => writer.write_all(b"\\u0008"),
                CharEscape::FormFeed => writer.write_all(b"\\u000c"),
                escape => serde_json::ser::CompactFormatter.write_char_escape(writer, escape),
            }
        }
    }
    let mut out = Vec::new();
    value
        .serialize(&mut serde_json::Serializer::with_formatter(&mut out, Ascii))
        .expect("protocol messages serialize");
    String::from_utf8(out).expect("ASCII")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_terminal_can_use_the_last_encoded_byte_but_never_split_its_calls() {
        let state = json!({"session":{},"ready":true,"position":widest_position(),
            "foreground":MAX,"playing":false,"voice":false,"playback":"unavailable"});
        let head = header("L", MAX, "H", MAX, MAX, &state);
        let mut event = json!({"type":"done","status":"completed","request":MAX,
            "position":"p2","admitted":true,"text":"","calls":[{"call_id":"c1","arguments":"{}"}]});
        let framing = format!(r#"{head},"records":["seq":{MAX},]}}"#).len() + 1;
        let available = HOST_BYTES - framing - ascii(&event).len();
        for extra in [0, 1] {
            let mut out = Outbox {
                ack: MAX - 1,
                published: MAX - 1,
                ..Outbox::default()
            };
            assert!(out.configure("L", "H", state.clone()));
            event["text"] = "x".repeat(available + extra).into();
            assert_eq!(out.push(MAX, event.clone(), Instant::now()), extra == 0);
            let snapshot = out.snapshot(head.clone(), None).unwrap();
            let mail: Value = serde_json::from_str(&snapshot).unwrap();
            let terminal = &mail["records"][0];
            assert_eq!(terminal["seq"], MAX);
            assert_eq!(terminal["position"], "p2");
            assert_eq!(terminal["admitted"], true);
            if extra == 0 {
                assert_eq!(snapshot.len(), HOST_BYTES);
                assert_eq!(terminal["calls"], event["calls"]);
            } else {
                assert_eq!(terminal["code"], "result_too_large");
                assert!(terminal.get("calls").is_none());
            }
        }
    }

    #[test]
    fn readiness_reserves_a_complete_failure_and_never_overflows() {
        let state = |n| json!({"session":{"audio":{"output":{"voice":"x".repeat(n)}}}});
        let last = Outbox::room("L", "H", state(0)).unwrap() - failure_bytes();
        let mut out = Outbox::default();
        assert!(out.configure("L", "H", state(last)));
        assert!(!out.configure("L", "H", state(last + 1)));
        assert!(!out.configure("L", "H", state(HOST_BYTES)));
        let head = |n| header("L", 1, "H", 0, 0, &state(n));
        let last = HOST_BYTES - out.snapshot(head(0), None).unwrap().len();
        assert_eq!(out.snapshot(head(last), None).unwrap().len(), HOST_BYTES);
        assert!(
            out.snapshot(head(last + 1), Some(&Caption::new(1)))
                .is_none()
        );
    }
}
