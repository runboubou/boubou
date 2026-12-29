"""The check of a stopped reply, against a small stand-in for `boubou serve`."""

import base64
import json
from pathlib import Path
import sys
import time
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tests" / "smoke"))
import smoke_stopped_reply as smoke

SOUND = b"\1\0" * (smoke.RATE // 100)  # 10 ms
QUESTION = "What was the last number you said?"


class Service:
    """A connection to a service that makes 10 ms of sound at a time. Its count goes on until it is stopped."""

    def __init__(self, **faults):
        self.faults, self.events, self.sent, self.asked, self.counting, self.made = faults, [], [], "", False, 0

    def say(self, kind, **fields):
        self.events.append({"type": kind, **fields})

    def sound(self, text):
        self.made += 1
        self.say("response.output_audio_transcript.delta", delta=text)
        self.say("response.output_audio.delta", item_id="item", delta=base64.b64encode(SOUND).decode())

    def end(self, status, *output):
        self.counting = False
        self.say("response.done", response={"status": status, "output": output})

    def send(self, message):
        event = json.loads(message)
        self.sent.append(event)
        match event["type"]:
            case "session.update":
                self.say("session.updated")
            case "conversation.item.create":
                self.asked = event["item"]["content"][0]["text"]
                self.say("conversation.item.created")
            case "response.create":
                request = event["response"]
                if request.get("user_text") == smoke.OVERSIZED and not self.faults.get("oversize"):
                    self.say("error", error={"event_id": event["event_id"], "code": "input_too_long"})
                    return
                if "user_text" in request:
                    self.asked = request["user_text"]
                    self.say("conversation.item.created")
                self.say("response.created")
                if request.get("tools"):
                    call = {"type": "function_call", "name": "look", "call_id": "room",
                            "status": self.faults.get("call_status", "completed"),
                            "arguments": json.dumps({"room": "kitchen"})}
                    if self.faults.get("early"):
                        self.say("response.output_item.added", item=call)
                    self.end(self.faults.get("lookup", "completed"), call)
                    return
                self.counting = "?" not in self.asked
                if not self.counting and self.faults.get("lost") != self.asked:
                    self.sound(self.faults.get("answer", "Two."))
                    self.end(self.faults.get("status", "completed"))
            case "response.cancel" if not self.counting:
                # Stopping queued audio cannot end a completed response twice.
                pass
            case "response.cancel" if self.faults.get("ignore_cancel"):
                for _ in range(100):
                    self.sound(" one")
                self.end("completed")
            case "response.cancel":
                self.sound(" late")
                self.end("cancelled")
            case "conversation.item.truncate" if self.faults.get("refuse"):
                self.say("error", error={"type": "unknown_or_invalid_event", "event_id": event["event_id"]})

    def recv(self, timeout):
        if not self.events:
            if not self.counting or timeout < 0.005:
                time.sleep(min(timeout, 0.05))
                raise TimeoutError
            time.sleep(0.005)
            self.sound(" one")
            if self.made == self.faults.get("length"):
                self.end("completed")
            if self.faults.get("error"):
                self.say("error", error={"type": "response_failed"})
        event = self.events.pop(0)
        if event["type"] == "response.done":
            time.sleep(self.faults.get("late_end", 0))
        return json.dumps(event)


class StoppedReply(unittest.TestCase):
    def run_check(self, **faults):
        service = Service(**faults)
        with patch.multiple(smoke, STOP_AFTER=0.1, SILENCE=0.2):
            return service, *smoke.converse(smoke.Talk(service, time.monotonic() + 10), lambda text: None)

    def positions(self, service):
        return [event["audio_end_ms"] for event in service.sent if event["type"] == "conversation.item.truncate"]

    def test_reports_what_was_played_and_asks_again(self):
        service, heard, answer = self.run_check()
        self.assertEqual(answer, "Two.")
        sent = [event["type"] for event in service.sent]
        ask = "response.create"
        stop = ["response.cancel", "conversation.item.truncate"]
        self.assertEqual(sent, ["session.update", ask, *stop, ask, ask, *stop,
                                "conversation.item.create", ask, ask, ask, ask])
        exchange, = service.sent[-1]["response"]["context"]
        self.assertEqual(exchange["type"], "function_exchange")
        call, result = exchange["items"]
        self.assertEqual(call["call_id"], result["call_id"])
        self.assertEqual(result["type"], "function_call_output")
        played, nothing = self.positions(service)
        self.assertGreaterEqual(played, 100)
        self.assertEqual(played, len(heard) * 1000 // smoke.SECOND)
        self.assertEqual(nothing, 0)

    def test_stops_a_complete_reply_while_it_still_plays(self):
        service = self.run_check(length=5)[0]
        cancels = [event for event in service.sent if event["type"] == "response.cancel"]
        self.assertEqual(cancels, [{"type": "response.cancel", "stopped": True}] * 2)
        self.assertIn(self.positions(service)[0], range(30, 51))

    def test_the_log_shows_a_cancel_that_did_nothing(self):
        lines = []
        with patch.multiple(smoke, STOP_AFTER=0.1, SILENCE=0.2):
            smoke.converse(smoke.Talk(Service(ignore_cancel=True), time.monotonic() + 10), lines.append)
        self.assertIn("stopped a request before any sound: heard 0.00 of 1.00 s, ended as completed", lines)

    def test_a_wrong_number_does_not_fail(self):
        self.assertEqual(self.run_check(answer="Thirty.")[2], "Thirty.")

    def test_speech_failure_can_carry_a_completed_proposal(self):
        service = Service()
        call = {"type": "function_call", "status": "completed", "name": "look",
                "call_id": "room", "arguments": "{}"}
        service.say("response.done", response={"status": "failed", "output": [call],
                                               "status_details": {"error": {"param": "tts"}}})
        reply = smoke.Reply()
        smoke.Talk(service, time.monotonic() + 10).take(reply)
        self.assertEqual((reply.status, reply.calls), ("failed", [call]))

    def test_fails(self):
        for faults, reason in (
                ({"error": True}, "an error came"),
                ({"refuse": True}, "the position was refused"),
                ({"length": 5, "late_end": 0.05}, "over before it was stopped"),
                ({"lost": QUESTION}, "no end of the reply in time"),
                ({"lost": "What is the capital of France?"}, "no end of the reply in time"),
                ({"oversize": True}, "oversized request was admitted"),
                ({"early": True}, "call came before the end"),
                ({"lookup": "cancelled"}, "cancelled reply has calls"),
                ({"lookup": "failed"}, "failed reply has calls"),
                ({"call_status": "in_progress"}, "unfinished call"),
                ({"answer": ""}, "no spoken answer"),
                ({"status": "failed"}, "no spoken answer")):
            with self.subTest(**faults), self.assertRaisesRegex(smoke.SmokeError, reason):
                self.run_check(**faults)

    def test_the_whole_check_has_a_deadline(self):
        talk = smoke.Talk(Service(), time.monotonic() + 0.3)
        with self.assertRaisesRegex(smoke.SmokeError, "in time"):
            smoke.converse(talk, lambda text: None)

    def test_the_answer_can_continue_after_the_number_we_asked_for(self):
        text = "I said twelve. I can keep going to thirty."
        self.assertEqual(smoke.number(text, first=True), 12)
        self.assertEqual(smoke.number(text), 30)

    def test_the_last_number(self):
        for text, number in (("One, two, three.", 3), ("I said twenty-one.", 21), ("twenty twenty one", 21),
                             ("19, 20", 20), ("Someone is done.", None)):
            with self.subTest(text):
                self.assertEqual(smoke.number(text), number)


if __name__ == "__main__":
    unittest.main()
