-- Shared Project Zomboid Build 42 controls. Install one example at a time.
local BouBou = require("BouBouDemo/BouBou")
local actionKey, stopKey = Keyboard.KEY_F8, Keyboard.KEY_F7
local actionName = getKeyName(actionKey)
local retryable = { lost = true, failed = true, missing_files = true }

-- Say what the player can do next. Each change is shown once. Only a pending
-- approval repeats, because the note fades and the player may miss it.
local REMIND = 5000
local messages = {
    setup = "Connecting. Start BouBou if it is closed",
    awaiting_approval = "Open BouBou in the menu bar or tray and choose Download",
    waiting = "Waiting to prepare AI files",
    downloading = "Downloading AI files",
    verifying = "Checking AI files",
    loading = "Loading AI models",
    paused = "Paused in BouBou. Resume there to continue",
    busy = "BouBou is busy with another app",
    waiting_for_memory = "Close other apps to free memory",
    lost = "Connection lost. Open BouBou, then press " .. actionName .. " to retry",
    missing_files = "AI files are missing. Press " .. actionName .. " to retry",
    failed = "Setup failed. Check the configuration or update BouBou, then press " .. actionName .. " to retry"
}

return function(models, action, onTranscript)
    models.game = "projectzomboid"
    local talk = not action and { key = actionKey } or nil
    local link, target, released, stopped, shown, shownAt, note

    -- Only requests addressed to this player belong in the halo.
    local function remember() return target end
    local function show(to, text)
        if to and to == target and text and text ~= "" then note = text end
    end

    local function open(player)
        target = { player = player }
        released, shown, note = false, nil, nil
        link = BouBou.open(models)
        function link.onDone(request, result)
            local text = result.completed and result.text or result.code
            if result.status == "incomplete" then text = "Reply incomplete" end
            show(request.state, text)
        end
        function link.onCaptureLimit(press)
            show(press.state, "Recording ended at 30 seconds")
        end
        function link.onTranscript(press, words)
            if onTranscript then onTranscript(link, press, words, show) end
        end
    end

    local function leave()
        if link then link.leave() end
        link, target = nil, nil
    end

    -- PZ reloads Lua before the main menu. Leave while this save still owns the link.
    Events.OnPostSave.Add(leave)
    Events.OnPlayerDeath.Add(function(player)
        if target and target.player == player then leave() end
    end)
    Events.OnTickEvenPaused.Add(function()
        local player = getPlayer()
        if player and player:isDead() then leave() return end
        if player and target and target.player ~= player then leave() end
        if not player and not link then return end
        if not link then open(player) end
        -- A temporary gap can still deliver Stop and acknowledgments.
        local paused = not player or isGamePaused()
        local down, stop = isKeyDown(actionKey), isKeyDown(stopKey)
        if stop and not stopped then link.stop() end
        -- Consume the edge before a callback can throw.
        local tap = released and down and not paused and not stop
        released, stopped = false, stop
        if tap and retryable[link.state.status] then
            link.leave()
            open(player)
        end
        local key = player and not stop and talk or nil
        local now = getTimestampMs()
        local _, err = link.tick(now, paused, key, down, remember)
        local state = link.state
        if action and state.ready and tap then
            _, err = action(link, target)
        end
        released = (state.ready or retryable[state.status]) and not (down or paused or stop)

        if player and player == getPlayer() and not player:isDead() then
            local status = messages[state.status] or state.status
            -- BouBou starts preparing for play only while the game runs.
            if paused and state.status == "waiting" then status = "Resume the game to continue setup" end
            if state.code then status = status .. " (" .. state.code .. ")" end
            if talk and state.ready then
                if state.mic then status = "Microphone " .. state.mic.status
                elseif state.voice == false then status = "Voice input unavailable"
                elseif not state.armed then status = "Preparing voice input" end
            end
            if err or note then
                player:setHaloNote(err or note)
                if status == "ready" then shown = status end
            elseif status ~= shown or (state.status == "awaiting_approval" and now - shownAt >= REMIND) then
                player:setHaloNote(status)
                shown, shownAt = status, now
            end
        end
        note = nil
    end)
end
