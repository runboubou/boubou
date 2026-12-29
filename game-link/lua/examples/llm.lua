local demo = require("BouBouDemo/Demo")

demo({ llm = "Qwen3.5-4B-Q4_K_M" }, function(link, target)
    return link.reply({
        user_text = "Name one useful item to pack for a hike.", output_modalities = { "text" }
    }, target)
end)
