//! A one-shot inventory from the native audio helper, independent of capture and playback.

use super::{MAX_NATIVE_EVENT, packet_header};
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::Deserialize;
use std::{
    collections::{HashMap, HashSet},
    fmt::Write,
    io::{self, Read},
    os::fd::AsRawFd,
    process::{Child, Stdio},
    thread,
    time::{Duration, Instant},
};

const INVENTORY_EVENT: u8 = 7;
const HEADER_LEN: usize = 5;

#[derive(Debug, Deserialize)]
struct Inventory {
    // Core Audio object IDs, not names or UIDs. Zero means no default; null means unreadable.
    default_input: Option<u32>,
    default_output: Option<u32>,
    unavailable: u32,
    truncated: bool,
    devices: Vec<Endpoint>,
}

#[derive(Debug, Deserialize)]
struct Endpoint {
    id: u32,
    uid: String,
    name: String,
    // Null means the direction could not be read. False means it has no channels.
    input: Option<bool>,
    output: Option<bool>,
}

fn frame_len(header: &[u8; HEADER_LEN]) -> Result<usize> {
    let (kind, len) = packet_header(header)?;
    ensure!(
        kind == INVENTORY_EVENT,
        "Unexpected native audio inventory event"
    );
    Ok(HEADER_LEN + len)
}

fn decode(frame: &[u8]) -> Result<Inventory> {
    let header = frame
        .first_chunk()
        .context("Truncated native audio inventory header")?;
    let len = frame_len(header)?;
    ensure!(
        frame.len() >= len,
        "Truncated native audio inventory payload"
    );
    ensure!(
        frame.len() == len,
        "Unexpected data after native audio inventory"
    );
    let inventory: Inventory = serde_json::from_slice(&frame[HEADER_LEN..])
        .map_err(|_| anyhow!("Invalid native audio inventory payload"))?;
    let mut ids = HashSet::new();
    ensure!(
        inventory.devices.iter().all(|device| {
            device.id != 0
                && ids.insert(device.id)
                && !device.name.is_empty()
                && !device.uid.is_empty()
                && (device.input == Some(true) || device.output == Some(true))
        }),
        "Invalid native audio inventory endpoint"
    );
    Ok(inventory)
}

