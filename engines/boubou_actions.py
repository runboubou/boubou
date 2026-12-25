"""Tool policy shared by the pinned Realtime adapters. The app executes every effect."""

import asyncio
import json
import math
import re
import threading
import weakref
from contextlib import suppress
from decimal import Decimal
from fractions import Fraction
from itertools import accumulate
from types import SimpleNamespace
from urllib.parse import unquote


def value(item):
    return item.model_dump(exclude_none=True) if hasattr(item, "model_dump") else item


def effective(session, changes):
    """An explicit [] clears tools. Omitting a field inherits only that field."""
    tools = changes.get("tools", session.tools or [])
    choice = value(changes.get("tool_choice", session.tool_choice or "auto"))
    if not isinstance(tools, list):
        raise ValueError("tools")
    names = set()
    functions = []
    for raw in tools:
        tool = value(raw)
        if not isinstance(tool, dict) or tool.get("type") != "function":
            raise ValueError("tools")
        name = tool.get("name")
        if not isinstance(name, str) or not re.fullmatch("[A-Za-z0-9_-]{1,64}", name) or name in names:
            raise ValueError("tools")
        names.add(name)
        functions.append(tool)
    if isinstance(choice, dict):
        if (set(choice) != {"type", "name"} or choice["type"] != "function"
                or not isinstance(choice["name"], str) or choice["name"] not in names):
            raise ValueError("tool_choice")
        return [t for t in functions if t["name"] == choice["name"]], "required"
    if choice not in ("none", "auto", "required") or (choice == "required" and not functions):
        raise ValueError("tool_choice")
    if choice == "none" or not functions:
        return [], "none"
    return functions, choice


def idle(state):
    cfg = state.runtime_config
    # The automatic detector never clears the transport's explicit commit flag.
    uncommitted = not cfg.create_response_enabled and (state.audio_buffer_has_data or state.audio_remainder)
    return not (state.in_response or state.response_pending or state.current_input_item_id
                or state.pending_input_terminals or uncommitted or cfg.chat.has_pending_tool_calls())


def handled(items):
    return {item.id: (None, None) for item in items if getattr(item, "role", None) == "user"}


# Session settings that are true or false. The runner confirms each with <name>_confirmed.
SESSION_FLAGS = "decision_turns", "exact_instructions", "app_reply_length"


def language_code(value):
    """The language code that an app sent, as in `en`. Case and surrounding spaces do not matter."""
    return value.strip().lower() if isinstance(value, str) else None


def negotiate(dispatch, load, *, link=False):
    """Check raw choices before either upstream parser can discard or reject a named choice."""
    gate = threading.Lock()

    def prepare():
        # A timed-out load or score can outlive its session. Share this
        # guard across connections until the native work actually stops.
        if not gate.acquire(blocking=False):
            raise RuntimeError("Decision model busy")
        try:
            return load(gate)
        finally:
            gate.release()

    async def route(unit, session_id, raw, transport, *, transport_kind="websocket"):
        kind = raw.get("type")
        field = {"session.update": "session", "response.create": "response"}.get(kind)
        settings = raw.get(field) if field else None
        if not isinstance(settings, dict) or (field == "session" and settings.get("type") == "transcription"):
            return await dispatch(unit, session_id, raw, transport, transport_kind=transport_kind)

        async def reject(param, message, code="invalid_value", **limits):
            event = unit.service.make_error(message, "invalid_request_error")
            event.error.code, event.error.param = code, field + "." + param
            for name, limit in limits.items():
                setattr(event.error, name, limit)
            if isinstance(raw.get("event_id"), str):
                event.error.event_id = raw["event_id"]
            await transport.send_events([event])

        state = unit.service._state(session_id)
        cfg = state.runtime_config
        try:
            tools, choice = effective(cfg.session, settings)
        except ValueError as exc:
            return await reject(str(exc), "Invalid tools or tool choice.")
        for confirmation in (*(flag + "_confirmed" for flag in SESSION_FLAGS), "decision_model_confirmed",
                             "context_budget_confirmed", "max_output_tokens_confirmed", "host_deadlines_confirmed",
                             "long_reply_confirmed", "reply_language_confirmed"):
            if confirmation in settings or confirmation in raw:
                return await reject(confirmation, "Confirmation is server-only.")
        budget = cap = None
        # A runner that cannot count requests leaves the budget and the reply limit of a Link session unconfirmed.
        context_limits = getattr(unit.service, "context_limits", None)
        if "context_budget" in settings:
            if not (link or context_limits):
                return await reject("context_budget", "Omit context_budget.", "unsupported_parameter")
            if field == "response":
                return await reject("context_budget", "Choose the context budget on the session.")
        asked = settings.get("max_output_tokens")
        if field == "session" and context_limits:
            if link and type(asked) is int and asked > 0:
                cap = asked
            if "context_budget" in settings or cap is not None:
                # The first read on Linux asks the model server.
                total, maximum, refusal = await asyncio.to_thread(choose_budget, context_limits, cfg, settings)
                if refusal:
                    param, message, least, most = refusal
                    return await reject(param, message, minimum=least, maximum=most)
                if "context_budget" in settings:
                    budget = {"total_tokens": total, "maximum_tokens": maximum}
        if link and field == "response" and type(asked) is int and context_limits:
            # Refuse it here. Later it would look like a turn that does not fit, which leaves the history.
            default, *_ = await asyncio.to_thread(context_limits, cfg, None)
            total = context_budget(cfg, default)
            if message := limit_error("response.max_output_tokens", asked, total):
                return await reject("max_output_tokens", message, minimum=1, maximum=total - 1)
        host_deadlines = link and field == "session" and getattr(unit.service, "host_deadlines", False)
        long_reply = link and field == "session" and getattr(unit.service, "long_reply", None)
        flags = {flag: settings[flag] for flag in (*SESSION_FLAGS, "reply_language") if flag in settings}
        if ("decision_model" not in settings and not flags and budget is None and cap is None
                and not host_deadlines and not long_reply):
            if field == "response" and isinstance(settings.get("tool_choice"), dict):
                raw = dict(raw, response=dict(settings, tools=tools, tool_choice=choice))
            return await dispatch(unit, session_id, raw, transport, transport_kind=transport_kind)

        for flag in SESSION_FLAGS:
            if flag in flags and (field != "session" or type(flags[flag]) is not bool):
                return await reject(flag, "Choose true or false on the session.")
        if "reply_language" in flags:
            if field != "session":
                return await reject("reply_language", "Choose the reply language on the session.")
            if flags["reply_language"] is not None:
                code, languages = language_code(flags["reply_language"]), unit.service.reply_languages
                if code not in languages:
                    return await reject("reply_language", (
                        f"Choose null or a language that the running voice speaks: {', '.join(languages)}."
                        if languages else "The languages of the running voice are not known. Omit reply_language."))
                flags["reply_language"] = code
                raw = dict(raw, session=dict(settings, reply_language=code))
        turns = settings.get("decision_turns", getattr(cfg.session, "decision_turns", False))
        strategy = settings.get("decision_model", getattr(cfg.session, "decision_model", "disabled"))
        if turns and strategy == "enabled":
            return await reject("decision_turns" if "decision_turns" in settings else "decision_model",
                                "Decision turns use native selection.")
        model = None
        if "decision_model" in settings:
            if field != "session" or strategy not in ("enabled", "disabled"):
                return await reject("decision_model", "Choose enabled or disabled on the session.")
            if (settings.get("tools", cfg.session.tools) or cfg.session.tools
                    or choice == "required" or not idle(state)):
                return await reject("decision_model", "Clear tools and finish outstanding work first.")
            if strategy == "enabled":
                try:
                    model = getattr(state, "_boubou_decider", None)
                    if model is None:
                        # Link must free the old socket within the host's 15-second reconnect window.
                        model = await asyncio.wait_for(asyncio.to_thread(prepare), timeout=10 if link else 30)
                    if model is None:
                        raise RuntimeError("No local model")
                except Exception:
                    return await reject("decision_model", "The local decision model is unavailable.",
                                        "decision_model_unavailable")
                if not idle(state) or unit.service._state(session_id) is not state:
                    return await reject("decision_model", "The session changed while preparing the model.")

        class Receipt:
            async def send_events(self, events):
                for event in events:
                    if event.type != "session.updated":
                        continue
                    # Legacy handlers echo unknown session fields. They cannot emit these outer receipts.
                    if host_deadlines:
                        event.host_deadlines_confirmed = True
                    if long_reply:
                        event.long_reply_confirmed = long_reply
                    if budget and getattr(event.session, "context_budget", None) == settings["context_budget"]:
                        event.context_budget_confirmed = budget
                    if cap is not None and getattr(event.session, "max_output_tokens", None) == cap:
                        event.max_output_tokens_confirmed = True
                    for flag, asked in flags.items():
                        if getattr(event.session, flag, None) == asked:
                            setattr(event, flag + "_confirmed", True)
                    if "decision_model" in settings and getattr(event.session, "decision_model", None) == strategy:
                        # Enabling after interruption must not revive an old request.
                        cfg._boubou_handled = handled(cfg.chat.copy().buffer)
                        # Pipeline workers retain their last input. Only the connection owns weights.
                        state._boubou_decider = model
                        cfg._boubou_decider = weakref.ref(model) if model is not None else None
                        event.decision_model_confirmed = True
                await transport.send_events(events)

        await dispatch(unit, session_id, raw, Receipt(), transport_kind=transport_kind)

    return route


