"""Exercise the packaged runner's input queue, VAD and Realtime items without model weights."""

import asyncio
import base64
import runpy
import sys
from queue import Queue
from threading import Event
from types import SimpleNamespace
from unittest.mock import AsyncMock, patch

import numpy as np
import torch
from speech_to_speech.api.openai_realtime import websocket_router
from speech_to_speech.api.openai_realtime.service import RealtimeService
from speech_to_speech.LLM.chat import make_user_message
from speech_to_speech.pipeline.events import TranscriptionCompletedEvent
from speech_to_speech.pipeline.messages import PIPELINE_END
from speech_to_speech.pipeline.speculative_turns import SpeculativeTurnTracker
from speech_to_speech.VAD.vad_handler import VADHandler


class Detector:
    """Only Silero's probability is synthetic: nonzero PCM is speech."""

    def __call__(self, samples, rate):
        return samples.any().float()

    def reset_states(self):
        pass


async def check(soft_ended):
    listen, turns = Event(), SpeculativeTurnTracker()
    listen.set()
    service = RealtimeService(speculative_turns=turns, text_prompt_queue=Queue())
    session = service.register()
    chat = service._state(session).runtime_config.chat
    earlier = chat.add_item(make_user_message("Earlier in this conversation.")).id
    unit = SimpleNamespace(service=service, input_queue=Queue())
    transport, speech = AsyncMock(), Queue()
    with patch.object(torch.hub, "load", return_value=(Detector(), None)):
        vad = VADHandler(Event(), unit.input_queue, Queue(), setup_kwargs=dict(
            should_listen=listen, speculative_turns=turns, text_output_queue=speech,
            smart_turn=False, short_segment_merge_ms=7000))

    async def dispatch(event):
        await websocket_router._dispatch_client_event(unit, session, event, transport)

    async def append(value, samples):
        pcm = np.full(samples, value, dtype="<i2")
        await dispatch({"type": "input_audio_buffer.append", "audio": base64.b64encode(pcm).decode()})

    boundary = {"type": "boubou.input_audio_boundary"}
    await dispatch(boundary)  # Idle device: no empty turn.
    await append(100, 4 * 512)  # Too short to submit; must not stitch onto the next device.
    await dispatch(boundary)
    samples = 16 * 512 + 37  # Includes PCM still in the server's sub-chunk remainder.
    await append(1000, samples)
    if soft_ended:
        await append(0, 9600)  # Local speech gate has already closed; server could still reopen.
    await dispatch(boundary)
    await append(-2000, samples)
    await dispatch(boundary)
    transport.send_events.assert_not_awaited()  # No protocol errors.

    unit.input_queue.put(PIPELINE_END)
    vad.run()
    final = list(iter(vad.queue_out.get_nowait, PIPELINE_END))
    wire = []
    while not speech.empty():
        wire.extend(service.dispatch_pipeline_event(session, speech.get_nowait()))
    assert len(final) == 2, [(audio.turn_id, audio.turn_revision) for audio in final]
    for audio, value, words in zip(final, [1000, -2000], ["Old microphone.", "New microphone."]):
        np.testing.assert_array_equal(audio.audio[audio.audio != 0], np.full(samples, value / 32768))
        # STT finishes only after both routes were captured. Old work must not have gone stale.
        wire.extend(service.dispatch_pipeline_event(session, TranscriptionCompletedEvent(
            transcript=words, turn_id=audio.turn_id, turn_revision=audio.turn_revision)))

    committed = [event.item_id for event in wire if event.type == "input_audio_buffer.committed"]
    heard = [(event.item_id, event.transcript) for event in wire
            if event.type == "conversation.item.input_audio_transcription.completed"]
    assert len(committed) == len(set(committed)) == 2, committed
    assert heard == list(zip(committed, ["Old microphone.", "New microphone."])), heard
    assert {earlier, *committed} <= chat.item_ids(), chat.item_ids()


if __name__ == "__main__":
    runpy.run_path(sys.argv[1])["separate_input_routes"]()
    for soft_ended in (False, True):
        asyncio.run(check(soft_ended))
