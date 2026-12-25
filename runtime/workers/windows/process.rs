//! Windows handles and process creation for the private interpreter.

use crate::models::windows as verify;
use anyhow::{Result, bail, ensure};
use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    fs::{self, File},
    io::ErrorKind,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    sync::OnceLock,
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation, WAIT_OBJECT_0, WAIT_TIMEOUT},
    Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom},
    System::{
        JobObjects::{
            CreateJobObjectW, IsProcessInJob, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation,
            QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
        },
        Pipes::CreatePipe,
        SystemInformation::GetSystemWindowsDirectoryW,
        Threading::{
            CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
            DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess,
            InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_JOB_LIST, PROCESS_INFORMATION,
            ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW, TerminateProcess,
            UpdateProcThreadAttribute, WaitForSingleObject,
        },
    },
};

pub fn random_hex<const N: usize>() -> Result<String> {
    let mut bytes = [0; N];
    // SAFETY: the system provider takes a null algorithm and a writable byte buffer.
    ensure!(
        unsafe {
            BCryptGenRandom(
                null_mut(),
                bytes.as_mut_ptr(),
                N as u32,
                BCRYPT_USE_SYSTEM_PREFERRED_RNG,
            )
        } == 0,
        "Cannot obtain Windows randomness."
    );
    Ok(verify::hex(&bytes))
}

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

pub(super) struct Job {
    handle: OwnedHandle,
    work: Work,
    unassigned: OnceLock<Process>,
}

impl Job {
    pub(super) fn new() -> Result<Self> {
        // SAFETY: null attributes and name create a private, non-inheritable job.
        let raw = unsafe { CreateJobObjectW(null(), null()) };
        ensure!(!raw.is_null(), "Cannot create the T1 job.");
        // SAFETY: we own the returned handle.
        let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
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
            "Cannot protect the T1 job."
        );

        let temp = std::env::temp_dir();
        verify::local(&temp)?;
        let path = temp.join(format!("boubou-{}", random_hex::<16>()?));
        fs::create_dir(&path)?;
        Ok(Self {
            handle,
            work: Work(path),
            unassigned: OnceLock::new(),
        })
    }

    pub(super) fn work_dir(&self) -> &Path {
        &self.work.0
    }

    pub(super) fn spawn(
        &self,
        root: &Path,
        decision: Option<&Path>,
    ) -> Result<(Process, u32, File)> {
        let (reader, writer) = pipe()?;
        let job = self.handle.as_raw_handle();
        let info = launch(
            &root.join("py").join("pythonw.exe"),
            &self.work.0,
            decision,
            reader.as_raw_handle(),
            job,
        )?;
        drop(reader);
        // SAFETY: CreateProcessW returned two distinct handles to us.
        let child = Process(unsafe { OwnedHandle::from_raw_handle(info.hProcess) });
        let thread = unsafe { OwnedHandle::from_raw_handle(info.hThread) };
        let mut member = 0;
        // SAFETY: all handles are live. JOB_LIST assigns atomically at creation.
        // Confirm that exact job before letting the interpreter execute any code.
        if unsafe { IsProcessInJob(info.hProcess, job, &mut member) } == 0 || member == 0 {
            // SAFETY: this is our own suspended child, even if assignment failed.
            let wait = unsafe {
                TerminateProcess(info.hProcess, 1);
                WaitForSingleObject(info.hProcess, 5000)
            };
            if wait != WAIT_OBJECT_0 {
                let _ = self.unassigned.set(child);
            }
            bail!("The T1 runner did not join its job.");
        }
        // SAFETY: the sole initial thread was created suspended.
        ensure!(
            unsafe { ResumeThread(thread.as_raw_handle()) } == 1,
            "Cannot start the T1 runner."
        );
        Ok((child, info.dwProcessId, writer))
    }

    // An empty job cannot prove that a child outside it exited.
    fn unassigned_exited(&self) -> bool {
        self.unassigned
            .get()
            .is_none_or(|child| matches!(child.wait(0), Ok(Some(_))))
    }

    pub(super) fn exited(&self) -> bool {
        self.unassigned_exited() && self.empty().unwrap_or(false)
    }

    fn empty(&self) -> Result<bool> {
        let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        // SAFETY: query this job into a correctly sized accounting structure.
        ensure!(
            unsafe {
                QueryInformationJobObject(
                    self.handle.as_raw_handle(),
                    JobObjectBasicAccountingInformation,
                    (&raw mut info).cast(),
                    size_of_val(&info) as u32,
                    null_mut(),
                )
            } != 0,
            "Cannot confirm T1 job retirement."
        );
        Ok(info.ActiveProcesses == 0)
    }

    pub(super) fn retire(&self) -> Result<()> {
        self.terminate_members()?;
        ensure!(
            self.unassigned_exited(),
            "Cannot confirm that the unassigned T1 runner exited."
        );
        Ok(())
    }

    fn terminate_members(&self) -> Result<()> {
        // A failed accounting query cannot stand in the way of signalling our job.
        if self.empty().unwrap_or(false) {
            return Ok(());
        }
        // SAFETY: only this launch and its descendants belong to the job.
        ensure!(
            unsafe { TerminateJobObject(self.handle.as_raw_handle(), 1) } != 0,
            "Cannot terminate the T1 job."
        );
        // A signaled runner alone does not account for a stuck descendant.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !self.empty()? {
            ensure!(Instant::now() < deadline, "Timed out retiring the T1 job.");
            thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    }
}