def follow_connection(connected, event, info):
    """From httpcore's trace, report the socket of one model request, and None just before it closes."""
    if connected is None:
        return
    if event in ("connection.connect_unix_socket.complete", "connection.connect_tcp.complete"):
        connected(info["return_value"].get_extra_info("socket"))
    elif event == "http11.response_closed.started":
        connected(None)


def latest(config, context_mark, event_mark, turn_id, revision):
    """Snapshot the latest user item once. Events and tool outputs cannot become commands."""
    items = config.chat.copy().buffer
    seen = getattr(config, "_boubou_handled", {})
    # Deleting the latest item must never revive a superseded command.
    config._boubou_handled = handled(items)
    if not items or getattr(items[-1], "role", None) != "user":
        return None
    user = items[-1]
    if user.id in seen:
        config._boubou_handled[user.id] = seen[user.id]
        prior, version = seen[user.id]
        # A revised transcript replaces the same chat item before it is committed.
        if turn_id is None or turn_id != prior or revision is None or version is None or revision <= version:
            return None
    config._boubou_handled[user.id] = (turn_id, revision)

    def text(item):
        return " ".join(getattr(part, "text", None) or getattr(part, "transcript", None) or ""
                        for part in item.content).strip()

    words = text(user)
    if words.startswith((context_mark, event_mark)):
        return None
    history = []
    limit = 2
    state = None
    for item in reversed(items[:-1]):
        if item.type == "function_call_output":
            limit = len(history)  # A result settles the requests before it. App state may be older.
        role = getattr(item, "role", None)
        if role not in ("user", "assistant"):
            continue
        line = text(item)
        if line.startswith(context_mark):
            if state is None:
                state = line[len(context_mark):].strip()
                try:
                    state = json.loads(state)
                except ValueError:
                    pass  # Direct Realtime callers may send ordinary text as context.
        elif line and not line.startswith(event_mark) and len(history) < limit:
            history.append((role, line))
        if state is not None and len(history) == limit:
            break
    return words, history[::-1], state


def link_turn(config, context_mark, event_mark):
    """Assign every history item to its turn. Pick the current turn and those to keep the longest.

    A turn is the app state and the user's words, in either order, or one event, with the replies,
    calls and results that followed. Call this once for each request, when it is queued.
    Return each item's turn, the current turn and the turns with a result that may still wait for its reply."""
    items = config.chat.copy().buffer
    known = getattr(config, "_boubou_turns", {})
    # Input for this request follows everything an earlier request saw.
    start = next((i for i in range(len(items), 0, -1) if items[i - 1].id in known), 0)
    fresh = items[start:]
    users = [item for item in fresh if getattr(item, "role", None) == "user"]

    def kind(item):
        text = "".join(getattr(part, "text", None) or "" for part in item.content)
        return "state" if text.startswith(context_mark) else "event" if text.startswith(event_mark) else "words"

    turns = {}
    i = len(users) - 1
    while i > 0:  # Pair from the end, since an earlier turn can lack its words.
        if {kind(users[i - 1]), kind(users[i])} == {"state", "words"}:
            turns[users[i - 1].id] = turns[users[i].id] = users[i - 1].id
            i -= 1
        i -= 1
    turn, calls = items[0].id if items else None, {}
    for i, item in enumerate(items):
        if i == start:  # What the last reply added belongs to the turn it answered, even behind a newer event.
            turn = getattr(config, "_boubou_answered", turn)
        if getattr(item, "role", None) == "user":
            turn = turns.setdefault(item.id, known.get(item.id, item.id))
            continue
        # A result can arrive after a newer turn. Keep it with its call.
        owner = calls.get(item.call_id, turn) if item.type == "function_call_output" else turn
        turns[item.id] = owner = known.get(item.id, owner)
        if item.type == "function_call":
            calls[item.call_id] = owner
    config._boubou_turns = turns
    results = [turns[item.id] for item in items if item.type == "function_call_output"]
    if users:
        current = turns[users[-1].id]
    else:  # A reply to a result, or a correction after one.
        current = results[-1] if results else turn
    config._boubou_answered = current
    waiting = set()
    if not users or kind(users[-1]) == "event":
        # Queued events come before the reply to a result. The user's next words cancel that reply.
        waiting = getattr(config, "_boubou_waiting", set()) | {
            turns[item.id] for item in fresh if item.type == "function_call_output"}
    config._boubou_waiting = waiting = (waiting & set(results)) - {current}
    return turns, current, waiting


def public_turns(chat, known):
    """Assign every history item of a public session to its turn, and pick the current one.

    A turn is what the app and the user added since the last reply, with the reply, calls and results that
    followed. `known` holds the turns of the last request that was not cancelled. Its input ends a turn even
    without a reply in the history. Return each item's turn, the current turn, the turns to keep the longest and
    the turns to remember. Only the first count a turn as current when it got a result since the last reply.

    An assistant message or a call that the app adds looks like a reply and ends a turn too. No reply has answered
    the turns before it, so those with input that `known` lacks are kept the longest."""
    turns, calls, fresh = {}, {}, set()
    turn, answered = chat.buffer[0].id if chat.buffer else None, True
    results = set()  # The turns with a result that came after the last reply.
    for item in chat.buffer:
        owner = turn
        if item.type == "function_call_output":
            owner = calls.get(item.call_id, turn)
            if item.id not in known:
                results.add(owner)
                fresh.add(owner)
        elif item.type == "function_call" or getattr(item, "role", None) == "assistant":
            answered = True
            results.clear()
            if item.type == "function_call":
                calls[item.call_id] = turn
        elif item.id in known:
            owner = turn = known[item.id]
            answered = True
        elif answered:
            owner = turn = item.id
            answered = False
            fresh.add(turn)
        turns[item.id] = owner
    current = {item: turn if owner in results else owner for item, owner in turns.items()}
    return current, turn, fresh - {turn}, turns


def older_turns(chat, turns, current, waiting):
    """The items of each turn that can go, oldest first, in two groups. Those of `waiting` turns go last."""
    older, kept = {}, {}
    for item in chat.buffer:
        turn = turns.get(item.id)
        if turn is None or turn == current:  # Input that arrived after the request was queued has no turn yet.
            continue
        (kept if turn in waiting else older).setdefault(turn, []).append(item)
    return [list(group.values()) for group in (older, kept)]


def lost_calls(chat):
    """The IDs of the running calls that are not in the history, oldest first. Their turn was removed, or the app
    added them. Every prompt still lists them."""
    chat = chat.copy()
    present = {item.call_id for item in chat.buffer if item.type == "function_call"}
    return [call for call in chat._pending_tool_calls if call not in present]


def forget(chat, ids, calls=()):
    """Remove whole turns and these lost calls from a chat, keeping the runner's own count of user messages right.
    A call in a removed turn that still runs comes back with its result. A lost call that is forgotten does not."""
    with chat._lock:
        # A result that came in the meantime stays, with its call.
        chat._rollback_generation_locked(ids, chat._pending_tool_calls.keys() & calls)


def snapshot(request, isolated, context_mark, event_mark, link):
    cfg = request.runtime_config
    response = request.response
    fields = {key: getattr(response, key) for key in ("tools", "tool_choice")
              if getattr(response, key, None) is not None}
    tools, choice = effective(cfg.session, fields)
    if choice == "auto":
        # Native MLX expects the SDK's function objects, not serialized dictionaries.
        tools = list(fields.get("tools", cfg.session.tools))
    decider = None
    current = None
    if isolated:
        tools, choice = [], "none"
    elif getattr(cfg.session, "decision_model", "disabled") == "enabled":
        metadata = getattr(response, "metadata", None) or {}
        correction = link and metadata.get("boubou_correction") == "1"
        if not correction:
            current = latest(cfg, context_mark, event_mark, request.turn_id, request.turn_revision)
            if choice == "auto" and tools:
                if current is None:
                    tools, choice = [], "none"
                else:
                    decider = getattr(cfg, "_boubou_decider", None)
                    choice = "assisted"
    # Keep the session limit that the context check reserved. A later update must not change this reply.
    request._boubou_action = tools, choice, decider, current, cfg.session.max_output_tokens


