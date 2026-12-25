"""Optional, local action routing. No model imports or work until a session opts in."""

import json
import math
import os
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

QUESTION = ("Question: Do the user's latest words ask the assistant to do one of these actions right now? "
            "Choose that action, or talk if they do not.\nOption:")
TALK = ("just reply in words: chatting, greeting, asking or answering a question, complaining, "
        "talking about plans or the past, or asking for something not listed here")


class DescriptionTooLong(ValueError):
    app_error = "invalid_value", "response.tools"

    def __init__(self, tool, tokens, limit):
        super().__init__(f'The name and description of the tool "{tool}" take {tokens} tokens, but the decision '
                         f"model reads at most {limit}. Shorten the name or description.")


class MessageTooLong(ValueError):
    app_error = "invalid_value", "response.input"

    def __init__(self, tokens, limit):
        super().__init__(f"The latest message takes {tokens} tokens, but the decision model reads at most {limit}. "
                         'Send a shorter message, or set tool_choice to one function or "none".')


class Decider:
    """Score one turn with the host's pinned encoder. The first option is always private."""

    _cold = True

    def __init__(self, directory, device, *, gate):
        import torch
        from safetensors.torch import load_file
        from tokenizers import Tokenizer
        from transformers import AutoConfig, AutoModel

        path = Path(directory)
        settings = json.loads((path / "boubou.json").read_text(encoding="utf-8"))
        # A host from before R3-S3 still provides R2-S1. Each checkpoint brings its own threshold.
        if settings["input_format"] != "boubou-action-v1" or settings["checkpoint"] not in ("R2-S1", "R3-S3"):
            raise ValueError("Unsupported action model")
        self.threshold = settings["threshold"]
        self.context_limit = settings["context_tokens"]
        self.option_limit = settings["option_tokens"]
        self.tokenizer = Tokenizer.from_file(str(path / "tokenizer.json"))
        self.question = self.tokenizer.encode(QUESTION, add_special_tokens=False).ids
        config = AutoConfig.from_pretrained(path, local_files_only=True)
        self.window = config.sliding_window
        with torch.random.fork_rng(devices=[]):
            net = torch.nn.Module()
            net.backbone = AutoModel.from_config(config)
            net.scorer = torch.nn.Linear(config.hidden_size, 1)
        net.load_state_dict(load_file(path / "model.safetensors"), strict=True)
        self.device = device
        self.net = net.eval().to(device=device, dtype=torch.float16 if device == "cuda" else torch.float32)

        def setup():
            # T1 gives speech one CPU thread. Set OpenMP on this scoring thread only.
            if device == "cpu":
                torch.set_num_threads(min(8, os.cpu_count() or 1))

        self.worker = ThreadPoolExecutor(max_workers=1, thread_name_prefix="action", initializer=setup)
        self.gate = gate

    def score(self, words, history, state, tools, cancelled=lambda: False):
        gate = self.gate
        if not gate.acquire(blocking=False):
            raise TimeoutError("Decision model busy")
        # CUDA can spend several seconds initializing on this worker's first call.
        timeout = 10 if self._cold and self.device == "cuda" else 5
        try:
            pending = self.worker.submit(self._score, words, history, state, tools, time.monotonic() + timeout,
                                         cancelled)
        except BaseException:
            gate.release()
            raise
        self._cold = False
        pending.add_done_callback(lambda _: gate.release())
        return pending.result(timeout=timeout)

    def _score(self, words, history, state, tools, deadline, cancelled):
        """Share one prefix and question. No option sees any other option."""
        import torch

        if not words.strip() or not tools:
            raise ValueError("Invalid action input")
        current = "user now: " + words
        tokens = len(self.tokenizer.encode(current).ids)
        if tokens > self.context_limit:
            raise MessageTooLong(tokens, self.context_limit)
        context = [current]
        if history:
            context.append("earlier: " + " | ".join(role + ": " + text for role, text in history))
        if state:
            context.append("state: " + json.dumps(state, sort_keys=True, separators=(",", ":")))
        context = self.tokenizer.encode("\n".join(context)).ids[:self.context_limit]
        # Bound the quadratic attention masks by packed tokens. All options share
        # the same prefix and reset positions, so only the final softmax is global.
        # Check every option before scoring, so a slow batch cannot hide one that is too long.
        batches, size = [[]], 0
        for tool in [None, *tools]:
            option = TALK if tool is None else tool["name"] + ": " + (tool.get("description") or "")
            tokens = self.tokenizer.encode(" " + option, add_special_tokens=False).ids
            if len(tokens) > self.option_limit:
                raise DescriptionTooLong(tool["name"], len(tokens), self.option_limit)
            tokens.append(self.tokenizer.token_to_id("[SEP]"))
            if batches[-1] and size + len(tokens) > 2048:
                batches.append([])
                size = 0
            batches[-1].append(tokens)
            size += len(tokens)
        scores = []
        for batch in batches:
            if time.monotonic() >= deadline:
                raise TimeoutError("Decision deadline expired")
            if cancelled():
                raise RuntimeError("Decision cancelled")
            scores.append(self._logits(context, batch))
        scores = torch.cat(scores)
        probability, best = torch.stack((1 - scores.softmax(-1)[0], scores[1:].argmax())).tolist()
        if not math.isfinite(probability):
            raise ValueError("Invalid action score")
        return probability, int(best)

    def _logits(self, context, batch):
        import torch

        ids = context + self.question
        groups = [0] * len(context) + [1] * len(self.question)
        positions = list(range(len(ids)))
        start = len(ids)
        spans = []
        for index, tokens in enumerate(batch, 2):
            spans.append(slice(len(ids), len(ids) + len(tokens)))
            ids += tokens
            positions.extend(range(start, start + len(tokens)))
            groups.extend([index] * len(tokens))
        # MPS compiles graphs per sequence length. Keep padding out of all real attention.
        if self.device == "mps":
            padding = -len(ids) % 384
            ids.extend([0] * padding)
            positions.extend([0] * padding)
            groups.extend([-1] * padding)
        with torch.inference_mode():
            ids, positions, groups = (torch.tensor([x], device=self.device) for x in (ids, positions, groups))
            query, key = groups[:, :, None], groups[:, None, :]
            allowed = (key == 0) | ((key == 1) & (query != 0)) | (key == query)
            local = (positions[:, :, None] - positions[:, None, :]).abs() <= self.window
            masks = {"full_attention": allowed[:, None], "sliding_attention": (allowed & local)[:, None]}
            hidden = self.net.backbone(input_ids=ids, position_ids=positions, attention_mask=masks).last_hidden_state
            pooled = torch.stack([hidden[0, span].mean(0) for span in spans])
            return self.net.scorer(pooled).squeeze(-1).float()
