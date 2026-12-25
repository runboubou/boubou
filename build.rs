use std::{env, fs, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=native/audio.m");
    println!("cargo:rerun-if-changed=native/Info.plist");
    let system = env::var("CARGO_CFG_TARGET_OS").expect("Cargo sets CARGO_CFG_TARGET_OS");
    if system == "windows" {
        let output = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo sets OUT_DIR"));
        // Velopack's Setup for `boubou-setup` to carry. Only packaging has one.
        println!("cargo:rerun-if-env-changed=BOUBOU_VELOPACK_SETUP");
        let setup = env::var_os("BOUBOU_VELOPACK_SETUP").map_or_else(
            || {
                let none = output.join("no-velopack-setup");
                fs::write(&none, []).expect("OUT_DIR is writable");
                none
            },
            PathBuf::from,
        );
        println!("cargo:rustc-env=BOUBOU_VELOPACK_SETUP={}", setup.display());
        // Current common controls for the setup window.
        let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("Cargo sets it"))
            .join("desktop/windows/boubou.manifest");
        println!("cargo:rerun-if-changed={}", manifest.display());
        for option in [
            "/MANIFEST:EMBED".into(),
            format!("/MANIFESTINPUT:{}", manifest.display()),
        ] {
            println!("cargo:rustc-link-arg-bin=boubou-desktop={option}");
        }
        // The icon Explorer, the Start menu and Installed apps show.
        println!("cargo:rerun-if-changed=desktop/windows/boubou.ico");
        let ico = fs::read("desktop/windows/boubou.ico").expect("The icon is readable");
        let icon = output.join("boubou.res");
        fs::write(&icon, icon_resource(&ico)).expect("OUT_DIR is writable");
        for program in ["boubou-desktop", "boubou-setup"] {
            println!("cargo:rustc-link-arg-bin={program}={}", icon.display());
        }
    }
    if system != "macos" {
        return;
    }

    let output =
        PathBuf::from(env::var_os("OUT_DIR").expect("Cargo sets OUT_DIR")).join("boubou-audio");
    let plist = PathBuf::from("native/Info.plist")
        .canonicalize()
        .expect("native/Info.plist exists");
    let architecture = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("aarch64") => "arm64",
        Ok("x86_64") => "x86_64",
        _ => panic!("The native audio helper supports macOS arm64 and x86_64"),
    };
    println!("cargo:rerun-if-changed=desktop/macos/menu.m");
    if architecture == "arm64" {
        let menu = output.with_file_name("menu.o");
        let status = Command::new("clang")
            .args([
                "-arch",
                "arm64",
                "-fobjc-arc",
                "-mmacosx-version-min=15.0",
                "-O2",
                "-c",
                "desktop/macos/menu.m",
                "-o",
            ])
            .arg(&menu)
            .status()
            .expect("AppKit requires the Xcode Command Line Tools");
        assert!(status.success(), "Failed to compile the menu bar app");
        for argument in [
            menu.to_str().unwrap(),
            "-framework",
            "AppKit",
            "-framework",
            "ServiceManagement",
            "-framework",
            "Foundation",
        ] {
            println!("cargo:rustc-link-arg-bin=boubou-desktop={argument}");
        }
    }
    let status = Command::new("clang")
        .args([
            "-O2",
            "-arch",
            architecture,
            "-mmacosx-version-min=13.0",
            "-fobjc-arc",
            "-framework",
            "AVFoundation",
            "-framework",
            "Foundation",
            "-framework",
            "CoreAudio",
            "native/audio.m",
            "-o",
        ])
        .arg(&output)
        .args([
            "-Xlinker",
            "-sectcreate",
            "-Xlinker",
            "__TEXT",
            "-Xlinker",
            "__info_plist",
            "-Xlinker",
        ])
        .arg(&plist)
        .status()
        .expect("Building Boubou on macOS requires the Xcode Command Line Tools (clang)");
    assert!(
        status.success(),
        "Failed to compile the native audio helper"
    );
    let status = Command::new("codesign")
        .args([
            "--force",
            "--sign",
            "-",
            "--identifier",
            "ai.entropy.boubou.audio",
        ])
        .arg(&output)
        .status()
        .expect("codesign is part of macOS");
    assert!(status.success(), "Failed to sign the native audio helper");
}

/// The `.res` file the linker takes for an `.ico`: its images and icon group 1.
fn icon_resource(ico: &[u8]) -> Vec<u8> {
    const ICON: u16 = 3;
    const ICON_GROUP: u16 = 14;
    let mut output = Vec::new();
    let mut resource = |kind: u16, id: u16, data: &[u8]| {
        for field in [data.len() as u32, 32] {
            output.extend(field.to_le_bytes());
        }
        for field in [u16::MAX, kind, u16::MAX, id] {
            output.extend(field.to_le_bytes());
        }
        // No versions, flags, language or characteristics.
        output.extend([0; 16]);
        output.extend(data);
        output.resize(output.len().next_multiple_of(4), 0);
    };
    // An empty resource marks a 32-bit file.
    resource(0, 0, &[]);
    // A group is the `.ico` directory with each image's offset replaced by its resource ID.
    let mut group = ico[..6].to_vec();
    for (id, entry) in (1..).zip(ico[6..].chunks(16).take(usize::from(ico[4]))) {
        let [length, offset] =
            [8, 12].map(|at| u32::from_le_bytes(entry[at..at + 4].try_into().unwrap()) as usize);
        resource(ICON, id, &ico[offset..offset + length]);
        group.extend(&entry[..12]);
        group.extend(id.to_le_bytes());
    }
    resource(ICON_GROUP, 1, &group);
    output
}