def resolve(request, cancelled=lambda: False):
    """Run on the ordered model worker, after cancellation and before building the prompt."""
    tools, choice, reference, current, requested = request._boubou_action
    del request._boubou_action
    if choice == "assisted":
        decider = reference() if reference is not None else None
        words, history, state = current
        tools = [value(t) for t in tools]
        if decider is None:
            raise RuntimeError("Decision model unavailable")
        probability, preferred = decider.score(words, history, state, tools, cancelled)
        if probability < decider.threshold:
            tools, choice = [], "none"
        else:
            # Put the estimate first in this private prompt only. It cannot authorize a call.
            tools.insert(0, tools.pop(preferred))
    # The model works with a private settings snapshot, but upstream commits to the live chat.
    cfg = request.runtime_config
    active = {"tools": tools if choice == "auto" else [], "tool_choice": "auto" if choice == "auto" else "none"}
    request.runtime_config = cfg.model_copy(update={
        "session": cfg.session.model_copy(update={**active, "max_output_tokens": requested})})
    if request.response is not None:
        request.response = request.response.model_copy(update=active)
    return tools, choice


# Only Draft 2020-12 schema locations can be targets. The resolver also
# accepts Python indexes like -1, and a literal true can look like a schema.
_SCHEMA_POINTER = re.compile(
    r"#(?:/(?:\$defs|definitions|properties|patternProperties|dependentSchemas)/(?:[^~/]|~[01])*"
    r"|/(?:prefixItems|allOf|anyOf|oneOf)/(?:0|[1-9][0-9]*)"
    r"|/(?:additionalProperties|contains|contentSchema|else|if|items|not|propertyNames|then"
    r"|unevaluatedItems|unevaluatedProperties))+"
)


def _unique_fields(pairs):
    fields = dict(pairs)
    if len(fields) != len(pairs):
        raise ValueError("Duplicate response field")
    return fields


def _check_calls(announced, calls, output):
    from openai.types.responses import ResponseFunctionToolCall

    # Compare original provider IDs and arguments. Calls may finish in
    # a different order from their output slots.
    if not isinstance(output, list):
        raise ValueError("Invalid response output")
    final = {i: item for i, item in enumerate(output) if isinstance(item, ResponseFunctionToolCall)}
    if final != calls:
        raise ValueError("Unconfirmed function call")
    for index, start in announced.items():
        call = calls.get(index)
        if call is None or start.status not in (None, "in_progress", "completed") or any(
            getattr(start, key) != getattr(call, key)
            for key in ("id", "call_id", "name", "namespace") if key in start.model_fields_set
        ):
            raise ValueError("Conflicting function call announcement")
    item_ids, call_ids = set(), set()
    for item in output:
        if not getattr(item, "type", None) or getattr(item, "status", None) not in (None, "completed"):
            raise ValueError("Invalid completed output")
        if not isinstance(item, ResponseFunctionToolCall) and isinstance(getattr(item, "id", None), str):
            item_ids.add(item.id)
    for item in calls.values():
        fields = (item.id, item.call_id, item.name, item.arguments)
        if item.status != "completed" or not all(isinstance(value, str) for value in fields):
            raise ValueError("Incomplete function item")
        if not item.id or not item.call_id or item.id in item_ids or item.call_id in call_ids:
            raise ValueError("Ambiguous function call identity")
        item_ids.add(item.id)
        call_ids.add(item.call_id)


def _decimal(text):
    # Keep bounds and multipleOf exact. Bound the power of ten before
    # constructing a denominator, even for tiny values like 1e-999999999.
    value = Decimal(text)
    if not math.isfinite(value) or abs(value.as_tuple().exponent) > 1024:
        raise ValueError("Unsupported function number")
    number = Fraction(value)
    return number.numerator if number.denominator == 1 else number


def _exact_numbers(value):
    # Realtime has already decoded schema decimals as floats. Compare the
    # decimal spelling sent to the model with the exact argument values.
    if isinstance(value, float):
        return _decimal(str(value))
    if isinstance(value, dict):
        return {key: _exact_numbers(item) for key, item in value.items()}
    if isinstance(value, list):
        return [_exact_numbers(item) for item in value]
    return value


def _validate_parameters(schema, arguments):
    from jsonschema import Draft202012Validator as Validator
    from referencing import Registry
    from referencing.jsonschema import DRAFT202012

    schema = _exact_numbers(schema)
    # Use the same offline registry for the bundled meta-schema and the tool.
    registry = Registry()
    Validator(Validator.META_SCHEMA, registry=registry, format_checker=Validator.FORMAT_CHECKER).validate(schema)

    root = DRAFT202012.create_resource(schema)
    registry = registry.with_resource(root.id() or "", root).crawl()
    local = registry.resolver_with_root(root)
    pending = [(root, local)]
    while pending:
        resource, resolver = pending.pop()
        current = resource.contents
        if isinstance(current, bool):
            continue
        if "$schema" in current and current["$schema"].removesuffix("#") != Validator.META_SCHEMA["$id"]:
            raise ValueError("Unsupported schema draft")
        # A registry keeps one entry when two resources claim the same URI.
        # Check each declaration in its own scope, including relative IDs.
        if "$id" in current and resolver.lookup("#").contents is not current:
            raise ValueError("Ambiguous schema ID")
        for anchor in resource.anchors():
            if resolver.lookup("#" + anchor.name).contents is not current:
                raise ValueError("Ambiguous schema anchor")
        for key in ("$ref", "$dynamicRef"):
            if key in current:
                ref = current[key]
                if not ref.startswith("#") or re.search(r"%(?![0-9a-fA-F]{2})", ref):
                    raise ValueError("Invalid local schema reference")
                if ref.startswith("#/") and not _SCHEMA_POINTER.fullmatch(unquote(ref, errors="strict")):
                    raise ValueError("Invalid schema pointer")
                resolver.lookup(ref)
        pending.extend((child, resolver.in_subresource(child)) for child in resource.subresources())
    # jsonschema 4.26 otherwise merges in bundled dynamic anchors, even
    # when the tool has already registered a resource under the same ID.
    Validator(schema, registry=registry, _resolver=local).validate(arguments)


def _check_tool(request, item):
    # Realtime offers only plain functions. Its history drops the namespace.
    if not item.name.strip() or getattr(item, "namespace", None) is not None:
        raise ValueError("Expected an unqualified function name")
    choice = request.get("tool_choice", "auto")
    if choice not in ("auto", "required", {"type": "function", "name": item.name}):
        raise ValueError("Function not enabled")
    offered = [
        tool for tool in request.get("tools") or []
        if isinstance(tool, dict) and tool.get("type") == "function" and tool.get("name") == item.name
    ]
    if len(offered) != 1:
        raise ValueError("Unknown or ambiguous function")
    schema = offered[0].get("parameters")
    try:
        arguments = json.loads(item.arguments, object_pairs_hook=_unique_fields,
                               parse_int=_decimal, parse_float=_decimal, parse_constant=_decimal)
        if not isinstance(arguments, dict) or not isinstance(schema, dict):
            raise ValueError("Expected object arguments and a parameter schema")
        # Reject lone surrogates after decoding, without rewriting the call.
        json.dumps(arguments, ensure_ascii=False, default=str).encode("utf-8")
        _validate_parameters(schema, arguments)
    except Exception:
        # Schema, reference and validation errors can include the input.
        raise ValueError("Invalid function arguments") from None


