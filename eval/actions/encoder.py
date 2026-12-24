"""Reference implementation of the R2-S1 and R3-S3 training and routing experiments (CUDA).

Both use this recipe. R2-S1 is seed 1 on the 6,156 older cases, R3-S3 is seed 3 on all of train.json. See README.md.
"""
import argparse
import hashlib
import json
import math
from pathlib import Path
import random
import shutil

from cases import offered, read, state_text

DEV = {"drone_controller", "strategy_advisor", "camera", "lab_arm"}
QUESTION = ("Question: Do the user's latest words ask the assistant to do one of these actions right now? "
            "Choose that action, or talk if they do not.\nOption:")
TALK = ("just reply in words: chatting, greeting, asking or answering a question, complaining, "
        "talking about plans or the past, or asking for something not listed here")
BASE = "ef09f0a1f2490512e69e56af9870fecfbfe321bccf18fb46427e511193ec1c1b"
METADATA = {
    "config.json": "ad4aea7de52c29bd84ebc764d89e3c9df22f96faeff0fb166b19952d680d17a1",
    "decider_config.json": "90197af5fe26fa786c1c8de17af79db8b3d73ba321b0bb34a292897a48e2d531",
    "tokenizer.json": "28c5e078e4c52aa37cf0e6de1a212878f3dbd58dd1c70466298efe0b6b86db35",
    "tokenizer_config.json": "a137ba535c8e4b1666cc6208745d354a39282568eab113ce9c653686f616c898",
}


def context(case):
    lines = ["user now: " + case["line"]]
    if case.get("history"):
        lines.append("earlier: " + " | ".join(t["role"] + ": " + t["text"] for t in case["history"]))
    if case["state"]:
        lines.append("state: " + state_text(case))
    return "\n".join(lines)


def options(data, case):
    return [TALK] + [t["name"] + ": " + t["description"] for t in offered(data, case)]


def target(case):
    # 'talk' is a label in this training file only. Inference always uses position zero.
    matches = [name in case["expect"] for name in ["talk", *case["offered"]]]
    return [int(b) / sum(matches) for b in matches]


