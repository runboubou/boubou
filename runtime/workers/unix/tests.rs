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
    let error = crate::workers::native::ready_reader(&worker, &|| crate::check_cancel(&stopped))
        .unwrap_err();
    drop(worker);
    cancel.join().unwrap();
    assert!(error.is::<crate::Cancelled>(), "{error:#}");
    assert!(began.elapsed() < Duration::from_secs(5));
    Ok(())
}
