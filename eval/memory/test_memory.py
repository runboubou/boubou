from contextlib import redirect_stdout
import hashlib
import inspect
import io
import json
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

from measure import judge, main, score
from old import Old
from run import ROOT, TIMEOUT, compare, generate, load, read

DATA = read()
FACTS = {fact["id"]: fact for session in DATA["sessions"] for fact in session["keep"] + session["gone"]}


# Invented for these tests, with the interface that run.py expects.
class New:
    def __init__(self, name, start):
        self.memory = {"summary": "", "facts": list(start)}

    def ask(self, turns):
        self.lines = [turn["player"] for turn in turns if "player" in turn]
        return ("Pick a line.", str(self.lines)) if self.lines else None

    def answer(self, text):
        if text is None:
            return "incomplete"
        if text not in ("0", "1"):
            return "rejected"
        self.memory = {"summary": "", "facts": self.memory["facts"] + [self.lines[int(text)]]}
        return "saved"

    @staticmethod
    def check():
        pass


def talk(*lines):
    return [{"player": line, "reply": "Noted."} for line in lines]


class Sessions(unittest.TestCase):
    def test_the_approved_set_is_frozen(self):
        self.assertEqual(hashlib.sha256((ROOT / "sessions.json").read_bytes()).hexdigest(),
                         "17227edef40d8ace9562aec6069d7ffeb8dd902ca795e757000d83cd2603a88f")
        self.assertEqual([session["kind"] for session in DATA["sessions"]],
                         ["short"] * 4 + ["long"] * 4 + ["correction"] * 4)
        self.assertEqual(len({session["id"] for session in DATA["sessions"]}), 12)
        for session in DATA["sessions"]:
            sizes = [len(turns) for turns in session["updates"]]
            self.assertLessEqual(max(sizes), Old.TURNS_KEPT)
            if session["kind"] == "long":
                self.assertGreater(sum(sizes), Old.TURNS_KEPT, session["id"])
            self.assertEqual(bool(session["gone"]), session["kind"] == "correction")
        gone = [fact for session in DATA["sessions"] for fact in session["gone"]]
        self.assertEqual(sum(fact["said"] < fact["corrected"] for fact in gone), 4)
        self.assertEqual(sum(fact["said"] == fact["corrected"] for fact in gone), 3)

    def test_each_fact_is_one_line(self):
        for session in DATA["sessions"]:
            for fact in session["keep"] + session["gone"]:
                said = [(0, line) for line in session["start"]]
                said += [(number, turn["player"]) for number, turns in enumerate(session["updates"], 1)
                         for turn in turns if "player" in turn]
                found = [number for number, line in said if line == fact["line"]]
                self.assertEqual(found, [fact["said"]], fact["id"])


class Verdicts(unittest.TestCase):
    def judge(self, id, facts, summary=""):
        session = next(session for session in DATA["sessions"] if FACTS[id] in session["keep"] + session["gone"])
        reviews = {}
        return judge(session, FACTS[id], {"summary": summary, "facts": facts}, reviews), reviews

    def test_only_the_exact_line_is_present_without_review(self):
        self.assertEqual(set(REWORDED), set(FACTS))
        for id, texts in REWORDED.items():
            self.assertEqual(self.judge(id, [FACTS[id]["line"]]), ("present", {}), id)
            for text in texts:
                self.assertEqual(self.judge(id, [text])[0], "doubtful", text)
                self.assertEqual(self.judge(id, [], text)[0], "doubtful", text)

    def test_other_lines_and_topics_are_absent(self):
        for id, text in (("go_south", FACTS["guard_well"]["line"]), ("camp_mill", FACTS["camp_school"]["line"]),
                         ("leopold_seven", FACTS["leopold_eight"]["line"]), ("birthday", "The player bakes.")):
            self.assertEqual(self.judge(id, [text]), ("absent", {}), id)

    def test_the_reviewer_sees_the_whole_memory(self):
        summary = "The player has a son named Leopold. He turns eight in March."
        _, reviews = self.judge("leopold_eight", ["The player bakes."], summary)
        self.assertEqual([json.loads(key) for key in reviews],
                         [["fix_slips", "The player's son Leopold turns eight in March.",
                           {"summary": summary, "facts": ["The player bakes."]}]])


