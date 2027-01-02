//! Helpers shared by unit tests.

pub use crate::tts::fixture::{loaded as loaded_reader, responding as responding_to_speech};
pub use crate::workers::Server;

use crate::models::catalog::{Bound, LanguageModel, Model};
use std::{
    env,
    io::{Read, Write},
    path::Path,
    process::{Command, Stdio},
};

const CHILD: &str = "BOUBOU_TEST_READER";

pub(crate) fn test_worker(generator: Option<(Model, &Path)>) -> anyhow::Result<Server> {
    let mut command = Server::command(env::current_exe()?);
    command
        .args(["--exact", thread::current().name().unwrap()])
        .env(CHILD, "1");
    crate::workers::test_worker(command, generator)
}

pub(crate) fn worker_pipe() -> anyhow::Result<Option<impl Read + Write>> {
    if env::var_os(CHILD).is_none() {
        return Ok(None);
    }
    #[cfg(unix)]
    let pipe = {
        use std::os::{fd::FromRawFd, unix::net::UnixStream};
        // SAFETY: the parent passes one connected socket on descriptor four.
        unsafe { UnixStream::from_raw_fd(4) }
    };
    #[cfg(windows)]
    let pipe = {
        use std::os::windows::io::AsHandle;
        std::fs::File::from(std::io::stdin().as_handle().try_clone_to_owned()?)
    };
    Ok(Some(pipe))
}

pub fn loaded_generator(binding: &Bound<LanguageModel>, record: &Path) -> anyhow::Result<Server> {
    test_worker(Some((Model::Generation(binding.clone()), record)))
}

/// Exercise counting, decoding, cancellation and the reset receipt on a real worker channel.
pub fn responding_to_generation(binding: &Bound<LanguageModel>) -> anyhow::Result<bool> {
    use crate::protocol::{
        frames::{CANCEL, END, IDLE, header, parse},
        llama::{Decoded, Output, Prompt},
    };
    let Some(mut pipe) = worker_pipe()? else {
        return Ok(false);
    };
    pipe.write_all(Model::Generation(binding.clone()).ready())?;
    loop {
        let mut frame = [0; 8];
        pipe.read_exact(&mut frame)?;
        let (job, size) = parse(frame);
        if size == CANCEL {
            continue;
        }
        let mut bytes = vec![0; size as usize];
        pipe.read_exact(&mut bytes)?;
        let (counting, prompt): (bool, Prompt) = serde_json::from_slice(&bytes)?;
        let question = prompt.messages[0]["content"].as_str().unwrap();
        assert_eq!(
            prompt.messages,
            [serde_json::json!({"role":"user","content":question})]
        );
        assert!(prompt.tools.is_empty() && prompt.tool_choice == "auto");
        assert_eq!(prompt.context_tokens, binding.defaults.total);
        assert_eq!(
            (prompt.temperature as f64, prompt.top_p as f64),
            binding.default_sampling()
        );
        let tokens = match question {
            "overflow" => prompt.context_tokens,
            "length" => prompt.context_tokens - 1,
            _ => 10,
        };
        let mut send = |part: Output| -> anyhow::Result<()> {
            let bytes = serde_json::to_vec(&part)?;
            pipe.write_all(&header(job, bytes.len() as u32))?;
            pipe.write_all(&bytes)?;
            Ok(())
        };
        if counting {
            assert_eq!(prompt.max_tokens, 1);
            send(Output::Count(tokens as usize))?;
        } else if question == "refuse" {
            send(Output::ContextLimit)?;
        } else {
            assert_eq!(prompt.max_tokens, prompt.context_tokens - tokens);
            send(Output::Text(" ".into()))?;
            if question != "empty" {
                send(Output::Text("First\n".into()))?;
                send(Output::Text("二".into()))?;
            }
            if question == "wait" {
                pipe.read_exact(&mut frame)?;
                assert_eq!(parse(frame), (job, CANCEL));
            } else {
                let reason = match question {
                    "length" => Decoded::Length,
                    "invalid" => Decoded::Invalid,
                    _ => Decoded::Stop,
                };
                send(Output::Done(reason))?;
            }
        }
        pipe.write_all(&header(job, END))?;
        let reset = if !counting && question == "dirty" {
            END
        } else {
            IDLE
        };
        pipe.write_all(&header(job, reset))?;
    }
}

