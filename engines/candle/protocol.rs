//! The worker must confirm the requested model family and actual placement.
macro_rules! ready {
    ($family:literal) => {
        if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            concat!($family, " candle metal bf16 24000\n").as_bytes()
        } else {
            concat!($family, " candle cpu f32 24000\n").as_bytes()
        }
    };
}

pub const CUSTOM: &[u8] = ready!("qwen-custom/1");
pub const BASE: &[u8] = ready!("qwen-base/2");
pub const OMNI: &[u8] = ready!("omni/2");
pub const STOCK: &[u8] = ready!("omni-stock/1");
pub const VOX: &[u8] = ready!("voxcpm/2");

// OmniVoice uses its own ISO 639 identifiers. Never replace an unknown
// language with automatic detection or select an arbitrary regional voice.
pub fn omni_language(code: &str) -> Option<&str> {
    match code {
        "ar" => Some("arb"),
        "ne" => Some("npi"),
        "jw" => Some("jv"),
        "tl" => Some("fil"),
        "fo" | "la" | "mg" | "su" => None,
        _ => Some(code),
    }
}
