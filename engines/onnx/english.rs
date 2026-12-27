//! Number expansion for English readers that otherwise drop digits.
use regex::{Captures, Regex};
use std::sync::LazyLock;
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};
const ONES: [&str; 20] = [
    "zero",
    "one",
    "two",
    "three",
    "four",
    "five",
    "six",
    "seven",
    "eight",
    "nine",
    "ten",
    "eleven",
    "twelve",
    "thirteen",
    "fourteen",
    "fifteen",
    "sixteen",
    "seventeen",
    "eighteen",
    "nineteen",
];
const TENS: [&str; 10] = [
    "", "", "twenty", "thirty", "forty", "fifty", "sixty", "seventy", "eighty", "ninety",
];
/// Powers of 1000 up to u64. Longer digit strings are read digit by digit.
const SCALES: [&str; 7] = [
    "",
    "thousand",
    "million",
    "billion",
    "trillion",
    "quadrillion",
    "quintillion",
];
/// Irregular ordinals. Others add "th", with "y" becoming "ieth".
const ORDINALS: &str = "one:first two:second three:third five:fifth eight:eighth nine:ninth \
    twelve:twelfth";
/// Symbols spoken as words, each prefixed by its symbol.
const SPOKEN: &str = "&and %percent +plus −minus =equals @at °degrees $dollars €euros £pounds";
/// Currency, a whole number with optional thousands separators, decimals and
/// an ordinal suffix.
static NUMBER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"([$€£])?([0-9]{1,3}(?:,[0-9]{3})+|[0-9]+)(?:\.([0-9]+))?(?:(st|nd|rd|th)\b)?")
        .unwrap()
});

pub fn normalize(text: &str) -> String {
    let text: String = text.nfkd().filter(|&c| !is_combining_mark(c)).collect();
    let text = text.to_lowercase().replace(['’', 'ʼ'], "'");
    let text = NUMBER.replace_all(&text, |c: &Captures| format!(" {} ", number(&text, c)));
    let mut result = String::new();
    for c in text.chars() {
        if let Some(word) = SPOKEN.split(' ').find_map(|w| w.strip_prefix(c)) {
            result.extend([" ", word, " "]);
        } else {
            result.push(c);
        }
    }
    result
}

/// Speaks one NUMBER match. `text` is the whole input, to tell a minus sign
/// from a hyphen between words or numbers.
fn number(text: &str, c: &Captures) -> String {
    let before = &text[..c.get(0).unwrap().start()];
    let minus = before
        .strip_suffix('-')
        .is_some_and(|b| !b.ends_with(char::is_alphanumeric));
    let digits = c[2].replace(',', "");
    let mut words = match digits.parse() {
        Ok(n) if digits.len() == 1 || !digits.starts_with('0') => cardinal(n),
        _ => each(&digits),
    };
    if let Some(decimals) = c.get(3) {
        words = format!("{words} point {}", each(decimals.as_str()));
    }
    if c.get(4).is_some() {
        let (head, last) = words.rsplit_once(' ').unwrap_or(("", words.as_str()));
        let irregular = ORDINALS
            .split(' ')
            .find_map(|o| o.strip_prefix(last)?.strip_prefix(':'));
        let last = match irregular {
            Some(o) => o.to_owned(),
            None => last
                .strip_suffix('y')
                .map_or(format!("{last}th"), |s| format!("{s}ieth")),
        };
        words = format!("{head} {last}");
    }
    if minus {
        words = format!("minus {words}");
    }
    if let Some(currency) = c.get(1) {
        let name = match currency.as_str() {
            "$" => "dollar",
            "€" => "euro",
            _ => "pound",
        };
        let plural = if &c[2] == "1" && c.get(3).is_none() {
            ""
        } else {
            "s"
        };
        words = format!("{words} {name}{plural}");
    }
    words
}

fn each(digits: &str) -> String {
    let words: Vec<_> = digits
        .bytes()
        .map(|d| ONES[usize::from(d - b'0')])
        .collect();
    words.join(" ")
}

fn cardinal(n: u64) -> String {
    let (head, rest) = match n {
        0..20 => return ONES[n as usize].into(),
        20..100 => (TENS[n as usize / 10].to_owned(), n % 10),
        100..1000 => (format!("{} hundred", cardinal(n / 100)), n % 100),
        _ => {
            let scale = n.ilog(1000);
            let size = 1000u64.pow(scale);
            (
                format!("{} {}", cardinal(n / size), SCALES[scale as usize]),
                n % size,
            )
        }
    };
    if rest == 0 {
        head
    } else {
        format!("{head} {}", cardinal(rest))
    }
}
