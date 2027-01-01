---
name: boubou
description: Use BouBou locally to transcribe recordings, find speech in audio, run a language model, or plan live speech input for an app, robot, or game mod.
license: MIT
---

# BouBou

Check `boubou --version`. If the CLI is missing, help the user [install BouBou](https://runboubou.com/download/). Consult local `--help` or just the relevant Markdown guides in the [docs index](https://runboubou.com/llms.txt). Prefer the installed version when they differ.

## Choose the simplest route

- **Run** — Use `boubou run MODEL [INPUT]` for text generation, transcription, or speech detection. No server required. Add `--offline` to prevent downloads.
- **Server** — Use local HTTPS for app requests or Realtime over WSS for live transcription. Select only the stages the task needs.
- **Game Link** — Connect games and mods to BouBou Desktop via the Lua client or file protocol.

Use recordings only as input for transcription or speech detection. This edition does not generate audio, build voices from recordings, or imitate people. When planning a larger interactive workflow, limit any spoken feedback to a built-in stock voice.

## Discover what works here

Respect the user's choices and project settings. Otherwise, match the task, language, and hardware. Prefer suitable cached models. Confirm before a large download.

`boubou list` gives IDs only. `boubou doctor MODEL` reports the operation and verifies files offline. Without a Server catalog, check the listed IDs until you find a verified match or exhaust the list. For speech intervals look for the `detection` operation, even on IDs without `vad` in the name. A volume threshold cannot distinguish speech from noise.

For Server calls, follow the [connection guide](https://runboubou.com/docs/local-ai/server/connections.md). Keep credentials out of output. Query `/v1/capabilities` and `/v1/models`. Follow the advertised prepare or check route before sending content.

## Check the result

For recordings, check the input format and duration. Verify that timestamps are ordered and fall within the recording. Use transcription when the user needs words as well as speech intervals. Report the actual model, any gaps, and the path to each requested output.
