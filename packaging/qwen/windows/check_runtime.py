"""Check relocated Windows CPU speech offline with python.exe -I -B."""

import argparse
import ctypes
import hashlib
import os
import shutil
import sys
import sysconfig
import tempfile
from ctypes import wintypes
from importlib import import_module, metadata, resources
from pathlib import Path
from queue import Queue
from threading import Event
from unittest.mock import patch
from zoneinfo import ZoneInfo

from build_runtime import ZIP_PACKAGES, check_dependencies


def check_imports(root):
    site = root / "Lib/site-packages"
    for name in sorted(ZIP_PACKAGES):
        module = import_module(name)
        assert Path(module.__file__).is_relative_to(root / "deps.zip"), module
        assert not (site / name).exists(), name
    import openai
    from openai.types.responses import ResponseOutputText

    assert metadata.version("openai") == openai.__version__
    assert ResponseOutputText(type="output_text", text="ok", annotations=[]).text == "ok"
    with resources.files("tzdata.zoneinfo.America").joinpath("New_York").open("rb") as stream:
        ZoneInfo.from_file(stream)


def check_broken_install(data, work, vad_dir):
    import boubou_speech
    import vad

    def reject(error, **options):
        try:
            boubou_speech.prepare(**options)
        except error:
            assert "speech_to_speech.s2s_pipeline" not in sys.modules
        else:
            raise AssertionError("Accepted a damaged runtime")

    # Damage a copy and offer the intact one as an external cache.
    if vad_dir is not None:
        copy = work / "vad"
        copy.mkdir()
        for name in vad.FILES:
            shutil.copyfile(vad_dir / name, copy / name)  # Keep the test copies writable.
        with patch.dict(os.environ, TORCH_HOME=str(vad_dir), HF_HUB_CACHE=str(vad_dir)):
            for name in vad.FILES:
                path = copy / name
                path.unlink()
                reject(FileNotFoundError, vad_dir=copy)
                shutil.copyfile(vad_dir / name, path)
                with path.open("r+b") as stream:
                    stream.write(b"\xff")
                reject(ValueError, vad_dir=copy)
                shutil.copyfile(vad_dir / name, path)
        shutil.rmtree(copy)
    copy = shutil.copytree(data, work / "nltk_data")
    with patch.object(sys, "executable", str(work / "python.exe")), patch.dict(os.environ, NLTK_DATA=str(data)):
        for name in boubou_speech.REDIST:
            shutil.copyfile(data.parent / name, work / name)
        for name in boubou_speech.DATA:
            resource = copy / name
            moved = resource.rename(work / "missing")
            reject(FileNotFoundError)
            moved.rename(resource)
            file = next(path for path in resource.rglob("*") if path.is_file() and path.stat().st_size)
            with file.open("r+b") as stream:
                stream.write(b"\xff")
            reject(ValueError)
            shutil.copyfile(data / file.relative_to(copy), file)
        # A system installation could otherwise hide ONNX Runtime's missing dependency.
        dll = work / "msvcp140_1.dll"
        dll.unlink()
        reject(FileNotFoundError)
        dll.write_bytes(b"damaged")
        reject(ValueError)
    shutil.rmtree(copy)


