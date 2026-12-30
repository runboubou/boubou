#!/usr/bin/env python3
"""Stop spoken replies of the installed `boubou serve` over the public Realtime API, as an app with a player does.

The user stops a count while it plays, and the app reports how much was heard. Then the assistant says which number
came last. A second request is stopped before any sound, and the next question still gets its answer.

A request that cannot fit is refused whole. Only a terminal can carry verified proposals. No result is required.
The app sends the finished lookup as context of the next question.

Check the stored prefix directly. Compare its last number with recognition of the played sound. The model may
answer correctly and then continue counting, so report both the first and last numbers in the answer.
"""

import argparse
import base64
import json
import os
import re
import socket
import sys
import time
from pathlib import Path
from urllib.parse import urlencode

sys.path.insert(0, str(Path(__file__).resolve().parent))
import smoke_transcription_api as api

DEADLINE = 600  # Seconds for everything until the service is told to stop. A usual run takes less than one minute.
SILENCE = 60  # The longest wait for the next event.
STOP_AFTER = 6  # Seconds of the count that are heard.
RATE = 24000
SECOND = 2 * RATE  # Bytes of 16-bit mono.
POSITION, REQUEST = "position", "request"
REFUSED = {POSITION: "the position was refused", REQUEST: "the request was refused"}
OVERSIZED = "word " * 16000  # More than the default context of 8,192 tokens, and than the 64 KiB of API revision 2.
LOOK = {"type": "function", "name": "look", "description": "Look for an object in a room.", "parameters": {
    "type": "object", "properties": {"room": {"type": "string"}}, "required": ["room"]}}
ONES = "one two three four five six seven eight nine".split()
TEENS = "ten eleven twelve thirteen fourteen fifteen sixteen seventeen eighteen nineteen".split()
TENS = "twenty thirty forty fifty sixty seventy eighty ninety".split()
VALUES = {word: n for n, word in enumerate(ONES + TEENS, 1)} | {word: 10 * n for n, word in enumerate(TENS, 2)}
NUMBER = re.compile(rf"\b(?:\d+|(?:{'|'.join(TENS)})(?:[\s-]+(?:{'|'.join(ONES)}))?|{'|'.join(TEENS + ONES)})\b")
require, SmokeError = api.require, api.SmokeError


def number(text, *, first=False):
    found = NUMBER.findall(text.lower())
    if not found:
        return None
    value = found[0] if first else found[-1]
    return int(value) if value.isdigit() else sum(VALUES[word] for word in re.split(r"[\s-]+", value))


class Reply:
    """One reply and its player, which starts at the first sound and waits when sound is late."""

    def __init__(self):
        self.pcm, self.items, self.text, self.status, self.calls, self.empty_at = b"", {}, "", None, [], 0

    def add(self, item, pcm):
        self.empty_at = max(time.monotonic(), self.empty_at) + len(pcm) / SECOND
        self.items[item] = self.items.get(item, 0) + len(pcm)
        self.pcm += pcm

    def played(self):
        left = max(0, self.empty_at - time.monotonic())
        return max(0, len(self.pcm) - round(left * RATE) * 2)


def check_capacity(error):
    if error.get("code") == "insufficient_capacity":
        print("Not enough capacity for this conversation", file=sys.stderr)
        raise SystemExit(os.EX_TEMPFAIL) from None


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
        if event["type"] == "conversation.item.input_audio_transcription.failed":
            raise SmokeError("transcription failed")
        if event["type"] == "error" and wanted != "error":
            if wanted == "session.created":
                check_capacity(event["error"])
            reason = REFUSED.get(event["error"].get("event_id"), "an error came")
            raise SmokeError(f"{reason} instead of {wanted}: {event['error'].get('code')}")
        return event

    def until(self, kind):
        while (event := self.next(kind))["type"] != kind:
            require(not event["type"].startswith("response.output"), f"output came before {kind}")
        return event

    def record(self, text):
        self.send("conversation.item.create", item={
            "type": "message", "role": "user", "content": [{"type": "input_text", "text": text}]})
        self.until("conversation.item.created")

    def refuse_oversized(self):
        self.send("response.create", event_id=REQUEST, response={"user_text": OVERSIZED})
        while (event := self.next("error"))["type"] != "error":
            require(event["type"] not in ("conversation.item.created", "response.created"),
                    "the oversized request was admitted")
        error = event["error"]
        require(error.get("event_id") == REQUEST and error.get("code") == "input_too_long",
                f"unexpected refusal of the oversized request: {error.get('code')}")

    def ask(self, text=None, **options):
        """Send new words with their request, or without words answer the recorded input."""
        if text:
            options["user_text"] = text
        self.send("response.create", event_id=REQUEST, response=options)
        if text:
            self.until("conversation.item.created")
        self.until("response.created")
        return Reply()

    def take(self, reply, until=None):
        event = self.next("end of the reply", until)
        if event is None:
            return
        require(not event["type"].startswith("response.function_call")
                and event.get("item", {}).get("type") != "function_call", "a call came before the end of the reply")
        if event["type"] == "response.output_audio.delta":
            reply.add(event["item_id"], base64.b64decode(event["delta"], validate=True))
        elif event["type"] == "response.output_audio_transcript.delta":
            reply.text += event["delta"]
        elif event["type"] == "response.done":
            reply.status = event["response"]["status"]
            reply.calls = [item for item in event["response"]["output"] if item["type"] == "function_call"]
            if reply.calls:
                details = event["response"].get("status_details") or {}
                speech_failed = reply.status == "failed" and details.get("error", {}).get("param") == "tts"
                require(reply.status == "completed" or speech_failed, f"a {reply.status} reply has calls")
                require(all(call.get("status") == "completed" for call in reply.calls), "unfinished call")

    def finish(self, reply):
        while reply.status is None:
            self.take(reply)

    def answer(self, text=None, **options):
        """The words of a reply that is spoken to its end."""
        reply = self.ask(text, **options)
        self.finish(reply)
        require(reply.status == "completed" and reply.text.strip() and any(reply.pcm),
                f"no spoken answer ({reply.status})")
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
        self.send("response.cancel", stopped=True)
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
        if heard:
            self.stopped = next(iter(reply.items)), reply.text, reply.status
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
    talk.record("What is the capital of France?")
    talk.answer()
    say("the next answer completed")

    talk.refuse_oversized()
    look = talk.ask("Look for the key in the kitchen.", tools=[LOOK], tool_choice="required")
    talk.finish(look)
    require(look.status == "completed" and look.calls
            and all(call["name"] == "look" and "room" in json.loads(call["arguments"]) for call in look.calls),
            f"no complete call ({look.status})")
    results = [{"type": "function_call_output", "call_id": call["call_id"], "output": "The key is under the blue cup."}
               for call in look.calls]
    found = talk.answer("Where is the key?",
                        context=[{"type": "function_exchange", "items": [*look.calls, *results]}])
    say(f"the answer after a lookup {'uses' if 'cup' in found.lower() else 'does not use'} its result")
    return heard, answer


