use std::{env, fs, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-env-changed=BOUBOU_RELEASE_KEY");
    if let Some(key) = env::var_os("BOUBOU_RELEASE_KEY") {
        use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
        assert!(
            URL_SAFE_NO_PAD
                .decode(key.as_encoded_bytes())
                .is_ok_and(|key| key.len() == 32),
            "BOUBOU_RELEASE_KEY must be the unpadded Base64url Ed25519 public key"
        );
    }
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
        // Use the same common controls in the menu, its native tests and the desktop.
        let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("Cargo sets it"))
            .join("windows/boubou.manifest");
        println!("cargo:rerun-if-changed={}", manifest.display());
        for option in [
            "/MANIFEST:EMBED".into(),
            format!("/MANIFESTINPUT:{}", manifest.display()),
        ] {
            println!("cargo:rustc-link-arg={option}");
        }
        // The icon Explorer, the Start menu and Installed apps show.
        println!("cargo:rerun-if-changed=../assets/boubou.ico");
        let ico = fs::read("../assets/boubou.ico").expect("The icon is readable");
        let icon = output.join("boubou.res");
        fs::write(&icon, icon_resource(&ico)).expect("OUT_DIR is writable");
        println!("cargo:rustc-link-arg={}", icon.display());
    }
    if system == "macos" {
        println!("cargo:rerun-if-changed=macos/menu_icon.h");
        println!("cargo:rerun-if-changed=macos/menu.m");
        let out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo sets OUT_DIR"));
        let object = out.join("menu.o");
        let arch = if env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("aarch64") {
            "arm64"
        } else {
            "x86_64"
        };
        let status = Command::new("clang")
            .args([
                "-arch",
                arch,
                "-fobjc-arc",
                "-mmacosx-version-min=15.0",
                "-O2",
                "-c",
                "macos/menu.m",
                "-o",
            ])
            .arg(&object)
            .status()
            .expect("AppKit requires the Xcode Command Line Tools");
        assert!(status.success(), "Failed to compile the menu bar app");
        let archive = Command::new("ar")
            .arg("rcs")
            .arg(out.join("libmenu.a"))
            .arg(object)
            .status()
            .expect("ar is part of the Xcode Command Line Tools");
        assert!(archive.success(), "Failed to archive the menu bar app");
        println!("cargo:rustc-link-search=native={}", out.display());
        println!("cargo:rustc-link-lib=static=menu");
        println!("cargo:rustc-link-lib=framework=AppKit");
        println!("cargo:rustc-link-lib=framework=ServiceManagement");
    }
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