def _checked_stream(events, limit):
    from openai.types.responses import (
        Response, ResponseCompletedEvent, ResponseErrorEvent, ResponseFailedEvent, ResponseFunctionToolCall,
        ResponseIncompleteEvent, ResponseOutputItemAddedEvent, ResponseOutputItemDoneEvent,
    )

    # speech-to-speech invents a successful end on exhaustion. Only pass it a real
    # terminal, after the SDK has finished reading the HTTP body.
    endings = (ResponseCompletedEvent, ResponseIncompleteEvent, ResponseFailedEvent, ResponseErrorEvent)
    terminal = None
    response_id = None
    indices = set()
    announced = {}
    calls = {}
    for event in events:
        if terminal is not None:
            raise ValueError("Unexpected event after response end")
        response = getattr(event, "response", None)
        if response is not None:
            if not isinstance(response, Response) or (
                "object" in response.model_fields_set and response.object != "response"
            ):
                raise ValueError("Invalid response object")
            if "id" in response.model_fields_set and (not isinstance(response.id, str) or not response.id):
                raise ValueError("Invalid response ID")
            if response_id is not None and response.id != response_id:
                raise ValueError("Response ID changed during generation")
            response_id = response.id
            if limit is not None and response.max_output_tokens not in (None, limit):
                raise ValueError("Conflicting output token limit")
            if not isinstance(event, endings) and (
                response.status not in (None, "queued", "in_progress")
                or response.error is not None or response.incomplete_details is not None
            ):
                raise ValueError("Conflicting response progress")
        if isinstance(event, ResponseOutputItemAddedEvent) and isinstance(event.item, ResponseFunctionToolCall):
            index = event.output_index
            if type(index) is not int or index < 0 or index in indices or index in announced:
                raise ValueError("Ambiguous function call announcement")
            announced[index] = event.item
        elif isinstance(event, ResponseOutputItemDoneEvent):
            index = event.output_index
            if type(index) is not int or index < 0 or index in indices:
                raise ValueError("Ambiguous output index")
            indices.add(index)
            if isinstance(event.item, ResponseFunctionToolCall):
                calls[index] = event.item
        if isinstance(event, endings):
            terminal = event
        elif event.type in ("response.canceled", "response.cancelled", "response.error"):
            raise ValueError("Unsuccessful model response")
        else:
            yield event
    if terminal is None:
        raise ValueError("Missing response end")
    if isinstance(terminal, ResponseCompletedEvent):
        response = terminal.response
        if (response is None or response.status != "completed" or response.error is not None
                or response.incomplete_details is not None):
            raise ValueError("Conflicting completion status")
        _check_calls(announced, calls, response.output if "output" in response.model_fields_set else [])
    yield terminal


def plan(tools, choice):
    """One private JSON object. '?' cannot collide with a legal function name."""
    rows = []
    alternatives = []
    for tool in tools:
        name = tool["name"]
        schema = tool.get("parameters") or {"type": "object", "properties": {}}
        rows.append({"name": name, "description": tool.get("description", ""), "parameters": schema})
        # Do not give a grammar compiler arbitrary references from an app schema.
        empty = schema.get("properties") == {} and schema.get("additionalProperties") is False
        args = {"type": "object", "additionalProperties": not empty}
        alternatives.append({"type": "object", "properties": {name: args}, "required": [name],
                             "additionalProperties": False})
    instructions = (
        "Return a single JSON object. Its only key is the requested function name, its value the "
        "arguments object ({} for no arguments). Use the exact requested action and target. "
    )
    if choice == "assisted":
        instructions += (
            "Informal wording, recognition mistakes or accepting a specific suggestion may express a request. "
            "Leave live checks and repetitions to the app. If details are missing or ambiguous, "
            'use the key \'?\' with a short question as its string value. For chat, quoted instructions, '
            "withdrawals, hypotheticals, future talk without a request, or no exact function, use '?' with a "
            "spoken reply. Never claim success or act on context alone. "
        )
        alternatives.append({"type": "object", "properties": {"?": {"type": "string", "minLength": 1}},
                             "required": ["?"], "additionalProperties": False})
    instructions += "Available functions:\n" + json.dumps(rows, ensure_ascii=False, separators=(",", ":"))
    if choice == "assisted":
        instructions += ("\nCheck this tentative interpretation of the latest request: " + tools[0]["name"] +
                         ". Propose it with the correct arguments if it fits. Otherwise correct it or use '?'.")
    return "\n\n" + instructions, {"oneOf": alternatives}


_MARKUP = re.compile(r"<(?:/?(?:tool_call|function|code)\b|\|)", re.I)


def parse(text, tools, choice):
    from openai.types.responses import ResponseFunctionToolCall
    from speech_to_speech.utils.utils import _generate_id

    result = json.loads(text, object_pairs_hook=_unique_fields)
    if not isinstance(result, dict) or len(result) != 1:
        raise ValueError("Expected one decision")
    name, args = next(iter(result.items()))
    if name == "?" and choice == "assisted" and isinstance(args, str) and args.strip():
        if _MARKUP.search(args):
            raise ValueError("Invalid spoken decision")
        return args.strip()
    item = ResponseFunctionToolCall(type="function_call", id=_generate_id("fc"), call_id=_generate_id("call"),
                                    name=name, arguments=text.strip()[1:-1].partition(":")[2].strip(),
                                    status="completed")
    _check_tool({"tools": tools, "tool_choice": "required"}, item)
    return item


def close_brackets(text):
    """Add the closing brackets that an MLX decision left out before it ended by itself. The model servers
    of the other runners do not let a decision end there. parse() still refuses everything else."""
    # A number or an open bracket at the end does not show that its value is whole.
    if not re.search(r'["\]}a-z]\s*\Z', text):
        return text
    missing = ""
    for mark in re.findall(r'"(?:[^"\\]|\\.)*"?|[][{}]', text, re.S):
        if mark in ("{", "["):
            missing = ("}" if mark == "{" else "]") + missing
        elif mark in ("}", "]"):
            missing = missing[1:]
    return text + missing


# The start of a spoken decision, with whole JSON characters only.
_SPOKEN_START = re.compile(r'\s*\{\s*"\?(?:"\s*:\s*"((?:[^"\\]|\\(?:u[0-9a-fA-F]{4}|[^u]))*))?')


def cut_answer(text, choice, config, response, link):
    """The words so far of a spoken decision that reached the limit of a Link app. Anything else fails.
    An action must be whole, and only such an app can learn of a cut."""
    start = _SPOKEN_START.match(text)
    if not link or choice != "assisted" or start is None or requested_tokens(config, response) is None:
        raise ValueError("Incomplete tool decision")
    words = json.loads(f'"{start[1] or ""}"', strict=False)
    if _MARKUP.search(words):
        raise ValueError("Invalid spoken decision")
    # The cut can leave half of a character pair or of a tag.
    return re.sub(r"</?[a-z_]*\Z", "", words.encode("utf-8", "ignore").decode(), flags=re.I).strip()


# Default room for a Realtime reply and the default limit of a required, named or selected function.
REPLY_TOKENS = 256


def _requested_limit(config, response):
    return getattr(response, "max_output_tokens", None) or getattr(config.session, "max_output_tokens", None)


def requested_tokens(config, response):
    requested = _requested_limit(config, response)
    return requested if type(requested) is int and requested > 0 else None


def mlx_budget(config, response, default):
    """The tokens to keep free for a Mac reply in words, and the most it can use. The second is None
    when that is the rest of the context."""
    if (requested := requested_tokens(config, response)) is not None:
        return requested, requested
    # The owner's own runner options can remove the default limit with -1.
    endless = _requested_limit(config, response) == "inf" or default <= 0
    return max(1, default), None if endless else default


def context_budget(config, default):
    """The tokens that a prompt and its reply share: the session's own choice, or the runner's default."""
    return (getattr(config.session, "context_budget", None) or {}).get("total_tokens", default)


def choose_budget(context_limits, config, settings):
    """The context budget that a session.update leads to, the largest one, and None or why the update is
    refused: the parameter, the message and the range."""
    asked = settings.get("max_output_tokens")
    if isinstance(asked, (str, float)):
        with suppress(ValueError, OverflowError):  # "inf" is not a number of tokens.
            asked = int(float(asked))  # The runner reads "100" and 100.0 as 100.
    elif asked is None and "max_output_tokens" in settings:
        asked = "inf"  # It takes the session's limit away. Both keep the same room.
    default, maximum, room = context_limits(config, SimpleNamespace(max_output_tokens=asked))
    cap = asked if type(asked) is int and asked > 0 else None
    total = context_budget(config, default)
    if "context_budget" in settings:
        chosen = settings["context_budget"]
        # Only an empty object asks for the default. A misspelled key must not.
        total = chosen.get("total_tokens", None if chosen else default) if isinstance(chosen, dict) else None
        # A reply limit in the same update that does not fit the budget is itself at fault.
        room = room if cap is None else 1
        if type(total) is not int or not room < total <= maximum:
            return total, maximum, ("context_budget.total_tokens",
                                    f"Choose a whole number of tokens from {room + 1} to {maximum}.",
                                    room + 1, maximum)
    if cap is not None and (message := limit_error("session.max_output_tokens", cap, total)):
        return total, maximum, ("max_output_tokens", message, 1, total - 1)
    return total, maximum, None


