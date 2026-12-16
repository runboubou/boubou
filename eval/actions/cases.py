"""Synthetic action fixtures shared by the public reproduction and the runner checks."""
import json
from pathlib import Path

ROOT = Path(__file__).resolve().parent


def read(name):
    return json.loads((ROOT / f"{name}.json").read_text(encoding="utf-8"))


def offered(data, case):
    catalog = {t["name"]: t for t in data["domains"][case["domain"]]["tools"]}
    return [catalog[name] for name in case["offered"]]


def state_text(case):
    return json.dumps(case["state"], sort_keys=True, separators=(",", ":"))
