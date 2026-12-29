local demo = require("BouBouDemo/Demo")

demo({ stt = "whisper-base" }, nil, function(_, press, words, show)
    show(press.state, words)
end)
