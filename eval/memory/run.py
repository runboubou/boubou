"""Send every memory update of both versions to a running server. One fresh connection per request."""
import argparse
import json
from pathlib import Path
import runpy
import subprocess
import sys
import time

from old import Old

ROOT = Path(__file__).resolve().parent
sys.path.append(str(ROOT.parent / "actions"))
from replay import wait_until_idle  # noqa: E402

SAMPLES = 3
TIMEOUT = 180


def read():
    return json.loads((ROOT / "sessions.json").read_text(encoding="utf-8"))


def load(file):
    """The class New in `file`, once it passes its own check, and the revision of the checkout that holds it."""
    New = runpy.run_path(file)["New"]
    New.check()
    file = Path(file).resolve()
    # `describe` says nothing about a file that git does not track.
    subprocess.run(["git", "-C", file.parent, "ls-files", "--error-unmatch", file.name], check=True,
                   capture_output=True)
    revision = subprocess.run(["git", "-C", file.parent, "describe", "--always", "--dirty",
                               "--abbrev=40", "--exclude=*"], check=True, capture_output=True, text=True)
    return New, revision.stdout.strip()


def generate(connect, instructions, text):
    """The request that BouBou sends for a mailbox `ask`. Both versions get the same settings."""
    deadline = time.monotonic() + TIMEOUT
    answer = ""
    start = time.monotonic()
    try:
        with connect() as ws:
            def receive():
                return json.loads(ws.recv(timeout=max(0, deadline - time.monotonic())))

            while receive()["type"] != "session.created":
                pass
            start = time.monotonic()
            ws.send(json.dumps({"type": "response.create", "response": {
                "conversation": "none", "output_modalities": ["text"], "instructions": instructions,
                "tools": [], "tool_choice": "none",
                "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": text}]}]}}))
            created = False
            while True:
                event = receive()
                created = created or event["type"] == "response.created"
                if event["type"] == "response.output_text.delta":
                    answer += event["delta"]
                elif event["type"] == "response.done":
                    return {"status": event["response"]["status"], "text": answer, "done": event,
                            "seconds": time.monotonic() - start}
                # After response.created, a failed reply still ends in response.done.
                elif event["type"] == "error" and not created:
                    raise ValueError(event["error"])
    except Exception as error:  # Any failure is an incomplete answer. Keep going, and never retry.
        return {"status": type(error).__name__, "error": str(error), "text": answer,
                "seconds": time.monotonic() - start}


def compare(connect, versions, data, samples=SAMPLES):
    """Yield one row per update. Each run carries its own memory from update to update."""
    for session in data["sessions"]:
        for sample in range(samples):
            for name, version in versions.items():
                run = version(data["companion"], session["start"])
                for number, turns in enumerate(session["updates"], 1):
                    row = {"version": name, "session": session["id"], "sample": sample, "update": number,
                           "before": run.memory}
                    request = run.ask(turns)
                    if request is None:
                        row["outcome"] = "no_request"
                    else:
                        result = generate(connect, *request)
                        row.update(result, request=request)
                        row["outcome"] = run.answer(result["text"] if result["status"] == "completed" else None)
                    yield dict(row, after=run.memory)


def main():
    from websockets.sync.client import connect

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("out")
    parser.add_argument("--new", required=True, metavar="FILE", help="Python file with the new version, see README.md")
    parser.add_argument("--build", required=True, help="app and runner revision, platform and backend")
    parser.add_argument("--model", required=True, help="language model with its digest")
    parser.add_argument("--port", type=int, default=2682)
    args = parser.parse_args()
    if not args.build.strip() or not args.model.strip():
        parser.error("--build and --model must not be blank")
    New, revision = load(args.new)

    def fresh():
        wait_until_idle(args.port)
        return connect(f"ws://127.0.0.1:{args.port}/v1/realtime", proxy=None)

    with open(args.out, "x", encoding="utf-8") as out:
        for row in compare(fresh, {"old": Old, "new": New}, read()):
            print(json.dumps(dict(row, build=args.build, model=args.model, new=revision)), file=out, flush=True)
            print(row["session"], row["sample"], row["version"], row["update"], row["outcome"], row.get("error", ""))


if __name__ == "__main__":
    main()
