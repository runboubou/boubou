"""Exercise direct Pocket stream ownership without loading model dependencies."""

import asyncio
import queue
import runpy
import struct
import sys
import threading
import unittest
from pathlib import Path
from queue import Queue
from types import SimpleNamespace
from unittest.mock import patch

import numpy as np

# Python does not add this folder with -I, as in CI.
sys.path.insert(0, str(Path(__file__).parent))
import pocket_speech

voice = SimpleNamespace(**runpy.run_path(str(Path(__file__).with_name("voice.py"))))


class Audio:
    ndim = 1

    def __init__(self, value=0.5):
        self.value = value

    def isfinite(self):
        return self

    def all(self):
        return self

    def item(self):
        return True

    def numel(self):
        return 1

    def __array__(self, dtype=None, copy=None):
        return np.array([self.value], dtype)

    def clamp(self, low, high):
        return Audio(max(low, min(high, self.value)))

    def __mul__(self, scale):
        return Audio(self.value * scale)

    def short(self):
        return self

    def cpu(self):
        return self

    def numpy(self):
        return self

    def astype(self, dtype, copy=False):
        assert dtype == "<i2" and not copy
        return self

    def tobytes(self):
        return struct.pack("<h", int(self.value))


class Model:
    def __init__(self):
        self.allow_producer = threading.Event()
        self.producer_started = threading.Event()
        self.producer_done = threading.Event()
        self.calls = []

    def _decode_audio_worker(self, latents, results):
        while True:
            item = latents.get()
            if item is None:
                results.put(None)
                return
            results.put(item)

    def _autoregressive_generation(self, latents, stop):
        self.producer_started.set()
        latents.put(Audio())
        self.allow_producer.wait()
        self.calls.append(stop.is_set())
        latents.put(None)
        self.producer_done.set()

    def _generate(self, *, latents_queue, stop):
        threading.Thread(target=self._autoregressive_generation, args=(latents_queue, stop), daemon=True).start()

    def generate_audio_stream(self, state, text, *, stop):
        if text == "error":
            raise ValueError("private error")
        latents, results = Queue(), Queue()
        decoder = threading.Thread(target=self._decode_audio_worker, args=(latents, results), daemon=True)
        decoder.start()
        self._generate(latents_queue=latents, stop=stop)
        while (item := results.get()) is not None:
            yield item
        decoder.join()


