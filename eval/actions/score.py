"""Count every scheduled trial at one stage. Never infer an effect from a tool call."""
import argparse
from collections import defaultdict
import json
import math

from cases import read

NEGATIVES = {"chat", "trap", "unavailable"}
STAGES = ("route", "generated", "proposal", "effect")
HISTORY_SETS = ("history", "lantern", "lantern_live")
HISTORY_STAGES = ("route", "proposal")
RUN_FIELDS = ("decision_model", "build", "model")
HISTORY_FIELDS = {
    "route": (*RUN_FIELDS, "route", "score", "threshold", "checkpoint"),
    "proposal": (*RUN_FIELDS, "response_id", "done", "asked_about"),
}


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
        # A reports case fixes the function, not its arguments.
        if not route and "situation" not in case:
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


def nonblank(value):
    return isinstance(value, str) and bool(value.strip())


def finite(value):
    return type(value) is int or (type(value) is float and math.isfinite(value))


def finite_json_number(value):
    number = float(value)
    if not math.isfinite(number):
        raise ValueError(f"non-finite JSON number: {value}")
    return number


def history_evidence(case, row, stage):
    complete = row.get("status") == "completed"
    if stage == "route":
        if (complete and "route" in row and (row["route"] is None or row["route"] in case["offered"])
                and finite(row.get("score")) and finite(row.get("threshold"))
                and nonblank(row.get("checkpoint"))):
            return row
        return {}

    response_id = row.get("response_id")
    done = row.get("done")
    if not nonblank(response_id) or not isinstance(done, dict) or done.get("type") != "response.done":
        return {}
    response = done.get("response")
    if not isinstance(response, dict) or response.get("id") != response_id or response.get("status") != "completed":
        return {}

    output = response.get("output")
    if not isinstance(output, list):
        return {}
    # A live turn is spoken, and its row records the history that led to it.
    live = "conversation" in case
    prefix = row.get("prefix", []) if live else case["prefix"]
    part_type, words = ("output_audio", "transcript") if live else ("output_text", "text")
    prefix_calls = {item["call_id"] for item in prefix if item["type"] == "function_call"}
    seen_items = set()
    call_groups = defaultdict(list)
    text = []
    for item in output:
        if not isinstance(item, dict) or item.get("status") != "completed":
            complete = False
            continue
        item_id = item.get("id")
        # Item identity affects completeness, not whether a completed call was observed.
        if nonblank(item_id):
            complete &= item_id not in seen_items
            seen_items.add(item_id)
        else:
            complete = False

        if item.get("type") == "function_call":
            call_id = item.get("call_id")
            if not nonblank(call_id) or call_id in prefix_calls or not nonblank(item.get("name")):
                complete = False
                continue
            call_groups[call_id].append(item)
            # Count the observed call even if its arguments cannot be scored.
            try:
                args = item.get("arguments")
                complete &= isinstance(args, str) and isinstance(
                    json.loads(args, object_pairs_hook=unique, parse_float=finite_json_number,
                               parse_constant=finite_json_number), dict)
            except ValueError:
                complete = False
        elif item.get("type") == "message" and item.get("role") == "assistant":
            content = item.get("content")
            if not isinstance(content, list) or not content:
                complete = False
                continue
            for part in content:
                if (isinstance(part, dict) and part.get("type") == part_type
                        and isinstance(part.get(words), str)):
                    text.append(part[words])
                else:
                    complete = False
        else:
            complete = False

    calls = []
    for call_id, items in call_groups.items():
        if len(items) == 1:
            calls.append(items[0])
        else:
            complete = False
            names = {item["name"] for item in items}
            # One observed call per ID; a name conflict is always a wrong function.
            name = names.pop() if len(names) == 1 else None
            calls.append(dict(call_id=call_id, status="completed", name=name))
    return dict(status="completed" if complete else "incomplete", calls=calls, text="".join(text),
                asked_about=row.get("asked_about"))


def wilson(k, n):
    z, p = 1.96, k / n
    center = (p + z * z / (2 * n)) / (1 + z * z / n)
    half = z * math.sqrt(p * (1 - p) / n + z * z / (4 * n * n)) / (1 + z * z / n)
    return max(0, center - half), min(1, center + half)


def score(cases, rows, stage, samples, *, history_observations=None):
    if history_observations is not None and stage not in HISTORY_STAGES:
        raise ValueError(f"history does not support {stage}")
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
            if history_observations is not None:
                metrics = dict(measure(case, history_evidence(case, row, stage), stage))
                history_observations.append(dict(
                    id=case["id"], sample=sample, kind=case["kind"], status=row.get("status", "missing"),
                    **{field: row[field] for field in HISTORY_FIELDS[stage] if field in row},
                    metrics=metrics,
                ))
                metrics = metrics.items()
            else:
                metrics = measure(case, row, stage)
            for metric, hit in metrics:
                for group in ("all", case["domain"], *([case["situation"]] if "situation" in case else [])):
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
    parser.add_argument("--set", choices=("b", "paired", "reports", *HISTORY_SETS), default="b")
    parser.add_argument("--samples", type=int, required=True)
    args = parser.parse_args()
    history = args.set in HISTORY_SETS
    if (history or args.set == "reports") and args.stage not in HISTORY_STAGES:
        parser.error(f"--set {args.set} supports only route and proposal")
    cases = read(args.set)["cases"]
    number_hooks = dict(parse_float=finite_json_number, parse_constant=finite_json_number) if history else {}
    with open(args.file, encoding="utf-8") as f:
        rows = [json.loads(line, object_pairs_hook=unique, **number_hooks) for line in f]
    if args.stage == "route" and not history:
        # The calibration pass writes A immediately before B.
        calibration = read("a")["cases"]
        if [r["id"] for r in rows[:len(calibration)]] == [c["id"] for c in calibration]:
            rows = rows[len(calibration):]
    observations = [] if history else None
    counts = score(cases, rows, args.stage, args.samples, history_observations=observations)
    for domain, group in counts.items():
        print(domain)
        for name, (k, n) in group.items():
            low, high = wilson(k, n)
            print(f"  {name:22} {k:4}/{n:<4} {k / n:6.1%} [{low:.1%}, {high:.1%}]")
    if observations is not None:
        print("observations")
        for observation in observations:
            print(json.dumps(observation, ensure_ascii=False))


if __name__ == "__main__":
    main()
