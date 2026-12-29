-- Interactive child process for the Rust Game Link integration test.
local BouBou = dofile("lua/BouBou.lua")
local json = BouBou.json
local folder, game, mode = arg[1], arg[2], arg[3] or "llm"
local config = { game = game }
if mode == "all" or mode == "llm" then config.llm = "Qwen3.5-4B-Q4_K_M" end
if mode == "prepare" then config.llm, config.prepare_only = "Qwen3.5-4B-Q4_K_M", true end
if mode == "queue" then config.llm, config.interrupt_response = "Qwen3.5-4B-Q4_K_M", false end
if mode == "all" or mode == "stt" then config.stt = "whisper-base" end
if mode == "all" or mode == "tts" then config.tts = "pocket-tts:english_2026-10" end
local link = BouBou.open(config, folder)
local talk = config.stt and { key = 20 }
local now, paused, down, events, requests
local function receive(event)
    events[#events + 1] = event
end
function link.onCaptureLimit(press)
    receive({ type = "capture_limit", request = press.id })
end
function link.onTranscript(press, words, language)
    receive({ type = "transcript", request = press.id, text = words, language = language })
    if mode == "all" and link.current(press) then assert(link.reply({ source = press, user_text = words })) end
end
function link.onDone(_, event) receive(event) end
link.onInput, link.onRecorded, link.onPlayback = link.onDone, link.onDone, receive
function link.onLost(reason)
    requests = {}
    receive({ type = "lost", reason = reason })
end

requests = {}
io.stdout:setvbuf("line")
for line in io.lines() do
    local op, value = line:match("^(%w+) ?(.*)$")
    events = json.array()
    local request, err
    if op == "ask" then request, err = link.reply({ user_text = value })
    elseif op == "reply" then request, err = link.reply({ output_modalities = { "text" } })
    elseif op == "tool" then
        request, err = link.reply({ user_text = value, tools = { { type = "function", name = "look" } } })
    elseif op == "say" then request, err = link.say(value)
    elseif op == "announce" then request, err = link.say(value, { conversation = "none" })
    elseif op == "follow" then
        function link.onPlayback(event)
            receive(event)
            local sent, reason = link.say(value)
            receive({ type = "follow", sent = sent ~= nil, error = reason })
        end
    elseif op == "record" then request, err = link.record({ user_text = value })
    elseif op == "cancel" then request, err = link.cancel(assert(requests[tonumber(value)]))
    elseif op == "stop" then link.stop()
    elseif op == "leave" then link.leave()
    else
        if op == "tick" then now = assert(tonumber(value))
        elseif op == "pause" or op == "resume" then paused = op == "pause"
        elseif op == "down" or op == "up" then
            down = op == "down"
            if value ~= "" then now = assert(tonumber(value)) end
        else error("unknown harness command") end
        request, err = link.tick(now, paused, talk, down)
    end
    if type(request) == "table" and request.id then requests[request.id] = request end
    print(json.encode({ state = link.state, events = events, error = err }))
end
