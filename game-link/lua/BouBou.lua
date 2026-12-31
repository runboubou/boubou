-- BouBou Game Link v3. Copy this file with the repository's MIT license.
local json = { null = {} }
local array = {}
function json.array()
    return setmetatable({}, array)
end

-- PZ's Kahlua indexes UTF-16 code units. Stock Lua indexes UTF-8 bytes.
local wide = pcall(string.char, 256)
local floor, byte, char, format = math.floor, string.byte, string.char, string.format
local function surrogate(n)
    n = n - 65536
    return 55296 + floor(n / 1024), 56320 + n % 1024
end

local function quote(s)
    local out, start, i = {}, 1, 1
    -- Skip long ASCII prefixes in bounded blocks. A full 4 MiB pattern
    -- search exhausts Kahlua's match pool.
    while i + 4095 <= #s do
        local block = s:sub(i, i + 4095)
        if block:find('"', 1, true) or block:find("\\", 1, true) or block:find("[^ -~]") then break end
        i = i + 4096
    end
    while i <= #s do
        local n = byte(s, i)
        if n >= 32 and n < 127 and n ~= 34 and n ~= 92 then
            i = i + 1
        else
            if start < i then out[#out + 1] = s:sub(start, i - 1) end
            i = i + 1
            if n == 34 or n == 92 then
                out[#out + 1] = "\\" .. char(n)
            else
                if wide then
                    if n >= 55296 and n <= 57343 then
                        local low = byte(s, i)
                        assert(n < 56320 and low and low >= 56320 and low <= 57343, "invalid UTF-16")
                        n = 65536 + (n - 55296) * 1024 + low - 56320
                        i = i + 1
                    end
                elseif n >= 128 then
                    assert(n >= 194 and n <= 244, "invalid UTF-8")
                    local count = n < 224 and 1 or n < 240 and 2 or 3
                    n = n % (2 ^ (6 - count))
                    for _ = 1, count do
                        local b = byte(s, i)
                        assert(b and b >= 128 and b < 192, "invalid UTF-8")
                        n, i = n * 64 + b - 128, i + 1
                    end
                    assert((count < 2 or n >= 2048) and (count < 3 or n >= 65536)
                        and n <= 1114111 and (n < 55296 or n > 57343), "invalid UTF-8")
                end
                if n < 65536 then
                    out[#out + 1] = format("\\u%04x", n)
                else
                    out[#out + 1] = format("\\u%04x\\u%04x", surrogate(n))
                end
            end
            start = i
        end
    end
    out[#out + 1] = s:sub(start)
    return '"' .. table.concat(out) .. '"'
end

local MAX = 9007199254740991
-- Plain Lua 5.1 may have a 32-bit %d. Kahlua's %.0f rounds MAX up.
local function integer(n)
    if n == 0 then return "0" end
    return format(wide and "%d" or "%.0f", n)
end

local function encode(value, depth)
    if value == json.null then return "null" end
    local t = type(value)
    if t == "boolean" then return tostring(value) end
    if t == "string" then return quote(value) end
    if t == "number" then
        assert(math.abs(value) < math.huge, "non-finite number")
        if value == floor(value) and math.abs(value) <= MAX then return integer(value) end
        return wide and tostring(value) or format("%.17g", value):gsub(",", ".")
    end
    assert(t == "table" and depth < 127, "invalid JSON value")
    local list = value[1] ~= nil or getmetatable(value) == array
    local parts, count = {}, 0
    for k, v in pairs(value) do
        count = count + 1
        if list then
            assert(type(k) == "number" and k >= 1 and k <= #value and k == floor(k), "invalid array")
            parts[k] = encode(v, depth + 1)
        else
            assert(type(k) == "string", "invalid object key")
            parts[count] = quote(k) .. ":" .. encode(v, depth + 1)
        end
    end
    if list then
        assert(count == #value, "sparse array")
        return "[" .. table.concat(parts, ",") .. "]"
    end
    return "{" .. table.concat(parts, ",") .. "}"
end

function json.encode(value)
    return encode(value, 0)
end

-- These fields are always lists. Let an app build one by appending to {}.
local function list(value)
    if type(value) ~= "table" or value == json.null then return value end
    for _ in pairs(value) do return value end
    return json.array()
end

local function unicode(n)
    if wide then
        if n >= 65536 then return char(surrogate(n)) end
        return char(n)
    end
    if n < 128 then return char(n) end
    if n < 2048 then return char(192 + floor(n / 64), 128 + n % 64) end
    local b, c = 128 + floor(n / 64) % 64, 128 + n % 64
    if n < 65536 then return char(224 + floor(n / 4096), b, c) end
    return char(240 + floor(n / 262144), 128 + floor(n / 4096) % 64, b, c)
end

local escapes = { ['"'] = '"', ["\\"] = "\\", ["/"] = "/", b = "\b", f = "\f", n = "\n", r = "\r", t = "\t" }
local function valid(ok)
    if not ok then error("invalid JSON") end
end

function json.decode(s)
    local i = 1
    local function peek()
        local _, j = s:find("^[ \t\n\r]*", i)
        i = j + 1
        return s:sub(i, i)
    end
    local function hex()
        local digits = s:sub(i, i + 3)
        valid(digits:find("^%x%x%x%x$"))
        i = i + 4
        return tonumber(digits, 16)
    end
    local function str()
        local pieces = {}
        i = i + 1
        while true do
            local j = byte(s, i) == 92 and i or s:find('[%z\1-\31"\\]', i)
            valid(j)
            if j > i then pieces[#pieces + 1] = s:sub(i, j - 1) end
            i = j + 1
            if byte(s, j) == 34 then return table.concat(pieces) end
            valid(byte(s, j) == 92)
            local c = s:sub(i, i)
            i = i + 1
            if c == "u" then
                local n = hex()
                if n >= 55296 and n <= 57343 then
                    valid(n < 56320 and s:sub(i, i + 1) == "\\u")
                    i = i + 2
                    local low = hex()
                    valid(low >= 56320 and low <= 57343)
                    n = 65536 + (n - 55296) * 1024 + low - 56320
                end
                pieces[#pieces + 1] = unicode(n)
            else
                valid(escapes[c])
                pieces[#pieces + 1] = escapes[c]
            end
        end
    end
    local function digits(pattern)
        local _, j = s:find(pattern, i)
        valid(j)
        i = j + 1
    end
    local function parse(depth)
        local c = peek()
        if c == '"' then return str() end
        if c == "{" or c == "[" then
            -- Tool arguments wrap each independently parsed parameter in an object.
            valid(depth < 128)
            local list = c == "["
            local value = list and json.array() or {}
            local close = list and "]" or "}"
            i = i + 1
            if peek() ~= close then
                while true do
                    local key = #value + 1
                    if not list then
                        valid(peek() == '"')
                        key = str()
                        valid(value[key] == nil and peek() == ":")
                        i = i + 1
                    end
                    value[key] = parse(depth + 1)
                    c = peek()
                    if c == close then break end
                    valid(c == ",")
                    i = i + 1
                end
            end
            i = i + 1
            return value
        end
        if s:sub(i, i + 3) == "null" then i = i + 4 return json.null end
        if s:sub(i, i + 3) == "true" then i = i + 4 return true end
        if s:sub(i, i + 4) == "false" then i = i + 5 return false end
        local start = i
        if c == "-" then i = i + 1 end
        if byte(s, i) == 48 then i = i + 1 else digits("^[1-9]%d*") end
        if byte(s, i) == 46 then digits("^%.%d+") end
        if byte(s, i) == 101 or byte(s, i) == 69 then digits("^[eE][+-]?%d+") end
        local n = tonumber(s:sub(start, i - 1))
        valid(n and math.abs(n) < math.huge)
        return n
    end
    local value = parse(0)
    valid(peek() == "")
    return value
end

local BouBou = { json = json }
local APP, HOST = 4194304, 131072
local FAST, IDLE = 16, 100
local HEARTBEAT, STALE, LOST, STALLED = 1000, 2000, 5000, 10000

-- The game writes in place. The host replaces a complete file atomically.
local function files(folder)
    local storage
    if not folder then storage = assert(getModStorage(), "mod storage unavailable") end

    local function line(file)
        if storage then
            -- BufferedReader.readLine strips the terminator, even at early EOF.
            -- Bound the read and verify the LF on the same open file.
            -- Stay within BufferedReader's normal buffer for common snapshots.
            file:mark(8192)
            local size = file:skip(8191)
            if size == 8191 then
                file:reset()
                file:mark(HOST + 1)
                size = file:skip(HOST + 1)
            end
            if size == 0 or size > HOST then return end
            file:reset()
            file:skip(size - 1)
            if file:read() ~= 10 then return end
            file:reset()
            local text = file:readLine()
            if text and #text + 1 == size then return text end
        else
            local text = file:read(HOST + 1)
            if text and text:sub(-1) == "\n" then return text:sub(1, -2) end
        end
    end

    local function read()
        local file
        if storage then file = storage:reader("to_game.json")
        else file = io.open(folder .. "/to_game.json", "rb") end
        if not file then return end
        local ok, text = pcall(line, file)
        file:close()
        if ok and text and #text < HOST then return text end
    end

    local function writer()
        if storage then return storage:writer("to_boubou.txt") end
        return io.open(folder .. "/to_boubou.txt", "wb")
    end
    return read, writer
end

local serial = 0
local function fresh(now)
    if getRandomUUID then return getRandomUUID() end
    serial = serial + 1
    return format("%.0f-%.0f-%.0f", now, floor(os.clock() * 1000000), serial)
end

local function counter(n)
    return type(n) == "number" and n >= 0 and n <= MAX and n == floor(n)
end

local function validButton(button)
    if type(button) ~= "table" then return false end
    local key, mouse = button.key, button.mouse
    if mouse ~= nil then return key == nil and counter(mouse) and mouse >= 1 and mouse <= 5 end
    return counter(key) and key >= 1 and key <= 255 and key ~= 128
end

local function header(load, pub, host, through, cut)
    return format('{"v":3,"load":"%s","pub":%s,"host":"%s","through":%s,"cut":%s,"state":',
        load, integer(pub), host, integer(through), integer(cut))
end

local function sequence(seq)
    return '{"seq":' .. integer(seq) .. ','
end

-- Leave room for every counter to grow, input revocation and a targeted cancel.
local longest = string.rep("x", 64)
local control = #sequence(MAX) + #format('"type":"cancel","request":%s}', integer(MAX)) + 1
local function room(load, host, voice)
    local state = { paused = false }
    if voice then state.input, state.key, state.grant = MAX, { mouse = 5 }, longest end
    return APP - #header(load, MAX, host, MAX, MAX) - #json.encode(state) - #',"records":[]}\n'
end

local function check(frame, last, sent)
    valid(counter(frame.through) and frame.through <= sent and counter(frame.cut))
    valid(type(frame.state) == "table" and type(frame.state.ready) == "boolean")
    local grant, caption = frame.state.grant, frame.state.caption
    if grant then valid(type(grant) == "string" and #grant <= 64 and grant:find("^[%w_-]+$")) end
    if frame.state.mic then valid(counter(frame.state.mic.request)) end
    if frame.state.source then valid(counter(frame.state.source) and frame.state.source <= sent) end
    if caption then valid(counter(caption.request) and type(caption.text) == "string") end
    valid(getmetatable(frame.records) == array)
    for _, event in ipairs(frame.records) do
        valid(counter(event.seq) and event.seq > 0 and event.seq <= last + 1)
        valid(counter(event.request) and event.request > 0 and event.request <= sent)
        local kind = event.type
        valid(kind == "input" or kind == "done" or kind == "recorded"
            or kind == "transcript" or kind == "playback" or kind == "capture_limit")
        if kind == "transcript" then
            valid(type(event.text) == "string" and (event.language == nil or type(event.language) == "string"))
        end
        if kind == "done" and event.calls then
            valid(getmetatable(event.calls) == array)
            local ids = {}
            for _, call in ipairs(event.calls) do
                valid(type(call.call_id) == "string" and not ids[call.call_id]
                    and type(call.name) == "string" and type(call.arguments) == "string")
                ids[call.call_id] = true
            end
        end
        if event.seq > last then last = event.seq end
    end
end

-- pairs skips defaults supplied by __index. Resolve the public options once
-- so the client and host see the same guards, isolation and output settings.
local function resolve(t, fields)
    if getmetatable(t) == nil then return t end
    local copy = {}
    for k, v in pairs(t) do copy[k] = v end
    for _, k in ipairs(fields) do copy[k] = t[k] end
    return copy
end

local openFields = {
    "game", "llm", "tts", "stt", "llm_backend", "tts_backend", "stt_backend", "voice",
    "language", "interrupt_response", "instructions", "stop_note", "context_budget",
    "max_output_tokens", "temperature", "top_p", "reply_language", "truncation", "output_modalities",
    "prepare_only"
}
-- File setup may share an app's settings table. Send only what selects files.
local setupFields = {
    "game", "prepare_only", "stt", "llm", "tts", "stt_backend", "llm_backend", "tts_backend",
    "voice", "context_budget", "max_output_tokens"
}
local settled = { files_ready = true, failed = true, missing_files = true }
local requestFields = {
    "source", "background", "timeout_ms", "after", "conversation", "user_text", "item", "input",
    "context", "say", "metadata", "tools", "tool_choice", "instructions", "max_output_tokens",
    "temperature", "top_p", "reply_language", "output_modalities", "audio"
}

-- Match Pending::new and Item::may_be_user_input even for a refused write.
-- An ambiguous message can be a question. A tool result cannot.
local function isQuestion(command)
    if command.type == "reply" then return command.response.user_text ~= nil end
    if command.type ~= "record" then return false end
    if command.user_text ~= nil and command.user_text ~= json.null then return true end
    local item = command.item
    if type(item) ~= "table" then return true end
    local kind, role = rawget(item, "type"), rawget(item, "role")
    return kind ~= "function_exchange" and kind ~= "function_call" and kind ~= "function_call_output"
        and role ~= "assistant" and role ~= "system"
end

function BouBou.open(config, folder)
    local read, writer = files(folder)
    config = resolve(config, openFields)
    local prepare = config.prepare_only == true
    if prepare then
        local selection = {}
        for _, k in ipairs(setupFields) do selection[k] = config[k] end
        config = selection
    end
    local queueReplies = config.interrupt_response == false
    local setup, voice = ',"config":' .. encode(config, 1), config.stt ~= nil and not prepare
    local link = { state = { ready = false, status = "setup" } }
    local now, s, closed
    local function reopen(reason)
        local lost = s and s.host ~= "" and s.active
        if lost and not link.state.ready then
            -- The host may have asked already. Only a deliberate open can ask again.
            closed, s.inbox = true, nil
            if not settled[link.state.status] then
                link.state = { ready = false, status = "lost", code = reason }
            end
            return
        end
        local load = fresh(now)
        assert(#setup <= room(load, "", voice), "configuration too large")
        s = {
            load = load, host = "", pub = 0, peer = 0, sent = 0, ack = 0, through = 0, cut = 0,
            active = {}, out = {}, bytes = 0, queue = {}, queued = 0, foreground = 0,
            heard = now, poll = now, beat = now, dirty = true, input = 0, paused = s and s.paused or false
        }
        link.state = { ready = false, status = "setup" }
        if lost and link.onLost then link.onLost(reason, lost) end
    end

    local function publish()
        if closed or not s.dirty and now < s.beat then return end
        local state = { paused = s.paused, key = s.key, grant = s.grant }
        if voice then state.input = s.input end
        local body = header(s.load, s.pub + 1, s.host, s.through, s.cut) .. json.encode(state)
        -- Retry a failed write at idle cadence. New input or Stop still writes immediately.
        s.dirty, s.beat = false, now + IDLE
        local opened, file = pcall(writer)
        if not opened or not file then return end
        local items = {}
        for seq = s.ack + 1, s.sent do items[#items + 1] = s.out[seq] end
        while #s.queue > 0 do
            local job = s.queue[1]
            local seq = s.sent + 1
            local prefix = sequence(seq)
            local size = #prefix + #job.tail + (#items > 0 and 1 or 0)
            local reserve = job.handle.kind == "cancel" and 0 or control
            if s.bytes + size + reserve > s.room then break end
            local text = prefix .. job.tail
            table.remove(s.queue, 1)
            s.queued = s.queued - job.size
            s.sent, s.bytes, s.out[seq] = seq, s.bytes + size, text
            job.handle.id, s.active[seq] = seq, job.handle
            if s.lostInput and s.question == job.handle then s.lostInput[seq] = true end
            items[#items + 1] = text
            if seq == s.ack + 1 then s.waiting, s.poll = now, now end
        end
        body = body .. ',"records":[' .. table.concat(items, ",") .. "]"
        if s.host == "" then body = body .. setup end
        body = body .. "}\n"
        assert(#body <= APP)
        s.pub = s.pub + 1
        local ok, written = pcall(file.write, file, body)
        local closed, flushed = pcall(file.close, file)
        if ok and closed and (not folder or (written and flushed)) then s.beat = now + HEARTBEAT end
    end

    local function dialoguePosition()
        -- A late playback report may have no link to the current question.
        if s and s.inPlayback then return s.callbackPosition end
        return (s and s.callbackPosition) or link.state.position
    end

    local function submit(command, source, memo)
        if not link.state.ready then return nil, "not_ready" end
        if source ~= nil then
            if source ~= s.source then return nil, "stale_source" end
            command.source = source.id
        end
        local kind = command.type
        -- The host parses the whole frame, including the records array.
        local ok, encoded = pcall(encode, command, 2)
        if not ok then return nil, "invalid_value" end
        local tail = encoded:sub(2)
        local size = #sequence(MAX) + #tail
        if size + control > s.room then return nil, "too_large" end
        if kind ~= "cancel" and s.queued + size > s.room then return nil, "full" end
        local body = command.response or command
        local after = body.after
        local request = {
            kind = kind, load = s.load, host = s.host, state = memo, source = source,
            background = command.background, grant = command.grant,
            position = after or (source and source.position) or dialoguePosition()
        }
        local job = { handle = request, tail = tail, size = size }
        -- The host cannot guard against falling back to older input if a
        -- question is cancelled before publication. Keep its place locally.
        job.user = isQuestion(command)
        if job.user then
            -- A press can only supersede typed words published before it.
            local previous = s.question
            if not source then
                s.question, s.lostInput = request, nil
            elseif s.lostInput or not previous or previous.source or (previous.id and source.id > previous.id) then
                s.question = request
            end
        elseif kind == "reply" and after == nil and body.say == nil and body.input == nil then
            if s.lostInput then return nil, "invalid_conversation_item" end
            if s.question and not s.question.id then job.target = s.question end
        end
        table.insert(s.queue, kind == "cancel" and 1 or #s.queue + 1, job)
        s.queued, s.dirty = s.queued + size, true
        if source then s.source = nil end
        publish()
        return request
    end

    local function reply(t, memo, text)
        if type(t) ~= "table" then return nil, "invalid_request" end
        local opts = resolve(t, requestFields)
        local response = {}
        for k, v in pairs(opts) do
            if k == "tools" or k == "context" then v = list(v) end
            if k ~= "source" and k ~= "background" and k ~= "timeout_ms" then response[k] = v end
        end
        if text then
            response.say = text
            if response.after == nil and response.conversation ~= "none" then
                if opts.source ~= nil then
                    if not s or opts.source ~= s.source then return nil, "stale_source" end
                    response.after = opts.source.position
                else
                    response.after = dialoguePosition()
                end
                if not response.after then return nil, "no_position" end
            end
        end
        return submit({
            type = "reply", response = response,
            background = opts.background, timeout_ms = opts.timeout_ms
        }, opts.source, memo)
    end

    function link.reply(opts, memo)
        return reply(opts, memo)
    end

    function link.say(text, opts, memo)
        if type(text) ~= "string" then return nil, "invalid_request" end
        if opts == nil then opts = {} end
        return reply(opts, memo, text)
    end

    function link.record(options, memo)
        if type(options) ~= "table" then return nil, "invalid_request" end
        options = resolve(options, requestFields)
        local command = { item = options.item, user_text = options.user_text, after = options.after }
        for k in pairs(options) do
            if k ~= "source" and command[k] == nil then return nil, "invalid_request" end
        end
        command.type = "record"
        return submit(command, options.source, memo)
    end

    function link.report(details)
        details = details or {}
        if type(details) ~= "table" then return nil, "invalid_request" end
        return submit({ type = "report", note = details.note, requests = list(details.requests),
            mods = list(details.mods), log = details.log })
    end

    function link.current(request)
        if closed or not request or not s or request.load ~= s.load or request.host ~= s.host or request.cancelled then
            return false
        end
        if request.expires and request ~= s.source then return false end
        if request.source and request.source.id <= s.cut then return false end
        if request.kind ~= "press" and request.kind ~= "reply" then return true end
        return not request.id or (request.id > s.cut and (request.id >= s.foreground
            or request.background == true or (queueReplies and request.kind == "reply")))
    end

    -- The local clock can run ahead of the host's source lifetime.
    local function sameSource(source)
        return source.id == link.state.source and source.grant == s.grant
    end

    local function drop(index)
        local job = table.remove(s.queue, index)
        if s.question == job.handle then
            s.question = nil
            if not job.handle.source or sameSource(job.handle.source) then
                s.lostInput = {} -- pending replacements by sequence
                -- Cancelling typed words can leave a returned press eligible.
                for i = #s.queue, index, -1 do
                    if s.queue[i].user then s.question = s.queue[i].handle break end
                end
            end
        end
        job.handle.cancelled = true
        s.queued = s.queued - job.size
    end

    function link.cancel(request)
        if not s or type(request) ~= "table" or request.cancelled
            or (request.kind ~= "press" and request.kind ~= "reply") then
            return nil, "not_pending"
        end
        for i, job in ipairs(s.queue) do
            if job.handle == request then
                for j = #s.queue, i + 1, -1 do
                    if s.queue[j].target == request then drop(j) end
                end
                drop(i)
                return true
            end
        end
        if not request.id or s.active[request.id] ~= request then return nil, "not_pending" end
        local cancel, err = submit({ type = "cancel", request = request.id })
        if cancel then
            request.cancelled = true
            if link.state.caption and link.state.caption.request == request.id then link.state.caption = nil end
        end
        return cancel, err
    end

    function link.stop()
        if not s then return end
        for i = #s.queue, 1, -1 do
            local r = s.queue[i].handle
            if r.kind == "reply" or r.kind == "press" or r.source then drop(i) end
        end
        s.source, s.up, s.edge = nil, nil, nil
        link.state.caption, link.state.mic = nil, nil
        s.cut, s.dirty = s.sent, true
        publish()
    end

    -- End this instance. The host treats unacknowledged work as lost.
    function link.leave()
        if closed then return end
        closed, link.state = true, { ready = false, status = "left" }
        if not s then return end
        s.inbox = nil
        if s.host == "" then return end
        local opened, file = pcall(writer)
        if not opened or not file then return end
        pcall(file.write, file, header(s.load, s.pub + 1, s.host, s.through, s.cut)
            .. '{"paused":true,"leave":true},"records":[]}\n')
        pcall(file.close, file)
    end

    local function deliver(event)
        if event.type == "playback" then
            if link.onPlayback then link.onPlayback(event) end
            return
        end
        local request = s.active[event.request]
        if not request then return end
        -- A press can expire on the way to the host. Only a committed
        -- replacement clears a local loss, never a late receipt for older input.
        if s.lostInput and s.lostInput[event.request] then
            s.lostInput[event.request] = nil
            -- A committed record can have only a compact result_too_large receipt.
            if event.type == "input" or event.type == "recorded"
                or (request.kind == "record" and event.admitted) then
                s.lostInput = nil
            end
        end
        if event.type == "input" then
            if link.onInput then link.onInput(request, event) end
            return
        elseif event.type == "capture_limit" then
            if request.kind == "press" and link.current(request) and link.onCaptureLimit then
                link.onCaptureLimit(request)
            end
            return
        end
        -- Retire the entire proposal before app code can act, stop or throw.
        s.active[event.request] = nil
        if s.question == request then s.question = nil end
        if event.type == "recorded" and request.kind == "record" then
            if link.onRecorded then link.onRecorded(request, event) end
        elseif not link.current(request) then
            return
        elseif event.type == "transcript" and request.kind == "press" then
            request.position, request.expires = event.position, now + LOST
            if request.grant == s.grant and request.id == link.state.source then s.source = request end
            if link.onTranscript then link.onTranscript(request, event.text, event.language) end
        elseif event.type == "done" then
            local source = request.source
            if event.status == "refused" and source and sameSource(source) and now < source.expires then
                s.source = source
            end
            event.completed = event.status == "completed" and event.admitted == true
            local speechFailed = event.status == "failed" and event.field == "tts" and event.admitted == true
            if not event.completed and not speechFailed then event.calls = nil end
            if link.onDone then link.onDone(request, event) end
        end
    end

    local function receive(line)
        local load, pub, host = line:sub(1, 256):match(
            '^{"v":3,"load":"([%w_-]+)","pub":([1-9]%d*),"host":"([%w_-]+)",')
        if load ~= s.load or #host > 64 then return end
        pub = tonumber(pub)
        if not counter(pub) or (host == s.host and pub <= s.peer) then return end
        if line:find("[^ -~]") then return end
        local ok, frame = pcall(json.decode, line)
        if not ok or not pcall(check, frame, s.through, s.sent) then return end
        local state = frame.state
        if prepare and state.ready then return end
        if state.status == "reset" or (s.host ~= "" and s.host ~= host) then
            reopen("host_changed")
            return
        end
        if frame.through < s.ack or frame.cut > s.cut then return end
        -- Only a matched hold or a validated new question supersedes another turn.
        local foreground = state.foreground or 0
        if not counter(foreground) or foreground < s.foreground or foreground > s.sent then return end
        if s.host == "" then
            if state.ready or #frame.records > 0 then return end
            s.host, s.room, s.dirty = host, room(s.load, host, voice), true
        end
        s.peer, s.heard, s.foreground, s.stale = pub, now, foreground, false
        if s.source and s.source.id ~= state.source then s.source = nil end
        while s.ack < frame.through do
            s.ack = s.ack + 1
            s.bytes = s.bytes - #s.out[s.ack] - (s.ack < s.sent and 1 or 0)
            s.out[s.ack] = nil
            s.waiting, s.dirty = now, true
        end
        link.state = state
        local grant = state.ready and s.key and state.input == s.input and state.grant or nil
        if grant ~= s.grant then
            s.source = nil
            s.grant, s.armed, s.up, s.edge, s.dirty = grant, false, nil, nil, true
        else
            s.armed = grant ~= nil and state.armed == true
        end
        state.grant, state.armed = grant, s.armed
        if state.mic and (not grant or not link.current(s.active[state.mic.request])) then state.mic = nil end
        if state.caption and not link.current(s.active[state.caption.request]) then state.caption = nil end
        s.inbox, s.index = frame.records, 1
    end

    local function drain()
        while s.inbox and s.index <= #s.inbox do
            local event = s.inbox[s.index]
            s.index = s.index + 1
            if event.seq > s.through then
                s.through, s.dirty = event.seq, true
                local request = s.active[event.request]
                s.callbackPosition = event.position or (request and request.position)
                s.inPlayback = event.type == "playback"
                local ok, err = pcall(deliver, event)
                s.callbackPosition, s.inPlayback = nil, nil
                if not ok then error(err) end
            end
        end
        s.inbox = nil
    end

    -- Call once per frame, including while paused. Omit key when ineligible.
    function link.tick(ms, paused, key, down, remember)
        if closed then return end
        local gap = now and ms - now or 0
        now = ms
        if not s or gap < 0 or now - s.heard >= LOST then
            reopen("disconnected")
        elseif s.ack < s.sent and now - s.waiting >= STALLED then
            reopen("delivery_stalled")
        end
        if closed then return end
        if s.source and now >= s.source.expires then s.source = nil end
        local request, err
        paused = paused == true
        if paused or not voice then key = nil
        elseif key ~= nil and not validButton(key) then key, err = nil, "invalid_key" end
        local stale = now - s.heard >= STALE
        if s.paused ~= paused or gap >= STALE or stale ~= s.stale or
            (s.key and s.key.key) ~= (key and key.key) or (s.key and s.key.mouse) ~= (key and key.mouse) then
            link.state.armed, link.state.grant, link.state.mic = false, nil, nil
            s.input, s.up, s.edge, s.grant, s.armed = s.input + 1, nil, nil, nil, false
            s.source, s.dirty, s.poll = nil, true, now
            s.paused, s.stale = paused, stale
            s.key = key and { key = key.key, mouse = key.mouse }
        end
        drain()
        if not closed and now >= s.poll then
            local wasReady = link.state.ready
            local ok, line = pcall(read)
            if ok and line then receive(line) end
            drain()
            local fast = s.dirty or s.ack < s.sent or (s.key and link.state.ready and not wasReady)
            if not link.state.caption then
                for _ in pairs(s.active) do fast = true break end
            end
            s.poll = now + (fast and FAST or IDLE)
        end
        if closed then return end
        if not s.armed or stale then s.up, s.edge = nil, nil
        elseif not down then
            -- In PZ the game key state crosses the renderer and game updates.
            -- Keep the last observed up before those two cache swaps.
            if not folder then
                if not s.up then s.priorUp, s.lastUp = nil, nil end
                s.up, s.priorUp, s.lastUp = s.priorUp or s.up or now, s.lastUp, now
            else
                s.up = now
            end
            s.edge = nil
        elseif s.up then
            -- Two frames can share a millisecond. Keep the original target until
            -- a still-held key yields a nonempty interval for native matching.
            if not s.edge then s.edge = { state = remember and remember() } end
            if s.up and s.up < now then
                request, err = submit({ type = "press", key = s.key, grant = s.grant,
                    up = s.up, at = now }, nil, s.edge.state)
                s.up, s.edge = nil, nil
            end
        end
        publish()
        return request, err
    end

    return link
end

return BouBou
