"""The client in API.md has to read every example response in docs/openapi.json."""

import json
from pathlib import Path
import re
import unittest

ROOT = Path(__file__).parents[2]
OPERATIONS = ("speech", "transcription", "realtime")


class CapabilitiesExample(unittest.TestCase):
    def setUp(self):
        blocks = re.findall(r"```python\n(def check\(.*?)```", (ROOT / "API.md").read_text("utf-8"), re.S)
        self.assertEqual(len(blocks), 1)
        names = {}
        exec(blocks[0], names)
        self.check = names["check"]
        spec = json.loads((ROOT / "docs/openapi.json").read_text("utf-8"))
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
        self.assertEqual({name: tuple(self.check(example, operation) for operation in OPERATIONS)
                          for name, example in self.examples.items()}, expected)

    def test_later_additions_and_another_version(self):
        later = {**self.examples["idle"], "state": "warming", "new": 1}
        self.assertEqual(self.check(later, "speech"), "ready")
        with self.assertRaises(ValueError):
            self.check({**later, "api_version": 2}, "speech")


if __name__ == "__main__":
    unittest.main()
