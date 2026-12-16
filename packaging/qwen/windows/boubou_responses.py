"""Use the private Windows T1 server for one speech handler's lifetime."""

import json
import math
import re
from contextlib import contextmanager
from decimal import Decimal
from fractions import Fraction
from itertools import islice
from types import FunctionType
from urllib.parse import unquote


_SPOKEN_SENTENCES = 2
_SPOKEN_CHARACTERS = 160
_TOO_LONG = "The reply is too long to read aloud."
_SENTENCE_END = re.compile(r"""([.!?。！？…]+)["')\]}]*""")
_PREFIX = re.compile(r"\b(?:mr|mrs|ms|dr|prof|st|e\.g|i\.e)$", re.IGNORECASE)


# Only Draft 2020-12 schema locations can be targets. The resolver also
# accepts Python indexes like -1, and a literal true can look like a schema.
_SCHEMA_POINTER = re.compile(
    r"#(?:/(?:\$defs|definitions|properties|patternProperties|dependentSchemas)/(?:[^~/]|~[01])*"
    r"|/(?:prefixItems|allOf|anyOf|oneOf)/(?:0|[1-9][0-9]*)"
    r"|/(?:additionalProperties|contains|contentSchema|else|if|items|not|propertyNames|then"
    r"|unevaluatedItems|unevaluatedProperties))+"
)


def _output_limit(turn, options):
    if options.get("tools") and options.get("tool_choice") != "none":
        limit = 256
    elif not turn.wants_audio and turn.response.conversation == "none":
        limit = 1024
    else:
        limit = 128

    requested = getattr(turn.response, "max_output_tokens", None)
    if requested is None:
        requested = turn.runtime_config.session.max_output_tokens
    return min(limit, requested) if type(requested) is int and requested > 0 else limit


def _sentences(text, complete):
    """Split cleaned T1 speech at stable boundaries, keeping the last fragment until item end."""
    start = 0
    for stop in _SENTENCE_END.finditer(text):
        end = stop.end()
        if end == len(text):
            if not complete:  # More punctuation or a closing quote may follow.
                break
        elif stop[1] == ".":
            if not text[end].isspace():  # Decimals and internal periods.
                continue
            # Punkt can reclassify a title as the next word streams in. Its
            # news abbreviations also hide ordinary sentence ends like "ill."
            before, after = text[start:stop.start()], text[end:].lstrip()
            if _PREFIX.search(before):
                continue
            if re.search(r"\bNo$", before, re.IGNORECASE) and (not after or after[0].isdigit()):
                continue
            if re.search(r"\b(?:[A-Za-z]\.)+[A-Za-z]$", before) and (not after or after[0].islower()):
                continue
        elif stop[1] in ("…", "...") and not text[end:].lstrip().lstrip("'\"([")[:1].isupper():
            continue
        elif stop[1] == "?" and not (text[end].isspace() or text[end].isupper()):
            continue
        yield text[start:end].strip(), True
        start = end
    if complete and (tail := text[start:].strip()):
        yield tail, False


def _spoken_message(message, text):
    from openai.types.responses import ResponseOutputText
    from speech_to_speech.LLM.base_openai_compatible_language_model import AssistantMessage

    # 1.1.0 replays response_item on the next POST, not the local content.
    reply = AssistantMessage(content=[{"type": "output_text", "text": text}])
    if message is not None:
        reply.id = message.id
        part = ResponseOutputText(type="output_text", text=text, annotations=[])
        reply.response_item = message.response_item.model_copy(update={"content": [part]})
    return reply


def _speech_items(events):
    """Keep overlapping messages separate before 1.1.0 drops the delta indices."""
    from openai.types.responses import (
        ResponseCompletedEvent, ResponseOutputItemDoneEvent, ResponseOutputMessage, ResponseTextDeltaEvent,
    )

    # Stream the first open message immediately. Only later messages need
    # to wait, in order of their first delta, until the earlier ones close.
    messages = {}
    for event in events:
        delta = isinstance(event, ResponseTextDeltaEvent)
        done = isinstance(event, ResponseOutputItemDoneEvent) and isinstance(event.item, ResponseOutputMessage)
        index = getattr(event, "output_index", None)
        if index is None or not (delta or done):
            if isinstance(event, ResponseCompletedEvent) and len(messages) > 1:
                raise ValueError("Missing boundary between overlapping messages")
            yield event
            continue
        messages.setdefault(index, []).append(event)
        if index != next(iter(messages)):
            if delta:  # Keep cancellation observable while this message waits.
                yield event.model_copy(update={"delta": ""})
            continue
        while messages:
            current = next(iter(messages))
            batch = messages[current]
            yield from batch
            if not isinstance(batch[-1], ResponseOutputItemDoneEvent):
                batch.clear()
                break
            del messages[current]


