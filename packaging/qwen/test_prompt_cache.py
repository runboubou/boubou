"""What the Mac runner reads again for each reply. Uses MLX and a small random model with Qwen3.5's layers, no weights.

    <runner>/bin/python3 -I -B test_prompt_cache.py path/to/voice.py
"""

import gc
import logging
import runpy
import sys
import unittest
from pathlib import Path
from unittest.mock import patch

import mlx.core as mx
from mlx_lm.generate import generation_stream
from mlx_lm.models import olmo3, qwen3_5
from mlx_lm.tokenizer_utils import TokenizerWrapper
from speech_to_speech.LLM import language_model
from speech_to_speech.pipeline.transcript_logging import set_log_transcripts
from tokenizers import Tokenizer, decoders, models, pre_tokenizers, processors
from transformers import PreTrainedTokenizerFast

sys.path.insert(0, str(Path(__file__).resolve().parent))
from test_input_routes import PublicSession

voice = runpy.run_path(sys.argv.pop() if len(sys.argv) > 1 else str(Path(__file__).with_name("voice.py")))
KeptPrompt = voice["KeptPrompt"]
set_log_transcripts(True)  # Otherwise a failed reply logs only the type of its error. Nothing here is private.
stream_generate = language_model.mlx_stream_generate  # Before order_replies() wraps it.
START = "<|im_start|>"
# Like Qwen3.5's, it writes an empty thought into every reply since the last user message.
TEMPLATE = (
    "{% set last = namespace(user=0) %}"
    "{% for message in messages %}{% if message.role == 'user' %}{% set last.user = loop.index0 %}{% endif %}"
    "{% endfor %}"
    "{{ bos_token }}{% for message in messages %}<|im_start|>{{ 'user' if message.role == 'tool' else message.role }}\n"
    "{% if message.role == 'assistant' and loop.index0 > last.user %}<think>\n\n</think>\n\n{% endif %}"
    "{{ message.content }}"
    "{% for call in message.tool_calls or [] %}{{ call.function }}{% endfor %}<|im_end|>\n{% endfor %}"
    "{% if add_generation_prompt %}<|im_start|>assistant\n<think>\n\n</think>\n\n{% endif %}")
LOOKUP = {"type": "function", "name": "lookup", "parameters": {"type": "object", "properties": {}}}
SETTINGS = {"instructions": "Guard the gate.", "tools": [LOOKUP], "tool_choice": "auto", "output_modalities": ["text"],
            "context_budget": {"total_tokens": 8192}}


def qwen():
    """The packaged 4B model's configuration, with 4 of its 32 layers and small sizes."""
    model = qwen3_5.Model(qwen3_5.ModelArgs.from_dict({"model_type": "qwen3_5", "text_config": {
        "model_type": "qwen3_5_text", "num_hidden_layers": 4, "full_attention_interval": 4, "hidden_size": 64,
        "intermediate_size": 128, "num_attention_heads": 4, "num_key_value_heads": 1, "head_dim": 16,
        "linear_conv_kernel_dim": 4, "linear_num_key_heads": 2, "linear_num_value_heads": 4,
        "linear_key_head_dim": 32,  # The Metal kernel takes no less.
        "linear_value_head_dim": 16, "max_position_embeddings": 262_144,
        "rms_norm_eps": 1e-6, "tie_word_embeddings": True, "vocab_size": 260, "rope_parameters": {
            "mrope_interleaved": True, "mrope_section": [11, 11, 10], "rope_type": "default",
            "rope_theta": 10_000_000, "partial_rotary_factor": 0.25}}}))
    for layer in model.layers:
        if layer.is_linear:  # Random layers soon forget, which would hide a wrong state.
            layer.linear_attn.A_log = mx.full(layer.linear_attn.A_log.shape, -6.0)
    return model


def sliding():
    """A model whose attention forgets what is more than 64 tokens back."""
    return olmo3.Model(olmo3.ModelArgs(
        model_type="olmo3", hidden_size=64, num_hidden_layers=4, intermediate_size=128, num_attention_heads=4,
        rms_norm_eps=1e-6, vocab_size=260, max_position_embeddings=4096, sliding_window=64, rope_theta=10_000))


