-- Run from the repository root with lua5.1 game-link/lua/tests/run.lua.
local root = "game-link/lua/"
local BouBou = dofile(root .. "BouBou.lua")
local json = BouBou.json
local APP, HOST = 4194304, 131072

local function codec()
    local emoji = pcall(string.char, 256) and string.char(55357, 56835) or string.char(240, 159, 152, 131)
    local raw = '["\\u0000\\n\\t\\u4e2d\\ud83d\\ude03",false,null,[],{},9007199254740991,-12.5e-1]'
    local prefix = string.rep("a", 4096)
    assert(json.encode(prefix .. '"\\' .. emoji) == '"' .. prefix .. '\\"\\\\\\ud83d\\ude03"')
    local t = json.decode(raw)
    assert(t[1]:sub(-#emoji) == emoji and t[6] == 9007199254740991 and t[7] == -1.25)
    assert(json.encode(t) == '["\\u0000\\u000a\\u0009\\u4e2d\\ud83d\\ude03",false,null,[],{},9007199254740991,-1.25]')
    for _, bad in ipairs({ '"\\ud800"', '"\\udc00"', '"\\x00"', '"\n"', '{"x":1,"x":2}',
        '[true,]', '[01]', '1e', '1.2.3', 'false true', '[]{}' }) do
        assert(not pcall(json.decode, bad))
    end
    assert(not pcall(json.encode, { [1] = 1, [3] = 3 }))
    -- A string supplied for one tool parameter can decode to 127 arrays.
    local argument = string.rep("[", 127) .. "1" .. string.rep("]", 127)
    assert(json.decode('{"items":' .. argument .. '}').items)
    assert(not pcall(json.decode, '{"items":[' .. argument .. ']}'))
    local caption = string.rep(emoji, 9000)
    local encoded = json.encode(caption)
    assert(#encoded == 108002 and json.decode(encoded) == caption)
    return caption
end

-- Exercise the same mod-storage calls and event handlers used in the game.
local storage, generation = nil, 0
function getModStorage() return storage end
function getRandomUUID()
    generation = generation + 1
    return "load-" .. generation
end

local function mailbox()
    local b = { now = 1700000000000, pub = 0, host = "H", cut = 0, ack = 0, reads = 0, writes = 0 }
    function b:reader(name)
        self.reads = self.reads + 1
        assert(name == "to_game.json")
        if not self.incoming then return end
        local text, offset = self.incoming .. (self.torn and "" or "\n"), 0
        self.reading = true
        return {
            mark = function() end,
            reset = function() offset = 0 end,
            skip = function(_, count)
                local moved = math.min(count, #text - offset)
                offset = offset + moved
                return moved
            end,
            read = function() return text:byte(offset + 1) end,
            readLine = function()
                if offset >= #text then return end
                local endAt = text:find("\n", offset + 1, true) or #text + 1
                local result = text:sub(offset + 1, endAt - 1)
                offset = endAt
                return result
            end,
            close = function() self.reading = false end
        }
    end
    function b:writer(name)
        self.writes = self.writes + 1
        assert(name == "to_boubou.txt" and not self.reading)
        if self.blocked then return end
        return {
            write = function(_, text) self.written = text end,
            close = function() self.outgoing = self.written end
        }
    end
    function b:app()
        local text = self.outgoing
        assert(#text <= APP and text:sub(-1) == "\n")
        assert(text:sub(1, 256):find('^{"v":3,"load":"[%w_-]+","pub":%d+,"host":"[%w_-]*",'))
        return json.decode(text)
    end
    function b:tick(ms)
        self.now = self.now + (ms or 120)
        return self.step(self.now, self.paused, self.key, self.down, self.remember)
    end
    function b:send(state, events, ack)
        self.pub = self.pub + 1
        self.ack = ack or self.ack
        self.incoming = string.format(
            '{"v":3,"load":"%s","pub":%d,"host":"%s","through":%d,"cut":%d,"state":%s,"records":%s}',
            self.load, self.pub, self.host, self.ack, self.cut, json.encode(state), json.encode(events or json.array()))
        self:tick()
    end
    function b:start(initial)
        self:tick()
        local first = self:app()
        self.load = first.load
        assert(first.host == "" and first.config and #first.records == 0)
        self:send({ ready = false, status = "setup" })
        local echo = self:app()
        assert(echo.host == self.host and not echo.config and echo.pub > first.pub)
        self.ready = { ready = true, status = "ready", position = "p1" }
        self:send(initial or self.ready)
        return first.config
    end
    function b:arm()
        self.ready.input = self:app().state.input
        self.ready.grant = "grant-" .. self.ready.input
        self.ready.armed = false
        self:send(self.ready)
        assert(self:app().state.grant == self.ready.grant)
        self.ready.armed = true
        self:send(self.ready)
    end
    storage = b
    return b
end

local function session(voice, initial)
    local b = mailbox()
    if voice then b.key = { key = 20 } end
    local link = BouBou.open({ game = "projectzomboid", llm = "test", stt = voice and "speech" })
    b.step = link.tick
    b:start(initial)
    return b, link
end

local function timing()
    local b, link = session(true, { ready = false, status = "loading", voice = true })
    b.ready.voice = false
    local function readsInTwelveFrames()
        local before = b.reads
        for _ = 1, 12 do b:tick(17) end
        return b.reads - before
    end
    assert(readsInTwelveFrames() <= 3)
    b:send(b.ready)
    assert(readsInTwelveFrames() <= 3)
    local q = assert(link.reply({ user_text = "wait" }))
    b:send(b.ready, nil, q.id)
    assert(readsInTwelveFrames() == 12)
    b.ready.caption = { request = q.id, text = "first words" }
    b:send(b.ready)
    assert(readsInTwelveFrames() <= 3)
    b.blocked = true
    link.stop()
    local writes = b.writes
    b:tick(17)
    assert(b.writes == writes)
    b.blocked = false
    b:tick(100)
    assert(b:app().cut == q.id)
end

local function staleGrant()
    local b, link = session(true)
    b:arm()
    local original = b:app().state.input
    for _ = 1, 4 do b:tick(16) end
    b:tick(2050)
    assert(not link.state.armed and not b:app().state.grant)
    b:arm()
    assert(link.state.armed and b:app().state.input == original + 1)
    local up = b.now
    b:tick(15)
    b:tick(19)
    b.down = true
    assert(b:tick(17))
    local press = b:app().records[1]
    assert(press.up == up and press.at == b.now)
end

local function held()
    local b, link = session(true)
    local original = {}
    b.remember = function() return original end
    b.down = true
    b:arm()
    assert(#b:app().records == 0)
    b.down = false
    b:tick()
    local old = b:app().state.input
    b.paused = true
    b:tick(1)
    b.paused, b.down = false, true
    b:tick(1)
    local renewed = b:app().state
    assert(renewed.input == old + 2 and not renewed.grant)
    b:send(b.ready)
    assert(#b:app().records == 0)
    b.down = false
    b:arm()
    local up = b.now
    b.down = true
    local press = assert(b:tick(17))
    local record = b:app().records[1]
    assert(record.type == "press" and record.up == up and record.at == b.now and record.key.key == 20)
    assert(record.grant == b.ready.grant and press.state == original)
    local limits = 0
    function link.onCaptureLimit(p)
        assert(p == press and link.current(p) and not link.reply({ source = p, user_text = "early" }))
        limits = limits + 1
    end
    local notice = { seq = 1, type = "capture_limit", request = press.id }
    b:send(b.ready, { notice }, 1)
    b:send(b.ready, { notice }, 1)
    assert(limits == 1)
    b.down = false
    local count = 0
    function link.onTranscript(p, words)
        count = count + 1
        assert(p == press and p.position == "p2" and words == "one")
        local bad, err = link.reply({ source = p, user_text = words, tools = { function() end } })
        assert(not bad and err == "invalid_value")
        assert(not link.say(nil, { source = p }))
        assert(link.reply({ source = p, user_text = words, tools = {}, context = {} }))
        assert(not link.record({ source = p, user_text = words }))
    end
    local transcript = { seq = 2, type = "transcript", request = press.id, text = "one", position = "p2" }
    b.ready.source = press.id
    b:send(b.ready, { transcript }, 1)
    local response = b:app()
    assert(response.through == 2 and response.records[1].source == 1)
    assert(response.records[1].response.user_text == "one")
    assert(json.encode(response.records[1].response.tools) == "[]")
    assert(json.encode(response.records[1].response.context) == "[]")
    b:send(b.ready, { transcript })
    assert(count == 1)
    for _ = 1, 5 do assert(link.reply({ user_text = "next" })) end
    link.stop()
    assert(b:app().cut == 7)
    b:tick(17)
    b.down = true
    local fresh = assert(b:tick(17))
    assert(fresh.id == 8 and not link.reply({ source = press, user_text = "late" }))
    assert(link.current(fresh) and #b:app().records == 7)
end

local function callbacks(caption)
    local b, link = session()
    local request = assert(link.reply({ user_text = "where", tools = json.array() }))
    local seen, played, inputs = 0, 0, 0
    function link.onInput(r, result)
        assert(r == request and result.position == "p2")
        inputs = inputs + 1
    end
    function link.onDone(r, result)
        assert(r == request and result.completed and #result.calls == 2)
        seen = seen + 1
        assert(result.calls[1].call_id == "a" and link.say("Here"))
    end
    function link.onPlayback(e)
        assert(e.item_id == "i2" and e.text == "")
        played = played + 1
    end
    local calls = {
        { call_id = "a", name = "observe", arguments = "{}" },
        { call_id = "a", name = "move", arguments = "{}" }
    }
    local batch = {
        { seq = 1, request = 1, type = "input", position = "p2" },
        { seq = 2, request = 1, type = "done", status = "completed", admitted = true, position = "p3", calls = calls }
    }
    b.ready.position = "p4"
    b:send(b.ready, batch, 1)
    assert(seen == 0 and inputs == 0 and b:app().through == 0)
    calls[2].call_id = "b"
    b:send(b.ready, batch)
    assert(b:app().through == 2 and b:app().records[1].response.after == "p3")
    b:send(b.ready, batch)
    assert(seen == 1 and inputs == 1)
    local keep = assert(link.record({ user_text = "keep" }))
    link.stop()
    local late = assert(link.say("never"))
    link.stop()
    assert(b:app().cut == late.id)
    local recorded
    function link.onRecorded(r) recorded = r end
    b:send(b.ready, {
        { seq = 3, type = "done", request = 2, status = "completed", admitted = true, calls = calls },
        { seq = 4, type = "recorded", request = keep.id, position = "p5" },
        { seq = 5, type = "playback", request = 2, item_id = "i2", status = "interrupted", text = "" },
        { seq = 6, type = "done", request = late.id, status = "completed", admitted = true }
    }, late.id)
    assert(recorded == keep and played == 1 and seen == 1)
    local last = assert(link.reply({ user_text = "last" }))
    function link.onDone(r, e)
        assert(r == last and e.text == caption and not e.completed and not e.calls)
        seen = seen + 1
    end
    b:send(b.ready, { { seq = 7, type = "done", request = last.id, status = "incomplete",
        admitted = true, text = caption, calls = calls } }, last.id)
    assert(seen == 2 and b:app().through == 7)
end

local function invalidButton()
    local b, link = session(true)
    b:arm()
    for _, key in ipairs({ { key = 20, mouse = 1 }, { key = 128 }, { key = 256 }, { mouse = 6 },
        { mouse = 0 }, { key = 1.5 }, { key = string.rep("x", APP) }, 20 }) do
        b.key, b.down = key, true
        local press, err = b:tick()
        assert(not press and err == "invalid_key")
        local state = b:app().state
        assert(not state.key and not state.grant and not link.state.armed)
    end
    b.key, b.down = { mouse = 5 }, false
    b:tick()
    b:arm()
    b.down = true
    assert(b:tick(17) and b:app().records[1].key.mouse == 5)
end

local function shortInterval()
    local b, link = session(true)
    b:arm()
    local first, called, up = {}, 0, b.now
    b.remember = function() called = called + 1 return first end
    b.down = true
    assert(not b:tick(0))
    local original = first
    first = {}
    local press = assert(b:tick(1))
    local record = b:app().records[1]
    assert(called == 1 and press.state == original and record.up == up and record.at == up + 1)
    assert(not b:tick(1) and link.current(press))
end

local function foreground()
    local b, link = session(true)
    b:arm()
    local first = assert(link.reply({ user_text = "question" }))
    b.ready.foreground = first.id
    b.ready.caption = { request = first.id, text = "working" }
    b:send(b.ready, nil, first.id)
    local decision = { conversation = "none", input = { { type = "message", role = "user",
        content = { { type = "input_text", text = "private" } } } } }
    local private = assert(link.reply(decision))
    local line = assert(link.say("old", { after = "stale" }))
    b.down = true
    local missed = assert(b:tick(17))
    local completed = {}
    function link.onDone(r, e)
        completed[r] = e.status
        if r == private then assert(link.say("guarded")) end
    end
    local function done(seq, request, status)
        return { seq = seq, request = request.id, type = "done", status = status, admitted = status == "completed" }
    end
    b:send(b.ready, { done(1, line, "refused"), done(2, missed, "refused") }, missed.id)
    assert(link.current(first) and link.state.caption.text == "working")
    b.ready.caption, b.ready.position = nil, "changed"
    b:send(b.ready, { done(3, private, "completed"), done(4, first, "completed") })
    assert(completed[first] == "completed" and completed[private] == "completed")
    assert(b:app().records[1].response.after == "p1")
    local prior = assert(link.reply(decision))
    b.down = false
    b:tick()
    b.down = true
    local accepted = assert(b:tick(17))
    -- The microphone statuses can be missed between two reads.
    b.ready.foreground, b.ready.position = accepted.id, "newer"
    b.ready.source = accepted.id
    function link.onTranscript(p)
        assert(p == accepted)
        assert(link.say("spoken", { source = p }))
    end
    b:send(b.ready, { done(5, prior, "completed"),
        { seq = 6, type = "transcript", request = accepted.id, text = "ask", position = "after-cut" } }, accepted.id)
    assert(not completed[prior] and not link.current(prior))
    assert(b:app().records[1].response.after == "after-cut")
end

local function announcement()
    local b, link = session()
    local marker = {}
    local message = assert(link.say("Inventory full.", { conversation = "none" }, marker))
    local line = b:app().records[1].response
    assert(message.state == marker and line.say == "Inventory full.")
    assert(line.conversation == "none" and not line.after)
end

local function inheritedOptions()
    local b = mailbox()
    local config = setmetatable({ game = "projectzomboid", llm = "test" },
        { __index = { interrupt_response = false } })
    local link = BouBou.open(config)
    b.step = link.tick
    assert(b:start().interrupt_response == false)
    local private = { conversation = "none", output_modalities = { "text" } }
    local input = { { type = "message", role = "user", content = { { type = "input_text", text = "ask" } } } }
    assert(link.reply(setmetatable({ input = input }, { __index = private })))
    assert(link.say("private", setmetatable({}, { __index = private })))
    local guarded = { __index = { after = "old" } }
    assert(link.reply(setmetatable({ user_text = "delayed" }, guarded)))
    assert(link.say("delayed", setmetatable({}, guarded)))
    local stale, err = link.say("stale", setmetatable({}, { __index = { source = {} } }))
    assert(not stale and err == "stale_source")
    local records = b:app().records
    for i = 1, 2 do
        local r = records[i].response
        assert(r.conversation == "none" and not r.after and r.output_modalities[1] == "text")
        assert(records[i + 2].response.after == "old")
    end
end

local function batchedPositions()
    local b, link = session()
    local first = assert(link.record({ user_text = "first" }))
    local second = assert(link.record({ user_text = "second" }))
    local decisions = {}
    function link.onRecorded(_, event)
        decisions[#decisions + 1] = assert(link.reply({
            conversation = "none", input = { { type = "message", role = "user",
                content = { { type = "input_text", text = "decide" } } } }
        }, event.position))
    end
    b.ready.position = "p3"
    b:send(b.ready, {
        { seq = 1, request = first.id, type = "recorded", position = "p2" },
        { seq = 2, request = second.id, type = "recorded", position = "p3" }
    }, second.id)
    function link.onDone(request)
        assert(link.say("answer"))
        assert(b:app().records[1].response.after == request.state)
    end
    b:send(b.ready, { { seq = 3, request = decisions[1].id, type = "done",
        status = "completed", admitted = true } }, decisions[2].id)
    assert(#b:app().records == 1 and b:app().records[1].response.after == "p2")
end

local function playbackPositions()
    for _, order in ipairs({ "early", "before", "after", "position" }) do
        local b, link = session()
        assert(link.say("Notice.", { conversation = "none" }))
        assert(link.record({ user_text = "New question?" }))
        local done = { request = 1, type = "done", status = "completed", admitted = true }
        local recorded = { request = 2, type = "recorded", position = "p2" }
        local play = { request = 1, type = "playback" }
        if order == "position" then play.position = "reported" end
        local events = { done, recorded }
        table.insert(events, order == "early" and 1 or order == "before" and 2 or 3, play)
        for i, event in ipairs(events) do event.seq = i end
        local plays, saves = 0, 0
        function link.onRecorded() saves = saves + 1 end
        local expected = play.position or (order == "early" and "p1")
        function link.onPlayback()
            plays = plays + 1
            local sent, err = link.say("Follow up.")
            if expected then assert(sent and b:app().records[1].response.after == expected)
            else assert(not sent and err == "no_position") end
        end
        b.ready.position = "p2"
        b:send(b.ready, events, 2)
        b:send(b.ready, events)
        assert(plays == 1 and saves == 1 and b:app().through == 3)
        assert(#b:app().records == (expected and 1 or 0))
    end

    local b, link = session()
    assert(link.say("First."))
    function link.onPlayback()
        assert(link.say("Guarded.", { after = "p1" }))
        assert(link.say("Notice.", { conversation = "none" }))
        error("app failed")
    end
    b.ready.position = "p2"
    local events = { { seq = 1, type = "done", request = 1 }, { seq = 2, type = "playback", request = 1 } }
    assert(not pcall(b.send, b, b.ready, events, 1))
    assert(link.say("Outside."))
    local records = b:app().records
    assert(records[1].response.after == "p1" and not records[2].response.after and records[3].response.after == "p2")
    -- The isolated follow-up must not acquire the newer position indirectly.
    function link.onPlayback()
        local sent, err = link.say("Still unanchored.")
        assert(not sent and err == "no_position")
    end
    b:send(b.ready, { { seq = 3, type = "playback", request = 3 } }, 4)
    assert(b:app().through == 3 and #b:app().records == 0)
end

local function committedBeforeStop()
    local b, link = session(true)
    b:arm()
    b.down = true
    local press = assert(b:tick(17))
    b.ready.source = press.id
    b:send(b.ready, { { type = "transcript", request = 1, seq = 1, text = "keep", position = "p1" } }, 1)
    local bad = assert(link.reply({ source = press, background = true, user_text = "keep" }))
    assert(not link.current(press))
    b:send(b.ready, { { type = "done", seq = 2, request = bad.id, status = "refused",
        admitted = false, code = "invalid_request", field = "background" } }, bad.id)
    assert(link.current(press))
    local writes = b.writes
    for _, options in ipairs({
        { user_text = "private", conversation = "none" },
        setmetatable({ user_text = "private" }, { __index = { conversation = "none" } }),
        setmetatable({ user_text = "private" }, { __index = { background = true } }),
        { user_text = "private", type = "reply" }
    }) do
        options.source = press
        local invalid, err = link.record(options)
        assert(invalid == nil and err == "invalid_request" and b.writes == writes and link.current(press))
    end
    local options = setmetatable({ source = press, user_text = "keep" }, { __index = { after = "p1" } })
    local stored = assert(link.record(options))
    assert(b:app().records[1].after == "p1")
    local result
    function link.onRecorded(_, event) result = event end
    link.stop()
    b:send(b.ready, { { type = "recorded", seq = 3, request = stored.id, position = "p2" } }, stored.id)
    assert(result and result.position == "p2" and not link.current(stored))
end

local function stalePress()
    local b, link = session(true)
    b:arm()
    b.down = true
    local press = assert(b:tick(17))
    local newer = assert(link.record({user_text = "Newer."}))
    local words
    function link.onTranscript(p, text)
        assert(p == press and not link.current(p))
        words = text
    end
    b:send(b.ready, {
        {type = "recorded", seq = 1, request = newer.id, position = "p2"},
        {type = "transcript", seq = 2, request = press.id, text = "Older.", position = "p2"}
    }, newer.id)
    assert(words == "Older." and not link.reply({source = press, user_text = words}))
end

local function paused()
    local b, link = session(true)
    local source
    function link.onTranscript(press) source = press end
    b:arm()
    b.down = true
    local first = assert(b:tick(17))
    b.down = false
    b.ready.position = "p3"
    b.ready.source = first.id
    b:send(b.ready, { { type = "transcript", request = 1, seq = 1, text = "one", position = "p2" } }, 1)
    assert(source == first)
    for _ = 1, 5 do
        b.now = b.now + 880
        b:send(b.ready)
    end
    assert(not link.current(first) and not link.say("late", { source = first }))
    b.down = true
    local second = assert(b:tick(17))
    b.down = false
    b.ready.source = 2
    b:send(b.ready, { { type = "transcript", request = 2, seq = 2, text = "two", position = "p4" } }, 2)
    assert(source == second)
    b.paused = true
    b:tick(1)
    local _, err = link.reply({ source = source, user_text = "late" })
    assert(err == "stale_source")
    assert(link.record({ user_text = "keep" }))
    assert(link.say("still ready"))
    assert(link.reply({ user_text = "typed" }))
    local frame = b:app()
    assert(frame.state.paused and not frame.state.key and not frame.state.grant and frame.cut == 0)
    assert(#frame.records == 3 and frame.records[2].response.after == "p3")
end

local function stopDuringCallback()
    local b, link = session()
    local order = assert(link.reply({ user_text = "two effects" }))
    local attempts, corrections = 0, 0
    function link.onDone(request, result)
        for _ = 1, #result.calls do
            if not link.current(request) then return end
            attempts = attempts + 1
            link.stop()
        end
    end
    function link.onPlayback() corrections = corrections + 1 end
    local calls = {
        { call_id = "a", name = "first", arguments = "{}" },
        { call_id = "b", name = "second", arguments = "{}" }
    }
    local terminal = { seq = 1, type = "done", request = 1, status = "completed", admitted = true, calls = calls }
    b:send(b.ready, { terminal }, 1)
    assert(attempts == 1 and not link.current(order) and b:app().cut == 1)
    local nextOrder = assert(link.reply({ user_text = "new" }))
    function link.onDone(r)
        assert(r == nextOrder)
        attempts = attempts + 1
        error("unknown effect")
    end
    terminal.seq, terminal.request = 2, 2
    local correction = { seq = 3, type = "playback", request = 1, item_id = "i1", text = "" }
    assert(not pcall(b.send, b, b.ready, { terminal, correction }, 2))
    b:tick()
    assert(attempts == 2 and corrections == 1 and b:app().through == 3)
end

local function recovery()
    local b, link = session()
    local req = assert(link.reply({ user_text = "unknown" }))
    local lost, reason
    function link.onLost(code, requests) reason, lost = code, requests end
    local ok = b.incoming
    b.incoming = ok:sub(1, -3)
    b:tick()
    b.incoming = ok:gsub("p1", "p2")
    b:tick()
    assert(link.state.position == "p1")
    b.incoming = ok:gsub("load", "dead")
    b:tick()
    assert(link.current(req))
    b.host = "new"
    b:send({ status = "setup", ready = false })
    local nextLoad = b:app()
    assert(reason == "host_changed" and lost[1] == req and not link.current(req))
    assert(nextLoad.load ~= b.load and nextLoad.host == "" and nextLoad.config and #nextLoad.records == 0)
    b.incoming = ok
    b:tick()
    assert(not link.state.ready and b:app().host == "")
    b:start()
    assert(link.reply({ user_text = "new" }))
    for _ = 1, 10 do
        b.now = b.now + 880
        b:send(b.ready)
    end
    assert(reason == "delivery_stalled" and b:app().config)
    b:start()
    local load = b.load
    for _ = 1, 5 do b:tick(1000) end
    assert(reason == "disconnected" and b:app().load ~= load)
end

local function setup()
    local b = mailbox()
    local shared = {
        game = "projectzomboid", stt = "speech", llm = "test", tts = "voice", voice = "alba",
        llm_backend = "cpu", context_budget = { total_tokens = 1000 }, max_output_tokens = 200,
        instructions = "private", stop_note = "private", temperature = 1, interrupt_response = false
    }
    local config = setmetatable({ prepare_only = true }, { __index = shared })
    local link
    local function open()
        link = BouBou.open(config)
        b.step = link.tick
        function link.onLost() error("setup has no pending work") end
    end
    open()
    b.paused, b.key, b.down = true, { key = 20 }, true

    -- BouBou may not be installed yet. Keep offering the first connection.
    b:tick()
    local load = b:app().load
    for _ = 1, 6 do b:tick(1000) end
    assert(b:app().load ~= load and b:app().config)
    local sent = b:start({ ready = false, status = "awaiting_approval" })
    assert(json.encode(sent.context_budget) == '{"total_tokens":1000}' and sent.prepare_only == true)
    assert(sent.max_output_tokens == 200)
    local count = 0
    for k in pairs(sent) do
        assert(sent[k] == config[k] or k == "context_budget")
        count = count + 1
    end
    assert(count == 9 and not b.outgoing:find("private", 1, true))
    for _ = 1, 10 do
        local before = b:app().pub
        b.now = b.now + 880
        b:send({ ready = false, status = "awaiting_approval" })
        assert(b:app().pub > before and b:app().load == b.load)
    end
    b.paused = false
    b:tick()
    local state = b:app().state
    assert(not state.paused and not state.input and not state.key and state.leave == nil)
    b:send({ ready = true, status = "ready", position = "p1" })
    assert(not link.state.ready and not link.reply({ user_text = "early" }))
    assert(link.state.status == "awaiting_approval")

    local function ended(status, code)
        local writes = b.writes
        for _ = 1, 20 do b:tick(1000) end
        assert(b.writes == writes and link.state.status == status and link.state.code == code)
        assert(not link.state.ready)
    end
    b.host = "new"
    b:send({ ready = false, status = "setup" })
    ended("lost", "host_changed")
    open()
    b:start({ ready = false, status = "downloading", downloaded = 1, total = 2 })
    b:send({ ready = false, status = "reset" })
    ended("lost", "host_changed")
    open()
    b:start({ ready = false, status = "verifying" })
    b:tick(5000)
    ended("lost", "disconnected")
    for _, status in ipairs({ "files_ready", "failed", "missing_files" }) do
        open()
        b:start({ ready = false, status = status })
        b:tick(1000)
        assert(b:app().load == b.load and not b:app().state.paused)
        b:tick(5000)
        ended(status)
    end

    -- Ordinary play must not ask again either. The terminal may never arrive.
    config = { game = "projectzomboid", llm = "test" }
    for _, status in ipairs({ "awaiting_approval", "downloading", "loading", "failed", "missing_files" }) do
        for _, how in ipairs({ "disconnected", "reset", "host" }) do
            open()
            b:start({ ready = false, status = status })
            if how == "disconnected" then b:tick(5000)
            else
                if how == "host" then b.host = b.host .. "x" end
                b:send({ ready = false, status = how == "reset" and "reset" or "setup" })
            end
            if status == "failed" or status == "missing_files" then ended(status)
            else ended("lost", how == "disconnected" and how or "host_changed") end
        end
    end

    -- An established link reconnects by itself. Losing that new setup does not.
    open()
    b:start()
    local reason
    function link.onLost(code) reason = code end
    b:send({ ready = false, status = "reset" })
    assert(reason == "host_changed" and b:app().load ~= b.load and b:app().config)
    b:start({ ready = false, status = "loading" })
    b:tick(5000)
    ended("lost", "disconnected")
end

local function leaving()
    local b, link = session(true)
    b:arm()
    b.down = true
    local press = assert(b:tick(17))
    local typed = assert(link.reply({ user_text = "unknown" }))
    local before, writes = b:app(), b.writes
    link.leave()
    local last = b:app()
    assert(b.writes == writes + 1 and last.load == before.load and last.host == before.host)
    assert(last.pub == before.pub + 1 and last.cut == 0 and last.through == before.through)
    assert(json.encode(last.records) == "[]" and last.state.paused and last.state.leave)
    assert(not last.state.key and not last.state.input and not last.state.grant and not last.config)
    assert(not link.current(press) and not link.current(typed) and not link.cancel(typed))
    link.leave()
    link.stop()
    assert(not link.say("late") and not link.record({ user_text = "late" }))
    function link.onDone() error("callback after leave") end
    function link.onLost() error("callback after leave") end
    b:send(b.ready, { { seq = 1, request = 2, type = "done", status = "completed", admitted = true } }, 2)
    b:tick(6000)
    assert(b.writes == writes + 1 and link.state.status == "left")

    -- Leaving inside a callback ends its batch and the rest of that tick.
    b, link = session(true)
    b:arm()
    local first = assert(link.record({ user_text = "one" }))
    local seen = 0
    function link.onRecorded()
        seen = seen + 1
        link.leave()
    end
    function link.onPlayback() error("callback after leave") end
    b.remember = link.onPlayback
    b.down = true
    b:send(b.ready, {
        { seq = 1, request = first.id, type = "recorded" }, { seq = 2, request = first.id, type = "playback" }
    }, 1)
    assert(seen == 1 and b:app().state.leave)

    -- A thrown callback can leave a batch for the next tick, before its read.
    b, link = session()
    assert(link.say("one") and link.say("two"))
    function link.onDone() error("app failed") end
    function link.onPlayback() link.leave() end
    local events = { { seq = 1, request = 1, type = "done" }, { seq = 2, request = 2, type = "playback" } }
    assert(not pcall(b.send, b, b.ready, events, 2))
    function link.onDone() error("callback after leave") end
    b:send(b.ready, { { seq = 3, request = 2, type = "done" } })
    assert(link.state.status == "left")

    -- An unanswered client has no host to tell.
    b = mailbox()
    link = BouBou.open({ game = "projectzomboid", llm = "test" })
    link.leave()
    assert(b.writes == 0)
    link = BouBou.open({ game = "projectzomboid", llm = "test" })
    link.tick(b.now)
    link.leave()
    link.tick(b.now + 2000)
    assert(b.writes == 1 and not b:app().state.leave)
end

-- Run the README's setup flow exactly as written.
local function documentedSetup()
    local file = assert(io.open(root .. "README.md"))
    local code = file:read("*a"):match("## Prepare files.-```lua\n(.-)```")
    file:close()
    local b, app = mailbox(), { show = function() end }
    assert(loadstring(code))()(app, BouBou)
    local playable = false
    b.paused = true
    b.step = function(ms, paused) app.tick(ms, paused, playable) end
    b:tick()
    assert(b.writes == 0)
    app.enable()
    assert(b:start({ ready = false, status = "awaiting_approval" }).prepare_only)
    b.paused, playable = false, true
    b:tick()
    assert(b:app().load == b.load)
    b.paused, playable = true, false
    b:send({ ready = false, status = "files_ready" })
    b:tick()
    assert(b:app().load == b.load and not b:app().state.leave)
    b.paused, playable = false, true
    b:tick()
    assert(b:app().state.leave)
    local config = b:start()
    assert(config.instructions and config.prepare_only == nil and b:app().load == b.load)
    app.disable()
    assert(b:app().state.leave)
    local writes = b.writes
    b:tick(6000)
    assert(b.writes == writes)
end

local function nesting()
    local b, link = session()
    local value = true
    for _ = 1, 122 do value = { value } end
    local first = assert(link.reply({ user_text = "one", metadata = { data = value } }))
    local next, err = link.reply({ user_text = "two", metadata = { data = { value } } })
    assert(not next and err == "invalid_value")
    link.stop()
    assert(b:app().cut == first.id and #b:app().records == 1)
end

local function unpublishedInput()
    local function blocked(link)
        local request, err = link.reply({})
        assert(not request and err == "invalid_conversation_item")
    end
    local b, link = session()
    local old = assert(link.record({ user_text = "old" }))
    b.blocked = true
    local lost = assert(link.reply({ user_text = "new" }))
    local dependent = assert(link.reply({}))
    assert(link.cancel(lost) == true and not link.current(dependent))
    blocked(link)
    for _, kind in ipairs({ "function_exchange", "function_call", "function_call_output" }) do
        assert(link.record({ item = { type = kind, role = "user" } }))
        blocked(link)
    end
    assert(link.say("Notice", { conversation = "none" }))
    assert(link.reply({ input = { { role = "user", content = "private" } }, conversation = "none" }))
    assert(link.reply({ after = "p1" }))
    b:send(b.ready, { { seq = 1, type = "recorded", request = old.id, position = "p2" } }, old.id)
    blocked(link)
    local next = assert(link.reply({ user_text = "next" }))
    local kept = assert(link.record({ item = { type = "message", role = "user", content = "keep" } }))
    local reply = assert(link.reply({}))
    assert(link.cancel(next) and link.current(reply))
    b.blocked = false
    b:tick()
    assert(not lost.id and not dependent.id and kept.id and reply.id == kept.id + 1)

    local function transcript()
        local box, client = session(true)
        box:arm()
        box.down = true
        local press = assert(box:tick(17))
        box.down, box.ready.source = false, press.id
        box:send(box.ready, { { type = "transcript", request = 1, seq = 1, text = "new", position = "p1" } }, 1)
        box.blocked = true
        return box, client, press
    end

    for _, case in ipairs({ "record", "reply", "item", "typed", "earlier", "published", "revoked", "expired", "clock", "ambiguous" }) do
        local box, client, press = transcript()
        if case == "earlier" or case == "published" then
            box.blocked = case == "earlier"
            assert(client.record({ user_text = "keep" }))
            box.blocked = true
        end
        local options = { source = press, user_text = "new" }
        if case == "typed" then options.source = nil end
        if case == "item" then options = { source = press, item = { role = "user", content = "new" } } end
        if case == "ambiguous" then options = { source = press, item = { type = "message" } } end
        local send = (case == "typed" or case == "reply") and client.reply or client.record
        local request = assert(send(options))
        if case == "revoked" then box.paused = true box:tick() end
        if case == "expired" or case == "clock" then
            -- Only the host can confirm expiry. The game clock can run ahead.
            if case == "expired" then box.ready.source = nil end
            for _ = 1, 5 do box.now = box.now + 900 box:send(box.ready) end
        end
        client.stop()
        client.stop()
        assert(request.cancelled and not request.id)
        box.blocked = false
        if case == "earlier" or case == "published" or case == "revoked" or case == "expired" then
            assert(client.reply({}))
        else
            blocked(client)
            assert(client.reply({ after = "p1" }))
            blocked(client)
            assert(client.record({ user_text = "replacement" }) and client.reply({}))
        end
    end

    -- A typed refusal can leave the earlier press current. Its committed
    -- transcript still replaces a question cancelled locally afterwards.
    for _, cancelSpeech in ipairs({ true, false }) do
        local retry, live, source = transcript()
        retry.blocked = false
        local bad = assert(live.reply({ user_text = "bad", after = "stale" }))
        retry:send(retry.ready, { { type = "done", seq = 2, request = bad.id, status = "refused",
            admitted = false, code = "stale_position", field = "after" } }, bad.id)
        retry.blocked = true
        if cancelSpeech then
            local spoken = assert(live.reply({ source = source, user_text = "lost" }))
            local bare = assert(live.reply({}))
            assert(live.cancel(spoken) and not live.current(bare))
            blocked(live)
        else
            local withdrawn = assert(live.reply({ user_text = "lost" }))
            assert(live.cancel(withdrawn))
            retry.blocked = false
            local fresh = assert(live.record({ source = source, user_text = "fresh" }))
            blocked(live)
            retry.ready.source = nil
            retry:send(retry.ready, { { type = "recorded", seq = 3, request = fresh.id, position = "p2" } }, fresh.id)
            assert(live.reply({}))
        end
    end

    -- An oversized item ID can leave only the compact receipt for a committed edit.
    local host, app, source = transcript()
    assert(app.cancel(assert(app.reply({ user_text = "lost" }))))
    host.blocked = false
    local fresh = assert(app.record({ source = source, item = {
        type = "message", role = "user", id = string.rep("x", HOST),
        content = { { type = "input_text", text = "new" } }
    } }))
    blocked(app)
    host:send(host.ready, { { type = "done", seq = 2, request = fresh.id, status = "failed",
        admitted = true, code = "result_too_large", field = "output", position = "p2" } }, fresh.id)
    assert(app.reply({}))

    local box, client, press = transcript()
    local typed = assert(client.reply({ user_text = "unsent" }))
    local kept = assert(client.record({ source = press, user_text = "new" }))
    assert(client.cancel(typed))
    box.blocked = false
    box:tick()
    blocked(client)
    box:send(box.ready, { { type = "recorded", seq = 2, request = kept.id, position = "p2" } }, kept.id)
    assert(client.reply({}))
end

local function pressure()
    local b, link = session()
    b.blocked = true
    local blocked = assert(link.reply({ user_text = "unsent" }))
    link.stop()
    assert(not blocked.id and not link.current(blocked))
    b.blocked = false
    b:tick()
    assert(b:app().cut == 0)
    local big = string.rep("x", APP / 2)
    local first = assert(link.reply({ user_text = big }))
    local queued = assert(link.record({ user_text = big }))
    assert(first.id and not queued.id and #b.outgoing <= APP)
    local cancel = assert(link.cancel(first))
    assert(cancel.id == 2 and not link.current(first))
    link.stop()
    assert(not queued.id and not queued.cancelled)
    b:send(b.ready, nil, 2)
    assert(queued.id == 3 and b.outgoing:find('"seq":3,', 1, true))
    b:send(b.ready, nil, 3)
    -- Leave room for the longest counters and a targeted cancellation.
    local max = 9007199254740991
    local overhead = #json.encode({
        v = 3, load = b.load, host = b.host, pub = max, cut = max, through = max, state = { paused = false },
        records = {
            { seq = max, type = "reply", response = { user_text = "" } },
            { seq = max, type = "cancel", request = max }
        }
    }) + 1
    local exact = string.rep("x", APP - overhead)
    local _, err = link.reply({ user_text = exact .. "x" })
    assert(err == "too_large")
    local limit = assert(link.reply({ user_text = exact }))
    assert(limit.id == 4 and #b.outgoing <= APP)
    b:send(b.ready, nil, 4)
    local pending = assert(link.reply({ user_text = "limit" }))
    local result
    function link.onDone(_, e) result = e end
    local frame = { { type = "done", request = pending.id, seq = 1, admitted = true,
        status = "completed", text = "" } }
    b:send(b.ready, frame, pending.id)
    local base = b.incoming
    local other = assert(link.reply({ user_text = "bound" }))
    frame[1].request, frame[1].seq = other.id, 2
    frame[1].text = string.rep("x", HOST - #base)
    b:send(b.ready, frame, other.id)
    assert(#b.incoming == HOST and result.request == pending.id)
    b.incoming = b.incoming:gsub('x"', '"', 1)
    b.torn = true
    b:tick()
    assert(#b.incoming == HOST - 1 and result.request == pending.id)
    b.torn = false
    b:tick()
    assert(result.request == other.id)
end

local function player()
    local p = {}
    function p:isDead() return self.dead end
    function p:setHaloNote(text) self.note = text end
    return p
end

local function example(mode, full)
    Keyboard = { KEY_F7 = 65, KEY_F8 = 66 }
    function getKeyName(key) return key == Keyboard.KEY_F8 and "Action" or "Stop" end
    local b, demo = mailbox()
    b.player = player()
    function b:keys(down, stop)
        self.down, self.stop = down, stop
        self:tick()
    end
    function getPlayer() return b.player end
    function getTimestampMs() return b.now end
    function isGamePaused() return b.paused or false end
    function isKeyDown(code) return code == Keyboard.KEY_F8 and b.down or code == Keyboard.KEY_F7 and b.stop end
    Events = {
        OnTickEvenPaused = { Add = function(f) b.step = f end },
        OnPostSave = { Add = function(f) b.exit = f end },
        OnPlayerDeath = { Add = function(f) b.death = f end }
    }
    function require(name)
        if name == "BouBouDemo/BouBou" then
            return { open = function(models)
                b.link = BouBou.open(models)
                return b.link
            end }
        end
        assert(name == "BouBouDemo/Demo")
        return function(models, ...)
            if full then
                models.stt, models.llm, models.tts, models.voice = "whisper-base", "Qwen3.5-4B-Q4_K_M",
                    "pocket-tts:english_2026-10", "alba"
            end
            demo(models, ...)
        end
    end
    demo = dofile(root .. "examples/Demo.lua")
    dofile(root .. "examples/" .. mode .. ".lua")
    return b
end

local function transcript(b)
    b.ready.source = 1
    b:send(b.ready, { { seq = 1, request = 1, type = "transcript", text = "test", position = "p1" } }, 1)
    return b:app().records
end

local function gestures(b, hold)
    local function held(count)
        b:keys(true)
        if hold then b:arm() else assert(not b:app().state.key) end
        assert(#b:app().records == count)
    end
    held(0) -- Already down during setup.
    b.paused = true
    b:keys(false)
    b:keys(true)
    b.paused = false
    held(0)
    for _, together in ipairs({ false, true }) do
        b:keys(false)
        b:keys(together, true)
        b:keys(true, true)
        assert(not b:app().state.key)
        held(0)
    end
    b:keys(false)
    b:keys(true)
    b:keys(true, true)
    held(1)
    assert(b:app().cut == 1)
    b:keys(false)
    b:keys(true)
    assert(#b:app().records == 2)
end

local function examples(full)
    for _, mode in ipairs({ "stt", "tts", "llm", "all" }) do
        local b = example(mode, full)
        local config = b:start()
        local hold = mode == "stt" or mode == "all"
        assert((config.stt ~= nil) == (full or hold))
        assert((config.tts ~= nil) == (full or mode == "tts" or mode == "all"))
        assert((config.llm ~= nil) == (full or mode == "llm" or mode == "all"))
        if hold then b:arm() else assert(not b:app().state.key) end
        b:keys(true)
        b.down = false
        local first = b:app().records[1]
        assert(#b:app().records == 1)
        if hold then
            assert(first.type == "press" and first.key.key == Keyboard.KEY_F8)
            b.ready.mic = { request = first.seq, status = "ready" }
            b:send(b.ready, nil, first.seq)
            assert(b.player.note == "Microphone ready")
            b.ready.mic = nil
            local records = transcript(b)
            if mode == "stt" then assert(#records == 0 and b.player.note == "test")
            else assert(#records == 1 and records[1].source == first.seq and records[1].response.user_text == "test") end
        elseif mode == "tts" then
            assert(first.response.say and first.response.after == "p1" and not first.response.user_text)
        else
            assert(first.response.user_text and not first.response.say and first.response.output_modalities[1] == "text")
            b:send(b.ready, { { seq = 1, request = first.seq, type = "done", status = "incomplete",
                admitted = true, text = "Pack a" } }, first.seq)
            assert(b.player.note == "Reply incomplete")
        end
        b:keys(false, true)
        assert(b:app().cut == (mode == "all" and 2 or 1))

        b = example(mode, full)
        b.down = true
        b:start()
        gestures(b, hold)
    end
end

local function voiceStatus()
    local b = example("stt")
    b:start()
    b.ready.voice = false
    b:send(b.ready)
    assert(b.player.note == "Voice input unavailable")
    b:keys(false, true)
    assert(b.player.note == "Voice input unavailable")
    b:keys(false)
    b.ready.voice = true
    b:send(b.ready)
    assert(b.player.note == "Preparing voice input")
    b:arm()
    b:keys(true)
    b:send(b.ready, { { seq = 1, request = 1, type = "capture_limit" } }, 1)
    assert(b.player.note == "Recording ended at 30 seconds" and #b:app().records == 0)
    local previous = b.player
    b.player = nil
    b:tick()
    assert(b:app().state.paused and not b:app().state.key and b:app().cut == 0)
    b:keys(true, true)
    assert(b:app().cut == 1)
    for _ = 1, 45 do b:send(b.ready) end
    b.player = previous
    b:keys(false)
    assert(b:app().load == b.load and not b:app().state.paused)
end

local function nextAction()
    local b = example("tts")
    b:start({ ready = false, status = "awaiting_approval" })
    assert(b.player.note:find("menu bar or tray", 1, true))
    local notes = 0
    function b.player:setHaloNote(text) self.note, notes = text, notes + 1 end
    for _ = 1, 100 do b:send({ ready = false, status = "awaiting_approval" }) end
    assert(notes == 2 and b.player.note:find("menu bar or tray", 1, true))
    b.paused = true
    b:send({ ready = false, status = "waiting" })
    assert(b.player.note:find("Resume the game", 1, true))
    b:send({ ready = false, status = "paused" })
    assert(b.player.note:find("Paused in BouBou", 1, true))
    b.paused = false
    b:send({ ready = false, status = "waiting" })
    assert(b.player.note == "Waiting to prepare AI files")
    b:send({ ready = false, status = "failed", code = "invalid_request", field = "config" })
    assert(b.player.note:find("update BouBou", 1, true) and b.player.note:find("invalid_request", 1, true))
end

local function retry()
    for _, mode in ipairs({ "tts", "stt" }) do
        for _, status in ipairs({ "lost", "failed", "missing_files" }) do
            local b = example(mode)
            b.down = true
            b:start({ ready = false, status = status == "lost" and "loading" or status })
            if status == "lost" then b:tick(5000) end
            local old, load = b.link, b.load
            assert(old.state.status == status and b.player.note:find("Action to retry", 1, true))
            -- Neither a held key nor a press during pause or Stop is deliberate.
            b:tick()
            b:keys(false)
            b.paused = true
            b:keys(true)
            b.paused = false
            b:tick()
            b:keys(false)
            b:keys(true, true)
            b:keys(true)
            assert(b.link == old and b:app().load == load)
            b:keys(false)
            b:keys(true)
            assert(b.link ~= old and b:app().load ~= load and b:app().config)
            assert(b.player.note:find("Connecting", 1, true))
            -- The retry press cannot also start an action.
            b:start()
            if mode == "stt" then b:arm() end
            b:tick()
            assert(#b:app().records == 0)
            b:keys(false)
            b:keys(true)
            assert(#b:app().records == 1)
        end
    end
end

local function endedPlayer()
    for _, how in ipairs({ "death", "event", "exit", "change" }) do
        local b = example("all")
        b:start()
        b:arm()
        b:keys(true)
        local old, load = b.link, b.load
        if how == "death" then b.player.dead = true
        elseif how == "event" then b.death(b.player) b.player = nil
        elseif how == "exit" then b.exit() b.player = nil
        else b.player = player() end
        -- The transcript for the old player is already waiting.
        b.ready.source = 1
        b:send(b.ready, { { seq = 1, request = 1, type = "transcript", text = "old", position = "p1" } }, 1)
        assert(old.state.status == "left")
        if how ~= "change" then
            assert(b:app().load == load and b:app().state.leave)
            local writes, reads = b.writes, b.reads
            for _ = 1, 20 do b:tick() end
            assert(b.writes == writes and b.reads == reads)
            b.player = player()
            b:tick()
        end
        assert(b.link ~= old and b:app().load ~= load and b:app().config and #b:app().records == 0)
        assert(b.player.note:find("Connecting", 1, true))
    end
end

local function recipients()
    -- An app error must not leave a used key edge behind.
    local interrupted = example("tts")
    interrupted:start()
    interrupted:keys(true)
    interrupted:keys(false)
    function interrupted.link.onPlayback() error("app failed") end
    interrupted.stop, interrupted.down = true, true
    assert(not pcall(interrupted.send, interrupted, interrupted.ready, {
        { seq = 1, request = 1, type = "playback" }
    }, 1))
    interrupted:keys(true)
    assert(#interrupted:app().records == 0)
    interrupted:keys(false)
    interrupted:keys(true)
    assert(#interrupted:app().records == 1)

    for _, privateFirst in ipairs({ false, true }) do
        local b = example("llm")
        b:start()
        b:keys(true)
        b.ready.foreground = 1
        local link, private = b.link, { player = b.player }
        assert(link.reply({ conversation = "none", input = { { type = "message", role = "user",
            content = { { type = "input_text", text = "Check" } } } } }, private))
        local display, publicCount, privateCount = link.onDone, 0, 0
        function link.onDone(request, result)
            if request.state == private then
                assert(result.text == "private")
                privateCount = privateCount + 1
            else
                assert(result.text == "public")
                publicCount = publicCount + 1
            end
            display(request, result)
        end
        local events = {}
        for i = 1, 2 do
            local id = privateFirst and 3 - i or i
            events[i] = { seq = i, request = id, type = "done", status = "completed", admitted = true,
                text = id == 1 and "public" or "private" }
        end
        b:send(b.ready, events, 2)
        b:send(b.ready, events)
        assert(publicCount == 1 and privateCount == 1 and b.player.note == "public")
    end
end

local function setupLimit()
    local b = mailbox()
    local max = 9007199254740991
    for extra = 0, 1 do
        local config = { game = "projectzomboid", llm = "bb1." }
        local overhead = #json.encode({
            v = 3, load = "load-" .. (generation + 1), host = "", pub = max, through = max, cut = max,
            state = { paused = false }, records = json.array(), config = config
        }) + 1
        config.llm = config.llm .. string.rep("x", APP - overhead + extra)
        local link, writes = BouBou.open(config), b.writes
        local ok, err = pcall(link.tick, b.now)
        if extra == 0 then
            assert(ok and b:app().config.llm == config.llm)
        else
            assert(not ok and tostring(err):find("configuration too large", 1, true) and b.writes == writes)
            assert(not pcall(link.tick, b.now + 1) and b.writes == writes)
        end
    end
end

callbacks(codec())
timing()
staleGrant()
held()
invalidButton()
shortInterval()
foreground()
announcement()
inheritedOptions()
batchedPositions()
playbackPositions()
committedBeforeStop()
stalePress()
paused()
stopDuringCallback()
recovery()
setup()
leaving()
documentedSetup()
setupLimit()
nesting()
unpublishedInput()
pressure()
examples(false)
examples(true)
voiceStatus()
nextAction()
retry()
endedPlayer()
recipients()
print("Game Link Lua tests passed")