def check_speech(root, work, pocket_dir=None, vad_dir=None):
    import boubou_speech
    import pocket
    import vad

    data = root / "nltk_data"
    check_broken_install(data, work, vad_dir)
    other = work / "other"
    (other / "Library/bin").mkdir(parents=True)
    (other / "bin/x64").mkdir(parents=True)
    os.environ.update(PYTHONUSERBASE=str(other), NVTOOLSEXT_PATH=str(other))
    sysconfig.get_config_vars()  # Cache the external user base before preparing the pipeline.
    pipeline = boubou_speech.prepare(pocket_dir=pocket_dir, vad_dir=vad_dir)
    import nano_parakeet
    import nltk
    import sklearn
    import torch
    import torchaudio
    from pocket_tts import TTSModel
    from speech_to_speech.STT.parakeet_tdt_handler import ParakeetTDTSTTHandler
    from speech_to_speech.TTS.pocket_tts_handler import PocketTTSHandler

    assert nltk.data.path == [str(data)]
    assert nltk.pos_tag(["Ready"])[0][0] == "Ready"
    assert torch.__version__ == torchaudio.__version__ == "2.11.0+cpu"
    assert torch.version.cuda is None
    assert not Path(os.environ["TORCHINDUCTOR_CACHE_DIR"]).is_relative_to(root)

    detection = ["--vad", "silero", "--smart_turn_model_path", str(vad_dir / vad.SMART_TURN)] if vad_dir else []
    args = pipeline.parse_arguments([
        *detection,
        "--stt", "parakeet-tdt", "--parakeet_tdt_device", "cpu",
        "--tts", "pocket", "--pocket_tts_device", "cpu", "--pocket_tts_voice", "alba",
        "--pocket_tts_language", pocket.LANGUAGE, "--pocket_tts_sample_rate", "24000",
        "--llm_backend", "responses-api",
    ])
    pipeline.prepare_all_args(args)
    assert args.stt_backend.name == "parakeet-tdt" and args.stt_backend.config["device"] == "cpu"
    assert args.tts_backend.name == "pocket" and args.tts_backend.config["device"] == "cpu"
    assert args.tts_backend.config["voice"] == "alba"
    if pocket_dir is not None:
        torch.manual_seed(0)
        samples = check_reading(PocketTTSHandler, args.tts_backend.config)
        pocket.verify(pocket_dir)
        if vad_dir is not None:
            check_detection(pipeline, args.vad_handler_kwargs, samples)
            vad.verify(vad_dir)


def check_reading(handler_type, config):
    import numpy as np
    from speech_to_speech.api.openai_realtime.runtime_config import RuntimeConfig
    from speech_to_speech.pipeline.messages import TTSInput

    with patch("pocket_tts.utils.utils.hf_hub_download", side_effect=AssertionError) as hub:
        handler = handler_type(Event(), Queue(), Queue(), setup_args=(Event(),), setup_kwargs=config)
        try:
            assert not handler.model.has_voice_cloning
            assert handler.sample_rate == handler.model.sample_rate == 24000
            for voice in ("eve", "alba"):
                session = RuntimeConfig(session={"type": "realtime", "audio": {"output": {"voice": voice}}})
                line = TTSInput(text="Please bring seven apples.", runtime_config=session)
                samples = np.concatenate(list(handler.process(line)))
                assert samples.dtype == np.int16 and np.any(samples)
                assert handler.voice_state is handler.voice_states[voice]
        finally:
            handler.cleanup()
        hub.assert_not_called()  # Pocket can catch a failed lookup and try another model.
    print(f"Pocket TTS produced {samples.size} samples at 24 kHz offline.")
    return samples


def check_detection(pipeline, config, samples):
    import numpy as np
    import torch
    from scipy.signal import resample_poly

    listen = Event()
    listen.set()
    with (
        patch("torch.hub.load", side_effect=AssertionError) as hub,
        patch("huggingface_hub.hf_hub_download", side_effect=AssertionError) as hf,
    ):
        handler = pipeline.VADHandler(
            Event(), Queue(), Queue(), setup_args=(listen,),
            setup_kwargs={**vars(config), "speculative_turns": pipeline.SpeculativeTurnTracker()},
        )
        try:
            assert handler.sample_rate == 16000 and handler.iterator.model is handler.model
            assert isinstance(handler.model, torch.jit.ScriptModule) and not handler.model.training
            assert {tensor.device.type for tensor in handler.model.state_dict().values()} == {"cpu"}
            analyzer = handler.smart_turn_analyzer
            assert analyzer.model_path == Path(config.smart_turn_model_path).absolute()
            assert analyzer.session.get_providers() == ["CPUExecutionProvider"]

            def detect(pcm):
                return [item for frame in pcm.reshape(-1, 512) for item in handler.process(frame.tobytes())]

            silence = np.zeros(32 * 512, dtype=np.int16)
            assert not detect(silence) and not handler.iterator.triggered
            assert 0 <= analyzer.predict(silence).probability <= 1
            speech = resample_poly(samples.astype(np.float32), 2, 3).clip(-32768, 32767).astype(np.int16)
            turns = detect(np.pad(speech, (0, silence.size + (-speech.size % 512))))
            assert turns and all(item.mode == "final" and np.any(item.audio) for item in turns)
            # The handler catches inference failures and can still emit a final turn.
            assert handler._last_smart_turn_status in ("complete", "incomplete")
        finally:
            handler.cleanup()
        hub.assert_not_called()
        hf.assert_not_called()
    print("Silero and Smart Turn ran on CPU with silence and synthetic speech offline.")


