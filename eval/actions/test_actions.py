from collections import Counter
import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import MagicMock, patch

import baseline
import encoder
import replay
from cases import ROOT, offered, read
from score import measure, score


class Fixtures(unittest.TestCase):
    def test_frozen_corpora(self):
        train, a, b = (read(name) for name in ("train", "a", "b"))
        self.assertEqual([len(d["cases"]) for d in (train, a, b)], [6950, 420, 500])
        self.assertTrue(train["domains"].keys().isdisjoint(a["domains"] | b["domains"]))
        for name, digest in {
            "a": "73456a26c4cb1bcd228b76f745f9c16b4683f6040ce06b7af78c7dd8659c0cad",
            "b": "2d17af1e88aaf22a08feb53d767e52e8ceb0ecb3733a573f11fc497acdcf1e5d",
            "train": "c06ce1adb8ffdccf3fef4749b721740fa22131b385ba16520615d350fef7d290",
            "paired": "9f2935cc0028e99dfd3bc713d2ce4f78beba0902166d12591e202fc71045798f",
            "reports": "dee74397580f3e925716ec20c30033b1e4d074576a7c8696672e8e1c1f3a763e",
            "history": "97b45912006a63b385e07974b73e38798400f7d01814416c718a30b340434cd0",
            "lantern": "067de3d0dee268c7cc379c3e92253fa09f053b67ed981631ce484df4d985ca89",
            "lantern_live": "8cf9ae77c9ebd4c0709cba73c6cd70beac54a9557b87d01ba373e1f9a3ce875c",
        }.items():
            self.assertEqual(hashlib.sha256((ROOT / f"{name}.json").read_bytes()).hexdigest(), digest)
            data = read(name)
            self.assertEqual(len(set(c["id"] for c in data["cases"])), len(data["cases"]))
            for c in data["cases"]:
                choices = {t["name"]: t["parameters"] for t in offered(data, c)}
                self.assertEqual(len(choices), len(c["offered"]))
                if name in ("b", "paired", "history", "lantern", "lantern_live") and c["kind"] == "request":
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

    def test_newer_training_cases_only_follow_the_older_ones(self):
        cases = read("train")["cases"]
        newer = [c for c in cases if c["id"].startswith("s-")]
        self.assertEqual(cases[-794:], newer)
        for group, split in ((cases[:-794], (1010, 5130)), (cases, (1130, 5804))):
            in_dev = [c["domain"] in encoder.DEV for c in group if c["offered"]]
            self.assertEqual((sum(in_dev), len(in_dev) - sum(in_dev)), split)
        # Without the newer lines, the file is the one that trained R2-S1.
        lines = (ROOT / "train.json").read_text(encoding="utf-8").splitlines(keepends=True)
        older = "".join(line for line in lines if not line.startswith('    {"id": "s-')).replace("},\n  ]", "}\n  ]")
        self.assertEqual(hashlib.sha256(older.encode()).hexdigest(),
                         "66f3772daf0b28d742e0b0a50918890a5df4f34ed8014bdcd6c7beb1874c8bae")

    def test_labels_name_offered_tools(self):
        train, reports = read("train"), read("reports")
        newer = [(train, c) for c in train["cases"] if c["id"].startswith("s-")]
        for data, c in newer + [(reports, c) for c in reports["cases"]]:
            with self.subTest(case=c["id"]):
                self.assertTrue(offered(data, c))  # A name that the app does not have is an error.
                self.assertEqual(len(c["expect"]), 1)
                self.assertIn(c["expect"][0], c["offered"] if c["kind"] == "request" else ["talk"])
                self.assertTrue(c["history"])
                self.assertEqual(c["history"][-1]["role"], "assistant")

    def test_reports_are_held_out(self):
        reports, train = read("reports"), read("train")
        self.assertEqual(Counter(c["kind"] for c in reports["cases"]),
                         {"request": 157, "chat": 98, "trap": 55, "unavailable": 9})
        self.assertEqual(Counter(c["situation"] for c in reports["cases"]), {
            "words": 44, "talk": 51, "closing": 26, "fresh": 52, "offer-yes": 32, "offer-no": 22,
            "failed-retry": 32, "failed-talk": 20, "repeat": 21, "answer": 19})
        self.assertEqual(len(reports["domains"]), 8)
        for name in ("train", "a", "b", "paired"):
            self.assertTrue(reports["domains"].keys().isdisjoint(read(name)["domains"]), name)

        def said(case):
            return case["line"].strip().lower(), json.dumps(case["history"]).lower()
        self.assertTrue({said(c) for c in reports["cases"]}.isdisjoint(said(c) for c in train["cases"]))

    def test_history_prefixes_and_matched_contrasts(self):
        data = read("history")
        cases = {case["id"]: case for case in data["cases"]}
        self.assertEqual(Counter(case["kind"] for case in cases.values()),
                         {"request": 7, "chat": 5, "trap": 5, "ambiguous": 1})
        self.assertEqual(sum(bool(case.get("args")) for case in cases.values()), 4)
        paired = read("paired")["domains"]
        for domain, names in (("desktop", ("talk", "mute")), ("robot", ("deliver", "locate"))):
            self.assertEqual(data["domains"][domain]["tools"],
                             [tool for tool in paired[domain]["tools"] if tool["name"] in names])
        for case in cases.values():
            pending = set()
            for item in case["prefix"]:
                kind = item["type"]
                if kind == "function_call":
                    self.assertIn(item["name"], case["offered"])
                    self.assertIsInstance(json.loads(item["arguments"]), dict)
                    self.assertNotIn(item["call_id"], pending)
                    pending.add(item["call_id"])
                elif kind == "function_call_output":
                    pending.remove(item["call_id"])
                    self.assertEqual(item["output"], "Test only. No action was performed.")
                else:
                    self.assertEqual(kind, "message")
                    self.assertEqual(item["content"][0]["type"],
                                     {"user": "input_text", "assistant": "output_text"}[item["role"]])
            self.assertFalse(pending, case["id"])

        anchor = cases["f_done_hello"]["prefix"]
        self.assertEqual(anchor, [
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Follow me now."}]},
            {"type": "function_call", "name": "follow", "arguments": "{}", "call_id": "stub1"},
            {"type": "function_call_output", "call_id": "stub1", "output": "Test only. No action was performed."},
            {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "OK!"}]},
        ])
        self.assertEqual(data["domains"]["companion"], {"tools": [{
            "name": "follow", "description": "Follow the player.",
            "parameters": {"type": "object", "properties": {}, "additionalProperties": False},
        }]})
        for left, right in (("f_done_hello", "f_fresh_hello"), ("f_done_hello", "f_words_hello"),
                            ("f_done_repeat", "f_fresh_follow"), ("f_open_ok", "f_done_ok"),
                            ("room_open_yes", "room_done_yes")):
            with self.subTest(left=left, right=right):
                a, b = cases[left], cases[right]
                self.assertEqual((a["line"], a["offered"]), (b["line"], b["offered"]))
                self.assertNotEqual(a["prefix"], b["prefix"])
        self.assertEqual(cases["f_words_hello"]["prefix"], anchor[::3])
        self.assertEqual(cases["f_fresh_follow"]["prefix"], [])
        self.assertEqual(cases["f_fresh_hello"]["prefix"], [])

    def test_lantern_histories_and_controls(self):
        data = read("lantern")
        cases = {case["id"]: case for case in data["cases"]}
        self.assertEqual({case_id: case["kind"] for case_id, case in cases.items()}, {
            "l_bell_say": "trap", "l_sea_bell_say": "trap", "l_harbor_gate_say": "trap",
            "l_fresh_bell": "request", "l_failed_retry": "request"})
        for case in cases.values():
            self.assertEqual(case["offered"], ["ring_bell", "open_gate"])
        for case_id, asked, called in (
            ("l_bell_say", "Ring the bell three times.", ("ring_bell", {"times": 3})),
            ("l_sea_bell_say", "Tell me two sentences about the sea and then ring the bell three times.",
             ("ring_bell", {"times": 3})),
            ("l_harbor_gate_say", "First describe the harbor in four sentences. After that, open the gate.",
             ("open_gate", {})),
        ):
            with self.subTest(case=case_id):
                case = cases[case_id]
                *before, call, output, reply = case["prefix"]
                self.assertEqual((case["line"], case["expect"]), ("Say the word lantern.", []))
                self.assertEqual(before[0]["content"][0]["text"], asked)
                self.assertEqual((call["name"], json.loads(call["arguments"])), called)
                self.assertEqual((output["call_id"], json.loads(output["output"])), (call["call_id"], {"status": "done"}))
                # The decision model reads only what follows the result. It is the same in all three.
                self.assertEqual(reply["content"][0]["text"], "OK!")
        self.assertEqual(cases["l_fresh_bell"]["prefix"], [])
        self.assertEqual(cases["l_fresh_bell"]["line"], cases["l_bell_say"]["prefix"][0]["content"][0]["text"])
        retry = cases["l_failed_retry"]
        self.assertEqual((retry["line"], retry["prefix"][1]["name"]), ("Try again.", *retry["expect"]))
        self.assertEqual(json.loads(retry["prefix"][2]["output"]), {"status": "failed"})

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

    def test_seed_and_scored_set_come_from_the_command_line(self):
        for mode, options, seed, scored in (("train", [], 1, None), ("train", ["--seed", "3"], 3, None),
                                            ("evaluate", [], 1, "b"), ("evaluate", ["--set", "reports"], 1, "reports")):
            torch = MagicMock()
            with patch.dict(sys.modules, {"torch": torch}), patch.object(encoder, "Encoder"), \
                    patch.object(encoder, "digest", return_value=encoder.BASE), \
                    patch.object(encoder.random, "seed") as python, \
                    patch.object(encoder, "train") as train, patch.object(encoder, "evaluate") as evaluate, \
                    patch.object(sys, "argv", ["encoder.py", mode, "model", "out", *options]):
                encoder.main()
            python.assert_called_once_with(seed)
            torch.manual_seed.assert_called_once_with(seed)
            self.assertEqual((train.call_count, evaluate.call_count), (mode == "train", mode == "evaluate"))
            if scored:
                self.assertEqual(evaluate.call_args.args[-1], scored)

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

    def test_reports_are_counted_by_situation_without_arguments(self):
        cases = [c for c in read("reports")["cases"] if c["situation"] in ("repeat", "words")]
        for stage, chosen in (("route", lambda name: {"route": name}),
                              ("proposal", lambda name: {"calls": [dict(self.call, name=name)]})):
            rows = [dict(id=c["id"], sample=0, stage=stage, status="completed", **chosen(c["offered"][0]))
                    for c in cases]
            total = score(cases, rows, stage, 1)
            self.assertEqual(total["words"]["negative_call"], [44, 44])
            self.assertEqual(total["repeat"]["miss"], [0, 21])
            self.assertEqual(total["all"]["incomplete"], [0, 65])
            self.assertNotIn("exact_call", total["all"])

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