/// Run the test beside its own isolated worker files.
pub fn isolated_host() -> anyhow::Result<Option<std::path::PathBuf>> {
    use std::{env, fs, process};
    let exe = env::current_exe()?;
    let name = format!("test-host{}", env::consts::EXE_SUFFIX);
    if !exe.ends_with(&name) {
        let dir = env::temp_dir().join(format!(
            "boubou-assets-{}-{:?}",
            process::id(),
            std::thread::current().id()
        ));
        fs::create_dir(&dir)?;
        let test = dir.join(name);
        copy_program(&exe, &test)?;
        let mut command = process::Command::new(test);
        // The isolated fixtures have CPU readers, even on a CUDA build host.
        #[cfg(all(target_os = "linux", feature = "cuda"))]
        command.env("CUDA_VISIBLE_DEVICES", "");
        let output = command
            .args(["--exact", std::thread::current().name().unwrap()])
            .env("HOME", &dir)
            .env("XDG_DATA_HOME", &dir)
            .env("XDG_CACHE_HOME", dir.join("cache"))
            .output()?;
        fs::remove_dir_all(dir)?;
        let log = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && log.contains("1 passed"), "{log}");
        return Ok(None);
    }
    Ok(Some(exe.parent().unwrap().to_owned()))
}

/// A preparation checks for a local worker, but must never start it.
pub fn isolated_whisper() -> anyhow::Result<Option<std::path::PathBuf>> {
    let Some(dir) = isolated_host()? else {
        return Ok(None);
    };
    #[cfg(unix)]
    write_program(&dir.join("boubou-whisper"), "#!/bin/sh\nexit 1\n");
    #[cfg(windows)]
    std::fs::write(dir.join("boubou-whisper.exe"), b"unused")?;
    Ok(Some(dir))
}

/// Copy a program that a test then runs.
///
/// On Unix, a child process copies the file so the test process never holds
/// the destination open for writing. A program that another test thread starts
/// at that moment would inherit such a handle, and running the copy would fail
/// with "Text file busy" until that child finished starting.
pub fn copy_program(source: &Path, target: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let output = Command::new("/bin/cp")
            .arg("--")
            .arg(source)
            .arg(target)
            .output()?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = stderr.trim();
            let message = if detail.is_empty() {
                format!(
                    "Could not copy {} to {} ({})",
                    source.display(),
                    target.display(),
                    output.status
                )
            } else {
                format!(
                    "Could not copy {} to {}: {detail}",
                    source.display(),
                    target.display()
                )
            };
            return Err(std::io::Error::other(message));
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        std::fs::copy(source, target)?;
        Ok(())
    }
}

