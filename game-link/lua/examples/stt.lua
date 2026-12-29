local demo = require("BouBouDemo/Demo")
local link, show = demo({ stt = "whisper-base" })

function link.onTranscript(press, words)
    show(press.state, words)
end
