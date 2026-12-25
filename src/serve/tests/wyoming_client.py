"""Talks to a Boubou Wyoming port with the published client. `wyoming.rs` runs it in front of a runner
that answers every text with its own request as audio, and every recording with its digest.
Usage: wyoming_client.py PORT"""

import asyncio
import hashlib
import io
import json
import sys
import wave

from wyoming.asr import Transcribe, Transcript
from wyoming.audio import AudioChunk, AudioStart, AudioStop
from wyoming.client import AsyncTcpClient
from wyoming.error import Error
from wyoming.info import Describe, Info, SelectProgram
from wyoming.ping import Ping, Pong
from wyoming.tts import Synthesize, SynthesizeChunk, SynthesizeStart, SynthesizeStop, SynthesizeVoice

PORT = int(sys.argv[1])


def connect():
    return AsyncTcpClient("127.0.0.1", PORT)


async def spoken(client):
    """The request that the runner got, from the audio it answered with."""
    start = AudioStart.from_event(await client.read_event())
    assert (start.rate, start.width, start.channels) == (24000, 2, 1), start
    audio = b""
    while not AudioStop.is_type((event := await client.read_event()).type):
        chunk = AudioChunk.from_event(event)
        assert (chunk.rate, chunk.width, chunk.channels) == (24000, 2, 1), chunk
        assert len(chunk.audio) % 2 == 0
        audio += chunk.audio
    return json.loads(audio)


async def lists():
    async with connect() as client:
        await client.write_event(Describe().event())
        info = Info.from_event(await client.read_event())
        [asr], [tts] = info.asr, info.tts
        assert asr.installed and asr.requires_external_vad and tts.installed
        assert not tts.supports_synthesize_streaming
        [model] = asr.models
        assert model.installed and model.name == "parakeet-tdt-0.6b-v3", model
        assert len(model.languages) == 25 and {"en", "mt"} <= set(model.languages), model
        voices = [(v.name, v.description, v.languages, v.installed) for v in tts.voices]
        assert voices == [("aiden", "Aiden", ["en"], True), ("vivian", "Vivian", ["zh"], True)], voices
        # The same connection takes the next request.
        await client.write_event(Ping(text="here").event())
        assert Pong.from_event(await client.read_event()).text == "here"


async def speaks():
    text = "Is the café open? [/red] \u4f60\u597d"
    async with connect() as client:
        await client.write_event(SelectProgram(name="boubou").event())
        for voice, name in [
            (None, None),
            (SynthesizeVoice(name="vivian"), "vivian"),
            (SynthesizeVoice(name="Nobody"), "Nobody"),
            (SynthesizeVoice(language="zh"), "vivian"),
            (SynthesizeVoice(language="en"), "aiden"),
        ]:
            expected = {"input": text, "response_format": "pcm"}
            if name:
                expected |= {"voice": name, "strict_voice": True}
            for form in [None, "text"]:
                await client.write_event(Synthesize(text=text, voice=voice, text_format=form).event())
                assert await spoken(client) == expected
        # A client that streams its text also sends it whole. It is read once.
        for event in [SynthesizeStart(), SynthesizeChunk(text="One."), SynthesizeChunk(text=" Two."),
                      Synthesize(text="One. Two."), SynthesizeStop(), Ping(text="after")]:
            await client.write_event(event.event())
        assert (await spoken(client))["input"] == "One. Two."
        assert Pong.from_event(await client.read_event()).text == "after"


async def hears():
    async with connect() as client:
        for rate, width, channels, named in [
            (16000, 2, 1, True),
            (16000, 2, 1, False),
            (8000, 1, 1, True),
            (48000, 3, 2, True),
            (192000, 4, 8, True),
        ]:
            audio = bytes(i * 7 % 251 for i in range(width * channels * 9000))
            with io.BytesIO() as file:
                with wave.open(file, "wb") as out:
                    out.setnchannels(channels)
                    out.setsampwidth(width)
                    out.setframerate(rate)
                    out.writeframes(audio)
                expected = hashlib.sha256(file.getvalue()).hexdigest()
            # As Home Assistant sends it, and as a client that only sends the audio does.
            if named:
                await client.write_event(Transcribe(language="en").event())
                await client.write_event(AudioStart(rate=rate, width=width, channels=channels).event())
            for at in range(0, len(audio), 4096):
                part = audio[at:at + 4096]
                await client.write_event(
                    AudioChunk(rate=rate, width=width, channels=channels, audio=part).event())
            await client.write_event(AudioStop().event())
            transcript = Transcript.from_event(await client.read_event())
            assert transcript.text == expected, (rate, width, channels, transcript)


async def refuses():
    chunk = AudioChunk(rate=16000, width=2, channels=1, audio=b"\0\0")
    for events, code, named in [
        ([Synthesize(text="<speak/>", text_format="ssml")], "unsupported_parameter", "text_format"),
        ([Synthesize(text="Hi", voice=SynthesizeVoice(name="aiden", speaker="b"))],
         "unsupported_parameter", "voice.speaker"),
        ([Synthesize(text="Hi", voice=SynthesizeVoice(language="fr"))], "voice_not_found", "voice.language"),
        ([SelectProgram(name="piper")], "program_not_found", "boubou"),
        ([Transcribe(language="ko")], "unsupported_parameter", "language"),
        ([Transcribe(name="whisper")], "model_not_found", "model"),
        ([Transcribe(transcript_names=["Ada"])], "unsupported_parameter", "transcript_names"),
        ([Transcribe(transcript_terms=["hall"])], "unsupported_parameter", "transcript_terms"),
        ([AudioStart(rate=200000, width=2, channels=1)], "invalid_audio", "`rate`"),
        ([AudioStart(rate=16000, width=5, channels=1)], "invalid_audio", "`width`"),
        ([AudioStart(rate=16000, width=2, channels=9)], "invalid_audio", "`channels`"),
        ([AudioStart(rate=8000, width=2, channels=1), chunk], "invalid_audio", "audio-start"),
        ([AudioChunk(rate=16000, width=2, channels=1, audio=b"\0"), AudioStop()], "invalid_audio", "sample"),
        ([AudioStop()], "empty_audio", "audio-stop"),
        ([Transcribe(), AudioStop()], "empty_audio", "audio-stop"),
        ([Synthesize(text="fail")], "inference_failed", "Check the model."),
    ]:
        async with connect() as client:
            for event in events:
                await client.write_event(event.event())
            error = Error.from_event(await client.read_event())
            assert error.code == code and named in error.text, (events, error)
            assert await client.read_event() is None, events


async def main():
    for check in [lists, speaks, hears, refuses]:
        await asyncio.wait_for(check(), 30)
        print(check.__name__, "ok")


asyncio.run(main())
