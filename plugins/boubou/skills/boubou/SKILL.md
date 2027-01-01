---
name: boubou
description: Use an existing local BouBou installation to transcribe recordings, find speech intervals, or run a cached language model offline. Also use for planning speech input in apps, robots, and game mods.
license: MIT
---

# BouBou

Use only the installed CLI, cached models, and files the user selected. Keep the task offline. Do not install software, download models, contact a service, read credentials, or change settings.

## Find a local model

1. Check `boubou --version` and consult local `boubou run --help` as needed. If the CLI is missing, report that prerequisite and stop.
2. Read the built-in IDs with `boubou list`. Respect a model the user selected. Otherwise check candidates with `boubou doctor MODEL` until a verified match is found or the list is exhausted.
3. Match the operation and language. For speech intervals look for `detection` even on IDs without `vad` in the name. Use `transcription` for words and `generation` for text. If no suitable model is cached, report what is missing.

## Run the requested task

- For speech detection or transcription, check the selected recording’s format and duration. Run `boubou run MODEL AUDIO_PATH --offline`. Report any gaps and check that timestamps are ordered and within the recording. A volume threshold cannot distinguish speech from noise.
- For a local language model, pass the user's prompt as text on stdin to `boubou run MODEL - --offline`.
- For integration advice, describe the relevant component. Use Run for individual files, Server Realtime for live input, and Game Link for a game mod. Keep this step to design advice.

Return the result and the model ID. Save a transcript or timestamps only when requested, using a new file. Recordings are inputs for analysis only. This edition does not produce audio or imitate people.
