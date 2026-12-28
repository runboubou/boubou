use anyhow::Result;
use fancy_regex::{Captures, Regex};
use ptts::{
    Tokenizer,
    plan::{Chunk, fit_or_error},
    tts_model::MAX_TOKENS_PER_CHUNK,
};
use std::sync::LazyLock;

// Match whole phone numbers and codes, excluding prices, decimals, times and identifiers.
static NUMBER: LazyLock<Regex> = LazyLock::new(|| {
    let currency = "USD|EUR|GBP|JPY|CHF|CAD|AUD|CNY|INR|KRW";
    let dash = r"\-\u{2010}-\u{2013}\u{2212}";
    let sep = format!(r"[{dash}\x20]");
    let area = r"[2-9][0-9]{2}";
    Regex::new(&format!(
        r"(?x)
        (?<![\w./+$€£¥₩₹{dash}]) (?<!\d[,:\s]) (?<![$€£¥₩₹]\s) (?<!(?:{currency})\s)
        (?: \+[0-9][0-9(){dash}\x20]*[0-9]
          | (?:1{sep})? (?:\({area}\){sep}? | {area}{sep}) {area}{sep}[0-9]{{4}}
          | (?:\+?1\.)? {area} \. {area} \. [0-9]{{4}}
          | (?:\(0[0-9]+\){sep}? | 0[0-9]{{2,}}{sep})
            (?: [0-9]{{3,}} (?: (?:{sep}[0-9]{{3,}})+ | (?:{sep}[0-9]{{2}})+ )?
              | [0-9]{{2}} (?:{sep}[0-9]{{2}}){{2,}} )
          | [0-9]+ (?:[{dash}][0-9]+)+
          | [0-9]+ (?!\s\d)
        )
        (?! \w | [{dash}]\w | [.,:/]\d | \s?[%$€£¥₩₹] | \s(?:percent|{currency})\b
          | \s(?:[A-Z]\w+\s)?(?:dollar|euro|pound|franc|peso|rupee|yen|yuan)s?\b )"
    ))
    .unwrap()
});

fn spoken_number(captures: &Captures<'_>) -> String {
    let number = &captures[0];
    let groups: Vec<_> = number
        .split(|c: char| !c.is_ascii_digit())
        .filter(|g| !g.is_empty())
        .collect();
    let count = groups.iter().map(|g| g.len()).sum::<usize>();
    let spell = match groups.as_slice() {
        _ if groups.iter().any(|g| g.len() > 2 && g.starts_with('0')) => true,
        _ if number.starts_with(['+', '(']) => count >= 8,
        [n] => {
            let round =
                n.ends_with("000") || n.ends_with("00") && n.trim_end_matches('0').len() <= 3;
            n.len() >= 5 && !round
        }
        [a, b] => {
            let local =
                a.len() == 3 && a.as_bytes()[0] >= b'2' && !(a.ends_with('0') && b.ends_with('0'));
            b.len() == 4 && (a.len() == 5 || local)
        }
        _ => count >= 9 && groups.iter().any(|g| g.len() != 4),
    };
    if !spell {
        return number.to_owned();
    }
    const WORDS: [&str; 10] = [
        "zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine",
    ];
    let group = |g: &str| {
        g.bytes()
            .map(|d| WORDS[(d - b'0') as usize])
            .collect::<Vec<_>>()
            .join(" ")
    };
    let plus = if number.starts_with('+') { "plus " } else { "" };
    plus.to_owned() + &groups.into_iter().map(group).collect::<Vec<_>>().join(", ")
}

const CLOSERS: &str = "\"'”’)]»」』）】》";

fn normalize(input: &str) -> Result<String> {
    static SPACE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(&format!(
            r"([。｡！？][。｡！？{}]*|[、；]|[，：](?!\d))",
            fancy_regex::escape(CLOSERS)
        ))
        .unwrap()
    });
    let spaced = SPACE.try_replacen(input, 0, "$0 ")?;
    let mut text = String::new();
    for line in spaced
        .split(['\r', '\n', '\u{2028}', '\u{2029}'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !text.is_empty() {
            if !text
                .trim_end_matches(|c| CLOSERS.contains(c))
                .ends_with(['.', '!', '?', ',', ';', ':'])
            {
                text.push('.');
            }
            text.push(' ');
        }
        text.extend(line.chars().map(|c| match c {
            '’' | '‘' => '\'',
            '“' | '”' => '"',
            '。' | '｡' | '．' => '.',
            '！' => '!',
            '？' => '?',
            '，' | '、' => ',',
            '；' => ';',
            '：' => ':',
            _ => c,
        }));
    }
    let letters = input.chars().filter(|c| c.is_alphabetic());
    let latin = letters.clone().filter(|&c| c <= '\u{024f}').count();
    if input.as_bytes().iter().any(u8::is_ascii_digit) && latin * 2 >= letters.count() {
        text = NUMBER.try_replacen(&text, 0, spoken_number)?.into_owned();
    }
    Ok(text)
}