def _spoken_events(events):
    """Keep the per-reply allowance across messages and validate the rest of the stream."""
    from speech_to_speech.LLM.base_openai_compatible_language_model import (
        AssistantMessage, ProviderResponseEnd, TextDelta, ToolCall,
    )
    from speech_to_speech.LLM.utils import remove_markdown, remove_unspeechable

    pending = ""  # None when no further speech can fit.
    spoken = []
    deferred = []
    saved = 0
    omitted = set()

    def admit(complete):
        nonlocal pending
        if not pending:
            return
        # Clean the original item each time. A partial Markdown delimiter
        # can disappear and change the word after a period, as in "No. **3**".
        clean = remove_markdown(pending).lstrip()
        if complete:
            pending = ""
        elif marker := re.search(r"`|(?<!\w)[*_](?!\s)|[+-]$", clean):
            clean = clean[:marker.start()]
        # Skip sentences already streamed from this item.
        for sentence, punctuated in islice(_sentences(clean, complete), len(spoken) - saved, None):
            if len(" ".join([*spoken, sentence])) > _SPOKEN_CHARACTERS:
                if not spoken:
                    spoken.append(_TOO_LONG)
                    deferred.append(TextDelta(text=_TOO_LONG))
                pending = None
                return
            spoken.append(sentence)
            if deferred or not punctuated:
                deferred.append(TextDelta(text=sentence))
            else:
                yield TextDelta(text=sentence)
            if len(spoken) == _SPOKEN_SENTENCES:
                pending = None
                return

    for event in events:
        if isinstance(event, TextDelta):
            # Keep cancellation observable even while discarding the tail.
            yield TextDelta(text="")
            if pending is not None:
                pending += remove_unspeechable(event.text)
                yield from admit(False)
            continue
        # _iter_stream_events only releases calls after successful validation.
        # Their provisional history must already include the accepted speech.
        confirmed = isinstance(event, ToolCall) or (
            isinstance(event, ProviderResponseEnd) and event.status == "completed"
        )
        if isinstance(event, AssistantMessage) or confirmed:
            yield from admit(True)
            if len(spoken) > saved:
                yield _spoken_message(None if confirmed else event, " ".join(spoken[saved:]))
                saved = len(spoken)
            elif not confirmed:
                omitted.add(event.id)
            if not confirmed:
                continue
            yield from deferred
            deferred.clear()
        if isinstance(event, ProviderResponseEnd) and event.history_item_order:
            event.history_item_order = [i for i in event.history_item_order if i not in omitted]
        yield event


def _bind(method, **bindings):
    return FunctionType(method.__code__, {**method.__globals__, **bindings}, argdefs=method.__defaults__)


def _check_warmup(response):
    # 1.1.0 discards the return value, including failed responses with HTTP 200.
    if response.headers.get("content-type", "").partition(";")[0].strip().lower() != "application/json":
        raise RuntimeError("Expected a JSON response from Windows model warmup")
    response.read()
    try:
        body = response.json()
    except (ValueError, RecursionError):
        body = None
    if (not isinstance(body, dict) or body.get("object") != "response" or body.get("status") != "completed"
            or not isinstance(body.get("output"), list) or body.get("error") is not None):
        raise RuntimeError("The Windows model server did not complete warmup")


def _unique_fields(pairs):
    fields = dict(pairs)
    if len(fields) != len(pairs):
        raise ValueError("Duplicate response field")
    return fields


