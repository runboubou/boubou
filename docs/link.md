# Mailbox v1 and v2

A local app can use the live conversation in `boubou run <modular-model>` through two files. The app supplies instructions, context and functions. BouBou runs the model and plays speech. The app decides which actions to carry out and what to remember. For sockets, see [Realtime](../API.md#browser-realtime) and the [mapping below](#realtime-mapping). The Windows [developer command](../packaging/qwen/windows/README.md#talk-to-the-installed-runner) and [desktop app](../packaging/qwen/windows/README.md#answer-games-from-the-desktop-app) link a game the same way.

Make a folder for your app in the [shared folder](#the-shared-folder). BouBou also watches the mailbox folders that [mailboxes.json](../src/link/mailboxes.json) lists and any folder that is passed to BouBou with `--game-folder <folder>`. BouBou looks in that folder itself and at every relative path in that file, but no deeper. Repeat the option for more folders. BouBou uses the mailbox whose `to_boubou.txt` changed most recently, until [an app holds the conversation](#when-two-apps-are-running). Give only trusted apps access to the folder. Both files can contain private text.

### The shared folder

Create `~/.boubou/apps/<app ID>/` with its parents, readable only by its user, and keep the two files directly in it. `~` is the home folder on macOS, Linux and Windows. BouBou does not create any of these folders. `boubou run`, the Windows developer command, the Mac app and the Windows app look there from BouBou 0.1.0-beta.23 on. An older BouBou gives no answer there.

- **App ID.** 1 to 64 characters: lowercase ASCII letters and digits, in groups joined by a single `.`, `_` or `-`. Use a reverse domain name such as `com.example.reader`. BouBou ignores folders with other names, even one passed with `--game-folder`, and says so once in the terminal if one holds `to_boubou.txt`. The desktop apps do not say so.
- **Name.** `game` in the `hello` must equal the folder name. Otherwise the `welcome` has the error `update_mod` with the name to use in `fix`, and no session starts.
- **When BouBou looks.** It lists the folder at start and once a second, up to 256 entries and never deeper. It starts to watch an app whose `to_boubou.txt` is at most five seconds old or has changed since the last listing.
- **Links.** The app's folder can be a symbolic link or a Windows junction to a folder elsewhere, for an app that can write only in its own folder. The ID is still the name in the shared folder. BouBou watches each real folder once. If an app changes its ID, remove the link under the old one: with two links to the same folder, either ID can be the one that counts. If it is also one from `mailboxes.json` or `--game-folder`, that place counts, without the check of `game`. A folder that is itself in the shared folder always needs its app ID.

## Start a conversation

1. Pick a fresh epoch `e`. Empty `to_boubou.txt`, append a `hello` line and close the file. Repeat that same line every two seconds until a `welcome` arrives. Send nothing else yet.
2. Read `to_game.json` as a JSON array, for example every 250 ms, even while paused. Close it promptly. Try the next poll if it is missing or incomplete.
3. Save the boot token `b` from the first `welcome`. Both sides now send `status` every second, including during pauses. Check for an error before using the conversation.

Start `to_boubou.txt` with a line like this and end it with LF.

```json
{"v":1,"e":"k3h9x0qa","s":1,"t":"hello","game":"example","game_version":"1.0","mod_version":"1.0","save":"world-1","name":"Mara","instructions":"You are Mara. Guide the user home. A bell event means the ferry has arrived.","tools":[{"name":"follow","description":"Follow the user.","parameters":{"type":"object","properties":{}}}],"voices":{"pocket-tts":"alba"},"fallback":{"no_answer":["Say that again?"],"refused":["I can't do that."]}}
```

`game`, `game_version`, `mod_version`, `save`, `name` and `instructions` are non-empty strings. BouBou uses `name` for display and copies `instructions` to the session unchanged. Start another epoch to change them.

- `tools` is an array, possibly empty. Each entry has a unique `name` matching `[A-Za-z0-9_-]{1,64}`, a non-empty one-line `description` and `parameters`, a JSON Schema with `"type":"object"`.
- `voices` maps speech engines to voice names. Keys and values are non-empty strings. BouBou uses only a [voice that it offers](#choose-a-voice). Use `{}` to keep the startup voice.
- `fallback` has two non-empty arrays of non-empty strings. BouBou cycles through each separately. A player's turn uses `no_answer` when the reply fails, stalls, or completes with no text and no action BouBou can forward or retry. A second refusal uses `refused`. An event reply never uses a fallback: when it fails, stalls or has nothing to say, BouBou ends it with a final `say` whose `text` is empty. The app neither shows nor saves the empty line, and treats any partial subtitle of that turn as unfinished. The follow-up after an action's result never asks again, since that could repeat the action: if it has nothing to say the turn keeps its last line, and if it fails or stalls it ends with an empty final `say`.

BouBou sends the selected line as the turn's final `say`. The reading waits for any active response to end and for the runner to confirm outstanding results. BouBou reads the exact text in the same local voice as an ordinary reply. The line goes directly to speech synthesis, stays out of conversation history and triggers no model or tool call.

You can interrupt the reading like any other reply. If the link closes before playback, BouBou drops the reading. If local synthesis fails or is unavailable, the subtitle stays and BouBou makes no second attempt. Holds with no recognized words, cancelled replies, event replies, follow-ups after an action's result and failed `ask` requests get no fallback.

To hear nothing instead of these lines, add `"silent_failure":true` to a v2 `hello` and check that the successful `welcome` also has it. A player's turn that would use a fallback then ends with one final `say` whose `text` is empty, as a failed event reply does. If BouBou refuses a second proposal that already came with a spoken line, that line stays the turn's last one. A line spoken with the first refused proposal does not stay: if the second attempt says nothing, the empty `say` replaces it, as a fallback line would.

With the request you can omit `fallback`. An older host ignores a greeting without it, so keep sending both lists if your app also links with older hosts. They read the lines and leave `silent_failure` out of the `welcome`. The lists must be valid whenever you send them. [Decision turns](#decision-turns) never use fallback lines and do not need this request.

`welcome` contains `b`, the BouBou version `boubou` and either the capabilities `voice` and `text` (booleans), `tier` (`T1`, `T2` or `T3`) and `model`, or an `error` object. Display its one-line `fix`. The `code` is `update_mod`, `update_boubou`, `not_ready`, `unsupported_model`, `below_minimum`, `too_long` or, only for an app that sent [`context_budget`](#choose-the-context-budget) or [`max_output_tokens`](#limit-the-length-of-replies), `unsupported_setting`. Keep exchanging heartbeats after an error. Send work only while the latest welcome is successful. With `voice` false, BouBou takes no held speech for the game, so show no talk hint. Everything else works. The Windows app offers voice after it has seen the app's own program in front and negotiated v2 `talk_key`. It knows that program for the apps that [mailboxes.json](../src/link/mailboxes.json) names. For an app in the [shared folder](#the-shared-folder), the person [approves one program](../packaging/qwen/windows/README.md#let-an-app-in-the-shared-folder-use-voice) for its app ID, in BouBou's menu while the app is connected or when they start BouBou. They can withdraw that in the menu at any time. Nothing that an app writes in the shared folder can name or change its program. A newer successful `welcome` with a higher `s` on the same boot and epoch can turn `voice` true when these conditions are met, false when, for example, the person withdraws the approval, the microphone stops or action assistance is loading, and true again once speech works. Follow the latest one.

`boubou run` with a modular model answers from its start, also while it downloads and loads the model. So do the desktop apps while they prepare their files. A new installation of a desktop app downloads nothing before the first app sends `status` after such a `welcome`. If the person paused that or it failed, the `fix` says so. `not_ready` can clear by itself. Keep sending `status`, not another `hello`. Once the models have loaded, a successful `welcome` with a higher `s` follows on the same boot and epoch. A paused game gets it when it resumes, or sooner if BouBou was only setting up a v2 session.

In the Mac app, `not_ready` can also need the person: after a paused or failed setup, `fix` says what they can do. It changes in a new `welcome` when they try again. If the runner stops, the Mac app ends the current turn or `ask` and sends `not_ready` on the same boot and epoch. The next successful `welcome` starts a fresh session, so the model no longer knows the earlier turns.

### Choose what BouBou downloads

BouBou downloads no models by itself. What a person gets depends on the first `hello` of your app:

| Part | Your app gets it with | Otherwise |
| --- | --- | --- |
| Language model and voice | `profiles` in a v2 `hello` | A desktop app downloads `pocket-tts:english_2026-10` |
| [Action model](#optional-decision-model) | `"decision_model":"enabled"` | Not downloaded |
| Speech recognition | `boubou run`, or the Windows app | Not downloaded |

`profiles` lists the IDs that `boubou models` shows, best first:

```json
"profiles":["kokoro:82m-9b","pocket-tts:english_2026-10"]
```

A desktop app downloads the first one that it offers and that this computer has the memory for. The Windows app offers only `pocket-tts:english_2026-10`, so name that too if your app works with it. Neither offers noncommercial models, because a person has to accept their terms.

The successful `welcome` then has the ID that runs in `profile`. Compare it with your list: with `boubou run` the person's own choice stands, and `custom` means that they chose the parts one by one. If the field is missing, the host is older and ignored your list.

If BouBou offers none of the models, `welcome` has the error `unsupported_model`. If the computer has too little memory for all of them, it is `below_minimum`. Either way BouBou downloads nothing.

A desktop app runs one set at a time. When an app that needs another set takes over, BouBou downloads what is missing and switches.

### Decision turns

To let the model propose tools on its own initiative, use v2 and replace `fallback` in the example above with `"decision_turns":true`. Omit `decision_model` or set it to `"disabled"` for native tool selection. Wait for both `"decision_turns":true` and `"decision_model":"disabled"` in the successful welcome for this boot and epoch. This requires a matching host and speech runner. An older host may ignore the greeting. With an older speech runner, the successful welcome omits `decision_turns`. BouBou then answers as for other apps, without fallback lines, so a failed reply ends with an empty final `say`.

- Use `turn` for typed words. With [held speech review](#answer-a-question-from-the-app), tools still bind at key-down and the model gets `state` from the status accepting the transcript. This lets the app choose context after hearing the words.
- To supply background text, use `boubou.context` as the only field in `state` or event `facts`, e.g. `{"boubou.context":"The ferry arrived.\nGate A is open."}`. With confirmed decision turns, BouBou sends the string verbatim after the usual app marker and any event kind. Keep the player's words in their own message. Other objects and sessions retain JSON.
- To initiate a decision without user speech, send an `event` at the current generation with a nonempty `offered` list and no `call` or `reply`. The model receives the marked event and its facts. BouBou ignores such an event while the talk key is held. An offer permits a proposal only. Check permissions and current state before executing it.
- To let a tool-only decision end in silence, acknowledge the call with `"status":"silent"` and no `reply`. The host records the result, skips follow-up generation and sends an empty final line. A line already spoken keeps its own outcome. An empty answer without a tool, a failed response or an exhausted correction gets no scripted fallback.

Each final `say` has its own `delivery` receipt. Match `e`, `b`, `turn`, `gen` and the final line’s sequence number `say`, even if the app has already acknowledged the line. Multiple lines can share a turn.

```json
{"v":2,"e":"k3h9x0qa","s":7,"t":"delivery","b":"m2p7r4tz","turn":"b1","gen":0,"say":6,"status":"completed"}
```

| Status | Evidence |
| --- | --- |
| `text_only` | The response was text, the voice could read none of it or the host had no output device. The app controls display. |
| `completed` | The host received PCM, the audio stream and response finished successfully, and the playback queue drained. |
| `interrupted` | Cancellation, new input or a device change cut the line short. |
| `silent` | The app accepted an explicit silent decision. |
| `failed` | Generation, synthesis or the audio stream failed, or the response gave no usable answer. |

Playback completion cannot establish what a person heard. A heartbeat, an idle session, a final subtitle or a disconnection alone gives no delivery evidence. Discard unresolved lines when the link ends.

### Optional decision model

To request assistance, change the example hello to `"v":2` and add `"decision_model":"enabled"`. Omitting the field or requesting `"disabled"` keeps native choice without the extra model. An empty `offered` array disables all actions for that turn under either strategy.

The desktop app on Apple silicon and Windows prepares the [verified component](../packaging/qwen/README.md#optional-action-decisions) automatically for a live app that requests it. Keep sending status while the desktop is getting ready. Once chat is available, acknowledge its welcome with fresh, unpaused state and empty offers. The desktop can now download about 600 MB once and reuse the files offline. Turn **Action assistance** off in the BouBou menu to stop preparation and disable assisted actions. Turn it back on to resume. The CLI requires `boubou run <modular-model> --decision-model`. Public API requests cannot start a download. The Windows developer command has no decision model and answers `unavailable`.

The decision model has limits:

- **Keep descriptions short.** It reads at most 64 tokens of an action's name and description together. Languages differ: 46 Chinese characters can take 66 tokens. If one offered action is longer, every turn that the model checks fails without an action, even small talk. Link does not tell the app why. BouBou names the action, its tokens and the limit in a `Game link` line in the terminal, once per conversation, and in the log of a [local report](#local-reports), which the desktop apps save too.
- **Expect a limit on long messages.** It reads at most 256 tokens of the player's latest words, a few of which BouBou uses itself. That is about 200 words of plain English or 170 Chinese characters, and fewer with names, numbers or technical terms. A longer typed or spoken turn fails without an action, and Link does not tell the app why. The next turn works as usual. Keep typed input shorter, or [choose an action or `"none"` for the turn](#choose-a-tool-for-one-turn), which skips the decision model.
- **Offer a small set.** All offered actions share one scoring deadline of about five seconds. Windows scores on the CPU, so a long list can miss the deadline on a slow or busy PC. The turn then fails without an action.

BouBou has no rule for your kind of app. If it books or changes appointments, say in its instructions or an action's description that such a request should be proposed now. For example: "An explicit request to book, change or cancel an appointment is a request to act now."

| Hello | Host | Wire version and ready welcome |
| --- | --- | --- |
| v1 | v1 or v2 | v1, native choice, no new field |
| v2 | v1 | v1, no confirmation. An app requesting assistance keeps tools empty. |
| v2 | v2 | v2, required `decision_model` of `enabled`, `disabled` or `unavailable` |

An error welcome never includes the strategy. During `not_ready`, send status with `offered:[]`. Wait for a successful welcome on this boot and epoch. An app requesting assistance must see `enabled` before offering or executing any action. Send fresh state and offers before the first hold. A typed turn carries its own offers.

While the component is preparing, unavailable or turned off, expect `unavailable`. Keep chatting. A newer welcome on the same boot and epoch can confirm `enabled` between turns. Acknowledge it and send fresh offers. Never replay earlier requests. If assistance is lost, BouBou withdraws pending proposals. Clear both typed and speech offers and return `cancelled` for stale proposals without executing them. Choosing native mode requires a fresh epoch. A scoring error fails just that reply. Never retry an action under a different strategy.

## Delivery and epochs

Every message is an object with `v` (version), `e` (epoch), `s` (sequence number) and `t` (type), plus the fields for that type. Omit absent fields. Only `hello` allows extra top-level fields, which readers ignore. Versions and sequence numbers are positive integers. A sender at version N can read N and N−1. Use the lower supported version for the entire epoch, including pending and ready welcomes. A hello more than one version ahead gets `update_boubou`. BouBou reads only its envelope, so the rest may take any shape. A hello one version ahead must still read as the version before it: it may add top-level fields, but not change, remove or add fields inside existing ones. Read an error welcome in any version.

- `e` and `b` are random strings of 8 to 16 lowercase ASCII letters or digits. Each app load starts a new epoch. After the welcome, start another if BouBou goes silent for five seconds or a `welcome` or `status` for this epoch carries a different `b`. Check `b` before `s` so a restart is visible even at `s:1`.
- Reset sequence numbers, acknowledgements, turns, generation, calls and pending requests on each new epoch. Forget the old files' contents. Never replay a turn, action or request on reconnect.
- BouBou opens a fresh session on a new `hello`. At startup it answers the last valid hello in a recently written file and counts the existing lines for that epoch as handled. If the file already shows activity beyond `s:1` in that epoch, BouBou advertises its boot without opening a session. It ignores that epoch’s acknowledgements and work, waits for a new epoch, and expires the advertisement after five seconds. It opens nothing from a file older than five seconds until the app writes to it again, and then applies the same rules to the whole file. After five seconds without app status following a normal welcome, BouBou closes the session, stops playback and writes `[]`. The Windows desktop app needs only two seconds if it saw the game's program run and that has ended. An app that missed the welcome can retry its hello.
- Each side numbers its own messages from 1. `hello` always has `s:1`. In file order handle only messages for this epoch with `s` above the highest handled number. Accept gaps. Drop malformed messages and count them as handled when `e` and `s` can be read. An app can [ask which ones BouBou dropped](#learn-why-a-message-was-dropped).
- Each `status` includes `ack`, the highest `s` handled from the other side, initially 0. Discard sent messages through that number. Keep only the latest unacknowledged status on each side.

### Learn why a message was dropped

BouBou drops a message that breaks a rule and says so only in its own log. To be told, add `"rejections":true` to a v2 `hello`. If the successful `welcome` also has it, BouBou sends one `rejected` for each message that it drops from then on:

```json
{"v":2,"e":"k3h9x0qa","s":6,"t":"rejected","message":12,"field":"reply","rule":"a reply has too many characters","maximum":256}
```

- `message` is the `s` of the dropped message. `rule` says what is wrong in BouBou's own words, for the developer. It never quotes the message, and its wording can change.
- `field` names the field at fault, such as `reply` or `review.offered`, if there is one that BouBou knows. `minimum` and `maximum` give its range where that applies.
- A message that breaks a rule changes nothing. For example, a call whose `result` was rejected still waits for one, so send a corrected `result` with a new `s`.
- A well-formed `turn` whose `tool_choice` or `max_output_tokens` cannot apply still raises `gen`. If the offers, the choice or the limit of a well-formed `status.review` cannot apply, the speech turn ends without an answer, and the rest of the status counts.
- If a `turn`, an `event` or held speech does not fit the [context budget](#content-limit), `field` is `context_budget.total_tokens` and `maximum` is the budget in effect. For held speech, `turn` names the speech turn, such as `b1`, in place of `message`. The turn's normal end follows.
- If the `max_output_tokens` of one message [is not below the budget](#set-another-limit-for-one-message), `field` names it and `maximum` is the largest one. The normal end follows, also for an `ask`.
- A bad `timeout_ms` still gets its [failed `answer`](#set-the-deadline-of-a-request) and no `rejected`.
- BouBou keeps only the newest unacknowledged rejection of a `status`, because a faulty one repeats every second.

There is no `rejected` for a message of a stale generation, a repeated message or review, another `result` for a call that already has one, or work that a cancellation dropped. BouBou also cannot name a message whose `e` or `s` it cannot read.

### When two apps are running

BouBou talks to one app at a time. In `boubou run` and the Windows app, an app holds the conversation from its first `status` after the `welcome` until its epoch ends. Send that `status` as soon as you read the `welcome`, because BouBou waits only two seconds for it. After that, a write in another mailbox can take the conversation. A pause does not release it, but an error other than `not_ready` does.

A second app gets no answer meanwhile. It keeps repeating its `hello` and links after the first has sent no `status` for five seconds. The desktop apps answer it with `not_ready` and the fix "BouBou is in use." instead.

### Files and encoding

Write compact ASCII JSON with no spaces outside strings and one LF per line. Readers accept CRLF and equivalent JSON escapes. Write integers as decimal integers. Escape quotes, backslashes, LF, CR and tab as `\"`, `\\`, `\n`, `\r` and `\t`. Escape everything else outside U+0020–U+007E as `\u` and four lowercase hex digits per UTF-16 unit. For example, 😀 takes `\ud83d\ude00`. Leave other characters literal.

- **App to BouBou.** Append one object per line to `to_boubou.txt`. When an append takes the file past 16,384 bytes, rewrite it with only unacknowledged messages in sequence order. BouBou reads complete lines from the start on each change and ignores an unfinished last line.
- **BouBou to app.** BouBou writes `to_game.json.tmp` and replaces `to_game.json` with one line containing all unacknowledged messages in order, or `[]`. It retries a failed rename every 20 ms for up to 500 ms. A later write includes undelivered messages.
- BouBou assigns `s` on adding a message to the array. Only `status`, `welcome` and the [rejection of a `status`](#learn-why-a-message-was-dropped) can be added while the array already occupies at least 8,192 bytes, or the app's latest status indicates a pause or is over two seconds old. Other messages wait in order. A single message can take the array past the threshold. A new `say` replaces an unacknowledged `say` for that turn.

BouBou records delivery only after replacement succeeds. A background writer retries a failed temporary file write on the same schedule as a failed rename. After the first 500 ms, it keeps retrying either failure every 200 ms while BouBou watches the mailbox. Each retry uses the latest array, including `[]`, and preserves message sequence numbers.

## Turns and actions

The app and BouBou exchange `status` with the common `ack` and the following fields.

| Sender | Fields |
| --- | --- |
| App | `gen`, `paused` (boolean), `state` and `offered`. A negotiated v2 session can add a [speech review](#answer-a-question-from-the-app) and the [`talk_key`](#name-and-report-the-talk-key). |
| BouBou | `b` and `mode`, one of `idle`, `listening`, `thinking` or `speaking`. A negotiated v2 session can add [`mic`](#show-when-the-microphone-is-ready) while the talk key is held. |

After each successful `welcome`, send current state and offers in a `status` that acknowledges it. BouBou queues a `status` on the tick that reads the first such unpaused update, even with no offers, and schedules the next periodic heartbeat for one second later. A typed turn carries its own state and offers.

The app starts `gen` at 0. Raise it for each typed turn or stop. BouBou ignores a `turn` whose `gen` is not higher than every `gen` it has seen in the epoch, so send the turn before any `status` with its new `gen`. A higher generation in any `turn`, `cancel`, `event` or `status` stops playback and cancels any current response and any waiting `ask`. When the user stops a reply, send `cancel`: only then is the model told that a request is cancelled if nothing of its reply was heard. Drop old `say` and `act` messages and still return `cancelled` for each dropped act. Cancellation cannot undo an action.

| Message | Fields and handling |
| --- | --- |
| App → `turn` | `id`, raised `gen`, non-empty `input` (the user's words), `state` and `offered`. Use one counter `g1`, `g2`, … for all turns and events in the epoch. A negotiated v2 session can add a [typed reply](#answer-a-question-from-the-app) or a [tool choice](#choose-a-tool-for-one-turn). Without a typed reply, it can set its own [token limit](#set-another-limit-for-one-message). |
| App → `event` | `id`, current `gen`, `kind` matching `[a-z0-9_]{1,64}`, `facts` and optionally the non-empty `call` it concerns. Explain event names in the instructions. A negotiated v2 session can include an [exact reply](#an-exact-reply-to-an-event) or [offer tools](#decision-turns). Without an exact reply, it can set its own [token limit](#set-another-limit-for-one-message). Ordinary events have no tools. |
| BouBou → `delivery` | [Decision turns](#decision-turns) only. A receipt for one final `say`. |
| App → `cancel` | Raised `gen`. Use it when the user stops a reply or gives a new command outside the conversation. |
| App → `key` | `up` and `at`, v2 only, once [confirmed](#name-and-report-the-talk-key). |
| BouBou → `say` | `turn`, `gen`, cumulative `text` and boolean `final`. Replace the subtitle as text grows. A cancelled reply can end without a final subtitle, and so can a turn whose only answer was an action when the follow-up has nothing to say. Only speech turns include `heard`, the transcript available so far. A speech reply containing only an action sends `say` with empty text and `final: false` before `act` so the app can check the request. |
| BouBou → `rejected` | `message` or `turn`, `rule` and optionally `field`, `minimum` and `maximum`, once [confirmed](#learn-why-a-message-was-dropped). |
| BouBou → `act` | `turn`, `gen`, `call` (the runner's call ID), function `name` and `args` (an object). |
| App → `result` | `call`, `status` and an optional non-empty `reason`. A reason is required for `failed`, `refused` and `cancelled`. In v2, `done` and `failed` can include a [spoken `reply`](#an-exact-reply-to-a-result). |

`state` and `facts` are flat objects with string, number or boolean values. The app lists the functions for this decision in `offered`, in its chosen order, each name once. A string offers the matching function from `hello.tools` unchanged.

With confirmed [decision turns](#decision-turns), a `turn`, app `status` or `event` can narrow one string argument per function. For example, `"offered":["look_up",{"name":"book","parameter":"seat","values":["aisle","window"]}]` limits `book` to those seats. Name a property under `parameters.properties` with `type: "string"` and select one or more distinct nonempty strings from its `enum`. BouBou omits the function if the property or any value is unknown. It keeps the original enum order and hides a `default` outside that set.

A required argument must be present. An optional argument can still be omitted. BouBou never inserts a default. When the app fills in an omitted value, it must choose from the current offer. BouBou checks supplied values against the offer on both the initial call and the one correction.

On macOS and Linux, press Enter in BouBou to start speaking and Enter again to send. On Windows, hold a key and release it to send. That is Right Ctrl in the console window for the developer command, and the key that the [app names](#name-and-report-the-talk-key) in the game for the desktop app. Starting a hold interrupts the current reply, including one still waiting for receipts, and cancels any queued or active `ask`. BouBou takes `state` and `offered` at the start of the hold. In the Windows app the hold starts when BouBou matches the press to the game report. It numbers speech turns `b1`, `b2`, … independently. A hold with no recognized words gets no reply. In both versions, BouBou waits for release and a transcript from that same hold before requesting a response. A late transcript cannot borrow the next hold's offers.

Check the generation, function, arguments, permissions and current app state before acting. Execute each call at most once in an epoch. Return one `result` per `act`. BouBou forwards the result as a string, waits for its receipt, then handles the status as follows.

- `started` or `cancelled` ends the exchange. Report later outcomes in an event with the original call ID.
- `done` or `failed` prompts a follow-up without tools. Use `done` with a reason when already active and `failed` with a reason for a decline or unavailable action. In v2 the app can supply the exact follow-up below.
- Use `refused` only for a correctable proposal before any effect. BouBou offers the same tools for one correction of the same intent and target. A second refusal ends the turn.

With confirmed `decision_turns`, BouBou sends the model a JSON string containing `status` and any supplied `reason`. For `failed` and `refused`, BouBou adds `can_retry`. Only the first refusal on a current turn allows a correction. A blocked path could yield `{"status":"failed","reason":"Path blocked.","can_retry":false}`. Other sessions keep the plain status and optional reason.

BouBou considers only the first call in a completed reply. Within a reply, it handles each call ID once and refuses conflicting proposals for the same ID. It also refuses extra calls, unoffered tools and arguments that are not a JSON object. A reply with no text whose first call is ambiguous, or names a tool when none was offered, ends like an empty reply, as described under `fallback`. A later generation suppresses stale events. Always return results for outstanding calls. After a higher generation or new held speech those results no longer trigger follow-ups or retries.

### An exact reply to a result

Use `reply` on a v2 `done` or `failed` result when the wording matters. A scheduling app might need to ask for confirmation. It should not let the assistant phrase that question as a promise.

```json
{"v":2,"e":"k3x9m2p7","s":12,"t":"result","call":"c1","status":"done","reason":"Proposed 6 PM, awaiting confirmation.","reply":"Does 6 PM work for you?"}
```

The app supplies one nonblank line of up to 256 Unicode characters, or [more on request](#supply-a-longer-exact-reply), without ASCII control characters or line separators. Choose text that is safe to read aloud. The voice reads [some numbers one digit at a time](../API.md#audio-posts), but not a plain `4817`, and Qwen3-TTS with a `-whisper` entry does so for no number in this line. Write `four eight one seven` or `4 8 1 7` to be sure. The normal reason rules still apply. The tool result omits `reply`. After its receipt, a current turn gets one final `say` and the local voice reads that line without another model decision. An interruption stops playback. Failed synthesis leaves the subtitle in place. If `reply` is absent, the model answers as usual.

This option does not require the decision model. It cannot start a turn, speak for an unknown call or control another session. v1 and Realtime clients keep their existing result formats.

### An exact reply to an event

To announce a verified outcome, request `"event_reply":true` in a v2 `hello`. Include `event.reply` only after a successful `welcome` confirms `"event_reply":true` on this boot and epoch. Older hosts can ignore the request. This option is independent of `app_reply`, `tool_choice` and the decision model.

```json
{"v":2,"e":"k3h9x0qa","s":3,"t":"event","id":"g1","gen":0,"kind":"ferry_arrived","facts":{"dock":"east"},"reply":"The ferry is at the east dock."}
```

The event enters conversation history with its kind, facts and optional call ID. After the receipt, BouBou reads the supplied line under the [same limits and playback rules as a result](#an-exact-reply-to-a-result). The line stays out of model history. The local mailbox and a user-requested report can contain it. Omit `reply` for ordinary generation. BouBou drops an event carrying an invalid or unconfirmed reply.

### Supply a longer exact reply

To supply an exact `reply` of more than 256 characters, add `"long_reply":true` to a v2 `hello`. If the runner reads every sentence of a long line, the successful `welcome` has the longest one:

```json
"long_reply":{"maximum_characters":4096}
```

If the field is missing, the host or runner is older or the voice cannot do it, and the limit stays 256. After the confirmation, the maximum applies to the `reply` of a `turn`, an `event`, a `result` and a [`status.review`](#answer-a-question-from-the-app). Each still needs its own confirmation, such as `app_reply` or `event_reply`.

The maximum counts Unicode characters. It has nothing to do with the [token limit](#limit-the-length-of-replies) or the [context budget](#choose-the-context-budget). BouBou never cuts a line. It drops a message with a longer one whole and reads nothing.

BouBou reads the line sentence by sentence, and the final `say` has it unchanged. If the user interrupts it or a sentence fails, BouBou does not read the rest. A sentence fails if it has characters that the voice cannot read, such as Chinese with Kokoro on Linux.

### Answer a question from the app

An app can answer a direct question from its own data. For example, a timetable app can look up a departure and supply the exact time. Keep private records in the app. Check who asked, what they asked for and whether the answer is safe to read aloud.

Request `"app_reply":true` in a v2 `hello`. Wait for `"app_reply":true` in the successful `welcome` on the current boot and epoch. Omit the flag to keep ordinary behavior. Older hosts can ignore the request. Without confirmation, omit both `turn.reply` and `status.review`. This option is independent of the decision model.

**Typed question.** Include the original words, no offers and one `reply`. Omit `reply` to use ordinary generation.

```json
{"v":2,"e":"k3h9x0qa","s":3,"t":"turn","id":"g1","gen":1,"input":"When is the ferry?","state":{},"offered":[],"reply":"At nine."}
```

**Held speech.** Opting in adds one mailbox exchange to each recognized hold. After release, BouBou sends an empty non-final `say` with the transcript in `heard`. Acknowledge it promptly in `status`. Use the same generation and speech turn. The example answers speech turn `b1` received at sequence 7.

```json
{"v":2,"e":"k3h9x0qa","s":8,"t":"status","ack":7,"gen":1,"paused":false,"state":{},"offered":[],"review":{"turn":"b1","reply":"At nine."}}
```

For an ordinary review, send `"review":{"turn":"b1"}` to let the model answer with the offers from the start of the hold. If you negotiated [narrower offers](#narrow-a-held-turn-after-transcription), include the final list as well. Never resubmit the words as a typed turn. Repeat the same review on heartbeats until BouBou acknowledges the first one carrying it or the turn ends. BouBou accepts it once, within five seconds of numbering the transcript. New input, cancellation, a new session or expiry invalidates the review. A missing review cannot authorize a reply or an action.

A pause can delay delivery of the transcript. If it still awaits delivery 30 seconds after key release, BouBou discards the turn and displays a retry notice. Resuming the game cannot run an expired request.

Use the same [one-line limit and playback rules](#an-exact-reply-to-a-result) as a result. For an app answer, BouBou keeps the typed question out of the model conversation or removes the matching voice transcript before playback. The supplied line goes to the final subtitle and local voice, outside the model's history. No tool runs. The local mailbox and a report requested by the user can contain the question and answer.

### Narrow a held turn after transcription

Some choices become invalid while a user speaks. A v2 app can request `review_offers: true` with `decision_turns: true` and `app_reply: true`. Check all three confirmations on the current welcome. Older hosts can ignore this request. If a live check is essential and unconfirmed, keep those tools out of the held offer.

On a confirmed turn, send the final `offered` inside `review` when asking the model to answer. The outer list is for future turns. For example, the hold offered `look_up` and `book`, but all window seats have since sold.

```json
{"v":2,"e":"k3h9x0qa","s":8,"t":"status","ack":7,"gen":1,"paused":false,"state":{},"offered":["look_up"],"review":{"turn":"b1","offered":[{"name":"book","parameter":"seat","values":["aisle"]}]}}
```

The final list can remove tools, restrict a declared string enum or reduce an existing subset of that same parameter. Link preserves the order at the start of speech. An empty list allows speech alone. Missing, unknown or expanded scope cannot start a model reply. For an exact app reply send only `turn` and `reply` in the review. Without negotiation, omit the new field and the held list stays in effect.

### Choose a tool for one turn

An app that recognizes a clear request can narrow the model's choices. Include `"turn_tool_choice":true` in a v2 `hello` and wait for it in the current successful `welcome`. It needs no other option. BouBou confirms it when `decision_model` is `disabled` or `enabled`, not when it is `unavailable`. If a later `welcome` leaves it out, omit `tool_choice` again. Older hosts ignore the request.

The earlier request, `"tool_choice":true`, still works only together with `"app_reply":true` and `"decision_model":"enabled"`. Wait for all three. Never send it without the other two, because BouBou then drops the whole greeting. An app can send both requests to support older hosts.

Set `turn.tool_choice` for typing or, with `app_reply` confirmed too, `status.review.tool_choice` for [held speech](#answer-a-question-from-the-app). If you negotiated [narrower offers](#narrow-a-held-turn-after-transcription), keep the final list in the same review. Omit it for ordinary selection, use `"none"` for conversation without actions, or name one function. Never combine a choice with `reply`.

```json
{"v":2,"e":"k3h9x0qa","s":2,"t":"turn","id":"g1","gen":1,"input":"Get a ticket for the next ferry.","state":{},"offered":["buy_ticket","look_up"],"tool_choice":{"type":"function","name":"buy_ticket"}}
```

The name must be in `hello.tools` and the original offers. A function offered with [fewer values](#turns-and-actions) keeps that limit. Speech uses the offers at the start of the hold, even if the reviewing status has different ones. If the review has its own `offered`, the name must be in that list too. BouBou rejects an invalid choice without trying another tool. The model receives the user's words and generates the arguments. Check the proposed action and arguments against the request and live permissions before acting. The same restriction applies to the one permitted correction. It ends with this turn.

### Name and report the talk key

The app chooses the key that the user holds to speak, so it can offer that choice in its own settings. While the app is in front, BouBou on Windows watches for this key alone. It also sees the key while an overlay, such as Steam's, takes the app's keys, so the app reports each press it saw itself. The Windows app confirms `talk_key` for an eligible v2 game that requests it. Other hosts retain their existing key behavior. Older mods can still use typing and captions.

Request `"talk_key":true` and `"named_key":true` in a v2 `hello`. Send `key` only after a successful `welcome` confirms `"talk_key":true` on this boot and epoch, and only while `voice` is true and the app is not paused. Acknowledge the current welcome in a fresh unpaused `status`. Older hosts can ignore the request.

Once the `welcome` also confirms `"named_key":true`, add `talk_key` to every `status` in which the user can hold the key to speak. Without that confirmation BouBou is older and listens for Right Ctrl. Then leave `talk_key` out, because an older BouBou drops a `status` that has it, and report only Right Ctrl. An app that does not request `named_key` also keeps Right Ctrl.

```json
{"v":2,"e":"k3h9x0qa","s":40,"t":"status","ack":3,"gen":2,"paused":false,"state":{},"offered":[],"talk_key":{"key":157}}
```

| `talk_key` | Meaning |
| --- | --- |
| `{"key":157}` | A keyboard key. The number is its scan code, plus 128 for a key with the E0 prefix. These are the DirectInput key codes. For example, 47 is V, 29 is Left Ctrl and 157 is Right Ctrl. The Pause key is not supported. |
| `{"mouse":4}` | A mouse button. 1 is left, 2 right, 3 middle, 4 back and 5 forward. |
| omitted | No key. BouBou watches for none. |

BouBou keeps no key from an earlier `status`. When the user chooses another key, send a `status` at once. Leave the key out while they type in the app, so a letter in a text box is not speech. A changed or omitted key ends a hold. The next one needs a fresh press after BouBou reads the `status`.

The Windows app requires one game-observed transition for each unambiguous Windows start and enough evidence that the same press remains down through the observation. Each report can authorize at most one press. A missed press requires a fresh press.

The 500 ms limit runs from the Windows start to the first game observation. Delivery can take longer and the interval between samples can be wider. For checks at offsets of 0, 316 and 632 ms, a press at offset 317 ms can yield `up` at offset 0 and `at` at offset 632, with an observation delay of 315 ms. Release timing is separate, with a 300 ms release-to-runner target.

```json
{"v":2,"e":"k3h9x0qa","s":41,"t":"key","up":1766224800104,"at":1766224800137}
```

Check the key on every tick and send one `key` each time it goes from up to down. `at` is the time of the first check that found it down. `up` is the time of the check just before the last one that found it up, or that first up check when there was no earlier check. The press must have begun after `up`, so use an earlier check if the app hears of the key a few frames late. Both are positive integers, in milliseconds since 1970-01-01 00:00 UTC on the computer's clock. The message's `s` identifies the press.

Start over after every `welcome`, after a pause, when `voice` turns on, when the key you name changes and in a new epoch. Forget the earlier checks and see the key up before you report a press. If the first check since then found the key up and the next one finds it down, `up` is the time of that first check.

Never report a key that merely stays down. An app can keep seeing it down after it was released in an overlay. A `key` does not replace `status`.

#### Show when the microphone is ready

The first press can open the microphone, and some headsets lose audio while they start. To tell the player when to speak, add `"mic_state":true` next to `"talk_key":true` in the `hello`. The `welcome` confirms it together with `talk_key`. Without the confirmation, no `mic` follows.

While a reported press is held, BouBou's `status` then has `mic`. Its `key` is the `s` of your `key` message for that press.

```json
{"v":2,"e":"k3h9x0qa","s":52,"t":"status","b":"m2p7r4tz","ack":41,"mode":"listening","mic":{"key":41,"state":"ready"}}
```

| `state` | Meaning |
| --- | --- |
| `preparing` | The microphone is opening, or audio went missing. Ask the player to wait. |
| `ready` | Audio arrives without gaps. Ask the player to speak. |

BouBou writes a new `status` when the state changes. `ready` can go back to `preparing`. `mic` is absent once the press ends, reaches the 30-second limit, is dropped or loses its permission, and that `key` never returns. Ignore a `key` other than that of your latest press. If the player lets go before `ready`, say once that the microphone was not ready yet.

`mode` keeps its meaning and does not say whether the microphone is ready.

## Isolated text

Send an `ask` with a fresh non-empty string `id` and non-empty strings `instructions` and `input`. The app supplies all the information the request needs. For example, the following lines show a request and the corresponding element of the return array.

```json
{"v":1,"e":"k3h9x0qa","s":3,"t":"ask","id":"a1","instructions":"Reply with the room number only.","input":"West wing.\nRoom 41."}
```

```json
{"v":1,"e":"k3h9x0qa","s":3,"t":"answer","id":"a1","status":"done","text":"41"}
```

One `ask` can be waiting or running per link. It waits for held speech, replies, outstanding calls, receipts, follow-ups and fallback synthesis. Once it starts, BouBou reports `idle` and replies to events at the current `gen` wait until it ends. A turn raises `gen`, so it cancels the `ask` instead. BouBou never speaks or displays this text, adds it to live history or automatically retries it. The app chooses when to ask, validates the answer and stores any memory.

Each `answer` repeats the request's `id`. Match by ID, since a second request can fail before the first finishes.

| `status` | Other fields |
| --- | --- |
| `done` | `text`, the complete model text, unchanged |
| `cancelled` | None. A higher generation or new held speech cancels even before the request starts. |
| `failed` | `reason` is `busy` (another request is pending), [`too_long`](#content-limit), `timeout` or `error` (runner failure, or an answer cut off by its token limit or a full context). With a [deadline of your own](#set-the-deadline-of-a-request) it can also be `invalid`, and with a [token limit of your own](#limit-the-length-of-replies) `max_output_tokens`. |

The deadline is 30 seconds unless you [set another](#set-the-deadline-of-a-request). It starts when BouBou handles the request. Queue time counts and partial output never extends it. A timeout or cancellation discards partial and late output. If the runner connection breaks, BouBou makes a final attempt to deliver ready answers, including a failure for an unfinished request, and final subtitles without sending another action proposal. If the app or session disconnects, discard unfinished work. No reply is guaranteed across disconnection.

### Set the deadline of a request

A slow computer or a long input can need more than 30 seconds. Add `"ask_timeout":true` to a v2 `hello`. The successful `welcome` then has the default and the largest deadline, in milliseconds:

```json
"ask_timeout":{"default_ms":30000,"maximum_ms":2147483647}
```

If the field is missing, the host or runner is older. Send `ask` without `timeout_ms`, because BouBou drops a request that has it and sends no answer.

After the confirmation an `ask` can carry `timeout_ms`, a whole number from 1 to the maximum. It replaces the 30 seconds for that request only.

```json
{"v":2,"e":"k3h9x0qa","s":3,"t":"ask","id":"a1","instructions":"Reply with the room number only.","input":"West wing.\nRoom 41.","timeout_ms":60000}
```

BouBou refuses any other value at once, without starting the model:

```json
{"v":2,"e":"k3h9x0qa","s":3,"t":"answer","id":"a1","status":"failed","reason":"invalid","field":"timeout_ms","minimum":1,"maximum":2147483647}
```

A long `ask` holds the model. Events at the current `gen` wait for all that time, and so does turning action assistance on. To let something go first, raise `gen` and send the `ask` again later. Keep sending `status` meanwhile: the link still closes after five seconds without one. Replies to turns and events keep their own 30-second limit.

### Use your instructions exactly

BouBou adds rules of its own to the `instructions` of an `ask`, such as the reply language. To turn that off, for example to get another language or only JSON, add `"exact_instructions":true` to a v2 `hello`. Rely on it only if the successful `welcome` also has `"exact_instructions":true`. If the field is missing, the host or runner is older and still adds its rules.

After the confirmation, the system message of each `ask` in this epoch is its `instructions`, character for character. The model's own chat template can still trim spaces at the ends. Replies to turns and events keep all their rules.

### Content limit

The app owns the catalogue and decides which tools to offer. Neither mailbox version imposes a tool count or charges the entire catalogue against the model context. A catalogue of 1,000 functions with three offered sends three definitions to the model. Older hosts may still reject large messages.

The transport must be able to carry the message. The selected runner must also fit the actual prompt and reply. This includes instructions, history, the current input and the tools used for generation. An isolated `ask` has its own input and no session tools. Link never silently shortens a list or switches to a different decision model.

Linked llama.cpp runners count the selected request at the local server before generation. The Linux runner gives an uncapped native reply the rest of the [context budget](#choose-the-context-budget), which must hold at least 256 tokens. Windows uses its configured reply limits. The macOS runner counts the prompt itself and keeps 1,024 tokens for an ordinary reply. All of them use the app's own [limit](#limit-the-length-of-replies) instead if there is one.

BouBou keeps every turn of the epoch word for word while it fits, however many there are. It never summarizes them. When a turn does not fit, BouBou removes enough of the oldest whole turns from the conversation history to make room. One turn is an event, or the state and the user's words, plus the replies, calls and results that followed. The instructions and the current turn always stay. A turn with an action result that may still need a reply goes last. Put lasting facts in `instructions` or repeat them in `state`. An app that wants a summary can request one with [`ask`](#isolated-text), giving it the text to summarize, and put the answer in `state` or `instructions`.

If the current turn does not fit even alone, its reply fails without proposing an action. BouBou forgets that turn only, so a smaller one can work next. Reduce the state, the input or the offers. If the reply limit takes most of the budget, lower `max_output_tokens` instead, [for one message](#set-another-limit-for-one-message) or, in a new epoch, [for every reply](#limit-the-length-of-replies).

An `ask` never changes the history. If it does not fit, it fails with `too_long`. Shorten it or lower its reply limit in the same way. A failed count is a runtime error. It does not mean the request was too long and removes nothing.

### Choose the context budget

The context budget is the number of tokens that a prompt and the room for its reply can use together. It applies to every turn, event, follow-up and `ask`. Replies on macOS and Windows keep their own [length limits](#limit-the-length-of-replies). On Linux, an uncapped reply can use only what the prompt leaves, so a smaller budget can cut it short.

| Runner | Default | Largest budget |
| --- | --- | --- |
| macOS | 8,192 | The model's own limit, 262,144 for every packaged Qwen model |
| Linux | 32,768 | 32,768 |
| Windows | 8,192 | 8,192 |

To choose another budget, add `"context_budget":{"total_tokens":33002}` to a v2 `hello`. Send `"context_budget":{}` to keep the default and learn what it is. The successful `welcome` then has the budget in effect and the largest one:

```json
"context_budget":{"total_tokens":33002,"maximum_tokens":262144}
```

If the field is missing, the host or runner is older and has confirmed nothing. The conversation still works. The budget lasts for the epoch.

BouBou uses the number exactly or refuses it. It refuses a value that is not an integer, is above the maximum or leaves no token for the prompt beside the reply. The smallest budget is 1,025 on macOS and 257 on Linux and Windows. An `ask` on Windows keeps 1,024 tokens for its answer, so it needs a larger one. If the same `hello` has `max_output_tokens`, the smallest is 2, and that limit must be below the budget. The refusal is one error `welcome` with the range:

```json
"error":{"code":"unsupported_setting","fix":"The game's mod must ask for a context budget of 257 to 32768 tokens.","field":"context_budget.total_tokens","minimum":257,"maximum":32768}
```

Only heartbeats follow in that epoch. Start a new epoch with another value.

The maximum is the model's limit, not a promise about speed or free memory. Long prompts are slow, and a larger budget can still hit the 30-second reply limit. On a 16 GB M1 Pro, the first text took about 26 seconds with a prompt of 7,168 tokens read in full, and one of about 10,000 tokens timed out. On macOS, an ordinary reply reads only what is new, but [some replies read the whole prompt](../API.md#choose-the-context-budget), and one that drops old turns reads the rest of the history again. A long conversation fills the budget, so choose a smaller one if replies become too slow.

### Limit the length of replies

| Runner | Longest reply by default, in tokens |
| --- | --- |
| macOS | 1,024 |
| Linux | What the prompt leaves of the context budget |
| Windows | 128, 256 with offered actions, 1,024 for an `ask` |

An action that the app or the decision model requires can use 256 tokens on every runner.

When a reply reaches its limit, BouBou speaks the words so far to their end and sends them as the final `say`. It reads no fallback line and sends no action from that reply. The model does not remember a cut reply in later turns, so put what matters in `state`.

At a default limit, a reply without words fails, and so does one that BouBou was preparing with the [decision model](#optional-decision-model).

To choose another limit, add `"max_output_tokens":60` to a v2 `hello`. Any whole number from 1 can be sent. It counts for every reply of the epoch: to typed words, held speech, events and action results, and for each `ask`. A long limit takes room from the prompt, because BouBou keeps that many tokens free for the reply.

The successful `welcome` repeats the limit in effect, `"max_output_tokens":60`. If the field is missing, the host or runner is older and has confirmed nothing. The conversation still works, but BouBou does not tell the app when a reply is cut off.

The limit must be below the [context budget](#choose-the-context-budget) in effect. Otherwise one error `welcome` names the largest one:

```json
"error":{"code":"unsupported_setting","fix":"The game's mod must ask for a max_output_tokens of 1 to 8191 tokens.","field":"max_output_tokens","minimum":1,"maximum":8191}
```

Only heartbeats follow in that epoch. Start a new epoch with another value.

Do not use `maximum` itself. BouBou accepts it, but it leaves one token for the whole prompt, and even the shortest question needs more once it is formatted for the model. Ask for no more than your longest reply needs.

If a confirmed limit leaves too little room, a turn [does not fit](#content-limit). Give later messages a [smaller limit of their own](#set-another-limit-for-one-message), or start a new epoch with a smaller `max_output_tokens` in `hello`.

You can send a typed turn or an event again with a smaller limit, but only if BouBou sent no `act` for it. The follow-up after an action can also be what does not fit, and sending the turn again could then repeat the action. Never send held speech again. Put the smaller limit in the `status.review` of the next one.

After the confirmation, BouBou marks each reply that reached the limit, even one without words:

```json
{"v":2,"e":"k3h9x0qa","s":3,"t":"say","turn":"g1","gen":1,"text":"The ferry leaves at nine from the","final":true,"incomplete":true}
```

- Windows leaves an unfinished last sentence out of a spoken reply, so its text can be empty. A `delivery` then says `failed`, otherwise how the playback ended.
- If the limit cuts off a required action, or one that BouBou was preparing with the [decision model](#optional-decision-model), the reply fails as usual, without `incomplete`.
- An `ask` fails with `"reason":"max_output_tokens"`. BouBou discards its partial text.

A limit is not a style. For short lines, also ask for them in `instructions`.

#### Set another limit for one message

After the same confirmation, a `turn`, an `event`, an `ask` or a [`status.review`](#answer-a-question-from-the-app) can carry its own `max_output_tokens`, a whole number from 1. For example, spoken replies can stay at 60 tokens while a request for notes gets 1,500:

```json
{"v":2,"e":"k3h9x0qa","s":3,"t":"ask","id":"a1","instructions":"Summarize the notes.","input":"West wing.\nRoom 41.","max_output_tokens":1500}
```

It replaces the limit of the epoch for every reply to that message, including the one permitted correction and the follow-up after its action. The next message uses the limit of the epoch again. To use only such limits, ask for an ordinary number in `hello` first.

- A large limit on a `turn`, an `event` or a review can [remove older turns](#content-limit) from the history to make room. They stay removed for the rest of the epoch. An `ask` never removes any.
- The number must be below the context budget. Otherwise only that message fails, and no older turn is removed. An `ask` fails with `too_long`. The others end without an answer, as when a turn does not fit, but their words stay in the conversation.
- Leave the field out next to an exact `reply`, which does not use the model. BouBou drops a message that has both, and one whose number is not a whole number from 1.
- If the `welcome` has no `max_output_tokens`, leave the field out. BouBou drops a request that has it and sends no answer.

### Choose how long spoken replies are

BouBou tells the model to keep spoken replies to one or two sentences unless the user asks for more. To decide the length in your own `instructions`, add `"app_reply_length":true` to a v2 `hello`. Rely on it only if the successful `welcome` also has `"app_reply_length":true`. If the field is missing, the host or runner is older and still has the rule.

After the confirmation, BouBou leaves out only that rule in this epoch. The [token limit](#limit-the-length-of-replies) stays the same. Windows stops after 128 tokens by default, so also ask for a higher `max_output_tokens` if you want long passages there.

### Choose a voice

Name a voice in `voices` under the engine that speaks, which is the part before the colon in `boubou run kokoro:82m`. On Windows it is `pocket-tts`. ASCII letter case does not matter. The voice then speaks every reply, exact line and fallback line of the epoch. Kokoro has an exception, described below.

| Engine | Voices |
| --- | --- |
| `qwen3-tts` | Its nine built-in speakers, such as `ryan` |
| `kokoro`, `kitten-tts`, `phonon` | The names that `--voice` accepts, if they speak the language of the startup voice. Write a Phonon name with its spaces, such as `Old Mortlake`. |
| `pocket-tts` on Windows | `alba`, `marius`, `javert`, `fantine`, `eponine`, `azelma`, `anna`, `vera`, `charles`, `paul`, `george`, `mary`, `jane`, `michael`, `eve`, `bill_boerst`, `peter_yearsley`, `stuart_bell`, `caro_davy`. The startup voice is `alba`. |
| Every other engine, and `pocket-tts` elsewhere | Only the startup voice |

If the person started BouBou with a cloned voice or a recording, only that voice speaks. BouBou declines any other name and every path: the startup voice speaks, the rest of the session starts normally, and the local log has one line without your text.

To learn which voice speaks, add `"voice_id":true` to a v2 `hello`. The successful `welcome` then has its ID in lowercase, like `id` in [`GET /audio/voices`](../API.md#voice-access):

```json
"voice_id":"af_bella"
```

- Compare it with your request without regard to letter case. Another ID means that BouBou declined the request.
- `default` is the model's own voice when BouBou was started without a voice name. Pocket TTS and Qwen3-TTS have a name even then, such as `alba` or `aiden`.
- `custom` is a voice that BouBou does not name, such as a clone.
- When the player speaks another language, any Kokoro model can answer in that language's default voice, even if the reply is in English. `voice_id` stays the same.
- If the field is missing, the host is older. It passes any name on to the engine, which can ignore it.

## Realtime mapping

See [sections 3.6 and 3.8 of the Realtime contract](https://github.com/runboubou/boubou/issues/168) for socket semantics and limits. File delivery, epochs, acknowledgements, generations and the request queue are specific to the mailbox.

| Mailbox | Realtime |
| --- | --- |
| `hello.instructions` | `session.update` with `session.instructions` |
| v2 `hello.decision_model` | Explicit changes use `tools:[]` and `tool_choice:"auto"`. Wait for `session.updated` with both the matching `session.decision_model` and server-only top-level `decision_model_confirmed:true`. Older runners can echo arbitrary settings. |
| v2 `hello.profiles` and `welcome.profile` | Mailbox only. The person who starts the service chooses its models. |
| v2 `hello.decision_turns` | [`session.decision_turns:true`](../API.md#decision-turns) in the first `session.update`. Wait for server-only top-level `decision_turns_confirmed:true` in `session.updated`. |
| v2 `hello.exact_instructions` | [`session.exact_instructions:true`](../API.md#exact-instructions) in the first `session.update`. Wait for server-only top-level `exact_instructions_confirmed:true` in `session.updated`. |
| v2 `hello.app_reply_length` | [`session.app_reply_length:true`](../API.md#length-of-spoken-replies) in the first `session.update`. Wait for server-only top-level `app_reply_length_confirmed:true` in `session.updated`. |
| v2 `hello.context_budget` | [`session.context_budget`](../API.md#choose-the-context-budget) in the first `session.update`. Wait for server-only top-level `context_budget_confirmed` in `session.updated`. The public socket refuses a request that does not fit instead of dropping old turns. |
| v2 `hello.max_output_tokens` | `session.max_output_tokens` in the first `session.update`. The private link waits for server-only top-level `max_output_tokens_confirmed:true` in `session.updated`, because older runners echo the value without checking it. The field of a single message is `response.max_output_tokens` in each `response.create` for it. `say.incomplete` is a `response.done` with status `incomplete` and reason `max_output_tokens`. |
| v2 `hello.rejections` and `rejected` | Mailbox only. Without `hello.context_budget`, the private link sends `session.context_budget:{}` to learn the default. |
| v2 `hello.long_reply` | Mailbox only. No session setting asks for it. On the private link, server-only top-level `long_reply_confirmed` in `session.updated` has the longest exact line that the runner reads. |
| v2 `turn.tool_choice` or `status.review.tool_choice` | `response.create` sets the choice and the matching single function or empty tool list for this response. Explicit choices skip automatic scoring. Session settings stay unchanged. |
| `hello.tools` and the current `offered` | Selected `session.tools` entries add `"type":"function"`. Explicit requests with no eligible tools send `tools:[]` and `tool_choice:"none"` for one response, leaving session tools unchanged. |
| `hello.voices`, v2 `hello.voice_id`, `hello.fallback` and v2 `hello.silent_failure` | Mailbox only. The public socket requires a [built-in startup voice](../API.md#voice-access). Socket clients handle failures themselves. |
| `state` | A separate user `input_text` starting with `[context, not said by the user]` followed by the JSON object or [app text](#decision-turns) |
| `turn.input` or held speech | A user `message` with `input_text`, or input audio |
| v2 `hello.app_reply` | The private link verifies `audio.input.turn_detection.create_response:false` before confirming support. When the app hands a spoken question back, BouBou sends `response.create` in the same conversation. |
| v2 `hello.talk_key`, `hello.mic_state`, `hello.named_key`, `status.talk_key`, `key` and `status.mic` | Mailbox only |
| `event` | A separate user item starting with `[event, not said by the user]`, then the kind, JSON facts or [app text](#decision-turns) and optional `(call ID)`. For generated replies, request a response with `tools:[]` and `tool_choice:"none"`. To let [decision turns](#decision-turns) choose an action, put the offered functions in `session.tools` and request the response without overrides. The mailbox handles `event.reply` through local voice playback. |
| `say` | `response.output_audio_transcript.delta` or `response.output_text.delta`, with audio in `response.output_audio.delta` |
| `act` and `result` | Collect `response.function_call_arguments.done`. Wait for a successful `response.done` before acting. Send a `function_call_output` item with the original `call_id`. For a `done` or `failed` follow-up, use the same response overrides as for an event. |
| v2 `result` with `"status":"silent"`, and `delivery` | Mailbox only. Socket clients play the audio themselves and decide whether to request a follow-up. |
| `cancel` | `response.cancel` |
| Reply and `ask` deadlines, v2 `hello.ask_timeout` and `ask.timeout_ms` | Mailbox only. The mailbox sends `response.cancel` when one passes. Server-only top-level `host_deadlines_confirmed:true` in `session.updated` means that the runner puts no read limit of its own on a reply and that a cancel stops the model. Without it, the `welcome` omits `ask_timeout`. Older Linux and Windows runners give up when the model is silent for 20 seconds. Public Realtime keeps that limit. |
| `ask` and `answer` | An explicit text-only `response.create` outside the conversation, text deltas and `response.done` |

The modular runner keeps its reply-language rule for speech and text, except for isolated text with confirmed [exact instructions](#use-your-instructions-exactly). Spoken replies also keep the speaking rules, except the one on brevity with confirmed [`app_reply_length`](#choose-how-long-spoken-replies-are), treat marked items as background and use the user's latest words to decide whether to call a tool, unless [decision turns](#decision-turns) are confirmed.

On a socket, wait for `session.updated`, each `conversation.item.created` receipt and the previous `response.done` before requesting a reply. To make an isolated request, send all six fields together.

```json
{"type":"response.create","response":{"conversation":"none","output_modalities":["text"],"instructions":"Reply with the room number only.","input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"West wing.\nRoom 41."}]}],"tools":[],"tool_choice":"none"}}
```

`conversation:"none"` prevents history writes. Explicit `input` prevents history reads. Explicit `instructions`, `tools` and `tool_choice` prevent inheritance. Collect `response.output_text.delta` for the ID from `response.created`. Only `response.done` with `completed` commits the answer. Discard output on `cancelled`, `failed` or `incomplete`. An error rejecting a create can arrive before any response ID is assigned. After cancellation wait for the terminal event, even if cancellation raced `response.created`.

The mailbox waits for the runner to confirm each session update and conversation item before requesting a reply. A rejected strategy leaves the initial conversation intact. The runner waits up to ten seconds for the optional model to load so a new connection can take over within the host's 15-second retry window. The mailbox allows up to 40 seconds for the whole exchange. Other updates, items and cancellations have ten seconds. BouBou closes the link on timeout or rejected conversation settings, input or action result. Start a fresh epoch after a disconnect. Never resend the unfinished work.

## Local reports

On user request the app can send `report` with `note` (text), `turns` (turn IDs), `mods` (up to 500 unique IDs of 1–100 characters) and `log` (a relative path up to 100 characters). Use `/` between names made of `A-Za-z0-9_.-`, with no leading dots except up to two initial `../` components. BouBou saves a local text report under `boubou/reports` in the system data directory. In the desktop app, **Open reports folder** in the BouBou menu opens that folder. The report includes game details, recent turns and actions, link diagnostics and up to the last 4,000 characters of the specified log if available. BouBou excludes the mailbox files. For an app in the [shared folder](#the-shared-folder), it also leaves out a log outside the app's own folder, whether through `../` or a link. Keep private text out of the app's own logs and review reports before sharing.

## Shared examples

Check individual messages against the [valid v1](../src/link/vectors/valid.json), [invalid v1](../src/link/vectors/invalid.json), [valid v2](../src/link/vectors/v2/valid.json) and [invalid v2](../src/link/vectors/v2/invalid.json) examples. Each [too-new hello](../src/link/vectors/v2/too_new.json) gets an `update_boubou` welcome.

The [v2 handshake examples](../src/link/vectors/v2.json) cover version pairs and runner receipts. Replay `hello`, `pending`, `empty`, `ready`, `offer` and `turn`. Then interrupt before a proposal, or follow `proposal` with `loss` and a delayed result. A new boot reading the used epoch returns `restart`.

Each [mailbox scenario](../src/link/vectors/scenarios/) lists timed steps (`ms` from start), the `side`, `file` and purpose. Writes use `append` or `rewrite` for app lines and `replace` for the return array. `raw` supplies exact file text where bytes matter. Reads list the sequence numbers handled or dropped as stale. Emit heartbeats only where shown when replaying a scenario. A step marked `"ready":true` is where BouBou finishes getting ready and may add a successful `welcome`. Until then it answers `not_ready`. A BouBou step's `runner` sets what the replay's runner does from then on: `hold` keeps its events back, `release` delivers them, `unconfirmed` delivers them but never confirms the decision model, `lose` reports that the session lost the model, `cut` ends the next reply at its token limit, and `too_long` refuses the next prompt because it does not fit. Like `ready`, it only drives BouBou's side, so apps ignore it.
