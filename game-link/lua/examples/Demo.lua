-- Shared Project Zomboid Build 42 controls. Install one example at a time.
local BouBou = require("BouBouDemo/BouBou")
local actionKey, stopKey = Keyboard.KEY_F8, Keyboard.KEY_F7

return function(models, action)
    models.game = "projectzomboid"
    local link = BouBou.open(models)
    local talk = models.stt and { key = actionKey }
    local pressed, stopped, shown, note

    function link.onDone(_, result)
        local text = result.completed and result.text or result.code
        if text and text ~= "" then note = text end
    end

    Events.OnTickEvenPaused.Add(function()
        local player = getPlayer()
        if not player then return end
        local paused = isGamePaused() or player:isDead()
        local down, stop = isKeyDown(actionKey), isKeyDown(stopKey)
        if stop and not stopped then link.stop() end
        local _, err = link.tick(getTimestampMs(), paused, talk, down, getPlayer)
        if action and down and not pressed and not paused and not stop then
            _, err = action(link)
        end
        pressed, stopped = down, stop

        local state = link.state
        local status = state.code or state.status
        if state.mic then status = "Microphone " .. state.mic.status
        elseif talk and state.ready and not state.armed then status = "Waiting for microphone" end
        if note or err or status ~= shown then
            player:setHaloNote(err or note or status)
            shown, note = status, nil
        end
    end)
    return link, function(text) note = text end
end
