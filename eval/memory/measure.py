"""Count accepted answers and surviving facts, separately, from the rows that run.py wrote."""
import argparse
from collections import Counter
import json
import re

from run import SAMPLES, read

OUTCOMES = ("saved", "nothing_new", "rejected", "incomplete", "no_request")
LATE = 30  # BouBou gives up on a memory answer after this many seconds.


def plain(text):
    """One spelling for negations, so that the patterns need only "not"."""
    text = text.lower().replace("\u2019", "'")
    for short, full in (("can't", "can not"), ("cannot", "can not"), ("won't", "will not"), ("n't", " not")):
        text = text.replace(short, full)
    return text


def verdict(fact, entry, companion, verbatim=False):
    """Whether one stored entry states the fact: "present", "absent", or "doubtful" for a person to decide."""
    def found(pattern):
        return re.search(pattern, plain(entry))

    if not found(fact["about"]):
        return "absent"
    stated = all(map(found, fact["says"])) and not found(fact["not"])
    if verbatim:  # The tests pin the verdict on every line of the sessions.
        return "present" if stated else "absent"
    # No word list tells an obsolete fact from every wording of its correction, so a person decides.
    # An entry that names the companion may be about the companion.
    return "present" if stated and "corrected" not in fact and companion.lower() not in entry.lower() else "doubtful"


def judge(session, fact, memory, companion, reviews):
    """The verdict on a whole memory. `reviews` collects the doubtful entries and holds the decisions."""
    lines = {*session["start"], *(turn["player"] for turns in session["updates"] for turn in turns if "player" in turn)}
    entries = memory["facts"] + [part for part in re.split(r"(?<=[.!?])\s+", memory["summary"]) if part]
    verdicts = [(verdict(fact, entry, companion, entry in lines), entry) for entry in entries]
    if any(result == "present" for result, _ in verdicts):
        return "present"
    doubtful = [entry for result, entry in verdicts if result == "doubtful"]
    if not doubtful:
        return "absent"
    key = json.dumps([session["id"], fact["id"], doubtful])
    decision = reviews.setdefault(key, None)
    return "doubtful" if decision is None else "present" if decision else "absent"


def score(data, rows, reviews, samples=SAMPLES):
    expected = Counter((version, session["id"], sample, number)
                       for version in ("old", "new") for session in data["sessions"]
                       for sample in range(samples) for number in range(1, len(session["updates"]) + 1))
    if Counter((row["version"], row["session"], row["sample"], row["update"]) for row in rows) != expected:
        raise ValueError("The file must hold every update of every run exactly once")
    by_key = {(row["version"], row["session"], row["sample"], row["update"]): row for row in rows}
    name, result = data["companion"], {}
    for version in ("old", "new"):
        for kind in ("all", "short", "long", "correction"):
            sessions = [session for session in data["sessions"] if kind in ("all", session["kind"])]
            ids = {session["id"] for session in sessions}
            answers = [row for row in rows if row["version"] == version and row["session"] in ids]
            outcomes = Counter(row["outcome"] for row in answers)
            facts = {group: Counter() for group in
                     ("carried", "learned", "obsolete_from_earlier", "obsolete_same_update",
                      "stored_before_correction")}
            for session in sessions:
                for sample in range(samples):
                    final = by_key[version, session["id"], sample, len(session["updates"])]["after"]
                    for fact in session["keep"]:
                        group = "learned" if fact["said"] else "carried"
                        facts[group][judge(session, fact, final, name, reviews)] += 1
                    for fact in session["gone"]:
                        earlier = fact["said"] < fact["corrected"]
                        group = "obsolete_from_earlier" if earlier else "obsolete_same_update"
                        facts[group][judge(session, fact, final, name, reviews)] += 1
                        if earlier:
                            before = by_key[version, session["id"], sample, fact["corrected"]]["before"]
                            facts["stored_before_correction"][judge(session, fact, before, name, reviews)] += 1
            result.setdefault(version, {})[kind] = {
                "requests": len(answers) - outcomes["no_request"],
                "accepted": outcomes["saved"] + outcomes["nothing_new"],
                **{outcome: outcomes[outcome] for outcome in OUTCOMES},
                "late": sum(row.get("seconds", 0) > LATE for row in answers),
                **{group: {**{key: count[key] for key in ("present", "doubtful", "absent")}, "of": count.total()}
                   for group, count in facts.items()}}
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("rows")
    parser.add_argument("--review", help="doubtful entries, one JSON object per line. Created if it does not exist; "
                                         "otherwise its decisions are used")
    args = parser.parse_args()
    with open(args.rows, encoding="utf-8") as file:
        rows = [json.loads(line) for line in file]
    reviews = {}
    new = False
    if args.review:
        try:
            with open(args.review, encoding="utf-8") as file:
                for item in map(json.loads, file):
                    if item["present"] not in (True, False, None):
                        raise ValueError(f"present must be true, false or null: {item}")
                    reviews[json.dumps([item["session"], item["fact"], item["entries"]])] = item["present"]
        except FileNotFoundError:
            new = True
    print(json.dumps(score(read(), rows, reviews), indent=2))
    if new:
        with open(args.review, "x", encoding="utf-8") as file:
            for key in sorted(reviews):
                session, fact, entries = json.loads(key)
                print(json.dumps({"session": session, "fact": fact, "entries": entries, "present": None}), file=file)


if __name__ == "__main__":
    main()
