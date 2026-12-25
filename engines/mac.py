"""Run the pinned HF conversation on a Mac, with the models any pipeline options name, and the page
that clones a voice."""

import importlib.util
import json
import os
import re
import signal
import sys
import types
from contextlib import contextmanager
from pathlib import Path

HERE = Path(__file__).resolve().parent
# voice.py is the conversation both hosts share.
_spec = importlib.util.spec_from_file_location("voice", HERE / "voice.py")
voice = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(voice)

# Boubou opens the Hub only for pipeline options, which may name any model. The Hub client keeps
# those in the person's own cache, found before voice.run() moves XDG_CACHE_HOME into temporary storage.
HOME = os.environ.get("HF_HOME") or os.path.join(os.environ.get("XDG_CACHE_HOME") or Path.home() / ".cache", "huggingface")
HUB = {"HF_HOME": HOME, "HF_HUB_CACHE": os.environ.get("HF_HUB_CACHE") or os.path.join(HOME, "hub"),
       "HF_HUB_OFFLINE": "0"} if os.environ.get("HF_HUB_OFFLINE") == "0" else {}
pinned = voice.arguments
one_voice = voice.read_aloud

# Voices cloned on this Mac: <name>.wav, a recording, and <name>.json, what it says and its language.
# Boubou names the folder once it has verified the weights that read them: the Qwen3-TTS Base weights
# of the profile BOUBOU_CLONER for a language Qwen3-TTS speaks, VoxCPM2's of BOUBOU_VOXCPM for twenty
# more, and OmniVoice's of BOUBOU_OMNIVOICE for the rest Whisper hears, once the person accepted its
# noncommercial terms. BOUBOU_VOICE names a cloned voice that speaks first. The clone page may choose
# another folder. Boubou clears all of these for `serve`, which never opens the voice library. For a
# voice that `serve --share-voice` names, it sets only what reads that voice, and voice.shared holds it.
CLONES, CLONER, VOXCPM, OMNIVOICE, OWN = (os.environ.get(name) for name in (
    "BOUBOU_VOICES", "BOUBOU_CLONER", "BOUBOU_VOXCPM", "BOUBOU_OMNIVOICE", "BOUBOU_VOICE"))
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
# Weights by kind, "base", "custom_voice", "voxcpm" or "omnivoice": a path until a reading first needs
# them.
weights = {}
# Without the voice's name, as a log may keep it.
LOST = "Cannot read the chosen voice from your voice library. Check it with `boubou voices`, then try again."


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

    # The Qwen3-TTS handler tells the kinds of weights apart by their config, and clones with Base.
    config = types.SimpleNamespace(tts_model_type="base")
    # `generate` drops the handler's limit, and `token_count` is not in Qwen3-TTS's tokens.
    ignores_max_tokens = True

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
    """Which weights read `clone`, a voice from `cloned`, or Qwen3-TTS's own speakers for None."""
    if not clone:
        return "custom_voice"
    return "base" if clone[2] in LANGUAGES else "voxcpm" if clone[2] in OTHERS else "omnivoice"


def own_voice():
    """The voice BOUBOU_VOICE names, or None if the library or the weights Boubou verified lack it."""
    clone = cloned(OWN)
    return clone if clone and kind(clone) in weights else None


def snapshots(manifest, profile):
    """The pinned Hub snapshots that `profile` lists, by repository."""
    found = {}
    for entry in json.loads(Path(manifest).read_text()):
        parts = Path(entry["path"]).parts
        if profile in entry.get("profiles", ()) and parts[0] == "hub" and len(parts) > 4:
            found[parts[1].split("--")[-1]] = Path(*parts[:4])
    return found


def local_kokoro_voices(model):
    """Find each Kokoro voice upstream names among the verified files in `model`, not on the Hub.

    Upstream names the voice --voice chooses, and the voice it switches to for a reply in another
    language. MLX Audio would look for either in a Hub repository that Boubou does not download.
    """
    import mlx.core as mx
    from mlx_audio.tts.models.kokoro.pipeline import KokoroPipeline

    load = KokoroPipeline.load_single_voice

    def local(self, voice):
        path = model / "voices" / f"{voice}.safetensors"
        pack = load(self, str(path) if path.is_file() else voice)
        # Upstream preloads voices on one thread and speaks on another, where MLX cannot finish a lazy load.
        mx.eval(pack)
        return pack

    KokoroPipeline.load_single_voice = local


