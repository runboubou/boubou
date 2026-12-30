//! One binary part and a set of distinct text fields.

use std::collections::HashMap;

pub(crate) struct Form<'a> {
    pub file: &'a [u8],
    /// Every other part, by name.
    pub fields: HashMap<&'a str, &'a str>,
}

pub(crate) enum Content<'a> {
    Json,
    Multipart(&'a str),
}

pub(super) fn content_type(header: &str) -> Option<Content<'_>> {
    let (media, params) = split(header)?;
    if media.eq_ignore_ascii_case("application/json") {
        return Some(Content::Json);
    }
    if !media.eq_ignore_ascii_case("multipart/form-data") {
        return None;
    }
    let boundary = params.into_iter().find(|(name, _)| name == "boundary")?.1;
    // RFC 2046 section 5.1.1. Internal spaces require a quoted parameter.
    ((1..=70).contains(&boundary.len())
        && !boundary.ends_with(' ')
        && boundary
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"'()+_,-./:=? ".contains(&b)))
    .then_some(Content::Multipart(boundary))
}

/// A malformed part reports its field name as soon as it is known.
pub(crate) fn parse<'a>(boundary: &str, body: &'a [u8]) -> Result<Form<'a>, &'a str> {
    let delimiter = format!("\r\n--{boundary}");
    let delimiter = delimiter.as_bytes();
    let mut rest = body.strip_prefix(&delimiter[2..]).ok_or("body")?;
    let (mut file, mut fields) = (None, HashMap::new());
    while let Some(part) = rest.strip_prefix(b"\r\n") {
        let (name, data) = field(part).ok_or("body")?;
        let end = find(data, delimiter).ok_or(name)?;
        let content = &data[..end];
        rest = &data[end + delimiter.len()..];
        let repeated = if name == "file" {
            file.replace(content).is_some()
        } else {
            let value = str::from_utf8(content).map_err(|_| name)?;
            fields.insert(name, value).is_some()
        };
        if repeated {
            return Err(name);
        }
    }
    if rest != b"--" && rest != b"--\r\n" {
        return Err("body");
    }
    Ok(Form {
        file: file.ok_or("file")?,
        fields,
    })
}

fn field(part: &[u8]) -> Option<(&str, &[u8])> {
    let mut headers = [httparse::EMPTY_HEADER; 16];
    let httparse::Status::Complete((start, headers)) =
        httparse::parse_headers(part, &mut headers).ok()?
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
    Some((name, &part[start..]))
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

fn token(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_|~\x60".contains(&b))
}

/// A header value before its first `;`, and its parameters with lower-case names. Quoted values
/// stay as sent. A repeated parameter makes the header unreadable.
pub(super) fn split(header: &str) -> Option<(&str, Vec<(String, &str)>)> {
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
                let param = after[..end].trim_end();
                // Preserve clients that send an unquoted filename with spaces.
                if !value.trim().eq_ignore_ascii_case("form-data") && !token(param) {
                    return None;
                }
                (param, &after[end..])
            }
        };
        if !token(&name) || params.iter().any(|(n, _)| *n == name) {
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

    fn form<'a>(header: &str, bytes: &'a [u8]) -> Option<Form<'a>> {
        let Content::Multipart(boundary) = content_type(header)? else {
            return None;
        };
        parse(boundary, bytes).ok()
    }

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
            let form = form(content_type, &body).unwrap();
            assert_eq!(form.file, RECORDING);
            assert_eq!(form.fields.len(), count);
            assert_eq!(form.fields["model"], "whisper");
            assert_eq!(form.fields["language"], "en");
        }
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
            assert!(form(content_type, body.as_bytes()).is_none(), "{body:?}");
        }
        assert_eq!(
            parse("XyZ", format!("{file}{model}").as_bytes()).err(),
            Some("model")
        );
        let mut text = file.into_bytes();
        text.extend_from_slice(
            b"--XyZ\r\nContent-Disposition: form-data; name=\"x\"\r\n\r\n\xff\r\n--XyZ--",
        );
        assert_eq!(parse("XyZ", &text).err(), Some("x"));
    }
}
