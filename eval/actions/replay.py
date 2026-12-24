"""Replay fixed histories or live conversations over Realtime. One fresh connection per trial.

No function is ever executed.
"""
import argparse
from itertools import groupby
import json
import time
import urllib.request

from cases import offered, read, state_text
from score import HISTORY_SETS

TIMEOUT = 180


def carry_on(case, response, result):
    """The history that a live reply leaves, and a simulated result for each of its calls."""
    said, results = [], []
    for item in response["output"]:
        if item["type"] == "function_call":
            said.append({key: item[key] for key in ("type", "name", "arguments", "call_id")})
            results.append({"type": "function_call_output", "call_id": item["call_id"], "output": result})
        else:
            text = "".join(part["transcript"] for part in item["content"])
            if text.strip():
                said.append({"type": "message", "role": "assistant",
                             "content": [{"type": "output_text", "text": text}]})
    # A request must lead to a call, and the reply after its result to words alone.
    if response["status"] != "completed" or not said or bool(results) != bool(case["expect"]):
        raise ValueError(f"The conversation cannot go on after {case['id']}")
    return said, results


def before(case):
    """The conversation before the line under test. Paired and reports cases list turns and the app's state instead."""
    if "prefix" in case:
        return case["prefix"]
    turns = [(turn["role"], turn["text"]) for turn in case.get("history", [])]
    if case["state"]:
        turns.append(("user", "[context, not said by the user] " + state_text(case)))
    return [{"type": "message", "role": role, "content": [
        {"type": "output_text" if role == "assistant" else "input_text", "text": text}]} for role, text in turns]


def observed(output):
    """The calls and words of a paired or reports case, as the scorer reads them."""
    return {"calls": [item for item in output if item["type"] == "function_call"],
            "text": "".join(part["text"] for item in output if item["type"] == "message"
                            for part in item["content"] if part["type"] == "output_text")}


def trial(ws, data, turns, sample, decision_model):
    """Yield one result per turn. A fixed case is a single turn after its prefix."""
    deadline = time.monotonic() + TIMEOUT

    def receive(kind):
        while True:
            event = json.loads(ws.recv(timeout=max(0, deadline - time.monotonic())))
            if event["type"] == kind:
                return event
            # After response.created, a failed reply still ends in response.done.
            if event["type"] == "error" and kind != "response.done":
                raise ValueError(event["error"])

    def send(event, kind):
        ws.send(json.dumps(event))
        return receive(kind)

    if "session" in data:
        session, reply = data["session"], {}
    else:
        session, reply = {"max_output_tokens": 128}, {"output_modalities": ["text"], "max_output_tokens": 128}
    domain = data["domains"][turns[0]["domain"]]
    if "instructions" in domain:
        session["instructions"] = domain["instructions"]
    receive("session.created")
    updated = send({"type": "session.update", "session": {
        "type": "realtime", "tools": [], "tool_choice": "auto", **session,
        "decision_model": decision_model}}, "session.updated")
    if updated.get("decision_model_confirmed") is not True or updated["session"]["decision_model"] != decision_model:
        raise ValueError("The decision model setting was not confirmed")
    prefix = before(turns[0])
    for item in prefix:
        send({"type": "conversation.item.create", "item": item}, "conversation.item.created")
    tools = [dict(type="function", **tool) for tool in offered(data, turns[0])]
    send({"type": "session.update", "session": {"type": "realtime", "tools": tools, "tool_choice": "auto"}},
         "session.updated")
    for case in turns:
        response = dict(reply, metadata={"eval_case": case["id"], "eval_sample": str(sample)})
        asked = []
        if "line" in case:
            asked = [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": case["line"]}]}]
            response["input"] = asked
        created = send({"type": "response.create", "response": response}, "response.created")
        done = receive("response.done")
        yield {"status": done["response"]["status"], "response_id": created["response"]["id"], "done": done,
               "prefix": prefix}
        if case is turns[-1]:
            return
        said, results = carry_on(case, done["response"], data["result"])
        for item in results:
            send({"type": "conversation.item.create", "item": item}, "conversation.item.created")
        prefix = prefix + asked + said + results


def replay(connect, data, samples, decision_model):
    for _, turns in groupby(data["cases"], key=lambda case: case.get("conversation", case["id"])):
        turns = list(turns)
        for sample in range(samples):
            results = []
            try:
                with connect() as ws:
                    for result in trial(ws, data, turns, sample, decision_model):
                        results.append(result)
            except Exception as error:  # Any failure is an incomplete trial. Keep going, and never retry.
                results.append({"status": type(error).__name__, "error": str(error)})
            # Turns that a live conversation never reached have no row. The scorer counts them as missing.
            for case, result in zip(turns, results):
                if "state" in case and "done" in result:
                    result.update(observed(result["done"]["response"]["output"]))
                yield {"id": case["id"], "sample": sample, "stage": "proposal", "decision_model": decision_model,
                       **result}


def wait_until_idle(port):
    """The runner needs a moment to finish after a connection closes."""
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    deadline = time.monotonic() + 60
    while True:
        with opener.open(f"http://127.0.0.1:{port}/v1/capabilities", timeout=10) as response:
            state = json.load(response)["state"]
        if state == "idle":
            return
        if time.monotonic() >= deadline:
            raise TimeoutError(f"The server is still {state}")
        time.sleep(0.2)


def main():
    from websockets.sync.client import connect

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("out")
    parser.add_argument("--set", choices=(*HISTORY_SETS, "paired", "reports"), required=True)
    parser.add_argument("--samples", type=int, required=True)
    parser.add_argument("--decision-model", choices=("enabled", "disabled"), required=True)
    parser.add_argument("--build", required=True, help="app and runner revision, platform and backend")
    parser.add_argument("--model", required=True, help="language and decision models with their digests")
    parser.add_argument("--port", type=int, default=2682)
    args = parser.parse_args()
    if not args.build.strip() or not args.model.strip():
        parser.error("--build and --model must not be blank")

    def fresh():
        wait_until_idle(args.port)
        return connect(f"ws://127.0.0.1:{args.port}/v1/realtime", proxy=None)

    with open(args.out, "x", encoding="utf-8") as out:
        for row in replay(fresh, read(args.set), args.samples, args.decision_model):
            print(json.dumps(dict(row, build=args.build, model=args.model)), file=out, flush=True)
            print(row["id"], row["sample"], row["status"], row.get("error", ""))


if __name__ == "__main__":
    main()
