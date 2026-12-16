import hashlib
import json
import unittest

import baseline
import encoder
from cases import ROOT, offered, read
from score import measure, score


class Fixtures(unittest.TestCase):
    def test_frozen_corpora(self):
        train, a, b = (read(name) for name in ("train", "a", "b"))
        self.assertEqual([len(d["cases"]) for d in (train, a, b)], [6156, 420, 500])
        self.assertTrue(train["domains"].keys().isdisjoint(a["domains"] | b["domains"]))
        for name, digest in {
            "a": "73456a26c4cb1bcd228b76f745f9c16b4683f6040ce06b7af78c7dd8659c0cad",
            "b": "2d17af1e88aaf22a08feb53d767e52e8ceb0ecb3733a573f11fc497acdcf1e5d",
            "train": "66f3772daf0b28d742e0b0a50918890a5df4f34ed8014bdcd6c7beb1874c8bae",
            "paired": "548a23920ac83f899c0b11560496aa07f2fa80accf8629460053a44e9be84ff2",
        }.items():
            self.assertEqual(hashlib.sha256((ROOT / f"{name}.json").read_bytes()).hexdigest(), digest)
            data = read(name)
            self.assertEqual(len(set(c["id"] for c in data["cases"])), len(data["cases"]))
            for c in data["cases"]:
                choices = {t["name"]: t["parameters"] for t in offered(data, c)}
                self.assertEqual(len(choices), len(c["offered"]))
                if name in ("b", "paired") and c["kind"] == "request":
                    self.assertEqual(len(c["expect"]), 1)
                    schema = choices[c["expect"][0]]
                    args = c.get("args", {})
                    self.assertEqual(set(args), set(schema.get("required", [])), c["id"])
                    for key, value in args.items():
                        field = schema["properties"][key]
                        self.assertIs(type(value), {"integer": int, "string": str, "boolean": bool}[field["type"]])
                        if "enum" in field:
                            self.assertIn(value, field["enum"])
                        if "minimum" in field:
                            self.assertGreaterEqual(value, field["minimum"])
                        if "maximum" in field:
                            self.assertLessEqual(value, field["maximum"])

    def test_fixed_system_frame(self):
        self.assertEqual(hashlib.sha256((ROOT / "frame.json").read_bytes()).hexdigest(),
                         "f92317ab466d9d523dd440052f1ad8377d928c27db0e263c93a0f7d2fc00cc6c")

    def test_prompt_order_and_routing_inputs(self):
        data = read("b")
        case = dict(data["cases"][0], history=[{"role": "assistant", "text": "Ready?"}],
                    state={"z": 1, "a": 2}, line="follow me")
        req = baseline.request(data, read("frame"), case, 12)
        self.assertEqual([t["name"] for t in req["tools"]], case["offered"])
        self.assertEqual([m["role"] for m in req["input"]], ["system", "assistant", "user", "user"])
        self.assertEqual(req["input"][-2]["content"][0]["text"], '[context, not said by the user] {"a":2,"z":1}')
        self.assertEqual(encoder.context(case), 'user now: follow me\nearlier: assistant: Ready?\nstate: {"a":2,"z":1}')
        self.assertEqual(encoder.options(data, case)[0], encoder.TALK)
        self.assertEqual(encoder.target(dict(offered=["one", "two"], expect=["talk", "two"])), [0.5, 0, 0.5])

    def test_selection_does_not_need_b(self):
        cases = [dict(kind="chat"), dict(kind="request", expect=["pick"])]
        self.assertEqual(encoder.threshold(cases, [(0.1, "pick"), (0.13, "pick")]), 0.13)