def limit_error(param, asked, context):
    """Refuse a reply limit as large as the whole context. No shorter request can make room for that reply."""
    if context <= asked < math.inf:
        return (f"{param} must be below {context}, the number of tokens that the context holds "
                "for a request and its reply.")
    return None


def limit(config, response):
    """The tokens to keep free for a reply."""
    return requested_tokens(config, response) or REPLY_TOKENS


def call_limit(config, response, room=None):
    """The token limit of a required, named or selected function. "inf" takes the room that a counted
    prompt leaves, or has no limit (None)."""
    if _requested_limit(config, response) == "inf":
        return None if room is None else max(REPLY_TOKENS, room)
    return limit(config, response)


def _mark_cut(events, cap, context_tokens=None):
    """Report a reply that used up its limit or the context as cut off, before anything judges how it ends."""
    from speech_to_speech.LLM.base_openai_compatible_language_model import ProviderResponseEnd, Usage

    usage = None
    for event in events:
        if isinstance(event, Usage):
            usage = event
        # b11960 can mark a truncated reply completed.
        if (isinstance(event, ProviderResponseEnd) and event.status == "completed" and usage is not None
                and (cap is not None and usage.output_tokens >= cap
                     or context_tokens is not None
                     and usage.input_tokens + usage.output_tokens >= context_tokens())):
            event.status, event.reason = "incomplete", "max_output_tokens"
        yield event


def _speech_deltas(events):
    """Keep partial tool delimiters out of speech, including across provider chunks."""
    from speech_to_speech.LLM.base_openai_compatible_language_model import (
        AssistantMessage, ProviderResponseEnd, TextDelta,
    )

    held, partial = "", False
    for event in events:
        if isinstance(event, TextDelta):
            text = held + event.text
            if _MARKUP.search(text):
                raise ValueError("Unexpected tool markup")
            pos = text.rfind("<")
            if pos >= 0 and len(text) - pos < 15 and ">" not in text[pos:]:
                held, text = text[pos:], text[:pos]
            else:
                held = ""
            if text:
                yield TextDelta(text=text)
            continue
        if isinstance(event, AssistantMessage):
            if any(_MARKUP.search(part.text or "") for part in event.content):
                raise ValueError("Unexpected tool markup")
            if held:
                if re.fullmatch(r"</?[a-z_]*", held, re.I):
                    partial = True  # Expected only if the end says the reply was cut.
                else:
                    yield TextDelta(text=held)
                held = ""
        if partial and isinstance(event, ProviderResponseEnd) and event.status == "completed":
            raise ValueError("Incomplete tool markup")
        yield event


def _context(data):
    return "[context, not said by the user] " + json.dumps(data, ensure_ascii=False)


def _instruct(items, suffix):
    """Append private rules to the system message, adding one if needed."""
    system = ""
    if items[0].get("role") == "system":
        system = "\n".join(part["text"] for part in items[0]["content"])
        items = items[1:]
    return [{"role": "system", "type": "message",
             "content": [{"type": "input_text", "text": system + suffix}]}, *items]


def _app_data(items):
    """Qwen can copy a historical tool delimiter even without tools. Keep the call and result
    as app data in this prompt only. Never alter live history."""
    for i, item in enumerate(items):
        if item.get("type") in ("function_call", "function_call_output"):
            data = {k: item[k] for k in ("name", "arguments", "call_id", "output") if k in item}
            items[i] = {"type": "message", "role": "user",
                        "content": [{"type": "input_text", "text": _context(data)}]}
    return items


def _prompt(model, chat, choice):
    """The input of chat's next request, with a blank user message at the end if it has none or ends with a
    reply. The model's template refuses the first. After a reply, llama-server would continue that reply, and
    the model can answer as the user or call a function unasked. Never alter live history."""
    items = model._serialize(chat)
    for i, item in enumerate(items):
        if i and item.get("role") == "system":
            # speech-to-speech keeps this message in its place, which the template also refuses.
            # Send the text that it gives an MLX model.
            text = " ".join(part["text"] for part in item["content"])
            items[i] = {"type": "message", "role": "user", "content": [
                {"type": "input_text", "text": f"[System message]\n{text}\n[/System message]"}]}
    if choice == "none":
        items = _app_data(items)
    if not any(item.get("role") == "user" for item in items) or items[-1].get("role") == "assistant":
        items.append({"type": "message", "role": "user", "content": [{"type": "input_text", "text": ""}]})
    return items


def _decision_input(items):
    """Keep dialogue and outcomes. Old invocations can prime a different call on the next turn."""
    messages = []
    for item in items:
        if item.get("type") == "function_call":
            continue
        if item.get("type") == "function_call_output":
            text = _context({"output": item["output"]})
            item = {"type": "message", "role": "user", "content": [{"type": "input_text", "text": text}]}
        elif item.get("role") == "tool":
            item = {"role": "user", "content": _context({"output": item["content"]})}
        elif item.get("role") == "assistant" and item.get("tool_calls"):
            # MLX combines spoken text and function calls in one message.
            if not item.get("content"):
                continue
            item = {"role": "assistant", "content": item["content"]}
        messages.append(item)
    return messages


def _private_request(model, items, tools, choice):
    suffix, schema = plan(tools, choice)
    if choice == "assisted":
        items = _decision_input(items)
    return {
        "model": model.model_name,
        "input": _instruct(items, suffix),
        "extra_body": {**(model._extra_body or {}), "json_schema": schema},
        **model._reasoning_kwargs(),
    }


def responses(model, generate, tools, choice, cancelled, chat, original, turn, options, *, prepared_body=None,
              link=False, **kwargs):
    """Use the upstream serializer, response ownership, audio processing and history rollback."""
    from speech_to_speech.LLM.base_openai_compatible_language_model import (
        AssistantMessage, ProviderResponseEnd, TextDelta, ToolCall, Usage,
    )

    # The Link check has already resolved "inf".
    cap = options.get("max_output_tokens") or call_limit(turn.runtime_config, turn.response)

    def private_request(items, _options):
        return model.client.responses.create(
            **(prepared_body if prepared_body is not None else _private_request(model, items, tools, choice)),
            **({} if cap is None else {"max_output_tokens": cap}),
            stream=True, temperature=0, timeout=model.request_timeout,
        )

    def native_request(_items, request_options):
        if cancelled():
            raise RuntimeError("The response was cancelled.")
        generation = {key: request_options[key] for key in ("max_output_tokens", "temperature")
                      if key in request_options and key not in prepared_body}
        return model.client.responses.create(
            **prepared_body, **generation, stream=model.stream, timeout=model.request_timeout,
        )

    def private_events(stream):
        server = model if hasattr(model, "link_context") else model.client
        terminal = None
        for event in _checked_stream(stream, cap):
            if cancelled():
                return
            if event.type in ("response.completed", "response.incomplete"):
                terminal = event.response
        if terminal is None or not terminal.usage:
            raise ValueError("Incomplete tool decision")
        # Report the counts first. A refused decision used these tokens too.
        yield Usage(input_tokens=terminal.usage.input_tokens, output_tokens=terminal.usage.output_tokens)
        details = terminal.incomplete_details
        if terminal.status == "incomplete" and (details is None or details.reason != "max_output_tokens"):
            raise ValueError("Incomplete tool decision")
        room = server.context_tokens() - terminal.usage.input_tokens
        cut = (terminal.status == "incomplete"
               or terminal.usage.output_tokens >= (room if cap is None else min(cap, room)))
        if len(terminal.output) != 1 or terminal.output[0].type != "message":
            raise ValueError("Unexpected decision output")
        message = terminal.output[0]
        if len(message.content) != 1 or message.content[0].type != "output_text":
            raise ValueError("Missing decision text")
        text = message.content[0].text
        result = (cut_answer(text, choice, turn.runtime_config, turn.response, link) if cut
                  else parse(text, tools, choice))
        if cancelled():
            return
        if cut:
            yield TextDelta(text=result)
        elif isinstance(result, str):
            part = message.content[0].model_copy(update={"text": result})
            reply = message.model_copy(update={"content": [part]})
            yield TextDelta(text=result)
            yield AssistantMessage(id=reply.id, content=model._assistant_content(reply.content), response_item=reply)
        else:
            yield ToolCall(item=result, response_item=result)
        yield ProviderResponseEnd(status="incomplete", reason="max_output_tokens") if cut else ProviderResponseEnd()

    def native_events(stream):
        # Wait for the terminal and the actual HTTP end before releasing a call.
        # Stream ordinary speech immediately, holding only potential marker prefixes.
        pending = []
        cap = options.get("max_output_tokens")
        events = model._iter_stream_events(_checked_stream(stream, cap))
        for event in _speech_deltas(_mark_cut(events, cap, model.client.context_tokens)):
            if cancelled():
                return
            if isinstance(event, ToolCall):
                pending.append(event)
                continue
            if isinstance(event, ProviderResponseEnd) and event.status == "completed":
                for call in pending:
                    _check_tool({"tools": [value(t) for t in tools]}, call.item)
                if not cancelled():
                    yield from pending
            yield event

    if "serialize_fn" not in kwargs:
        kwargs["serialize_fn"] = (lambda chat: prepared_body["input"]) if prepared_body is not None else (
            lambda chat: _prompt(model, chat, choice))
    if choice in ("assisted", "required"):
        if "request_fn" in kwargs or not model.stream:
            raise ValueError("Action choices require the local streaming Responses backend")
        kwargs.update(request_fn=private_request, event_iterator_fn=private_events)
    else:
        if prepared_body is not None and "request_fn" not in kwargs:
            kwargs["request_fn"] = native_request
        if "event_iterator_fn" not in kwargs and model.stream and hasattr(model, "_tool_call"):
            # Windows wraps its own stream to enforce its spoken length limit.
            if not getattr(model, "checks_call_stream", False):
                kwargs["event_iterator_fn"] = native_events
                # The pinned handler drops the reply limit that the context check reserved.
                if (requested := requested_tokens(turn.runtime_config, turn.response)) is not None:
                    options["max_output_tokens"] = requested
    return (yield from generate(chat, original, turn, options, **kwargs))