def _check_usage(event):
    response = event.get("response")
    usage = response.get("usage") if isinstance(response, dict) else None
    if not isinstance(usage, dict):
        raise ValueError("Missing response usage")
    used = usage.get("output_tokens")
    if type(used) is not int or used <= 0:
        raise ValueError("Invalid output token count")
    # b11960 also reports the generated count alongside the response.
    timings = event.get("timings")
    if isinstance(timings, dict) and "predicted_n" in timings:
        predicted = timings["predicted_n"]
        if type(predicted) is not int or predicted != used:
            raise ValueError("Conflicting output token counts")
    details = usage.get("output_tokens_details")
    if isinstance(details, dict) and "reasoning_tokens" in details:
        reasoning = details["reasoning_tokens"]
        if type(reasoning) is not int or not 0 <= reasoning <= used:
            raise ValueError("Invalid reasoning token count")
    inputs = usage.get("input_tokens")
    if "input_tokens" in usage and (type(inputs) is not int or inputs < 0):
        raise ValueError("Invalid input token count")
    if "total_tokens" in usage:
        total = usage["total_tokens"]
        if type(total) is not int or inputs is None or total != inputs + used:
            raise ValueError("Conflicting token counts")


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


def _validate_parameters(schema, arguments):
    from jsonschema import Draft202012Validator as Validator
    from referencing import Registry
    from referencing.jsonschema import DRAFT202012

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

    # 1.1.0 invents a successful end on exhaustion. Only pass it a real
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