class PocketStream(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        self.sdk = SimpleNamespace(
            split_into_best_sentences=lambda tokenizer, text, limit: text.split(". "),
            prepare_text_prompt=lambda text: (text, 1))
        self.enterContext(patch.dict(sys.modules, {
            "pocket_tts": SimpleNamespace(), "pocket_tts.models": SimpleNamespace(tts_model=self.sdk)}))

    async def test_lines_reach_the_model_apart_and_stop_between_them(self):
        sdk, spoken = self.sdk, []

        class Lines(Model):
            def generate_audio_stream(self, state, text, *, stop):
                for piece in sdk.split_into_best_sentences(lambda text: [text], text, 9):
                    if stop.is_set():
                        break
                    spoken.append(piece)
                    yield from super().generate_audio_stream(state, piece, stop=stop)

        model = Lines()
        model.allow_producer.set()
        pcm, wait_for_idle = pocket_speech.pcm_source(model, None, voice)
        self.assertEqual(len([x async for x in pcm("one\ntwo。three four five", None)]), 4)
        self.assertEqual(spoken, ["one", "two", "three", "four five"])
        spoken.clear()
        model.allow_producer.clear()
        reading = pcm("one\ntwo", None)
        await anext(reading)
        await reading.aclose()
        model.allow_producer.set()
        self.assertTrue(await asyncio.to_thread(wait_for_idle))
        self.assertEqual(spoken, ["one"])

    async def test_only_an_english_voice_gets_digit_words(self):
        spoken = []

        class Reader(Model):
            def generate_audio_stream(self, state, text, *, stop):
                spoken.append(text)
                return super().generate_audio_stream(state, "text", stop=stop)

        model = Reader()
        model.allow_producer.set()
        pcm, _ = pocket_speech.pcm_source(model, None, voice)
        self.assertEqual(len([x async for x in pcm("Call 555-0142.", None)]), 1)
        self.assertEqual(spoken, ["Call five five five, zero one four two."])
        for language, said in (("french_24l", "Call 555-0142."), ("english", "Call five five five, zero one four two.")):
            model = Reader()
            model.allow_producer.set()
            speaker = SimpleNamespace(model=model, language=language)
            speaker.process = lambda item: speaker.model.generate_audio_stream(None, item.text)
            voice.finish_pocket_streams(speaker, threading.Event(), None)
            item = SimpleNamespace(text="Call 555-0142.", response_key=None)
            spoken.clear()
            self.assertEqual(len(list(speaker.process(item))), 1)
            self.assertEqual((spoken, item.text), ([said], "Call 555-0142."))

    async def test_a_reply_starts_without_its_quiet(self):
        ms = 24
        block, frame = 32 * ms, 80 * ms

        def line(quiet):
            speech = np.concatenate((np.full(quiet * ms, 0.0015), np.full(200 * ms, 0.5)))
            return (speech * np.linspace(0.9, 1, len(speech))).astype(np.float32)  # No two samples are the same.

        class Speaker(Model):
            language = "english"

            def generate_audio_stream(self, state, text, *, stop):
                self.drained = False
                for self.made in range(frame, len(self.line) + frame, frame):
                    yield self.line[self.made - frame:self.made]
                self.drained = True

            def process(self, item):
                return self.model.generate_audio_stream(None, item.text)

        speaker = Speaker()
        speaker.model = speaker
        voice.finish_pocket_streams(speaker, threading.Event(), None)

        def say(key, speech):
            speaker.line = speech
            return speaker.process(SimpleNamespace(text="Hello.", response_key=key))

        def check(key, speech, expected):
            np.testing.assert_array_equal(np.concatenate(list(say(key, speech))), expected)

        for quiet in (80, 81, 130, 160, 209, 210, 211, 240, 1200):  # The sound can start anywhere in a frame.
            whole = line(quiet)
            trimmed = np.concatenate((whole[:block], whole[max(block, (quiet - 50) * ms):]))
            check(quiet, whole, trimmed)
            check(quiet, whole, whole)  # In the same reply, it is the pause between two sentences.
            check(None, whole, trimmed)  # A reading without a key is a whole text.
        check(None, line(79), line(79))
        self.assertEqual(sum(map(len, say(None, np.full(5 * frame, 0.0015)))), block + frame)

        # The first block and the first sound go out as soon as Pocket has made them.
        blocks = say(None, line(410))
        self.assertEqual((len(next(blocks)), speaker.made), (block, frame))
        self.assertEqual((max(map(max, (next(blocks), next(blocks)))) > 0.4, speaker.made), (True, 6 * frame))

        # A reader that leaves, before the first sound or after it, still lets Pocket's stream run to its end.
        for heard in (1, 3, 4):
            blocks = say(None, line(410))
            for _ in range(heard):
                next(blocks)
            blocks.close()
            self.assertTrue(speaker.drained, heard)

    async def test_pcm_and_first_error(self):
        model = Model()
        model.allow_producer.set()
        pcm, wait_for_idle = pocket_speech.pcm_source(model, None, voice)
        self.assertEqual([x async for x in pcm("hello", None)], [struct.pack("<h", 16383)])
        with self.assertRaisesRegex(RuntimeError, "The reading failed"):
            await anext(pcm("error", None))
        self.assertEqual([x async for x in pcm("next", None)], [struct.pack("<h", 16383)])

    async def test_disconnect_holds_lease_until_worker_exits_and_next_stop_is_fresh(self):
        model = Model()
        pcm, wait_for_idle = pocket_speech.pcm_source(model, None, voice)
        reading = pcm("first", None)
        self.assertEqual(await anext(reading), struct.pack("<h", 16383))
        await reading.aclose()
        with self.assertRaises(voice.Unsettled):
            await anext(pcm("second", None))
        model.allow_producer.set()
        self.assertTrue(await asyncio.to_thread(model.producer_done.wait, 1))
        await asyncio.to_thread(wait_for_idle)
        result = [x async for x in pcm("second", None)]
        self.assertEqual(result, [struct.pack("<h", 16383)])
        self.assertEqual(model.calls, [True, False])

    async def test_cancel_before_first_audio_keeps_lease_until_cleanup(self):
        class Slow(Model):
            def _autoregressive_generation(self, latents, stop):
                self.producer_started.set()
                self.allow_producer.wait()
                self.calls.append(stop.is_set())
                latents.put(None)
                self.producer_done.set()

        model = Slow()
        pcm, wait_for_idle = pocket_speech.pcm_source(model, None, voice)
        task = asyncio.create_task(anext(pcm("first", None)))
        self.assertTrue(await asyncio.to_thread(model.producer_started.wait, 1))
        task.cancel()
        with self.assertRaises(asyncio.CancelledError):
            await task
        with self.assertRaises(voice.Unsettled):
            await anext(pcm("second", None))
        model.allow_producer.set()
        self.assertTrue(await asyncio.to_thread(model.producer_done.wait, 1))
        self.assertEqual(model.calls, [True])

    async def test_idle_timeout_is_stalled(self):
        class Slow(Model):
            def _autoregressive_generation(self, latents, stop):
                self.allow_producer.wait()
                latents.put(None)

        model = Slow()
        pcm, wait_for_idle = pocket_speech.pcm_source(model, None, voice)
        with patch.object(voice, "INFERENCE_IDLE", 0.02):
            with self.assertRaises(voice.Stalled):
                await anext(pcm("first", None))
        model.allow_producer.set()

    async def test_sequential_success_and_error_release_before_terminal_returns(self):
        for first in ("hello", "error"):
            with self.subTest(first=first):
                model = Model()
                model.allow_producer.set()
                published, unblock = threading.Event(), threading.Event()
                base = queue.Queue
                gate = threading.Lock()
                paused = False

                class PausedTerminalQueue(base):
                    def __init__(self, maxsize=0):
                        super().__init__(maxsize)
                        self.capture_terminal = maxsize == 8

                    def put(self, value, *args, **kwargs):
                        nonlocal paused
                        super().put(value, *args, **kwargs)
                        with gate:
                            pause = self.capture_terminal and not isinstance(value, bytes) and not paused
                            if pause:
                                paused = True
                        if pause:
                            published.set()
                            unblock.wait(5)

                try:
                    with patch.object(queue, "Queue", PausedTerminalQueue):
                        pcm, _ = pocket_speech.pcm_source(model, None, voice)
                        if first == "error":
                            with self.assertRaisesRegex(RuntimeError, "The reading failed"):
                                await anext(pcm(first, None))
                        else:
                            self.assertEqual([x async for x in pcm(first, None)], [struct.pack("<h", 16383)])
                        self.assertTrue(await asyncio.to_thread(published.wait, 1))
                        self.assertEqual([x async for x in pcm("next", None)], [struct.pack("<h", 16383)])
                finally:
                    unblock.set()

    async def test_idle_wait_returns_immediately_or_at_bounded_deadline(self):
        model = Model()
        pcm, wait_for_idle = pocket_speech.pcm_source(model, None, voice)
        with patch("time.sleep") as sleep:
            wait_for_idle()
            sleep.assert_not_called()
        reading = pcm("first", None)
        self.assertEqual(await anext(reading), struct.pack("<h", 16383))
        now = [0.0]
        sleeps = []

        def advance(duration):
            sleeps.append(duration)
            now[0] += duration

        with patch.object(voice, "IDLE_PATIENCE", 0.12), \
             patch("time.monotonic", side_effect=lambda: now[0]), \
             patch("time.sleep", side_effect=advance):
            self.assertFalse(wait_for_idle())
        self.assertAlmostEqual(now[0], 0.12)
        self.assertTrue(sleeps and all(0 < duration <= 0.05 for duration in sleeps))
        with self.assertRaises(voice.Unsettled):
            await anext(pcm("second", None))
        await reading.aclose()
        model.allow_producer.set()
        self.assertTrue(await asyncio.to_thread(wait_for_idle))

    async def test_thread_start_failure_releases_lease(self):
        model = Model()
        model.allow_producer.set()
        pcm, wait_for_idle = pocket_speech.pcm_source(model, None, voice)
        with patch.object(threading.Thread, "start", side_effect=RuntimeError("private")):
            with self.assertRaises(RuntimeError):
                await anext(pcm("first", None))
        self.assertEqual([x async for x in pcm("second", None)], [struct.pack("<h", 16383)])


if __name__ == "__main__":
    unittest.main()