/// Quote endpoint text without passing terminal controls, line separators or bidi controls through.
fn shown(out: &mut String, text: &str) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            c if c.is_control()
                || matches!(c, '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}') =>
            {
                write!(out, "{}", c.escape_unicode()).expect("writing to a string");
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

impl Inventory {
    fn listing(&self) -> String {
        let mut uids = HashMap::new();
        for device in &self.devices {
            *uids.entry(device.uid.as_str()).or_insert(0) += 1;
        }
        let mut text =
            String::from("macOS audio devices (diagnostic only; does not select devices)\n");
        for (title, input, default) in [
            ("Microphones", true, self.default_input),
            ("Speakers", false, self.default_output),
        ] {
            writeln!(text, "{title}:").expect("writing to a string");
            let mut found = false;
            let mut found_default = false;
            for device in &self.devices {
                if (if input { device.input } else { device.output }) != Some(true) {
                    continue;
                }
                found = true;
                text.push_str("  ");
                shown(&mut text, &device.name);
                if Some(device.id) == default {
                    text.push_str(" (default)");
                    found_default = true;
                }
                text.push_str("\n      UID: ");
                shown(&mut text, &device.uid);
                if uids[device.uid.as_str()] > 1 {
                    write!(text, " (duplicate UID; Core Audio ID {})", device.id)
                        .expect("writing to a string");
                }
                if device.input.is_none() {
                    text.push_str(" (input capability unavailable)");
                }
                if device.output.is_none() {
                    text.push_str(" (output capability unavailable)");
                }
                text.push('\n');
            }
            if !found {
                text.push_str("  none found\n");
            }
            match default {
                None => text.push_str("  system default unavailable\n"),
                Some(0) => text.push_str("  no system default\n"),
                Some(_) if !found_default => {
                    text.push_str("  system default not in this inventory\n")
                }
                Some(_) => {}
            }
        }
        if self.unavailable != 0 {
            writeln!(
                text,
                "Devices disconnected or unreadable: {}",
                self.unavailable
            )
            .expect("writing to a string");
        }
        if self.truncated {
            text.push_str("Inventory limit reached; some devices were omitted.\n");
        }
        text
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn list(cache: &std::path::Path) -> Result<String> {
    let mut child = std::process::Command::new(super::prepare_helper(cache)?)
        .arg("--devices")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("Could not start the native audio inventory helper")?;
    Ok(inventory(&mut child, Duration::from_secs(5))?.listing())
}

fn inventory(child: &mut Child, timeout: Duration) -> Result<Inventory> {
    let result = receive(child, timeout).and_then(|frame| decode(&frame));
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

/// Drain at most one frame, and require both EOF and a successful exit before using it. A
/// nonblocking pipe keeps the deadline independent of the child's writes and pipe lifetime.
fn receive(child: &mut Child, timeout: Duration) -> Result<Vec<u8>> {
    let deadline = Instant::now() + timeout;
    let mut output = child.stdout.take().expect("piped inventory stdout");
    // SAFETY: `output` owns the open read end; F_SETFL takes an integer status flag.
    if unsafe { libc::fcntl(output.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } == -1 {
        return Err(io::Error::last_os_error())
            .context("Could not configure the audio inventory pipe");
    }
    let mut bytes = Vec::new();
    let mut chunk = [0; 8192];
    let mut limit = HEADER_LEN + MAX_NATIVE_EVENT;
    let mut eof = false;
    loop {
        ensure!(
            Instant::now() < deadline,
            "Native audio inventory timed out"
        );
        if !eof {
            match output.read(&mut chunk) {
                Ok(0) => eof = true,
                Ok(n) => {
                    ensure!(
                        bytes.len() + n <= limit,
                        "Unexpected data after native audio inventory"
                    );
                    let had_header = bytes.len() >= HEADER_LEN;
                    bytes.extend_from_slice(&chunk[..n]);
                    if !had_header && let Some(header) = bytes.first_chunk() {
                        limit = frame_len(header)?;
                        ensure!(
                            bytes.len() <= limit,
                            "Unexpected data after native audio inventory"
                        );
                    }
                    continue;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => {
                    return Err(error).context("Could not read the native audio inventory");
                }
            }
        }
        if let Some(status) = child
            .try_wait()
            .context("Could not wait for the audio inventory helper")?
        {
            if !status.success() {
                bail!("The native audio inventory helper failed ({status})");
            }
            if eof {
                return Ok(bytes);
            }
        }
        thread::sleep(
            Duration::from_millis(10).min(deadline.saturating_duration_since(Instant::now())),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::process::Command;

    fn packet(payload: &[u8]) -> Vec<u8> {
        let mut bytes = vec![INVENTORY_EVENT];
        bytes.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        bytes.extend_from_slice(payload);
        bytes
    }

    fn snapshot(input: Option<u32>, output: Option<u32>, devices: Vec<Value>) -> Value {
        json!({"default_input": input, "default_output": output, "devices": devices,
               "unavailable": 0, "truncated": false})
    }

    fn endpoint(
        id: u32,
        uid: &str,
        name: &str,
        input: Option<bool>,
        output: Option<bool>,
    ) -> Value {
        json!({"id": id, "uid": uid, "name": name, "input": input, "output": output})
    }

    fn listing(snapshot: Value) -> String {
        decode(&packet(&serde_json::to_vec(&snapshot).unwrap()))
            .unwrap()
            .listing()
    }

    #[test]
    fn empty_inventory_distinguishes_no_default_from_unreadable_default() {
        let text = listing(snapshot(Some(0), None, vec![]));
        assert_eq!(
            text,
            concat!(
                "macOS audio devices (diagnostic only; does not select devices)\n",
                "Microphones:\n  none found\n  no system default\n",
                "Speakers:\n  none found\n  system default unavailable\n",
            )
        );
    }

    #[test]
    fn an_output_only_inventory_does_not_invent_an_input() {
        let text = listing(snapshot(
            Some(4),
            Some(4),
            vec![endpoint(4, "out", "Headphones", Some(false), Some(true))],
        ));
        assert!(
            text.contains("Microphones:\n  none found\n  system default not in this inventory\n")
        );
        assert!(text.contains("Speakers:\n  \"Headphones\" (default)\n      UID: \"out\"\n"));
    }

    #[test]
    fn duplex_and_same_name_endpoints_match_defaults_by_id_and_direction() {
        let text = listing(snapshot(
            Some(2),
            Some(3),
            vec![
                endpoint(1, "mic", "USB", Some(true), Some(false)),
                endpoint(2, "duplex", "USB", Some(true), Some(true)),
                endpoint(3, "out", "Speaker", Some(false), Some(true)),
            ],
        ));
        let (_, directions) = text.split_once("Microphones:\n").unwrap();
        let (microphones, speakers) = directions.split_once("Speakers:\n").unwrap();
        assert_eq!(
            microphones,
            "  \"USB\"\n      UID: \"mic\"\n  \"USB\" (default)\n      UID: \"duplex\"\n"
        );
        assert_eq!(
            speakers,
            "  \"USB\"\n      UID: \"duplex\"\n  \"Speaker\" (default)\n      UID: \"out\"\n"
        );
    }

    #[test]
    fn stale_wrong_direction_defaults_duplicate_uids_and_incomplete_reads_are_visible() {
        let mut data = snapshot(
            Some(2),
            Some(90),
            vec![
                endpoint(1, "shared", "Mic", Some(true), None),
                endpoint(2, "shared", "Out", Some(false), Some(true)),
            ],
        );
        data["unavailable"] = json!(2);
        data["truncated"] = json!(true);
        let text = listing(data);
        assert_eq!(
            text.matches("system default not in this inventory").count(),
            2
        );
        assert!(!text.contains("(default)"));
        assert!(text.contains(
            "\"shared\" (duplicate UID; Core Audio ID 1) (output capability unavailable)"
        ));
        assert!(text.contains("\"shared\" (duplicate UID; Core Audio ID 2)"));
        assert!(text.contains("Devices disconnected or unreadable: 2"));
        assert!(text.contains("Inventory limit reached; some devices were omitted."));
    }

    #[test]
    fn display_escapes_endpoint_controls_without_conflating_raw_uids() {
        let text = listing(snapshot(
            Some(1),
            Some(0),
            vec![
                endpoint(
                    1,
                    "uid\u{202e}",
                    "Café\n\x1b\u{009b}\u{2028}\u{2029}\u{2066}\"",
                    Some(true),
                    Some(false),
                ),
                endpoint(2, r"uid\u{202e}", "Other", Some(true), Some(false)),
            ],
        ));
        assert!(text.contains(r#""Café\u{a}\u{1b}\u{9b}\u{2028}\u{2029}\u{2066}\"" (default)"#));
        assert!(text.contains(r#"UID: "uid\u{202e}""#));
        assert!(text.contains(r#"UID: "uid\\u{202e}""#));
        assert!(!text.contains("duplicate UID"));
    }

    #[test]
    fn rejects_bad_frames_and_endpoints_without_echoing_child_text() {
        let data = snapshot(Some(0), Some(0), vec![]);
        let mut payload = serde_json::to_vec(&data).unwrap();
        let valid = packet(&payload);
        payload.resize(MAX_NATIVE_EVENT, b' ');
        assert!(decode(&packet(&payload)).unwrap().devices.is_empty());
        for end in 0..valid.len() {
            assert!(decode(&valid[..end]).is_err());
        }
        let mut extra = valid.clone();
        extra.extend(&valid);
        assert!(
            decode(&extra)
                .unwrap_err()
                .to_string()
                .contains("Unexpected data")
        );
        let mut wrong_kind = valid;
        wrong_kind[0] = 4;
        assert!(decode(&wrong_kind).is_err());
        let mut oversized = [INVENTORY_EVENT; HEADER_LEN];
        oversized[1..].copy_from_slice(&((MAX_NATIVE_EVENT + 1) as u32).to_le_bytes());
        assert!(
            decode(&oversized)
                .unwrap_err()
                .to_string()
                .contains("protocol limit")
        );
        let bad = packet(br#"{"devices":"private-device-text"}"#);
        assert_eq!(
            decode(&bad).unwrap_err().to_string(),
            "Invalid native audio inventory payload"
        );
        let microphone = endpoint(1, "mic", "Mic", Some(true), Some(false));
        let duplicate_id = snapshot(Some(1), Some(0), vec![microphone.clone(), microphone]);
        assert!(decode(&packet(&serde_json::to_vec(&duplicate_id).unwrap())).is_err());
    }

    fn child(script: &str) -> Child {
        Command::new("/bin/sh")
            .args(["-c", script])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }

    fn assert_reaped(pid: u32) {
        let mut status = 0;
        // SAFETY: waitpid writes to a valid integer; WNOHANG keeps a failed test from blocking.
        assert_eq!(
            unsafe { libc::waitpid(pid as libc::pid_t, &mut status, libc::WNOHANG) },
            -1
        );
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
    }

    #[test]
    fn only_a_complete_reply_from_a_successful_child_is_used() {
        let payload = serde_json::to_string(&snapshot(Some(0), Some(0), vec![])).unwrap();
        let print = format!(
            "printf '\\007\\{:03o}\\000\\000\\000%s' '{payload}';",
            payload.len()
        );
        let mut good = child(&print);
        assert!(
            inventory(&mut good, Duration::from_secs(5))
                .unwrap()
                .devices
                .is_empty()
        );
        assert_reaped(good.id());
        let mut failed = child(&format!("{print} exit 9"));
        let error = inventory(&mut failed, Duration::from_secs(5)).unwrap_err();
        assert!(error.to_string().contains("helper failed"), "{error}");
        assert_reaped(failed.id());
    }

    #[test]
    fn hanging_child_is_killed_and_reaped_even_after_it_closes_stdout() {
        for script in ["exec sleep 30", "exec 1>&-; exec sleep 30"] {
            let mut hung = child(script);
            let error = inventory(&mut hung, Duration::from_millis(100)).unwrap_err();
            assert!(error.to_string().contains("timed out"), "{error}");
            assert_reaped(hung.id());
        }
    }

    #[test]
    fn extra_data_kills_and_reaps_a_helper_without_waiting_for_eof() {
        let mut extra = child("printf '\\007\\000\\000\\000\\000x'; exec sleep 30");
        let error = inventory(&mut extra, Duration::from_secs(5)).unwrap_err();
        assert!(error.to_string().contains("Unexpected data"), "{error}");
        assert_reaped(extra.id());
    }
}