// Pocket expects sentence-final punctuation on each decoder input.
fn sentence(mut text: String) -> String {
    let core = text.trim_end_matches(|c| CLOSERS.contains(c) || c == ' ');
    if !core.is_empty() && !core.ends_with(['.', '!', '?', '…']) {
        let end = core.trim_end_matches([',', ';', ':', '-', '–', '—', ' ']);
        if end.len() < core.len() {
            text.replace_range(end.len()..core.len(), ".");
        } else {
            text.push('.');
        }
    }
    if let Some((i, c)) = text.char_indices().find(|(_, c)| !"\"'([«".contains(*c))
        && i > 0
        && c.is_lowercase()
    {
        text.replace_range(i..i + c.len_utf8(), &c.to_uppercase().to_string());
    }
    text
}

pub(super) fn prompts(tokenizer: &dyn Tokenizer, input: &str, lang: &str) -> Result<Vec<Chunk>> {
    // Kyutai keeps titles with names and avoids a sentence end at a decimal point.
    static CONTINUES: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:Mr|Mrs|Ms|Dr|Prof|Rev|vs|e\.g|i\.e)\.$|\d[.,]\d+[^\w.!?…]*$").unwrap()
    });
    // Keep English code and phone-number rules out of other languages.
    let text = if lang == "en" {
        normalize(input)?
    } else {
        input
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .filter_map(|c| match c {
                '"' | '“' | '”' | '„' | '«' | '»' | '(' | ')' | '[' | ']' => None,
                '¡' | '¿' if lang == "es" => None,
                '’' | '‘' => Some('\''),
                '–' | '—' => Some(','),
                ';' if matches!(lang, "fr" | "de") => Some(','),
                ':' if lang == "fr" => Some(','),
                _ => Some(c),
            })
            .collect()
    };
    anyhow::ensure!(!text.trim().is_empty(), crate::worker::InvalidInput);
    let mut pending = vec![text];
    let mut chunks = Vec::new();
    while let Some(mut text) = pending.pop() {
        if let Some(next) = pending.last_mut()
            && let Some((prefix, last)) = text.rsplit_once(' ')
            && CONTINUES.is_match(last)?
        {
            // Prefer the next clause break over an artificial stop before a
            // title. If that clause is too long, carry the title forward.
            let pause = next
                .match_indices(' ')
                .find(|(i, _)| next[..*i].ends_with([',', ';', ':', '.', '!', '?']))
                .map(|(i, _)| (i, sentence(format!("{text} {}", &next[..i]))));
            if let Some((end, joined)) = pause
                && tokenizer.encode(&joined)?.len() <= MAX_TOKENS_PER_CHUNK
            {
                *next = next[end + 1..].to_owned();
                text = joined;
            } else {
                *next = format!("{last} {next}");
                text.truncate(prefix.len());
            }
        }
        // Recheck the actual prompt after each cut. Punctuation or a moved title can add tokens.
        let mut chunk = Chunk::new(sentence(text), tokenizer, crate::FRAME_RATE)?;
        if chunk.tokens.len() > MAX_TOKENS_PER_CHUNK {
            let parts = fit_or_error(
                vec![chunk],
                MAX_TOKENS_PER_CHUNK,
                tokenizer,
                crate::FRAME_RATE,
            )?;
            pending.extend(parts.into_iter().rev().map(|p| p.text));
            continue;
        }
        // Pocket English keeps two more frames than the base decoder's estimate.
        chunk.frames_after_eos += 2;
        chunks.push(chunk);
    }
    // A standalone rule or closing quote can make Pocket invent speech.
    if input.contains(char::is_alphanumeric) {
        chunks.retain(|c| c.text.contains(char::is_alphanumeric));
    } else {
        chunks.truncate(1);
    }
    Ok(chunks)
}

