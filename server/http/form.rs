//! A whole `multipart/form-data` body with one recording in the part named `file`.

use std::{collections::HashMap, io::Write};

pub(super) struct Form<'a> {
    pub file: &'a [u8],
    /// Every other part, by name.
    pub fields: HashMap<String, &'a str>,
    body: &'a [u8],
    boundary: String,
}

/// Read a complete body. Duplicate names or headers, a missing file, a text field that is not
/// UTF-8, and any framing a client would not send make it unreadable.
pub(super) fn parse<'a>(content_type: &str, body: &'a [u8]) -> Option<Form<'a>> {
    let (media, params) = split(content_type)?;
    if !media.eq_ignore_ascii_case("multipart/form-data") {
        return None;
    }
    let boundary = params.into_iter().find(|(name, _)| name == "boundary")?.1;
    if !(1..=70).contains(&boundary.len()) {
        return None;
    }
    let delimiter = format!("\r\n--{boundary}");
    let delimiter = delimiter.as_bytes();
    let mut rest = body.strip_prefix(&delimiter[2..])?;
    let (mut file, mut fields) = (None, HashMap::new());
    while let Some(part) = rest.strip_prefix(b"\r\n") {
        let end = find(part, delimiter)?;
        rest = &part[end + delimiter.len()..];
        let mut headers = [httparse::EMPTY_HEADER; 16];
        let httparse::Status::Complete((start, headers)) =
            httparse::parse_headers(&part[..end], &mut headers).ok()?
        else {
            return None;
        };
        let mut dispositions = headers
            .iter()
            .filter(|h| h.name.eq_ignore_ascii_case("Content-Disposition"));
        let (Some(disposition), None) = (dispositions.next(), dispositions.next()) else {
            return None;
        };
        let (kind, params) = split(str::from_utf8(disposition.value).ok()?)?;
        if !kind.eq_ignore_ascii_case("form-data") {
            return None;
        }
        let name = params.into_iter().find(|(name, _)| name == "name")?.1;
        let content = &part[start..end];
        let repeated = if name == "file" {
            file.replace(content).is_some()
        } else {
            let value = str::from_utf8(content).ok()?;
            fields.insert(name.to_owned(), value).is_some()
        };
        if repeated {
            return None;
        }
    }
    if rest != b"--" && rest != b"--\r\n" {
        return None;
    }
    Some(Form {
        file: file?,
        fields,
        body,
        boundary: boundary.to_owned(),
    })
}

impl Form<'_> {
    /// The original body with only the value of `model` changed. Without that field, a `model`
    /// part comes first.
    // Only a worker's HTTP API needs it.
    #[cfg_attr(all(target_os = "macos", target_arch = "aarch64"), allow(dead_code))]
    pub(super) fn replace_model(&self, model: &str) -> Vec<u8> {
        let mut body = Vec::with_capacity(self.body.len() + model.len() + 64);
        match self.fields.get("model") {
            Some(old) => {
                // Every field borrows its bytes from the body.
                let start = old.as_ptr() as usize - self.body.as_ptr() as usize;
                body.extend_from_slice(&self.body[..start]);
                body.extend_from_slice(model.as_bytes());
                body.extend_from_slice(&self.body[start + old.len()..]);
            }
            None => {
                let boundary = &self.boundary;
                write!(
                    body,
                    "--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n{model}\r\n"
                )
                .unwrap();
                body.extend_from_slice(self.body);
            }
        }
        body
    }
}

/// The first delimiter that ends a part: one followed by `--` or a line break. A recording may
/// contain the delimiter followed by anything else.
fn find(data: &[u8], delimiter: &[u8]) -> Option<usize> {
    let mut from = 0;
    loop {
        let at = from
            + data[from..]
                .windows(delimiter.len())
                .position(|w| w == delimiter)?;
        let after = &data[at + delimiter.len()..];
        if after.starts_with(b"--") || after.starts_with(b"\r\n") {
            return Some(at);
        }
        from = at + 1;
    }
}

