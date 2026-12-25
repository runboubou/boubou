"""Exercise action policy against the packaged Realtime SDK, without model weights."""

import json
import os
import random
import subprocess
import sys
import tempfile
import time
import unittest
from concurrent.futures import Future
from contextlib import contextmanager, nullcontext
from pathlib import Path
from queue import Queue
from types import SimpleNamespace
from unittest.mock import AsyncMock, MagicMock, Mock, patch

import nltk
from openai.types.realtime.conversation_item import (
    RealtimeConversationItemFunctionCall, RealtimeConversationItemFunctionCallOutput,
)
from speech_to_speech.api.openai_realtime import websocket_router
from speech_to_speech.api.openai_realtime.service import RealtimeService
from speech_to_speech.LLM.chat import Chat, make_assistant_message, make_system_message, make_user_message
from speech_to_speech.pipeline.cancel_scope import CancelScope
from speech_to_speech.pipeline.messages import GenerateResponseRequest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import boubou_actions as actions
import voice

# On import, speech-to-speech downloads the NLTK data that the runner lacks. Later tests would then find it.
nltk.download = Mock()

LOOKUP = {"type": "function", "name": "lookup", "description": "Look up an entry.",
          "parameters": {"type": "object", "properties": {"n": {"type": "integer"}},
                         "required": ["n"], "additionalProperties": False}}
TALK = {"type": "function", "name": "talk", "description": "Enable the speaker.",
        "parameters": {"type": "object", "properties": {}, "additionalProperties": False}}
NAMED = {"type": "function", "name": "talk"}
CONTEXT = "[context, not said by the user]"
EVENT = "[event, not said by the user]"


@contextmanager
def heard_wide_text(response):
    """Apply keep_heard_wide_text() to the runner's response handler for one test."""
    handler = response.ResponseHandler
    with patch.multiple(response, _split_transcript=response._split_transcript, _log_heard=response._log_heard), \
            patch.multiple(handler, **{name: getattr(handler, name) for name in (
                "_record_audio_text", "retain_audio", "_samples_per_char")}):
        voice.keep_heard_wide_text()
        yield