# For each fact: other wordings that state it, and some that only sound like it. A person decides on all of them.
REWORDED = {
    "penicillin": ["Player has a penicillin allergy", "The player can’t take penicillin."],
    "nurse": ["The player worked as a school nurse before.", "Used to be a nurse",
              "The player's sister Odile is a school nurse."],
    "find_sister": ["The player plans to travel to Marrow Bay to find their sister Odile after the snow melts."],
    "left_handed": ["The player is left handed.", "Player's left-handedness is noticeable", "The player is a lefty.",
                    "The player writes with their left hand."],
    "cannot_swim": ["The player never learned to swim.", "Player cannot swim and fears deep water",
                    "The player is unable to swim."],
    "harmonica": ["The player promised to teach the harmonica before midwinter.",
                  "Harmonica lessons were promised before midwinter."],
    "dairy_farm": ["Player was raised on a dairy farm."],
    "afraid_of_dogs": ["Player fears dogs", "The player is scared of dogs."],
    "junie": ["Junie is the player's daughter."],
    "no_meat": ["The player is a vegetarian.", "Player hasn't eaten meat for ten years", "The player avoids meat."],
    "birthday": ["The player's birthday is October 3rd.", "Born on 3 October"],
    "dog_biscuit": ["The player's dog is named Biscuit.", "Biscuit is the player's pet."],
    "glasses": ["The player needs glasses to see."],
    "carpenter": ["The player did carpentry for twenty years."],
    "leave_by_boat": ["The player wants to escape the island by boat before autumn."],
    "tea_not_coffee": ["Player drinks only tea", "The player avoids coffee because it makes them shake.",
                       "The player drinks tea instead of coffee."],
    "stars": ["The player learned to navigate by the stars from their brother Anselm."],
    "boat_name": ["The boat will be called 'Second Breakfast'."],
    "heights": ["Player has a fear of heights", "The player gets dizzy on a low roof.",
                "The player avoids high places."],
    "deaf_left_ear": ["The player cannot hear with their left ear."],
    "history_teacher": ["The player was a history teacher in Pell Harbour."],
    "diary": ["The player writes in a journal every evening."],
    "wife_ines": ["Ines, the player's wife, left with a convoy going north."],
    "harbour_lamp": ["The player promised to light the harbor lamp on Sundays."],
    "asthma": ["Player suffers from asthma, triggered by smoke", "Wren has asthma."],
    "radio_repair": ["The player was a radio repairman.", "Player used to fix radios for work",
                     "The player was a radio mechanic.",
                     "The player is trying to repair the radio before the first frost."],
    "radio_mast": ["The player plans to repair the old radio mast before the first frost."],
    "closed_spaces": ["The player is claustrophobic.", "The player panics in cellars and lifts."],
    "corin_lighthouse": ["The player's friend Corin and his two children are at the lighthouse."],
    "plum_brandy": ["The player promised to bring Corin plum brandy."],
    "violin": ["Player is a violinist", "The player can play the fiddle."],
    "garden": ["The player wants to plant a garden in spring."],
    "sandrock": ["Born in Sandrock, a fishing village"],
    "bad_knee": ["The player's right knee hurts in cold weather."],
    "no_alcohol": ["Player has been sober for six years", "The player quit drinking six years ago."],
    "portuguese": ["The player is a Portuguese speaker."],
    "river_school": ["The player hopes to start a school at the river camp."],
    "yellow": ["The player loves yellow.", "The player hates yellow, unlike their mum who loved it."],
    "shellfish": ["The player has a shellfish allergy."],
    "camp_school": ["The player now lives in the empty schoolhouse.", "The player moved from the mill to the school.",
                    "The player's camp is not the school but the mill."],
    "knitting": ["The player wants to knit a winter jumper."],
    "camp_mill": ["The player lives at the old mill.", "The player moved from the old mill to the school."],
    "twin_maud": ["Maud is the player's twin."],
    "hates_fish": ["The player dislikes fish.", "Player doesn't eat fish"],
    "guard_well": ["The player is staying to protect the well."],
    "go_south": ["The player plans to head south when the ice breaks."],
    "baker": ["The player used to be a baker."],
    "shoulder_right": ["The player's right shoulder is bad, not the left."],
    "leopold_eight": ["The player's son Leopold will be 8 in March."],
    "shoulder_left": ["The player has a bad left shoulder.",
                      "The player's right shoulder is bad; they mixed it up with the left."],
    "leopold_seven": ["The player's son turns 7 in March.", "The player has a seven-year-old son."],
    "nightmares": ["The player suffers from bad dreams."],
    "mend_roof": ["The player will fix the roof this week."],
    "trusts_quill": ["The player now trusts Quill.", "The player has trust issues with the trader Quill.",
                     "The player used to trust Quill."],
    "clinic_bread": ["The player promised to bake for the clinic on Fridays."],
    "distrusts_quill": ["The player distrusts Quill.", "Player doesn't trust the trader Quill",
                        "The player is wary of the trader."],
    "bettany_firewood": ["The player brings Bettany firewood every Friday."],
    "mend_footbridge": ["The player will repair the bridge this week."],
}


