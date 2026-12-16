"""Optional, local action routing. No model imports or work until a session opts in."""

import json
import math
import os
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

QUESTION = ("Question: Do the user's latest words ask the assistant to do one of these actions right now? "
            "Choose that action, or talk if they do not.\nOption:")
TALK = ("just reply in words: chatting, greeting, asking or answering a question, complaining, "
        "talking about plans or the past, or asking for something not listed here")


class Decider:
    """Score one turn with the pinned R2-S1 encoder. The first option is always private."""

    _cold = True

    def __init__(self, directory, device, *, gate):
        import torch
        from safetensors.torch import load_file
        from tokenizers import Tokenizer
        from transformers import AutoConfig, AutoModel

        path = Path(directory)
        settings = json.loads((path / "boubou.json").read_text(encoding="utf-8"))
        if settings["input_format"] != "boubou-action-v1" or settings["checkpoint"] != "R2-S1":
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

    def score(self, words, history, state, tools):
        gate = self.gate
        if not gate.acquire(blocking=False):
            raise TimeoutError("Decision model busy")
        try:
            pending = self.worker.submit(self._score, words, history, state, tools)
        except BaseException:
            gate.release()
            raise
        # CUDA can spend several seconds initializing on this worker's first call.
        timeout = 10 if self._cold and self.device == "cuda" else 5
        self._cold = False
        pending.add_done_callback(lambda _: gate.release())
        return pending.result(timeout=timeout)

    def _score(self, words, history, state, tools):
        """Share one prefix and question. No option sees any other option."""
        import torch

        if not words.strip() or len(tools) > 32:
            raise ValueError("Invalid action input")
        current = "user now: " + words
        if len(self.tokenizer.encode(current).ids) > self.context_limit:
            raise ValueError("Action input too long")
        context = [current]
        if history:
            context.append("earlier: " + " | ".join(role + ": " + text for role, text in history))
        if state:
            context.append("state: " + json.dumps(state, sort_keys=True, separators=(",", ":")))
        ids = self.tokenizer.encode("\n".join(context)).ids[:self.context_limit]
        groups = [0] * len(ids) + [1] * len(self.question)
        ids += self.question
        positions = list(range(len(ids)))
        start = len(ids)
        spans = []
        options = [TALK] + [t["name"] + ": " + (t.get("description") or "") for t in tools]
        for index, option in enumerate(options, 2):
            tokens = self.tokenizer.encode(" " + option, add_special_tokens=False).ids
            if len(tokens) > self.option_limit:
                raise ValueError("Action description too long")
            tokens.append(self.tokenizer.token_to_id("[SEP]"))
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
            scores = self.net.scorer(pooled).squeeze(-1).float()
            probability, best = torch.stack((1 - scores.softmax(-1)[0], scores[1:].argmax())).tolist()
        if not math.isfinite(probability):
            raise ValueError("Invalid action score")
        return probability, int(best)