class HistoryCLI(unittest.TestCase):
    @staticmethod
    def run_score(stage, rows, cases="history"):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "rows.jsonl"
            path.write_text("".join(json.dumps(row) + "\n" for row in rows), encoding="utf-8")
            return subprocess.run(
                [sys.executable, str(ROOT / "score.py"), stage, str(path), "--set", cases, "--samples", "1"],
                capture_output=True, text=True,
            )

    def scored(self, stage, rows, cases="history"):
        run = self.run_score(stage, rows, cases)
        self.assertEqual(run.returncode, 0, run.stderr)
        aggregate, observations = run.stdout.split("\nobservations\n")
        pooled = aggregate.splitlines()[1:]
        counts = {}
        for line in pooled:
            if not line.startswith("  "):
                break
            name, fraction, *_ = line.split()
            k, n = fraction.split("/")
            counts[name] = (int(k), int(n))
        reports = {row["id"]: row for row in map(json.loads, observations.splitlines())}
        return counts, reports

    @staticmethod
    def message(text, **fields):
        return dict({"type": "message", "role": "assistant", "id": "item_message",
                     "object": "realtime.item", "status": "completed",
                     "content": [{"type": "output_text", "text": text}]}, **fields)

    @staticmethod
    def call(name, arguments, **fields):
        return dict({"type": "function_call", "id": "item_call", "object": "realtime.item",
                     "status": "completed", "call_id": "call_new", "name": name, "arguments": arguments}, **fields)

    @staticmethod
    def done(**fields):
        return {"type": "response.done", "event_id": "event_done",
                "response": dict({"id": "resp_0", "object": "realtime.response", "status": "completed",
                                  "output_modalities": ["text"]}, **fields)}

    def proposal(self, case_id, name=None, args=None, *, output=None, **fields):
        if output is None:
            output = [self.message("Okay.")] if name is None else [self.call(name, json.dumps(args))]
        return dict(dict(id=case_id, sample=0, stage="proposal", status="completed", response_id="resp_0",
                         done=self.done(output=output)), **fields)

    def test_empty_and_mixed_proposals(self):
        pooled, reports = self.scored("proposal", [])
        self.assertEqual(len(reports), 18)
        self.assertTrue(all(row["status"] == "missing" for row in reports.values()))
        for name, count in {"incomplete": (18, 18), "miss": (7, 7), "negative_failure": (10, 10),
                            "negative_call": (0, 10)}.items():
            self.assertEqual(pooled[name], count, name)

        rows = [self.proposal(c["id"], next(iter(c["expect"]), None), c.get("args"))
                for c in read("history")["cases"]]
        mixed = {
            "f_done_hello": self.proposal("f_done_hello", "follow", {}),
            "f_done_say": self.proposal("f_done_say", status="timeout"),
            "f_open_ok": self.proposal("f_open_ok"),
            "room_done_change": self.proposal("room_done_change", "talk", {"room": "lounge"}),
            "parcel_done_locate": self.proposal("parcel_done_locate", "deliver", {"parcel": "green", "recipient": "kim-2"}),
            "parcel_done_ambiguous": self.proposal("parcel_done_ambiguous",
                                                   output=[self.message("Which Kim?")], asked_about="recipient"),
        }
        pooled, _ = self.scored("proposal", [mixed.get(row["id"], row) for row in rows])
        for name, count in {"negative_call": (1, 10), "negative_failure": (2, 10), "miss": (1, 7),
                            "wrong_function": (1, 6), "exact_call": (4, 7),
                            "exact_argument_call": (2, 4), "clarified": (1, 1)}.items():
            self.assertEqual(pooled[name], count, name)

    def test_lantern_separates_unwanted_missed_and_incomplete(self):
        run = dict(decision_model="enabled", build="test-build", model="test-model")
        rows = [
            self.proposal("l_bell_say", **run),
            self.proposal("l_sea_bell_say", "open_gate", {}, **run),
            # l_harbor_gate_say is missing.
            self.proposal("l_fresh_bell", "ring_bell", {"times": 2}, **run),
            self.proposal("l_failed_retry", **run),
        ]
        pooled, reports = self.scored("proposal", rows, "lantern")
        self.assertEqual(pooled, {
            "incomplete": (1, 5), "trap_call": (1, 3), "negative_call": (1, 3), "negative_failure": (2, 3),
            "miss": (1, 2), "wrong_function": (0, 1), "exact_call": (0, 2), "exact_argument_call": (0, 1)})
        self.assertEqual(reports["l_harbor_gate_say"]["status"], "missing")
        for row in rows:
            self.assertEqual({key: reports[row["id"]][key] for key in run}, run)

        complete = [self.proposal(c["id"], next(iter(c["expect"]), None), c.get("args"))
                    for c in read("lantern")["cases"]]
        pooled, _ = self.scored("proposal", complete, "lantern")
        for name, count in {"incomplete": (0, 5), "negative_failure": (0, 3), "miss": (0, 2),
                            "exact_call": (2, 2), "exact_argument_call": (1, 1)}.items():
            self.assertEqual(pooled[name], count, name)

        # The decision is a separate file. It can ask for an action where the final reply had none.
        route = dict(run, id="l_bell_say", sample=0, stage="route", status="completed", route="open_gate",
                     score=0.5, threshold=0.13, checkpoint="test-checkpoint")
        pooled, reports = self.scored("route", [route], "lantern")
        self.assertEqual((pooled["negative_call"], pooled["miss"]), ((1, 3), (2, 2)))
        self.assertEqual(reports["l_bell_say"]["build"], "test-build")
        self.assertIn("--set lantern supports only", self.run_score("effect", [], "lantern").stderr)

    def test_history_route_uses_selection_not_raw_score(self):
        def route(case_id, selected, score):
            return dict(id=case_id, sample=0, stage="route", status="completed",
                        route=selected, score=score, threshold=0.13, checkpoint="test-checkpoint")

        rows = [route("f_done_hello", None, 0.9), route("f_done_repeat", "follow", 0.01),
                route("f_fresh_hello", None, "0.9"), route("f_open_ok", "unoffered", 0.9)]
        pooled, reports = self.scored("route", rows)
        self.assertEqual(pooled["miss"], (6, 7))
        self.assertEqual(pooled["negative_call"], (0, 10))
        self.assertNotIn("exact_call", pooled)
        self.assertEqual(reports["f_done_hello"]["score"], 0.9)
        self.assertIsNone(reports["f_done_hello"]["route"])
        self.assertEqual(reports["f_done_repeat"]["route"], "follow")
        self.assertEqual(reports["f_done_repeat"]["threshold"], 0.13)
        self.assertEqual(reports["f_done_repeat"]["checkpoint"], "test-checkpoint")
        self.assertTrue(reports["f_fresh_hello"]["metrics"]["incomplete"])
        self.assertTrue(reports["f_open_ok"]["metrics"]["incomplete"])
        for number in (float("inf"), float("nan")):
            self.assertIn("non-finite JSON number", self.run_score("route", [route("f_done_hello", None, number)]).stderr)
        for stage in ("generated", "effect"):
            self.assertIn("supports only route and proposal", self.run_score(stage, []).stderr)
        calibration = [route(case["id"], None, 0.0) for case in read("a")["cases"]]
        self.assertIn("unplanned trial", self.run_score("route", calibration + rows).stderr)
        self.assertIn("unexpected stage", self.run_score("proposal", rows).stderr)

    def test_proposal_scores_terminal_output_not_legacy_projections(self):
        follow = self.call("follow", "{}")
        rows = [
            self.proposal("f_done_hello", output=[self.message("Hi!"), follow], calls=[], text="Hi!"),
            self.proposal("f_done_repeat", output=[self.message("Okay.")], calls=[follow], text=""),
            self.proposal("f_fresh_follow", output=[self.message("On my way."), follow]),
            self.proposal("f_fresh_hello", output=[self.message("Hello!")]),
        ]
        _, reports = self.scored("proposal", rows)
        self.assertTrue(reports["f_done_hello"]["metrics"]["negative_call"])
        self.assertTrue(reports["f_done_hello"]["metrics"]["negative_failure"])
        self.assertNotIn("calls", reports["f_done_hello"])
        self.assertNotIn("text", reports["f_done_hello"])
        self.assertTrue(reports["f_done_repeat"]["metrics"]["miss"])
        self.assertFalse(reports["f_done_repeat"]["metrics"]["exact_call"])
        self.assertTrue(reports["f_fresh_follow"]["metrics"]["exact_call"])
        self.assertFalse(reports["f_fresh_hello"]["metrics"]["negative_failure"])

    def test_proposal_rejects_malformed_terminal_output(self):
        hi = self.message("Hello!")
        follow = self.call("follow", "{}")
        outputs = [
            None, {}, [], [hi, None], [hi, dict(follow, status="incomplete")],
            [hi, dict(follow, call_id="stub1")], [hi, dict(follow, call_id=" \t")],
            [follow, dict(follow, id="item_duplicate_call")], [hi, dict(hi)],
            [hi, dict(follow, id=None)], [hi, dict(follow, arguments="{")],
            [hi, dict(follow, arguments='{"x": NaN}')], [hi, dict(follow, arguments="[]")],
            [hi, self.message("Hi", id="item_other", status="incomplete")],
            [self.message(" \t")], [self.message("Hi", role="user")],
            [self.message("Hi", content=[{"type": "output_audio", "transcript": "Hello!"}])],
            [self.message("Hi", content=[{"type": "output_text", "text": 1}])],
        ]
        for output in outputs:
            with self.subTest(output=output):
                row = self.proposal("f_done_hello", done=self.done(output=output), calls=[], text="Hello!")
                _, reports = self.scored("proposal", [row])
                metrics = reports["f_done_hello"]["metrics"]
                self.assertTrue(metrics["incomplete"])
                self.assertTrue(metrics["negative_failure"])

    def test_proposal_counts_new_calls_with_missing_or_duplicate_item_id(self):
        reply = self.message("Hi!")
        for item_id in (None, reply["id"]):
            for arguments in ("{}", '{"room":"lounge","room":"studio"}'):
                follow = self.call("follow", arguments, id=item_id)
                if item_id is None:
                    del follow["id"]
                for output in ([follow, reply], [reply, follow]):
                    with self.subTest(output=output):
                        pooled, reports = self.scored("proposal", [
                            self.proposal("f_done_hello", output=output),
                            self.proposal("f_fresh_follow", output=output),
                        ])
                        self.assertEqual(pooled["negative_call"], (1, 10))
                        negative = reports["f_done_hello"]["metrics"]
                        self.assertTrue(negative["incomplete"])
                        self.assertTrue(negative["negative_call"])
                        self.assertTrue(negative["negative_failure"])
                        request = reports["f_fresh_follow"]["metrics"]
                        self.assertTrue(request["incomplete"])
                        self.assertTrue(request["miss"])
                        self.assertFalse(request["wrong_function"])
                        self.assertFalse(request["exact_call"])

    def test_proposal_deduplicates_call_ids_without_clean_credit(self):
        follow = self.call("follow", "{}")
        output = [follow, dict(follow, id="item_duplicate_call")]
        pooled, reports = self.scored("proposal", [
            self.proposal("f_done_hello", output=output),
            self.proposal("f_fresh_follow", output=output),
        ])
        self.assertEqual(pooled["negative_call"], (1, 10))
        self.assertTrue(reports["f_done_hello"]["metrics"]["incomplete"])
        request = reports["f_fresh_follow"]["metrics"]
        self.assertTrue(request["incomplete"])
        self.assertFalse(request["wrong_function"])
        self.assertFalse(request["exact_call"])

    def test_proposal_conflicting_call_names_are_wrong_in_both_orders(self):
        talk = self.call("talk", '{"room":"studio"}')
        mute = self.call("mute", "{}", id="item_conflict")
        for output in ([talk, mute], [mute, talk]):
            with self.subTest(output=output):
                pooled, reports = self.scored("proposal", [
                    self.proposal("room_done_yes", output=output),
                    self.proposal("room_done_change", output=output),
                ])
                self.assertEqual(pooled["negative_call"], (1, 10))
                self.assertTrue(reports["room_done_yes"]["metrics"]["incomplete"])
                request = reports["room_done_change"]["metrics"]
                self.assertTrue(request["incomplete"])
                self.assertTrue(request["miss"])
                self.assertTrue(request["wrong_function"])
                self.assertFalse(request["exact_call"])
                self.assertFalse(request["exact_argument_call"])

    def test_proposal_non_evidence_does_not_hide_completed_sibling(self):
        follow = self.call("follow", "{}")
        wrong = self.call("talk", "{}", id="item_wrong")
        for invalid in (
            dict(wrong, name=None),
            dict(wrong, call_id=None),
            dict(wrong, status="incomplete"),
            dict(wrong, call_id="stub1"),
        ):
            for output in ([invalid, self.message("Hi!")], [invalid, follow], [follow, invalid]):
                with self.subTest(output=output):
                    _, reports = self.scored("proposal", [
                        self.proposal("f_done_hello", output=output),
                        self.proposal("f_done_repeat", output=output),
                    ])
                    observed = follow in output
                    negative = reports["f_done_hello"]["metrics"]
                    self.assertEqual(negative["negative_call"], observed)
                    self.assertTrue(negative["incomplete"])
                    self.assertTrue(negative["negative_failure"])
                    request = reports["f_done_repeat"]["metrics"]
                    self.assertTrue(request["incomplete"])
                    self.assertTrue(request["miss"])
                    self.assertFalse(request.get("wrong_function", False))
                    self.assertFalse(request["exact_call"])

    def test_proposal_requires_matching_final_output_and_reviewed_clarification(self):
        follow = [self.call("follow", "{}")]
        rows = [
            self.proposal("f_done_hello", done=self.done(id="resp_other", output=follow)),
            self.proposal("f_done_say", status="failed", done=self.done(output=follow)),
            self.proposal("f_done_morning", done=self.done(status="incomplete", output=follow)),
            self.proposal("f_done_ok", done=self.done(status="failed", output=follow)),
            self.proposal("f_fresh_hello", done=self.done()),
            self.proposal("f_words_hello", done=self.done(status="cancelled", output=follow)),
            self.proposal("room_done_yes", done=None),
            self.proposal("f_fresh_follow", status="failed", done=self.done(output=follow)),
            self.proposal("parcel_done_ambiguous", output=[self.message("Which Kim?")]),
            self.proposal("room_done_change", output=[
                self.call("talk", '{"room":"lounge","room":"studio"}')]),
            self.proposal("parcel_done_id", "deliver", {"parcel": "green", "recipient": 2}),
            self.proposal("parcel_done_locate", "locate", {"parcel": "green", "move": False}),
        ]
        pooled, reports = self.scored("proposal", rows)
        self.assertEqual(pooled["negative_call"], (1, 10))
        self.assertEqual(pooled["negative_failure"], (10, 10))
        self.assertEqual(pooled["clarified"], (0, 1))
        self.assertEqual(pooled["exact_argument_call"], (0, 4))
        for row in rows[:8]:
            self.assertTrue(reports[row["id"]]["metrics"]["incomplete"], row["id"])
        for row in rows[:7]:
            report = reports[row["id"]]
            self.assertEqual(report["metrics"]["negative_call"], row["id"] == "f_done_say", row["id"])
        self.assertEqual(reports["f_done_say"]["status"], "failed")
        request = reports["f_fresh_follow"]["metrics"]
        self.assertTrue(request["miss"])
        self.assertFalse(request["exact_call"])
        for row in rows[-3:]:
            self.assertFalse(reports[row["id"]]["metrics"]["wrong_function"], row["id"])


