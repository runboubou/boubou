fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos")
        || std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() != Ok("aarch64")
    {
        return;
    }
    println!("cargo:rerun-if-changed=macos/audio");
    cc::Build::new()
        .files(["macos/audio/playback.m", "macos/audio/input.m"])
        .flag("-mmacosx-version-min=15.0")
        .flag("-fobjc-arc")
        .compile("boubou_game_audio");
    for framework in [
        "AppKit",
        "AudioToolbox",
        "AVFoundation",
        "CoreAudio",
        "CoreGraphics",
        "Foundation",
        "Security",
    ] {
        println!("cargo:rustc-link-lib=framework={framework}");
    }
}
