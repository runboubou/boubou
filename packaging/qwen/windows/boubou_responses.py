"""Use the private Windows T1 server for one speech handler's lifetime."""

import json
import re
from contextlib import contextmanager
from functools import partial
from itertools import islice
from types import FunctionType

from boubou_actions import (
    _check_tool, _checked_stream, _decimal, _mark_cut, _speech_deltas, _unique_fields, _validate_parameters,
    context_budget, follow_connection,
)


# On cards older than RTX 30, the driver compiles GPU code during the first request.
_WARMUP_TIMEOUT = 300
_SPOKEN_SENTENCES = 2
_SPOKEN_CHARACTERS = 160
_TOO_LONG = "The reply is too long to read aloud."
_SENTENCE_END = re.compile(r"""([.!?。！？…]+)["')\]}]*""")
_PREFIX = re.compile(r"\b(?:mr|mrs|ms|dr|prof|st|e\.g|i\.e)$", re.IGNORECASE)


def _output_limit(turn, options, room=None):
    """The token limit of a reply. "inf" takes the room that a counted prompt leaves, or has no limit (None)."""
    requested = getattr(turn.response, "max_output_tokens", None)
    if requested is None:
        requested = turn.runtime_config.session.max_output_tokens
    if type(requested) is int:
        return requested
    if requested == "inf" and room is None:
        return None

    if options.get("tools") and options.get("tool_choice") != "none":
        limit = 256
    elif not turn.wants_audio and turn.response.conversation == "none":
        limit = 1024
    else:
        limit = 128
    return max(limit, room) if requested == "inf" else limit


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
    count_endpoint = httpx.URL(server.base_url + "/responses/input_tokens")
    warming_up = True

    def check_child():
        if http.is_closed or server.process.poll() is not None:
            http.close()
            raise RuntimeError("The Windows model server exited")

    def trace(connected, event, info):
        follow_connection(connected, event, info)
        # httpcore 1.0.9 emits this after connecting, before writing any bytes.
        # A new listener may have taken the child's port during connect().
        if event == "http11.send_request_headers.started":
            check_child()
            info["request"].headers.append((b"Authorization", b"Bearer " + server.api_key.encode("ascii")))

    def prepare(request):
        if (request.method != "POST" or request.url not in (endpoint, count_endpoint) or "target" in request.extensions
                or "Authorization" in request.headers or json.loads(request.content).get("model") != "qwen"):
            raise ValueError("Expected a local Qwen Responses request")
        check_child()
        # A server may close an idle connection just as the next turn starts.
        # Use a fresh loopback socket instead of retrying an ambiguous POST.
        request.headers["Connection"] = "close"
        request.headers.pop("OpenAI-Organization", None)
        request.headers.pop("OpenAI-Project", None)
        request.extensions["trace"] = partial(trace, request.extensions.get("boubou_connected"))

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
        warm_up = _bind(ResponsesApiModelHandler.warmup, WARMUP_MAX_RETRIES=0)

        class WindowsResponses(ResponsesApiModelHandler):
            checks_call_stream = True
            setup = _bind(ResponsesApiModelHandler.setup, OpenAI=client)

            def warmup(self):
                timeout, self.request_timeout = self.request_timeout, _WARMUP_TIMEOUT
                warm_up(self)
                self.request_timeout = timeout

            def context_tokens(self):
                return server.context_tokens

            def link_context(self, request, turn, options, choice, reserve):
                # Count through the same authenticated child connection policy as generation.
                client = self.client.with_options(timeout=5, max_retries=0)
                client._prepare_request = self.client._prepare_request  # A cancel ends this request too.
                tokens = client.responses.input_tokens.count(**request).input_tokens
                if type(tokens) is not int or tokens < 0:
                    raise ValueError("Invalid Windows model token count")
                capacity = context_budget(turn.runtime_config, server.context_tokens)
                if choice not in ("assisted", "required"):
                    # Generation sends the limit that this check reserves.
                    reserve = options["max_output_tokens"] = _output_limit(turn, options, capacity - tokens)
                return (tokens, capacity), reserve

            def _generate(self, active_chat, original_chat, turn, optional_kwargs, **kwargs):
                # 1.1.0 resolves tools and tool_choice here but drops the token
                # limit. Direct audio input has its own Chat Completions hooks.
                if "request_fn" not in kwargs:
                    if "max_output_tokens" not in optional_kwargs:  # The Link check has not set it.
                        if (limit := _output_limit(turn, optional_kwargs)) is not None:
                            optional_kwargs["max_output_tokens"] = limit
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
                    parsed = super()._iter_stream_events(_speech_items(events) if speech else events)
                    for event in _speech_deltas(_mark_cut(parsed, limit, self.context_tokens)):
                        if isinstance(event, ToolCall):
                            pending.append(event)
                            continue
                        if isinstance(event, Usage):
                            usage = event
                            continue
                        if isinstance(event, ProviderResponseEnd):
                            if event.status == "completed":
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