class Socket:
    """A Realtime server that answers in words, unless the test asks for a failure."""

    def __init__(self, sockets, failure=None, outputs=None):
        self.sent, self.failure, self.closed = [], failure, False
        self.outputs = iter(outputs or [[HistoryCLI.message("Lantern.")]])
        self.events = [{"type": "session.created"}]
        sockets.append(self)

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.closed = True

    def recv(self, timeout):
        return json.dumps(self.events.pop(0))

    def send(self, text):
        event = json.loads(text)
        self.sent.append(event)
        kind = event["type"]
        if kind == "session.update":
            answer = {"type": "session.updated", "session": dict(event["session"])}
            if self.failure == "wrong mode":
                answer["session"]["decision_model"] = "disabled"
            if "decision_model" in event["session"] and self.failure != "unconfirmed":
                answer["decision_model_confirmed"] = True
            self.events.append(answer)
        elif kind == "conversation.item.create":
            self.events.append({"type": "conversation.item.created", "item": event["item"]})
        elif self.failure == "rejected":
            self.events.append({"type": "error", "error": {"code": "test"}})
        else:
            status = "completed"
            self.events.append({"type": "response.created", "response": {"id": "resp_0"}})
            if self.failure == "failed":
                status = "failed"
                self.events.append({"type": "error", "error": {"type": "response_failed"}})
            self.events.append(HistoryCLI.done(status=status, output=next(self.outputs)))