#[test]
fn empty_job_requires_proof_of_unassigned_child_exit() {
    use std::{
        os::windows::io::AsHandle,
        process::{Command, Stdio},
    };

    let job = Job::new().unwrap();
    let mut child = Command::new("cmd.exe")
        .args(["/d", "/q", "/c", "set /p line="])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let handle = child.as_handle().try_clone_to_owned().unwrap();
    assert!(job.unassigned.set(Process(handle)).is_ok());
    assert!(job.retire().is_err());
    assert!(!job.exited());
    child.wait().unwrap();
    assert!(job.exited());
}

#[test]
fn a_work_folder_that_is_still_open_is_deleted_a_little_later() {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };

    let job = Job::new().unwrap();
    let path = job.work_dir().to_owned();
    fs::write(path.join("left"), "").unwrap();
    // Shared as a working directory is: nobody else may delete it.
    let open = File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(&path)
        .unwrap();
    assert!(fs::remove_dir_all(&path).is_err() && path.exists());
    let user = thread::spawn(move || {
        thread::sleep(Duration::from_millis(200));
        drop(open);
    });
    drop(job);
    assert!(!path.exists());
    user.join().unwrap();
}

pub(super) struct Process(OwnedHandle);

impl Process {
    /// Only credit bytes already counted against both physical and committed memory.
    pub(super) fn resident(&self) -> u64 {
        use windows_sys::Win32::System::ProcessStatus::{
            K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX,
        };
        let mut counters = PROCESS_MEMORY_COUNTERS_EX::default();
        let size = size_of_val(&counters) as u32;
        // SAFETY: the process handle stays open, and size names the actual extended buffer.
        if unsafe {
            K32GetProcessMemoryInfo(self.0.as_raw_handle(), (&raw mut counters).cast(), size)
        } == 0
        {
            return 0;
        }
        counters.WorkingSetSize.min(counters.PrivateUsage) as u64
    }

    pub(super) fn wait(&self, millis: u32) -> Result<Option<u32>> {
        let process = self.0.as_raw_handle();
        // SAFETY: the process handle remains open throughout the wait and exit query.
        match unsafe { WaitForSingleObject(process, millis) } {
            WAIT_TIMEOUT => Ok(None),
            WAIT_OBJECT_0 => {
                let mut code = 0;
                ensure!(
                    unsafe { GetExitCodeProcess(process, &mut code) } != 0,
                    "Cannot read T1 exit status."
                );
                Ok(Some(code))
            }
            _ => bail!("Cannot wait for the T1 runner."),
        }
    }
}

fn pipe() -> Result<(OwnedHandle, File)> {
    let (mut read, mut write) = (null_mut(), null_mut());
    // SAFETY: both outputs are writable. Neither handle starts inheritable.
    // The entire handoff fits in the empty pipe without waiting for a reader.
    ensure!(
        unsafe { CreatePipe(&mut read, &mut write, null(), 4096) } != 0,
        "Cannot create the T1 control pipe."
    );
    // SAFETY: the two successful outputs are ours to close.
    Ok(unsafe {
        (
            OwnedHandle::from_raw_handle(read),
            File::from_raw_handle(write),
        )
    })
}

fn wide(text: &OsStr) -> Vec<u16> {
    text.encode_wide().chain([0]).collect()
}