def byte_tokenizer(bos):
    """One token per byte, and one per special token. Like Llama's, a tokenizer with `bos` writes that one itself."""
    letters = sorted(pre_tokenizers.ByteLevel.alphabet())
    tokens = Tokenizer(models.BPE({letter: number for number, letter in enumerate(letters)}, []))
    tokens.pre_tokenizer, tokens.decoder = pre_tokenizers.ByteLevel(add_prefix_space=False), decoders.ByteLevel()
    special = {"bos_token": "<s>"} if bos else {}
    tokenizer = PreTrainedTokenizerFast(tokenizer_object=tokens, eos_token="<|im_end|>", chat_template=TEMPLATE,
                                        additional_special_tokens=[START], **special)
    if bos:
        tokenizer.backend_tokenizer.post_processor = processors.TemplateProcessing(
            single="<s> $A", special_tokens=[("<s>", tokenizer.bos_token_id)])
    return TokenizerWrapper(tokenizer)


class Counted:
    """Counts the tokens that a model reads. `at` runs once it has read `limit` more."""

    def __init__(self, model):
        self.model, self.args, self.layers = model, model.args, model.layers
        self.read, self.limit, self.at = 0, None, None
        if hasattr(model, "make_cache"):
            self.make_cache = model.make_cache
        if hasattr(model, "language_model"):
            self.language_model = model.language_model

    def __call__(self, tokens, **options):
        self.read += tokens.shape[1]
        if self.at is not None and self.read >= self.limit:
            at, self.at = self.at, None
            at()
        return self.model(tokens, **options)


class Handler(language_model.LanguageModelHandler):
    def _load_model(self, *args):
        self._mlx_generation_stream = language_model.mlx_lm_stream
        self.model, self.gen_kwargs = None, {}

    def warmup(self):
        pass


class Session(PublicSession):
    """A session of the pinned handler. The model really reads and answers, but a script chooses its words."""

    def __init__(self, build=qwen, bos=False):
        super().__init__(voice, Handler, LOOKUP)
        mx.random.seed(1)
        model = build()
        mx.eval(model.eval().parameters())  # As loaded for use, with the Mac's own kernels.
        self.model.model, self.model.tokenizer = Counted(model), byte_tokenizer(bos)
        self.keep, self.on_word, self.difference = self.generate, None, 0
        self.generate = self.compare
        gc.collect()  # An earlier session that goes only later would count as less than nothing.
        self.empty = mx.get_active_memory()

    def held(self):
        """The bytes of the kept cache."""
        return mx.get_active_memory() - self.empty

    def compact(self, snapshot):
        self.at_summary = self.held()
        return super().compact(snapshot)

    def tokens(self, model, tokenizer, prompt, *, max_tokens, logits_processors=None, **options):
        words = 'lookup": {}}' if logits_processors else self.written
        script = iter(tokenizer.encode(words, add_special_tokens=False))

        def choose(probabilities):
            if not self.words:
                self.read = model.read
            self.words.append((next(script, tokenizer.eos_token_id), probabilities[0]))
            return mx.array([self.words[-1][0]])

        for token in stream_generate(model, tokenizer, prompt, max_tokens=max_tokens, sampler=choose, **options):
            if self.on_word:
                self.on_word()
            yield token

    def compare(self, model, tokenizer, prompt, **options):
        """Compare each word's probabilities with a full read of the same prompt."""
        self.generated.append(prompt)
        self.read, model.read, self.words = None, 0, []
        try:
            yield from self.keep(model, tokenizer, prompt, **options)
        finally:
            self.prompt = tokenizer.encode(prompt, add_special_tokens=False)
            if self.words:
                chosen, seen = zip(*self.words)
                full = model.model(mx.array([self.prompt + list(chosen)]))[0, len(self.prompt) - 1:-1]
                full = full - mx.logsumexp(full, axis=-1, keepdims=True)
                self.difference = mx.abs(full - mx.stack(seen)).max().item()
                self.words = []
            # A Mac's GPU lets go of memory a moment after its result is there. held() must not count that.
            for stream in (generation_stream, mx.default_stream(mx.default_device())):
                mx.synchronize(stream)

    def freed(self, held=None):
        """Whether the kept cache is gone. A few small arrays can stay for the next reply."""
        held = self.held() if held is None else held
        assert held < self.peak / 10, f"{held} of {self.peak} bytes are left"
        return True

    def message(self, number):
        """Where a message of the last prompt starts, in tokens."""
        start = self.model.tokenizer.convert_tokens_to_ids(START)
        return [at for at, token in enumerate(self.prompt) if token == start][number]

    async def turn(self, *items, expected="completed", **response):
        await self.add(*items)
        self.generated.clear()
        self.scope.new_response()
        await self.send("response.create", "response.created", response=response)
        done = [event.response for event in self.answer() if event.type == "response.done"]
        assert [reply.status for reply in done] == ([expected] if expected else []), done
        calls = [item.call_id for reply in done for item in reply.output if item.type == "function_call"]
        self.call = calls[0] if calls else None


