local demo = require("BouBouDemo/Demo")
local link, show = demo({
    stt = "whisper-base", llm = "Qwen3.5-4B-Q4_K_M",
    tts = "pocket-tts:english_2026-10", voice = "alba",
    instructions = "Answer in one short sentence."
})

function link.onTranscript(press, words)
    local player = press.state.player
    if link.current(press) and player == getPlayer() and not player:isDead() and not isGamePaused() then
        local _, err = link.reply({ source = press, user_text = words }, press.state)
        if err then show(press.state, err) end
    end
end
