use super::*;
use crate::test_support;
use std::{
    env,
    io::{BufRead, BufReader},
    process::Stdio,
};
use windows_sys::Win32::System::Threading::{GetProcessId, OpenProcess, PROCESS_SYNCHRONIZE};

#[test]
fn closing_the_host_kills_its_worker_during_inference() -> Result<()> {
    const HOST: &str = "BOUBOU_TEST_WORKER_HOST";
    if test_support::responding_to_speech()? {
        return Ok(());
    }
    if env::var_os(HOST).is_some() {
        use crate::{
            models::catalog::{Model, POCKET},
            workers::{native::Job, pool::Pool},
        };
        let worker = test_support::loaded_reader()?;
        // SAFETY: this worker owns the process handle during the query.
        let pid = unsafe { GetProcessId(worker.child.as_raw_handle()) };
        let pool = Pool::new(1);
        let lease = pool.acquire(Model::Speech(&POCKET), 1, || Ok(worker))?;
        let mut job = Job::begin(lease, b"blocked", &|| Ok(()))?;
        assert_eq!(job.next(&mut [0; 2], false, &|| Ok(()))?, Some(2));
        writeln!(io::stdout(), "worker={pid}")?;
        io::stdin().read_exact(&mut [0])?;
        return Ok(());
    }
    let mut host = Command::new(env::current_exe()?)
        .args(["--exact", thread::current().name().unwrap(), "--nocapture"])
        .env(HOST, "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let pid = BufReader::new(host.stdout.take().unwrap())
        .lines()
        .map_while(Result::ok)
        .find_map(|line| line.strip_prefix("worker=")?.parse().ok())
        .context("Worker did not start")?;
    // SAFETY: take only permission to wait on the exact child before crashing the host.
    let raw = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    ensure!(!raw.is_null(), "Cannot observe worker exit");
    // SAFETY: this handle is ours until the end of the wait.
    let process = unsafe { OwnedHandle::from_raw_handle(raw) };
    host.kill()?;
    host.wait()?;
    assert_eq!(
        unsafe { WaitForSingleObject(process.as_raw_handle(), 5000) },
        WAIT_OBJECT_0
    );
    Ok(())
}

#[test]
fn an_empty_live_pipe_can_still_deliver_the_first_byte() -> Result<()> {
    let (host, mut worker) = Pipe::pair()?;
    let mut byte = [0];
    assert_eq!(
        (&host).read(&mut byte).unwrap_err().kind(),
        ErrorKind::WouldBlock
    );
    worker.write_all(b"a")?;
    (&host).read_exact(&mut byte)?;
    assert_eq!(&byte, b"a");
    Ok(())
}