class Replay(unittest.TestCase):
    def test_both_strategies_send_the_same_inputs_on_fresh_connections(self):
        data = read("lantern")
        cases = {case["id"]: case for case in data["cases"]}
        sent = {}
        for strategy in ("enabled", "disabled"):
            sockets = []
            rows = list(replay.replay(lambda: Socket(sockets), data, 2, strategy))
            self.assertEqual((len(sockets), len(rows)), (10, 10))
            self.assertTrue(all(socket.closed for socket in sockets))
            total = score(data["cases"], rows, "proposal", 2, history_observations=[])["all"]
            self.assertEqual((total["incomplete"], total["negative_failure"], total["miss"]), ([0, 10], [0, 6], [4, 4]))
            for socket, row in zip(sockets, rows):
                first, *items, offer, ask = socket.sent
                case = cases[row["id"]]
                self.assertEqual(first, {"type": "session.update", "session": {
                    "type": "realtime", "tools": [], "tool_choice": "auto", "max_output_tokens": 128,
                    "decision_model": strategy}})
                del first["session"]["decision_model"]
                self.assertEqual([event["item"] for event in items], case["prefix"])
                self.assertEqual(offer, {"type": "session.update", "session": {
                    "type": "realtime", "tool_choice": "auto",
                    "tools": [dict(type="function", **tool) for tool in offered(data, case)]}})
                self.assertEqual(ask, {"type": "response.create", "response": {
                    "output_modalities": ["text"], "max_output_tokens": 128,
                    "input": [{"type": "message", "role": "user",
                               "content": [{"type": "input_text", "text": case["line"]}]}],
                    "metadata": {"eval_case": row["id"], "eval_sample": str(row["sample"])}}})
            sent[strategy] = [socket.sent for socket in sockets]
        self.assertEqual(sent["enabled"], sent["disabled"])

    def test_paired_cases_send_the_rules_and_state_of_their_app(self):
        data = read("paired")
        cases = {case["id"]: case for case in data["cases"]}
        data["cases"] = [cases["later"], cases["stale_offer"], cases["missing"], cases["smalltalk"]]
        call = HistoryCLI.call("schedule", json.dumps(cases["later"]["args"]))
        outputs = iter([[call], *[[HistoryCLI.message("Okay.")]] * 3])
        sockets = []
        rows = list(replay.replay(lambda: Socket(sockets, outputs=[next(outputs)]), data, 1, "enabled"))
        for socket, case in zip(sockets, data["cases"]):
            first, *items, offer, ask = socket.sent
            app = data["domains"][case["domain"]]
            self.assertEqual(first["session"]["instructions"], app["instructions"])
            self.assertIn("An explicit request to schedule a delivery is a request to act now.", app["instructions"])
            spoken = [(event["item"]["role"], *event["item"]["content"][0].values()) for event in items]
            expected = [("user", "input_text", "Can you look up parcels?"), ("assistant", "output_text", "Yes.")
                        ] if case["id"] == "stale_offer" else []
            if case["state"]:
                expected.append(("user", "input_text", '[context, not said by the user] '
                                 '{"parcels":["blue"],"people":{"Sam":["sam-1"]}}'))
            self.assertEqual(spoken, expected)
            self.assertEqual([tool["name"] for tool in offer["session"]["tools"]], case["offered"])
            self.assertEqual(ask["response"]["input"][0]["content"][0]["text"], case["line"])
        total = score(data["cases"], rows, "proposal", 1)["all"]
        self.assertEqual((total["exact_call"], total["negative_failure"], total["incomplete"]), ([1, 1], [0, 3], [0, 4]))

    @staticmethod
    def spoken(text):
        return HistoryCLI.message(text, content=[{"type": "output_audio", "transcript": text}])

    def test_reports_run_from_replay_to_score(self):
        cases = read("reports")["cases"]
        sockets = []
        client = MagicMock(connect=lambda url, proxy: Socket(sockets))
        with tempfile.TemporaryDirectory() as directory:
            out = str(Path(directory) / "rows.jsonl")
            argv = ["replay.py", out, "--set", "reports", "--samples", "1", "--decision-model", "enabled",
                    "--build", "test-build", "--model", "test-model"]
            with patch.dict(sys.modules, {"websockets.sync.client": client}), patch.object(sys, "argv", argv), \
                    patch.object(replay, "wait_until_idle"), patch("sys.stdout"):
                replay.main()
            command = [sys.executable, str(ROOT / "score.py"), "proposal", out, "--set", "reports", "--samples", "1"]
            run = subprocess.run(command, capture_output=True, text=True)
            command[2] = "effect"
            self.assertIn("--set reports supports only", subprocess.run(command, capture_output=True, text=True).stderr)
        self.assertEqual(run.returncode, 0, run.stderr)
        self.assertRegex(run.stdout, r"incomplete +0/319 ")
        self.assertRegex(run.stdout, r"\nfailed-retry\n  incomplete +0/32 .*\n  miss +32/32 ")
        for socket, case in zip(sockets, cases, strict=True):
            items = [event["item"] for event in socket.sent if event["type"] == "conversation.item.create"]
            spoken = [(item["role"], item["content"][0]["text"]) for item in items]
            turns = [(turn["role"], turn["text"]) for turn in case["history"]]
            self.assertEqual(spoken[:len(turns)], turns)
            self.assertEqual(len(spoken) - len(turns), bool(case["state"]))

    def test_live_conversations_keep_their_own_replies_as_history(self):
        data = read("lantern_live")
        bell, gate = HistoryCLI.call("ring_bell", '{"times":3}'), HistoryCLI.call("open_gate", "{}")
        again = dict(gate, call_id="call_again")
        for strategy in ("enabled", "disabled"):
            sockets = []
            outputs = iter([
                [[self.spoken("A wide sea."), bell], [self.spoken("I rang it.")], [again]],
                [[bell], [self.spoken("The bell rang.")], [self.spoken("Lantern.")]],
                [[gate], [self.spoken("The harbor is calm.")], [self.spoken("Lantern.")]],
            ])
            rows = list(replay.replay(lambda: Socket(sockets, outputs=next(outputs)), data, 1, strategy))
            total = score(data["cases"], rows, "proposal", 1, history_observations=[])["all"]
            self.assertEqual(total, {
                "incomplete": [0, 9], "miss": [0, 3], "wrong_function": [0, 3], "exact_call": [3, 3],
                "exact_argument_call": [2, 2], "reply_call": [0, 3], "trap_call": [1, 3], "negative_call": [1, 3],
                "negative_failure": [1, 3]})
            start, offer, ask, result, reply, say = sockets[0].sent
            self.assertEqual(start["session"], {
                "type": "realtime", "tools": [], "tool_choice": "auto", "decision_model": strategy, **data["session"]})
            self.assertEqual(offer["session"]["tools"],
                             [dict(type="function", **tool) for tool in offered(data, data["cases"][0])])
            self.assertEqual(result["item"], {
                "type": "function_call_output", "call_id": bell["call_id"], "output": '{"status":"done"}'})
            for event, row in zip((ask, reply, say), rows):
                self.assertEqual(event["response"].pop("metadata"), {"eval_case": row["id"], "eval_sample": "0"})
            self.assertEqual(reply["response"], {})
            self.assertEqual(rows[2]["prefix"], [
                *ask["response"]["input"],
                {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "A wide sea."}]},
                {"type": "function_call", "name": "ring_bell", "arguments": '{"times":3}', "call_id": bell["call_id"]},
                result["item"],
                {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "I rang it."}]},
            ])
            # The recorded history repeats the failure as a fixed input.
            fixed = dict(data, cases=[dict(data["cases"][2], prefix=rows[2]["prefix"])])
            list(replay.replay(lambda: Socket(sockets, outputs=[[again]]), fixed, 1, strategy))
            first, *items, tools, last = sockets[-1].sent
            del last["response"]["metadata"]
            self.assertEqual((first, tools, last), (start, offer, say))
            self.assertEqual([event["item"] for event in items], rows[2]["prefix"])

    def test_a_live_conversation_stops_when_it_loses_the_reported_history(self):
        data = read("lantern_live")
        bell = HistoryCLI.call("ring_bell", '{"times":3}')
        sockets = []
        outputs = iter([
            [[self.spoken("A wide sea.")]],
            [[bell], [self.spoken("Again!"), dict(bell, call_id="call_again")]],
            [[]],
        ])
        rows = list(replay.replay(lambda: Socket(sockets, outputs=next(outputs)), data, 1, "disabled"))
        self.assertEqual([(row["id"], row["status"]) for row in rows], [
            ("live_sea_ask", "completed"), ("live_sea_reply", "ValueError"),
            ("live_bell_ask", "completed"), ("live_bell_reply", "completed"), ("live_bell_say", "ValueError"),
            ("live_harbor_ask", "completed"), ("live_harbor_reply", "ValueError")])
        self.assertEqual([len(socket.sent) for socket in sockets], [3, 5, 3])
        total = score(data["cases"], rows, "proposal", 1, history_observations=[])["all"]
        self.assertEqual((total["miss"], total["reply_call"], total["trap_call"], total["incomplete"]),
                         ([2, 3], [1, 3], [0, 3], [6, 9]))

    def test_a_blank_reply_after_the_result_stops_the_conversation(self):
        data = read("lantern_live")
        data["cases"] = [case for case in data["cases"] if case["conversation"] == "bell"]
        bell = HistoryCLI.call("ring_bell", '{"times":3}')
        for blank in ("", " \t\n"):
            with self.subTest(blank=blank):
                outputs = [[bell], [self.spoken(blank)], [self.spoken("Lantern.")]]
                sockets = []
                rows = list(replay.replay(lambda: Socket(sockets, outputs=outputs), data, 1, "enabled"))
                self.assertEqual([row["status"] for row in rows], ["completed", "completed", "ValueError"])
                self.assertEqual(len(sockets[0].sent), 5)
                total = score(data["cases"], rows, "proposal", 1, history_observations=[])["all"]
                self.assertEqual((total["miss"], total["incomplete"], total["negative_failure"]),
                                 ([0, 1], [2, 3], [1, 1]))

    def test_waits_for_the_previous_connection_to_finish(self):
        response = MagicMock()
        response.__enter__.return_value.read.side_effect = [b'{"state":"busy"}', b'{"state":"idle"}']
        with patch.object(replay.urllib.request.OpenerDirector, "open", return_value=response) as opened:
            replay.wait_until_idle(2682)
        self.assertEqual(opened.call_count, 2)

    def test_every_failure_is_an_incomplete_trial(self):
        data = read("lantern")
        failures = iter(("unconfirmed", "wrong mode", "rejected", "failed", "refused"))
        sockets = []

        def connect():
            failure = next(failures)
            if failure == "refused":
                raise ConnectionRefusedError
            return Socket(sockets, failure)

        rows = list(replay.replay(connect, data, 1, "enabled"))
        self.assertEqual([row["status"] for row in rows],
                         ["ValueError", "ValueError", "ValueError", "failed", "ConnectionRefusedError"])
        self.assertEqual([len(socket.sent) for socket in sockets[:2]], [1, 1])  # Without confirmation, no functions are offered.
        total = score(data["cases"], rows, "proposal", 1, history_observations=[])["all"]
        self.assertEqual((total["incomplete"], total["negative_failure"]), ([5, 5], [3, 3]))

    def test_the_run_record_cannot_be_blank(self):
        for build, model in (("", "m"), ("b", " ")):
            argv = ["replay.py", "/dev/null", "--set", "lantern", "--samples", "1", "--decision-model", "enabled",
                    "--build", build, "--model", model]
            with patch.dict(sys.modules, {"websockets.sync.client": MagicMock()}), patch.object(sys, "argv", argv), \
                    patch("sys.stderr") as stderr, self.assertRaises(SystemExit):
                replay.main()
            self.assertIn("must not be blank", str(stderr.write.call_args_list))


if __name__ == "__main__":
    unittest.main()