/// Write a program that a test then runs.
///
/// A child process writes the file, so the test process never holds it open
/// for writing. A program that another test thread starts at that moment would
/// inherit such a handle, and running the file would fail with "Text file
/// busy" until that program had started.
pub fn write_program(path: &Path, text: &str) {
    let mut writer = Command::new("/bin/sh")
        .args(["-c", r#"cat > "$1" && chmod 700 "$1""#, "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    writer
        .stdin
        .take()
        .unwrap()
        .write_all(text.as_bytes())
        .unwrap();
    assert!(
        writer.wait().unwrap().success(),
        "Could not write {}",
        path.display()
    );
}

/// Runs the calling test again in a process of its own. True once it has passed there, and false
/// inside that process, where the test goes on.
///
/// A program that another test starts holds copies of this process's open files and sockets until
/// it has started. On macOS it can even keep a new socket for as long as it runs. So a test that
/// needs a lock, a port or a connection to be gone once it is closed cannot share its process.
pub fn passed_alone() -> bool {
    const ALONE: &str = "BOUBOU_TEST_ALONE";
    if std::env::var_os(ALONE).is_some() {
        return false;
    }
    // A different PID isolates descriptors, but worker claims are per user.
    // Keep this test's reservations separate from other tests and live apps.
    let thread = std::thread::current();
    let home = std::env::temp_dir().join(format!(
        "boubou-home-{}-{:?}",
        std::process::id(),
        thread.id()
    ));
    std::fs::create_dir(&home).unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", thread.name().unwrap()])
        .env(ALONE, "1")
        .env("HOME", &home)
        .env("XDG_DATA_HOME", &home)
        .output()
        .unwrap();
    std::fs::remove_dir_all(home).unwrap();
    let log = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success() && log.contains("1 passed"), "{log}");
    true
}

use std::{io::BufRead, net::TcpListener, thread, time::Duration};
pub fn serve_sequence(responses: &[&'static str]) -> (String, thread::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}/weights", listener.local_addr().unwrap());
    let responses = responses.to_vec();
    let worker = thread::spawn(move || {
        let mut request = String::new();
        for response in responses {
            // Bound each wait separately. Earlier responses and retry backoff
            // must not consume the next request's entire timeout on a slow host.
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            let mut socket = loop {
                match listener.accept() {
                    Ok((socket, _)) => break socket,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(std::time::Instant::now() < deadline, "missing HTTP request");
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("{error}"),
                }
            };
            // macOS hands an accepted socket the listener's non-blocking mode, and a read
            // before the request arrives would fail instead of waiting.
            socket.set_nonblocking(false).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = std::io::BufReader::new(&mut socket);
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                request.push_str(&line);
                if line == "\r\n" || line.is_empty() {
                    break;
                }
            }
            socket.write_all(response.as_bytes()).unwrap();
        }
        request
    });
    (url, worker)
}

/// An unlisted text-only binding for tests that need no real weights.
pub fn gguf() -> crate::models::pin::Manifest {
    use crate::models::pin::{Manifest, Origin, Part};
    Manifest {
        reader: "gguf".into(),
        variant: "llama:131072:2048:16:32:8:64:64:128256:15:1:1:0".into(),
        sources: vec![Origin {
            repo: "test/export".into(),
            revision: "a".repeat(40),
        }],
        files: vec![Part {
            role: "weights".into(),
            source: 0,
            path: "model-Q4_K_M.gguf".into(),
            size: 4,
            sha256: crate::digest::sha256(&b"gguf"[..]).unwrap(),
        }],
        voices: vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_program_preserves_executability_under_parallel_spawns() {
        if passed_alone() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let copied_exe = dir
            .path()
            .join(format!("copied-host{}", env::consts::EXE_SUFFIX));
        copy_program(&env::current_exe().unwrap(), &copied_exe).unwrap();
        let listed = Command::new(&copied_exe)
            .args(["--list", "--exact", "copy_program_probe_absent"])
            .output()
            .unwrap();
        assert!(listed.status.success(), "{listed:?}");

        #[cfg(unix)]
        {
            use std::sync::{
                Arc,
                atomic::{AtomicBool, Ordering},
            };

            let source = dir.path().join("source.sh");
            let script = format!(
                "#!/bin/sh\nprintf 'copied-ok\\n'\n# {}\n",
                "x".repeat(64 * 1024)
            );
            write_program(&source, &script);

            let stop = Arc::new(AtomicBool::new(false));
            let spawners: Vec<_> = (0..4)
                .map(|_| {
                    let stop = Arc::clone(&stop);
                    thread::spawn(move || {
                        while !stop.load(Ordering::Relaxed) {
                            let status =
                                Command::new("/bin/sh").args(["-c", ":"]).status().unwrap();
                            assert!(status.success());
                        }
                    })
                })
                .collect();

            let result = std::panic::catch_unwind(|| {
                for index in 0..25 {
                    let target = dir.path().join(format!("-copy-{index}.sh"));
                    copy_program(&source, &target).unwrap();
                    let output = Command::new(&target).output().unwrap();
                    assert!(output.status.success(), "{output:?}");
                    assert_eq!(output.stdout, b"copied-ok\n");
                }
            });

            stop.store(true, Ordering::Relaxed);
            for handle in spawners {
                handle.join().unwrap();
            }
            if let Err(payload) = result {
                std::panic::resume_unwind(payload);
            }
        }
    }

    #[test]
    fn copy_program_reports_a_missing_source() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing-program");
        let target = dir.path().join("copied-program");
        let error = copy_program(&missing, &target).unwrap_err();
        assert!(!error.to_string().is_empty());
        assert!(!target.exists());
    }
}