class LinkSession(Session):
    """A local game link, which drops its oldest turns when the budget is full."""
    LINK = True


class KeptCache(unittest.IsolatedAsyncioTestCase):
    async def talk(self, kind=Session, **options):
        """A session after two turns."""
        session = kind(**options)
        await session.update(**SETTINGS)
        await session.turn("Hello.")
        self.read_from(session, 0)
        await self.next(session, "Who is there?")
        session.peak = session.held()
        return session

    def read_from(self, session, start):
        self.assertEqual(session.read, len(session.prompt) - start)
        self.assertLess(session.difference, 0.01)

    async def next(self, session, *items, **response):
        """An ordinary turn reads what is new, and the message before it once more."""
        start = session.message(-2)
        await session.turn(*items, **response)
        self.read_from(session, start)

    async def test_a_turn_reads_only_what_is_new(self):
        for kind in (Session, LinkSession):
            with self.subTest(kind):
                session = await self.talk(kind)
                await self.next(session, "And now? Ça va, 日本語 🙂?")
                for state in ("open", "shut"):
                    await self.next(session, f"{session.STATE} {state}", "And now?", max_output_tokens=300)

    async def test_the_recurrent_state_must_go_back_too(self):
        def attention_only(kept, model, tokens):
            left = [None if layer.is_trimmable() else list(layer.state) for layer in kept.layers or []]
            done = go_back(kept, model, tokens)
            for layer, state in zip(kept.layers, left if done else []):
                if state is not None:
                    layer.state = state
            return done

        session, go_back = await self.talk(), KeptPrompt._go_back
        with patch.object(KeptPrompt, "_go_back", attention_only):
            await session.turn("And now?")
        self.assertGreater(session.difference, 0.1)

    async def test_a_reply_right_after_a_reply_keeps_the_history(self):
        session = await self.talk()
        for words in ((), (), ("And now?",)):
            await self.next(session, *words)

    async def test_changed_instructions_are_read_once(self):
        session = await self.talk()
        await session.update(instructions="Open the gate.")
        await session.turn("And now?")
        self.read_from(session, 0)
        await self.next(session, "And now?")

    async def test_a_dropped_turn_keeps_the_instructions(self):
        session = await self.talk(LinkSession)
        # The history is there already when these are read.
        await session.update(instructions="Open the gate.")
        await session.turn("And now?")
        await session.update(context_budget={"total_tokens": len(session.prompt) + session.REPLY + 100})
        await session.turn("z" * 100)
        self.assertNotIn("Hello.<|im_end|>\n<|im_start|>assistant", session.generated[0])
        self.read_from(session, session.message(1))
        await self.next(session, "And now?")

    async def test_a_stopped_reply_leaves_the_conversation(self):
        session = await self.talk()

        def stop():
            session.scope.cancel()
            session.service.handle_response_cancel(session.session)

        session.model.model.limit, session.model.model.at = 100, stop
        await session.turn("y" * 700, expected=None)
        self.assertIsNone(session.read)
        self.assertLess(session.model.model.read, 600)
        await self.next(session, "And now?")
        start, session.on_word = session.message(-2), stop
        await session.turn("Go on.", expected=None)
        self.read_from(session, start)
        session.on_word = None
        await self.next(session, "And now?")

    async def test_a_private_request_leaves_the_conversation(self):
        session = await self.talk()
        start = session.message(-2)
        room = [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Room 41."}]}]
        forced = {"tools": [LOOKUP], "tool_choice": "required"}
        for response in ({"conversation": "none", "input": room}, {"conversation": "none"}, forced):
            await session.turn(**response)
            self.read_from(session, 0)
        await session.result(session.call, "Open.")
        # Also a reply with its own settings.
        await session.turn(tools=[], tool_choice="none")
        self.read_from(session, 0)
        await session.turn("And now?")
        self.read_from(session, start)

    async def test_own_settings_every_time_are_kept_from_the_second_reply(self):
        session = await self.talk()
        for _ in range(2):
            await session.turn("And now?", instructions="Whisper.")
            self.read_from(session, 0)
        await self.next(session, "And now?", instructions="Whisper.")

    async def test_a_link_correction_leaves_the_conversation(self):
        session = await self.talk(LinkSession)
        start = session.message(-2)
        with patch.object(session.config.session, "instructions", "Correct the last reply."):
            await session.turn(metadata={"boubou_correction": "1"})
        self.read_from(session, 0)
        await session.turn("And now?")
        self.read_from(session, start)

    async def test_a_running_call_does_not_hide_the_history(self):
        session = await self.talk()
        session.written = "<tool_call>\n<function=lookup>\n</function>\n</tool_call>"
        await self.next(session, "Look it up.")
        session.written, call = "Hello.", session.call
        self.assertTrue(call)
        for number in range(3):
            start = session.message(-2)
            await session.turn("And now?")
            self.assertIn("Still running", session.generated[0].rsplit(START, 2)[1])
            self.read_from(session, start)
        await session.result(call, "Open.")
        await session.turn()
        await self.next(session, "And now?")

    async def test_a_chain_of_calls_does_not_hide_the_history(self):
        session = await self.talk()
        session.written = "<tool_call>\n<function=lookup>\n</function>\n</tool_call>"
        await self.next(session, "Look it up.")
        start = session.message(-2)
        for words in (session.written, "Hello."):
            session.written = words
            await session.result(session.call, "Open.")
            await self.next(session)
        await session.turn("And now?")
        # The opened thoughts are gone, so what follows the question is read again.
        self.assertEqual(session.generated[0].count("</think>"), 1)
        self.read_from(session, start)

    async def test_two_long_caches_never_exist_together(self):
        for response in ({"tools": [LOOKUP], "tool_choice": "required"}, {"tools": [], "tool_choice": "none"}):
            # A prompt is long from half the default budget. This makes every prompt here long.
            with self.subTest(response), patch.dict(KeptPrompt.read.__globals__, MLX_CONTEXT_TOKENS=200):
                session = await self.talk()
                held = []
                session.model.model.limit = 1
                session.model.model.at = lambda: held.append(session.held())
                await session.turn(**response)
                self.read_from(session, 0)
                self.assertTrue(session.freed(*held))
                self.assertTrue(session.freed())
                if session.call:
                    await session.result(session.call, "Open.")
                await session.turn("And now?")
                self.read_from(session, 0)
                await self.next(session, "And now?")

    async def test_nothing_is_left_for_the_next_session(self):
        for ended in (True, False):
            session = await self.talk()
            self.assertGreater(session.held(), 100_000)
            if ended:
                session.model.on_session_end()
                self.assertTrue(session.freed())
                self.assertEqual(mx.get_cache_memory(), 0)
            session.reconnect()
            await session.update(**SETTINGS)
            await session.turn("Hello.")
            self.read_from(session, 0)
            del session

    async def test_a_history_summary_frees_the_cache_first(self):
        session = await self.talk()
        session.model.compactor("history")
        self.assertTrue(session.freed(session.at_summary))
        await session.turn("And now?")
        self.read_from(session, 0)

    async def test_an_error_drops_the_cache(self):
        session = await self.talk()

        def fail():
            raise ValueError("No memory")

        for response in ({}, {"conversation": "none"}):
            session.model.model.limit, session.model.model.at = 1, fail
            await session.turn(expected="failed", **response)
            self.assertTrue(session.freed())
            await session.turn("And now?")
            self.read_from(session, 0)

    async def test_another_kind_of_cache_is_read_in_full(self):
        session = Session(sliding)
        for _ in range(4):
            await session.turn("Who is there?")
            self.read_from(session, 0)

    async def test_a_written_first_token_is_not_added_again(self):
        await self.talk(bos=True)


if __name__ == "__main__":
    logging.getLogger("asyncio").setLevel(logging.ERROR)  # It reports every reply here as slow.
    voice["disable_tool_prefetch"]()
    voice["end_input_on_request"]()
    voice["speak_by_sentence"]()
    unittest.main()
