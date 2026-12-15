"""Run with the relocated Windows python.exe -I -B. No model files are needed."""

import os
import shutil
import sys
import sysconfig
import tempfile
from pathlib import Path
from unittest.mock import patch


def check_broken_install(data, work):
    import boubou_speech

    def reject(error):
        try:
            boubou_speech.prepare()
        except error:
            assert "speech_to_speech.s2s_pipeline" not in sys.modules
        else:
            raise AssertionError("Accepted invalid NLTK data")

    # Damage a copy and offer the intact one as an external cache.
    copy = shutil.copytree(data, work / "nltk_data")
    with patch.object(sys, "executable", str(work / "python.exe")), patch.dict(os.environ, NLTK_DATA=str(data)):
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
    shutil.rmtree(copy)


def check_speech(root, work):
    import boubou_speech

    data = root / "nltk_data"
    check_broken_install(data, work)
    other = work / "other"
    (other / "Library/bin").mkdir(parents=True)
    (other / "bin/x64").mkdir(parents=True)
    os.environ.update(PYTHONUSERBASE=str(other), NVTOOLSEXT_PATH=str(other))
    sysconfig.get_config_vars()  # Cache the external user base before preparing the pipeline.
    pipeline = boubou_speech.prepare()
    import nano_parakeet
    import nltk
    import torch
    import torchaudio
    from pocket_tts import TTSModel
    from speech_to_speech.STT.parakeet_tdt_handler import ParakeetTDTSTTHandler
    from speech_to_speech.TTS.pocket_tts_handler import PocketTTSHandler

    assert nltk.data.path == [str(data)]
    assert nltk.sent_tokenize("Welcome back. Ready?") == ["Welcome back.", "Ready?"]
    assert nltk.pos_tag(["Ready"])[0][0] == "Ready"
    assert torch.__version__ == torchaudio.__version__ == "2.11.0+cpu"
    assert torch.version.cuda is None
    assert not Path(os.environ["TORCHINDUCTOR_CACHE_DIR"]).is_relative_to(root)

    args = pipeline.parse_arguments([
        "--stt", "parakeet-tdt", "--parakeet_tdt_device", "cpu",
        "--tts", "pocket", "--pocket_tts_device", "cpu", "--pocket_tts_voice", "alba",
        "--llm_backend", "responses-api",
    ])
    pipeline.prepare_all_args(args)
    assert args.stt_backend.name == "parakeet-tdt" and args.stt_backend.config["device"] == "cpu"
    assert args.tts_backend.name == "pocket" and args.tts_backend.config["device"] == "cpu"
    assert args.tts_backend.config["voice"] == "alba"


def main():
    root = Path(sys.executable).parent
    assert sys.platform == "win32" and sys.version_info[:3] == (3, 11, 18) and sys.maxsize > 2**32
    assert sys.flags.isolated and sys.dont_write_bytecode
    assert all(Path(path).is_relative_to(root) for path in sys.path), sys.path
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
            check_speech(root, Path(work))
        assert add_dll.called and all(Path(call.args[0]).is_relative_to(root) for call in add_dll.call_args_list)
    assert not attempts, attempts
    changed = before.symmetric_difference(root.rglob("*"))
    assert not changed, [path.relative_to(root) for path in changed]
    print("Private Windows CPU speech pipeline passed offline checks.")


if __name__ == "__main__":
    main()
