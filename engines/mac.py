"""Clone voices on a Mac: the page that records them, and the private worker that reads a shared one."""

import importlib.util
import json
import os
import re
import signal
import sys
from contextlib import contextmanager
from pathlib import Path

HERE = Path(__file__).resolve().parent
_spec = importlib.util.spec_from_file_location("boubou_speech_api", HERE / "boubou_speech_api.py")
voice = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(voice)

# Voices cloned on this Mac: <name>.wav, a recording, and <name>.json, what it says and its language.
# Boubou names the folder once it has verified the weights that read them: the Qwen3-TTS Base weights
# of the profile BOUBOU_CLONER for a language Qwen3-TTS speaks, VoxCPM2's of BOUBOU_VOXCPM for twenty
# more, and OmniVoice's of BOUBOU_OMNIVOICE for the rest Whisper hears. The clone page may choose
# another folder. The private worker gets no folder, only BOUBOU_CLONER and one shared voice.
CLONES, CLONER, VOXCPM, OMNIVOICE = (os.environ.get(name) for name in (
    "BOUBOU_VOICES", "BOUBOU_CLONER", "BOUBOU_VOXCPM", "BOUBOU_OMNIVOICE"))
NAME = re.compile(r"[a-z0-9][a-z0-9_-]{0,31}")
# Qwen3-TTS CustomVoice's own speakers keep their names.
SPEAKERS = {name.lower(): name for name in (
    "Aiden", "Ryan", "Ono_Anna", "Sohee", "Vivian", "Serena", "Uncle_Fu", "Dylan", "Eric")}
# The languages Qwen3-TTS speaks, and the twenty more VoxCPM2 reads cloned voices in. OmniVoice reads
# the other languages Whisper hears.
LANGUAGES = {"en", "ja", "zh", "ko", "es", "fr", "de", "pt", "it", "ru"}
OTHERS = {"nl", "hi", "ar", "my", "da", "fi", "el", "he", "id", "km", "lo", "ms", "no", "pl", "sw", "sv",
          "tl", "th", "tr", "vi"}
# Every language Whisper writes down, the ones OmniVoice reads included.
WHISPER = LANGUAGES | OTHERS | {
    "ca", "uk", "cs", "ro", "hu", "ta", "ur", "hr", "bg", "lt", "la", "mi", "ml", "cy", "sk",
    "te", "fa", "lv", "bn", "sr", "az", "sl", "kn", "et", "mk", "br", "eu", "is", "hy", "ne",
    "mn", "bs", "kk", "sq", "gl", "mr", "pa", "si", "sn", "yo", "so", "af", "oc", "ka", "be",
    "tg", "sd", "gu", "am", "yi", "uz", "fo", "ht", "ps", "tk", "nn", "mt", "sa", "lb", "bo",
    "mg", "as", "tt", "haw", "ln", "ha", "ba", "jw", "su", "yue"
}


def cloned(name):
    """The recording, words and language of the voice cloned as `name`, if there is one."""
    name = str(name or "").lower()
    folder = Path(CLONES or "")
    if not (CLONES and NAME.fullmatch(name) and (folder / f"{name}.json").is_file()
            and (folder / f"{name}.wav").is_file()):
        return None
    words = json.loads((folder / f"{name}.json").read_text())
    return str((folder / f"{name}.wav").resolve()), words["text"], words.get("language", "")


class VoxCPMReader:
    """VoxCPM2 behind the calls that read a voice with Qwen3-TTS Base weights, for a voice cloned in a
    language Qwen3-TTS does not speak: it continues from the recording and its words."""

    def __init__(self, model):
        self.model, self.sample_rate = model, model.sample_rate

    def generate(self, text, ref_audio=None, ref_text=None, **_):
        return self.model.generate(text=text, prompt_audio=ref_audio, prompt_text=ref_text)


class OmniVoiceReader(VoxCPMReader):
    """OmniVoice behind the same calls, for a voice cloned in a language neither Qwen3-TTS nor VoxCPM2
    speaks: it clones from the recording and its words."""

    def __init__(self, model):
        self.model, self.sample_rate = model, model.config.sample_rate

    def generate(self, text, ref_audio=None, ref_text=None, **_):
        return self.model.generate(text=text, ref_audio=ref_audio, ref_text=ref_text)


