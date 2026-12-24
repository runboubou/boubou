"""Stand in for boubou_realtime in the runner that check_windows_desktop.py packs. Each reply to a
game repeats all that the player has said since this runner started."""

import asyncio
import base64
import json
import os
import sys
import time
import traceback
from pathlib import Path

from websockets.asyncio.server import serve as listen
from websockets.exceptions import ConnectionClosed

SESSION = "stand-in"
CONTEXT = "[context, not said by the user]"
FAIL = "Fail now."
# The real runner ends with this status when its model does.
MODEL_STOPPED = 71
LOSE_MODEL = "Lose the model."
REPORT_LOST_MODEL = "Report an error and lose the model."
heard = []


def beside(name):
    """This file beside the runner, where the check looks."""
    return Path(sys.executable).parents[2] / name


def wait_for(name):
    """Wait until the check creates this file."""
    while not beside(name).exists():
        time.sleep(0.05)


def report():
    """Keep the error for the check, because this process has no console."""
    beside("stand-in-error.txt").write_text(traceback.format_exc(), encoding="utf-8")


async def converse(connection):
    session = {"id": SESSION}

    async def send(kind, **fields):
        await connection.send(json.dumps({"type": kind, **fields}))

    async def answer(request):
        if heard[-1] == FAIL:
            os._exit(1)
        if heard[-1] == LOSE_MODEL:
            os._exit(MODEL_STOPPED)
        if heard[-1] == REPORT_LOST_MODEL:
            await send("error", error={"message": "private-fixture"})
            await connection.wait_closed()
            os._exit(MODEL_STOPPED)
        # Only a game's request has an ID. Setup and the console ask without one.
        reply = {"id": request.get("event_id", "first"),
                 "metadata": request["response"].get("metadata")}
        await send("response.created", response={**reply, "status": "in_progress"})
        await send("response.output_audio_transcript.delta", response_id=reply["id"],
                   item_id="said", output_index=0, content_index=0, delta=" ".join(heard))
        if "event_id" not in request:
            await send("response.output_audio.delta", response_id=reply["id"], item_id="said",
                       output_index=0, content_index=0, delta=base64.b64encode(b"\1\0").decode())
        await send("response.done", response={**reply, "status": "completed"})

    try:
        await send("session.created", session=session)
        async for message in connection:
            event = json.loads(message)
            match event["type"]:
                case "session.update":
                    # Like the real runner, report the whole session, and confirm a request for
                    # the decision model.
                    session.update(event["session"])
                    asked = "decision_model" in event["session"]
                    await send("session.updated", session=session,
                               **({"decision_model_confirmed": True} if asked else {}))
                case "conversation.item.create":
                    words = event["item"]["content"][0]["text"]
                    if not words.startswith(CONTEXT):
                        heard.append(words)
                    await send("conversation.item.created", item=event["item"])
                case "response.create":
                    await answer(event)
    except ConnectionClosed:
        pass  # BouBou ends a session without a closing handshake.
    except Exception:
        report()
        raise


def serve(sock, stop, **_):
    async def run():
        async with listen(converse, sock=sock, compression=None, ping_interval=None,
                          close_timeout=1):
            while not stop.is_set():
                await asyncio.sleep(0.05)

    beside("loading").touch()
    wait_for("loaded")
    try:
        asyncio.run(run())
    except Exception:
        report()
        raise
    wait_for("stopped")