def read_japanese():
    """Let misaki 0.9.4 read Japanese for Kokoro without pyopenjtalk.

    misaki.ja imports pyopenjtalk for a reading Kokoro never asks for: Kokoro's reads with fugashi
    and unidic-lite. pyopenjtalk publishes no wheel, and the fork that does needs a 77 MB dictionary.
    """
    sys.modules.setdefault("pyopenjtalk", types.ModuleType("pyopenjtalk"))


def keep_marks():
    """Keep the vowel signs of Hindi, and every other combining mark, in the replies a voice speaks.

    Upstream drops what its pattern calls unspeakable, one character at a time, keeping `\\w`. Python's
    `\\w` has no combining marks, so "फ्रांस की राजधानी" reached Kokoro as "फरस क रजधन".
    """
    import unicodedata

    from speech_to_speech.LLM import utils

    unspeakable = utils.SPEECHABLE_PATTERN
    if not isinstance(unspeakable, re.Pattern):
        return

    class Speakable:
        def sub(self, replacement, text):
            return unspeakable.sub(
                lambda match: match[0] if unicodedata.category(match[0]).startswith("M") else replacement, text)

    utils.SPEECHABLE_PATTERN = Speakable()


def arguments(model_id, cache, manifest, work):
    keep_marks()
    options = pinned(model_id, cache, manifest, work)
    if "--kokoro_model_name" in options:
        local_kokoro_voices(Path(options[options.index("--kokoro_model_name") + 1]))
        read_japanese()
    os.environ.update(HUB)
    if CLONER or VOXCPM or OMNIVOICE:
        at = options.index("--qwen3_tts_model_name") + 1
        weights["custom_voice"] = options[at]
        for profile, model, name in ((CLONER, "Qwen3-TTS", "base"),
                                     *((profile, repo, name) for name, (profile, repo, _) in READERS.items())):
            if profile:
                (path,) = (path for repo, path in snapshots(manifest, profile).items() if repo.startswith(model))
                weights[name] = str(Path(cache).resolve() / path)
    if OWN:
        if not (own := own_voice()):
            sys.exit(LOST)
        # A cloned voice Qwen3-TTS reads that speaks first starts with the Base weights, as upstream
        # clones. Any other starts with the entry's own, and its sentences go to VoxCPM2 or OmniVoice.
        if kind(own) == "base":
            options[at] = weights["base"]
            options += ["--qwen3_tts_ref_audio", own[0], "--qwen3_tts_ref_text", own[1]]
    return options


def forget_shared(shared, base):
    """Leave nothing of the shared voice behind in the Base weights `base`, a path until they are loaded."""
    cleared = False
    try:
        if not isinstance(base, str):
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
        # The voice stays kept. A Realtime runner tries again at the next end of a reading or reply.
        pass
    shared.close(cleared)


def configure_server(*, whisper_model=None):
    """Apply the reading's chosen speaker or restore the startup voice for a conversation."""
    from mlx_audio.tts.utils import load_model
    from speech_to_speech.api.openai_realtime import server
    from speech_to_speech.pipeline.events import ResponseFailedEvent
    from speech_to_speech.pipeline.messages import EndOfResponse

    one_voice(whisper_model=whisper_model)
    create_app = server.create_app

    def with_voices(pool, **options):
        app = create_app(pool=pool, **options)
        # Qwen3-TTS, the one voice with speakers to choose from.
        reader = next((handler for handler in pool[0].handlers if hasattr(handler, "_initial_speaker")), None)
        if reader is None:
            return app
        speaker = OWN or reader._initial_speaker
        own, process = (speaker, reader.language), reader.process
        start = reader.model, reader.ref_audio, reader.ref_text
        # A named speaker reads a text in the text's language, as the Whisper entries speak, unless
        # --language named one other than English: Qwen3-TTS's own guess garbles German, for one.
        reading = "auto" if str(reader.language).lower() in ("english", "auto") else reader.language
        weights[reader._model_type()] = reader.model

        shared = voice.shared

        def use(clone):
            if CLONER or VOXCPM or OMNIVOICE:
                which = kind(clone)
                if isinstance(weights[which], str):
                    model = load_model(weights[which])
                    weights[which] = READERS[which][2](model) if which in READERS else model
                reader.model = weights[which]
            reader.ref_audio, reader.ref_text = clone[:2] if clone else (None, reader.ref_text)
            if clone:
                # The recording is kept as Qwen3-TTS hears it. Read it afresh, as it may be recorded again.
                reader._mlx_ref_audio_cache[clone[0]] = clone[0]

        def lost(sentence):
            # No other voice may speak for it.
            return iter([ResponseFailedEvent(message=LOST, response_key=sentence.response_key,
                                             cancel_generation=sentence.cancel_generation)])

        def forget():
            """Leave nothing of the shared voice behind, however its reading ended."""
            reader.model, reader.ref_audio, reader.ref_text = start
            reader.speaker, reader.language = own
            reader._mlx_ref_audio_cache.pop(str(shared.copy), None)
            forget_shared(shared, weights.get("base", ""))

        def named(sentence):
            if isinstance(sentence, EndOfResponse):
                # Before the end reaches the client, and before the gateway hears that the voice is idle.
                if shared and shared.kept:
                    forget()
                return process(sentence)
            # A streamed response outlives its endpoint. The speaker on each sentence
            # is already the engine name from the public inventory.
            asked = getattr(sentence, "speaker", None)
            if shared and asked == shared.id:
                try:
                    use(shared.open())
                    reader.speaker, reader.language = own[0], shared.language
                except Exception:
                    return lost(sentence)
                return process(sentence)
            # Upstream keeps a speaker until a conversation ends, and a reading is none.
            if asked:
                reader.speaker, reader.language = asked, reading
                clone = None
            else:
                reader.speaker, reader.language = own
                if not OWN:
                    # Pipeline options may name another model or recording. Those speak, not the stock voice.
                    reader.model, reader.ref_audio, reader.ref_text = start
                    return process(sentence)
                clone = own_voice()
                if not clone:
                    # Removed since the start.
                    return lost(sentence)
            use(clone)
            return process(sentence)

        reader.process = named
        return app

    server.create_app = with_voices


