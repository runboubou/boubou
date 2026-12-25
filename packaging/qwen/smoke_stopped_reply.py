#!/usr/bin/env python3
"""Stop spoken replies of the installed `boubou serve` over the public Realtime API, as an app with a player does.

The user stops a count while it plays, and the app reports how much was heard. Then the assistant says which number
came last. A second request is stopped before any sound, and the next question still gets its answer.

It fails on an error, a missing answer, a refused position or a reply that was over before it was stopped. A model is
not exact, so the number that was heard and the one in the answer are only printed. Boubou sends no error for a
position that it ignores: there the answer is far beyond what was heard.
"""

import argparse
import base64
import io
import json
import os
import re
import sys
import time
import wave
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import smoke_transcription_api as api

DEADLINE = 600  # Seconds for everything until the service is told to stop. A usual run takes less than one minute.
SILENCE = 60  # The longest wait for the next event.
STOP_AFTER = 6  # Seconds of the count that are heard.
RATE = 24000
SECOND = 2 * RATE  # Bytes of 16-bit mono.
POSITION = "position"
ONES = "one two three four five six seven eight nine".split()
TEENS = "ten eleven twelve thirteen fourteen fifteen sixteen seventeen eighteen nineteen".split()
TENS = "twenty thirty forty fifty sixty seventy eighty ninety".split()
VALUES = {word: n for n, word in enumerate(ONES + TEENS, 1)} | {word: 10 * n for n, word in enumerate(TENS, 2)}
NUMBER = re.compile(rf"\b(?:\d+|(?:{'|'.join(TENS)})(?:[\s-]+(?:{'|'.join(ONES)}))?|{'|'.join(TEENS + ONES)})\b")
require, SmokeError = api.require, api.SmokeError


def last_number(text):
    found = NUMBER.findall(text.lower())
    if not found:
        return None
    return int(found[-1]) if found[-1].isdigit() else sum(VALUES[word] for word in re.split(r"[\s-]+", found[-1]))


class Reply:
    """One reply and its player, which starts at the first sound and waits when sound is late."""

    def __init__(self):
        self.pcm, self.items, self.text, self.status, self.empty_at = b"", {}, "", None, 0

    def add(self, item, pcm):
        self.empty_at = max(time.monotonic(), self.empty_at) + len(pcm) / SECOND
        self.items[item] = self.items.get(item, 0) + len(pcm)
        self.pcm += pcm

    def played(self):
        left = max(0, self.empty_at - time.monotonic())
        return max(0, len(self.pcm) - round(left * RATE) * 2)


