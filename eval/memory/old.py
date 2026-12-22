"""The old memory update: how it builds its request and reads the answer."""
import json


class Old:
    """`consolidate` and `remember` in src/link.rs at 180cad1^, the parent of the commit that removed them."""
    TURNS_KEPT = 20

    def __init__(self, name, start):
        self.name, self.memory, self.turns = name, {"summary": "", "facts": list(start)}, []

    def ask(self, turns):
        # Earlier turns stay in the window, so an update can repeat them.
        self.turns = (self.turns + turns)[-self.TURNS_KEPT:]
        name = self.name
        text = (f"{name}'s memory: {self.compact(self.memory)}\nWhat happened lately; > marks what the player typed or "
                "what happened in the game:\n")
        for turn in self.turns:
            said = turn["player"] if "player" in turn else f"[{turn['event']}] {self.compact(turn['facts'])}"
            text += f"> {said}\n{name}: {turn['reply']}\n"
            if "act" in turn:
                text += f"{name} did {' '.join(turn['act'])}: {turn['result']}\n"
        return (f"You keep the long-term memory of {name}, a companion in a game. Update it with what "
                f"happened: keep what the player confirmed, what {name} said and the actions that "
                'completed. Reply with JSON only: {"summary": "at most 500 characters", '
                '"facts": ["at most 50 facts of at most 160 characters each"]}.'), text

    def answer(self, text):
        if text is None:
            return "incomplete"
        try:
            value = json.loads(text[text.index("{"):text.rindex("}") + 1])
            # Like the original, refuse infinities, NaN and half a surrogate pair.
            json.dumps(value, ensure_ascii=False, allow_nan=False).encode()
        except (ValueError, RecursionError):
            return "rejected"
        summary, facts = value.get("summary"), value.get("facts")
        if not isinstance(summary, str) or not isinstance(facts, list):
            return "rejected"
        facts = [fact.strip()[:160] for fact in facts if isinstance(fact, str)]
        before, self.memory = self.memory, {"summary": summary.strip()[:500], "facts": [f for f in facts if f][:50]}

        def texts(memory):
            return {memory["summary"], *memory["facts"]} - {""}

        # An accepted answer that adds no new text is not a save, whatever it dropped.
        return "saved" if texts(self.memory) - texts(before) else "nothing_new"

    @staticmethod
    def compact(value):
        return json.dumps(value, ensure_ascii=False, separators=(",", ":"))
