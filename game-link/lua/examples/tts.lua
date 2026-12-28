local demo = require("BouBouDemo/Demo")

demo({ tts = "pocket-tts:english_2026-10", voice = "alba" }, function(link)
    return link.say("The gate is open.")
end)