class Controls(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        prompts = Queue()
        self.service = RealtimeService(text_prompt_queue=prompts)
        self.session = self.service.register()
        self.state = self.service._state(self.session)
        self.cfg = self.state.runtime_config
        self.unit = SimpleNamespace(service=self.service, cancel_scope=CancelScope(), text_prompt_queue=prompts)
        self.model = Mock(threshold=0.13)
        self.load = Mock(return_value=self.model)
        self.route = actions.negotiate(websocket_router._dispatch_client_event, self.load)

    async def dispatch(self, kind="session.update", **changes):
        raw = dict(type=kind, event_id="control")
        if kind == "session.update":
            raw["session"] = {"type": "realtime", **changes}
        else:
            raw["response"] = changes
        wire = AsyncMock()
        await self.route(self.unit, self.session, raw, wire)
        return wire.send_events.call_args.args[0][0]

    def pending(self, *, revision=None, isolated=False, link=False, **fields):
        request = GenerateResponseRequest(runtime_config=self.cfg, response=fields,
                                          turn_id="spoken" if revision is not None else None,
                                          turn_revision=revision)
        actions.snapshot(request, isolated, CONTEXT, EVENT, link)
        return request

    async def test_receipt_and_atomic_rejection(self):
        self.assertFalse(getattr(await self.dispatch(tools=[]), "decision_model_confirmed", False))
        self.load.assert_not_called()
        self.load.side_effect = OSError("private path")
        rejected = await self.dispatch(decision_model="enabled", instructions="must not stick")
        self.assertEqual(rejected.error.code, "decision_model_unavailable")
        self.assertNotIn("private path", str(rejected))
        self.assertNotEqual(self.cfg.session.instructions, "must not stick")
        self.load.reset_mock(side_effect=True)
        self.state.audio_buffer_has_data = True  # Server VAD leaves this set after a complete utterance.
        self.state.current_input_item_id = "live"
        self.assertEqual((await self.dispatch(decision_model="enabled")).type, "error")
        self.state.current_input_item_id = None
        for _ in range(2):
            receipt = await self.dispatch(decision_model="enabled")
            self.assertTrue(receipt.decision_model_confirmed)
            self.assertEqual(receipt.session.decision_model, "enabled")
        self.load.assert_called_once()
        ordinary = await self.dispatch(tools=[TALK])
        self.assertFalse(getattr(ordinary, "decision_model_confirmed", False))
        self.assertEqual(ordinary.session.decision_model, "enabled")
        self.assertEqual((await self.dispatch(decision_model="disabled", tools=[])).type, "error")
        self.assertEqual(len(self.cfg.session.tools), 1)
        await self.dispatch(tools=[])
        self.assertTrue((await self.dispatch(decision_model="disabled")).decision_model_confirmed)
        self.assertIsNone(self.cfg._boubou_decider)
        self.assertIsNone(getattr(self.service._state(self.service.register()).runtime_config,
                                  "_boubou_decider", None))

    async def test_decision_turns_are_a_confirmed_native_session_choice(self):
        receipt = await self.dispatch(decision_turns=True)
        self.assertTrue(receipt.decision_turns_confirmed)
        self.assertIs(self.cfg.session.decision_turns, True)
        self.assertFalse(getattr(await self.dispatch(tools=[]), "decision_turns_confirmed", False))
        self.assertEqual((await self.dispatch("response.create", decision_turns=False)).type, "error")
        self.assertEqual((await self.dispatch(decision_model="enabled")).type, "error")
        self.load.assert_not_called()
        self.assertTrue((await self.dispatch(decision_turns=False)).decision_turns_confirmed)
        self.assertTrue((await self.dispatch(decision_model="enabled")).decision_model_confirmed)
        receipt = await self.dispatch(decision_turns=False)
        self.assertTrue(receipt.decision_turns_confirmed)
        self.assertFalse(getattr(receipt, "decision_model_confirmed", False))
        self.assertIsNotNone(self.cfg._boubou_decider)
        self.assertEqual((await self.dispatch(decision_turns=True, instructions="must not stick")).type, "error")
        self.assertNotEqual(self.cfg.session.instructions, "must not stick")

    async def test_prompt_settings_are_confirmed_choices_of_one_session(self):
        for flag in ("exact_instructions", "app_reply_length"):
            receipt = await self.dispatch(**{flag: True}, decision_turns=True)
            self.assertIs(receipt.model_dump()[flag + "_confirmed"], True)
            self.assertIs(receipt.decision_turns_confirmed, True)
            self.assertFalse(hasattr(await self.dispatch(tools=[]), flag + "_confirmed"))
            for asked in ("true", 1, 0, None, {}):
                with self.subTest(flag=flag, asked=asked):
                    error = (await self.dispatch(**{flag: asked}, instructions="must not stick")).error
                    self.assertEqual((error.code, error.param, error.event_id),
                                     ("invalid_value", "session." + flag, "control"))
            for kind, field in (("session.update", "session"), ("response.create", "response")):
                error = (await self.dispatch(kind, **{flag + "_confirmed": True})).error
                self.assertEqual(error.param, f"{field}.{flag}_confirmed")
            error = (await self.dispatch("response.create", **{flag: True})).error
            self.assertEqual((error.code, error.param), ("invalid_value", "response." + flag))
            self.assertNotEqual(self.cfg.session.instructions, "must not stick")
            self.assertIs(getattr(self.cfg.session, flag), True)
            other = self.service._state(self.service.register()).runtime_config.session
            self.assertFalse(getattr(other, flag, False))
            receipt = await self.dispatch(**{flag: False})
            self.assertIs(getattr(receipt, flag + "_confirmed"), True)
            self.assertIs(getattr(self.cfg.session, flag), False)

    async def test_a_reply_language_is_one_that_the_running_voice_speaks(self):
        self.service.reply_languages = ["en", "es"]
        receipt = await self.dispatch(instructions="Kept.")
        self.assertNotIn("reply_language_confirmed", receipt.model_dump())
        self.assertNotIn("reply_language", receipt.session.model_dump())
        receipt = await self.dispatch(reply_language=" ES ", exact_instructions=True)
        self.assertIs(receipt.model_dump()["reply_language_confirmed"], True)
        self.assertIs(receipt.exact_instructions_confirmed, True)
        self.assertEqual(receipt.session.reply_language, "es")
        # Another update keeps it and shows it, without confirming it again.
        receipt = await self.dispatch(tools=[])
        self.assertEqual(receipt.session.reply_language, "es")
        self.assertFalse(hasattr(receipt, "reply_language_confirmed"))
        before = self.cfg.session.model_dump()
        for asked in ("ko", "xx", "", "auto", "Spanish", "es-MX", True, 1, ["es"], {}):
            with self.subTest(asked=asked):
                error = (await self.dispatch(reply_language=asked, instructions="must not stick")).error
                self.assertEqual((error.code, error.param, error.event_id),
                                 ("invalid_value", "session.reply_language", "control"))
                self.assertTrue(error.message.endswith(" speaks: en, es."), error.message)
        for asked in ("es", None):
            error = (await self.dispatch("response.create", reply_language=asked)).error
            self.assertEqual((error.code, error.param), ("invalid_value", "response.reply_language"))
        error = (await self.dispatch(reply_language_confirmed=True)).error
        self.assertEqual(error.param, "session.reply_language_confirmed")
        self.assertEqual((await self.dispatch(reply_language="en", exact_instructions=1)).type, "error")
        self.assertEqual(self.cfg.session.model_dump(), before)
        other = self.service._state(self.service.register()).runtime_config.session
        self.assertFalse(hasattr(other, "reply_language"))
        receipt = await self.dispatch(reply_language=None)
        self.assertIs(receipt.reply_language_confirmed, True)
        self.assertIsNone(receipt.session.model_dump()["reply_language"])
        self.service.reply_languages = []
        error = (await self.dispatch(reply_language="en")).error
        self.assertIn("not known", error.message)

    async def test_only_the_connection_retains_the_model(self):
        import gc

        await self.dispatch(decision_model="enabled")
        await self.dispatch(tools=[TALK])
        self.cfg.chat.add_item(make_user_message("Turn it on."))
        self.model.score.return_value = (1.0, 0)
        request = self.pending()
        actions.resolve(request)
        self.assertFalse(hasattr(request, "_boubou_action"))
        reference = request.runtime_config._boubou_decider
        self.assertIs(reference(), self.model)
        self.service.unregister(self.session)
        self.state = self.model = None
        self.load.reset_mock(return_value=True)
        gc.collect()
        self.assertIsNone(reference())

    async def test_reject_before_upstream_opens_a_response(self):
        await self.dispatch(tools=[LOOKUP])
        for kind in ("session.update", "response.create"):
            for fields in ({"tools": [TALK, TALK]}, {"tools": [], "tool_choice": "required"},
                           {"tool_choice": NAMED}, {"tool_choice": "sometimes"},
                           {"decision_model_confirmed": True}, {"decision_model": "named"},
                           {"decision_turns_confirmed": True}, {"decision_turns": "yes"}):
                result = await self.dispatch(kind, **fields)
                self.assertEqual((result.type, result.error.event_id), ("error", "control"))
        result = await self.dispatch("response.create", type="transcription", tools=[], tool_choice="required")
        self.assertEqual(result.type, "error")
        self.assertFalse(self.state.in_response or self.state.response_pending)
        self.load.assert_not_called()

    async def test_snapshot_overrides_and_named_session(self):
        await self.dispatch(tools=[LOOKUP, TALK], tool_choice=NAMED)
        call = self.pending()
        self.assertEqual(actions.resolve(self.pending(tools=[], tool_choice="auto")), ([], "none"))
        await self.dispatch(tools=[], tool_choice="none")
        self.assertEqual(actions.resolve(call), ([TALK], "required"))
        self.assertEqual(self.cfg.session.tools, [])
        self.assertEqual(actions.resolve(self.pending(tools=[TALK], tool_choice="required")), ([TALK], "required"))
        self.load.assert_not_called()

    async def test_speech_revisions_cancelled_turns_and_followups(self):
        chat = self.cfg.chat
        chat.add_item(make_user_message("An interrupted request."))
        await self.dispatch(decision_model="enabled")
        await self.dispatch(tools=[TALK])
        self.assertEqual(actions.resolve(self.pending()), ([], "none"))
        chat.add_item(make_user_message(CONTEXT + " Platform 5."))
        user = chat.add_item(make_user_message("Good morning."))
        self.model.score.return_value = (0.01, 0)
        self.assertEqual(actions.resolve(self.pending(revision=1)), ([], "none"))
        chat.replace_user_message_text(user.id, "Start the speaker.")
        self.model.score.return_value = (0.13, 0)
        self.assertEqual(actions.resolve(self.pending(revision=2)), ([TALK], "assisted"))
        self.assertEqual(self.model.score.call_args.args[2], "Platform 5.")
        for revision in (2, 1, None):
            self.assertEqual(actions.resolve(self.pending(revision=revision)), ([], "none"))
        self.assertEqual(actions.resolve(self.pending(isolated=True)), ([], "none"))
        chat.add_item(make_user_message(EVENT + " Start the speaker."))
        self.assertEqual(actions.resolve(self.pending()), ([], "none"))
        correction = {"boubou_correction": "1"}
        self.assertEqual(actions.resolve(self.pending(metadata=correction)), ([], "none"))
        self.assertEqual(actions.resolve(self.pending(link=True, metadata=correction))[1], "auto")
        self.assertEqual(self.model.score.call_count, 2)

        # A running call leaves the request open. Its result settles it, without hiding older app state.
        request, reply = ("user", "Start the speaker."), ("assistant", "OK!")
        for call_id, finished, history in (("c1", False, [request, reply]), ("c2", True, [reply])):
            chat.add_item(make_user_message(request[1]))
            chat.add_ordered_function_call(RealtimeConversationItemFunctionCall(
                type="function_call", name="talk", call_id=call_id, arguments="{}"))
            if finished:
                chat.add_item(RealtimeConversationItemFunctionCallOutput(
                    type="function_call_output", call_id=call_id, output="Done."))
            chat.add_item(make_assistant_message(reply[1]))
            chat.add_item(make_user_message("Okay."))
            actions.resolve(self.pending())
            self.assertEqual(self.model.score.call_args.args[:3], ("Okay.", history, "Platform 5."))

    async def test_deleting_a_withdrawal_does_not_revive_the_previous_request(self):
        await self.dispatch(decision_model="enabled")
        await self.dispatch(tools=[TALK])
        chat = self.cfg.chat
        chat.add_item(make_user_message("Start the speaker."))
        withdrawal = chat.add_item(make_user_message("Never mind."))
        self.pending()  # Cancel before the worker receives this turn.
        chat.delete_item(withdrawal.id)
        self.model.score.return_value = (0.9, 0)
        self.assertEqual(actions.resolve(self.pending()), ([], "none"))
        self.model.score.assert_not_called()
        chat.add_item(make_user_message("Start the speaker."))
        self.assertEqual(actions.resolve(self.pending()), ([TALK], "assisted"))

    async def test_link_load_times_out_before_the_host_gives_up_reconnecting(self):
        deadlines = []

        async def stalled(load, timeout):
            load.close()
            deadlines.append(timeout)
            raise TimeoutError

        self.route = actions.negotiate(websocket_router._dispatch_client_event, self.load, link=True)
        with patch("asyncio.wait_for", stalled):
            event = await self.dispatch(decision_model="enabled")
        self.assertEqual(event.error.code, "decision_model_unavailable")
        self.assertLess(deadlines[0], 15)
        self.assertTrue((await self.dispatch(decision_model="disabled")).decision_model_confirmed)

    async def test_a_context_budget_is_checked_then_confirmed(self):
        # A public runner that cannot count requests, such as the one on Windows, refuses the setting.
        for kind, field in (("session.update", "session"), ("response.create", "response")):
            refused = await self.dispatch(kind, context_budget={"total_tokens": 4000}, instructions="must not stick")
            self.assertEqual((refused.error.code, refused.error.param),
                             ("unsupported_parameter", field + ".context_budget"))
        await self.check_context_budget()

    async def test_a_link_context_budget_is_checked_then_confirmed(self):
        self.route = actions.negotiate(websocket_router._dispatch_client_event, self.load, link=True)
        await self.check_context_budget()
        # A runner that cannot count requests, like an older one, only echoes the setting.
        del self.service.context_limits
        self.assertFalse(hasattr(await self.dispatch(context_budget={"total_tokens": 4000}),
                                 "context_budget_confirmed"))

    async def check_context_budget(self):
        self.service.context_limits = Mock(return_value=(8192, 32768, 256))
        self.assertEqual((await self.dispatch(context_budget_confirmed={})).type, "error")
        for budget in ({"total_tokens": 0}, {"total_tokens": -1}, {"total_tokens": 1.5}, {"total_tokens": 4000.0},
                       {"total_tokens": "4000"}, {"total_tokens": None}, {"total_tokens": True}, {"total_tokens": 256},
                       {"total_tokens": 32769}, {"total_token": 4000}, None, 4000, []):
            with self.subTest(budget):
                error = (await self.dispatch(context_budget=budget, instructions="must not stick")).error
                self.assertEqual((error.code, error.param, error.event_id),
                                 ("invalid_value", "session.context_budget.total_tokens", "control"))
                self.assertEqual((error.model_dump()["minimum"], error.model_dump()["maximum"]), (257, 32768))
        error = (await self.dispatch("response.create", context_budget={"total_tokens": 4000})).error
        self.assertEqual((error.code, error.param), ("invalid_value", "response.context_budget"))
        self.assertFalse(self.state.in_response or self.state.response_pending)
        self.assertNotEqual(self.cfg.session.instructions, "must not stick")
        self.assertEqual(actions.context_budget(self.cfg, 8192), 8192)
        for budget, total in (({"total_tokens": 257}, 257), ({"total_tokens": 32768}, 32768), ({}, 8192)):
            with self.subTest(budget):
                receipt = await self.dispatch(context_budget=budget, decision_turns=True)
                self.assertEqual(receipt.model_dump()["context_budget_confirmed"],
                                 {"total_tokens": total, "maximum_tokens": 32768})
                self.assertTrue(receipt.decision_turns_confirmed)
                self.assertEqual(actions.context_budget(self.cfg, 8192), total)
        self.assertFalse(hasattr(await self.dispatch(tools=[]), "context_budget_confirmed"))

    async def test_a_link_reply_limit_is_checked_against_the_budget_then_confirmed(self):
        self.service.context_limits = Mock(return_value=(8192, 32768, 256))
        self.assertFalse(hasattr(await self.dispatch(max_output_tokens=60), "max_output_tokens_confirmed"))
        self.route = actions.negotiate(websocket_router._dispatch_client_event, self.load, link=True)
        self.assertEqual((await self.dispatch(max_output_tokens_confirmed=True)).error.param,
                         "session.max_output_tokens_confirmed")
        before = self.cfg.session.model_dump()
        limit, budget = "max_output_tokens", "context_budget.total_tokens"
        for asked, chosen, param, least, most in (
                (8192, None, limit, 1, 8191), (100_000, None, limit, 1, 8191), (8192, {}, limit, 1, 8191),
                (4000, {"total_tokens": 4000}, limit, 1, 3999), (40_000, {"total_tokens": 32768}, limit, 1, 32767),
                (60, {"total_tokens": 32769}, budget, 2, 32768), (60, {"total_tokens": "8192"}, budget, 2, 32768),
                (60, {"total_tokens": 1}, budget, 2, 32768)):
            with self.subTest(asked=asked, budget=chosen):
                changes = {} if chosen is None else {"context_budget": chosen}
                error = (await self.dispatch(max_output_tokens=asked, instructions="must not stick", **changes)).error
                self.assertEqual((error.code, error.param, error.event_id),
                                 ("invalid_value", "session." + param, "control"))
                self.assertEqual((error.model_dump()["minimum"], error.model_dump()["maximum"]), (least, most))
                self.assertEqual(self.cfg.session.model_dump(), before)
        for asked, changes in ((60, {}), (8191, {}), (2000, dict(decision_turns=True)),
                               (8192, dict(context_budget={"total_tokens": 10_000})), (9999, {})):
            with self.subTest(asked=asked, **changes):
                receipt = await self.dispatch(max_output_tokens=asked, **changes)
                self.assertIs(receipt.model_dump()["max_output_tokens_confirmed"], True)
                self.assertEqual(self.cfg.session.max_output_tokens, asked)
                self.assertEqual(hasattr(receipt, "context_budget_confirmed"), "context_budget" in changes)
        # The budget of the session still counts, not only one in the same update.
        self.assertEqual((await self.dispatch(max_output_tokens=10_000)).error.model_dump()["maximum"], 9999)
        for changes in (dict(tools=[]), dict(max_output_tokens="inf"), dict(max_output_tokens=None)):
            self.assertFalse(hasattr(await self.dispatch(**changes), "max_output_tokens_confirmed"))
        # A runner that cannot count requests, like an older one, only echoes the setting.
        del self.service.context_limits
        receipt = await self.dispatch(max_output_tokens=60)
        self.assertEqual(receipt.session.max_output_tokens, 60)
        self.assertFalse(hasattr(receipt, "max_output_tokens_confirmed"))

    async def test_only_link_confirms_that_the_host_sets_the_deadlines(self):
        self.service.host_deadlines = True
        self.assertFalse(hasattr(await self.dispatch(tools=[]), "host_deadlines_confirmed"))
        self.route = actions.negotiate(websocket_router._dispatch_client_event, self.load, link=True)
        for changes in (dict(tools=[]), dict(decision_turns=True)):
            self.assertIs((await self.dispatch(**changes)).model_dump()["host_deadlines_confirmed"], True)
        self.assertEqual((await self.dispatch(host_deadlines_confirmed=True)).error.param,
                         "session.host_deadlines_confirmed")
        del self.service.host_deadlines
        self.assertFalse(hasattr(await self.dispatch(tools=[]), "host_deadlines_confirmed"))

    async def test_only_link_confirms_how_long_an_exact_line_can_be(self):
        limits = self.service.long_reply = {"maximum_characters": 4096}
        self.assertFalse(hasattr(await self.dispatch(tools=[]), "long_reply_confirmed"))
        self.route = actions.negotiate(websocket_router._dispatch_client_event, self.load, link=True)
        for changes in (dict(tools=[]), dict(decision_turns=True)):
            self.assertEqual((await self.dispatch(**changes)).model_dump()["long_reply_confirmed"], limits)
        self.assertEqual((await self.dispatch(long_reply_confirmed=limits)).error.param,
                         "session.long_reply_confirmed")
        del self.service.long_reply
        self.assertFalse(hasattr(await self.dispatch(tools=[]), "long_reply_confirmed"))

    async def test_timed_out_score_blocks_reloading_until_the_worker_finishes(self):
        from boubou_decision import Decider

        # Stop waiting immediately, leaving the native operation outstanding.
        active = Future()
        active.result = Mock(side_effect=TimeoutError)

        def load(gate):
            model = Decider.__new__(Decider)
            model.device = "cuda"
            model.gate = gate
            model.worker = Mock()
            model.worker.submit.return_value = active
            return model

        self.load.side_effect = load
        self.assertTrue((await self.dispatch(decision_model="enabled")).decision_model_confirmed)
        model = self.state._boubou_decider
        with self.assertRaises(TimeoutError):
            model.score("Start.", [], None, [TALK])
        active.result.assert_called_once_with(timeout=10)
        with self.assertRaisesRegex(TimeoutError, "busy"):
            model.score("Stop.", [], None, [TALK])
        model.worker.submit.assert_called_once()
        self.assertTrue((await self.dispatch(decision_model="disabled")).decision_model_confirmed)
        refused = await self.dispatch(decision_model="enabled")
        self.assertEqual(refused.type, "error")
        self.assertEqual(refused.error.code, "decision_model_unavailable")
        self.load.assert_called_once()
        active.set_result((0.9, 0))
        self.assertTrue((await self.dispatch(decision_model="enabled")).decision_model_confirmed)

    def test_only_the_first_cuda_score_gets_extra_time(self):
        from threading import Lock
        from boubou_decision import Decider

        for device in ("cuda", "cpu", "mps"):
            model = Decider.__new__(Decider)
            model.device, model.worker, model.gate = device, Mock(), Lock()
            for timeout in (10 if device == "cuda" else 5, 5):
                pending = Future()
                pending.set_result((0.6, 0))
                pending.result = Mock(wraps=pending.result)
                model.worker.submit.return_value = pending
                model.score("Start.", [], None, [TALK])
                pending.result.assert_called_once_with(timeout=timeout)

    async def test_no_native_retry_after_decider_error(self):
        await self.dispatch(decision_model="enabled")
        await self.dispatch(tools=[TALK])
        self.cfg.chat.add_item(make_user_message("Start the speaker."))
        self.model.score.side_effect = TimeoutError()
        with self.assertRaises(TimeoutError):
            actions.resolve(self.pending())
        self.assertEqual(actions.resolve(self.pending()), ([], "none"))
        self.model.score.assert_called_once()


class PublicSettings(unittest.IsolatedAsyncioTestCase):
    """What a public Realtime socket does with its settings."""

    setUp, dispatch = Controls.setUp, Controls.dispatch

    async def asyncSetUp(self):
        self.route = voice.keep_startup_voice(self.route)
        voice.name_refused_language(self.service)

    def assert_unsupported(self, event, param, code="unsupported_parameter"):
        self.assertEqual((event.type, event.error.type, event.error.code, event.error.param, event.error.event_id),
                         ("error", "invalid_request_error", code, param, "control"))

    async def test_a_setting_that_does_nothing_refuses_the_whole_update(self):
        await self.dispatch(decision_model="enabled", instructions="Original.",
                            audio={"input": {"turn_detection": {"type": "server_vad", "threshold": 0.3}}})
        await self.dispatch(tools=[TALK])
        before = self.cfg.session.model_dump()
        self.assertEqual((before["decision_model"], len(before["tools"])), ("enabled", 1))

        def update():
            return {"instructions": "must not stick", "tools": [LOOKUP], "audio": {
                "input": {"turn_detection": {"type": "server_vad", "threshold": 0.7}, "format": {},
                          "transcription": {}},
                "output": {"format": {}}}}

        formats = {"format.type": ("audio/pcmu", "audio/pcma", "wav"), "format.rate": (16000, 48000, "24000", True)}
        speeds = (0.5, 1.5, "1", True, False)
        inputs = {**formats, "turn_detection.type": ("semantic_vad", "none", ""),
                  "turn_detection.eagerness": ("low", "auto"), "turn_detection.idle_timeout_ms": (6000, 0),
                  "noise_reduction": ({"type": "near_field"}, {}), "transcription.prompt": ("Park Street", 1),
                  "transcription.keywords": (["Park"], "Park"), "transcription.languages": (["en"],),
                  "transcription.delay": ("low",)}
        outputs = {**formats, "speed": speeds}
        for side, fields in (("input", inputs), ("output", outputs)):
            for field, values in fields.items():
                for value in values:
                    with self.subTest(side=side, field=field, value=value):
                        body = update()
                        *path, name = field.split(".")
                        settings = body["audio"][side]
                        for key in path:
                            settings = settings[key]
                        settings[name] = value
                        event = await self.dispatch(**body)
                        self.assert_unsupported(event, f"session.audio.{side}.{field}")
                        self.assertIn(event.error.param + " must be ", event.error.message)
                        self.assertEqual(self.cfg.session.model_dump(), before)
        event = await self.dispatch(audio={"input": {"turn_detection": {"type": "semantic_vad", "eagerness": "low"}}})
        self.assert_unsupported(event, "session.audio.input.turn_detection.type")
        self.assertIn('{"type": "server_vad"}', event.error.message)

        event = await self.dispatch(**update())
        self.assertEqual((event.type, event.session.instructions, event.session.audio.input.turn_detection.threshold),
                         ("session.updated", "must not stick", 0.7))

    async def test_supported_and_empty_audio_settings_are_accepted(self):
        pcm = {"type": "audio/pcm", "rate": 24000}
        # The first update of the Reachy Mini conversation app at 2679150, without its voice.
        robot = {"input": {"format": {"type": "audio/pcm", "rate": None},
                           "transcription": {"model": "gpt-4o-transcribe", "language": "auto"},
                           "turn_detection": {"type": "server_vad", "interrupt_response": True}},
                 "output": {"format": {"type": "audio/pcm", "rate": None}}}
        for audio in (
                robot,
                # The first update of @openai/agents-realtime 0.25.0 with server_vad chosen.
                {"input": {"format": pcm, "noise_reduction": None, "transcription": {"model": "gpt-live-transcribe"},
                           "turn_detection": {"type": "server_vad"}}, "output": {"format": pcm, "speed": 1}},
                {"input": {"format": None, "transcription": {"model": "whisper-1", "prompt": " ", "keywords": [],
                                                              "languages": [], "delay": None},
                           "turn_detection": {"type": "server_vad", "idle_timeout_ms": None,
                                              "min_interruption_words": 2,
                                              "false_interruption_timeout_ms": 900}},
                 "output": {"format": None, "speed": 1.0}},
                {"input": {"format": {"rate": 24000}, "transcription": None, "turn_detection": None},
                 "output": {"speed": None}}):
            with self.subTest(audio):
                self.assertEqual((await self.dispatch(audio=audio)).type, "session.updated")
        # Unknown fields still mean nothing.
        self.assertEqual((await self.dispatch(input_audio_format="g711_ulaw")).type, "session.updated")
        robot["output"]["voice"] = "Aiden"
        self.assert_unsupported(await self.dispatch(audio=robot), "session.audio.output.voice")

    REPLY_SETTINGS = {
        "temperature": ("unsupported_parameter", (0.2, 0, 1, "0.8", False)),
        "truncation": ("unsupported_parameter", (
            "disabled", "", {}, {"type": "retention_ratio", "retention_ratio": 0.8})),
        "max_output_tokens": ("invalid_value", (0, -3, 0.5, "0", "-3", True, False))}

    async def test_a_reply_setting_that_cannot_apply_refuses_the_whole_update(self):
        await self.dispatch(instructions="Original.", max_output_tokens=50)
        before, changes = self.cfg.session.model_dump(), {"instructions": "must not stick", "tools": [LOOKUP]}
        for field, (code, values) in self.REPLY_SETTINGS.items():
            for value in values:
                with self.subTest(field, value=value):
                    event = await self.dispatch(**changes, **{field: value})
                    self.assert_unsupported(event, "session." + field, code)
                    self.assertIn(f"session.{field} must be ", event.error.message)
                    self.assertIn("omitted", event.error.message)
                    self.assertEqual(self.cfg.session.model_dump(), before)
        event = await self.dispatch(**changes)
        self.assertEqual((event.type, event.session.instructions), ("session.updated", "must not stick"))

        event = await self.dispatch(temperature=None, truncation="auto", max_output_tokens=None)
        self.assertEqual((event.type, event.session.truncation), ("session.updated", "auto"))
        self.assertEqual((await self.dispatch(truncation=None)).type, "session.updated")
        for value, kept in ((1, 1), ("100", 100), ("inf", "inf")):
            self.assertEqual((await self.dispatch(max_output_tokens=value)).type, "session.updated")
            self.assertEqual(self.cfg.session.max_output_tokens, kept)

    async def test_a_reply_setting_that_cannot_apply_starts_no_response(self):
        prompts = self.unit.text_prompt_queue
        for active in (False, True):
            if active:
                started = await self.dispatch("response.create", temperature=None, truncation=None,
                                              max_output_tokens="100")
                self.assertEqual((started.type, prompts.qsize()), ("response.created", 1))
                self.assertEqual(prompts.queue[0].response.max_output_tokens, 100)
            before = self.state.current_response_id, self.state.in_response, self.unit.cancel_scope.generation
            for field, (code, values) in self.REPLY_SETTINGS.items():
                for value in values + (("auto",) if field == "truncation" else ()):
                    with self.subTest(field, value=value, active=active):
                        event = await self.dispatch("response.create", **{field: value})
                        self.assert_unsupported(event, "response." + field, code)
                        self.assertEqual(prompts.qsize(), int(active))
                        self.assertEqual((self.state.current_response_id, self.state.in_response,
                                          self.unit.cancel_scope.generation), before)

    DETECTION = "session.audio.input.turn_detection"
    VALUES = (None, True, False, 0, 1, 2, -1, 0.0, 1.0, 2.0, 2.5, 0.5, 900, 1e19, 10 ** 30, float("inf"), float("nan"),
              "", " ", "0", "1", "2", "-1", " 100 ", "+5", "100.0", "100.", "1e2", "1_000", "\u0667",
              "true", "TRUE", "f", "yes", "Off", " true ", "maybe", "inf", "INF", [], [1], {}, {"a": 1})

    @staticmethod
    def request(path, value):
        """The event and its settings with this value at the path. A detection setting gets its type."""
        root, *keys, last = path.split(".")
        settings = found = {}
        for key in keys:
            found[key] = found = {"type": "server_vad"} if key == "turn_detection" else {}
        found[last] = value
        return {"session": "session.update", "response": "response.create"}[root], settings

    async def test_settings_that_the_runner_reads_are_still_accepted(self):
        """Each value gets the runner's own answer: the same session or a refusal of the same type, now named."""
        named, runner = self.route, actions.negotiate(websocket_router._dispatch_client_event, self.load)
        prompts, accepted = self.unit.text_prompt_queue, 0
        fields = [f"{self.DETECTION}.{field}" for field in (
            "create_response", "interrupt_response", "min_interruption_words", "false_interruption_timeout_ms")]
        fields += [self.DETECTION, "session.audio.input.format", "session.audio.input.transcription",
                   "session.audio.input.transcription.model", "session.audio.output",
                   "session.audio.output.format", "response.audio", "response.audio.output",
                   "response.audio.output.format", "session.max_output_tokens", "response.max_output_tokens"]
        for field in fields:
            for value in self.VALUES:
                if field.endswith("max_output_tokens") and not voice._reply_limit(value):
                    continue  # The runner would take a boolean or a number below 1.
                answers = []
                for route in (runner, named):
                    self.session = self.service.register()
                    self.state = self.service._state(self.session)
                    self.route, config = route, self.state.runtime_config
                    kind, settings = self.request(field, value)
                    event = await self.dispatch(kind, **settings)
                    asked = [prompts.get_nowait().response.max_output_tokens for _ in range(prompts.qsize())]
                    answers.append((event.type, event.type == "error" and event.error.type, asked,
                                    config.session.model_dump()))
                with self.subTest(field, value=value):
                    self.assertEqual(*map(repr, answers))  # In repr, 1 is not True.
                    if event.type == "error":
                        self.assertEqual((event.error.code, event.error.event_id), ("invalid_value", "control"))
                        self.assertIn(event.error.param, (field, field + ".type"))  # An object needs its type.
                    else:
                        accepted += 1
        self.assertGreater(accepted, 80)

    async def test_a_setting_that_the_runner_cannot_read_is_named(self):
        unread, known = "unknown_or_invalid_event", "invalid_request_error"
        whole = 'a whole number of at least 1, "inf" or omitted'
        cases = [(f"{self.DETECTION}.{field}", value, good, unread, "true or false")
                 for field in ("create_response", "interrupt_response") for value, good in (("maybe", "no"), (2, 0))]
        cases += [(f"{self.DETECTION}.min_interruption_words", value, 0, known, "a JSON integer of at least 0")
                  for value in (-1, "2", 2.0, True)]
        cases += [(f"{self.DETECTION}.false_interruption_timeout_ms", value, 1, known, "a JSON integer of at least 1")
                  for value in (0, "900", 900.0, True)]
        cases += [(f"{field}.max_output_tokens", value, "inf", unread, whole)
                  for field in ("session", "response") for value in (2.5, "Private words", "1e2", [])]
        cases += [(self.DETECTION, "semantic_vad", None, unread, "an object"),
                  ("session.audio.input.format", "pcm16", {}, unread, "an object"),
                  ("session.audio", [], {}, unread, "an object"),
                  ("session.audio.input.transcription.model", 1, "whisper-1", unread, "a string"),
                  ("session.audio.input.transcription.language", 1, "auto", unread, "a string")]
        await self.dispatch(instructions="Original.", max_output_tokens=50, audio={
            "input": {"turn_detection": {"type": "server_vad", "threshold": 0.3, "create_response": False}}})
        before, prompts = self.cfg.session.model_dump(), self.unit.text_prompt_queue

        async def send(path, value):
            kind, settings = self.request(path, value)
            return await self.dispatch(kind, instructions="must not stick", **settings)

        async def refused(event, path, error_type, expected):
            self.assertEqual((event.type, event.error.type, event.error.code, event.error.param, event.error.event_id,
                              event.error.message),
                             ("error", error_type, "invalid_value", path, "control", f"{path} must be {expected}."))
            self.assertEqual((self.cfg.session.model_dump(), prompts.qsize(), self.state.in_response),
                             (before, 0, False))

        for path, value, _, error_type, expected in cases:
            with self.subTest(path, value=value):
                await refused(await send(path, value), path, error_type, expected)
        for settings in ({}, {"threshold": 0.7}, {"type": None, "create_response": False}):
            with self.subTest(settings):
                event = await self.dispatch(
                    instructions="must not stick", audio={"input": {"turn_detection": settings}})
                await refused(event, self.DETECTION + ".type", unread,
                              '"server_vad", as in "turn_detection": {"type": "server_vad"}')
        for path, good in {path: good for path, _, good, _, _ in cases}.items():
            with self.subTest(path, corrected=good):
                self.assertIn((await send(path, good)).type, ("session.updated", "response.created"))
        self.assertEqual(self.cfg.session.instructions, "must not stick")

    async def test_only_a_null_rate_returns_a_session_to_16_khz(self):
        for side in ("input", "output"):
            async def rate(**fields):
                event = await self.dispatch(audio={side: {"format": {"type": "audio/pcm", **fields}}})
                return event, getattr(self.cfg.session.audio, side).format.rate

            with self.subTest(side):
                self.assertEqual((await rate(rate=24000))[1], 24000)
                event, kept = await rate(rate=16000)
                self.assertIn("null for 16000", event.error.message)
                self.assertEqual(kept, 24000)
                self.assertEqual((await rate())[1], 24000)
                self.assertIsNone((await rate(rate=None))[1])

    async def test_a_refused_response_starts_nothing_and_leaves_a_reply_alone(self):
        prompts = self.unit.text_prompt_queue
        refused = {"format.type": {"format": {"type": "audio/pcmu"}}, "format.rate": {"format": {"rate": 16000}},
                   "speed": {"speed": 1.5}}
        for active in (False, True):
            if active:
                started = await self.dispatch("response.create", audio={"output": {
                    "format": {"type": "audio/pcm", "rate": 24000}, "speed": 1}})
                self.assertEqual((started.type, prompts.qsize()), ("response.created", 1))
            before = self.state.current_response_id, self.state.in_response, self.unit.cancel_scope.generation
            for field, output in refused.items():
                with self.subTest(field, active=active):
                    event = await self.dispatch("response.create", audio={"output": output})
                    self.assert_unsupported(event, "response.audio.output." + field)
                    self.assertEqual(prompts.qsize(), int(active))
                    self.assertEqual((self.state.current_response_id, self.state.in_response,
                                      self.unit.cancel_scope.generation), before)

    async def test_the_pinned_handler_refuses_a_language_by_name(self):
        async def language(value):
            return await self.dispatch(instructions="must not stick", audio={"input": {"transcription": {
                "language": value}}})

        path, before = "session.audio.input.transcription.language", self.cfg.session.model_dump()
        self.service.stt_supported_languages = {"en"}
        self.service.stt_auto_reset_supported = False
        for value in ("xx", " ", "auto"):
            with self.subTest(value):
                self.assert_unsupported(await language(value), path)
        from speech_to_speech.speech_languages import SpeechLanguageCapabilities

        fixed = SpeechLanguageCapabilities(languages=frozenset({"en", "de"}), supports_language_selection=False)
        with patch.object(self.service, "stt_language_capabilities", fixed):
            event = await language("de")
        self.assertIn("cannot accept a per-session language hint", event.error.message)
        self.assert_unsupported(event, path)
        # The pin's other refusals name no language.
        event = await self.dispatch(reasoning={"effort": "Language "})
        self.assertEqual((event.error.type, event.error.code), ("invalid_request_error", None))
        self.assertEqual(self.cfg.session.model_dump(), before)
        self.assertEqual((await language("en")).type, "session.updated")

    def test_heard_words_stay_out_of_the_debug_log(self):
        from speech_to_speech.api.openai_realtime.handlers import response
        from speech_to_speech.pipeline import transcript_logging

        with heard_wide_text(response):
            for shown in (False, True):
                with (self.subTest(log_transcripts=shown), patch.object(transcript_logging, "_log_transcripts", shown),
                      self.assertLogs(response.logger, "DEBUG") as logs):
                    response._log_heard("item", [["My secret plan.", 0, 1]], "My secret", "position")
                    self.assertEqual("My secret" in logs.output[0], shown)

    async def test_parakeet_takes_no_language_code(self):
        from threading import Event
        from speech_to_speech import s2s_pipeline
        from speech_to_speech.TTS.kokoro_handler import KokoroTTSHandler

        args = s2s_pipeline.parse_arguments([
            "--stt", "parakeet-tdt", "--llm_backend", "responses-api", "--model_name", "qwen", "--tts", "kokoro"])
        s2s_pipeline.prepare_all_args(args)
        # The Linux runner leaves this name to the handler.
        ears = SimpleNamespace(model_name="nvidia/parakeet-tdt-0.6b-v3")
        handlers = [SimpleNamespace(), ears, *(SimpleNamespace() for _ in range(3)), object.__new__(KokoroTTSHandler)]
        with patch.object(s2s_pipeline, "_build_handlers", return_value=handlers):
            self.unit.service = service = s2s_pipeline._build_pipeline_unit(
                index=0, stop_event=Event(), module_kwargs=args.module_kwargs,
                vad_handler_kwargs=args.vad_handler_kwargs, stt_backend=args.stt_backend,
                llm_backend=args.llm_backend, tts_backend=args.tts_backend).service
        voice.name_refused_language(service)
        self.session = service.register()
        for code in ("en", "fr", "xx"):
            with self.subTest(code):
                event = await self.dispatch(audio={"input": {"transcription": {"language": code}}})
                self.assert_unsupported(event, "session.audio.input.transcription.language")
        event = await self.dispatch(audio={"input": {"transcription": {"language": "auto"}}})
        self.assertEqual(event.type, "session.updated")


class Decisions(unittest.TestCase):
    def decider(self):
        import torch
        from boubou_decision import Decider

        # Independent option embeddings. Every option takes 64 tokens. The best is t64.
        model = Decider.__new__(Decider)
        model.device, model.context_limit, model.option_limit, model.window = "cpu", 256, 64, 128
        model.question = [1]
        model.tokenizer = Mock()
        model.tokenizer.token_to_id.return_value = 0
        model.tokenizer.encode.side_effect = lambda text, **kw: SimpleNamespace(
            ids=[2 if text.startswith(" t64:") else 1] * 64)
        model.net = SimpleNamespace(
            backbone=lambda input_ids, **kw: SimpleNamespace(last_hidden_state=input_ids.float().unsqueeze(-1)),
            scorer=torch.nn.Identity(),
        )
        return model

    def test_all_assisted_options_compete_with_one_speech_score(self):
        import time
        import torch

        model = self.decider()  # The best option is in the last batch.
        tools = [dict(TALK, name=f"t{i}") for i in range(65)]
        with patch.object(model, "_logits", wraps=model._logits) as batches:
            probability, best = model._score("Start.", [], {}, tools, time.monotonic() + 30, lambda: False)
        self.assertGreater(batches.call_count, 1)
        self.assertEqual(best, 64)
        expected = torch.tensor([64 / 65] * 65 + [128 / 65]).softmax(0)
        self.assertAlmostEqual(probability, 1 - expected[0].item())

    def test_a_cancelled_score_stops_after_the_current_batch(self):
        from concurrent.futures import ThreadPoolExecutor
        from threading import Lock

        model = self.decider()
        tools = [dict(TALK, name=f"t{i}") for i in range(31)]  # The last one needs a second batch.
        with (ThreadPoolExecutor(max_workers=1) as model.worker,
              patch.object(model, "_logits", wraps=model._logits) as batches):
            model.gate = Lock()
            with self.assertRaisesRegex(RuntimeError, "cancelled"):
                model.score("Start.", [], {}, tools, lambda: batches.called)
        batches.assert_called_once()
        self.assertFalse(model.gate.locked())

    def test_a_long_message_names_the_limit_and_not_the_words(self):
        import time

        model = self.decider()
        encode = model.tokenizer.encode.side_effect
        model.tokenizer.encode.side_effect = lambda text, **kw: SimpleNamespace(
            ids=[1] * text.count("PRIVATE") or encode(text).ids)
        with patch.object(model, "_logits", wraps=model._logits) as batches:
            with self.assertRaises(ValueError) as raised:
                model._score("PRIVATE " * 257, [], {}, [TALK], time.monotonic() + 30, lambda: False)
            self.assertEqual(str(raised.exception), "The latest message takes 257 tokens, but the decision model reads "
                             'at most 256. Send a shorter message, or set tool_choice to one function or "none".')
            self.assertEqual(raised.exception.app_error, ("invalid_value", "response.input"))
            batches.assert_not_called()
            model._score("PRIVATE " * 256, [], {}, [TALK], time.monotonic() + 30, lambda: False)
            batches.assert_called_once()

    def test_a_long_description_names_the_tool_and_the_limit(self):
        import time

        model = self.decider()
        encode = model.tokenizer.encode.side_effect
        model.tokenizer.encode.side_effect = lambda text, **kw: SimpleNamespace(
            ids=[1] * 65 if text.startswith(" lookup:") else encode(text).ids)
        tools = [TALK] * 40 + [dict(LOOKUP, description="PRIVATE")]  # A full batch comes first.
        with patch.object(model, "_logits") as batches, self.assertRaises(ValueError) as raised:
            model._score("Start.", [], {}, tools, time.monotonic() + 30, lambda: False)
        self.assertEqual(str(raised.exception), 'The name and description of the tool "lookup" take 65 tokens, but '
                         "the decision model reads at most 64. Shorten the name or description.")
        batches.assert_not_called()

    def test_decision_keeps_the_outcome_not_past_call_syntax(self):
        context = CONTEXT + ' {"output": "Confirmed."}'
        user = {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Next."}]}
        items = [{"type": "function_call", "name": "old", "call_id": "x", "arguments": "{}"},
                 {"type": "function_call_output", "call_id": "x", "output": "Confirmed."}, user]
        messages = [{"role": "assistant", "content": "Checking.", "tool_calls": [{"id": "x"}]},
                    {"role": "assistant", "content": "", "tool_calls": [{"id": "y"}]},
                    {"role": "tool", "tool_call_id": "x", "name": "old", "content": "Confirmed."},
                    {"role": "user", "content": "Next."}]
        before = json.dumps([items, messages])
        self.assertEqual(actions._decision_input(items), [
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": context}]}, user])
        self.assertEqual(actions._decision_input(messages), [
            {"role": "assistant", "content": "Checking."}, {"role": "user", "content": context}, messages[-1]])
        self.assertEqual(json.dumps([items, messages]), before)

    def test_required_and_named_prompts_stay_the_same(self):
        rules = ("\n\nReturn a single JSON object. Its only key is the requested function name, its value the "
                 "arguments object ({} for no arguments). Use the exact requested action and target. "
                 "Available functions:\n[")
        lookup = ('{"name":"lookup","description":"Look up an entry.","parameters":{"type":"object","properties":'
                  '{"n":{"type":"integer"}},"required":["n"],"additionalProperties":false}}')
        talk = ('{"name":"talk","description":"Enable the speaker.","parameters":{"type":"object","properties":{},'
                '"additionalProperties":false}}')
        for choice, rows in (("required", lookup + "," + talk), (NAMED, talk)):
            with self.subTest(choice=choice):
                tools, forced = actions.effective(SimpleNamespace(tools=[LOOKUP, TALK], tool_choice=choice), {})
                self.assertEqual(actions.plan(tools, forced)[0], rules + rows + "]")

    def test_only_the_app_says_that_a_booking_request_means_act_now(self):
        prompt = actions.plan([LOOKUP, TALK], "assisted")[0]
        self.assertNotRegex(prompt.lower(), "schedul|book|appointment|arrangement|reserv")
        self.assertIn("future talk without a request,", prompt)
        rule = "An explicit request to book, change or cancel an appointment is a request to act now."
        items = [{"type": "message", "role": role, "content": [{"type": "input_text", "text": text}]}
                 for role, text in (("system", rule), ("user", "Book Tuesday at three."))]
        model = SimpleNamespace(model_name="qwen", _extra_body=None, _reasoning_kwargs=dict)
        sent = actions._private_request(model, items, [LOOKUP, TALK], "assisted")["input"]
        self.assertEqual(sent[0]["content"][0]["text"], rule + prompt)
        model.tokenizer = Mock()
        messages = [{"role": item["role"], "content": item["content"][0]["text"]} for item in items]
        model.tokenizer.apply_chat_template.side_effect = lambda messages, **_: messages[0]["content"]
        self.assertEqual(actions.mlx_prompt(model, messages, [LOOKUP, TALK], "assisted"),
                         rule + prompt + actions.MLX_PREFIX)

    def test_a_model_server_gets_a_system_message_as_an_mlx_model_does(self):
        chat = Chat(10)
        for item in (make_user_message("Hello"), make_assistant_message("Hi"), make_system_message("The bridge is shut.")):
            chat.add_item(item)
        items = actions._prompt(SimpleNamespace(_serialize=lambda chat: chat.to_responses_api_chat()), chat, "auto")
        self.assertIn("The bridge is shut.", json.dumps(items))
        self.assertEqual([(item["role"], item["content"][0]["text"]) for item in items],
                         [(message["role"], message["content"]) for message in chat.to_transformers_chat()])

    def test_mlx_native_requires_lossless_tool_blocks(self):
        from speech_to_speech.LLM import language_model as lm

        def native(text):
            ctx = lm.StreamContext(raw_generated_text=text, function_tools=[lm.FunctionTool(**LOOKUP)],
                                   block_regex=lm.build_block_regex(), enter_code=lm.ENTER_CODE, end_code=lm.END_CODE)
            ctx._boubou_finished = True
            chunks, _, _ = lm.BaseLanguageModelHandler._process_printable_text(None, text, None, [], ctx)
            return actions.mlx(None, lambda *_: chunks, [LOOKUP], "auto", lambda: False,
                               SimpleNamespace(to_transformers_chat=list), None, None, ctx, None, None)

        first = "<code>lookup(1)</code>"
        second = '<tool_call>{"name":"lookup","arguments":{"n":2}}</tool_call>'
        self.assertEqual([json.loads(t.arguments) for chunk in native(first + second) for t in chunk.tools],
                         [{"n": 1}, {"n": 2}])
        prefixed = "<code>function lookup(n=7)</code>"
        self.assertEqual(self.mlx_reply([prefixed], [LOOKUP]), ("", [("lookup", {"n": 7})]))
        for bad in ('<code>lookup(n=1,n=9)</code>', '<code>lookup(1,target=9)</code>',
                    '<code>function lookup(n=1,n=9)</code>', '<code>ignore lookup(n=1)</code>',
                    second.replace('"n":2', '"n":1,"n":9'), second.replace('"n":2', '"n":1,"target":9'),
                    '<tool_call>{"name":"lookup","arguments":"{\\"n\\":1,\\"n\\":9}"}</tool_call>',
                    '<code>lookup(n=2)', '<tool_call>{"name":"lookup"'):
            with self.subTest(block=bad), self.assertRaises(ValueError):
                next(native(first + bad))

    def mlx_reply(self, pieces, tools, *, modality="audio", finished=True, cut_off=False, markup=False):
        """Stream text through the pinned MLX parser. Returns the spoken text and the calls, None if it fails."""
        from openai.types.realtime.realtime_response_create_params import RealtimeResponseCreateParams
        from speech_to_speech.LLM import language_model as lm

        class Model(lm.BaseLanguageModelHandler):
            cancel_scope = speculative_turns = _mlx_generation_stream = None
            stop_event, stream_batch_sentences = Mock(is_set=lambda: False), 1

            def __init__(self):
                pass

            def _load_model(self, *args):
                pass

            def _generate(self, chat, language, gen, ctx, config, response):
                yield from self._stream_tokens(iter(pieces), gen, language, ctx, config, response)
                ctx._boubou_finished, ctx._boubou_cut_off = finished, cut_off

        ctx = lm.StreamContext(function_tools=[lm.FunctionTool(**tool) for tool in tools],
                               block_regex=lm.build_block_regex(), enter_code=lm.ENTER_CODE, end_code=lm.END_CODE)
        response = RealtimeResponseCreateParams(output_modalities=[modality])
        text, calls, model = "", [], Model()
        # As voice.speak_by_sentence() does on a Mac.
        with (patch.object(lm, "sent_tokenize_preserving_markdown_code", lambda text, _: actions.speech_pieces(text)),
              patch.object(lm, "find_json_tool_call_end", lm.find_json_tool_call_end),
              patch.object(lm, "parse_json_tool_call_block", lm.parse_json_tool_call_block)):
            actions.read_text_calls(lm)
            try:
                for chunk in actions.mlx(model, model._generate, tools, "auto" if tools else "none", lambda: False,
                                         SimpleNamespace(to_transformers_chat=list), None, None, ctx, None, response):
                    text += chunk.text or ""
                    calls += [(call.name, json.loads(call.arguments)) for call in chunk.tools]
                text += ctx.printable_text
            except (ValueError, actions.UnusableCall):
                calls = None
        if not markup:
            self.assertNotRegex(text, r"[<>]|tool_call|function|parameter")
        return text.strip(), calls

    def test_mlx_text_form_calls_at_every_chunk_boundary(self):
        call = "<tool_call>\n<function=talk>\n</function>\n</tool_call>"
        lookup = "<tool_call>\n<function=lookup>\n<parameter=n>\n7\n</parameter>\n</function>\n</tool_call>"
        native = '<tool_call>\n{"name": "lookup", "arguments": {"n": 2}}\n</tool_call>'
        said = "One moment."
        text = f"{said}\n\n{call}\n{lookup}\n{native}"
        expected = (said, [("talk", {}), ("lookup", {"n": 7}), ("lookup", {"n": 2})])
        for modality in ("audio", "text"):
            self.assertEqual(self.mlx_reply(list(text), [LOOKUP, TALK], modality=modality), expected)
            for at in range(len(text) + 1):
                with self.subTest(modality=modality, at=at):
                    reply = self.mlx_reply([text[:at], text[at:]], [LOOKUP, TALK], modality=modality)
                    self.assertEqual(reply, expected)
        self.assertEqual(self.mlx_reply([call], [LOOKUP, TALK]), ("", [("talk", {})]))

    def test_mlx_text_form_arguments_follow_the_schema(self):
        properties = {
            "text": {"type": "string"}, "n": {"type": "integer"}, "x": {"type": "number", "maximum": 0.3},
            "on": {"type": "boolean"}, "where": {"$ref": "#/$defs/side"},
            "list": {"type": "array", "items": {"type": "integer"}},
            "place": {"type": "object", "properties": {"x": {"type": "integer"}}, "required": ["x"]},
            "note": {"anyOf": [{"type": "string"}, {"type": "null"}]}, "any": {},
        }
        tool = dict(LOOKUP, parameters={"type": "object", "properties": properties, "additionalProperties": False,
                                        "$defs": {"side": {"enum": ["left", "right", 5]}}})

        def reply(*pairs):
            block = "".join(f"<parameter={name}>\n{text}\n</parameter>\n" for name, text in pairs)
            _, calls = self.mlx_reply([f"<tool_call>\n<function=lookup>\n{block}</function>\n</tool_call>"], [tool])
            return calls and calls[0][1]

        for name, text, value in (
                ("text", "7", "7"), ("text", "true", "true"), ("text", "None", "None"), ("text", "", ""),
                ("text", '"Hi"', '"Hi"'), ("text", ' 5" tall,\n<b>café</b>\\ ', ' 5" tall,\n<b>café</b>\\ '),
                ("text", "<code>x()</code>", "<code>x()</code>"),
                ("text", "vector<function<int()>> <parameter>", "vector<function<int()>> <parameter>"),
                ("n", "-7", -7), ("x", "0.3", 0.3), ("on", "true", True), ("on", "False", False),
                ("where", "left", "left"), ("where", "5", 5), ("list", "[1, 2]", [1, 2]),
                ("place", '{"x": 1}', {"x": 1}),
                ("note", "None", None), ("note", "null and void", "null and void"), ("any", "5", 5),
                ("any", "five", "five")):
            with self.subTest(name=name, text=text):
                self.assertEqual(reply((name, text)), {name: value})
        self.assertEqual(reply(("n", "1"), ("text", "2")), {"n": 1, "text": "2"})
        for name, text in (("n", "seven"), ("n", "1.5"), ("n", "true"), ("n", '"7"'), ("n", ""),
                           ("x", "0.4"), ("x", "NaN"), ("on", "yes"), ("where", "up"), ("list", '["a"]'),
                           ("place", "{}"), ("place", '{"x": 1, "x": 2}'), ("other", "1"), ("text", "</parameter>"),
                           ("text", "</tool_call> Hello there. How are you?")):
            with self.subTest(name=name, text=text):
                self.assertIsNone(reply((name, text)))
        self.assertIsNone(reply(("n", "1"), ("n", "1")))

    def test_mlx_unusable_text_form_call_is_refused(self):
        lookup = "<tool_call>\n<function=lookup>\n<parameter=n>\n7\n</parameter>\n</function>\n</tool_call>"
        for block in (lookup.replace("=lookup", "=other"), lookup.replace("=lookup", "=look"),
                      lookup.replace("=n>", "=m>"), lookup.replace("\n7\n", "\n</parameter>\n<parameter=n>\n7\n"),
                      lookup.replace("</function>", ""), lookup.replace("</parameter>", ""),
                      lookup.replace("</function>", "x</function>"),
                      "<tool_call>\n<function=lookup>\n</function>\n</tool_call>",
                      "<tool_call>\n<function=talk\n</function>\n</tool_call>", "<tool_call>open the gate</tool_call>"):
            for text in (block, "One moment. " + block, lookup + block, block + lookup):
                with self.subTest(text=text):
                    self.assertIsNone(self.mlx_reply(list(text), [LOOKUP, TALK])[1])
            # Nothing after the block is spoken.
            text = block + " Done. The gate is open."
            self.assertEqual(self.mlx_reply(list(text), [LOOKUP, TALK]), ("", None))

    def test_mlx_reply_with_only_an_unusable_call_does_not_complete(self):
        lookup = "<tool_call>\n<function=lookup>\n<parameter=n>\n7\n</parameter>\n</function>\n</tool_call>"
        for block in ('<tool_call>{"name": "other", "arguments": {}}</tool_call>', '<tool_call>{"name": "lookup"',
                      "<tool_call>[]</tool_call>", "<code>other()</code>", "<code>lookup(n=", "<code", *(
                          lookup[:end] for end in (len("<tool_call>"), 40, len(lookup) - 1))):
            for text in (block, "One moment. " + block):
                with self.subTest(text=text):
                    self.assertIsNone(self.mlx_reply(list(text), [LOOKUP])[1])
        # Without tools, copied markup is dropped. It fails a reply that has nothing else.
        native = '<tool_call>{"name": "lookup", "arguments": {"n": 7}}</tool_call>'
        for block in (lookup, native, "<code>lookup(n=7)</code>"):
            self.assertEqual(self.mlx_reply(list("It is open. " + block), []), ("It is open.", []))
            self.assertEqual(self.mlx_reply(list(block), []), ("", None))
        # A reply that is reported as cut off keeps that status. Any other unfinished call fails.
        for text in (lookup[:40], "One moment. " + lookup[:40]):
            self.assertEqual(self.mlx_reply(list(text), [LOOKUP], finished=False, cut_off=True)[1], [])
            self.assertIsNone(self.mlx_reply(list(text), [LOOKUP], finished=False)[1])
        # So does one whose call was complete, but the call is not released.
        self.assertEqual(self.mlx_reply(list(lookup), [LOOKUP], finished=False, cut_off=True), ("", []))
        self.assertIsNone(self.mlx_reply(list(lookup), [LOOKUP], finished=False)[1])
        # All its words are kept.
        reply = f"Sure. {lookup} It is red. It is blue. {lookup} It is gre"
        for modality in ("audio", "text"):
            for pieces in (list(reply), [reply]):
                text, calls = self.mlx_reply(pieces, [LOOKUP], modality=modality, finished=False, cut_off=True)
                self.assertEqual(("".join(text.split()), calls), ("Sure.Itisred.Itisblue.Itisgre", []))
        # Tags outside a block are never spoken.
        for tools in ([], [LOOKUP]):
            for text in ("<function=lookup>\n</function>", "Sure.\n</tool_call>", "One. <function=lookup> Two. Three."):
                self.assertIsNone(self.mlx_reply(list(text), tools)[1])
        self.assertEqual(self.mlx_reply(["No calls ", "here."], [LOOKUP]), ("No calls here.", []))

    def test_mlx_stray_markup_around_a_call_is_refused(self):
        lookup = "<tool_call>\n<function=lookup>\n<parameter=n>\n7\n</parameter>\n</function>\n</tool_call>"
        native = '<tool_call>{"name": "lookup", "arguments": {"n": 7}}</tool_call>'
        code = "<code>lookup(n=7)</code>"
        for modality in ("audio", "text"):
            for block in (lookup, native, code):
                for stray in ("</tool_call>", "</function>\n</tool_call>", lookup.removeprefix("<tool_call>\n"),
                              "</tool_call>\n" + native, "<parameter=n>7</parameter> Done. Bye.",
                              "</parameter> Done. Bye."):
                    for tools, said in (([LOOKUP], ""), ([], "It is open. ")):
                        with self.subTest(modality=modality, block=block, stray=stray, tools=bool(tools)):
                            text = f"{said}{block}\n{stray}"
                            self.assertEqual(self.mlx_reply([text], tools, modality=modality), ("", None))
                            said, calls = self.mlx_reply(list(text), tools, modality=modality, markup=True)
                            self.assertIsNone(calls)
                            self.assertNotRegex(said, "[=>]|Done")
                self.assertEqual(self.mlx_reply(list(block + " Done."), [LOOKUP], modality=modality),
                                 ("Done.", [("lookup", {"n": 7})]))

    def test_mlx_nothing_is_spoken_after_an_unusable_call(self):
        for block in ('<tool_call>{"name": "other", "arguments": {}}</tool_call>', "<tool_call>[]</tool_call>",
                      '<tool_call>{"name": "lookup", "arguments": {}}</tool_call>', "<code>other()</code>"):
            text = block + " Done. The gate is open. Bye."
            for modality in ("audio", "text"):
                for pieces in (list(text), [text]):
                    with self.subTest(block=block, modality=modality, pieces=len(pieces)):
                        self.assertEqual(self.mlx_reply(pieces, [LOOKUP], modality=modality), ("", None))
                self.assertEqual(self.mlx_reply(["One moment. ", *text], [LOOKUP], modality=modality),
                                 ("One moment.", None))

    def test_mlx_reply_without_tools_can_mention_other_tags(self):
        for text in ('Use this. <pre><code class="js">x</code></pre> Ok.', "In F#, write f <| x. That works.",
                     "End it with </code>. That works.", "Use vector<function<int()>> here. That works."):
            self.assertEqual(self.mlx_reply(list(text), [], modality="text", markup=True), (text, []))

    def test_decimal_limits_match_the_numbers_on_the_wire(self):
        def parse(number, **limits):
            schema = {"type": "object", "properties": {"n": {"type": "number", **limits}}}
            return actions.parse('{"lookup":{"n":' + number + '}}', [dict(LOOKUP, parameters=schema)], "required")

        with self.assertRaises(ValueError):
            parse("0.1", exclusiveMaximum=0.1)
        self.assertEqual(parse("0.1", minimum=0.1).name, "lookup")
        self.assertEqual(parse("0.3", multipleOf=0.1).name, "lookup")

    def test_one_complete_allowed_call_or_a_spoken_answer(self):
        parse = lambda text: actions.parse(text, [LOOKUP, TALK], "assisted")
        self.assertEqual(parse('{"?":"Which entry?"}'), "Which entry?")
        self.assertEqual(parse('{"talk":{}}').name, "talk")
        self.assertEqual(json.loads(parse('{"lookup":{"n":1}}').arguments), {"n": 1})
        with self.assertRaises(ValueError):
            actions.parse('{"?":"Which entry?"}', [LOOKUP], "required")
        for invalid in ('{"talk":{}', '{"?":" "}', '{"?":"<tool_call>"}', '{"other":{}}',
                        '{"lookup":{"n":true}}', '{"lookup":{}}', '{"talk":{"extra":0}}',
                        '{"lookup":{"n":1,"n":2}}', '{"talk":{},"talk":{}}', 'null', '{"talk":{}} more'):
            with self.subTest(invalid=invalid), self.assertRaises(ValueError):
                parse(invalid)

    def test_mlx_decision_that_ended_by_itself_can_lack_only_closing_brackets(self):
        from speech_to_speech.LLM import language_model as lm

        save = {"type": "function", "name": "save", "parameters": {
            "type": "object", "required": ["story"], "additionalProperties": False, "properties": {
                "story": {"type": "string"}, "pages": {"type": "integer"}, "final": {"type": "boolean"},
                "tags": {"type": "array", "items": {"type": "string"}}, "place": {"type": "object"}}}}

        def decide(text, choice="assisted", *, reason="stop", cap=9000, cancelled=False):
            """What mlx() makes of a generated text, one token per character."""
            def tokens(*_, **options):
                for at, char in enumerate(text[2:], 1):  # The runner writes the first two itself.
                    yield SimpleNamespace(text=char, finish_reason=reason if at == len(text) - 2 else None)

            model = SimpleNamespace(
                model=None, _generation_lock=MagicMock(), gen_kwargs={"max_new_tokens": cap},
                tokenizer=SimpleNamespace(apply_chat_template=lambda *_, **options: "", encode=list),
                _check_stop=lambda *_: False, _finish_mlx_generation=lambda iterator: None)
            ctx = SimpleNamespace(tools=[], printable_text="", turn_id=None, turn_revision=None)
            chat = SimpleNamespace(to_transformers_chat=lambda: [{"role": "user", "content": "Save it."}])
            with (patch.object(lm, "mlx_stream_generate", tokens, create=True),
                  patch.object(lm, "MLXLockContext", MagicMock()), patch.object(actions, "mlx_keys")):
                chunks = list(actions.mlx(model, None, [save], choice, lambda: cancelled, chat, None, None, ctx,
                                          None, None))
            self.assertEqual([call for chunk in chunks for call in chunk.tools], ctx.tools)
            return [json.loads(call.arguments) for call in ctx.tools] or ctx.printable_text

        story = 'The keeper wrote "{[" and \\ in his log.\n' * 60
        whole = json.dumps({"save": {"story": story}})
        for choice in ("assisted", "required"):
            for text in (whole, whole[:-1], whole[:-1] + "\n", whole[:-2]):
                with self.subTest(choice=choice, end=text[-3:]):
                    self.assertEqual(decide(text, choice), [{"story": story}])
        for end, value in ((',"tags":["a"', {"tags": ["a"]}), (',"tags":[]', {"tags": []}),
                           (',"place":{"at":["sea"', {"place": {"at": ["sea"]}}), (',"final":true', {"final": True}),
                           (',"pages":2}', {"pages": 2})):
            with self.subTest(end=end):
                self.assertEqual(decide('{"save":{"story":"x"' + end), [{"story": "x", **value}])
        self.assertEqual(decide('{"?":"Which story?"'), "Which story?")

        start = '{"save":{"story":"x"'
        for bad in (whole[:-3], '{"save":{"story":"x\\"', '{"save":{"story":"x}', '{"save":{"story":',
                    '{"save":{"story"', '{"save":{', '{"save":{}', '{"save"', '{"', start + ",",
                    start + ',"final"', start + ',"final":', start + ',"final":tru', start + ',"pages":2',
                    start + ',"pages":"2"', start + ',"tags":[', start + ',"tags":["a",', start + ',"tags":["a"}',
                    start + ',"place":{', start + ',"other":"y"', start + ',"story":"y"',
                    start + '},"save":{"story":"y"}', start + "} Done", start + "]", whole + "}",
                    whole + whole[:-1], '{"other":{"story":"x"}', '{"?":"Which', '{"?":"<tool_call>"'):
            with self.subTest(bad=bad[-30:]), self.assertRaises(ValueError):
                decide(bad)
        for options in ({"cap": len(whole) - 3}, {"reason": "length"}, {"reason": None}):
            with self.subTest(options), self.assertRaises(ValueError):
                decide(whole[:-1], **options)
        self.assertEqual(decide(whole[:-1], cancelled=True), "")

    def test_a_cut_spoken_answer_keeps_its_whole_characters(self):
        asked = SimpleNamespace(session=SimpleNamespace(max_output_tokens=60))
        cut = lambda text, choice="assisted", config=asked, link=True: actions.cut_answer(
            text, choice, config, None, link)
        for text, words in (('{"?":"Take the', "Take the"), ('{ "?" : "Say \\"hi\\', 'Say "hi'), ('{"?":"A\\u00', "A"),
                            ('{"?":"Hi \\ud83d', "Hi"), ('{"?":"\\ud83d\\ude00', "\U0001f600"),
                            ('{"?":"Hi </tool', "Hi"), ('{"?":"Done."}', "Done."), ('{"?":', ""), ('{"?', "")):
            with self.subTest(text=text):
                self.assertEqual(cut(text), words)
        unlimited = SimpleNamespace(session=SimpleNamespace(max_output_tokens=None))
        for refused in (lambda: cut('{"talk":{'), lambda: cut('{"'), lambda: cut('{"?":"<tool_call>'),
                        lambda: cut('{"?":"Hi', "required"), lambda: cut('{"?":"Hi', config=unlimited),
                        lambda: cut('{"?":"Hi', link=False)):
            with self.assertRaises(ValueError):
                refused()


FENCE = "```python\n" + "".join(f'print("Line {n}. Then go on. Now!")\n' for n in range(12)) + "```"
BOLD = "**" + "This goes on for a while. " * 16
# Each text as its pieces, joined by a bar.
PIECES = """
J. R. Smith lived here. | He was a doctor.
1. Open the door. | 2. Take the key.
1. Yes. 2. No. 3. Maybe so.
1. Stop. 2. Go. 3. Wait here please.
Really?! Yes.
Bring it to No. 5 Main St.
Okay. I will open the door. | Then we go in.
你好。请开门！ | 真的吗？ | 好的。
We go with plan B. | Then we leave.
You got a grade A. | It is in room C. | Go and look.
You and I. | We should go now.
He lives on Main St. | It is a quiet road.
The meeting starts at 3 p.m. Monday in the main hall. | It ends at 5 p.m. Eastern time.
We open at 9 a.m. and close at 5 p.m. | Then we go home.
She was born on Jan. 5 in Rome. | We will meet on Sept. 14 at noon.
We go to Rome in Jan. | Then we rest.
Martin Luther King Jr. Day is in January. | El Sr. García llega mañana.
Dr. Smith met Mrs. Jones today. | They talked, e.g. about St. Louis.
Well... I do not know. | Wait… What is that over there?
He left the house... and came back. | I saw him.
It costs 3.5 dollars today. | Version 1.2.3 is out now.
See https://example.com/find?q=One now. | It has a map.
He said "Go home right now." | Then he left us.
“你今天好吗？”，他问我。 | 然后他走了。
你好!我们现在走吧。 | Then we go home.
今日は晴れです。 | 散歩に行きましょう。
**Stop right there now.** | Then come to me. | *Do it. Do it now* please.
Type `a. B. C. D` in the box. | Then run it.
这是**重要的事情。真的**吗？ | 好的，我们走吧。
Two times 3 * 4 is 24. | Then add 5 * 6 to it.
Things to buy today. | - Milk and eggs. | - Bread and butter.
Go home right now. 😀 !!!
!!! ???
The end of it. | (See the note.) | Then go on.
""".strip().replace(" | - ", "\n- ").splitlines()
PIECES = [line.replace("\n- ", " | - ").split(" | ") for line in PIECES] + [
    ["Here is the code.", FENCE + "\n\nThat is all of it.", "Run it now."],
    [BOLD.split(". ")[0] + ".", *["This goes on for a while."] * 15, "** This is the end."],
    # Without capital letters, a sentence ends only after 300 characters.
    [" ".join(["we sat by the river for a while."] * 10), " ".join(["we sat by the river for a while."] * 2)],
    ["She was *very tired of it.", "So she left the room."],
]


def joined(pieces):
    return " ".join(pieces).replace(" - ", "\n- ").replace(" ```python", "\n\n```python")


class SpeechPieces(unittest.TestCase):
    def openai_loop(self, deltas):
        """Speak streamed text through the loop that Linux and Windows use."""
        from speech_to_speech.LLM import base_openai_compatible_language_model as lm

        model = SimpleNamespace(stream=True, stream_batch_sentences=1, _chunk=lambda turn, state, text: text,
                                _turn_is_cancelled=lambda *_: False, _turn_is_latest=lambda *_: True,
                                _turn_allowed=lambda *_: True)
        turn = SimpleNamespace(turn_id=None, turn_revision=None, wants_audio=True)
        yield from lm.BaseOpenAICompatibleHandler._consume_events(
            model, (lm.TextDelta(text=delta) for delta in deltas), lm._GenState(), turn)

    def mlx_loop(self, deltas, tools=()):
        """Speak streamed text through the loop that a Mac uses. A call comes out as its name."""
        from speech_to_speech.LLM import language_model as lm

        class Model(lm.BaseLanguageModelHandler):
            cancel_scope = speculative_turns = _mlx_generation_stream = None
            stop_event, stream_batch_sentences = Mock(is_set=lambda: False), 1
            __init__ = _load_model = _generate = lambda self, *args: None

        ctx = lm.StreamContext()
        if tools:
            ctx = lm.StreamContext(function_tools=[lm.FunctionTool(**tool) for tool in tools], enter_code=lm.ENTER_CODE,
                                   block_regex=lm.build_block_regex(), end_code=lm.END_CODE)
        for chunk in Model()._stream_tokens(iter(deltas), None, None, ctx):
            yield from (tool.name for tool in chunk.tools)
            if chunk.text:
                yield chunk.text
        if ctx.printable_text.strip():
            yield ctx.printable_text.strip()

    def loops(self):
        """The runners' own loops with Boubou's splitter, and without the removal of Markdown."""
        from speech_to_speech.LLM import base_openai_compatible_language_model, language_model, utils

        for module in (base_openai_compatible_language_model, language_model, utils):
            for name in ("sent_tokenize_preserving_markdown_code", "remove_markdown", "remove_unspeechable"):
                self.enterContext(patch.object(module, name, str))
        voice.speak_by_sentence()
        return self.openai_loop, self.mlx_loop

    @staticmethod
    def stream(deltas):
        """The pieces of a text that arrives in parts, split as the runners' loops do it."""
        pieces, held = [], ""
        for delta in deltas:
            held += delta
            *ready, last = actions.speech_pieces(held) or [""]
            if ready:
                pieces += ready
                held = last + held[len(held.rstrip()):]
        return pieces + ([held.strip()] if held.strip() else [])

    @staticmethod
    def cuts(text, chance):
        at = sorted(chance.randrange(len(text) + 1) for _ in range(chance.randint(1, 12)))
        return [text[start:end] for start, end in zip([0, *at], [*at, len(text)])]

    def test_the_way_a_text_arrives_does_not_change_its_pieces(self):
        chance = random.Random(1018)
        for pieces in PIECES:
            text = joined(pieces)
            # Only the end of the text shows that this mark stays open.
            held = [text] if "*very" in text else pieces
            with self.subTest(text=text[:60]):
                self.assertEqual(actions.speech_pieces(text, complete=True), pieces)
                self.assertEqual(actions.speech_pieces(text), held)
                self.assertEqual(self.stream(text), held)
                for _ in range(199):
                    self.assertEqual(self.stream(self.cuts(text, chance)), held)

    def test_random_text_keeps_every_character_and_its_pieces(self):
        chance = random.Random(8101)
        parts = ("a", "B", " ", " ", "\n", ".", ".", "!", "?", "…", "。", "？", "*", "**", "_", "`", "```", "1", "12",
                 "No", "Dr", "p.m", "Jan", "Monday", "I", "plan ", "你好",
                 '"', "”", "(", ")", "word ", "Word ", "😀", ",", "，", "```\n", "-")
        for _ in range(1500):
            text = "".join(chance.choices(parts, k=chance.randint(1, 60)))
            pieces = actions.speech_pieces(text)
            with self.subTest(text=text):
                self.assertEqual("".join("".join(pieces).split()), "".join(text.split()))
                self.assertTrue(len(pieces) < 2 or all(any(map(str.isalnum, piece)) for piece in pieces), pieces)
                self.assertEqual(self.stream(text), pieces)
                self.assertEqual(self.stream(self.cuts(text, chance)), pieces)

    def test_no_text_keeps_the_runner_busy_for_long(self):
        for text in ("a" + "\n" * 2047 + "A. " * 683, "\nA. " * 1024, "A. " * 1365, "\n1. a " * 682, '? ." ' * 819):
            for complete in (False, True):
                start = time.process_time()
                actions.speech_pieces(text, complete)
                with self.subTest(text=text[-5:], complete=complete):
                    self.assertLess(time.process_time() - start, 3)  # The first one once took 40 seconds.

    def test_an_exact_line_becomes_short_pieces_without_losing_a_character(self):
        chinese = "图书馆九点开门。请先登记，然后上二楼。"
        self.assertEqual(actions.line_pieces(chinese * 3), ["图书馆九点开门。", "请先登记，然后上二楼。"] * 3)
        self.assertEqual(actions.line_pieces("  Room 41 is open. Dr. Kim is in, e.g. today. "),
                         ["Room 41 is open.", "Dr. Kim is in, e.g. today."])
        # A sentence too long for one utterance is cut at a pause, then at a space, then anywhere.
        clause = "请带上你的票和一件外套，"
        for text, first in ((clause * 341, clause * 8), ("over the bridge, " * 240, "over the bridge, " * 23),
                            ("over the bridge " * 256, "over the bridge " * 25), ("你" * 4096, "你" * 100),
                            ("😀" * 4096, "😀" * 100), ("x" * 4096, "x" * 400)):
            pieces = actions.line_pieces(text)
            with self.subTest(text=text[:12]):
                self.assertEqual(pieces[0], first.rstrip())
                self.assertEqual("".join("".join(pieces).split()), "".join(text.split()))
                self.assertLessEqual(max(map(len, pieces)), 400)
        # A digit takes as long to say as several letters, and a number keeps its own marks.
        codes = "The door codes are " + "48213, " * 80
        self.assertEqual("".join(actions.line_pieces(codes)).replace(" ", ""), codes.replace(" ", ""))
        self.assertLessEqual(max(sum(map(str.isdigit, piece)) for piece in actions.line_pieces(codes)), 50)
        lead = "图" * 40 + "，" + "图" * 40
        for number in ("1，000", "10：30"):
            self.assertEqual(actions.line_pieces(lead + number + "图" * 40 + "。"),
                             ["图" * 40 + "，", "图" * 40 + number + "图" * 40 + "。"])
        # The closing marks stay with the text before them.
        self.assertEqual(actions.line_pieces("图" * 100 + "。”"), ["图" * 100 + "。”"])
        # A sentence of 256 letters, the longest line without long_reply, stays whole.
        plain = ("over the bridge, " * 16)[:255] + "."
        self.assertEqual(actions.line_pieces(plain), [plain])

    def test_a_cut_off_text_keeps_its_whole_sentences(self):
        for text, whole in (
                ("", ""), ("Go", ""), ("Okay. I will op", "Okay."), ("Okay. Yes. ", "Okay. Yes."), ("Ask Dr.", ""),
                ("1. Yes. 2.", "1. Yes."), ("It ends at 5 p.m.", "It ends at 5 p.m."), ("你好。请开", "你好。"),
                ('He said "Go home." Then', 'He said "Go home."'),
                ("It is **red. It is** blue. An", "It is **red. It is** blue."),
                # The next word could still change what these periods mean.
                ("Okay. It costs $3.", "Okay."), ("It costs $3. ", "It costs $3."), ("It costs $3. Go", "It costs $3."),
                ("It costs $3!", "It costs $3!"), ("Go to Room No.", ""), ("Is it open? No.", "Is it open? No."),
                ("It opens on Jan. ", ""), ("It ends at 5 p.", ""), ("Try plan B.", "Try plan B."),
                ("It is open. **Go in. The", "It is open. **Go in."), ("Here it is.\n" + FENCE[:-3], "Here it is.")):
            with self.subTest(text=text[:40]):
                self.assertEqual(actions.whole_sentences(text), whole)

    def test_an_open_fence_is_never_split(self):
        self.assertEqual(actions.speech_pieces(FENCE[:-3]), [FENCE[:-3].strip()])
        self.assertEqual(actions.speech_pieces(FENCE[:-3], complete=True), [FENCE[:-3].strip()])

    def test_the_runner_speaks_the_same_pieces(self):
        chance, loops = random.Random(168), self.loops()
        for pieces in PIECES:
            text = joined(pieces)
            held = [text] if "*very" in text else pieces
            with self.subTest(text=text[:60]):
                for deltas in ([text], text, *(self.cuts(text, chance) for _ in range(5))):
                    for loop in loops:
                        self.assertEqual(list(loop(deltas)), held)

    def test_a_sentence_leaves_before_the_next_one_ends(self):
        text = "I will open the door. Then we go in and take the key."
        for loop in self.loops():
            read = []
            first = next(loop(read.append(char) or char for char in text))
            self.assertEqual((first, "".join(read)), ("I will open the door.", "I will open the door. T"))

    def test_words_before_a_call_are_spoken_first_and_its_markup_never(self):
        text = 'I will look it up! Wait a moment <tool_call>{"name": "lookup", "arguments": {"n": 7}}</tool_call>'
        _, loop = self.loops()
        self.assertEqual(list(loop(text, [LOOKUP])), ["I will look it up!", "Wait a moment", "lookup"])
        start = text.index("<tool_call>")
        for end in range(start, len(text)):
            self.assertEqual("".join(loop(text[:end], [LOOKUP])).replace(" ", ""), "Iwilllookitup!Waitamoment")

    def test_a_changed_runner_is_refused(self):
        from speech_to_speech.api.openai_realtime.handlers import response
        from speech_to_speech.LLM import base_openai_compatible_language_model as hosted
        from speech_to_speech.LLM.chat import Chat

        with patch.object(hosted, "sent_tokenize_preserving_markdown_code", None), \
                self.assertRaisesRegex(RuntimeError, "sentence splitter changed"):
            voice.speak_by_sentence()
        for owner, name, install in ((Chat, "has_incomplete_tool_batch", lambda: voice.fit_context(None)),
                                     (websocket_router, "_drop_suspended_reply", lambda: voice.fit_context(None)),
                                     (response, "_split_transcript", voice.keep_heard_wide_text),
                                     (response, "_log_heard", voice.keep_heard_wide_text),
                                     (response.ResponseHandler, "retain_audio", voice.keep_heard_wide_text),
                                     (response.ResponseHandler, "_samples_per_char", voice.keep_heard_wide_text)):
            with self.subTest(name), patch.object(owner, name):
                delattr(owner, name)
                with self.assertRaisesRegex((AttributeError, RuntimeError), name):
                    install()

    def test_a_batch_option_of_the_user_wins(self):
        from speech_to_speech.s2s_pipeline import parse_arguments

        with tempfile.TemporaryDirectory() as folder, patch.dict(os.environ):
            root = Path(folder)
            (root / "models.json").write_text(json.dumps([
                {"path": f"hub/models--{repo}/snapshots/pinned/config.json", **owner} for repo, owner in (
                    ("mlx-community--parakeet-tdt-0.6b-v3", {}), ("mlx-community--Qwen3.5-4B-4bit", {}),
                    ("gradium--phonon-31m-en", {"profile": "phonon:31m-en"}))]))
            options = voice.arguments("phonon:31m-en", root / "cache", root / "models.json", root)
        for extra, size in (([], 1), (["--stream-batch-sentences", "3"], 3)):
            parsed = str(parse_arguments([*options, *extra]))
            self.assertIn(f"stream_batch_sentences': {size}", parsed)
            self.assertIn("max_trailing_silence_ms': 120", parsed)

    def test_chattts_streams_every_sentence_of_a_piece(self):
        calls = []

        class Chat:
            def infer(self, text, stream=False, lang=None, split_text=True, params_infer_code=None):
                calls.append((text, stream, split_text))

        self.addCleanup(os.chdir, os.getcwd())
        with tempfile.TemporaryDirectory() as work, \
                patch.dict(sys.modules, ChatTTS=SimpleNamespace(Chat=Chat)):
            voice.chattts(work)
            chat = object.__new__(sys.modules["ChatTTS"].Chat)
            os.chdir("/")
        chat.infer("Okay. Here it is.", params_infer_code=None, stream=True)
        chat.infer("Okay. Here it is.")
        chat.infer("Okay. Here it is.", stream=True, split_text=True)
        self.assertEqual([call[1:] for call in calls], [(True, False), (False, True), (True, True)])


class SpokenDigits(unittest.TestCase):
    def test_phone_numbers_and_codes_become_words(self):
        for text, spoken in (
                ("Call 555-0142.", "Call five five five, zero one four two."),
                ("Call 555\u20110142, or 555\u20132368!", "Call five five five, zero one four two, or "
                 "five five five, two three six eight!"),
                ("It is 212-555-0142.", "It is two one two, five five five, zero one four two."),
                ("Is it (212) 555-0142?", "Is it two one two, five five five, zero one four two?"),
                ("Call +1 212 555 0142 now.", "Call plus one, two one two, five five five, zero one four two now."),
                ("Call 020 7946 0958.", "Call zero two zero, seven nine four six, zero nine five eight."),
                ("Call (020) 7946 0958 or (0161) 496 0123.", "Call zero two zero, seven nine four six, zero nine five "
                 "eight or zero one six one, four nine six, zero one two three."),
                ("Call 044 668 18 00.", "Call zero four four, six six eight, one eight, zero zero."),
                ("Call 089 123 45 67.", "Call zero eight nine, one two three, four five, six seven."),
                ("Call 020-7946 0958.", "Call zero two zero, seven nine four six, zero nine five eight."),
                ("Call 0800 123 4567 24 hours a day.", "Call zero eight zero zero, one two three, "
                 "four five six seven 24 hours a day."),
                ("Call (212)-555-0142.", "Call two one two, five five five, zero one four two."),
                ("Call 212.555.0142.", "Call two one two, five five five, zero one four two."),
                ("Call +1.212.555.0142.", "Call plus one, two one two, five five five, zero one four two."),
                ("Enter 0142, then 40-0817.", "Enter zero one four two, then four zero, zero eight one seven."),
                ("Agent 007 is here.", "Agent zero zero seven is here."),
                ("The ZIP code 90210 is **4400123**.", "The ZIP code nine zero two one zero is "
                 "**four four zero zero one two three**.")):
            with self.subTest(text=text):
                self.assertEqual(voice.spell_digits(text), spoken)

    def test_other_numbers_stay(self):
        for text in (
                "In 1984 and 2026, 4817 came.", "On 2026-12-24, 12/24/2026, 12-24-2026 or 05/06.", "On May 05 2026.",
                "At 09:30 or 7:05, open 10:30-11:00.", "From 10-15, 90-110, 250-1200 or 2024-2025.", "In 1914-18.",
                "It is $12345, € 12345, 12345 € or USD 12345.", "Pay 12345 dollars.",
                "It costs 48213 yen, 48213 euro, 12345 rupees or CHF 48213.", "Pay 48213 US dollars.", "Up 12345% or 12345 percent.",
                "Add 0.5, .05, .005 or 12345.67.", "Use 1.0.10 at 192.168.001.001.", "It has 1,000 of 1,000,000.",
                "It has 10 000 of 1 500 000.", "We won 3-2 and ate 1/2.", "An RTX 5090, B12, USB3, KB5005112, B-0142.",
                "It is -5 or -12345.", "About 12000, 12500 or 1500000 people.", "Call 1-800-FLOWERS.",
                # This has the form of a range.
                "The plate is 40-817.",
                # The numbers of a sentence in another script are not read in English.
                "\u8bf7\u62e8\u6253 555-0142\u3002", "\u041a\u043e\u0434 0142."):
            with self.subTest(text=text):
                self.assertEqual(voice.spell_digits(text), text)

    def test_streamed_text_keeps_a_number_whole(self):
        for number in ("(212) 555-0142", "+1 212 555 0142", "212.555.0142", "044 668 18 00", "0142"):
            text = f"The number to call is {number}. Then ask for the harbor office."
            for end in range(1, len(text) + 1):
                *ready, _ = actions.speech_pieces(text[:end])
                self.assertIn(ready, ([], [f"The number to call is {number}."]))

    def test_chattts_keeps_the_zero(self):
        with patch.dict(sys.modules, num2words=SimpleNamespace(num2words=lambda number: f"<{number}>")):
            self.assertEqual(voice.spell_numbers("Call 555-0142 at 5% off."),
                             "Call five five five, zero one four two at <5> percent off.")

    def test_an_interrupted_reply_keeps_the_words_heard_and_the_written_number(self):
        from speech_to_speech.api.openai_realtime.handlers import response
        from speech_to_speech.api.openai_realtime.service import RealtimeService

        for text, cuts in (
                ("Call 555-0142 now, and then ask for Ann.", (
                    ("Call five five", "Call"), ("Call five five five, zero one four tw", "Call"),
                    ("Call five five five, zero one four two now,", "Call 555-0142 now,"))),
                ("Call +1 212 555 0142 now.", (
                    ("Call plus one, two one", "Call +1"), ("Call plus one, two one two, five five", "Call +1 212"),
                    ("Call plus one, two one two, five five five, zero one four", "Call +1 212 555"),
                    ("Call plus one, two one two, five five five, zero one four tw", "Call +1 212 555"))),
                ("Call +1 212  555 0142 now.", (("Call plus one, two one two, five five", "Call +1 212"),)),
                ("Call (020) 7946 0958 now.", (
                    ("Call zero two", "Call"), ("Call zero two zero, seven nine", "Call (020)"),
                    ("Call zero two zero, seven nine four six, zero", "Call (020) 7946")))):
            with self.subTest(text=text), heard_wide_text(response):
                service = RealtimeService()
                session = service.register()
                service.response._record_audio_text(session, "item", text)
                # The voice takes about as long for each character of what it says, and for two at a comma.
                def length(said):
                    return (len(said) + 2 * said.count(", ")) * 1000

                spoken = voice.spell_digits(text)
                segments = service._state(session).assistant_audio_segments["item"]
                segments[0][1:] = [length(spoken)] * 2
                for said, heard in (*cuts, (spoken, text)):
                    self.assertEqual(response._heard_transcript(segments, length(said) + 500), heard)
                _, unheard = response._split_transcript(segments, 0)
                self.assertEqual([part for part, *_ in unheard], [text])


class HeardPauses(unittest.TestCase):
    def test_a_pause_counts_only_where_a_voice_pauses(self):
        # An underscore stands for one letter's time.
        for text in (
                "One, __two; __three: __four! __Five? __Six.",
                "Okay. __Here it is.", 'Wait... __what?! __"Yes," __she (Ann) said.',
                "It is **big**, __not small.",
                "Go \u2014 __or stay\u2014__or wait - __now.", "Wait\u2026 __what?", "Apples\n__- Pears",
                "Pay 1,000 at 09:30 for twenty-one or 10\u201315.", "Ask Dr. Lee of the U.S. Army, __e.g. today.",
                "No. __I told Mrs. Smith so. __Prof. Lee has 12. __Go. __Now.",
                "\u4ed6\u8bf4\uff1a_\u201c\u4f60\u597d\u201d\uff0c_\u6211\u6765\u4e86\u3002_\u597d\uff01",
                "\u300c\u732b\u3002\u300d_\u79c1\u3001_\u732b\u3002", "\u6bd4\u5206 3\uff1a2\uff0c_\u5171 1\uff0c000\u3002"):
            with self.subTest(text=text):
                counted = voice.with_pauses(text.replace("_", ""))
                self.assertEqual(counted.replace("\0", "_"), text)
                self.assertEqual(voice.with_pauses(counted), counted)

    def test_words_after_a_pause_are_kept_only_when_heard(self):
        from speech_to_speech.api.openai_realtime.handlers import response
        from speech_to_speech.api.openai_realtime.service import RealtimeService

        # An underscore is a pause in the speech, as long as two letters, or as one Chinese character.
        for texts, spoken, letters in (
                (["One, two, three, four."], "One,_ two,_ three,_ four.", 2),
                # Upstream joins texts that come before their speech.
                (["Yes, I can.", "Well, go on."], "Yes,_ I can._ Well,_ go on.", 2),
                # The long end without a pause shows whether a pause before it counts as much as a character.
                (["\u4e00\uff0c\u4e8c\uff0c\u4e09\uff0c\u56db\uff0c\u4e94\uff0c\u516d\uff0c" + "\u732b" * 20],
                 "\u4e00\uff0c_\u4e8c\uff0c_\u4e09\uff0c_\u56db\uff0c_\u4e94\uff0c_\u516d\uff0c_" + "\u732b" * 20, 1)):
            written = " ".join(texts)
            with self.subTest(text=written), heard_wide_text(response):
                service = RealtimeService()
                session = service.register()
                for text in texts:
                    service.response._record_audio_text(session, "item", text)
                segment, = service._state(session).assistant_audio_segments["item"]
                segment[1:] = [len(spoken.replace("_", "_" * letters)) * 1000] * 2
                for said in (spoken[:at] for at in range(len(spoken)) if spoken[at] == "_"):
                    position = len(said.replace("_", "_" * letters)) * 1000
                    start = said.replace("_", "")
                    # The same words at the start and near the end of the pause.
                    for late in (500, letters * 1000 - 500):
                        heard, unheard = response._split_transcript([segment], position + late)
                        self.assertEqual((heard, "".join(text for text, *_ in unheard)),
                                         (start, written[len(start):].lstrip()))

    # A letter takes 60 ms, and a Chinese character 180 ms. The voice pauses for 300 ms at an underscore, so not at
    # every comma.
    COUNT = "One,_ two,_ three, four,_ five,_ six,_ seven, eight,_ nine,_ ten."

    def speech(self, spoken):
        return b"".join(bytes(14400) if letter == "_" else b"\0\x10" * (
            0 if letter in "，。" else 4320 if letter > "\u2e80" else 1440) for letter in spoken)

    def samples(self, spoken):
        return len(self.speech(spoken)) // 2

    @contextmanager
    def reply(self, *pieces, sent=None, written=None, chunk=1000):
        """Send these spoken pieces to a client. With `sent`, only this start of the last one, and the voice goes on."""
        from speech_to_speech.api.openai_realtime.handlers import response
        from speech_to_speech.pipeline.events import AssistantOutputEvent

        with heard_wide_text(response), patch.object(response, "PIPELINE_SAMPLE_RATE", 24000):
            service = RealtimeService(min_interruption_words=2)
            session = service.register()
            for at, spoken in enumerate(pieces):
                service.dispatch_pipeline_event(session, AssistantOutputEvent(
                    text=written or spoken.replace("_", ""), output_sequence=at, response_key="reply"))
                sound = self.speech(spoken if sent is None or spoken is not pieces[-1] else sent)
                for start in range(0, len(sound), 2 * chunk):
                    service.encode_audio_chunk(session, sound[start:start + 2 * chunk], "reply")
            state = service._state(session)
            (item, segments), = state.assistant_audio_segments.items()
            if sent is None:
                service.finish_response(session, response_key="reply")
                message = make_assistant_message(" ".join(pieces).replace("_", ""))
                message.id = item
                state.runtime_config.chat.add_item(message)
            yield service, session, segments, response

    def stop(self, service, session, played):
        """Speech cuts the reply off, and then the client says how much it played. Return the kept words."""
        from openai.types.realtime import ConversationItemTruncateEvent
        from speech_to_speech.pipeline.events import SpeechStartedEvent

        state = service._state(session)
        item, = state.assistant_audio_segments
        noise = SpeechStartedEvent(turn_id="noise", interrupt_response=True)
        service.dispatch_pipeline_event(session, noise)
        service.response.suspend_idle_reply(session, noise)
        service.response.handle_conversation_item_truncate(session, ConversationItemTruncateEvent(
            type="conversation.item.truncate", item_id=item, content_index=0, audio_end_ms=played // 24))
        message, = state.runtime_config.chat.buffer
        return message.content[0].text

    def test_the_pauses_in_the_speech_tell_which_words_were_heard(self):
        for before in ([], ["Sure,_ here you are."]):
            for at in (at for at, letter in enumerate(self.COUNT) if letter == "_"):
                played = self.samples("".join([*before, self.COUNT[:at]])) + 3600
                said = " ".join([*before, self.COUNT[:at]]).replace("_", "")
                # The reply is complete, or the client has little more than it played.
                for sent in (None, self.COUNT[:at + 9]):
                    with self.subTest(before=before, said=said, sent=sent), \
                            self.reply(*before, self.COUNT, sent=sent) as (service, session, segments, response):
                        self.assertEqual(self.stop(service, session, played), said)
                        heard, unheard = response._split_transcript(segments, played)
                        self.assertEqual(" ".join([heard, *(text for text, *_ in unheard)]),
                                         " ".join([*before, self.COUNT]).replace("_", ""))
                        self.assertEqual((heard, [cut for _, *cut in unheard]),
                                         (said, [[played, sum(segment[1] for segment in segments)]]))

    def test_a_slow_voice_is_not_taken_for_a_finished_one(self):
        """It has already spoken for longer than the whole text should take, and the client played all of it."""
        first, said = "Sure,_ here you are.", self.COUNT[:self.COUNT.index(" nine")]
        slow = "".join(letter * 2 if letter.isalpha() else letter for letter in said)
        with self.reply(first, self.COUNT, sent=slow) as (service, session, (_, piece), _):
            kept = self.stop(service, session, self.samples(first + slow))
            self.assertEqual(kept, f"{first} {said}".replace("_", ""))
            self.assertEqual(piece[1], piece[2])

    def test_an_unfinished_chinese_sentence_keeps_what_was_heard(self):
        first = "好的，_我来给你讲一个关于小猫的故事。_"
        story = "从前有一只小猫，_它住在山脚下的村子里，_每天早上都去河边看鱼，_晚上才回家。"
        count = "一，_二，_三，_四，_五，_六，_七，_八，_九，_十。"
        # After a finished sentence the pace is measured. Without one, upstream's guess is used from the first pause on.
        for before, text, start in (([first], story, 2), ([first], count, 2), ([], story, story.index("_") + 2)):
            for at in (at for at in range(start, len(text)) if text[at - 1] not in "，_"):
                spoken = "".join([*before, text[:at]])
                said = spoken.replace("_", "")
                with self.subTest(said=said), self.reply(*before, text, sent=text[:at]) as (service, session, *_):
                    kept = self.stop(service, session, self.samples(spoken)).replace(" ", "")
                    self.assertTrue((said + text[at:].replace("_", "")).startswith(kept), kept)
                    self.assertLessEqual(abs(len(kept) - len(said)), 2, kept)

    def test_a_resumed_reply_loses_no_sound_and_repeats_no_word(self):
        from speech_to_speech.pipeline.events import SpeechStoppedEvent

        first = "Sure,_ here you are."
        # A finished reply ends with silence. While the voice still speaks, its last word can take longer than expected.
        for end, unfinished in (("_", False), ("nnnn", True)):
            spoken = self.COUNT + end
            # Within the count, and after its last word while there is more sound.
            for at in (self.COUNT.index("_ five"), len(self.COUNT)):
                played = self.samples(first + spoken[:at]) + 3600
                said = f"{first} {self.COUNT[:at]}".replace("_", "")
                with self.subTest(said=said, unfinished=unfinished), self.reply(
                        first, self.COUNT if unfinished else spoken,
                        sent=spoken if unfinished else None) as (service, session, _, _):
                    self.assertEqual(self.stop(service, session, played), said)
                    self.assertFalse(service.response.note_interrupting_event(
                        session, SpeechStoppedEvent(turn_id="noise", discarded=True)))
                    _, parts = service.response.resume_suspended(session)
                    self.assertEqual(" ".join([said, *(text for text, _ in parts if text)]),
                                     f"{first} {self.COUNT}".replace("_", ""))
                    # Up to 0.6 s of heard sound comes first, and then all that was not played.
                    again = b"".join(sound for _, sound in parts)
                    left = self.speech(first + spoken)[2 * played:]
                    self.assertTrue(again.endswith(left[480:]))
                    self.assertTrue(len(left) <= len(again) <= len(left) + 28800)

    def test_only_the_loudness_of_a_piece_is_kept(self):
        levels = []
        for chunk in (240, 1000, 77):
            with self.reply(self.COUNT, "Done, I think.", chunk=chunk) as (*_, pieces, _):
                self.assertEqual([len(piece.levels) // 4 for piece in pieces], [piece[1] // 240 for piece in pieces])
                self.assertLess(max(len(piece.rest) for piece in pieces), 480)
                levels.append([piece.levels for piece in pieces])
        self.assertEqual(levels, [levels[0]] * 3)

    def test_a_number_read_by_digit_has_pauses_too(self):
        # The only pause is a long one within the number, and none of its words is heard before the whole number is.
        before, after = "The code is five five five," + "_" * 9, " zero one four two, so write it down."
        with self.reply(before + after, written="The code is 555-0142, so write it down.") as (*_, pieces, response):
            for said, heard in ((before[:-9], "The code is"), (before, "The code is"),
                                (before + after[:-11], "The code is 555-0142, so")):
                self.assertEqual(response._heard_transcript(pieces, self.samples(said) + 1000), heard)

    def test_without_a_clear_match_the_estimate_stays(self):
        from speech_to_speech.api.openai_realtime.handlers import response as upstream

        split = upstream._split_transcript
        for case, spoken in (("no pause", "_" + self.COUNT.replace("_", "")),
                             ("no comma", "One_ two three_ four five_ six."),
                             ("no sound", "_" * 9), ("missing levels", self.COUNT), ("an error", self.COUNT)):
            broken = patch.object(voice, "_characters_said", side_effect=ValueError("One, two"))
            written = "One, two, three, four, five, six." if case == "no sound" else None
            with self.subTest(case), self.reply(spoken, written=written) as (*_, pieces, response), \
                    (broken if case == "an error" else nullcontext()):
                if case == "missing levels":
                    del pieces[0].levels[-4:]
                for played in range(1000, pieces[0][1], 5000):
                    with (self.assertLogs(response.logger, "WARNING") if case == "an error" else nullcontext()) as logs:
                        heard, unheard = response._split_transcript(pieces, played)
                    self.assertNotIn("two", str(logs and logs.output))
                    estimate, rest = split(pieces, played)
                    self.assertEqual((heard, unheard), (estimate.replace("\0", ""), [
                        (text.replace("\0", ""), *cut) for text, *cut in rest]))


@unittest.skipIf(sys.platform == "win32", "Windows starts its service in boubou_speech.py")
class Startup(unittest.TestCase):
    def test_a_start_needs_no_nltk_sentence_data_and_creates_nothing_in_the_runner(self):
        """Starting offline must not fetch sentence data or change the verified runner."""
        script = """
import os, socket, sys
from contextlib import contextmanager
from pathlib import Path
from unittest.mock import Mock
import nltk

nltk.data.path.clear()
blocked = nltk.download = nltk.sent_tokenize = Mock(side_effect=AssertionError("Unexpected NLTK access"))
sys.path.insert(0, sys.argv[1])
created = []
sys.addaudithook(lambda event, args: event == "os.mkdir" and created.append(os.path.realpath(args[0])))
import voice

@contextmanager
def ready():
    assert nltk.download is blocked
    # The packaged model on Linux must not wait for this import.
    assert "speech_to_speech.LLM.language_model" not in sys.modules
    # Every reply is split in one of these, and `transformers` and `mlx-lm` are imported only now.
    from speech_to_speech.LLM import base_openai_compatible_language_model, language_model
    for llm in (base_openai_compatible_language_model, language_model):
        assert llm.sent_tokenize_preserving_markdown_code("I am here. Go on. It is", llm.sent_tokenize) == [
            "I am here.", "Go on. It is"]
    package = str(Path(language_model.__file__).resolve().parents[1])
    assert not [path for path in created if path.startswith(package)], created
    assert os.path.realpath(os.environ["TORCH_HOME"] + "/../inductor") in created, created
    raise SystemExit("ready")
    yield

voice.private_channel = lambda: (socket.socket(), "a" * 64)
voice.run("serve", "test", "cache", "manifest", prepare=lambda *_: ([], ready()))
"""
        done = subprocess.run([sys.executable, "-I", "-B", "-c", script, str(Path(__file__).parent)],
                              capture_output=True, text=True, timeout=120)
        self.assertEqual(done.stderr.splitlines()[-1:], ["ready"], done.stderr[-4000:])

    def test_the_selected_voice_decides_the_rule_and_the_languages(self):
        class Installed(Exception):
            pass

        steps = ("preserve_qwen_user_turns", "note_stopped_requests", "keep_heard_wide_text", "disable_tool_prefetch",
                 "drop_failure_text", "speak_by_sentence", "use_listener", "set_reply_language", "link_espeak_data")
        # Kokoro and Supertonic read each reply in its own language, also if their rule names one.
        for profile, extra, rule, kokoro, language in (
                ("kokoro", (), "Always reply in English.", True, None),
                ("kokoro", ("--tts", "pocket"), "Always reply in English.", False, "en"),
                ("pocket", ("--tts=kokoro",), "Always reply in English.", True, None),
                ("kokoro", ("--kokoro-lang-code", "auto"), voice.KOKORO_RULE, True, None),
                ("pocket", ("--pocket_tts_language", "french_24l"), "Always reply in French.", False, "fr"),
                ("qwen3", ("--qwen3_tts_language", "german"), "Always reply in German.", False, "de"),
                ("qwen3", ("--qwen3_tts_language", "auto"), "Reply in the language of the user's latest message.",
                 False, None),
                ("supertonic", ("--supertonic_tts_lang", "fr"), "Always reply in French.", False, None)):
            with self.subTest(profile=profile, extra=extra), patch.dict(os.environ), \
                    patch.object(sys, "pycache_prefix", sys.pycache_prefix), \
                    patch.dict(sys.modules, {"speech_to_speech.s2s_pipeline": Mock()}), \
                    patch.object(voice, "private_channel", lambda: (nullcontext(), "a" * 64)), \
                    patch.multiple(voice, **{step: Mock() for step in steps}), \
                    patch.object(voice, "wait_for_speech", side_effect=Installed) as wait:
                os.environ.pop("BOUBOU_REPLY_LANGUAGE", None)
                with self.assertRaises(Installed):
                    voice.run("serve", "test", "cache", "manifest", *extra,
                              prepare=lambda *_: (["--tts", profile], nullcontext()))
                self.assertEqual(voice.link_espeak_data.called, kokoro)
                voice.set_reply_language.assert_called_once_with(rule, kokoro=kokoro)
                self.assertEqual(wait.call_args.kwargs["language"], language)

    def test_the_languages_of_the_running_voice(self):
        from speech_to_speech.speech_languages import SpeechLanguageCapabilities
        from speech_to_speech.TTS.kokoro_handler import KOKORO_NATIVE_LANGUAGES

        def languages(codes, language=None, *, backend=None, session=None):
            return voice.reply_languages(SimpleNamespace(
                handlers=[SimpleNamespace(), SimpleNamespace(backend=backend)], service=SimpleNamespace(
                    tts_supported_languages=session,
                    tts_language_capabilities=SpeechLanguageCapabilities(languages=codes))), language)

        self.assertEqual(languages(KOKORO_NATIVE_LANGUAGES, backend="mlx"),
                         ["en", "es", "fr", "hi", "it", "ja", "pt", "zh"])
        self.assertEqual(languages(KOKORO_NATIVE_LANGUAGES, backend="kokoro"), ["en", "es", "fr", "it", "pt"])
        self.assertEqual(languages({"en", "zh"}, "en"), ["en"])
        self.assertEqual(languages(None, session={"de", "en", "na"}), ["de", "en"])
        self.assertEqual(languages(None), [])


if __name__ == "__main__":
    unittest.main()
