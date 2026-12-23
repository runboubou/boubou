"""Compare the audio settings that a session reports with those its detector and resamplers use.
The tests of the macOS and Linux runners both call this."""

import base64
import json

from openai.types.realtime import SessionCreatedEvent, SessionUpdatedEvent

RATE = 24000
DEFAULTS = 0.6, 64, 500, True, True


def pcm(rate):
    return {"type": "audio/pcm", "rate": rate}


def detection(**settings):
    return {"input": {"turn_detection": {"type": "server_vad", **settings}}}


# Each update, then the detection it leads to and the input and output rates.
STEPS = (
    (detection(), DEFAULTS, None, None),
    (detection(threshold=0.3, silence_duration_ms=700, create_response=False), (0.3, 700, 500, False, True), None, None),
    # As the Link session asks. It compares the numbers in the receipt as JSON.
    (detection(interrupt_response=False, create_response=False, silence_duration_ms=30000),
     (0.3, 30000, 500, False, False), None, None),
    (detection(silence_duration_ms=None, prefix_padding_ms=900, interrupt_response=False),
     (0.3, 64, 900, False, False), None, None),
    ({"input": {"format": pcm(RATE)}, "output": {"format": pcm(RATE), "speed": 1}},
     (0.3, 64, 900, False, False), RATE, RATE),
    ({"input": {"format": {"type": "audio/pcm"}}, "output": {"format": {"type": "audio/pcm"}}},
     (0.3, 64, 900, False, False), RATE, RATE),
    ({"input": {"format": None}}, (0.3, 64, 900, False, False), None, RATE),
    ({"output": {"format": pcm(None)}}, (0.3, 64, 900, False, False), None, None),
    ({"input": {"turn_detection": None}}, None, None, None),
    ({"input": {"format": {"rate": RATE}}}, None, RATE, None),
    (detection(), DEFAULTS, RATE, None),
    ({"input": None}, DEFAULTS, None, None),
    ({"output": {"format": pcm(RATE)}, **detection(threshold=0, silence_duration_ms=0, prefix_padding_ms=0)},
     (0, 0, 0, True, True), None, RATE),
    (None, DEFAULTS, None, None),
)


def check(service, session, vad, update):
    """Run STEPS on a fresh session. `update` sends an `audio` object and returns the answer."""
    config = service._state(session).runtime_config

    def examine(event, expected, heard, spoken):
        wire = json.loads(json.dumps(event.model_dump()))
        (SessionCreatedEvent if event.type == "session.created" else SessionUpdatedEvent).model_validate(wire)
        audio = wire["session"]["audio"]
        assert (audio["input"]["format"], audio["output"]["format"]) == (pcm(heard), pcm(spoken)), audio
        assert (audio["output"]["speed"], audio["output"]["voice"]) == (1, None), audio

        # The rates in use: 48,000 samples in, and half a second of the pipeline's 16 kHz voice out.
        silence = base64.b64encode(bytes(2 * 48000)).decode()
        service._state(session).audio_remainder = b""
        chunks = service.handle_audio_append(session, type("Append", (), {"audio": silence}))
        assert abs(len(chunks) * 512 - 48000 * 16000 // (heard or 16000)) < 1024, (len(chunks), heard)
        events = service.encode_audio_chunk(session, bytes(2 * 8000))
        samples = sum(len(base64.b64decode(item.delta)) // 2 for item in events
                      if item.type == "response.output_audio.delta")
        assert abs(samples - (spoken or 16000) // 2) < 512, (samples, spoken)
        service.finish_response(session)

        if expected is None:
            assert audio["input"]["turn_detection"] is None, audio
            return audio
        reported = audio["input"]["turn_detection"]
        assert reported["type"] == "server_vad"
        assert tuple(reported[name] for name in (
            "threshold", "silence_duration_ms", "prefix_padding_ms", "create_response", "interrupt_response"
        )) == expected, (reported, expected)
        assert type(reported["silence_duration_ms"]) is type(reported["prefix_padding_ms"]) is int, reported
        vad._apply_runtime_turn_detection(config)  # As the detector does with the next audio.
        assert (vad.iterator.threshold, vad.iterator.min_silence_samples, vad._boubou_padding,
                config.create_response_enabled, config.interrupt_response_enabled) == (
            expected[0], 16 * expected[1], 16 * expected[2], *expected[3:]), expected
        return audio

    stored = config.session.model_dump()
    examine(service.build_session_created(session), DEFAULTS, None, None)
    assert config.session.model_dump() == stored  # A receipt must not make a default look chosen.
    for change, *expected in STEPS:
        audio = examine(update(change), *expected)
        assert examine(update(audio), *expected) == audio, change  # Sending a receipt back changes nothing.