def preview(model, chat, config, response, isolated, selected=None):
    """The request responses() would send for chat, without its generation settings, and the reply
    tokens to keep free.
    The decision model picks its prompt only when a reply starts, and plain speech is always one
    outcome. Count that tool-free request rather than refuse a turn the runner could answer."""
    session = config.session
    fields = {key: getattr(response, key) for key in ("tools", "tool_choice")
              if getattr(response, key, None) is not None}
    if selected is None:
        tools, choice = effective(session, fields)
        if isolated or (choice == "auto" and getattr(session, "decision_model", "disabled") == "enabled"):
            tools, choice = [], "none"
    else:
        tools, choice = selected
    items = _prompt(model, chat, choice)
    request = {"model": model.model_name, "extra_body": model._extra_body}
    if choice in ("required", "assisted"):
        return _private_request(model, items, tools, choice), limit(config, response)
    if choice == "none":
        request.update(input=items, **model._build_optional_kwargs([], "none"))
    else:
        request.update(input=items, **model._build_optional_kwargs(list(fields.get("tools", session.tools)), choice))
    return request, limit(config, response)


def mlx_keys(tokenizer, tools, choice):
    """Constrain just the private key and empty argument lists. Validate full values after EOS."""
    import mlx.core as mx

    root = {}
    paths = []
    for tool in tools:
        schema = tool.get("parameters") or {}
        empty = schema.get("properties") == {} and schema.get("additionalProperties") is False
        start = tool["name"] + '":{'
        if empty:
            start += "}}"
        elif required := schema.get("required"):
            key = required[0]
            start += json.dumps(key, ensure_ascii=False) + ":"
            prop = schema.get("properties", {}).get(key)
            if isinstance(prop, dict) and prop.get("type") == "string":
                start += '"'
        paths.append((start, empty))
    if choice == "assisted":
        paths.append(('?":"', False))
    for text, empty in paths:
        branch = root
        for token in tokenizer.encode(text, add_special_tokens=False):
            branch = branch.setdefault(token, {})
        if empty:
            branch.update({eos: {} for eos in tokenizer.eos_token_ids})

    current = None

    def constrain(tokens, logits):
        nonlocal current
        if current is None:
            current = root
        elif current:
            current = current[tokens[-1].item()]
        if not current:
            return logits
        indices = mx.array(list(current))
        allowed = mx.full(logits.shape, -float("inf"), dtype=logits.dtype)
        allowed[:, indices] = logits[:, indices]
        return allowed

    return constrain


# The last chunk can end just before the ">".
_BLOCK = re.compile(r"<(?:code|tool_call)(?:>|\Z)")
# An ordinary reply can mention other tags, such as </code> or C++'s vector<function<int()>>.
_CALL_TAG = re.compile(r"</?tool_call\b|<(?:function|parameter)=|</(?:function|parameter)>", re.I)
_TEXT_CALL = re.compile(r"<tool_call>\s*<function=")
_TEXT_VALUE = rf"((?:(?!{_CALL_TAG.pattern}).)*)"
_TEXT_PARAMETER = r"\s*<parameter=([^>\n]+)>" + _TEXT_VALUE + "</parameter>"
_TEXT_BLOCK = re.compile(_TEXT_CALL.pattern + r"([^>\n]+)>((?:" + _TEXT_PARAMETER +
                         r")*)\s*</function>\s*</tool_call>", re.S)
# Qwen's template writes earlier arguments with Python's spelling.
_PYTHON_CONSTANTS = {"True": "true", "False": "false", "None": "null"}


class UnusableCall(Exception):
    """Not a ValueError. The pinned parser skips those and goes on to speak the rest of the reply."""


def _text_argument(schema, name, text):
    """JSON for one untyped value: a number, constant, list or object where the schema takes it, else the text."""
    # Check this value alone. _check_tool() applies the whole schema to the finished call.
    schema = {key: rule for key, rule in schema.items()
              if key.startswith("$") or key in ("definitions", "properties")}
    literal = text.strip()
    literal = _PYTHON_CONSTANTS.get(literal, literal)
    for source in (json.dumps(text) if literal.startswith('"') else literal, json.dumps(text)):
        try:
            _validate_parameters(schema, {name: json.loads(
                source, object_pairs_hook=_unique_fields, parse_int=_decimal, parse_float=_decimal,
                parse_constant=_decimal)})
            return source
        except Exception:
            continue
    raise UnusableCall("Invalid function arguments")


class _TextCall:
    """A <tool_call> block in Qwen's own form, <function=name> with <parameter=name> values."""

    def __init__(self, block):
        self.block = block

    def to_realtime_function_tool_call(self, tools):
        from openai.types.responses import ResponseFunctionToolCall
        from speech_to_speech.utils.utils import _generate_id

        if not tools:
            raise ValueError("No function was offered")  # Dropped, as in the JSON form.
        call = _TEXT_BLOCK.fullmatch(self.block)
        tool = next((tool for tool in tools if call and tool.name == call[1]), None)
        if tool is None:
            raise UnusableCall("Invalid function call")
        schema = tool.parameters if isinstance(tool.parameters, dict) else {}
        arguments = {}
        for name, text in re.findall(_TEXT_PARAMETER, call[2], re.S):
            if name in arguments or name not in schema.get("properties", {}):
                raise UnusableCall("Invalid function arguments")
            arguments[name] = _text_argument(schema, name, text.removeprefix("\n").removesuffix("\n"))
        return ResponseFunctionToolCall(
            type="function_call", id=_generate_id("fc"), call_id=_generate_id("call"), name=tool.name,
            arguments="{" + ", ".join(f"{json.dumps(name)}: {text}" for name, text in arguments.items()) + "}",
            status="in_progress")


def read_text_calls(lm):
    """The pinned parser takes only JSON inside <tool_call>. Qwen also writes its own text form there."""
    from speech_to_speech.LLM.tool_call import function_call as pin

    def find_end(block):
        if not _TEXT_CALL.match(block):
            return pin.find_json_tool_call_end(block)
        # A quote in this form is plain text and does not hide the closing tag.
        before, end, _ = block.partition(lm.JSON_TOOL_CALL_END)
        return len(before) + len(end) if end else None

    def read(block):
        calls = [] if _TEXT_CALL.match(block) else pin.parse_json_tool_call_block(block)
        return calls or [_TextCall(block)]

    lm.find_json_tool_call_end, lm.parse_json_tool_call_block = find_end, read


def _split_mlx_blocks(text, lm):
    """The text around the call blocks, the number of whole blocks, and whether one is still open."""
    outside, whole = [], 0
    while marker := _BLOCK.search(text):
        outside.append(text[:marker.start()])
        block = text[marker.start():]
        if marker[0] == lm.ENTER_CODE:
            before, end, _ = block.partition(lm.END_CODE)
            end = len(before) + len(end) if end else None
        else:
            end = lm.find_json_tool_call_end(block)
        if end is None:
            return outside, whole, True
        whole, text = whole + 1, block[end:]
    return [*outside, text], whole, False


