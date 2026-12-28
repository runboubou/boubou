//! Only committed samples cross the worker boundary. Keep sample clocks
//! continuous across decoder callbacks, including the final resampler tail.
use crate::{resample, worker::Job};
use anyhow::{Result, ensure};
#[path = "sentence.rs"]
pub(crate) mod sentence;

pub fn pcm(job: &Job, samples: &[i16]) -> Result<()> {
    for frame in samples.chunks(1920) {
        if job.cancelled() {
            break;
        }
        let bytes: Vec<_> = frame.iter().copied().flat_map(i16::to_le_bytes).collect();
        job.send(&bytes)?;
    }
    Ok(())
}

pub fn send(job: &Job, samples: &[f32], rate: u32) -> Result<()> {
    ensure!(
        rate != 0 && samples.iter().all(|v| v.is_finite()),
        "Invalid samples"
    );
    let mut converter = resample::Resampler::<24000>::new(rate);
    let mut buffer = Vec::new();
    for block in samples.chunks(4096) {
        if job.cancelled() {
            return Ok(());
        }
        if rate == 24000 {
            buffer.extend(block.iter().copied().map(resample::float_to_i16));
        } else {
            converter.push(block, &mut buffer);
        }
        pcm(job, &buffer)?;
        buffer.clear();
    }
    converter.finish(&mut buffer);
    pcm(job, &buffer)
}

/// Keep short passages intact. Prefer a sentence boundary, then a pause
/// or word boundary, then a UTF-8 boundary for one overlong word.
pub fn pieces(mut text: &str, max: usize) -> impl Iterator<Item = &str> {
    std::iter::from_fn(move || {
        text = text.trim_start();
        if text.is_empty() {
            return None;
        }
        let Some((end, _)) = text.char_indices().nth(max) else {
            return Some(std::mem::take(&mut text).trim_end());
        };
        let head = &text[..end];
        let cut = head
            .char_indices()
            .rev()
            .find_map(|(i, c)| {
                let after = i + c.len_utf8();
                ("。！？".contains(c)
                    || text[after..].starts_with(char::is_whitespace)
                        && sentence::ends_sentence(&head[..after]))
                .then_some(after)
            })
            .or_else(|| {
                (head.ends_with(char::is_alphanumeric)
                    && text[end..].starts_with(char::is_whitespace))
                .then_some(end)
            })
            .or_else(|| {
                head.char_indices().rev().find_map(|(i, c)| {
                    (c.is_whitespace() || "、，".contains(c)).then_some(i + c.len_utf8())
                })
            })
            .unwrap_or(end);
        let piece = &text[..cut];
        text = &text[cut..];
        Some(piece.trim_end())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bounded_passage_keeps_titles_and_list_markers_with_their_words() {
        assert_eq!(
            pieces("1. Ask Dr. J. Smith for help.", 19).collect::<Vec<_>>(),
            ["1. Ask Dr. J. Smith", "for help."]
        );
        assert_eq!(
            pieces("It was 5. Try again later.", 17).collect::<Vec<_>>(),
            ["It was 5.", "Try again later."]
        );
        assert_eq!(
            pieces("1. First item.\n2. Second item and more.", 24).collect::<Vec<_>>(),
            ["1. First item.", "2. Second item and more."]
        );
        assert!(sentence::ends_sentence("Call the devs."));
        assert!(!sentence::ends_sentence("Red vs."));
    }

    #[test]
    fn bounded_passages_keep_every_word_and_the_final_syllable() {
        assert_eq!(
            pieces("One. Two more words", 12).collect::<Vec<_>>(),
            ["One.", "Two more", "words"]
        );
        assert_eq!(
            pieces("3.14 €\n円です。終", 6).collect::<Vec<_>>(),
            ["3.14", "€\n円です。", "終"]
        );
        let text = "読書にはさまざまな楽しみがある".repeat(256);
        let parts: Vec<_> = pieces(&text, 160).collect();
        assert!(
            parts
                .iter()
                .all(|s| !s.is_empty() && s.chars().count() <= 160)
        );
        assert_eq!(parts.concat(), text);
    }
}