class Talk:
    def __init__(self, ws, deadline):
        self.ws, self.deadline = ws, deadline

    def send(self, kind, **fields):
        self.ws.send(json.dumps({"type": kind, **fields}))

    def next(self, wanted, until=None):
        """The next event, or None when it is `until`."""
        now = time.monotonic()
        limit = min(now + SILENCE, self.deadline)
        try:
            event = json.loads(self.ws.recv(timeout=max(0, min(limit, until or limit) - now)))
        except TimeoutError:
            if until is not None and until < limit:
                return None
            raise SmokeError(f"no {wanted} in time") from None
        if event["type"] == "error":
            refused = event["error"].get("event_id") == POSITION
            raise SmokeError(f"{'the position was refused' if refused else 'an error came'} instead of {wanted}: "
                             f"{event['error']}")
        return event

    def until(self, kind):
        while (event := self.next(kind))["type"] != kind:
            pass
        return event

    def ask(self, text):
        self.send("conversation.item.create", item={
            "type": "message", "role": "user", "content": [{"type": "input_text", "text": text}]})
        self.until("conversation.item.created")
        self.send("response.create")
        self.until("response.created")
        return Reply()

    def take(self, reply, until=None):
        event = self.next("end of the reply", until)
        if event is None:
            return
        if event["type"] == "response.output_audio.delta":
            reply.add(event["item_id"], base64.b64decode(event["delta"], validate=True))
        elif event["type"] == "response.output_audio_transcript.delta":
            reply.text += event["delta"]
        elif event["type"] == "response.done":
            reply.status = event["response"]["status"]

    def answer(self, text):
        """The words of a reply that is spoken to its end."""
        reply = self.ask(text)
        while reply.status is None:
            self.take(reply)
        require(reply.status == "completed" and reply.text.strip() and any(reply.pcm),
                f"no spoken answer to {text!r}: {reply.status}")
        return " ".join(reply.text.split())

    def play(self, reply, seconds):
        """Listen until this much was heard, or 60% of a complete reply that is shorter."""
        while True:
            goal = seconds * SECOND
            if reply.status is not None:
                require(reply.status == "completed" and any(reply.pcm), f"the count ended early: {reply.status}")
                goal = min(goal, len(reply.pcm) * 6 // 10)
            if reply.played() >= goal:
                return
            # When the player gets there, if that much sound is here.
            then = reply.empty_at - (len(reply.pcm) - goal) / SECOND if len(reply.pcm) >= goal else None
            if reply.status is not None:
                time.sleep(max(0, then - time.monotonic()))
            else:
                self.take(reply, then)

    def stop(self, reply):
        """Stop the player and the reply, report what was heard, and return that sound."""
        heard = left = reply.played()
        if reply.status is None:
            self.send("response.cancel")
        reported = set()
        while True:
            for item, size in reply.items.items():
                if item not in reported:
                    reported.add(item)
                    self.send("conversation.item.truncate", event_id=POSITION, item_id=item, content_index=0,
                              audio_end_ms=min(size, left) * 1000 // SECOND)
                    left -= min(size, left)
            if reply.status is not None:
                break
            self.take(reply)
        require(reply.status in ("cancelled", "completed"), f"the stopped reply ended as {reply.status}")
        # A late cancel can still end as completed. Then some sound must be left that was not heard.
        require(reply.status == "cancelled" or heard < len(reply.pcm), "the reply was over before it was stopped")
        return reply.pcm[:heard]


def outcome(reply, heard):
    return f"heard {len(heard) / SECOND:.2f} of {len(reply.pcm) / SECOND:.2f} s, ended as {reply.status}"


def converse(talk, say):
    """Stop two replies and return what was heard of the first, and the answer about it."""
    talk.send("session.update", session={
        "type": "realtime", "output_modalities": ["audio"],
        "instructions": "You are a helpful voice assistant. Speak English. Do exactly what the user asks, in full.",
        "audio": {"output": {"format": {"type": "audio/pcm", "rate": RATE}}}})
    talk.until("session.updated")

    count = talk.ask("Count slowly from one to thirty. Say every number.")
    talk.play(count, STOP_AFTER)
    state = "still being made" if count.status is None else "complete"
    heard = talk.stop(count)
    say(f"stopped a count while the reply was {state}: {outcome(count, heard)}")
    answer = talk.answer("What was the last number you said?")

    story = talk.ask("Tell me a long story about a lighthouse.")
    say(f"stopped a request before any sound: {outcome(story, talk.stop(story))}")
    say(f"the next answer: {talk.answer('What is the capital of France?')!r}")
    return heard, answer


def written_down(port, key, pcm, deadline):
    file = io.BytesIO()
    with wave.open(file, "wb") as wav:
        wav.setparams((1, 2, RATE, 0, "NONE", "NONE"))
        wav.writeframes(pcm)
    form = (b'--b\r\nContent-Disposition: form-data; name="file"; filename="heard.wav"\r\n'
            b"Content-Type: audio/wav\r\n\r\n" + file.getvalue() + b"\r\n--b--\r\n")
    api.HTTP_TIMEOUT = max(1, min(SILENCE, deadline - time.monotonic()))
    return api.json_response(port, "POST", "/v1/audio/transcriptions", 200, key, form,
                             {"Content-Type": "multipart/form-data; boundary=b"})["text"]


def check(executable, cache, profile):
    from websockets.sync.client import connect  # Only the runner's Python has it.

    def say(text):
        print(f"{profile}: {text}", flush=True)

    say("stopping two replies")
    deadline = time.monotonic() + DEADLINE
    with api.service(executable, cache, True, profile=profile, api=None, start_timeout=DEADLINE) as (port, key):
        realtime = api.json_response(port, "GET", "/v1/capabilities", 200, key)["realtime"]
        require(realtime["item_truncate"] is True, "the service takes no playback position")
        with connect(f"ws://127.0.0.1:{port}/v1/realtime", proxy=None, max_size=None,
                     additional_headers={"Authorization": f"Bearer {key}"}) as ws:
            heard, answer = converse(Talk(ws, deadline), say)
        words = written_down(port, key, heard, deadline)
        say(f"last number heard: {last_number(words)}, in the answer: {last_number(answer)}"
            f" (heard {words!r}, answered {answer!r})")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("boubou", type=Path, help="the installed boubou executable; BOUBOU_HOME names its cache")
    parser.add_argument("profile")
    args = parser.parse_args()
    # A failure keeps its traceback: a failed shutdown would otherwise hide what went wrong before it.
    check(args.boubou, Path(os.environ["BOUBOU_HOME"]).resolve(), args.profile)


if __name__ == "__main__":
    main()