# The weights that read cloned voices besides the Base weights: their profile, repository and reader.
READERS = {"voxcpm": (VOXCPM, "VoxCPM2", VoxCPMReader), "omnivoice": (OMNIVOICE, "OmniVoice", OmniVoiceReader)}


def kind(clone):
    """Which weights read `clone`, a voice from `cloned`."""
    return "base" if clone[2] in LANGUAGES else "voxcpm" if clone[2] in OTHERS else "omnivoice"


def snapshots(manifest, profile):
    """The pinned Hub snapshots that `profile` lists, by repository."""
    found = {}
    for entry in json.loads(Path(manifest).read_text()):
        parts = Path(entry["path"]).parts
        if profile in entry.get("profiles", ()) and parts[0] == "hub" and len(parts) > 4:
            found[parts[1].split("--")[-1]] = Path(*parts[:4])
    return found


def forget_shared(shared, base):
    """Leave nothing of the shared voice behind in the Base weights `base`."""
    cleared = False
    try:
        # MLX Audio keeps the codes of each recording and its words. Its encoder keeps what it
        # heard until the next recording, and its decoder what an unfinished reading said.
        base._icl_cache.clear()
        tokenizer = base.speech_tokenizer
        encoder = tokenizer.encoder_model
        encoder.encoder_cache = encoder.encoder_transformer.make_cache()
        tokenizer.decoder.reset_streaming_state()
        import mlx.core as mx

        mx.clear_cache()
        cleared = True
    except Exception:
        # The voice stays kept, so the worker never reports that it is idle.
        pass
    shared.close(cleared)


def load_clone_whisper(cache, found, work, load_model):
    # MLX's Whisper conversion omits its processor, which the original snapshot holds.
    whisper = Path(work, "whisper")
    whisper.mkdir()
    for name in ("whisper-large-v3-turbo", "whisper-large-v3"):
        for path in (cache / found[name]).iterdir():
            if not (whisper / path.name).exists():
                (whisper / path.name).symlink_to(path)
    return load_model(str(whisper))


@contextmanager
def clean_on_term():
    """While serving, end on SIGTERM through SystemExit, so temporary folders are removed on the way out."""
    previous = signal.signal(signal.SIGTERM, lambda number, frame: sys.exit(128 + number))
    try:
        yield
    finally:
        signal.signal(signal.SIGTERM, previous)