pub fn windows_folder() -> Result<OsString> {
    let mut root = [0; 260];
    // SAFETY: pass the buffer's capacity in UTF-16 code units.
    let len = unsafe { GetSystemWindowsDirectoryW(root.as_mut_ptr(), root.len() as u32) } as usize;
    ensure!(len > 0 && len < root.len(), "Cannot locate Windows.");
    Ok(OsString::from_wide(&root[..len]))
}

fn environment(work: &Path, decision: Option<&Path>) -> Result<Vec<u16>> {
    let root = windows_folder()?;
    let work = work.as_os_str();
    // Windows expects sorted, NUL-terminated entries and a final empty entry.
    let mut vars = BTreeMap::from([
        ("APPDATA=", work),
        ("HOME=", work),
        ("LOCALAPPDATA=", work),
        ("PATH=", OsStr::new("")),
        ("PROGRAMDATA=", work),
        ("SystemRoot=", root.as_os_str()),
        ("TEMP=", work),
        ("TMP=", work),
        ("USERPROFILE=", work),
    ]);
    if let Some(directory) = decision {
        vars.insert("BOUBOU_DECISION_MODEL=", directory.as_os_str());
    }
    // The driver compiles GPU code for cards older than RTX 30, which can take minutes.
    // Keep the result, because the work folder is deleted with the runner.
    let cache = dirs::data_local_dir().map(|local| local.join("BouBou").join("cuda-cache"));
    if let Some(cache) = &cache {
        vars.insert("CUDA_CACHE_PATH=", cache.as_os_str());
    }
    let mut block = Vec::new();
    for (name, value) in vars {
        block.extend(name.encode_utf16());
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
    exe: &Path,
    work: &Path,
    decision: Option<&Path>,
    reader: HANDLE,
    job: HANDLE,
) -> Result<PROCESS_INFORMATION> {
    let mut args = OsString::from("\"");
    args.push(exe);
    args.push(format!("\" -I -B -m boubou_runner {}", reader as usize));
    let exe = wide(exe.as_os_str());
    let mut args = wide(&args);
    let env = environment(work, decision)?;
    let cwd = wide(work.as_os_str());
    let values = [
        (PROC_THREAD_ATTRIBUTE_HANDLE_LIST, reader),
        (PROC_THREAD_ATTRIBUTE_JOB_LIST, job),
    ];
    let count = values.len() as u32;
    let mut size = 0;
    // SAFETY: the first call only returns the required byte count.
    unsafe { InitializeProcThreadAttributeList(null_mut(), count, 0, &mut size) };
    ensure!(size > 0, "Cannot size the T1 process attributes.");
    let mut storage = vec![0usize; size.div_ceil(size_of::<usize>())];
    let list = storage.as_mut_ptr().cast();
    // SAFETY: pointer-aligned storage covers the requested bytes through guard drop.
    ensure!(
        unsafe { InitializeProcThreadAttributeList(list, count, 0, &mut size) } != 0,
        "Cannot initialize T1 process attributes."
    );
    let attributes = Attributes(list);
    for (attribute, handle) in &values {
        // SAFETY: each list consists of one live handle in stable storage.
        ensure!(
            unsafe {
                UpdateProcThreadAttribute(
                    attributes.0,
                    0,
                    *attribute as usize,
                    (&raw const *handle).cast(),
                    size_of::<HANDLE>(),
                    null_mut(),
                    null(),
                )
            } != 0,
            "Cannot restrict T1 handle inheritance or assign its job."
        );
    }
    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES; // All three handles stay null.
    startup.lpAttributeList = attributes.0;
    let flags = EXTENDED_STARTUPINFO_PRESENT
        | CREATE_NO_WINDOW
        | CREATE_UNICODE_ENVIRONMENT
        | CREATE_SUSPENDED;
    let mut info = PROCESS_INFORMATION::default();
    // SAFETY: mark only the control reader inheritable, immediately before
    // creation. HANDLE_LIST excludes any other inheritable handles in the host.
    ensure!(
        unsafe { SetHandleInformation(reader, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) } != 0,
        "Cannot pass the T1 control pipe."
    );
    // SAFETY: the path, writable command line, environment and working directory
    // are terminated UTF-16. The extended startup list is live for this call.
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
        "Cannot create the T1 runner in its job."
    );
    Ok(info)
}