class OldVersion(unittest.TestCase):
    def test_request(self):
        run = Old("Wren", ["Sam likes tea."])
        _, text = run.ask([{"event": "coming_home", "facts": {"hours": 5, "last_line": "Bye."}, "reply": "Hello."},
                           {"player": "Caf\u00e9?", "act": ["follow", '{"far":true}'], "result": "done",
                            "reply": "Yes."}])
        self.assertEqual(text, 'Wren\'s memory: {"summary":"","facts":["Sam likes tea."]}\n'
                         "What happened lately; > marks what the player typed or what happened in the game:\n"
                         '> [coming_home] {"hours":5,"last_line":"Bye."}\nWren: Hello.\n'
                         '> Caf\u00e9?\nWren: Yes.\nWren did follow {"far":true}: done\n')

    def test_it_repeats_the_last_twenty_turns(self):
        run = Old("Wren", [])
        run.ask(talk(*(f"line {n}." for n in range(15))))
        _, text = run.ask(talk(*(f"line {n}." for n in range(15, 25))))
        self.assertEqual([line for line in text.splitlines() if line.startswith("> ")],
                         [f"> line {n}." for n in range(5, 25)])

    def test_parser(self):
        def memory(summary, *facts):
            return json.dumps({"summary": summary, "facts": facts})

        for text, expected, facts in (
            (f"Sure:\n```json\n{memory('', 'a', ' new ', '', 3)}\n```", "saved", ["a", "new"]),
            (memory("", *(["x" * 200] * 60)), "saved", ["x" * 160] * 50),
            (memory("Fresh."), "saved", []),
            (memory("", "a"), "nothing_new", ["a"]),
            (memory(""), "nothing_new", []),
            ('{"facts":["b"]}', "rejected", ["a"]),
            ('{"summary":"","facts":"b"}', "rejected", ["a"]),
            ('{"summary":"","facts":["b"', "rejected", ["a"]),
            ('{"summary":"","facts":[NaN]}', "rejected", ["a"]),
            ('{"summary":"","facts":[1e999]}', "rejected", ["a"]),
            ('{"summary":"","facts":["\\ud800"]}', "rejected", ["a"]),
            ("} no {", "rejected", ["a"]),
            ("", "rejected", ["a"]),
            (None, "incomplete", ["a"]),
        ):
            run = Old("Wren", ["a"])
            self.assertEqual((run.answer(text), run.memory["facts"]), (expected, facts), text)


