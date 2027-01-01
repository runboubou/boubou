//! Use the same runtime for the startup probe, model sessions and direct graph tests.
use anyhow::{Context, Result, ensure};
use ort::sys::{self, OrtApi, OrtApiBase};
use std::mem;

// Rust's test harness bypasses main and can open several models in parallel.
#[cfg(test)]
pub(super) fn init_for_tests() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| init().expect("Cannot initialize ONNX Runtime"));
}

// kokoro-micro enables ort's api-24 by default. ort-sys rc.12 omits
// KernelInfo_GetOperatorSinceVersion in that extension, shifting later calls.
// Only import the 390 slots of API 23, even with the larger Rust type.
const SLOT: usize = mem::size_of::<unsafe extern "system" fn()>();
const API_BYTES: usize = 390 * SLOT;
const _: () = {
    assert!(mem::offset_of!(OrtApi, CreateExternalInitializerInfo) + SLOT == API_BYTES);
    // Recheck the binding when upstream changes the table.
    let slots = match sys::ORT_API_VERSION {
        23 => 390,
        24 => 414,
        _ => panic!("Unexpected ONNX Runtime API version"),
    };
    assert!(mem::size_of::<OrtApi>() == slots * SLOT);
};

// SAFETY: The base and the table it returns must come from a live ONNX Runtime.
// The caller must keep that runtime loaded while the installed API is in use.
unsafe fn api23(base: *const OrtApiBase) -> Result<OrtApi> {
    // SAFETY: The caller supplies the library's OrtGetApiBase result.
    let base = unsafe { base.as_ref() }.context("Missing ONNX Runtime API base")?;
    #[cfg(windows)]
    {
        // SAFETY: GetVersionString returns a static C string from the verified DLL.
        let version = unsafe { (base.GetVersionString)() };
        ensure!(
            !version.is_null() && unsafe { std::ffi::CStr::from_ptr(version) } == c"1.24.2",
            "Unexpected ONNX Runtime version"
        );
    }
    // SAFETY: GetApi returns null for an unsupported version.
    let src = unsafe { (base.GetApi)(23) };
    ensure!(!src.is_null(), "ONNX Runtime API 23 is unavailable");
    let mut api = sys::stub::api();
    // SAFETY: The versioned prefix fits both tables. Leave any later fields
    // as ort's stubs and never dereference the C table as the larger Rust type.
    unsafe {
        std::ptr::copy_nonoverlapping(src.cast::<u8>(), (&raw mut api).cast(), API_BYTES);
    }
    Ok(api)
}

#[cfg(unix)]
pub(super) fn init() -> Result<()> {
    // SAFETY: The linked runtime lives for the entire process.
    let api = unsafe { api23(sys::OrtGetApiBase()) }?;
    ensure!(ort::set_api(api), "ONNX Runtime already loaded");
    Ok(())
}

#[cfg(windows)]
pub(super) fn init() -> Result<()> {
    use sha2::{Digest, Sha256};
    use std::{io::Read, os::windows::fs::OpenOptionsExt};

    // Deny writes and replacement from verification through loading.
    let path = std::env::current_exe()?.with_file_name("onnxruntime.dll");
    let mut file = std::fs::File::options()
        .read(true)
        .share_mode(1)
        .open(&path)?;
    ensure!(
        file.metadata()?.len() == 14_148_680,
        "Unexpected ONNX Runtime"
    );
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    ensure!(
        data_encoding::HEXLOWER.encode(&Sha256::digest(&bytes))
            == "114947d633e6844ce3c4b51ef6678f776628571d08a5763859c61642c8dcca9c",
        "Unexpected ONNX Runtime"
    );
    drop(bytes);
    // SAFETY: Only the pinned companion is accepted, including in source builds.
    unsafe { load_dll(&path) }?;
    ensure!(
        ort::init().with_telemetry(false).commit(),
        "ONNX Runtime already initialized"
    );
    Ok(())
}

// Bypass ort rc.12's dynamic loader. Its error constructor calls back into
// the same initializer on a failed load, deadlocking the worker.
// SAFETY: A loadable file must be the verified companion DLL.
#[cfg(windows)]
unsafe fn load_dll(path: &std::path::Path) -> Result<()> {
    use libloading::os::windows::{
        LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32, Library,
    };
    type GetBase = unsafe extern "system" fn() -> *const OrtApiBase;
    // SAFETY: The caller verifies the DLL. Search only its folder and System32.
    let library = unsafe {
        Library::load_with_flags(
            path,
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
        )
    }?;
    // SAFETY: This is the ONNX Runtime C entry point. Keep the library alive
    // for the process lifetime once ort owns its function pointers.
    let api = unsafe {
        let get_base = library.get::<GetBase>(b"OrtGetApiBase\0")?;
        api23(get_base())?
    };
    ensure!(ort::set_api(api), "ONNX Runtime already loaded");
    mem::forget(library);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::c_char;

    #[test]
    fn requires_api_23_even_when_cargo_enables_24() {
        unsafe extern "system" fn last_slot(
            _: *const sys::os_char,
            _: i64,
            _: usize,
            _: *mut *mut sys::OrtExternalInitializerInfo,
        ) -> sys::OrtStatusPtr {
            unreachable!("only the function address is compared")
        }
        unsafe extern "system" fn version() -> *const c_char {
            c"1.24.2".as_ptr()
        }
        unsafe extern "system" fn get(version: u32) -> *const OrtApi {
            static TABLE: OrtApi = OrtApi {
                CreateExternalInitializerInfo: last_slot,
                ..sys::stub::api()
            };
            if version == 23 {
                &TABLE
            } else {
                std::ptr::null()
            }
        }
        unsafe extern "system" fn unavailable(_: u32) -> *const OrtApi {
            std::ptr::null()
        }

        let mut base = OrtApiBase {
            GetApi: get,
            GetVersionString: version,
        };
        // SAFETY: The callbacks return static data or null.
        unsafe {
            assert!(api23(std::ptr::null()).is_err());
            let imported = api23(&base).unwrap();
            assert_eq!(
                imported.CreateExternalInitializerInfo as usize,
                last_slot as *const () as usize
            );
            #[cfg(windows)]
            {
                unsafe extern "system" fn missing() -> *const c_char {
                    std::ptr::null()
                }
                unsafe extern "system" fn wrong() -> *const c_char {
                    c"1.24.4".as_ptr()
                }
                for invalid in [missing, wrong] {
                    base.GetVersionString = invalid;
                    assert!(api23(&base).is_err());
                }
                base.GetVersionString = version;
            }
            base.GetApi = unavailable;
            assert!(api23(&base).is_err());
        }
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires the pinned onnxruntime.dll beside the test binary"
    )]
    fn direct_graph_loads_share_a_working_runtime() -> Result<()> {
        // A bad graph must reach ONNX Runtime and return an error, even when
        // the test harness skipped main. A second session reuses the same API.
        assert!(crate::graph::cpu(b"not a graph", true, false).is_err());
        ort::session::Session::builder()?;
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn missing_and_invalid_dlls_return_without_deadlock() -> Result<()> {
        use std::{sync::mpsc, thread, time::Duration};
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("onnxruntime.dll");
        let (done, result) = mpsc::channel();
        thread::spawn(move || {
            // SAFETY: Neither an absent file nor these bytes can load as a DLL.
            assert!(unsafe { load_dll(&path) }.is_err());
            std::fs::write(&path, b"not a DLL").unwrap();
            assert!(unsafe { load_dll(&path) }.is_err());
            done.send(()).unwrap();
        });
        result.recv_timeout(Duration::from_secs(5))?;
        Ok(())
    }
}
