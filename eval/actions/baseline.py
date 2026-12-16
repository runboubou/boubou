"""Measure native calls, not just the first token. Use a dedicated loopback llama-server."""
import argparse
import json
import time
import urllib.request

from cases import offered, read, state_text


def request(data, frame, case, seed):
    domain = case["domain"]
    instructions = frame["companion"] if domain == "companion" else data["domains"][domain]["instructions"]
    system = frame["header"] + instructions.strip() + "\n\n## Voice Rules\n" + frame["rules"]

    def message(role, text):
        return {"type": "message", "role": role, "content": [{"type": "input_text", "text": text}]}

    items = [message("system", system)]
    for i, turn in enumerate(case.get("history", [])):
        if turn["role"] == "assistant":
            items.append({"type": "message", "role": "assistant", "id": f"msg_h{i}", "status": "completed",
                          "content": [{"type": "output_text", "text": turn["text"], "annotations": []}]})
        else:
            items.append(message("user", turn["text"]))
    if case["state"]:
        items.append(message("user", "[context, not said by the user] " + state_text(case)))
    items.append(message("user", case["line"]))
    tools = [dict(type="function", **tool) for tool in offered(data, case)]
    return {"model": "qwen", "input": items, "tools": json.loads(json.dumps(tools, sort_keys=True)),
            "reasoning": {"effort": "none"}, "stream": False, "seed": seed}


def generate(opener, url, body):
    req = urllib.request.Request(url, data=json.dumps(body).encode(), headers={"Content-Type": "application/json"})
    try:
        with opener.open(req, timeout=30) as response:
            answer = json.load(response)
        output = answer["output"]
        calls = [item for item in output if item["type"] == "function_call"]
        text = "".join(part["text"] for item in output if item["type"] == "message"
                       for part in item["content"] if part["type"] == "output_text")
        return {"status": answer["status"], "calls": calls, "text": text}
    except (OSError, ValueError, KeyError, TypeError) as error:
        return {"status": type(error).__name__, "calls": []}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("out")
    parser.add_argument("--port", type=int, default=19305)
    parser.add_argument("--seed", type=int, required=True)
    parser.add_argument("--samples", type=int, default=5)
    args = parser.parse_args()
    url = f"http://127.0.0.1:{args.port}/v1/responses"
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    data, frame = read("b"), read("frame")
    with open(args.out, "x", encoding="utf-8") as out:
        for i, case in enumerate(data["cases"]):
            for sample in range(args.samples):
                seed = args.seed + i * args.samples + sample
                body = request(data, frame, case, seed)
                start = time.perf_counter()
                result = generate(opener, url, body)
                row = {"id": case["id"], "sample": sample, "stage": "generated", "seed": seed,
                       "seconds": time.perf_counter() - start, **result}
                print(json.dumps(row), file=out, flush=True)


if __name__ == "__main__":
    main()