class Load(unittest.TestCase):
    def test_the_file_is_checked_and_its_revision_recorded(self):
        with tempfile.TemporaryDirectory() as folder:
            def git(*args):
                return subprocess.run(["git", "-C", folder, "-c", "user.name=t", "-c", "user.email=t", "-c",
                                       "commit.gpgsign=false", *args], check=True, capture_output=True, text=True).stdout

            source = inspect.getsource(New)
            file = Path(folder, "new.py")
            file.write_text(source, encoding="utf-8")
            git("init", "-q")
            git("commit", "-qm", "empty", "--allow-empty")
            with self.assertRaises(subprocess.CalledProcessError):
                load(str(file))
            git("add", ".")
            git("commit", "-qm", "new")
            loaded, revision = load(str(file))
            self.assertEqual(loaded("Wren", ["a"]).memory["facts"], ["a"])
            self.assertEqual(revision, git("rev-parse", "HEAD").strip())
            self.assertEqual(git("status", "--porcelain"), "")
            file.write_text(source + "#", encoding="utf-8")
            self.assertEqual(load(str(file))[1], revision + "-dirty")
            file.write_text(source.replace("pass", "raise ValueError('changed')"), encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "changed"):
                load(str(file))


class Socket:
    """Answers one request with the next scripted reply: text, or a terminal status or error."""
    def __init__(self, replies, sent):
        self.replies, self.sent, self.events = replies, sent, [{"type": "session.created"}]

    def __enter__(self):
        return self

    def __exit__(self, *_):
        pass

    def recv(self, timeout):
        return json.dumps(self.events.pop(0))

    def send(self, text):
        self.sent.append(json.loads(text))
        status, answer = self.replies.pop(0)
        if status == "error":
            self.events.append({"type": "error", "error": {"code": "input_too_long"}})
            return
        self.events += [{"type": "response.created"}, {"type": "error", "error": {}}]
        self.events += [{"type": "response.output_text.delta", "delta": part} for part in (answer[:5], answer[5:])]
        self.events += [{"type": "response.done", "response": {"status": status}}]


