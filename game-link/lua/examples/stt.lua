local demo = require("BouBouDemo/Demo")
local link, show = demo({ stt = "whisper-base" })

function link.onTranscript(press, words)
    if press.state == getPlayer() then show(words) end
end