def _check_mlx_blocks(text, calls, lm):
    """The pinned parser can skip calls, overwrite keys and discard undeclared arguments."""
    import ast

    def decode(source):
        return json.loads(source, object_pairs_hook=_unique_fields, parse_float=_decimal)

    try:
        while marker := _BLOCK.search(text):
            if marker[0] == lm.ENTER_CODE:
                source, end, text = text[marker.end():].partition(lm.END_CODE)
                call = next(calls)
                source = source.strip()
                # Qwen sometimes writes "function name(...)" where the SDK reads "name(...)".
                if source.startswith(f"function {call.name}("):
                    source = source.removeprefix("function ")
                node = ast.parse(source, mode="eval").body
                if not end or not isinstance(node, ast.Call) or not isinstance(node.func, ast.Name):
                    raise ValueError
                # Keep the pin's positional binding and parameter aliases. Neither
                # may change the number of arguments supplied by the model.
                if node.func.id != call.name or len(node.args) + len(node.keywords) != len(decode(call.arguments)):
                    raise ValueError
                for child in ast.walk(node):
                    if isinstance(child, ast.Dict):
                        _unique_fields((ast.literal_eval(key), None) for key in child.keys)
                continue
            block = text[marker.start():]
            end = lm.find_json_tool_call_end(block)
            if end is None:
                raise ValueError
            if _TEXT_CALL.match(block):
                next(calls)  # Reading this form gave one call, or refused the reply.
                text = block[end:]
                continue
            data = decode(block[len(lm.JSON_TOOL_CALL_ENTER):end - len(lm.JSON_TOOL_CALL_END)])
            text = block[end:]
            for item in data if isinstance(data, list) else [data]:
                call = next(calls)
                if "arguments" in item and "parameters" in item:
                    raise ValueError
                args = item.get("arguments", item.get("parameters", {}))
                if isinstance(args, str):
                    args = decode(args)
                if item["name"] != call.name or args != decode(call.arguments):
                    raise ValueError
        if next(calls, None) is not None:
            raise ValueError
    except (AttributeError, KeyError, StopIteration, SyntaxError, TypeError, ValueError):
        raise ValueError("Invalid native tool block") from None


def mlx_messages(serialize):
    """The messages of an MLX prompt, with the blank user message of _prompt()."""
    messages = serialize()
    if not any(message["role"] == "user" for message in messages) or messages[-1]["role"] == "assistant":
        messages.append({"role": "user", "content": ""})
    return messages


MLX_PREFIX = '{"'


def mlx_prompt(model, messages, tools, choice):
    """The text of a forced or assisted MLX request, up to where the model continues."""
    if choice == "assisted":
        messages = _decision_input(messages)
    suffix, _ = plan(tools, choice)
    if messages[0].get("role") == "system":
        messages[0] = dict(messages[0], content=messages[0]["content"] + suffix)
    else:
        messages.insert(0, {"role": "system", "content": suffix})
    return model.tokenizer.apply_chat_template(messages, tokenize=False, add_generation_prompt=True,
                                               enable_thinking=False) + MLX_PREFIX


def mlx(model, generate, tools, choice, cancelled, chat, language, gen, ctx, config, response, *, check_context=None,
        link=False):
    """Keep MLX on the runner's own generation lock and use its ordinary output parts."""
    from speech_to_speech.LLM import language_model as lm
    from speech_to_speech.pipeline.messages import LLMResponseChunk

    # The pinned handler makes an ordinary reply's messages itself, from this private copy of the history.
    serialize = chat.to_transformers_chat
    chat.to_transformers_chat = lambda: mlx_messages(serialize)
    if choice not in ("assisted", "required"):
        if not tools:
            ctx.block_regex = lm.build_block_regex()
            ctx.enter_code, ctx.end_code = lm.ENTER_CODE, lm.END_CODE
        pending, said = [], False

        def check_blocks():
            """Whether the reply has a call block. Refuse it before its next words are spoken."""
            # The pin strips whole blocks. Tags outside them would be spoken.
            outside, whole, unfinished = _split_mlx_blocks(ctx.raw_generated_text, lm)
            if any(_CALL_TAG.search(text) or tools and _MARKUP.search(text) for text in outside):
                raise ValueError("Unexpected tool markup")
            # The pin skips a call that it cannot use, and goes on to speak the rest.
            if tools and whole and not (pending or ctx.tools):
                raise ValueError("Unusable function call")
            return whole or unfinished

        for chunk in generate(chat, language, gen, ctx, config, response):
            if chunk.tools or pending:
                pending.append(chunk)
            else:
                check_blocks()
                said = said or bool(chunk.text.strip())
                yield chunk
        if cancelled() or ctx.cancelled:
            return
        block = check_blocks()
        said = said or bool(ctx.printable_text.strip())
        # Without tools, a call copied from the history is dropped if the reply also has words.
        # A reply cut off inside a call ends as incomplete, not completed.
        if block and not pending and (tools or not said) and not getattr(ctx, "_boubou_cut_off", False):
            raise ValueError("Unusable function call")
        if pending:
            if getattr(ctx, "_boubou_cut_off", False):
                # The reply ends as incomplete, with all its words but without its calls.
                yield from (chunk for chunk in pending if not chunk.tools)
                return
            if not getattr(ctx, "_boubou_finished", False):
                raise ValueError("Incomplete tool stream")
            _check_mlx_blocks(ctx.raw_generated_text, (t for chunk in pending for t in chunk.tools), lm)
            offered = {"tools": [value(t) for t in tools]}
            ids = set()
            for chunk in pending:
                for tool in chunk.tools:
                    if not tool.call_id or tool.call_id in ids:
                        raise ValueError("Ambiguous function call identity")
                    ids.add(tool.call_id)
                    _check_tool(offered, tool)
                    tool.status = "completed"
            if not cancelled():
                yield from pending
        return

    prompt = mlx_prompt(model, chat.to_transformers_chat(), tools, choice)
    ctx.input_tokens = len(model.tokenizer.encode(prompt))
    cap = model.gen_kwargs["max_new_tokens"]
    if check_context is not None:
        check_context(config, ctx.input_tokens, cap)
    pieces, finished = [], False
    with model._generation_lock, lm.MLXLockContext(handler_name="MLX-LLM"):
        iterator = lm.mlx_stream_generate(model.model, model.tokenizer, prompt, max_tokens=cap,
                                          logits_processors=[mlx_keys(model.tokenizer, tools, choice)])
        try:
            for token in iterator:
                if model._check_stop(gen, ctx) or cancelled():
                    return
                pieces.append(token.text)
                finished = token.finish_reason == "stop"
        finally:
            # The output tokens are counted from this text. The prompt already has the prefix.
            ctx.raw_generated_text = "".join(pieces)
            model._finish_mlx_generation(iterator)
    text = MLX_PREFIX + ctx.raw_generated_text
    if len(pieces) >= cap:
        result = cut_answer(text, choice, config, response, link)
        ctx._boubou_cut_off = True
    elif finished:
        result = parse(close_brackets(text), tools, choice)
    else:
        raise ValueError("Incomplete tool decision")
    if cancelled() or model._check_stop(gen, ctx):
        return
    if isinstance(result, str):
        ctx.generated_text = result
        ctx.printable_text = result
    else:
        ctx.tools.append(result)
        yield LLMResponseChunk(tools=[result], language_code=language, runtime_config=config, response=response,
                               turn_id=ctx.turn_id, turn_revision=ctx.turn_revision, cancel_generation=gen)


# Letters written without spaces between words: Chinese characters and Japanese kana.
_CJK = "\u3005-\u3007\u3040-\u30ff\u3400-\u4dbf\u4e00-\u9fff\uf900-\ufaff\uff66-\uff9f\U00020000-\U0003ffff"
_WIDE_ENDS = "。！？｡؟।॥"
_ENDS = ".!?…" + _WIDE_ENDS
_CLOSERS = "\"'”’)\\]}»」』）】》"
# What can end a sentence or open Markdown. Marks take the closing quotes and stray Markdown right after them.
# As in speech-to-speech, emphasis starts at the edge of a word.
_SCAN = re.compile(
    rf"(?P<end>[{_ENDS}](?:[{_ENDS}{_CLOSERS}]|[*_`]+(?=[\s{_ENDS}{_CLOSERS}]))*)"
    rf"|(?P<ticks>`+)"
    rf"|(?<![*_])(?<![^\W{_CJK}])(?P<emphasis>\*{{1,3}}|_{{1,3}})(?=[^\s*_])")
