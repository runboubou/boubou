"""Check that speech keeps its pitch, length and treble from each voice to the client, and Kokoro's pauses.
The tests of the macOS and Linux runners both run this in its own process, because it changes the whole runner.
The voices are real handlers without their models."""

import base64
import runpy
import sys
from contextlib import nullcontext
from importlib import import_module
from queue import Queue
from threading import Event
from types import SimpleNamespace
from unittest.mock import MagicMock, patch

import numpy as np
from scipy import signal
from speech_to_speech.api.openai_realtime.service import RealtimeService
from speech_to_speech.api.openai_realtime.utils import StreamingPcm16Resampler
from speech_to_speech.pipeline.cancel_scope import CancelScope
from speech_to_speech.pipeline.events import AssistantOutputEvent
from speech_to_speech.pipeline.messages import AUDIO_RESPONSE_DONE, EndOfResponse, TTSInput

RATE = 24000
TONES = 1000, 9500


def tones(rate, seconds=2):
    time = np.arange(rate * seconds) / rate
    return sum(0.3 * np.sin(2 * np.pi * tone * time) for tone in TONES).astype(np.float32)


def level(samples, tone, rate):
    """The amplitude of a tone in the middle second of two."""
    middle = samples[rate // 2:rate // 2 + rate] / 32768
    return abs(2 * np.mean(middle * np.exp(-2j * np.pi * tone * np.arange(rate) / rate)))


def tensor(samples):
    """What the handlers use of a Torch tensor."""
    data = SimpleNamespace(numpy=lambda: samples, numel=lambda: samples.size, device=SimpleNamespace(type="cpu"))
    data.detach = data.cpu = lambda: data
    return data


class Speech(list):
    sample_rate = RATE


def voices(speech):
    """The handler module and class of each voice, the rate of its model, and what its handler needs."""
    chunks = np.split(speech, range(1000, len(speech), 1000))  # Not a whole number of blocks.
    common = dict(blocksize=512, cancel_scope=None, speculative_turns=None, _failed_responses=set())
    kokoro = dict(common, voice="a", _initial_voice="a", lang_code="a", _initial_lang_code="a", speed=1)
    chat = dict(common, chunk_size=512, device="cpu", params_infer_code=None)
    return (
        ("pocket_tts", "PocketTTSHandler", RATE, dict(
            common, sample_rate=16000, voice_state=None, max_tokens=50, phonemizer=None, model=SimpleNamespace(
                sample_rate=RATE, generate_audio_stream=lambda *args, **options: map(tensor, chunks)))),
        ("qwen3_tts", "Qwen3TTSHandler", RATE, dict(common, chunks=chunks)),
        ("phonon_tts", "PhononTTSHandler", RATE, dict(
            common, voice=None, voices=[], max_trailing_silence_ms=120,
            model=SimpleNamespace(stream=lambda *args, **options: nullcontext(Speech(chunks))))),
        ("supertonic_tts", "SupertonicTTSHandler", 44100, dict(
            common, lang="en", voice_style=None, speed=1, tts=SimpleNamespace(
                sample_rate=44100, synthesize=lambda **options: (tones(44100)[None], None)))),
        ("omnivoice", "OmniVoiceTTSHandler", RATE, dict(
            common, num_steps=1, speed=1, language="en", instruct=None, voice_clone_prompt=None,
            language_voice_clone_prompts={},
            model=SimpleNamespace(sampling_rate=RATE, generate=lambda **options: [speech]))),
        ("kokoro", "KokoroTTSHandler", RATE, dict(
            kokoro, backend="kokoro", pipeline=lambda *args, **options: [("", "", speech)])),
        ("kokoro", "KokoroTTSHandler", RATE, dict(
            kokoro, backend="mlx", _pipeline=lambda **options: [SimpleNamespace(audio=speech[None])])),
        ("kitten_tts", "KittenTTSHandler", RATE, dict(
            common, voice="a", _chunk_text=lambda text: [text], model=SimpleNamespace(
                preprocessor=str, voice_aliases={}, available_voices=["a"],
                _prepare_inputs=lambda *args: {"input_ids": np.zeros((1, 3))},
                generate_single_chunk=lambda **options: speech))),
        ("chatTTS", "ChatTTSHandler", RATE, dict(chat, stream=True, model=SimpleNamespace(
            infer=lambda *args, **options: [[chunk] for chunk in chunks]))),
        ("chatTTS", "ChatTTSHandler", RATE, dict(chat, stream=False, model=SimpleNamespace(
            infer=lambda *args, **options: [speech]))),
        ("facebookmms", "FacebookMMSTTSHandler", 16000, dict(
            common, chunk_size=512, language="en", _initial_language="en", model_name="", _initial_model_name=None,
            generate_audio=lambda text: tensor(tones(16000)),
            model=SimpleNamespace(config=SimpleNamespace(sampling_rate=16000)))),
        # Any voice that Boubou does not know.
        ("openai_compatible", "OpenAICompatibleTTSHandler", 16000, dict(common)),
    )


def build(name, kind, settings):
    module = import_module(f"speech_to_speech.TTS.{name}_handler")
    with patch.object(getattr(module, kind), "setup", lambda self: None):
        voice = getattr(module, kind)(Event(), Queue(), Queue())
    vars(voice).update(settings)
    if name == "qwen3_tts":
        voice.process = lambda item: voice._stream(((chunk, RATE, None) for chunk in voice.chunks), "test")
    elif name == "openai_compatible":
        speech = np.split((tones(16000) * 32768).astype("<i2"), range(512, 32000, 512))
        voice.process = lambda item: iter((AUDIO_RESPONSE_DONE,) if isinstance(item, EndOfResponse) else speech)
    return voice


def speak(voice, key="reply"):
    options = dict(response_key=key, cancel_generation=0)
    blocks = list(voice.process(TTSInput(text="Hello.", **options)))
    if voice.chunks is None:
        *tail, end = voice.process(EndOfResponse(**options))
        assert end == AUDIO_RESPONSE_DONE
        blocks += tail
    return np.concatenate(blocks)


def check_voices(speak_at_24k):
    from speech_to_speech import s2s_pipeline

    unit = SimpleNamespace(handlers=[])
    s2s_pipeline._build_pipeline_unit = lambda: unit
    # Each voice in two pipelines, as with --num_pipelines 2.
    cases = [(name, native, *(build(name, kind, {"chunks": None, **settings}) for _ in range(2)))
             for name, kind, native, settings in voices(tones(RATE))]
    # The pins' own 16 kHz, before any handler is changed.
    before = [len(speak(voice)) for _, _, voice, _ in cases]
    speak_at_24k()
    for (name, native, voice, second), count in zip(cases, before):
        for handler in (voice, second):
            unit.handlers = [SimpleNamespace(), handler]
            assert s2s_pipeline._build_pipeline_unit() is unit
        speech = speak(voice)
        if name != "chatTTS":  # 1.1.0 filled up every chunk of ChatTTS with silence.
            assert abs(len(speech) * 2 / 3 - count) <= 1, (name, len(speech), count)
        assert 0 <= len(speech) - 2 * RATE < 768, (name, len(speech))
        for tone in TONES if native > 2 * max(TONES) else TONES[:1]:
            assert abs(20 * np.log10(level(speech, tone, RATE) / 0.3)) < 1, (name, tone, level(speech, tone, RATE))
        assert np.array_equal(speak(voice, "next"), speech), name
        assert np.array_equal(speak(second), speech), name

    # The first sentence of a cancelled reply leaves nothing for the next reply.
    list(voice.process(TTSInput(text="Hello.", response_key="cancelled", cancel_generation=0)))
    assert np.array_equal(speak(voice, "after"), speech)

    # A runner that changed does not start.
    for name, _, voice, _ in cases[:-1]:
        module = sys.modules[type(voice).__module__]
        owner, target = {
            "pocket_tts": (voice, "sample_rate"), "qwen3_tts": (module, "PIPELINE_SR"),
            "kitten_tts": (module, "resample_poly"), "chatTTS": (module, "librosa"),
            "facebookmms": (module, "librosa"), "kokoro": (type(voice), f"_process_{voice.backend}")
            if name == "kokoro" else None,
        }.get(name) or (module, next(target for target in ("PIPELINE_SAMPLE_RATE", "padded_waveform_blocks")
                                     if hasattr(module, target)))
        unit.handlers = [voice]
        value = getattr(owner, target)
        if name == "kokoro":
            setattr(owner, target, lambda *args: None)
        else:
            delattr(owner, target)
        try:
            s2s_pipeline._build_pipeline_unit()
        except RuntimeError as error:
            assert "changed" in str(error), error
        else:
            raise AssertionError(f"{name}: a missing {target} went unnoticed")
        finally:
            setattr(owner, target, value)


def check_edges(voice_at_24k):
    """Only Kokoro on PyTorch gets shorter silence around a piece. MLX trims it in the pin."""
    def silence(ms):
        return np.full(RATE * ms // 1000, 0.0005, np.float32)  # Not zero, unlike what fills up the last block.

    word = np.concatenate((np.full(2400, 0.5, np.float32), np.full(1440, 0.0015, np.float32)))  # With a quiet end.
    long = np.concatenate((silence(300), word, silence(400)))
    short = np.concatenate((silence(90), word, silence(140)))
    for piece, shortened in ((long, np.concatenate((silence(100), word, silence(150)))),
                             (short, short), (silence(500), silence(500))):
        for name, kind, _, settings in voices(piece):
            if name not in ("kokoro", "kitten_tts"):
                continue
            backend = settings.get("backend")
            expected = shortened if backend == "kokoro" else piece
            if backend == "mlx" and (loud := np.flatnonzero(piece > 0.01)).size:
                expected = piece[loud[0] - 120:loud[-1] + 121]
            voice = build(name, kind, {"chunks": None, **settings})
            # The replacement in SciPy is global, and the last voice wins.
            voice_at_24k(voice)
            speech = speak(voice)
            count = len(expected)
            assert np.array_equal(speech[:count], (expected * 32768).astype("<i2")), (name, backend, len(speech), count)
            assert len(speech) - count < 768 and not speech[count:].any(), (name, backend, len(speech), count)


def check_pause(runner):
    """Two sentences of Kokoro are about 300 ms apart, in two pieces or on two lines of one."""
    quiet = np.full(RATE * 3 // 10, 0.0005, np.float32)
    piece = np.concatenate((quiet, np.full(2400, 0.5, np.float32), quiet))
    for name, kind, _, settings in voices(piece):
        if name != "kokoro":
            continue
        settings.update(
            pipeline=lambda text, **options: (("", "", piece) for _ in text.split("\n")),
            _pipeline=lambda text, **options: (SimpleNamespace(audio=piece[None]) for _ in text.split("\n")))
        voice = build(name, kind, settings)
        runner["_voice_at_24k"](voice)
        prompts, replies = Queue(), Queue()
        model = SimpleNamespace(queue_in=prompts, queue_out=replies, stop_event=Event(), process=None, _generate=None)
        runner["order_replies"](SimpleNamespace(
            handlers=[model, SimpleNamespace(queue_in=replies, queue_out=voice.queue_in), voice],
            text_prompt_queue=prompts, cancel_scope=CancelScope()))
        for texts in (("One.", "Two."), ("One.\nTwo.",)):
            speech = np.concatenate([block for text in texts for block in voice.process(
                TTSInput(text=text, response_key=str(texts), cancel_generation=0))])
            gaps = np.diff(np.flatnonzero(np.abs(speech / 32768) > 0.01))
            pauses = gaps[gaps > 1] * 1000 / RATE
            assert len(pauses) == 1 and 250 <= pauses[0] <= 350, (voice.backend, texts, pauses)


def check_realtime():
    """Send two seconds from the voice."""
    service = RealtimeService(text_prompt_queue=Queue(), should_listen=Event())
    session = service.register()
    state = service._state(session)
    speech = (tones(RATE) * 32768).astype("<i2")

    def update(audio_format):
        event = service.parse_client_event({"type": "session.update", "session": {
            "type": "realtime", "audio": {"output": {"format": audio_format}}}})
        assert service.handle_session_update(session, event) is None

    def reply(key, end=None, **options):
        events = []
        for block in np.split(speech[:end], range(768, len(speech[:end]), 768)):
            events += service.encode_audio_chunk(session, block.tobytes(), key)
        events += service.finish_response(session, response_key=key, **options)
        return np.frombuffer(b"".join(base64.b64decode(event.delta) for event in events
                                      if event.type == "response.output_audio.delta"), "<i2")

    convert = StreamingPcm16Resampler(RATE, 16000)
    at_16k = np.frombuffer(convert.push(speech.tobytes()) + convert.flush(), "<i2")
    assert len(at_16k) == 32000 and abs(20 * np.log10(level(at_16k, 1000, 16000) / 0.3)) < 1
    for number, (audio_format, expected) in enumerate(((None, at_16k), ({"type": "audio/pcm", "rate": RATE}, speech),
                                                       (None, at_16k))):
        update(audio_format)
        assert np.array_equal(reply(f"whole {number}"), expected), audio_format
        # A cancelled reply sends no rest, and leaves nothing for the next one.
        cut = reply(f"cut {number}", 5000, status="cancelled")
        assert np.array_equal(cut, expected[:len(cut)]) and len(cut) <= 5000
        assert np.array_equal(reply(f"next {number}"), expected), audio_format

    # An app can drop its rate during a reply.
    update({"type": "audio/pcm", "rate": RATE})
    service.encode_audio_chunk(session, speech[:768].tobytes(), "changed")
    update(None)
    assert np.array_equal(reply("changed"), at_16k)

    if hasattr(service.response, "record_audio_samples"):
        check_history(service, session, state, speech)


def check_history(service, session, state, speech):
    """speech-to-speech 358dbfe keeps in history what the user heard, and can send the rest again."""
    import asyncio

    from openai.types.realtime import ConversationItemTruncateEvent
    from speech_to_speech.api.openai_realtime import false_interruption
    from speech_to_speech.api.openai_realtime.transports import WebSocketTransport
    from speech_to_speech.LLM.chat import make_assistant_message

    now = 0.0
    transport = WebSocketTransport(SimpleNamespace(application_state=None), clock=lambda: now)
    text = "one two three four five six seven eight nine ten"

    def play(key):
        # Two seconds of speech for ten words of similar length.
        assert not transport.has_pending_audio()
        service.dispatch_pipeline_event(session, AssistantOutputEvent(text=text, response_key=key))
        asyncio.run(transport.send_audio_chunk(service, session, speech.tobytes(), key))
        item = state.pending_assistant_item_id
        message = make_assistant_message(text)
        message.id = item  # As the model's stage keeps the reply.
        state.runtime_config.chat.add_item(message)
        service.finish_response(session, response_key=key)
        return item

    def heard():
        return state.runtime_config.chat.buffer[-1].content[0].text

    for stop in ("client", "server"):
        item = play(stop)
        now += 1.0
        assert transport.has_pending_audio()
        unplayed = transport.discard_pending_audio()
        assert unplayed == 1000, unplayed
        if stop == "client":
            service.response.handle_conversation_item_truncate(session, ConversationItemTruncateEvent(
                type="conversation.item.truncate", item_id=item, content_index=0, audio_end_ms=1000))
        else:
            service.response.truncate_unplayed_audio(session, unplayed)
        assert heard() == "one two three four five", heard()

    # Playback goes on from a quiet gap at most 600 ms before the cut, here 400 to 500 ms before it.
    gap = np.full(2 * RATE, 8000, "<i2")
    gap[RATE // 2:RATE * 6 // 10] = 0
    start = false_interruption.resume_rewind_samples(gap.tobytes(), RATE)
    assert RATE // 2 <= start <= RATE * 6 // 10, start
    faded = np.frombuffer(false_interruption.apply_fade_in(gap[:RATE // 2].tobytes()), "<i2")
    assert faded[239] < 8000 and faded[240] == 8000
    kept = false_interruption.RetainedAudio("item")
    for _ in range(610):
        kept.append(bytes(2 * RATE))
    assert kept.end == 610 * RATE and len(kept.pcm) == 2 * 610 * RATE  # Ten minutes, with some slack.


if __name__ == "__main__":
    # Not every environment has the packages that these handlers import. They only need to convert rates here.
    sys.modules.update(ChatTTS=MagicMock(), librosa=SimpleNamespace(
        __spec__=MagicMock(), resample=lambda samples, orig_sr, target_sr: signal.resample_poly(
            samples, target_sr // 1000, orig_sr // 1000) if orig_sr != target_sr else samples))
    try:
        import torch  # noqa: F401
    except ImportError:
        torch = MagicMock(Tensor=type("Tensor", (), {}))
        sys.modules.update(torch=torch, transformers=MagicMock())
    runner = runpy.run_path(sys.argv[1])
    check_voices(runner["speak_at_24k"])
    check_edges(runner["_voice_at_24k"])
    check_pause(runner)
    check_realtime()
