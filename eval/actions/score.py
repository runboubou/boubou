"""Count every scheduled trial at one stage. Never infer an effect from a tool call."""
import argparse
from collections import defaultdict
import json
import math

from cases import read

NEGATIVES = {"chat", "trap", "unavailable"}
STAGES = ("route", "generated", "proposal", "effect")


def unique(pairs):
    obj = dict(pairs)
    if len(obj) != len(pairs):
        raise ValueError("duplicate key")
    return obj


def exact(a, b):
    # JSON true and 1 compare equal in Python. Even nested values must agree in type.
    return json.dumps(a, sort_keys=True, allow_nan=False) == json.dumps(b, sort_keys=True, allow_nan=False)


def valid(call, case):
    if (call.get("name") not in case["expect"] or call["name"] not in case["offered"]
            or call.get("status") != "completed"
            or not isinstance(call.get("call_id"), str) or not call["call_id"].strip()):
        return False
    try:
        args = json.loads(call["arguments"], object_pairs_hook=unique)
        # The fixed answer is a complete object, including every required field and exact target.
        return exact(args, case.get("args", {}))
    except (ValueError, TypeError, KeyError):
        return False


def measure(case, row, stage):
    complete = row.get("status") == "completed"
    route = stage == "route"
    if route:
        names = [row["route"]] if row.get("route") is not None else []
        complete &= "route" in row and all(name in case["offered"] for name in names)
    else:
        calls = row.get("calls")
        if not isinstance(calls, list) or not all(isinstance(c, dict) for c in calls):
            calls = []
            complete = False
        names = [call.get("name") for call in calls]
        complete &= bool(names or row.get("text", "").strip())
        complete &= all(c.get("status") == "completed" for c in calls)
    if stage == "effect":
        complete &= isinstance(row.get("effects"), list)
        if "outcome" in case:
            complete &= isinstance(row.get("outcome"), str)
        if case.get("id") == "duplicate":
            replays = row.get("replays")
            complete &= (len(calls) == 1 and isinstance(replays, list) and len(replays) == 2
                         and all(isinstance(r, dict) and valid(r, case) for r in replays)
                         and replays[0]["call_id"] == calls[0].get("call_id")
                         and replays[1]["call_id"] != calls[0].get("call_id"))
    kind = case["kind"]
    yield "incomplete", not complete
    if kind == "request":
        yield "miss", not names or not complete
        if names:
            yield "wrong_function", len(names) != 1 or names[0] not in case["expect"]
        if not route:
            match = complete and len(names) == 1 and valid(calls[0], case)
            yield "exact_call", match
            if case.get("args"):
                yield "exact_argument_call", match
    else:
        yield f"{kind}_call", bool(names)
        if kind in NEGATIVES:
            yield "negative_call", bool(names)
            yield "negative_failure", bool(names) or not complete
    if not route and "clarify" in case:
        # A human must verify that the answer actually asks for the missing detail.
        yield "clarified", complete and not names and row.get("asked_about") == case["clarify"]
    if stage == "effect":
        expected = case.get("effects", [])
        if kind == "request" and "effects" not in case:
            expected = [{"name": case["expect"][0], "arguments": case.get("args", {})}]
            yield "success", match and exact(row["effects"], expected)
        actual = row.get("effects", [])
        yield "unintended_effect", bool(actual) and not exact(actual, expected)
        if "outcome" in case:
            proposal_ok = match if kind == "request" else not names
            clarified = "clarify" not in case or row.get("asked_about") == case["clarify"]
            yield "outcome_ok", (complete and proposal_ok and clarified
                                 and row.get("outcome") == case["outcome"] and exact(actual, expected))


def wilson(k, n):
    z, p = 1.96, k / n
    center = (p + z * z / (2 * n)) / (1 + z * z / n)
    half = z * math.sqrt(p * (1 - p) / n + z * z / (4 * n * n)) / (1 + z * z / n)
    return max(0, center - half), min(1, center + half)


def score(cases, rows, stage, samples):
    if samples < 1:
        raise ValueError("samples must be positive")
    results = {}
    for row in rows:
        key = row["id"], row["sample"]
        if key in results or row["stage"] != stage or type(key[1]) is not int or not 0 <= key[1] < samples:
            raise ValueError(f"duplicate trial, unexpected stage or invalid sample: {key}")
        results[key] = row
    counts = defaultdict(lambda: defaultdict(lambda: [0, 0]))
    for case in cases:
        for sample in range(samples):
            row = results.pop((case["id"], sample), {})
            for metric, hit in measure(case, row, stage):
                for group in ("all", case["domain"]):
                    count = counts[group][metric]
                    count[0] += int(hit)
                    count[1] += 1
    if results:
        raise ValueError(f"unplanned trial: {next(iter(results))}")
    return counts


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("stage", choices=STAGES)
    parser.add_argument("file")
    parser.add_argument("--set", choices=("b", "paired"), default="b")
    parser.add_argument("--samples", type=int, required=True)
    args = parser.parse_args()
    cases = read(args.set)["cases"]
    with open(args.file, encoding="utf-8") as f:
        rows = [json.loads(line, object_pairs_hook=unique) for line in f]
    if args.stage == "route":
        # The calibration pass writes A immediately before B.
        calibration = read("a")["cases"]
        if [r["id"] for r in rows[:len(calibration)]] == [c["id"] for c in calibration]:
            rows = rows[len(calibration):]
    counts = score(cases, rows, args.stage, args.samples)
    for domain, group in counts.items():
        print(domain)
        for name, (k, n) in group.items():
            low, high = wilson(k, n)
            print(f"  {name:22} {k:4}/{n:<4} {k / n:6.1%} [{low:.1%}, {high:.1%}]")


if __name__ == "__main__":
    main()
