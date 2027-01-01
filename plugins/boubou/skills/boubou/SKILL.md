---
name: boubou
description: Run AI locally with BouBou. Use for voiceovers and narration (TTS), transcription (STT), speech detection, voice cloning, local language models, realtime conversations, and AI integration in apps, robots, or game mods.
license: MIT
---

# BouBou

Check `boubou --version`. If the CLI is missing, help the user [install BouBou](https://runboubou.com/download/). Consult local `--help` or just the relevant Markdown guides in the [docs index](https://runboubou.com/llms.txt). Prefer the installed version when they differ.

## Choose the simplest route

- **Run** — Use `boubou run MODEL [INPUT]` for text generation, speech synthesis, transcription, or speech detection. No server required. Add `--offline` to prevent downloads.
- **Server** — Use local HTTPS for apps and voice cloning. Use Realtime over WSS for live conversations. Select only the stages the task needs.
- **Game Link** — Connect games and mods to BouBou Desktop via the Lua client or file protocol.

## Discover what works here

Respect the user's choices and project settings. Otherwise, match the task, language, and hardware. Prefer suitable cached models. Confirm before a large download. `boubou list` shows supported IDs. Verify local files with `boubou doctor MODEL [--voice VOICE]`.

For Server calls, follow the [connection guide](https://runboubou.com/docs/local-ai/server/connections.md). Keep credentials out of output. Query `/v1/capabilities` and `/v1/models`. Follow the advertised prepare or check route before sending content.

## Match a voice

When the user hasn't named a voice, check for a running local Server even if you'll render with Run. Use the [authenticated catalog example](https://runboubou.com/docs/local-ai/server/api/voices.md) to `GET /v1/audio/voices?model=MODEL`. Check **all** returned voices for `languages[].code` and `installed`. Without a Server, check documented candidates with `boubou doctor MODEL --voice VOICE`. Report only what you checked.

Match requested traits using documented descriptions or an actual listening comparison of the same short line. A default, name, or pitch alone cannot confirm gender, accent, or tone. If you can't tell, mark the choice as provisional and offer a second take when available.

For narration, pipe the script text to `boubou run MODEL - --voice VOICE -o FILE.wav`. A filename passed as text is spoken aloud. Use a fresh path per take, verify the audio, and share playable files.
