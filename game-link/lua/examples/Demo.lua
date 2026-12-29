-- Shared Project Zomboid Build 42 controls. Install one example at a time.
local BouBou = require("BouBouDemo/BouBou")
local actionKey, stopKey = Keyboard.KEY_F8, Keyboard.KEY_F7

return function(models, action)
    models.game = "projectzomboid"
    local link = BouBou.open(models)
    local talk = not action and { key = actionKey } or nil
    local target, released, stopped, shown, note

    -- Only requests addressed to this player belong in the halo.
    local function remember() return target end
    local function show(to, text)
        if to and to == target and text and text ~= "" then note = text end
    end

    function link.onDone(request, result)
        show(request.state, result.completed and result.text or result.code)
    end

    function link.onCaptureLimit(press)
        show(press.state, "Recording ended at 30 seconds")
    end

    Events.OnTickEvenPaused.Add(function()
        local player = getPlayer()
        if not player and not target then return end
        local changed = not target or target.player ~= player
        if changed then
            target = { player = player }
            released, shown, note = false, nil, nil
        end
        local paused = not player or player:isDead() or isGamePaused()
        local down, stop = isKeyDown(actionKey), isKeyDown(stopKey)
        if stop and not stopped then link.stop() end
        -- Consume the edge before a callback can throw.
        local tap = released and down
        released, stopped = false, stop
        local key = not stop and not changed and talk or nil
        local _, err = link.tick(getTimestampMs(), paused, key, down, remember)
        local state = link.state
        local enabled = state.ready and not paused and not stop
        if action and enabled and tap then
            _, err = action(link, target)
        end
        released = enabled and not down

        if player and player == getPlayer() and not player:isDead() then
            local status = state.code or state.status
            if talk and state.ready then
                if state.mic then status = "Microphone " .. state.mic.status
                elseif state.voice == false then status = "Voice input unavailable"
                elseif not state.armed then status = "Preparing voice input" end
            end
            if err or note then
                player:setHaloNote(err or note)
                if status == "ready" then shown = status end
            elseif status ~= shown then
                player:setHaloNote(status)
                shown = status
            end
        end
        note = nil
    end)
    return link, show
end