class Scoring(unittest.TestCase):
    def setUp(self):
        self.case = dict(id="test", domain="app", kind="request", offered=["send", "talk"],
                         expect=["send"], args={"to": "Sam", "ok": True})
        self.call = dict(name="send", arguments='{"to":"Sam","ok":true}', call_id="c", status="completed")
        self.row = dict(id="test", sample=0, stage="proposal", status="completed", calls=[self.call])

    def test_missing_and_wrong_have_different_denominators(self):
        wrong = dict(self.row, calls=[dict(self.call, name="talk")])
        total = score([self.case], [wrong, dict(self.row, sample=1)], "proposal", 3)["all"]
        self.assertEqual(total["incomplete"], [1, 3])
        self.assertEqual(total["miss"], [1, 3])
        self.assertEqual(total["wrong_function"], [1, 2])
        self.assertEqual(total["exact_call"], [1, 3])
        for row in (self.row, dict(self.row, sample=3), dict(self.row, id="stale"), dict(self.row, stage="route")):
            with self.assertRaises(ValueError):
                score([self.case], [self.row, row], "proposal", 3)

    def test_exact_means_every_field_and_type(self):
        for args in ('{"to":"Sam A","ok":true}', '{"to":"Sam","ok":1}', '{"ok":true}', '{"to":"Sam",',
                     '{"to":"Sam","ok":true,"now":1}', '{"to":"Lee","to":"Sam","ok":true}'):
            result = dict(measure(self.case, dict(self.row, calls=[dict(self.call, arguments=args)]), "proposal"))
            self.assertFalse(result["exact_call"], args)
        self.assertNotIn("success", dict(measure(self.case, self.row, "proposal")))

    def test_no_credit_for_absent_controls_or_unrelated_questions(self):
        chat = dict(self.case, kind="chat")
        for row in ({}, {"status": "completed", "text": " "}, {"status": "timeout"},
                    {"status": "completed", "text": "Okay"}, {"status": "completed", "text": "Okay", "calls": {}}):
            self.assertTrue(dict(measure(chat, row, "generated"))["negative_failure"])
        question = dict(self.case, kind="ambiguous", clarify="recipient")
        row = dict(status="completed", calls=[], text="Which parcel?", asked_about="parcel")
        self.assertFalse(dict(measure(question, row, "generated"))["clarified"])
        self.assertTrue(dict(measure(question, dict(row, asked_about="recipient"), "generated"))["clarified"])

    def test_route_names_are_not_labels(self):
        case = dict(self.case, expect=["talk"])
        for name in ("talk", "other"):
            row = dict(status="completed", route=name)
            result = dict(measure(dict(case, offered=[name], expect=[name]), row, "route"))
            self.assertFalse(result["miss"])
            self.assertNotIn("exact_call", result)

    def test_duplicate_requires_both_replays_and_one_effect(self):
        case = dict(self.case, id="duplicate", outcome="done")
        done = dict(name="send", arguments=case["args"])
        row = dict(self.row, outcome="done", effects=[done])
        for replays in ([], [self.call], [self.call, self.call], [self.call, dict(self.call, arguments="{}")]):
            self.assertTrue(dict(measure(case, dict(row, replays=replays), "effect"))["incomplete"])
        row["replays"] = [self.call, dict(self.call, call_id="new")]
        self.assertTrue(dict(measure(case, row, "effect"))["outcome_ok"])
        self.assertFalse(dict(measure(case, dict(row, effects=[done, done]), "effect"))["outcome_ok"])
        del row["outcome"]
        self.assertTrue(dict(measure(case, row, "effect"))["incomplete"])

    def test_each_intermediate_effect_counts(self):
        done = dict(name="send", arguments=self.case["args"])
        self.assertTrue(dict(measure(self.case, dict(self.row, effects=[done]), "effect"))["success"])
        for effects in ([done, done], [dict(name="undo"), done]):
            result = dict(measure(self.case, dict(self.row, effects=effects), "effect"))
            self.assertTrue(result["unintended_effect"])
            self.assertFalse(result["success"])
        stale = dict(self.case, effects=[], outcome="cancelled")
        self.assertTrue(dict(measure(stale, dict(self.row, effects=[done]), "effect"))["unintended_effect"])


if __name__ == "__main__":
    unittest.main()