@contextmanager
def handler(server, stop_event, queue_in, queue_out, *, cancel_scope=None, speculative_turns=None):
    """Warm up and yield the streaming handler inside launch_llama.launch()."""
    import httpx
    from openai import APIError, OpenAI
    from openai._streaming import SSEDecoder
    from speech_to_speech.LLM.base_openai_compatible_language_model import ProviderResponseEnd, ToolCall, Usage
    from speech_to_speech.LLM.responses_api_language_model import ResponsesApiModelHandler

    match = re.fullmatch(r"http://127\.0\.0\.1:([1-9][0-9]{0,4})/v1", server.base_url)
    if not match or int(match[1]) > 65535 or not re.fullmatch(r"[!-~]+", server.api_key):
        raise ValueError("Invalid Windows model server")
    # Load and exercise the bundled validator before the first tool turn.
    _validate_parameters({}, {})
    endpoint = httpx.URL(server.base_url + "/responses")
    warming_up = True

    def check_child():
        if http.is_closed or server.process.poll() is not None:
            http.close()
            raise RuntimeError("The Windows model server exited")

    def authenticate(event, info):
        # httpcore 1.0.9 emits this after connecting, before writing any bytes.
        # A new listener may have taken the child's port during connect().
        if event == "http11.send_request_headers.started":
            check_child()
            info["request"].headers.append((b"Authorization", b"Bearer " + server.api_key.encode("ascii")))

    def prepare(request):
        if (request.method != "POST" or request.url != endpoint or "target" in request.extensions
                or "Authorization" in request.headers or json.loads(request.content).get("model") != "qwen"):
            raise ValueError("Expected a local Qwen Responses request")
        check_child()
        # A server may close an idle connection just as the next turn starts.
        # Use a fresh loopback socket instead of retrying an ambiguous POST.
        request.headers["Connection"] = "close"
        request.headers.pop("OpenAI-Organization", None)
        request.headers.pop("OpenAI-Project", None)
        request.extensions["trace"] = authenticate

    def check_response(response):
        # The SDK includes server error bodies in exceptions shown by the handler.
        if response.status_code != 200:
            raise RuntimeError(f"Windows model request failed with HTTP {response.status_code}")
        if warming_up:
            _check_warmup(response)

    class ModelClient(httpx.Client):
        def send(self, request, **kwargs):
            # HTTPX can include the server's raw status or chunk line in the
            # exception chained to a failed request, even before warmup returns.
            try:
                return super().send(request, **kwargs)
            except httpx.RemoteProtocolError:
                raise httpx.RemoteProtocolError("Invalid Windows model response") from None

    class ModelDecoder(SSEDecoder):
        def decode(self, line):
            if self._event is not None and line.partition(":")[0] == "event":
                raise ValueError("Duplicate stream event name")
            return super().decode(line)

        def iter_bytes(self, chunks):
            # OpenAI 2.28.0 stops at [DONE] even if the transfer is cut or
            # another result follows. Let HTTPX check the rest of the body.
            done = False
            for event in super().iter_bytes(chunks):
                if done:
                    raise ValueError("Unexpected event after stream end")
                if event.data == "[DONE]" and not event.event:
                    done = True
                    continue
                # Check indices and counts before the SDK coerces booleans,
                # strings or floats to integers.
                data = json.loads(event.data, object_pairs_hook=_unique_fields)
                kind = data.get("type") if isinstance(data, dict) else None
                if not isinstance(kind, str) or not kind or (event.event and event.event != kind):
                    raise ValueError("Conflicting stream event")
                if "output_index" in data and type(data["output_index"]) is not int:
                    raise ValueError("Invalid output index")
                response = data.get("response")
                reported = response.get("max_output_tokens") if isinstance(response, dict) else None
                if reported is not None and type(reported) is not int:
                    raise ValueError("Invalid output token limit")
                if kind == "response.completed":
                    _check_usage(data)
                yield event
            # A final event without its blank line stays in the SDK decoder.
            if self._event or self._data:
                raise ValueError("Unfinished stream event")

    hooks = {"request": [prepare], "response": [check_response]}
    with ModelClient(trust_env=False, follow_redirects=False, event_hooks=hooks) as http:
        def client(**kwargs):
            api = OpenAI(**kwargs, http_client=http, max_retries=0, organization="", project="", webhook_secret="")
            api._make_sse_decoder = ModelDecoder
            return api

        # 1.1.0 constructs its own client in setup and requests six retries in
        # warmup. Bind only these two methods, leaving other handlers untouched.
        class WindowsResponses(ResponsesApiModelHandler):
            setup = _bind(ResponsesApiModelHandler.setup, OpenAI=client)
            warmup = _bind(ResponsesApiModelHandler.warmup, WARMUP_MAX_RETRIES=0)

            def _generate(self, active_chat, original_chat, turn, optional_kwargs, **kwargs):
                # 1.1.0 resolves tools and tool_choice here but drops the token
                # limit. Direct audio input has its own Chat Completions hooks.
                if "request_fn" not in kwargs:
                    optional_kwargs["max_output_tokens"] = _output_limit(turn, optional_kwargs)
                    if turn.wants_audio:
                        kwargs["event_iterator_fn"] = lambda stream: self._iter_stream_events(stream, speech=True)
                return super()._generate(active_chat, original_chat, turn, optional_kwargs, **kwargs)

            def _consume_streaming(self, events, state, turn):
                if turn.wants_audio:
                    events = _spoken_events(events)
                    # Use 1.1.0's verbatim delta path to avoid batching the sentences
                    # again. The original response still selects audio for TTS.
                    turn = turn.model_copy(update={"wants_audio": False})
                return super()._consume_streaming(events, state, turn)

            def _iter_stream_events(self, api_response, *, speech=False):
                # Keep the handler's local call IDs, history order and usage.
                # Only calls and their trailing usage wait for confirmation.
                pending = []
                usage = None
                try:
                    request = json.loads(api_response.response.request.content, parse_float=_decimal)
                    limit = request.get("max_output_tokens")
                    events = _checked_stream(api_response, limit)
                    for event in super()._iter_stream_events(_speech_items(events) if speech else events):
                        if isinstance(event, ToolCall):
                            pending.append(event)
                            continue
                        if isinstance(event, Usage):
                            usage = event
                            continue
                        if isinstance(event, ProviderResponseEnd):
                            if event.status == "completed":
                                # b11960 can mark a truncated call completed.
                                if limit is not None and usage.output_tokens >= limit:
                                    event.status = "incomplete"
                                    event.reason = "max_output_tokens"
                                else:
                                    # Check the whole batch against this POST before releasing the first call.
                                    for call in pending:
                                        _check_tool(request, call.item)
                                    yield from pending
                            if usage is not None:
                                yield usage
                            # 1.1.0 copies provider errors into the voice response.
                            event.error = None
                        yield event
                except httpx.RemoteProtocolError:
                    raise httpx.RemoteProtocolError("Invalid Windows model stream") from None
                except (APIError, ValueError):
                    raise RuntimeError("The Windows model stream failed") from None

        model = WindowsResponses(stop_event, queue_in, queue_out, setup_kwargs={
            "base_url": server.base_url, "api_key": "", "model_name": "qwen", "stream": True,
            "cancel_scope": cancel_scope, "speculative_turns": speculative_turns,
        })
        try:
            warming_up = False
            check_child()
            yield model
        finally:
            model.cleanup()