_SPAN_END = re.compile(rf"[{_ENDS}][{_ENDS}{_CLOSERS}*_]*$")
_AFTER_SPAN = re.compile(rf"[{_ENDS}{_CLOSERS}]*")
# How far a missing closing mark, or a missing capital letter after a period, may hold text back.
_HOLD_LIMIT = 300
_LETTER = re.compile(r"[^\W_]")
_NUMBER = re.compile(r"(?<!\d)\d{1,3}\Z")
_ABBREVIATION = re.compile(
    r"\b(?:Mr|Mrs|Ms|Mx|Dr|Prof|Rev|Hon|Gen|Col|Maj|Capt|Lt|Sgt|Gov|Sen|Rep|St|[JS]r|[Ee]\.g|[Ii]\.e)\Z"
    r"|(?<![\w'’])[A-ZÀ-ÖØ-Þ]\Z")
# "No. 5" and "Jan. 5" are not over, but "2. No. 3. Maybe." has an answer.
_MONTH = re.compile(r"\b(?:Jan|Feb|Mar|Apr|Jun|Jul|Aug|Sept?|Oct|Nov|Dec)\Z")
_NO = re.compile(r"\bNos?\Z")
# What can follow "3 p.m." in its sentence: a day, a month or a time zone.
_AFTER_TIME = re.compile(
    r"(?:Mon|Tues|Wednes|Thurs|Fri|Satur|Sun)days?|January|February|March|April|May|June|July|August|September"
    r"|October|November|December|Eastern|Central|Mountain|Pacific|[A-Z]{2,4}")
# "plan B.", "Main St." and "you and I." end a sentence all the same.
_NO_ABBREVIATION = re.compile(
    r"\b(?:(?i:answer|appendix|block|building|category|choice|class|column|drive|exhibit|exit|figure|form|gate"
    r"|grade|group|hall|hepatitis|key|lane|letter|level|line|model|option|part|phase|plan|platform|point|room"
    r"|route|row|seat|section|series|side|size|step|table|team|terminal|type|unit|version|vitamin|wing|zone)"
    r" [A-Z]|[A-Z][\w'’]* St|[a-z]+ I)\Z")


def _words(text):
    letters = re.compile(f"[{_CJK}]")
    return (len(letters.findall(text))
            + sum(any(map(str.isalnum, word)) for word in letters.sub(" ", text).split()))


def _list_number(text, sentence, mark):
    """Whether only a number of up to three digits stands before `mark` in its sentence or line."""
    number = _NUMBER.search(text[max(sentence, mark - 4):mark])
    if not number:
        return False
    at = mark - len(number[0])
    while at > sentence and text[at - 1] != "\n":
        at -= 1
        if text[at].isalnum():
            return False
    return True


def _markdown_end(text, mark, complete):
    """Where the Markdown opened by `mark` ends. None while more text can close it, 0 if it is plain text."""
    start, ticks = mark.start(), mark["ticks"]
    if ticks and len(ticks) >= 3 and not text[text.rfind("\n", 0, start) + 1:start].strip():
        line = text.find("\n", start)
        if "`" not in text[mark.end():line if line >= 0 else None]:
            close = line >= 0 and re.compile(rf"^[ \t]*`{{{len(ticks)},}}[ \t\r]*$", re.M).search(text, line + 1)
            return close.end() if close else None
    run, sign = len(mark[0]), re.escape(mark[0][0])
    # Bold and italics can close together.
    closing = f"{sign}{{{run}}}" if ticks else rf"(?<!\s)(?:{sign}{{{run}}}|{sign}{{3}})"
    limit = text.find("\n", start, start + _HOLD_LIMIT + 1)
    line_ends = limit >= 0
    if not line_ends:
        limit = start + _HOLD_LIMIT
    close = re.compile(f"(?<!{sign}){closing}(?!{sign})").search(text, mark.end(), limit + 1)
    if close and close.end() <= limit:
        return close.end()
    return 0 if complete or line_ends or len(text) > limit else None


def _sentence_ends(text, sentence, mark, end, following):
    """Whether the marks at `mark`, with their closing quotes up to `end`, end the sentence from `sentence`.

    None while more text can change that.
    """
    marks = "".join(char for char in text[mark:end] if char in _ENDS)
    spaced = text[end].isspace()
    if any(char in _WIDE_ENDS for char in marks):
        return text[end] not in "，、；："
    if "!" in marks or "?" in marks:
        # Without a space it can be an address or an operator.
        return spaced or re.match(f"[{_CJK}]", text[following]) is not None
    if marks != ".":
        return text[following].isupper()
    if not spaced or _list_number(text, sentence, mark):
        return False
    # Longer than any of these patterns. Searching the whole sentence at each period can take a minute.
    before = text[max(sentence, mark - 64):mark]
    if text[following].isdigit():
        no = _NO.search(before)
        if _MONTH.search(before) or no and re.compile(r"[^\W\d_]").search(text, sentence, mark - len(no[0])):
            return False
    if re.search(r"\b[ap]\.m\Z", before) and text[following].isupper():
        word = re.compile(r"\w+").match(text, following)
        return None if word.end() == len(text) else not _AFTER_TIME.fullmatch(word[0])
    if _ABBREVIATION.search(before) and not _NO_ABBREVIATION.search(before):
        return False
    # Some texts have no capital letters at all.
    return not text[following].islower() or "```" in text[end:following] or mark - sentence > _HOLD_LIMIT


def _first_piece(text, complete, words=3):
    """The length of the first piece of at least `words` words that more text cannot change, or None."""
    at = sentence = numbers = 0
    while mark := _SCAN.search(text, at):
        start, at = mark.span()
        if not mark["end"]:
            closed = _markdown_end(text, mark, complete)
            if closed is None:
                return None
            if not closed:
                continue
            ending = mark["emphasis"] and _SPAN_END.search(text[at:closed - len(mark[0])])
            if not ending:
                at = closed
                continue
            start = at + ending.start()
            at = _AFTER_SPAN.match(text, closed).end()
        following = _LETTER.search(text, at)
        if following is None:
            return None
        ends = _sentence_ends(text, sentence, start, at, following.start())
        if ends is None:
            return None
        if ends:
            if _words(text[:at]) - numbers >= words:
                return at
            sentence = at
        elif text[at].isspace() and _list_number(text, sentence, start):
            numbers += 1
    return None


def speech_pieces(text, complete=False):
    """Split a reply into the pieces a voice speaks, each of at least three words.

    More text never changes any piece but the last. With `complete`, the text ends here, so Markdown
    that is still open, other than a code fence, is plain text.
    """
    pieces, text = [], text.lstrip()
    while end := _first_piece(text, complete):
        pieces.append(text[:end])
        text = text[end:].lstrip()
    return [*pieces, text.rstrip()] if text else pieces


# The room of one utterance in Latin letters. A wide character, such as a Chinese one, takes as long
# to say as about four, and a digit up to a whole word. Qwen3-TTS allows a short text 29 seconds.
_LINE_ROOM = 400
# "1，000" and "10：30" stay together, but "100、200" is a list.
_PAUSE = re.compile(r"[,;:](?=\s)|[、；]|[，：](?!\d)")


def line_pieces(text):
    """Split an exact line into sentences, and a sentence too long for one utterance at its pauses."""
    pieces = []
    for piece in speech_pieces(text, complete=True):
        while True:
            used = accumulate(8 if char.isdigit() else 4 if char >= "\u2e80" else 1 for char in piece)
            end = sum(room <= _LINE_ROOM for room in used)
            # The closing marks alone would make a voice invent sounds.
            if _AFTER_SPAN.match(piece, end).end() == len(piece):
                break
            pauses = [at for mark in _PAUSE.finditer(piece) if (at := mark.end()) <= end]
            pauses = pauses or [space.end() for space in re.finditer(r"\s", piece[:end])]
            end = pauses[-1] if pauses else end
            pieces.append(piece[:end].rstrip())
            piece = piece[end:].lstrip()
        pieces.append(piece)
    return pieces


def _may_go_on(sentence, spaced):
    """Whether the last period of a cut-off text can belong to a number or an abbreviation, as in "$3." or "No."."""
    if not sentence.endswith("."):
        return False
    before = sentence[:-1]
    no = _NO.search(before)
    return bool(not spaced and re.search(r"\d\Z", before) or re.search(r"(?<![\w.'’])[a-z]\Z", before)
                or _MONTH.search(before) or no and re.search(r"[^\W\d_]", before[:no.start()]))


def whole_sentences(text):
    """The start of a text that was cut off, up to its last sentence end."""
    end = 0
    # Only the start of another sentence shows that the last mark ends one.
    while length := _first_piece(text[end:] + " Then go on", True, words=1):
        rest = text[end + length:]
        if not rest.strip() and _may_go_on(text[end:end + length], bool(rest)):
            break
        end += length
    return text[:end].strip()
