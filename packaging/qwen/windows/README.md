# Windows T1 speech

## Stage and check the private Python

Run the [builder](build_runtime.py) with Python 3.11, pip and network
access on Windows or Linux. Use new output paths. It verifies the
interpreter, [Windows wheels](requirements.lock), Microsoft redistributable
and both NLTK archives before unpacking them. It publishes the runtime
in one rename. Neither the build nor these checks need speech model weights.

On Windows, run these checks in PowerShell from the repository root.

```powershell
$win = "packaging/qwen/windows"
$runtime = "$env:TEMP\Moved speech"
$graph = "$env:TEMP\mul_1.onnx"
python -B "$win/build_runtime.py" "$env:TEMP\stage" --test-model $graph
Move-Item "$env:TEMP\stage" $runtime
& "$runtime\python.exe" -I -B "$win/check_runtime.py" $graph
& "$runtime\python.exe" -I -B -m unittest discover -s $win
```

The check verifies loaded DLL paths and runs two offline CPU calculations
with a 130-byte example from the locked ONNX Runtime wheel. Omit
`--test-model` when building for distribution. The graph stays outside the runtime.

In the private interpreter, call `boubou_speech.prepare()` before importing
Pocket or the speech handlers. It verifies the DLLs and NLTK data, limits
NLTK to that directory, imports and returns the pipeline, and keeps the
compiler cache outside the installation. Missing or damaged data stops
startup even when the user has another copy.

## Visual C++ deployment

The builder pins Microsoft's Visual Studio 2026 x64 REDIST VSIX and
verifies [five DLLs by SHA-256](boubou_speech.py) from release 14.52.37029.
It replaces Python's older pair beside `python.exe` and redirects
scikit-learn's CRT and OpenMP preloads there. Players need no installer,
administrator rights, developer tools or PATH changes for these DLLs.

Before release, verify the publisher's [license and REDIST rights](https://learn.microsoft.com/en-us/visualstudio/releases/2026/redistribution#visual-c-runtime-files),
notices and signatures for every shipped file, including the wheels' private
`msvcp140-*.dll` dependencies. Test offline on a clean Windows 11 standard
account. [Local deployment](https://learn.microsoft.com/en-us/cpp/windows/choosing-a-deployment-method)
leaves servicing to BouBou. Track Microsoft fixes, update the VSIX and DLL
hashes together, rebuild and repeat the relocated checks.

## Convert Parakeet

Convert the [pinned Parakeet TDT 0.6B v3 archive](https://huggingface.co/nvidia/parakeet-tdt-0.6b-v3/resolve/541d1f99c6b0c3cd0b11a95167540bb8edefd82b/parakeet-tdt-0.6b-v3.nemo)
once on the build machine. Use 64-bit Python 3.11 with CPU PyTorch 2.11.0,
`nano-parakeet==0.2.1`, `safetensors==0.8.0` and `sentencepiece==0.2.2`.
The handler and tests also need `speech-to-speech==1.1.0`.

```sh
win=packaging/qwen/windows
work=/path/to/build-volume
source="$work/parakeet-tdt-0.6b-v3.nemo"
python3.11 -B "$win/build_parakeet.py" "$source" "$work/stt"
```

Use a new output directory. The builder checks the source SHA-256 before
reading weights and publishes `model.safetensors`, `tokenizer.model` and
`manifest.json` together after checking both output hashes. Only the build
and reference check need the NeMo file.

The stage includes [parakeet.py](parakeet.py).
Import `parakeet` and call `parakeet.install(path_to_stt)` before starting the pipeline with
`--stt parakeet-tdt --parakeet_tdt_device cpu`. This replaces the process's
`nano_parakeet.from_pretrained` entry for the pinned handler.
`parakeet.load_model(path_to_stt)` loads the recognizer directly. Stop the
runner before replacing files because the model keeps the weights mapped.

## Recognition checks

Run `python3.11 -B -m unittest discover -s packaging/qwen/windows` without
downloading model weights.

For a full comparison, use a synthetic mono 16 kHz WAV. The example uses
FFmpeg with Flite. Each run starts with empty model caches and prints the
SHA-256 of a nonempty transcription. The stock loader also needs 2.5 GB of
temporary disk space.

```sh
set -e
ffmpeg -f lavfi -i "flite=text='Please bring seven apples.':voice=slt" -ar 16000 -ac 1 "$work/sample.wav"
stock=$(TMPDIR="$work" python3.11 -B "$win/check_parakeet.py" --reference "$source" "$work/sample.wav")
mv "$work/stt" "$work/Moved STT"
converted=$(python3.11 -B "$win/check_parakeet.py" --bundle "$work/Moved STT" "$work/sample.wav")
test -n "$stock"
test "$stock" = "$converted"
```