/// A header value before its first `;`, and its parameters with lower-case names. Quoted values
/// stay as sent. A repeated parameter makes the header unreadable.
fn split(header: &str) -> Option<(&str, Vec<(String, &str)>)> {
    let mut params = Vec::new();
    let Some((value, mut rest)) = header.split_once(';') else {
        return Some((header.trim(), params));
    };
    while !rest.trim().is_empty() {
        let (name, after) = rest.split_once('=')?;
        let name = name.trim().to_ascii_lowercase();
        let after = after.trim_start();
        let (param, tail) = match after.strip_prefix('"') {
            Some(quoted) => {
                let mut escaped = false;
                let end = quoted.find(|c: char| {
                    let end = c == '"' && !escaped;
                    escaped = c == '\\' && !escaped;
                    end
                })?;
                (&quoted[..end], quoted[end + 1..].trim_start())
            }
            None => {
                let end = after.find(';').unwrap_or(after.len());
                (after[..end].trim_end(), &after[end..])
            }
        };
        if name.is_empty() || params.iter().any(|(n, _)| *n == name) {
            return None;
        }
        params.push((name, param));
        match tail.strip_prefix(';') {
            Some(next) => rest = next,
            None if tail.is_empty() => break,
            None => return None,
        }
    }
    Some((value.trim(), params))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TYPE: &str = "multipart/form-data; boundary=XyZ";

    fn part(name: &str, value: &str) -> String {
        format!("--XyZ\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n")
    }

    /// A recording with bytes that are not UTF-8 and delimiters that end no part.
    const RECORDING: &[u8] = b"RIFF\xff\x00\r\n-\r\n--XyZz\r\n--Xy\r\n--XyZ \r\n--XyZ-\r\n--XyZ\r";

    fn file(filename: &str) -> Vec<u8> {
        let mut part = format!(
            "--XyZ\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\n\
             Content-Type: audio/wav\r\n\r\n"
        )
        .into_bytes();
        part.extend_from_slice(RECORDING);
        part.extend_from_slice(b"\r\n");
        part
    }

    #[test]
    fn common_clients_are_read_in_either_order() {
        let mut file_first = file("a.wav");
        file_first.extend(
            [
                part("model", "whisper"),
                part("response_format", "json"),
                part("language", "en"),
            ]
            .concat()
            .bytes(),
        );
        file_first.extend_from_slice(b"--XyZ--\r\n");
        let mut fields_first = (part("model", "whisper") + &part("language", "en")).into_bytes();
        fields_first.extend(file(r#"name; \"x\".wav"#));
        fields_first.extend_from_slice(b"--XyZ--");
        for (content_type, body, count) in [
            (TYPE, file_first, 3),
            (
                "Multipart/Form-Data; charset=utf-8; Boundary=\"XyZ\"",
                fields_first,
                2,
            ),
        ] {
            let form = parse(content_type, &body).unwrap();
            assert_eq!(form.file, RECORDING);
            assert_eq!(form.fields.len(), count);
            assert_eq!(form.fields["model"], "whisper");
            assert_eq!(form.fields["language"], "en");
        }
    }

    #[test]
    fn replacing_the_model_changes_only_its_value() {
        let mut body = file("model.wav");
        body.extend((part("model", "model") + &part("language", "model")).bytes());
        body.extend_from_slice(b"--XyZ--\r\n");
        let replaced = parse(TYPE, &body).unwrap().replace_model("local/whisper");
        let expected = String::from_utf8_lossy(&body).replacen(
            "name=\"model\"\r\n\r\nmodel",
            "name=\"model\"\r\n\r\nlocal/whisper",
            1,
        );
        assert_eq!(String::from_utf8_lossy(&replaced), expected);

        let mut body = file("a.wav");
        body.extend_from_slice(b"--XyZ--");
        let added = parse(TYPE, &body).unwrap().replace_model("local/whisper");
        let form = parse(TYPE, &added).unwrap();
        assert_eq!(form.file, RECORDING);
        assert_eq!(form.fields["model"], "local/whisper");
    }

    #[test]
    fn ambiguous_or_incomplete_forms_are_refused() {
        let file = String::from_utf8_lossy(&file("a.wav")).into_owned();
        let model = part("model", "a");
        let disposition = "Content-Disposition: form-data; name=\"x\"\r\n";
        for (content_type, body) in [
            (TYPE, format!("{model}--XyZ--")),
            (TYPE, format!("{file}{model}{model}--XyZ--")),
            (TYPE, format!("{file}{file}--XyZ--")),
            (TYPE, format!("{file}{model}")),
            (TYPE, format!("{file}--XyZ")),
            (TYPE, format!("{file}--XyZ--extra")),
            (TYPE, format!("preamble\r\n{file}--XyZ--")),
            (
                TYPE,
                format!("{file}--XyZ\r\n{disposition}{disposition}\r\nb\r\n--XyZ--"),
            ),
            (
                TYPE,
                format!("{file}--XyZ\r\nContent-Type: text/plain\r\n\r\nb\r\n--XyZ--"),
            ),
            (TYPE, format!("{file}--XyZ\r\n{disposition}--XyZ--")),
            (
                TYPE,
                format!(
                    "{file}--XyZ\r\nContent-Disposition: attachment; name=\"x\"\r\n\r\nb\r\n--XyZ--"
                ),
            ),
            (
                TYPE,
                format!(
                    "{file}--XyZ\r\nContent-Disposition: form-data; name=x; name=y\r\n\r\nb\r\n--XyZ--"
                ),
            ),
            (
                "multipart/form-data; boundary=XyZ; boundary=XyZ",
                format!("{file}--XyZ--"),
            ),
            ("multipart/form-data", format!("{file}--XyZ--")),
            ("multipart/mixed; boundary=XyZ", format!("{file}--XyZ--")),
            (
                "multipart/form-data; boundary=\"XyZ",
                format!("{file}--XyZ--"),
            ),
        ] {
            assert!(parse(content_type, body.as_bytes()).is_none(), "{body:?}");
        }
        let mut text = file.into_bytes();
        text.extend_from_slice(
            b"--XyZ\r\nContent-Disposition: form-data; name=\"x\"\r\n\r\n\xff\r\n--XyZ--",
        );
        assert!(parse(TYPE, &text).is_none());
    }
}
