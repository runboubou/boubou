"""Check the fixed-profile client example at https://runboubou.com/docs/capabilities/."""

import json
from pathlib import Path
import unittest

ROOT = Path(__file__).parents[2]
OPERATIONS = ("speech", "transcription", "realtime")


def check(capabilities, operation):
    if capabilities["object"] != "boubou.capabilities" or capabilities["api_version"] != 1:
        raise ValueError("Not a Boubou API that this client knows")
    offer = capabilities.get(operation)
    if offer is None:
        return "not offered"
    if offer.get("ready") is not True:
        return "not ready"
    return "busy" if capabilities["state"] == "busy" else "ready"


class CapabilitiesExample(unittest.TestCase):
    def setUp(self):
        spec = json.loads((ROOT / "server/http/openapi.json").read_text("utf-8"))
        content = spec["paths"]["/capabilities"]["get"]["responses"]["200"]["content"]
        self.examples = {name: example["value"] for name, example in content["application/json"]["examples"].items()}

    def test_each_example(self):
        none = "not offered"
        expected = {
            "idle": ("ready",) * 3,
            "busy": ("busy",) * 3,
            "unavailable": ("not ready",) * 3,
            "speech_only": ("ready", none, none),
            "transcription_only": (none, "ready", none),
            "speech_and_transcription": ("ready", "ready", none),
            "realtime_only": (none, none, "ready"),
        }
        self.assertEqual({name: tuple(check(example, operation) for operation in OPERATIONS)
                          for name, example in self.examples.items()}, expected)

    def test_later_additions_and_another_version(self):
        later = {**self.examples["idle"], "state": "warming", "new": 1}
        self.assertEqual(check(later, "speech"), "ready")
        with self.assertRaises(ValueError):
            check({**later, "api_version": 2}, "speech")


if __name__ == "__main__":
    unittest.main()
