# BouBou

Ask your agent to narrate a script, transcribe a recording, or run a language model on your computer. The [skill](skills/boubou/SKILL.md) also helps you connect apps, robots, and game mods to BouBou.

[Install BouBou](https://runboubou.com/download/) and use an agent that can run local commands. If your agent supports standalone skills, you can install just the skill with the [Skills CLI](https://skills.sh/).

```sh
npx skills add runboubou/boubou --skill boubou
```

Try “Read script.txt in French and save each line as a separate WAV.” For an offline project, ask the agent to use only models and voices already on your computer.

## Privacy

This plugin contains instructions only. It has no hosted service or analytics. Your agent can pass scripts, recordings, and prompts to BouBou on your computer for local inference. You control how long to keep saved audio and transcripts. Delete them from the output folder when you no longer need them.

Your agent may send file contents and command output to its provider under that provider’s policies. Fetching guides or models contacts the documentation site or model host, which can see your IP address and the requested URL. Keep private content out of lookup requests.
