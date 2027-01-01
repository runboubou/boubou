# BouBou

Ask your agent to narrate a script, transcribe a recording, or run a language model on your computer. The [skill](skills/boubou/SKILL.md) also helps you connect apps, robots, and game mods to BouBou.

[Install BouBou](https://runboubou.com/download/) and use an agent that can run local commands. If your agent supports standalone skills, you can install just the skill with the [Skills CLI](https://skills.sh/).

```sh
npx skills add runboubou/boubou --skill boubou
```

Try “Read script.txt in French and save each line as a separate WAV.” For an offline project, ask the agent to use only models and voices already on your computer.

BouBou runs inference locally. Your agent can read the files you give it and may send their contents to its provider. It can also fetch public documentation and download missing models. The plugin includes instructions only.
