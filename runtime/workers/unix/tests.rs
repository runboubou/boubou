use super::*;
use std::{
    io::{BufRead, BufReader, Read, Write},
    sync::{Arc, atomic::Ordering},
};

fn wait_for_exit(worker: &Server) {
    let until = Instant::now() + Duration::from_secs(5);
    while !worker.finished() {
        assert!(Instant::now() < until);
        thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn a_dead_leader_does_not_leave_its_children_running() -> Result<()> {
    let mut command = Server::command("/bin/sh");
    command.args(["-c", "(trap '' TERM; sleep 60) & echo ready >&4; exit 7"]);
    let mut worker = Server::native(command, File::open("/dev/null")?)?;
    let group = worker.child.id() as libc::pid_t;
    let mut line = String::new();
    worker
        .stream()
        .set_read_timeout(Some(Duration::from_secs(5)))?;
    BufReader::new(worker.stream()).read_line(&mut line)?;
    assert_eq!(line, "ready\n");
    let _lifetime = worker.child.stdin.take().unwrap();
    wait_for_exit(&worker);
    assert!(
        worker
            .check()
            .unwrap_err()
            .to_string()
            .contains("exit status: 7")
    );
    assert!(!group_gone(group));
    worker.stop()?;
    assert!(group_gone(group));
    Ok(())
}

#[test]
fn worker_lifetime_follows_its_host() -> Result<()> {
    const HOST: &str = "BOUBOU_TEST_WORKER_HOST";
    if std::env::var_os(HOST).is_some() {
        let mut command = Server::command("/bin/sh");
        command.args(["-c", "trap '' TERM; sleep 60 & echo ready >&4; wait"]);
        let worker = Server::native(command, File::open("/dev/null")?)?;
        worker
            .stream()
            .set_read_timeout(Some(Duration::from_secs(5)))?;
        let mut line = String::new();
        BufReader::new(worker.stream()).read_line(&mut line)?;
        assert_eq!(line, "ready\n");
        writeln!(std::io::stdout(), "group={}", worker.child.id())?;
        std::io::stdin().read_exact(&mut [0])?;
        return Ok(());
    }

    let mut host = Command::new(std::env::current_exe()?)
        .args(["--exact", thread::current().name().unwrap(), "--nocapture"])
        .env(HOST, "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let group = BufReader::new(host.stdout.take().unwrap())
        .lines()
        .map_while(Result::ok)
        .find_map(|line| line.rsplit_once("group=")?.1.parse::<libc::pid_t>().ok())
        .context("Worker did not start")?;
    host.kill()?;
    host.wait()?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while !group_gone(group) {
        if Instant::now() >= deadline {
            unsafe { libc::kill(-group, libc::SIGKILL) };
            panic!("Worker survived host death");
        }
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

#[test]
fn a_worker_cannot_survive_by_leaving_its_group() -> Result<()> {
    const ROLE: &str = "BOUBOU_TEST_LEAVING_WORKER";
    let role = std::env::var(ROLE);
    if role.as_deref() == Ok("worker") {
        // SAFETY: descriptor 4 is this worker's channel. The other calls only
        // move this process to the group of the host, as confined code still can.
        let mut channel = unsafe {
            assert_eq!(libc::setpgid(0, libc::getpgid(libc::getppid())), 0);
            File::from_raw_fd(4)
        };
        channel.write_all(b"1")?;
        thread::sleep(Duration::from_secs(10));
        return Ok(());
    }
    let test = std::env::current_exe()?;
    let name = thread::current().name().unwrap().to_owned();
    let start = || -> Result<Server> {
        let mut command = Server::command(&test);
        command.args(["--exact", &name]).env(ROLE, "worker");
        // The host's output ends only when the worker and its watcher exit.
        inherit(&mut command, 1, None)?;
        let worker = Server::native(command, File::open("/dev/null")?)?;
        worker
            .stream()
            .set_read_timeout(Some(Duration::from_secs(5)))?;
        worker.stream().read_exact(&mut [0])?;
        Ok(worker)
    };
    if role.is_ok() {
        let _worker = start()?;
        std::io::stderr().write_all(b"1")?;
        std::io::stdin().read_exact(&mut [0])?;
        return Ok(());
    }

    start()?.stop()?;
    let mut host = Command::new(&test)
        .args(["--exact", &name, "--nocapture"])
        .env(ROLE, "host")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    host.stderr.take().unwrap().read_exact(&mut [0])?;
    host.kill()?;
    let killed = Instant::now();
    host.stdout.take().unwrap().read_to_end(&mut Vec::new())?;
    host.wait()?;
    assert!(killed.elapsed() < Duration::from_secs(5));
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn a_process_is_gone_only_when_its_last_thread_is() {
    // The main thread exits and leaves another one running.
    let mut child = Command::new("python3")
        .args([
            "-I",
            "-c",
            "import ctypes, sys, threading, time
threading.Thread(target=time.sleep, args=[60]).start()
print(flush=True)
ctypes.CDLL(None).pthread_exit(None)",
        ])
        .process_group(0)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let group = child.id() as libc::pid_t;
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut String::new())
        .unwrap();
    let state = || {
        let stat = std::fs::read_to_string(format!("/proc/{group}/stat")).unwrap();
        stat.rsplit_once(") ").unwrap().1[..1].to_owned()
    };
    let until = |done: &dyn Fn() -> bool| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
    };
    until(&|| state() == "Z");
    assert!(!group_gone(group));
    // Finished, but nobody has collected it.
    unsafe { libc::kill(group, libc::SIGKILL) };
    until(&|| group_gone(group));
    assert_eq!(state(), "Z");
    child.wait().unwrap();
    assert!(group_gone(group));
}

#[cfg(target_os = "linux")]
#[test]
fn a_process_stays_gone_while_it_is_collected() {
    for _ in 0..50 {
        let mut child = Command::new("true").process_group(0).spawn().unwrap();
        let group = child.id() as libc::pid_t;
        let deadline = Instant::now() + Duration::from_secs(5);
        while !group_gone(group) {
            assert!(Instant::now() < deadline);
        }
        let collecting = thread::spawn(move || child.wait().unwrap());
        while !collecting.is_finished() {
            assert!(group_gone(group));
        }
        collecting.join().unwrap();
    }
}

#[test]
fn a_failed_worker_does_not_disclose_its_output() -> Result<()> {
    let mut command = Server::command("/bin/sh");
    command.args(["-c", "echo reply; echo transcript >&2; exit 1"]);
    let mut worker = Server::native(command, File::open("/dev/null")?)?;
    let _lifetime = worker.child.stdin.take().unwrap();
    wait_for_exit(&worker);
    let error = worker.check().unwrap_err().to_string();
    assert!(error.contains("exit status: 1"));
    assert!(!error.contains("reply") && !error.contains("transcript"));
    Ok(())
}

#[test]
fn startup_cancellation_stops_a_worker_that_never_becomes_ready() -> Result<()> {
    let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let signal = stopped.clone();
    let cancel = thread::spawn(move || {
        thread::sleep(Duration::from_millis(200));
        signal.store(true, Ordering::SeqCst);
    });
    let mut command = Server::command("/bin/sh");
    command.args(["-c", "exec sleep 30"]);
    let began = Instant::now();
    let worker = Server::native(command, File::open("/dev/null")?)?;
    let error =
        crate::workers::ready_reader(&worker, &|| crate::check_cancel(&stopped)).unwrap_err();
    drop(worker);
    cancel.join().unwrap();
    assert!(error.is::<crate::Cancelled>(), "{error:#}");
    assert!(began.elapsed() < Duration::from_secs(5));
    Ok(())
}

#[test]
fn a_worker_receives_only_the_descriptors_meant_for_it() -> Result<()> {
    let file = File::open("/dev/null")?;
    let mut command = Server::command("/bin/sh");
    command.env(FILES, "").args([
        "-c",
        // Redirect once. A redirection on the loop saves stdout on a descriptor we may be testing.
        r#"exec >&4; for fd; do if test -r "/dev/fd/$fd"; then echo open; else echo closed; fi; done"#,
        "sh",
    ]);
    let given = inherit(&mut command, file.as_raw_fd(), None)?;
    // Loading other models and waiting for memory can separate preparation from
    // launch. A library can open its own files in between.
    // SAFETY: file is open. On success the copy belongs to us.
    let fd = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_DUPFD, 7) };
    ensure!(fd >= 7, "Cannot duplicate descriptor");
    // SAFETY: F_DUPFD returned a fresh descriptor without close-on-exec.
    let leaked = unsafe { OwnedFd::from_raw_fd(fd) };
    command.args([given, leaked.as_raw_fd()].map(|fd| fd.to_string()));
    let worker = Server::native(command, file)?;
    worker
        .stream()
        .set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut lines = BufReader::new(worker.stream()).lines();
    assert_eq!(lines.next().context("Missing reply")??, "open");
    assert_eq!(lines.next().context("Missing reply")??, "closed");
    Ok(())
}

#[test]
fn a_pinned_reader_gets_no_writable_charge() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir()?;
    let probe = dir.path().join("reader");
    std::fs::write(
        &probe,
        "#!/bin/sh\nif [ -e /dev/fd/5 ]; then echo exposed; else echo private; fi >&4\nread -r _ <&4\n",
    )?;
    std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o700))?;
    let mut command = Server::command(probe);
    command.arg("--bb1").env(FILES, "");
    let charge = File::create_new(dir.path().join("record"))?;
    fs2::FileExt::try_lock_exclusive(&charge)?;
    crate::workers::budget::attach(&mut command, &charge)?;
    let worker = Server::native(command, charge)?;
    worker
        .stream()
        .set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut line = String::new();
    BufReader::new(worker.stream()).read_line(&mut line)?;
    assert_eq!(line, "private\n");
    #[cfg(target_os = "linux")]
    {
        use crate::{platform, workers::budget::IDENTITY};
        let mut worker = worker;
        let record = worker.reservation();
        let process = platform::process(record, IDENTITY).unwrap();
        if let Some(group) = platform::group(process.pid) {
            assert_eq!(launched(process.pid), Some(group.clone()));
            if std::path::Path::new(&format!("/proc/{0}/task/{0}/children", process.pid)).exists() {
                assert_eq!(process.verified_group(), Some(group));
            }
        }
        let mut copy = tempfile::tempfile()?;
        io::copy(&mut &*record, &mut copy)?;
        assert!(
            platform::process(&copy, IDENTITY)
                .unwrap()
                .verified_group()
                .is_none()
        );
        // Changing just the birth tick must invalidate even the right lock.
        std::os::unix::fs::FileExt::write_all_at(record, &0u64.to_ne_bytes(), IDENTITY + 8)?;
        assert!(platform::process(record, IDENTITY).is_none());
        worker.stop()?;
        assert_eq!(launched(process.pid), None);
        assert_eq!(process.verified_group(), None);
    }
    Ok(())
}
