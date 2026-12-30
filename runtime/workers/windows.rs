//! A private duplex pipe and a kill-on-close job per Windows worker.
mod guard;
use crate::{
    platform::{self, files::local},
    workers::budget::IDENTITY,
};
use anyhow::{Context, Result, bail, ensure};
pub(super) use guard::Guard;
use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    fs::{self, File},
    io::{self, ErrorKind, Read, Write},
    os::windows::{
        ffi::OsStrExt,
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    process::Command,
    ptr::{null, null_mut},
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{
        HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation, WAIT_OBJECT_0,
        WAIT_TIMEOUT,
    },
    Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX},
    System::{
        JobObjects::{
            CreateJobObjectW, IsProcessInJob, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation,
            QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
        },
        Pipes::{CreateNamedPipeW, PIPE_NOWAIT, PIPE_REJECT_REMOTE_CLIENTS, PeekNamedPipe},
        Threading::{
            CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
            DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT,
            InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_JOB_LIST, PROCESS_INFORMATION,
            ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW, TerminateProcess,
            UpdateProcThreadAttribute, WaitForSingleObject,
        },
    },
};
struct Work(PathBuf);

/// How long to try to delete the folder, which can delay the app's exit.
const CLEANUP: Duration = Duration::from_secs(1);

impl Drop for Work {
    fn drop(&mut self) {
        // It is the working directory of the processes in the job. After they were ended,
        // Windows can still keep it open for a moment (#811).
        let deadline = Instant::now() + CLEANUP;
        while let Err(error) = fs::remove_dir_all(&self.0) {
            if error.kind() == ErrorKind::NotFound || Instant::now() >= deadline {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
}

pub(in crate::workers) struct Pipe(File);

impl Pipe {
    pub(in crate::workers) fn pair() -> Result<(Self, File)> {
        let name = format!(r"\\.\pipe\boubou-{}", platform::random_hex::<16>()?);
        // Create both ends here. Only the blocking worker end is inherited.
        // The unguessable local name allows one connection, then no other opener.
        // SAFETY: the name is terminated and null security attributes keep it non-inheritable.
        let raw = unsafe {
            CreateNamedPipeW(
                wide(OsStr::new(&name)).as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_NOWAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                65536,
                65536,
                0,
                null(),
            )
        };
        ensure!(raw != INVALID_HANDLE_VALUE, "Cannot create worker channel");
        // SAFETY: CreateNamedPipeW returned an owned server endpoint.
        let server = File::from(unsafe { OwnedHandle::from_raw_handle(raw) });
        let client = File::options()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(name)?;
        Ok((Self(server), client))
    }
}

fn pending() -> io::Result<usize> {
    // Bound idle polling while retaining the cancellation checks between reads.
    thread::sleep(Duration::from_millis(1));
    Err(ErrorKind::WouldBlock.into())
}

impl Read for &Pipe {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // File::read reports zero on an empty PIPE_NOWAIT pipe as well as EOF.
        // This lease is the only reader, so bytes seen here stay available.
        let mut available = 0;
        // SAFETY: the pipe stays open and only the byte count is requested.
        if unsafe {
            PeekNamedPipe(
                self.0.as_raw_handle(),
                null_mut(),
                0,
                null_mut(),
                &mut available,
                null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        if available == 0 {
            return pending();
        }
        (&self.0).read(buf)
    }
}

impl Write for &Pipe {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match (&self.0).write(buf) {
            Ok(0) if !buf.is_empty() => pending(),
            other => other,
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub struct Server {
    job: OwnedHandle,
    child: OwnedHandle,
    pipe: Pipe,
    record: File,
    _work: Work,
    // Keep write and delete sharing disabled for the verified program and DLLs.
    pub(super) guard: Option<Guard>,
}

impl Server {
    pub fn command(executable: impl AsRef<OsStr>) -> Command {
        Command::new(executable)
    }

    pub(in crate::workers) fn native(
        command: Command,
        record: File,
        files: Vec<File>,
        guard: Option<Guard>,
    ) -> Result<Self> {
        // SAFETY: null attributes and name create a private, non-inheritable job.
        let raw = unsafe { CreateJobObjectW(null(), null()) };
        ensure!(!raw.is_null(), "Cannot create worker job");
        // SAFETY: the returned handle belongs to this launch.
        let job = unsafe { OwnedHandle::from_raw_handle(raw) };
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: the class, pointer and length describe the same live structure.
        ensure!(
            unsafe {
                SetInformationJobObject(
                    raw,
                    JobObjectExtendedLimitInformation,
                    (&raw const limits).cast(),
                    size_of_val(&limits) as u32,
                )
            } != 0,
            "Cannot protect worker job"
        );
        let temp = std::env::temp_dir();
        local(&temp)?;
        let path = temp.join(format!("boubou-{}", platform::random_hex::<16>()?));
        fs::create_dir(&path)?;
        let work = Work(path);
        let (pipe, worker) = Pipe::pair()?;
        let claim = record.try_clone()?;
        let mut handles = vec![worker.as_raw_handle(), claim.as_raw_handle()];
        handles.extend(files.iter().map(File::as_raw_handle));
        let release = crate::installation::pin()
            .map(File::try_clone)
            .transpose()?;
        if let Some(file) = &release {
            handles.push(file.as_raw_handle());
        }
        if let Some(guard) = &guard {
            guard.check_names()?;
        }
        let info = launch(&command, &work.0, &handles, raw)?;
        drop((worker, claim, files, release));
        // SAFETY: CreateProcessW returned two distinct handles to us.
        let child = unsafe { OwnedHandle::from_raw_handle(info.hProcess) };
        let thread = unsafe { OwnedHandle::from_raw_handle(info.hThread) };
        let mut member = 0;
        // SAFETY: the launch is suspended and JOB_LIST assigns atomically.
        if unsafe { IsProcessInJob(info.hProcess, raw, &mut member) } == 0 || member == 0 {
            // SAFETY: this is our suspended child even if assignment failed.
            unsafe { TerminateProcess(info.hProcess, 1) };
            bail!("Worker did not join its job");
        }
        platform::identify(&record, IDENTITY, info.hProcess, info.dwProcessId)?;
        // SAFETY: this is the sole initial thread created suspended.
        ensure!(
            unsafe { ResumeThread(thread.as_raw_handle()) } == 1,
            "Cannot start worker"
        );
        Ok(Self {
            job,
            child,
            pipe,
            record,
            _work: work,
            guard,
        })
    }

    pub(in crate::workers) fn stream(&self) -> &Pipe {
        &self.pipe
    }

    pub(in crate::workers) fn reservation(&self) -> &File {
        &self.record
    }

    pub(in crate::workers) fn finished(&self) -> bool {
        self.check().is_err()
    }

    pub(in crate::workers) fn check(&self) -> Result<()> {
        // SAFETY: child owns the process handle throughout the wait.
        match unsafe { WaitForSingleObject(self.child.as_raw_handle(), 0) } {
            WAIT_TIMEOUT => Ok(()),
            WAIT_OBJECT_0 => bail!("The worker stopped"),
            _ => bail!("Cannot query the worker"),
        }
    }

    pub(in crate::workers) fn exited(&self) -> bool {
        let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        // A signalled leader does not prove the descendants are gone.
        // SAFETY: query the job into a correctly sized accounting structure.
        let ok = unsafe {
            QueryInformationJobObject(
                self.job.as_raw_handle(),
                JobObjectBasicAccountingInformation,
                (&raw mut info).cast(),
                size_of_val(&info) as u32,
                null_mut(),
            )
        };
        ok != 0 && info.ActiveProcesses == 0
    }

    pub(in crate::workers) fn stop(&mut self) -> Result<()> {
        // SAFETY: only this worker and its descendants belong to this job.
        ensure!(
            unsafe { TerminateJobObject(self.job.as_raw_handle(), 1) } != 0 || self.exited(),
            "Cannot terminate worker job"
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while !self.exited() {
            ensure!(Instant::now() < deadline, "Timed out retiring worker job");
            thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        // Closing a job initiates asynchronous termination. Keep its working
        // folder, executable guards and reservation through process exit.
        if !self.exited() {
            let _ = self.stop();
        }
    }
}

fn wide(text: &OsStr) -> Vec<u16> {
    text.encode_wide().chain([0]).collect()
}

fn environment(work: &Path, command: &Command) -> Result<Vec<u16>> {
    let root = platform::windows_folder()?;
    let work = work.as_os_str();
    let mut vars = BTreeMap::from([
        ("APPDATA", work),
        ("HOME", work),
        ("LOCALAPPDATA", work),
        ("PATH", OsStr::new("")),
        ("PROGRAMDATA", work),
        ("SystemRoot", root.as_os_str()),
        ("TEMP", work),
        ("TMP", work),
        ("USERPROFILE", work),
    ]);
    for (key, value) in command.get_envs() {
        if let Some(value) = value {
            vars.insert(key.to_str().context("Invalid worker environment")?, value);
        }
    }
    let cache = dirs::data_local_dir().map(|local| local.join("BouBou/cuda-cache"));
    if let Some(cache) = &cache {
        vars.insert("CUDA_CACHE_PATH", cache.as_os_str());
    }
    // Windows requires ordered UTF-16 entries and a final empty entry.
    let mut block = Vec::new();
    for (name, value) in vars {
        block.extend(name.encode_utf16());
        block.push(b'=' as u16);
        block.extend(wide(value));
    }
    block.push(0);
    Ok(block)
}

struct Attributes(LPPROC_THREAD_ATTRIBUTE_LIST);

impl Drop for Attributes {
    fn drop(&mut self) {
        // SAFETY: the initialized list and its handle values outlive this guard.
        unsafe { DeleteProcThreadAttributeList(self.0) };
    }
}

fn launch(
    command: &Command,
    work: &Path,
    handles: &[HANDLE],
    job: HANDLE,
) -> Result<PROCESS_INFORMATION> {
    let mut args = OsString::from("\"");
    args.push(command.get_program());
    args.push("\"");
    // The host supplies only individual tokens, never raw command lines.
    for arg in command.get_args() {
        ensure!(
            arg.as_encoded_bytes()
                .iter()
                .all(|c| c.is_ascii_alphanumeric() || b"-_:.".contains(c)),
            "Invalid worker argument"
        );
        args.push(" ");
        args.push(arg);
    }
    let exe = wide(command.get_program());
    let mut args = wide(&args);
    let env = environment(work, command)?;
    let cwd = wide(work.as_os_str());
    let values = [
        (PROC_THREAD_ATTRIBUTE_JOB_LIST, std::slice::from_ref(&job)),
        (PROC_THREAD_ATTRIBUTE_HANDLE_LIST, handles),
    ];
    let count = values.len() as u32;
    let mut size = 0;
    // SAFETY: the first call only returns the required byte count.
    unsafe { InitializeProcThreadAttributeList(null_mut(), count, 0, &mut size) };
    ensure!(size > 0, "Cannot size process attributes");
    let mut storage = vec![0usize; size.div_ceil(size_of::<usize>())];
    let list = storage.as_mut_ptr().cast();
    // SAFETY: pointer-aligned storage covers the requested bytes through guard drop.
    ensure!(
        unsafe { InitializeProcThreadAttributeList(list, count, 0, &mut size) } != 0,
        "Cannot initialize process attributes"
    );
    let attributes = Attributes(list);
    for (attribute, values) in values {
        // SAFETY: both slices point to live handles through CreateProcessW.
        ensure!(
            unsafe {
                UpdateProcThreadAttribute(
                    attributes.0,
                    0,
                    attribute as usize,
                    values.as_ptr().cast(),
                    size_of_val(values),
                    null_mut(),
                    null(),
                )
            } != 0,
            "Cannot restrict handle inheritance or assign worker job"
        );
    }
    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = handles[0];
    startup.lpAttributeList = attributes.0;
    let flags = EXTENDED_STARTUPINFO_PRESENT
        | CREATE_NO_WINDOW
        | CREATE_UNICODE_ENVIRONMENT
        | CREATE_SUSPENDED;
    let mut info = PROCESS_INFORMATION::default();
    // Only the worker pipe, claim and read-only model handles cross this
    // boundary. Their host copies close immediately after this call.
    for &handle in handles {
        // SAFETY: each handle is owned by the caller during creation.
        ensure!(
            unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) } != 0,
            "Cannot pass worker handle"
        );
    }
    // SAFETY: all strings are NUL terminated. The command line is writable
    // and both attribute slices are live for the call.
    ensure!(
        unsafe {
            CreateProcessW(
                exe.as_ptr(),
                args.as_mut_ptr(),
                null(),
                null(),
                1,
                flags,
                env.as_ptr().cast(),
                cwd.as_ptr(),
                (&raw const startup).cast(),
                &mut info,
            )
        } != 0,
        "Cannot create worker in its job"
    );
    Ok(info)
}

#[cfg(test)]
mod tests;
