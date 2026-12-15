"""Use the private Windows T1 server for one speech handler's lifetime."""

import json
import re
from contextlib import contextmanager
from types import FunctionType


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


def _checked_stream(events):
    from openai.types.responses import (
        ResponseCompletedEvent, ResponseErrorEvent, ResponseFailedEvent, ResponseIncompleteEvent,
    )

    # 1.1.0 invents a successful end on exhaustion. Only pass it a real
    # terminal, after the SDK has finished reading the HTTP body.
    endings = (ResponseCompletedEvent, ResponseIncompleteEvent, ResponseFailedEvent, ResponseErrorEvent)
    terminal = None
    response_id = None
    for event in events:
        if terminal is not None:
            raise ValueError("Unexpected event after response end")
        response = getattr(event, "response", None)
        if response is not None:
            current_id = getattr(response, "id", None)
            if response_id is not None and current_id != response_id:
                raise ValueError("Response ID changed during generation")
            response_id = current_id
        if isinstance(event, endings):
            terminal = event
        elif event.type in ("response.cancelled", "response.error"):
            raise ValueError("Unsuccessful model response")
        else:
            yield event
    if terminal is None:
        raise ValueError("Missing response end")
    if isinstance(terminal, ResponseCompletedEvent):
        response = getattr(terminal, "response", None)
        if (getattr(response, "status", None) != "completed" or response.error is not None
                or response.incomplete_details is not None):
            raise ValueError("Conflicting completion status")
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
        def iter_bytes(self, chunks):
            # OpenAI 2.28.0 stops at [DONE] even if the transfer is cut or
            # another result follows. Let HTTPX check the rest of the body.
            events = super().iter_bytes(chunks)
            for event in events:
                if event.data.startswith("[DONE]"):
                    if event.data != "[DONE]" or next(events, None) is not None:
                        raise ValueError("Invalid stream ending")
                    return
                yield event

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

            def _iter_stream_events(self, api_response):
                # Keep the handler's local call IDs, history order and usage.
                # Only calls and their trailing usage wait for confirmation.
                pending = []
                try:
                    for event in super()._iter_stream_events(_checked_stream(api_response)):
                        if isinstance(event, (ToolCall, Usage)):
                            pending.append(event)
                            continue
                        if isinstance(event, ProviderResponseEnd):
                            for item in pending:
                                if event.status == "completed" or isinstance(item, Usage):
                                    yield item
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
