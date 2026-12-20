//! `run --input` from the real binary: what it refuses, and that it needs no terminal.
#![cfg(unix)]

use std::{
    fs,
    path::Path,
    process::{Command, Stdio},
};

fn recording(path: &Path, rate: u32) {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut wav = hound::WavWriter::create(path, spec).unwrap();
    for _ in 0..rate {
        wav.write_sample(7_i16).unwrap();
    }
    wav.finalize().unwrap();
}

#[test]
fn recordings_are_checked_before_any_model_is_prepared_and_need_no_terminal() {
    // Below the target folder, so that the binary can be a hard link, as in `packaging.rs`.
    let home = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("files-{}", std::process::id()));
    let release = home.join("qwen");
    fs::create_dir_all(&release).unwrap();
    fs::write(release.join("runtime.json"), "{}").unwrap();
    fs::write(release.join("models.json"), "[]").unwrap();
    fs::hard_link(env!("CARGO_BIN_EXE_boubou"), home.join("boubou")).unwrap();
    recording(&home.join("good.wav"), 16_000);
    recording(&home.join("fast.wav"), 24_000);
    fs::write(home.join("reply.wav"), "the reply of an earlier run").unwrap();

    let run = |options: &str| {
        let output = Command::new(home.join("boubou"))
            .args(["run", "kokoro:82m"])
            .args(options.split_whitespace())
            .current_dir(&home)
            .env("HOME", &home)
            .env("BOUBOU_HOME", home.join("cache"))
            .env("BOUBOU_NO_UPDATE_CHECK", "1")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(!output.status.success(), "{options}");
        assert!(output.stdout.is_empty(), "{options}");
        String::from_utf8(output.stderr).unwrap()
    };
    for (options, problem) in [
        ("--input none.wav", "Cannot read none.wav"),
        (
            "--input good.wav --input fast.wav",
            "must be a PCM16 mono WAV at 16 kHz",
        ),
        (
            "--input good.wav --output none/reply.wav",
            "its folder does not exist",
        ),
        (
            "--input good.wav --output good.wav",
            "must not name an input file",
        ),
        ("--input good.wav --decision-model", "cannot be used with"),
        ("--input good.wav --manual", "cannot be used with"),
        ("--stt whisper --input good.wav", "before pipeline options"),
        (
            "--input good.wav --stt whisper --output=r.wav",
            "before pipeline options",
        ),
        ("", "needs a terminal"),
    ] {
        let said = run(options);
        assert!(said.contains(problem), "{options}: {said}");
    }
    assert!(!home.join("cache/qwen").exists());

    // Good recordings get as far as the runtime, which is missing here.
    let said = run("--input good.wav --input good.wav --output reply.wav --offline");
    assert!(
        said.contains("boubou: ") && !said.contains("terminal") && !said.contains("good.wav"),
        "{said}"
    );
    // A run that never starts leaves the earlier reply alone.
    let kept = fs::read_to_string(home.join("reply.wav")).unwrap();
    assert_eq!(kept, "the reply of an earlier run");
    fs::remove_dir_all(&home).unwrap();
}