def shared_voice_app(key, model, shared):
    """Expose only the authenticated speech endpoint, which reads `shared` in the Base weights `model` once.

    Boubou marks the voice live only for a caller it shared it with, so any other request reaches the
    default voice, which this runner does not have. Whatever happens, the voice is gone after one reading."""
    import asyncio
    import queue
    import threading
    import time

    import numpy as np
    from fastapi import FastAPI
    from fastapi.responses import JSONResponse

    lease = threading.Lock()

    async def pcm(text, speaker):
        if speaker != shared.id or not lease.acquire(blocking=False):
            raise voice.VoiceUnavailable
        chunks, left = queue.Queue(maxsize=8), threading.Event()

        def put(item):
            while not left.is_set():
                try:
                    return chunks.put(item, timeout=0.05)
                except queue.Full:
                    pass

        def work():
            # None ends the reading. An error names no file: the client sees only its kind.
            end = None
            try:
                recording, words, _ = shared.open()
                for part in model.generate(text=text, ref_audio=recording, ref_text=words, lang_code=shared.language):
                    if left.is_set():
                        break
                    audio = np.asarray(part.audio, dtype=np.float32).reshape(-1)
                    if not np.isfinite(audio).all():
                        raise ValueError
                    if audio.size:
                        put((np.clip(audio, -1, 1) * 32767).astype("<i2").tobytes())
            except voice.VoiceUnavailable as error:
                end = error
            except Exception:
                end = RuntimeError("The reading failed.")
            finally:
                forget_shared(shared, model)
                shared.gone = True
                lease.release()
            put(end)

        threading.Thread(target=work, daemon=True).start()
        try:
            deadline = time.monotonic() + voice.INFERENCE_IDLE
            while True:
                try:
                    item = await asyncio.to_thread(chunks.get, timeout=0.1)
                except queue.Empty:
                    if time.monotonic() >= deadline:
                        raise voice.Stalled("The voice made no progress.") from None
                    continue
                if isinstance(item, Exception):
                    raise item
                if item is None:
                    return
                deadline = time.monotonic() + voice.INFERENCE_IDLE
                yield item
        finally:
            left.set()

    def wait_for_idle():
        # Kept means the models may still hold the voice.
        deadline = time.monotonic() + voice.IDLE_PATIENCE
        while lease.locked() or shared.kept:
            if time.monotonic() >= deadline:
                return False
            time.sleep(0.05)
        return True

    def invalid(param, message, code="invalid_request", status=400):
        kind = "server_error" if status >= 500 else "conflict_error" if status == 409 else "invalid_request_error"
        error = {"type": kind, "code": code, "param": param, "message": message}
        return JSONResponse({"error": error}, status_code=status, headers={"Cache-Control": "no-store"})

    app = FastAPI(docs_url=None, redoc_url=None, openapi_url=None)
    voice.register_idle(app, wait_for_idle)
    voice.register_speech(app, {"default": None}, pcm, invalid=invalid,
                          departed=lambda: invalid(None, "The client left before the request was complete."),
                          wait_for_idle=wait_for_idle, shared=shared)
    return voice.runner_access(key)(app)


def _serve_clone(cache, manifest):
    """Read the one voice BOUBOU_SHARED_VOICE names, with the Base weights of BOUBOU_CLONER that Boubou
    verified in `cache`, on the inherited socket."""
    from tempfile import TemporaryDirectory

    listener, key = voice.private_channel()
    pinned = json.loads(os.environ.pop("BOUBOU_SHARED_VOICE"))
    with listener, clean_on_term(), TemporaryDirectory(prefix="boubou-clone-") as work:
        os.environ.update(HF_HUB_OFFLINE="1", HF_HUB_DISABLE_TELEMETRY="1", XDG_CACHE_HOME=f"{work}/cache")
        with voice.exit_on_term(work):
            (base,) = (path for name, path in snapshots(manifest, CLONER).items() if name.startswith("Qwen3-TTS"))
            from mlx_audio.tts.utils import load_model
            import uvicorn

            app = shared_voice_app(key, load_model(str(Path(cache).resolve() / base)), voice.Shared(pinned, work))
        uvicorn.Server(uvicorn.Config(app, log_level="warning")).run(sockets=[listener])


