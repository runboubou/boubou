"""Replay fixed histories over Realtime. One fresh connection per trial. No function is ever executed."""
import argparse
import json
import time
import urllib.request

from cases import offered, read
from score import HISTORY_SETS

TIMEOUT = 180


def trial(ws, data, case, sample, decision_model):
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

    receive("session.created")
    updated = send({"type": "session.update", "session": {
        "type": "realtime", "tools": [], "tool_choice": "auto", "max_output_tokens": 128,
        "decision_model": decision_model}}, "session.updated")
    if updated.get("decision_model_confirmed") is not True or updated["session"]["decision_model"] != decision_model:
        raise ValueError("The decision model setting was not confirmed")
    for item in case["prefix"]:
        send({"type": "conversation.item.create", "item": item}, "conversation.item.created")
    tools = [dict(type="function", **tool) for tool in offered(data, case)]
    send({"type": "session.update", "session": {"type": "realtime", "tools": tools, "tool_choice": "auto"}},
         "session.updated")
    line = {"type": "message", "role": "user", "content": [{"type": "input_text", "text": case["line"]}]}
    created = send({"type": "response.create", "response": {
        "output_modalities": ["text"], "max_output_tokens": 128, "input": [line],
        "metadata": {"eval_case": case["id"], "eval_sample": str(sample)}}}, "response.created")
    done = receive("response.done")
    return {"status": done["response"]["status"], "response_id": created["response"]["id"], "done": done}


def replay(connect, data, samples, decision_model):
    for case in data["cases"]:
        for sample in range(samples):
            try:
                with connect() as ws:
                    result = trial(ws, data, case, sample, decision_model)
            except Exception as error:  # Any failure is an incomplete trial. Keep going, and never retry.
                result = {"status": type(error).__name__, "error": str(error)}
            yield {"id": case["id"], "sample": sample, "stage": "proposal", "decision_model": decision_model, **result}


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
    parser.add_argument("--set", choices=HISTORY_SETS, required=True)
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