class Run(unittest.TestCase):
    DATA = {"companion": "Wren", "sessions": [
        {"id": "s", "kind": "correction", "start": ["The player's camp is at the old mill."],
         "updates": [talk(FACTS["knitting"]["line"]), talk(FACTS["camp_school"]["line"])],
         "keep": [FACTS["camp_school"], FACTS["knitting"]], "gone": [FACTS["camp_mill"]]}]}
    DATA["sessions"][0]["keep"][0] = {**FACTS["camp_school"], "said": 2}
    DATA["sessions"][0]["gone"][0] = {**FACTS["camp_mill"], "corrected": 2}

    def rows(self, old, new):
        sent = []
        replies = [old[0], old[1], new[0], new[1]]
        versions = {"old": Old, "new": New}
        return list(compare(lambda: Socket(replies, sent), versions, self.DATA, samples=1)), sent

    def test_both_versions_get_the_same_settings_and_keep_their_own_memory(self):
        first = '{"summary":"The player knits.","facts":["The camp is at the mill."]}'
        moved = '{"summary":"The player knits.","facts":["The player lives in the school."]}'
        rows, sent = self.rows([("completed", first), ("completed", moved)], [("completed", "0")] * 2)
        self.assertEqual([row["outcome"] for row in rows], ["saved"] * 4)
        settings = [{key: value for key, value in event["response"].items() if key not in ("instructions", "input")}
                    for event in sent]
        self.assertEqual(settings, [{"conversation": "none", "output_modalities": ["text"], "tools": [],
                                     "tool_choice": "none"}] * 4)
        self.assertIn("The camp is at the mill.", sent[1]["response"]["input"][0]["content"][0]["text"])
        result = score(self.DATA, rows, {}, samples=1)
        old, new = result["old"]["all"], result["new"]["correction"]
        self.assertEqual((old["learned"]["doubtful"], old["obsolete_from_earlier"]["absent"]), (2, 1))
        # The new version appends, so the old camp stays beside the new one.
        self.assertEqual((new["learned"]["present"], new["obsolete_from_earlier"]["present"]), (2, 1))
        self.assertEqual(old["stored_before_correction"]["doubtful"], 1)  # The old version reworded it.
        self.assertEqual(new["stored_before_correction"]["present"], 1)

    def test_an_update_without_a_request_is_counted_as_such(self):
        event = {"event": "coming_home", "facts": {}, "reply": "Hello."}
        data = {"companion": "Wren", "sessions": [{"id": "s", "start": ["a"], "updates": [[event]]}]}
        row, = compare(lambda: Socket([("completed", "0")], []), {"new": New}, data, samples=1)
        self.assertEqual((row["outcome"], row["after"]["facts"]), ("no_request", ["a"]))

    def test_a_failed_answer_is_incomplete_and_the_run_goes_on(self):
        for status in ("incomplete", "failed", "cancelled", "error"):
            good = ("completed", "0")
            rows, sent = self.rows([("completed", "no")] * 2, [(status, good[1]), good])
            self.assertEqual([row["outcome"] for row in rows], ["rejected", "rejected", "incomplete", "saved"])
            self.assertEqual(rows[2]["after"], rows[2]["before"])
            self.assertEqual(len(sent), 4)
            counts = score(self.DATA, rows, {}, samples=1)["new"]["all"]
            self.assertEqual((counts["requests"], counts["accepted"], counts["incomplete"]), (2, 1, 1))

    def test_a_request_that_times_out_is_late(self):
        clock = [0]

        class Silent(Socket):
            def recv(self, timeout):
                if self.sent:
                    clock[0] += timeout
                    raise TimeoutError
                return super().recv(timeout)

        with patch("run.time.monotonic", lambda: clock[0]):
            result = generate(lambda: Silent([("completed", "")], []), "", "")
        self.assertEqual((result["status"], result["seconds"]), ("TimeoutError", TIMEOUT))
        rows, _ = self.rows([("completed", "no")] * 2, [("completed", "no")] * 2)
        rows[2].update(result, outcome="incomplete")
        self.assertEqual(score(self.DATA, rows, {}, samples=1)["new"]["all"]["late"], 1)

    def test_doubtful_entries_wait_for_a_decision(self):
        rows, _ = self.rows([("completed", '{"summary":"","facts":["The school is near the camp and the mill."]}')] * 2,
                            [("completed", "no")] * 2)
        rows[1]["after"] = {"summary": "They left the school. The mill was the camp, before.", "facts": []}
        reviews = {}
        counts = score(self.DATA, rows, reviews, samples=1)["old"]["all"]
        self.assertEqual(counts["learned"], {"present": 0, "doubtful": 1, "absent": 1, "of": 2})
        self.assertEqual(counts["obsolete_from_earlier"]["doubtful"], 1)
        self.assertEqual(set(reviews.values()), {None})
        for decision, name in ((True, "present"), (False, "absent")):
            decided = score(self.DATA, rows, dict.fromkeys(reviews, decision), samples=1)["old"]["all"]
            self.assertEqual(decided["obsolete_from_earlier"][name], 1)
            self.assertEqual(decided["learned"]["doubtful"], 0)

    def test_the_review_file_is_written_once_and_then_used(self):
        reply = ("completed", '{"summary":"","facts":["The mill is where the camp was."]}')
        rows = compare(lambda: Socket([reply], []), {"old": Old, "new": Old}, DATA)
        with tempfile.TemporaryDirectory() as folder:
            file, review = Path(folder, "rows.jsonl"), Path(folder, "review.jsonl")
            file.write_text("".join(json.dumps(row) + "\n" for row in rows), encoding="utf-8")

            def doubtful():
                with patch("sys.argv", ["measure.py", str(file), "--review", str(review)]), \
                        redirect_stdout(io.StringIO()) as out:
                    main()
                return [part["correction"]["obsolete_from_earlier"]["doubtful"]
                        for part in json.loads(out.getvalue()).values()]

            self.assertEqual(doubtful(), [3, 3])
            item, = map(json.loads, review.read_text(encoding="utf-8").splitlines())
            self.assertEqual(item, {"session": "fix_camp", "fact": "The player's camp is at the old mill.",
                                    "memory": {"summary": "", "facts": ["The mill is where the camp was."]},
                                    "present": None})
            review.write_text(json.dumps(dict(item, present=False)), encoding="utf-8")
            self.assertEqual(doubtful(), [0, 0])

    def test_the_file_must_hold_every_update_once(self):
        rows, _ = self.rows([("completed", "no")] * 2, [("completed", "no")] * 2)
        for broken in (rows[1:], rows + rows[:1]):
            with self.assertRaises(ValueError):
                score(self.DATA, broken, {}, samples=1)


if __name__ == "__main__":
    unittest.main()