# run() builds the pipeline from voice.py's module-level names.
voice.arguments, voice.read_aloud = arguments, configure_server
run = voice.run


def load_clone_whisper(cache, found, work, *, load_model=None):
    if load_model is None:
        from mlx_audio.stt.generate import load_model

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


def _serve_transcription(cache, *paths):
    """Serve only the caller's already-verified Whisper files on the inherited socket."""
    import stat
    from tempfile import TemporaryDirectory

    listener, key = voice.private_channel()
    with listener, clean_on_term(), TemporaryDirectory(prefix="boubou-transcription-") as work:
        root = Path(cache).resolve(strict=True)
        groups = {
            "models--mlx-community--whisper-large-v3-turbo": 2,
            "models--openai--whisper-large-v3": 8,
        }
        seen, names, revisions = set(), set(), {}
        sources = []
        if len(paths) != 10:
            raise ValueError("Expected ten Whisper files")
        for raw in paths:
            parts = raw.split("/")
            if (len(parts) != 5 or any(part in ("", ".", "..") for part in parts)
                    or parts[0] != "hub" or parts[1] not in groups or parts[2] != "snapshots"
                    or not re.fullmatch(r"[0-9a-f]{40}", parts[3])
                    or raw in seen or parts[4] in names
                    or parts[1] in revisions and revisions[parts[1]] != parts[3]):
                raise ValueError("Invalid Whisper file path")
            seen.add(raw)
            names.add(parts[4])
            revisions[parts[1]] = parts[3]
            groups[parts[1]] -= 1
            source = root
            for index, part in enumerate(parts):
                source /= part
                mode = source.lstat().st_mode
                if not (stat.S_ISREG(mode) if index == len(parts) - 1 else stat.S_ISDIR(mode)):
                    raise ValueError("Whisper path is not a regular cache file")
            sources.append(source)
        if any(groups.values()):
            raise ValueError("Incomplete Whisper file groups")

        os.environ.update(HF_HUB_OFFLINE="1", HF_HUB_DISABLE_TELEMETRY="1", XDG_CACHE_HOME=f"{work}/cache")
        whisper = Path(work, "whisper")
        whisper.mkdir()
        for source in sources:
            (whisper / source.name).symlink_to(source)

        def recognize(samples, left, **hint):
            # One call takes the whole recording, so it cannot stop once the client has left.
            heard = model.generate(samples, verbose=False, **hint)
            return heard.text, getattr(heard, "language", None)

        with voice.exit_on_term(work):
            from mlx_audio.stt.generate import load_model
            import uvicorn

            model = load_model(str(whisper))
            app = voice._private_transcription_app(key, recognize, voice.language_codes())
        uvicorn.Server(uvicorn.Config(app, log_level="warning")).run(sockets=[listener])


