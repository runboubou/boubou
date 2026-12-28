# Windows native workers

Build from the repository root on x64 Windows with MSVC 14.44 (v143) in Visual Studio 2022 or 2026,
LLVM, CMake, Ninja, Rust and Python 3.11 or later. Python runs the build checks.
The installed programs use the Rust executables and their verified DLLs.

```powershell
. ./.github/scripts/windows_toolchain.ps1
python -B desktop/packaging/windows/runtime.py build workers --release --cuda
python -B desktop/packaging/windows/runtime.py receipt workers/tree --unsigned --cuda
$env:BOUBOU_WINDOWS_WORKERS_SHA256 = (Get-FileHash workers/tree/BUILD.json).Hash.ToLowerInvariant()
cargo build --locked --release --target x86_64-pc-windows-msvc --bin boubou --features boubou-runtime/cuda
Copy-Item target/x86_64-pc-windows-msvc/release/boubou.exe workers/tree/
./workers/tree/boubou.exe list
```

Use a new output directory. The build fetches pinned NVIDIA CUDA 12.8.1
components into a temporary directory. It does not change the system toolkit
or install a driver. For the CPU build, omit both `--cuda` flags and the Cargo
feature. Keep the host and workers from the same build together.

Run `./workers/tree/boubou.exe pull <model>` for each requested model before
using `serve`. The Windows API only uses verified local files. The
[Windows speech check](../../.github/workflows/qwen-windows.yml) runs actual
Pocket, Whisper and Parakeet inference after a merge. GPU and microphone
acceptance require separate measurements on the target hardware.