def written_down(talk, pcm):
    # Transcribe the played audio with the recognizer pinned by this WebSocket.
    talk.send("session.update", session={"audio": {"input": {
        "format": {"type": "audio/pcm", "rate": RATE}, "turn_detection": None}}})
    talk.until("session.updated")
    for start in range(0, len(pcm), SECOND // 2):
        talk.send("input_audio_buffer.append", audio=base64.b64encode(pcm[start:start + SECOND // 2]).decode())
    talk.send("input_audio_buffer.commit")
    item = talk.until("input_audio_buffer.committed")["item_id"]
    event = talk.until("conversation.item.input_audio_transcription.completed")
    require(event["item_id"] == item and event["transcript"].strip(), "the played audio was not recognized")
    return event["transcript"]


def check(executable, cache, selection):
    from websockets.sync.client import connect

    def say(text):
        print(f"{selection['stt']}: {text}", flush=True)

    say("stopping two replies")
    deadline = time.monotonic() + DEADLINE
    with api.service(executable, cache, True, api=None, start_timeout=DEADLINE) as client:
        entries = api.json_response(client, "GET", "/v1/models", 200)["data"]
        models = {entry["id"]: entry["operations"] for entry in entries if "operations" in entry}
        url = f"wss://127.0.0.1:{client.port}/v1/realtime?{urlencode(selection)}"
        # A preconnected socket disables automatic redirects in websockets.
        with socket.create_connection(("127.0.0.1", client.port), timeout=10) as sock, \
                connect(url, sock=sock, ssl=client.tls, proxy=None,
                        additional_headers={"Authorization": client.authorization}) as ws:
            talk = Talk(ws, deadline)
            session = talk.until("session.created")["session"]
            for stage, operation in (("stt", "transcription"), ("llm", "generation"), ("tts", "speech")):
                name = selection[stage]
                require(session[stage] == name and
                        session[f"{stage}_backend"] == models[name][operation]["default_backend"],
                        f"the selected {stage} binding does not match discovery")
            heard, answer = converse(talk, say)
            item, full, status = talk.stopped
            talk.send("conversation.item.retrieve", item_id=item)
            history = talk.until("conversation.item.retrieved")["item"]
            prefix = history["content"][0]["transcript"]
            require(history["id"] == item and prefix and full.startswith(prefix)
                    and (status == "cancelled" or prefix != full), "history did not keep the played prefix")
            words = written_down(talk, heard)
        say(f"last number in the transcription {number(words)}, in history {number(prefix)}")
        say(f"first number in the answer {number(answer, first=True)}, last {number(answer)}")


def main():
    from websockets.exceptions import InvalidStatus

    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("boubou", type=Path, help="the installed boubou executable; BOUBOU_HOME names its cache")
    parser.add_argument("stt")
    parser.add_argument("llm")
    parser.add_argument("tts")
    args = parser.parse_args()
    # A failure keeps its traceback: a failed shutdown would otherwise hide what went wrong before it.
    try:
        check(args.boubou, Path(os.environ["BOUBOU_HOME"]).resolve(),
              {"stt": args.stt, "llm": args.llm, "tts": args.tts})
    except InvalidStatus as error:
        response = error.response
        if response.status_code == 503:
            check_capacity(json.loads(response.body)["error"])
        raise


if __name__ == "__main__":
    main()