def check_onnx(test_model):
    import numpy as np
    import onnxruntime as ort

    if test_model is None:
        return
    with test_model.open("rb") as stream:
        model = stream.read(131)  # One byte past the 130-byte graph to catch trailing data.
    if hashlib.sha256(model).hexdigest() != "71f431c4e9321ec6fbeb158d02ed240459a7dcc98673fa79a4f439ce42efaf10":
        raise ValueError("Expected mul_1.onnx from the locked ONNX Runtime wheel")
    session = ort.InferenceSession(model, providers=["CPUExecutionProvider"])
    assert session.get_providers() == ["CPUExecutionProvider"]
    weights = np.arange(1, 7, dtype=np.float32).reshape(3, 2)
    for x in (weights, -weights):
        result, = session.run(["Y"], {"X": x})
        np.testing.assert_array_equal(result, x * weights)
    print("ONNX Runtime CPU multiplication passed.")


def loaded_modules():
    # A name-only lookup can hide a second copy loaded by absolute path.
    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel.GetCurrentProcess.restype = wintypes.HANDLE
    kernel.K32EnumProcessModules.argtypes = [
        wintypes.HANDLE, ctypes.POINTER(wintypes.HMODULE), wintypes.DWORD, wintypes.LPDWORD,
    ]
    kernel.GetModuleFileNameW.argtypes = [wintypes.HMODULE, wintypes.LPWSTR, wintypes.DWORD]
    modules = (wintypes.HMODULE * 4096)()
    needed = wintypes.DWORD()
    process = kernel.GetCurrentProcess()
    if not kernel.K32EnumProcessModules(process, modules, ctypes.sizeof(modules), ctypes.byref(needed)):
        raise ctypes.WinError(ctypes.get_last_error())
    assert needed.value <= ctypes.sizeof(modules)
    buffer = ctypes.create_unicode_buffer(32768)
    for handle in modules[:needed.value // ctypes.sizeof(wintypes.HMODULE)]:
        length = kernel.GetModuleFileNameW(handle, buffer, len(buffer))
        if not 0 < length < len(buffer):
            raise ctypes.WinError(ctypes.get_last_error())
        yield Path(buffer.value)


def check_loaded_redist(root):
    from boubou_speech import REDIST

    loaded = {path for path in loaded_modules() if path.name.lower() in REDIST}
    assert loaded == {root / name for name in REDIST}, loaded


def main(test_model=None, pocket_dir=None, vad_dir=None):
    root = Path(sys.executable).parent
    assert sys.platform == "win32" and sys.version_info[:3] == (3, 11, 18) and sys.maxsize > 2**32
    assert sys.flags.isolated and sys.dont_write_bytecode
    assert all(Path(path).is_relative_to(root) for path in sys.path), sys.path
    check_dependencies(root)
    before = set(root.rglob("*"))
    attempts = []

    def offline(event, args):
        if event in {"socket.connect", "socket.getaddrinfo", "socket.gethostbyname", "socket.sendto"}:
            attempts.append(event)
            raise AssertionError(event)

    sys.addaudithook(offline)
    with tempfile.TemporaryDirectory() as work:
        os.environ.update(USERPROFILE=work, HOME=work, HF_HOME=work, HF_HUB_CACHE=work, TORCH_HOME=work,
                          XDG_CACHE_HOME=work, NLTK_DATA=work)
        with patch.object(os, "add_dll_directory", wraps=os.add_dll_directory) as add_dll:
            check_speech(root, Path(work), pocket_dir, vad_dir)
            check_imports(root)
            check_onnx(test_model)
            check_loaded_redist(root)
        assert add_dll.called and all(Path(call.args[0]).is_relative_to(root) for call in add_dll.call_args_list)
    assert not attempts, attempts
    changed = before.symmetric_difference(root.rglob("*"))
    assert not changed, [path.relative_to(root) for path in changed]
    print("Private Windows CPU speech pipeline passed offline checks.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("test_model", nargs="?", type=Path, help="Run the CPU graph saved with --test-model")
    parser.add_argument("--pocket", type=Path, help="Read aloud using a staged Pocket TTS directory")
    parser.add_argument("--vad", type=Path, help="Detect the Pocket speech with staged Silero and Smart Turn")
    args = parser.parse_args()
    if args.vad is not None and args.pocket is None:
        parser.error("--vad requires --pocket for synthetic speech")
    main(args.test_model, args.pocket, args.vad)
