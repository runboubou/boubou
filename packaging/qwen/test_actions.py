"""Exercise action policy against both packaged Realtime SDKs, without model weights."""

import json
import sys
import unittest
from concurrent.futures import Future
from pathlib import Path
from queue import Queue
from types import SimpleNamespace
from unittest.mock import AsyncMock, Mock, patch

from openai.types.realtime.conversation_item import (
    RealtimeConversationItemFunctionCall, RealtimeConversationItemFunctionCallOutput,
)
from speech_to_speech.api.openai_realtime import websocket_router
from speech_to_speech.api.openai_realtime.service import RealtimeService
from speech_to_speech.LLM.chat import make_assistant_message, make_user_message
from speech_to_speech.pipeline.cancel_scope import CancelScope
from speech_to_speech.pipeline.messages import GenerateResponseRequest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import boubou_actions as actions

LOOKUP = {"type": "function", "name": "lookup", "description": "Look up an entry.",
          "parameters": {"type": "object", "properties": {"n": {"type": "integer"}},
                         "required": ["n"], "additionalProperties": False}}
TALK = {"type": "function", "name": "talk", "description": "Enable the speaker.",
        "parameters": {"type": "object", "properties": {}, "additionalProperties": False}}
NAMED = {"type": "function", "name": "talk"}
CONTEXT = "[context, not said by the user]"
EVENT = "[event, not said by the user]"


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

    def test_mlx_native_requires_lossless_tool_blocks(self):
        from speech_to_speech.LLM.tool_call import function_call

        if not hasattr(function_call, "find_json_tool_call_end"):
            self.skipTest("Only the MLX pin parses both tool formats")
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
        for bad in ('<code>lookup(n=1,n=9)</code>', '<code>lookup(1,target=9)</code>',
                    second.replace('"n":2', '"n":1,"n":9'), second.replace('"n":2', '"n":1,"target":9'),
                    '<tool_call>{"name":"lookup","arguments":"{\\"n\\":1,\\"n\\":9}"}</tool_call>',
                    '<code>lookup(n=2)', '<tool_call>{"name":"lookup"'):
            with self.subTest(block=bad), self.assertRaises(ValueError):
                next(native(first + bad))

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


if __name__ == "__main__":
    unittest.main()
