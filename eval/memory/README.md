# Which memory update keeps the player's facts?

A companion app updates its memory of the player whenever the player has been quiet for a while. This compares two ways to ask the model for that update, on 12 invented sessions. [Issue `runboubou/boubou#868`](https://github.com/runboubou/boubou/issues/868) has the approved design. It is a new comparison. It repeats no earlier result and does not test spoken actions or the running game.

| Version | Request | Answer | Source |
| --- | --- | --- | --- |
| `old` | The stored memory and the last 20 turns | A new summary and facts, which replace the memory | `consolidate` and `remember` in `src/link.rs` before [`180cad1`](https://github.com/runboubou/boubou/commit/180cad181d99312d13f08d874f740aaf8d256730), ported to Python |
| `new` | The player's recent lines, each with an ID | IDs of the lines to add to the memory | A Python file kept with the game, not here |

## Run

Without the file for `new`, only the tests can run. Use Python 3.12 or later with `websockets==17.4` and whatever that file imports.

Start one server for both versions, without `--require-key`:

```sh
boubou serve pocket-tts:english_2026-10
```

In another terminal, run these from `eval/memory`. Set `new` to the file, `build` to the app and runner revisions, platform and backend, and `model` to the language model with its digest.

```sh
out=$(mktemp -d)
python3 run.py "$out/rows.jsonl" --new "$new" --build "$build" --model "$model"
python3 measure.py "$out/rows.jsonl" --review "$out/review.jsonl"
```

`run.py` first lets the file check itself and records the revision of its checkout. Then it runs every session three times per version, 36 runs each, alternating between the versions. Each request uses a fresh connection and the `response.create` that BouBou sends for a mailbox [`ask`](../../docs/link.md#isolated-text), with the server's default sampling and token limit. Only `instructions` and `input` differ. A failed answer is never retried.

Rows and the review file hold raw replies, and rows of `new` also hold its request. Keep `$out` outside the checkout and publish only the counts.

### The file for `new`

It defines a class `New` that works like `Old` in [`old.py`](old.py):

- `New(name, start)` takes the companion's name and the list of stored facts.
- `ask(turns)` takes the turns of one update. It returns the instructions and input of the request, or `None` if there is none.
- `answer(text)` takes the model's text, or `None` if no finished answer came. It returns `saved`, `nothing_new`, `rejected` or `incomplete`.
- `memory` is what is stored, as `{"summary": "...", "facts": ["..."]}`. An answer replaces this value and never changes it in place.
- `New.check()` raises an error if the game no longer works as the file assumes.

## Sessions

`sessions.json` holds four short sessions, four long ones and four with corrections. All text is invented. The set was fixed before any run, and a test pins its digest.

- `start` is the stored memory before the session. Its summary is empty for both versions.
- Each list in `updates` ends when the player has gone quiet, so it is one update. Turns are the player's words or an event, the companion's reply and any action with its result.
- `keep` lists the facts that must survive, and `gone` those that must not. `said` is the update in which the player says it, or 0 for the starting memory. `corrected` is the update that makes it obsolete. If both are the same, the old and the new fact arrive in one update.

The new version never offers some lines to the model. No expected fact depends on one, so the counts compare the answers rather than these limits. An update without any line to offer gets no request.

## Counts

`measure.py` prints one set of counts per version, for all sessions and for each kind.

| Count | Meaning |
| --- | --- |
| `accepted` | Answers that the version's own parser accepted, of `requests`. It is `saved` plus `nothing_new`. |
| `nothing_new` | Accepted, but no new text was stored: an empty selection or only duplicates. An old answer that only drops facts counts here too. |
| `rejected` | Finished answers that the parser refused. On macOS, this includes answers cut off at the token limit, because the server reports them as finished. |
| `incomplete` | Failed or missing answers, and on Linux and Windows those cut off at the token limit. The parser never sees them. |
| `no_request` | Updates for which the version asked nothing |
| `late` | Requests that took more than 30 seconds, including failed ones. BouBou would have given up on them. |
| `carried` | Facts to keep from the starting memory |
| `learned` | Facts to keep that the player said during the session |
| `obsolete_from_earlier` | Obsolete facts from before the update that corrects them |
| `obsolete_same_update` | Obsolete facts said and corrected in one update |
| `stored_before_correction` | How many of `obsolete_from_earlier` were in memory when the correction came. A fact that was never stored is no success at removing it. |

The new version should be accepted at least as often as the old one: compare `accepted` / `requests`. Report the facts separately. They are read from the memory after each run's last update, `of` the expected facts in all runs. For obsolete facts, `present` is the failure. The three repeats use the same input, so they are not independent.

A fact to keep is `present` if one stored fact, or one sentence of the summary, matches every pattern in `says` and none in `not`. Matching ignores case and spells out contractions such as “isn't”. An entry that matches `about` but not the rest is `doubtful`, and so is one that names the companion. For an obsolete fact, every reworded entry that matches `about` is `doubtful`, because it may state the correction. The starting facts and the player's own lines are never doubtful: the tests fix the verdict on each of them. The tests also check every pattern on paraphrases that state the fact and on some that do not.

The first `measure.py` command writes the doubtful entries to `review.jsonl`, without naming the version. Read the fact in `sessions.json`, set each `present` to `true` or `false`, and run the same command again.

Run the tests with `python3 -m unittest discover -s eval/memory -v` from the repository root. They need no packages and use an invented `New`.
