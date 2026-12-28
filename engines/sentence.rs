//! Western punctuation before whitespace, shared by live and file speech.

/// Keep the Supertonic title and initial rules when splitting text upstream.
/// A number alone at the start of a passage is also a likely list marker.
pub(crate) fn ends_sentence(before: &str) -> bool {
    const ABBREVIATIONS: [&str; 19] = [
        "Mr.", "Mrs.", "Ms.", "Dr.", "Prof.", "Sr.", "Jr.", "Ph.D.", "etc.", "e.g.", "i.e.", "vs.",
        "Inc.", "Ltd.", "Co.", "Corp.", "St.", "Ave.", "Blvd.",
    ];
    let Some(stem) = before.strip_suffix('.') else {
        return before.ends_with(['!', '?']);
    };
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let mut tail = stem.chars().rev();
    let initial = matches!(tail.next(), Some('A'..='Z')) && !tail.next().is_some_and(word);
    let line = stem.rsplit(['\n', '\r']).next().unwrap_or_default();
    !initial
        && !line.trim_start().bytes().all(|c| c.is_ascii_digit())
        && !ABBREVIATIONS.iter().any(|&a| {
            before
                .strip_suffix(a)
                .is_some_and(|prefix| !prefix.ends_with(word))
        })
}