pub(super) fn phonon(tokenizer: &dyn Tokenizer, input: &str) -> Result<Vec<Chunk>> {
    use ptts::{
        plan,
        preprocess::{Lang, Normalize},
    };
    let text = Normalize::for_lang(Lang::En).apply(input);
    anyhow::ensure!(!text.trim().is_empty(), crate::worker::InvalidInput);
    // Keep sentences separate. Lists of short commands can repeat without EOS.
    let chunks = plan::chunks(tokenizer, &text, Normalize::OFF, 1, crate::FRAME_RATE)?;
    // Phonon can stop mid-word around 45 seconds. Cut long sentences at
    // clause or word boundaries, preserving individual words the model fits.
    let mut chunks = plan::fit_with_word_limit(
        chunks,
        MAX_TOKENS_PER_CHUNK,
        plan::MAX_FIT_TOKENS,
        tokenizer,
        crate::FRAME_RATE,
    )?;
    for chunk in &mut chunks {
        // Slow voices reading lists need more than the three-token/s estimate.
        chunk.frame_budget += chunk.frame_budget / 2;
    }
    Ok(chunks)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ptts::tok::Tok;

    // A tiny Unigram vocabulary with one token per character, including the final period.
    fn tokenizer() -> Tok {
        let mut vocab = vec![("<unk>".to_owned(), 0.0)];
        vocab.extend((' '..='~').chain(['é', 'É']).map(|c| (c.to_string(), -1.0)));
        let model = serde_json::json!({
            "version": "1.0", "decoder": {"type": "Fuse"},
            "model": {"type": "Unigram", "unk_id": 0, "vocab": vocab}
        });
        Tok::from_bytes(model.to_string().as_bytes()).unwrap()
    }

    #[test]
    fn phonon_separates_commands_and_keeps_words_across_clause_breaks() -> Result<()> {
        let tok = tokenizer();
        assert!(
            phonon(&tok, "👋")
                .unwrap_err()
                .is::<crate::worker::InvalidInput>()
        );
        assert_eq!(phonon(&tok, "Go. Stop. Wait.")?.len(), 3);
        let text =
            "The river is up (again), but the sheep have stayed on the hill beside the bridge.";
        let chunks = phonon(&tok, text)?;
        assert!(
            chunks.len() > 1
                && chunks
                    .iter()
                    .all(|c| c.tokens.len() <= MAX_TOKENS_PER_CHUNK)
        );
        let words: Vec<_> = chunks
            .iter()
            .flat_map(|c| c.text.split_whitespace())
            .collect();
        assert_eq!(
            words.join(" ").to_lowercase(),
            "the river is up, again, but the sheep have stayed on the hill beside the bridge."
        );
        assert_eq!(phonon(&tok, &"é".repeat(55))?.len(), 1);
        Ok(())
    }

    #[test]
    fn reject_input_that_disappears_during_normalization() -> Result<()> {
        let tok = tokenizer();
        for (text, language) in [("()", "fr"), ("« »", "de"), ("¡¿", "es")] {
            assert!(
                prompts(&tok, text, language)
                    .unwrap_err()
                    .is::<crate::worker::InvalidInput>()
            );
        }
        assert!(!prompts(&tok, "« Bonjour »", "fr")?[0].tokens.is_empty());
        Ok(())
    }

    #[test]
    fn a_single_word_can_fill_the_chunk() {
        let word = "a".repeat(MAX_TOKENS_PER_CHUNK - 1);
        let chunks = prompts(&tokenizer(), &word, "en").unwrap();
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].tokens.len(), MAX_TOKENS_PER_CHUNK);
    }

    #[test]
    fn prepares_english_readings_and_sets_the_tail_after_eos() {
        let tokenizer = tokenizer();
        for (input, spoken, tail) in [
            ("yes", "Yes.", 5),
            (
                "Call 555‑0142.",
                "Call five five five, zero one four two.",
                3,
            ),
            ("Code 007", "Code zero zero seven.", 5),
            ("In 2026 pay $12345.67", "In 2026 pay $12345.67.", 5),
            ("From 250-1200 to 12500", "From 250-1200 to 12500.", 5),
            (
                "Pay 1，000 at 10：30\n3．5 more",
                "Pay 1,000 at 10:30. 3.5 more.",
                3,
            ),
            ("“it’s ready！”\nBye", "\"It's ready!\" Bye.", 5),
        ] {
            let parts = prompts(&tokenizer, input, "en").unwrap();
            assert_eq!(parts.len(), 1);
            assert_eq!(tokenizer.decode(&parts[0].tokens).unwrap(), spoken);
            assert_eq!(parts[0].frames_after_eos, tail);
        }
    }

    #[test]
    fn long_readings_keep_titles_and_prices_with_the_following_word() {
        let tokenizer = tokenizer();
        for (input, together) in [
            (
                // Moving the title adds four tokens to an otherwise valid 49-token piece.
                "After a long morning Dr. Miller went to collect the mail before nightfall.",
                "Dr. Miller",
            ),
            (
                "After a cold morning Dr. Miller smiled, and we all sat down to dinner.",
                "morning Dr. Miller smiled.",
            ),
            (
                "There was a fee of $822.95, which was due before the next evening.",
                "$822.95, which",
            ),
            (
                "The two ferry tickets cost us $12.50. Everybody waited beside the harbour until dawn.",
                "cost us $12.50.",
            ),
            (
                "Before the last ferry sailed, we stopped at a small cafe by the sea.",
                "sailed.",
            ),
        ] {
            let mut spoken = Vec::new();
            for part in prompts(&tokenizer, input, "en").unwrap() {
                assert!(part.tokens.len() <= 50);
                let text = tokenizer.decode(&part.tokens).unwrap();
                assert!(text.ends_with('.'), "{text}");
                spoken.push(text);
            }
            assert!(spoken.iter().any(|s| s.contains(together)), "{spoken:?}");
        }
    }

    #[test]
    fn fits_whole_prepared_prompts_without_losing_words_or_splitting_utf8() {
        let tokenizer = tokenizer();
        for input in ["é".repeat(50), "garden ".repeat(100) + "gate"] {
            let mut spoken = String::new();
            for part in prompts(&tokenizer, &input, "en").unwrap() {
                assert!(part.tokens.len() <= 50);
                spoken.push_str(&tokenizer.decode(&part.tokens).unwrap());
            }
            assert_eq!(
                spoken.replace([' ', '.'], "").to_lowercase(),
                input.replace(' ', "")
            );
        }
    }
}