def digest(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


class Encoder:
    def __init__(self, path):
        import torch
        from safetensors.torch import load_file
        from transformers import AutoConfig, AutoModel, AutoTokenizer

        for name, expected in METADATA.items():
            if digest(path / name) != expected:
                raise ValueError(f"unexpected {name}")
        self.tokenizer = AutoTokenizer.from_pretrained(path, local_files_only=True)
        self.question = self.tokenizer(QUESTION, add_special_tokens=False)["input_ids"]
        config = AutoConfig.from_pretrained(path, local_files_only=True)
        net = torch.nn.Module()
        net.backbone = AutoModel.from_config(config)
        net.drop = torch.nn.Dropout(0.1)
        net.scorer = torch.nn.Linear(config.hidden_size, 1)
        net.load_state_dict(load_file(path / "model.safetensors"))
        self.window = getattr(config, "sliding_window", None)
        self.net = net.to("cuda")

    def encode(self, text, choices):
        prefix = self.tokenizer(text)["input_ids"][:256]
        rows = []
        for choice in choices:
            tokens = self.tokenizer(" " + choice, add_special_tokens=False)["input_ids"][:64]
            tokens.append(self.tokenizer.sep_token_id)
            ids = prefix + self.question + tokens
            parts = [0] * len(prefix) + [1] * len(self.question) + [2] * len(tokens)
            rows.append((ids, parts))
        return rows

    def logits(self, batch):
        import torch
        # One row per option. No leakage from an option into its question or state.
        width = max(len(ids) for rows in batch for ids, _ in rows)
        ids, parts, positions = [], [], []
        for rows in batch:
            for tokens, tags in rows:
                pad = width - len(tokens)
                ids.append(tokens + [self.tokenizer.pad_token_id] * pad)
                parts.append(tags + [-1] * pad)
                positions.append(list(range(len(tokens))) + [0] * pad)
        ids, parts, positions = (torch.tensor(x, device="cuda") for x in (ids, parts, positions))
        query, key = parts[:, :, None], parts[:, None, :]
        allowed = ((key >= 0) & (key <= query)) | torch.eye(width, dtype=torch.bool, device="cuda")
        masks = {"full_attention": allowed[:, None]}
        if self.window is not None:
            near = (positions[:, :, None] - positions[:, None, :]).abs() <= self.window
            masks["sliding_attention"] = (allowed & near)[:, None]
        hidden = self.net.backbone(input_ids=ids, position_ids=positions, attention_mask=masks).last_hidden_state
        selected = (parts == 2).unsqueeze(-1).to(hidden.dtype)
        pooled = (hidden * selected).sum(1) / selected.sum(1)
        scores = self.net.scorer(self.net.drop(pooled)).squeeze(-1)
        return scores.split([len(rows) for rows in batch])


def train(encoder, source, out):
    import torch
    from safetensors.torch import save_file

    data = read("train")
    train_rows, dev = [], []
    for case in data["cases"]:
        if case["offered"]:
            rows = dev if case["domain"] in DEV else train_rows
            rows.append((encoder.encode(context(case), options(data, case)), target(case)))
    out.mkdir()
    optimizer = torch.optim.AdamW(encoder.net.parameters(), lr=2e-5, weight_decay=0.01)
    steps = 4 * math.ceil(len(train_rows) / 8)
    scheduler = torch.optim.lr_scheduler.LambdaLR(
        optimizer, lambda step: min(1.0, step / (steps // 10)) * ((steps - step) / steps))

    def loss(chunk):
        scores = encoder.logits([x for x, _ in chunk])
        return sum(-(torch.tensor(y, device="cuda") * z.float().log_softmax(-1)).sum()
                   for (_, y), z in zip(chunk, scores))

    # Both checkpoints measured the initial loss before training. Dropout here advances its RNG.
    with torch.inference_mode():
        initial = sum(float(loss(dev[i:i + 8])) for i in range(0, len(dev), 8)) / len(dev)
    print(f"epoch=0 dev_loss={initial:.8f}", flush=True)
    best = math.inf
    for epoch in range(1, 5):
        encoder.net.train()
        random.shuffle(train_rows)
        for i in range(0, len(train_rows), 8):
            chunk = train_rows[i:i + 8]
            with torch.autocast("cuda", dtype=torch.bfloat16):
                batch_loss = loss(chunk) / len(chunk)
            optimizer.zero_grad()
            batch_loss.backward()
            torch.nn.utils.clip_grad_norm_(encoder.net.parameters(), 1.0)
            optimizer.step()
            scheduler.step()
        encoder.net.eval()
        with torch.inference_mode():
            mean = sum(float(loss(dev[i:i + 8])) for i in range(0, len(dev), 8)) / len(dev)
        print(f"epoch={epoch} dev_loss={mean:.8f}", flush=True)
        if mean < best:
            best = mean
            save_file({k: v.contiguous() for k, v in encoder.net.state_dict().items()}, out / "model.safetensors")
    for name in METADATA:
        shutil.copyfile(source / name, out / name)
    print("weights", digest(out / "model.safetensors"))


def threshold(cases, predictions):
    # Reproduce the original A objective. Its wrong-tool term uses *all* requests.
    def cost(t):
        errors = requests = calls = negatives = 0
        for case, (score, name) in zip(cases, predictions, strict=True):
            if case["kind"] == "request":
                requests += 1
                errors += score < t or name not in case["expect"]
            elif case["kind"] in ("chat", "trap", "unavailable"):
                negatives += 1
                calls += score >= t
        return errors / requests + calls / negatives, abs(t - 0.5)

    return min((n / 100 for n in range(5, 100)), key=cost)


def evaluate(encoder, checkpoint, out, scored):
    import torch

    encoder.net.eval()
    with torch.inference_mode(), out.open("x", encoding="utf-8") as stream:
        for split in ("a", scored):
            data = read(split)
            decisions = []
            for case in data["cases"]:
                rows = encoder.encode(context(case), options(data, case))
                probs = encoder.logits([rows])[0].float().softmax(-1).tolist()
                actions = case["offered"]
                index = max(range(len(actions)), key=lambda i: probs[i + 1]) if actions else None
                decisions.append((1 - probs[0], actions[index] if actions else None))
            if split == "a":
                tau = threshold(data["cases"], decisions)
                print(f"threshold={tau} checkpoint={checkpoint}", flush=True)
            for case, (score, name) in zip(data["cases"], decisions):
                row = {"id": case["id"], "sample": 0, "stage": "route", "status": "completed",
                       "route": name if score >= tau else None, "score": score, "threshold": tau,
                       "checkpoint": checkpoint}
                print(json.dumps(row), file=stream)


def main():
    import torch
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=("train", "evaluate"))
    parser.add_argument("model", type=Path)
    parser.add_argument("out", type=Path)
    parser.add_argument("--seed", type=int, default=1, help="for train")
    parser.add_argument("--set", choices=("b", "reports"), default="b", help="for evaluate, after A")
    args = parser.parse_args()
    random.seed(args.seed)
    torch.manual_seed(args.seed)
    torch.backends.cuda.matmul.allow_tf32 = args.mode == "train"
    checkpoint = digest(args.model / "model.safetensors")
    if args.mode == "train" and checkpoint != BASE:
        parser.error("expected tasksource-decider-nano at 2c7c01f")
    encoder = Encoder(args.model)
    if args.mode == "train":
        train(encoder, args.model, args.out)
    else:
        evaluate(encoder, checkpoint, args.out, args.set)


if __name__ == "__main__":
    main()