def _serve_speech(cache, weights, alba, tokenizer):
    """Serve the caller's verified Pocket files on the inherited socket."""
    from tempfile import TemporaryDirectory

    listener, key = voice.private_channel()
    with listener, clean_on_term(), TemporaryDirectory(prefix="boubou-speech-") as work:
        os.environ.update(HF_HUB_OFFLINE="1", HF_HUB_DISABLE_TELEMETRY="1", XDG_CACHE_HOME=f"{work}/cache")
        with voice.exit_on_term(work):
            pocket = voice.local_module("pocket_speech")
            model, state = pocket.load(cache, (weights, alba, tokenizer))
            import uvicorn

            app = pocket.private_app(key, model, state, voice)
        uvicorn.Server(uvicorn.Config(app, log_level="warning")).run(sockets=[listener])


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
    from mlx_audio.stt.generate import load_model as ears
    from mlx_audio.tts.utils import load_model as mouth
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
        os.environ.update(HF_HUB_OFFLINE="1", HF_HUB_DISABLE_TELEMETRY="1", XDG_CACHE_HOME=f"{work}/cache")
        hear = load_clone_whisper(cache, found, work, load_model=ears)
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
            known = language if language in WHISPER else ""
            # OmniVoice reads a voice in this language: the page asks for its noncommercial terms.
            noncommercial = bool(known) and kind((None, None, known)) == "omnivoice"
            return {**found, "text": text, "language": known, "noncommercial": noncommercial}

        def given(clip, name, text, language, consent=None, noncommercial=""):
            """A voice as the page gives it: its recording at the level it is kept, at the rate the Base
            weights read, after OmniVoice's terms when they read its language. `consent` and `name`
            are checked when the voice is saved."""
            if kind((None, None, language)) == "omnivoice" and not library()["noncommercial_accepted"]:
                if noncommercial != "yes":
                    raise HTTPException(400, "Tick the box to accept OmniVoice's noncommercial terms.")
                accept()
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
                       consent: str = Form(""), noncommercial: str = Form("")):
            name, text = name.strip().lower(), " ".join(text.split())
            recording = given(await audio.read(), name, text, language, consent, noncommercial)
            # The words last: a voice is listed once they are there.
            keep(Path(CLONES, f"{name}.wav"), recording)
            keep(Path(CLONES, f"{name}.json"), json.dumps({"text": text, "language": language}).encode())
            return {"name": name}

        @app.post("/takes")
        async def takes(audio: UploadFile, text: str = Form(), language: str = Form(), input: str = Form(),
                        seed: int = Form(0), noncommercial: str = Form("")):
            """A take of `input` in a voice the page has not saved yet, read from the recording as it
            would be saved. Each `seed` reads it a little differently."""
            text, line = " ".join(text.split()), " ".join(input.split())
            if not 0 < len(line) <= 300:
                raise HTTPException(400, "Type a sentence to hear.")
            recording = given(await audio.read(), None, text, language, noncommercial=noncommercial)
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
            if kind((None, None, language)) == "omnivoice" and not library()["noncommercial_accepted"]:
                raise HTTPException(403, "This language is read by OmniVoice, which allows noncommercial use only. "
                                         "Accept its terms on this page first.")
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

        def accept():
            # Only after the person ticked the box that shows OmniVoice's terms.
            boubou("voices", "--accept-noncommercial", "--yes")

        def reader(clone):
            """What reads `clone`: the Base weights, or VoxCPM2 or OmniVoice for a language Qwen3-TTS does
            not speak, fetched the first time such a voice speaks. OmniVoice's voices wait for its terms."""
            which = kind(clone)
            if which == "base":
                return speak
            if which == "omnivoice" and not library()["noncommercial_accepted"]:
                raise HTTPException(403, "This voice is read by OmniVoice, which allows noncommercial use only. "
                                         "Accept its terms on this page first.")
            if which not in other:
                profile, repo, wrap = READERS[which]
                (path,) = (path for name, path in snapshots(manifest, profile).items() if name.startswith(repo))
                # Boubou fetches what is missing and verifies every file before the first load: a fetch
                # cut short may have left only some of them.
                boubou("voices", "--prepare", profile, failure="Boubou could not get the voice model.")
                other[which] = wrap(mouth(str(cache / path)))
            return other[which]

        @app.post("/noncommercial")
        def take_terms():
            accept()
            return library()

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
    # Boubou owns the microphone and speakers; the pipeline serves the Realtime API on loopback.
    if sys.argv[1] == "clone":
        clone(*sys.argv[2:])
    elif sys.argv[1] == "serve-transcription":
        _serve_transcription(*sys.argv[2:])
    elif sys.argv[1] == "serve-speech":
        _serve_speech(*sys.argv[2:])
    elif sys.argv[1] == "serve-clone":
        _serve_clone(*sys.argv[2:])
    else:
        run("serve", *sys.argv[1:])
