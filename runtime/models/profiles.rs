//! Languages and voice metadata.
pub use crate::platform::memory;

#[derive(Debug, Clone, Copy)]
pub struct Download<'a> {
    pub name: &'a str,
    pub url: &'a str,
    pub size: u64,
    pub sha256: &'a str,
}

/// Parakeet TDT v3 detects one of these languages automatically.
pub fn parakeet_languages() -> impl Iterator<Item = &'static str> {
    [
        "en", "bg", "hr", "cs", "da", "nl", "et", "fi", "fr", "de", "el", "hu", "it", "lv", "lt",
        "pl", "pt", "ro", "ru", "sk", "sl", "es", "sv", "uk", "mt",
    ]
    .into_iter()
}

/// Qwen3-TTS names reserved by the voice library.
pub const VOICES: [(&str, &str); 9] = [
    ("Aiden", "English"),
    ("Ryan", "English"),
    ("Ono_Anna", "Japanese"),
    ("Sohee", "Korean"),
    ("Vivian", "Chinese"),
    ("Serena", "Chinese"),
    ("Uncle_Fu", "Chinese"),
    ("Dylan", "Chinese"),
    ("Eric", "Chinese"),
];

/// Codes for recognition and generation. The first ten are Qwen3-TTS languages,
/// followed by twenty more for VoxCPM2. Speech bindings can support a subset.
pub const LANGUAGES: [(&str, &str); 100] = [
    ("en", "English"),
    ("ja", "Japanese"),
    ("zh", "Chinese"),
    ("ko", "Korean"),
    ("es", "Spanish"),
    ("fr", "French"),
    ("de", "German"),
    ("pt", "Portuguese"),
    ("it", "Italian"),
    ("ru", "Russian"),
    ("nl", "Dutch"),
    ("hi", "Hindi"),
    ("ar", "Arabic"),
    ("my", "Burmese"),
    ("da", "Danish"),
    ("fi", "Finnish"),
    ("el", "Greek"),
    ("he", "Hebrew"),
    ("id", "Indonesian"),
    ("km", "Khmer"),
    ("lo", "Lao"),
    ("ms", "Malay"),
    ("no", "Norwegian"),
    ("pl", "Polish"),
    ("sw", "Swahili"),
    ("sv", "Swedish"),
    ("tl", "Tagalog"),
    ("th", "Thai"),
    ("tr", "Turkish"),
    ("vi", "Vietnamese"),
    ("ca", "Catalan"),
    ("uk", "Ukrainian"),
    ("cs", "Czech"),
    ("ro", "Romanian"),
    ("hu", "Hungarian"),
    ("ta", "Tamil"),
    ("ur", "Urdu"),
    ("hr", "Croatian"),
    ("bg", "Bulgarian"),
    ("lt", "Lithuanian"),
    ("la", "Latin"),
    ("mi", "Maori"),
    ("ml", "Malayalam"),
    ("cy", "Welsh"),
    ("sk", "Slovak"),
    ("te", "Telugu"),
    ("fa", "Persian"),
    ("lv", "Latvian"),
    ("bn", "Bengali"),
    ("sr", "Serbian"),
    ("az", "Azerbaijani"),
    ("sl", "Slovenian"),
    ("kn", "Kannada"),
    ("et", "Estonian"),
    ("mk", "Macedonian"),
    ("br", "Breton"),
    ("eu", "Basque"),
    ("is", "Icelandic"),
    ("hy", "Armenian"),
    ("ne", "Nepali"),
    ("mn", "Mongolian"),
    ("bs", "Bosnian"),
    ("kk", "Kazakh"),
    ("sq", "Albanian"),
    ("gl", "Galician"),
    ("mr", "Marathi"),
    ("pa", "Punjabi"),
    ("si", "Sinhala"),
    ("sn", "Shona"),
    ("yo", "Yoruba"),
    ("so", "Somali"),
    ("af", "Afrikaans"),
    ("oc", "Occitan"),
    ("ka", "Georgian"),
    ("be", "Belarusian"),
    ("tg", "Tajik"),
    ("sd", "Sindhi"),
    ("gu", "Gujarati"),
    ("am", "Amharic"),
    ("yi", "Yiddish"),
    ("uz", "Uzbek"),
    ("fo", "Faroese"),
    ("ht", "Haitian Creole"),
    ("ps", "Pashto"),
    ("tk", "Turkmen"),
    ("nn", "Norwegian Nynorsk"),
    ("mt", "Maltese"),
    ("sa", "Sanskrit"),
    ("lb", "Luxembourgish"),
    ("bo", "Tibetan"),
    ("mg", "Malagasy"),
    ("as", "Assamese"),
    ("tt", "Tatar"),
    ("haw", "Hawaiian"),
    ("ln", "Lingala"),
    ("ha", "Hausa"),
    ("ba", "Bashkir"),
    ("jw", "Javanese"),
    ("su", "Sundanese"),
    ("yue", "Cantonese"),
];

/// VoxCPM2's weights, which read the voices cloned in the twenty languages after Qwen3-TTS's
/// ten, from the recording and its words.
pub const VOXCPM: &str = "voxcpm2:2b";
/// OmniVoice reference weights for other supported languages.
pub const OMNIVOICE: &str = "omnivoice:clone";

/// What reads a voice cloned in a language.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Reader {
    /// Qwen3-TTS's Base weights, for its ten languages.
    Qwen,
    /// VoxCPM2, for the next twenty.
    VoxCpm,
    /// OmniVoice, for other supported languages.
    OmniVoice,
}
