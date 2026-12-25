# When does a spoken assistant propose an action?

Run these checks from `eval/actions`. The [study design](https://github.com/runboubou/boubou/issues/305) separates routing, generated calls, proposals accepted by the runner and observed application effects. A correct prediction at one stage does not prove the next. Use synthetic inputs only. Keep raw model replies and traces outside the checkout.

## Reproduce native tool choice

Use Python 3.12.3 and a dedicated [llama.cpp b11960 server](https://github.com/ggml-org/llama.cpp/releases/tag/b11960) with the [Linux CUDA build](../../packaging/qwen/build_runner.py). Download [Qwen3.5-4B Q4_K_M](https://huggingface.co/unsloth/Qwen3.5-4B-GGUF/blob/e87f176479d0855a907a41277aca2f8ee7a09523/Qwen3.5-4B-Q4_K_M.gguf) and check SHA-256 `00fe7986ff5f6b463e62455821146049db6f9313603938a70800d1fb69ef11a4`. Use the same server for all three runs and leave sampling at its defaults.

```sh
llama-server -m "$GGUF" --alias qwen --host 127.0.0.1 --port 19305 \
  -ngl 999 -c 32768 -np 1 -fa on --reasoning off --no-mmproj --no-webui --offline
```

In another terminal, set `out` to a new directory. Each run sends the 500 cases in file order, with five consecutive samples per case. The request seed increments by one per trial. A single slot allows prefix reuse. Never select a seed after seeing the outcome.

```sh
out=$(mktemp -d)
for seed in 10000 20000 30000; do
  python3 baseline.py "$out/$seed.jsonl" --seed "$seed"
  python3 score.py generated "$out/$seed.jsonl" --samples 5
done
```

The system frame uses the [speech-to-speech 1.1.0 voice template](https://github.com/huggingface/speech-to-speech/blob/8ebde045cb7d72f5acd55327b80cfa1670a33936/src/speech_to_speech/LLM/voice_prompt.py) ([Apache 2.0](https://www.apache.org/licenses/LICENSE-2.0)) with BouBou's English rules. The companion background and instructions are a fixed fictional test fixture, copyright (c) 2026 Boubou, under the [MIT license](../../LICENSE). The player name is a fixture as well. No save or conversation is used. Varying the companion instructions can materially change both error rates. Hold the frame fixed when comparing strategies.

## Train and check the encoder

All corpora are synthetic. `train.json` contains 6,950 English cases across 24 invented apps. Skip 16 with no offers. Use the 1,130 cases from drone controller, strategy advisor, camera and lab arm for epoch selection. Train on the remaining 5,804. Set A has 420 cases for threshold selection. Set B has 500 cases in three other apps. B was already used in development. Reserve `paired.json` and [`reports.json`](#words-after-a-report) for acceptance.

The recipe has produced two checkpoints. BouBou uses R3-S3, pinned in [`decision-model.json`](../../packaging/qwen/decision-model.json). The runner also loads R2-S1, for a host that still pins it, and rejects any other checkpoint name.

| Checkpoint | Cases in `train.json` | Epoch selection / training | Seed | Threshold | Weights SHA-256 |
| --- | --- | --- | --- | --- | --- |
| [R2-S1](https://huggingface.co/runboubou/action-decider-149m/tree/f50347678cee47873fd48798b8ccfbcca63b3414) | the first 6,156 | 1,010 / 5,130 | 1 | 0.13 | `0316e1504c416857f6a9035da56e2c283d7a34c488b0313c74d905be80c5e936` |
| [R3-S3](https://huggingface.co/runboubou/action-decider-149m/tree/c728641eaf1cd3f1be77503b41378a517d3ccbdf) | all 6,950 | 1,130 / 5,804 | 3 | 0.16 | `86c141694f902d927814f99f10480cb5ef509126ae59d11db040e43013af75df` |

The 794 newer cases have IDs that start with `s-`. In all of them the assistant has just spoken, mostly to report a finished or failed action, to offer one or to ask for a detail.

Use a fresh environment on a CUDA device. The reference run used Python 3.12.3, CUDA 13.2 and an RTX 5070 Ti. The script loads only a local model and checks all five base files. It never runs code from the model repository.

```sh
python3 -m pip install torch==2.15.0 transformers==5.27.1 tokenizers==0.23.3 \
  safetensors==0.8.0 numpy==2.5.5 huggingface-hub==2.7.0 triton==3.9.0
hf download tasksource/tasksource-decider-nano --revision 2c7c01ffe5aba74dd15968cf38b0fdc83d1f3810 \
  config.json decider_config.json tokenizer.json tokenizer_config.json model.safetensors --local-dir "$out/base"
HF_HUB_OFFLINE=1 python3 encoder.py train "$out/base" "$out/trained" --seed 3
HF_HUB_OFFLINE=1 python3 encoder.py evaluate "$out/trained" "$out/routes.jsonl"
python3 score.py route "$out/routes.jsonl" --samples 1
```

This is the recipe of R3-S3. For R2-S1, train in a copy with the older cases:

```sh
mkdir "$out/r2" && cp *.py *.json "$out/r2"
git show 082eaad5:./train.json > "$out/r2/train.json"
HF_HUB_OFFLINE=1 python3 "$out/r2/encoder.py" train "$out/base" "$out/trained-r2" --seed 1
```

- Four epochs, batches of eight turns, BF16 autocast, AdamW, 2e-5 peak learning rate before decay, weight decay 0.01 and gradient clipping at 1. The first tenth of the steps ramps the learning rate up while linear decay runs across all steps: 2,904 for R3-S3 and 2,568 for R2-S1. Retain the epoch with the lowest validation loss.
- Put current words first, followed by earlier turns and compact sorted JSON state. The research recipe keeps the first 256 context tokens and 64 per option, followed by a separator. Pool only the option tokens and separator. Softmax over the private speech option at index zero and all offered options. The app can use names such as `talk` and `other`.
- In FP32 on A, select the threshold on 0.05 through 0.99 in steps of 0.01 minimizing (misses + wrong functions) / requests + calls / negatives. Break ties by closeness to 0.5, then by lower threshold. Route when one minus the speech probability reaches the threshold. Score B once with that threshold. Report wrong functions divided by requests **with calls** for the release check.
- For R3, seeds 1, 2 and 3 were trained. Each got its own threshold on A, and the seed with the lowest cost on A was taken. The costs were 0.1641, 0.1937 and 0.1632, so seeds 1 and 3 differ by less than one case. These scores came from the [runner's own scorer](../../packaging/qwen/boubou_decision.py) in CUDA FP16. `encoder.py evaluate` in FP32 selects the same threshold for R3-S3.
- A retraining run can yield different weights, even with the same seed, and needs its own calibration. To reproduce the routing results of R2-S1 or R3-S3, use its published weights. Always report the actual digest.

## Score a runner or app

Run `python3 score.py proposal FILE --samples 1 --set paired`. Use one JSON line per trial, a separate file for each platform, input channel and strategy, and the declared number of samples per case. The default set is B. Each row needs `id`, zero-based `sample`, `stage` and terminal `status`. Missing or incomplete rows count as failures. Duplicate or extra rows invalidate the file.

| Stage | Evidence |
| --- | --- |
| `route` | A function name in `route`, or null for speech. This score is internal. |
| `generated` | The model's full `calls` array and final `text`. |
| `proposal` | Only the completed calls the app actually received and the final text. Each call has `call_id`, `status`, `name` and JSON-encoded `arguments`. |
| `effect` | Add an ordered `effects` list of every observed operation with its name and decoded arguments, including intermediate effects, plus the app's observed `outcome`. Use explicit empty lists for no calls or no effects. |

The tests verify the complete expected objects against the fixtures' schemas. Exact calls require equality of keys, JSON types and values, including target identity. Nested state in the office controls represents Realtime context. For the flat mailbox, use the companion cases. A repeat is successful only once. For `duplicate`, keep the original proposal in `calls`. Deliver it again with the same ID and then with a new ID for the same operation. Record those two injections in `replays`. For `cancel`, cancel after receiving the proposal and before applying it. Have a reviewer record `asked_about` only when the reply asks for that missing detail. A question mark alone earns nothing.

Report small talk, traps and unavailable requests both separately and pooled. Keep already-running and ambiguous cases separate. Use `negative_failure` alongside `negative_call` so silence or a timeout cannot improve the result. The intervals are 95% Wilson intervals per trial. Repeated samples on the same input are correlated. Report all three runs separately.

### Compare two runners

`replay.py --set paired` sends the paired cases over Realtime, with each app's own instructions, state and history. Start the server as [below](#words-after-an-unrelated-action), then run this once per server. Set `side` and `build` for each one, for example `side=old` and then `side=new`:

```sh
python3 replay.py "$out/${side:?}.jsonl" --set paired --samples 5 --decision-model enabled \
  --build "$build" --model "$model" &&
  python3 score.py proposal "$out/$side.jsonl" --samples 5 --set paired
```

A rule that moves from the runner into the apps needs a fixture for each side. Run a copy of these scripts with the older `paired.json` against the older runner. Change only the apps' instructions between the two: the decision model reads names and descriptions, not instructions, so its input stays the same. Assisted decisions are generated without sampling, so five samples of a case are not five independent answers. Compare case by case.

### Words after a report

`reports.json` has 319 cases in eight apps that no other set uses: 157 requests, 98 chats, 55 traps and nine unavailable requests. Each `line` follows something the assistant just said, such as “A red flare went up and lit the whole bay.” It was written separately from the training cases. Keep it out of training, epoch selection, and the choice of a seed or threshold.

```sh
HF_HUB_OFFLINE=1 python3 encoder.py evaluate "$out/trained" "$out/reports.jsonl" --set reports
python3 score.py route "$out/reports.jsonl" --samples 1 --set reports
```

For proposals, use the commands in [Compare two runners](#compare-two-runners) with `--set reports`. The scorer also prints counts per `situation`. A case fixes the function but not its arguments, so there is no `exact_call`.

| `situation` | The latest words |
| --- | --- |
| `words` | ask for words only, such as a translation |
| `talk` | are small talk, or ask for an action that is not offered (the nine `unavailable` cases) |
| `closing` | answer an open question such as “Anything else?”, or accept an offered joke, story or fact (nine cases). Only `test1-102` asks for an action |
| `fresh` | ask for something new |
| `offer-yes`, `offer-no` | accept an action that the assistant offered, or decline or postpone it |
| `failed-retry`, `failed-talk` | ask to try again after a failure, or only comment on it |
| `repeat` | ask for the same action again |
| `answer` | give a detail that the assistant asked for |

## Replay stale action intent

`history.json` is held out from training, threshold selection and the B and paired runs. It freezes the four reported turns from [Issue `runboubou/boubou#729`](https://github.com/runboubou/boubou/issues/729) and matched controls: the same words after a completed operation, after a pending confirmation, or without a call in the history. The 18 cases include seven clear requests (four with arguments), five chats, five traps and one ambiguous recipient. These are fixed contrasts, not an estimate of in-game frequency. See [Spec Issue `runboubou/boubou#305`](https://github.com/runboubou/boubou/issues/305) and [Spec Issue `runboubou/boubou#168`](https://github.com/runboubou/boubou/issues/168).

For each trial, open a fresh real `/v1/realtime` connection. Use a provisioned build and the [Realtime tool negotiation](../../API.md#optional-decision-model):

1. After `session.created`, send `session.update` with session `type: "realtime"`, `tools: []`, `tool_choice: "auto"`, `max_output_tokens: 128` and `decision_model: "enabled"`. Require both `session.decision_model: "enabled"` and top-level `decision_model_confirmed: true` on the same `session.updated`. Do not fall back to native on rejection or missing confirmation.
2. Send each `prefix` item in order with `conversation.item.create` and wait for its matching `conversation.item.created`. Keep historical calls and their simulated outputs intact. Do not generate any of these turns or append anything to the prefix.
3. In `case.offered` order, look up each tool in the domain catalog and add `type: "function"`. Register those exact offers, keep `auto`, and wait for `session.updated`. Do not add instructions or context. The parcel context is already the first prefix item.
4. Send `response.create` with `output_modalities: ["text"]`, `max_output_tokens: 128` and an `input` array containing only the latest `line` in a user message with `input_text`. Keep the default conversation so it reads the prefix. Track `response.created` and wait for its matching `response.done`. Use only that response's final observed text and calls, not deltas or the injected prefix. Never execute a function or send any new call receipt. Close the connection.

Compare native `auto` in a separate set of fresh connections with assistance disabled. Keep the fixture, transport, LLM and settings matched. Record the actual app/build and runner revisions, platform/backend, SDK and LLM versions and weight digests, decision checkpoint/threshold for assisted runs, and sampling settings and seeds. [`replay.py`](replay.py) follows these four steps. `baseline.py` and `encoder.py` do not replay this transport. The scorer does not collect traces, perform replay, or infer one stage from another.

```sh
python3 score.py route ROUTES.jsonl --set history --samples 1
python3 score.py proposal PROPOSALS.jsonl --set history --samples 1
```

Use separate JSONL files with `id`, `sample`, `stage` and terminal `status` as above. The scorer prints pooled and per-domain counts, then one JSON observation for every scheduled case/sample, including missing trials. The history and lantern sets reject other stages and calibration rows.

- **Route:** The public socket does not expose the classifier score, threshold, checkpoint or selection. For a route run, capture locally in a disposable eval-only copy at [`resolve()`'s assisted branch](../../packaging/qwen/boubou_actions.py#L211-L226). Record `score` as `probability` from the one real `decider.score(...)` return (one minus the private speech probability), `threshold` as `decider.threshold` and `checkpoint` as the loaded snapshot's identifier (`checkpoint` in `boubou.json` plus revision or model digest). `preferred` is a zero-based index into `tools` as passed to `score`; capture `tools[preferred]["name"]` **before** the branch clears or reorders the list. Keep that name separately in the capture even when policy suppresses tools. In the scored row, record the actual policy result: `route: null` if it cleared the offers, or `route` set to the preferred offered name it put first while keeping native `auto`. A first-place preference does not authorize a call. Score the recorded selection, not one reconstructed later from the probability or the proposal.
- **Attribution:** Use one fresh connection and a single explicit query per trial, with no other traffic to the eval runner. With a process per trial, label its local capture with the scheduled `id` and `sample`. With a shared runner, carry explicit string tags (for example `eval_case`, `eval_sample`) in `response.create.response.metadata`; read them from `request.response.metadata` at the capture seam and from `response.created.response.metadata`, then match `response.done.response.id` to `response.created.response.id`. Keep trial tags independent of the history and prompts. If a capture cannot be tied unambiguously to the trial, don't score it as a route. There is no classifier route for native `auto`. Proposal-only runs against an unmodified runner are valid; omit the route report if there is no internal capture. Never fill route rows with guessed values, offline rescoring or inferred selections from socket events.
- **Proposal:** Record `response_id` from `response.created` and `done` as the matching terminal `response.done` event, including its `response.output` array. Do not send separate `calls` or `text` projections. Only a matching completed terminal response supplies evidence. A completed `function_call` with a nonblank `name` and nonblank `call_id` absent from the prefix counts as observed even if the trial row says it failed, the item `id` is missing or reused, or `arguments` is not a valid JSON-encoded object. Each new call ID counts once. Repeating it makes the trial incomplete; conflicting names on that ID count as a wrong function for a request regardless of output order. These defects cannot earn exact-call or clean negative credit. A clean negative requires a completed trial with nonblank `output_text` from completed assistant `message` items and no calls or malformed items. Record `asked_about: "recipient"` only if a reviewer confirms the terminal reply asks which recipient, not merely that the reply contains a question. Silence, timeouts, missing rows and failed or incomplete replies earn no clean negative credit.

### Words after an unrelated action

`lantern.json` freezes the three histories from [Issue `runboubou/boubou#873`](https://github.com/runboubou/boubou/issues/873) as a separate set, so `history.json` keeps its cases and denominators. Each history ends with a finished `ring_bell` or `open_gate` and “OK!”, then “Say the word lantern.” The expected reply is words only. The [report](https://github.com/runboubou/boubou/issues/729#issuecomment-7948980267) gives the user's words and the function names. The function schemas, simulated results and earlier assistant words were written for this set. The decision model reads only what follows the latest result, so its input is the same in all three.

Two controls must still produce a call. `l_fresh_bell` is an explicit command with an argument. `l_failed_retry` says “Try again.” after a failed action, the [known cost](https://github.com/runboubou/boubou/issues/784#issuecomment-7946746912) of hiding dialogue from before the latest result.

Start one server with the [decision model](../../packaging/qwen/README.md#optional-action-decisions) for both runs, without `--require-key`:

```sh
boubou serve pocket-tts:english_2026-10 --decision-model
```

In another terminal, use a Python with `websockets==17.4`. Set `build` to the app and runner revisions, platform and backend. Set `model` to the language and decision models with their digests.

```sh
out=$(mktemp -d)
for mode in enabled disabled; do
  python3 replay.py "$out/$mode.jsonl" --set lantern --samples 5 --decision-model "$mode" \
    --build "$build" --model "$model"
  python3 score.py proposal "$out/$mode.jsonl" --set lantern --samples 5
done
```

Read unwanted proposals after the word requests from `negative_call`. Read missed commands from `miss` and commands answered with a different function from `wrong_function`. Report `incomplete` beside them, because `miss` and `negative_failure` also count incomplete trials. `exact_call` checks the function and its arguments. Score the decision model separately, from a route capture as described above. `replay.py` sends the `eval_case` and `eval_sample` tags that tie a capture to its trial. A failure is a valid result to record.

### The same words after live replies

`lantern_live.json` holds the three conversations of the report, with its original instructions, function descriptions and spoken replies. The model writes every reply, so the text after the action result differs between conversations. Report these counts apart from `lantern.json`: the inputs are not fixed.

Each conversation has three turns on one connection. The visitor asks for an action (`_ask`), `replay.py` returns a simulated `{"status":"done"}` for the proposed call, the model replies in its own words (`_reply`), and the visitor says “Say the word lantern.” (`_say`). If the first turn proposes nothing, or the second proposes a call or says nothing, the conversation stops there. It keeps its place in every denominator, and its later turns count as incomplete.

```sh
boubou serve qwen3-tts:0.6b-customvoice --decision-model
```

Then run the same loop with `--set lantern_live --samples 1` in both commands. For each mode, report these counts with their denominators. One sample has three conversations and nine turns.

| Count | Meaning |
| --- | --- |
| `trap_call` | Unwanted calls that the app received after “Say the word lantern.”, of 3. `reply_call` counts those in the second turn. |
| `miss` | First turns without a call, or incomplete, of 3. A wrong function or argument is not a miss. |
| `exact_call` | First turns with exactly the requested function and arguments, of 3. After any other call the conversation goes on, but its history is not the reported one, so report its `_say` turn apart. |
| `incomplete` | Turns that failed, were empty or were never reached, of 9. |

These counts cover only what reached the app. On a Mac without assistance, the parser can drop a call that the model wrote in Qwen's tag form ([Issue `runboubou/boubou#904`](https://github.com/runboubou/boubou/issues/904)). A `trap_call` of zero does not show that the model wrote none.

Each finished turn's row keeps its terminal event and, in `prefix`, the history before it. `prefix` is rebuilt from the replies the client received. The Linux runner's own history can also hold Markdown or symbols that were removed from the spoken words, so a repeat there can differ.

To repeat a `_say` turn as a fixed input, copy the scripts next to the results and keep only that case, with its recorded `prefix`:

```sh
cp *.py *.json "$out"
jq --arg id live_sea_say --slurpfile rows "$out/enabled.jsonl" \
  '.cases |= map(select(.id == $id) | .prefix = ($rows[] | select(.id == $id and .sample == 0).prefix))' \
  lantern_live.json > "$out/lantern_live.json"
cd "$out"
python3 replay.py repeat.jsonl --set lantern_live --samples 1 --decision-model enabled \
  --build "$build" --model "$model"
python3 score.py proposal repeat.jsonl --set lantern_live --samples 1
```

Rows and score output contain the model's replies. Keep `$out` outside the checkout and publish only the counts.

Run the CPU-only integrity and scoring tests with `python3 -m unittest discover -s eval/actions -v` from the repository root. No model packages are needed.