def clone(profile, cache, manifest, *extra):
    """Serve the page that clones a voice: from a recording of a sentence the page shows, or from a
    clip whose words Whisper writes down, which `profile` holds. The Base weights that BOUBOU_CLONER
    holds speak each voice. Each voice stays in BOUBOU_VOICES, on this Mac.

    `boubou voices`, at BOUBOU_BIN, keeps the folder: it lists it, moves it, exports and imports.
    This writes down what each recording dropped into the folder says."""
    import argparse
    import io
    import secrets
    import subprocess
    import threading
    from tempfile import TemporaryDirectory

    import numpy as np
    import soundfile
    import uvicorn
    from fastapi import FastAPI, Form, HTTPException, Request, UploadFile
    from fastapi.concurrency import run_in_threadpool
    from fastapi.responses import HTMLResponse, Response
    from scipy.signal import resample_poly

    address = argparse.ArgumentParser()
    address.add_argument("--host")
    address.add_argument("--port", type=int)
    address = address.parse_args(extra)
    # Links made in temporary storage must not point at a cache named relative to here.
    cache, key, mlx = Path(cache).resolve(), os.environ["BOUBOU_KEY"], threading.Lock()
    # Why each recording dropped into the folder has no words yet, by its path, size and time.
    unheard = {}
    found = snapshots(manifest, profile)
    with TemporaryDirectory(prefix="boubou-clone-") as work:
        # MLX Audio imports the Hub client, which reads its settings at import time.
        os.environ.update(HF_HUB_OFFLINE="1", HF_HUB_DISABLE_TELEMETRY="1", XDG_CACHE_HOME=f"{work}/cache")
        from mlx_audio.stt.generate import load_model as ears
        from mlx_audio.tts.utils import load_model as mouth

        hear = load_clone_whisper(cache, found, work, ears)
        # The Base weights of the size Boubou chose for this computer, BOUBOU_CLONER's.
        (base,) = (path for name, path in snapshots(manifest, CLONER).items() if name.startswith("Qwen3-TTS"))
        speak = mouth(str(cache / base))
        page = (HERE / "clone.html").read_text()
        app = FastAPI(docs_url=None, redoc_url=None, openapi_url=None)

        @app.middleware("http")
        async def keyed(request: Request, call_next):
            # The page is public; everything it does needs the key in the link Boubou opened.
            sent = request.headers.get("authorization", "").encode()
            if request.url.path != "/" and not secrets.compare_digest(sent, f"Bearer {key}".encode()):
                return Response(status_code=403)
            return await call_next(request)

        def samples(clip, rate):
            try:
                audio, given = soundfile.read(io.BytesIO(clip), dtype="float32", always_2d=True)
            except RuntimeError:
                raise HTTPException(400, "Send the voice as a WAV file.") from None
            return resample_poly(audio.mean(axis=1), rate, given).astype(np.float32)

        def wav(audio, rate):
            file = io.BytesIO()
            soundfile.write(file, audio, rate, format="WAV", subtype="PCM_16")
            return file.getvalue()

        def keep(path, content):
            # Whole or not at all: the folder's listing skips hidden files.
            (path.parent / f".{path.name}").write_bytes(content)
            os.replace(path.parent / f".{path.name}", path)

        def library(*options):
            """The folder and its voices after `options`."""
            done = subprocess.run([os.environ["BOUBOU_BIN"], "--voices-dir", CLONES, "voices", "--json", *options],
                                  capture_output=True, text=True)
            if done.returncode:
                said = [line for line in done.stderr.splitlines() if line.strip()] or ["Boubou could not do that."]
                raise HTTPException(400, said[-1].removeprefix("boubou: "))
            return json.loads(done.stdout)

        def write_down(path):
            """Write down what a recording dropped into the folder says, or say why not."""
            try:
                clip = samples(path.read_bytes(), 16000)
            except (HTTPException, OSError):
                return "Boubou cannot read this WAV file. Export it again as a 16-bit WAV."
            if np.abs(clip - clip.mean()).max() < 0.01:
                return "Boubou heard no voice in it."
            with mlx:
                heard = hear.generate(clip, verbose=False)
            text, language = " ".join(heard.text.split()), getattr(heard, "language", None)
            if not language or language not in WHISPER:
                return "Boubou cannot tell its language, or no voice model here speaks it. Upload it on this page instead."
            if not text:
                return "Boubou heard no words in it."
            keep(path.with_suffix(".json"), json.dumps({"text": text, "language": language}).encode())

        @app.get("/")
        def home():
            return HTMLResponse(page, headers={"Cache-Control": "no-store"})

        @app.get("/voices")
        def voices():
            listed, waiting = library(), []
            for name in listed["unheard"]:
                path = Path(CLONES, f"{name}.wav")
                seen = (str(path), path.stat().st_size, path.stat().st_mtime_ns)
                if seen not in unheard:
                    unheard[seen] = write_down(path)
                if unheard[seen]:
                    waiting.append({"file": path.name, "hint": unheard[seen]})
            if len(waiting) < len(listed["unheard"]):
                listed = library()
            listed["attention"] += waiting
            return listed

        @app.post("/folder")
        def choose():
            """Keep voices in a folder the person picks in macOS's own window: a page cannot name one."""
            global CLONES
            picked = subprocess.run(
                ["osascript", "-e", "on run argv", "-e", "activate", "-e",
                 'POSIX path of (choose folder with prompt "Choose the folder that keeps your voices." '
                 "default location (POSIX file (item 1 of argv) as alias))", "-e", "end run", CLONES],
                capture_output=True, text=True)
            # Cancelled.
            if picked.returncode:
                return library()
            listed = library("--folder", picked.stdout.strip())
            CLONES = listed["folder"]
            return listed

        @app.post("/folder/open")
        def show():
            subprocess.run(["open", CLONES], check=False)
            return Response(status_code=204)

        @app.get("/export")
        def export(name: str = ""):
            if name and not NAME.fullmatch(name):
                raise HTTPException(404, "No voice has that name.")
            with TemporaryDirectory(prefix="boubou-export-") as temp:
                archive = Path(temp, "voices.zip")
                library("--export", str(archive), *([name] if name else []))
                content = archive.read_bytes()
            named = f"{name or 'boubou-voices'}.zip"
            return Response(content, media_type="application/zip",
                            headers={"Content-Disposition": f'attachment; filename="{named}"'})

        @app.post("/import")
        async def take(archive: UploadFile):
            with TemporaryDirectory(prefix="boubou-import-") as temp:
                path = Path(temp, "voices.zip")
                path.write_bytes(await archive.read())
                return library("--import", str(path))

        def listen(clip, language=""):
            """What Whisper writes down from 16 kHz `clip`, in `language` when the person named it: Whisper
            names many languages wrongly on its own, and writes them down well once told."""
            with mlx:
                heard = hear.generate(clip, verbose=False, **({"language": language} if language in WHISPER else {}))
            return " ".join(heard.text.split()), language if language in WHISPER else getattr(heard, "language", None)

        @app.post("/check")
        async def check(audio: UploadFile, words: str = Form(""), language: str = Form("")):
            """What Whisper hears in a take, and what to fix before cloning it: `boubou voices --check`
            compares the words heard with `words`, the words the take should say, when given. `language`
            is the one the person chose, when Whisper's own guess was wrong."""
            take = await audio.read()
            text, language = listen(samples(take, 16000), language)
            with TemporaryDirectory(prefix="boubou-check-") as temp:
                path = Path(temp, "take.wav")
                path.write_bytes(take)
                compared = [f"--words={words}", f"--heard={text}"] if words.strip() else []
                found = library("--check", str(path), *compared)
            return {**found, "text": text, "language": language if language in WHISPER else ""}

        def given(clip, name, text, language, consent=None):
            """Normalize a take for playback or storage. Verify consent and name when saving."""
            if consent is not None and consent != "yes":
                raise HTTPException(400, "Confirm the voice is yours, or that you may use it.")
            if name is not None and (not NAME.fullmatch(name) or name in SPEAKERS):
                raise HTTPException(400, "Choose another name: lowercase letters and digits, not a built-in voice.")
            if not 0 < len(text) <= 500 or language not in WHISPER:
                raise HTTPException(400, "Write what the voice says.")
            clip = samples(clip, speak.sample_rate)
            if not 3 <= len(clip) / speak.sample_rate <= 30:
                raise HTTPException(400, "Give 3 to 30 seconds of voice.")
            # The page sends the take at the level it was recorded, so the check hears any
            # distortion. A voice is kept with its loudest moment near full scale.
            clip = clip - clip.mean()
            if np.abs(clip).max() < 0.01:
                raise HTTPException(400, "Boubou heard no voice. Check the microphone or the clip, then try again.")
            return wav(clip * (0.9 / np.abs(clip).max()), speak.sample_rate)

        @app.post("/voices")
        async def save(audio: UploadFile, name: str = Form(), text: str = Form(), language: str = Form(),
                       consent: str = Form("")):
            name, text = name.strip().lower(), " ".join(text.split())
            recording = given(await audio.read(), name, text, language, consent)
            # The words last: a voice is listed once they are there.
            keep(Path(CLONES, f"{name}.wav"), recording)
            keep(Path(CLONES, f"{name}.json"), json.dumps({"text": text, "language": language}).encode())
            return {"name": name}

        @app.post("/takes")
        async def takes(audio: UploadFile, text: str = Form(), language: str = Form(), input: str = Form(),
                        seed: int = Form(0)):
            """A take of `input` in a voice the page has not saved yet, read from the recording as it
            would be saved. Each `seed` reads it a little differently."""
            text, line = " ".join(text.split()), " ".join(input.split())
            if not 0 < len(line) <= 300:
                raise HTTPException(400, "Type a sentence to hear.")
            recording = given(await audio.read(), None, text, language)
            with TemporaryDirectory(prefix="boubou-take-") as temp:
                path = Path(temp, "voice.wav")
                path.write_bytes(recording)
                # Off the event loop: the page stays answerable while a take is read.
                return await run_in_threadpool(read, (str(path), text, language), line, seed)

        @app.post("/voices/{name}/language")
        def relabel(name: str, request: dict):
            """Give a kept voice the language the person says it speaks, and its words heard in that
            language. Its reader follows the language."""
            clone, language = cloned(name), str(request.get("language", ""))
            if clone is None:
                raise HTTPException(404, "No voice has that name.")
            if language not in WHISPER:
                raise HTTPException(400, "Choose a language from the list.")
            audio, rate = soundfile.read(clone[0], dtype="float32", always_2d=True)
            text, _ = listen(resample_poly(audio.mean(axis=1), 16000, rate).astype(np.float32), language)
            if not text:
                raise HTTPException(400, "Boubou heard no words in it in that language.")
            keep(Path(CLONES, f"{name}.json"), json.dumps({"text": text, "language": language}).encode())
            return library()

        @app.delete("/voices/{name}")
        def delete(name: str):
            if not NAME.fullmatch(name):
                raise HTTPException(404)
            for suffix in (".json", ".wav"):
                Path(CLONES, f"{name}{suffix}").unlink(missing_ok=True)
            return Response(status_code=204)

        other = {}

        def boubou(*options, failure="Boubou could not do that."):
            """Run `boubou` on this page's cache and folder, and say why it failed, if it did."""
            done = subprocess.run([os.environ["BOUBOU_BIN"], "--cache-dir", str(cache.parent), "--voices-dir", CLONES,
                                   *options], capture_output=True, text=True)
            if done.returncode:
                said = [line for line in done.stderr.splitlines() if line.strip()] or [failure]
                raise HTTPException(503, said[-1].removeprefix("boubou: "))

        def reader(clone):
            """What reads `clone`: the Base weights, or VoxCPM2 or OmniVoice for a language Qwen3-TTS does
            not speak, fetched the first time such a voice speaks."""
            which = kind(clone)
            if which == "base":
                return speak
            if which not in other:
                profile, repo, wrap = READERS[which]
                (path,) = (path for name, path in snapshots(manifest, profile).items() if name.startswith(repo))
                # Boubou fetches what is missing and verifies every file before the first load: a fetch
                # cut short may have left only some of them.
                boubou("voices", "--prepare", profile, failure="Boubou could not get the voice model.")
                other[which] = wrap(mouth(str(cache / path)))
            return other[which]

        def read(clone, line, seed=None):
            """`line` read aloud in `clone`, as a WAV; with `seed`, the same each time."""
            import mlx.core as mx

            reading = reader(clone)
            with mlx:
                if seed is not None:
                    mx.random.seed(seed)
                parts = [np.array(part.audio).reshape(-1) for part in reading.generate(
                    text=line, ref_audio=clone[0], ref_text=clone[1], lang_code="auto")]
            return Response(wav(np.concatenate(parts), reading.sample_rate), media_type="audio/wav")

        @app.post("/speech")
        def speech(request: dict):
            clone = cloned(request.get("voice"))
            if clone is None or not str(request.get("input", "")).strip():
                raise HTTPException(404, "No voice has that name.")
            return read(clone, str(request["input"]))

        uvicorn.run(app, host=address.host, port=address.port, log_level="warning")


if __name__ == "__main__":
    {"clone": clone, "serve-clone": _serve_clone}[sys.argv[1]](*sys.argv[2:])
