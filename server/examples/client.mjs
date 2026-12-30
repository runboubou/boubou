// Send one prompt or recording to BouBou. Needs Node 22.18 or later.
// node client.mjs generate qwen3.5:2b "Explain gravity"
// node client.mjs transcribe "@stt.json" sample.wav
import { createHash, X509Certificate } from "node:crypto";
import { readFile } from "node:fs/promises";
import https from "node:https";
import { homedir } from "node:os";
import { isAbsolute, join, win32 } from "node:path";
import { text } from "node:stream/consumers";
import { isDeepStrictEqual, types } from "node:util";

const LOCAL = { version: 1, url: "https://127.0.0.1:2682", certificate: "127.0.0.1/certificate.pem", key: "key" };
const APPROVAL = "application/x-ndjson;approval=1";
const PREPARE = "/v1/models/prepare";
const CHECK = "/v1/models/check";
const OPERATIONS = {
  generation: {
    path: "/api/generate",
    complete: (reply, id) => reply?.model === id && reply.done === true && !reply.error &&
      typeof reply.response === "string" && reply.response.trim() && ["stop", "length"].includes(reply.done_reason),
  },
  transcription: {
    path: "/v1/audio/transcriptions",
    complete: (reply) => typeof reply?.text === "string" && !reply.error,
  },
};

const failure = (message, code, status) => Object.assign(new Error(message), { code, status });

function dataRoot() {
  const { BOUBOU_HOME, LOCALAPPDATA } = process.env;
  if (BOUBOU_HOME) return BOUBOU_HOME;
  if (process.platform === "win32") {
    if (!LOCALAPPDATA || !win32.isAbsolute(LOCALAPPDATA) || win32.parse(LOCALAPPDATA).root.length < 2) {
      throw new Error("Cannot locate LocalAppData.");
    }
    return join(LOCALAPPDATA, "BouBou");
  }
  const home = homedir();
  if (!isAbsolute(home)) throw new Error("Cannot locate the home directory.");
  return join(home, ".boubou");
}

async function listenerId(path) {
  const invalid = "Invalid BouBou connection record.";
  const record = parse(await readFile(path, "utf8"), invalid);
  const listener = record?.listener;
  if (typeof listener !== "string" || !/^[\da-f]{32}$/i.test(listener) ||
      typeof record.default_serve !== "boolean" ||
      !isDeepStrictEqual(record, { ...LOCAL, listener, default_serve: record.default_serve })) {
    throw new Error(invalid);
  }
  return listener;
}

async function localCredentials(url) {
  const dir = join(dataRoot(), "serve");
  const record = url.origin === LOCAL.url ? join(dir, "connection.json") : undefined;
  const listener = record && await listenerId(record);
  const ca = new X509Certificate(await readFile(join(dir, LOCAL.certificate))).toString();
  const key = (await readFile(join(dir, LOCAL.key), "utf8")).replace(/\r?\n$/, "");
  if (!/^(?:[\da-f]{32}){1,2}$/i.test(key)) throw new Error("Invalid BouBou API key.");
  return { ca, key, record, listener };
}

// API v3 limits apply to the encoded request, before asking for a model download.
function jsonBody(fields) {
  const body = JSON.stringify(fields);
  if (Buffer.byteLength(body) > 64 * 1024) throw failure("JSON exceeds 64 KiB.", "body_too_large");
  return body;
}

function checkRecording(bytes, limit = 25 * 1024 * 1024) {
  if (!Number.isSafeInteger(limit) || limit <= 0) throw failure("Invalid recording limit.", "invalid_response");
  if (bytes > limit) throw failure(`Recording exceeds ${limit} bytes.`, "file_too_large");
}

function parse(reply, message = "The host returned an unreadable reply.") {
  try {
    return JSON.parse(reply);
  } catch {
    throw failure(message, "invalid_response");
  }
}

function select(record) {
  if (typeof record === "string" && record && record.trim() === record && !/^b[bd]1\.|[@/\\]/.test(record)) return { id: record };
  const { id, pin } = record ?? {};
  if (typeof pin !== "string" || !pin.startsWith("bb1.") ||
      id !== `bd1.${createHash("sha256").update(pin).digest("base64url")}`) {
    throw new TypeError("Pass a built-in model name or an unchanged { id, pin } record.");
  }
  return { id, pin };
}

// Desktop may wait for its user. onState receives each new state, such as awaiting_approval.
export function createClient(address = LOCAL.url, { key, signal, onState } = {}) {
  const url = new URL(address);
  const local = /^(localhost|\[::1\]|127(\.\d+){3})$/.test(url.hostname);
  if (url.protocol !== "https:" || url.href.replace(/\/(v1\/?)?$/, "") !== url.origin ||
      (local && !/^https:\/\/127\.0\.0\.1:[1-9]\d{0,4}(?:\/v1)?\/?$/.test(address))) {
    throw new TypeError("Use an HTTPS address, optionally ending in /v1.");
  }
  if (!local && (typeof key !== "string" || !/^[!-~]+$/.test(key))) {
    throw new TypeError("Supply the remote host's API key.");
  }
  let current;

  // Unlike fetch, node:https never repeats a POST after 421 and never follows a redirect.
  async function send({ ca, key, record, listener }, path, signal, body, type = "application/json") {
    const headers = {
      Authorization: `Bearer ${key}`,
      ...(body && { "Content-Type": type }),
      ...(path === PREPARE && { Accept: APPROVAL }),
    };
    const options = { method: body ? "POST" : "GET", headers, signal, agent: false, ca, rejectUnauthorized: true };
    const response = await new Promise((resolve, reject) => {
      const request = https.request(new URL(path, url), options, resolve).on("error", reject);
      if (!record || !body) {
        request.end(body);
        return;
      }
      // A different owner can bind between discovery and this fresh TLS connection.
      request.once("socket", (socket) => socket.once("secureConnect", async () => {
        try {
          if (await listenerId(record) !== listener) throw failure("BouBou restarted.", "host_changed");
          signal.throwIfAborted();
          request.end(body);
        } catch (error) {
          request.destroy(error);
        }
      }));
    });
    if (response.statusCode === 200) return response;
    const reply = await text(response);
    let error;
    try {
      ({ error } = JSON.parse(reply));
    } catch { /* A proxy may answer without JSON. */ }
    throw failure(error?.message ?? `HTTP ${response.statusCode}`, error?.code, response.statusCode);
  }

  async function prepare(auth, operation, { id, pin }, backend, signal, fileBytes) {
    const host = parse(await text(await send(auth, "/v1/capabilities", signal))) ?? {};
    const { path } = OPERATIONS[operation];
    const offer = host[operation];
    const desktop = host.prepare === PREPARE && host.check == null;
    const standalone = host.check === CHECK && host.prepare == null;
    if (host.object !== "boubou.capabilities" || host.service !== "boubou" || host.api_version !== 3 ||
        !offer || typeof offer !== "object" || Array.isArray(offer) ||
        ((operation === "generation" || "path" in offer) && offer.path !== path) || !(desktop || standalone) ||
        (pin && !(Array.isArray(host.model_pins) && host.model_pins.includes("bb1")))) {
      throw failure(`This host cannot prepare the model for ${operation}.`, "incompatible_host");
    }
    if (fileBytes) checkRecording(fileBytes, offer.max_file_bytes);
    const selection = jsonBody({ operation, model: desktop ? (pin ?? id) : id, backend });
    const response = await send(auth, desktop ? PREPARE : CHECK, signal, selection);
    if (standalone) {
      const result = parse(await text(response));
      if (result?.status === "ready" && !result.error) return offer;
      throw failure("The host did not confirm readiness.", "invalid_response");
    }
    // Older hosts fold download consent into "waiting" and cannot guide the user here.
    if (response.headers["content-type"]?.toLowerCase().replace(/;\s*/, ";") !== APPROVAL) {
      response.destroy();
      throw failure("Use a BouBou host with download approval support.", "incompatible_host");
    }
    // A chunk can contain several states or end in the middle of a line.
    let pending = "";
    let last;
    for await (const part of response.setEncoding("utf8")) {
      const lines = (pending + part).split("\n");
      pending = lines.pop();
      for (const line of lines) {
        signal.throwIfAborted();
        const record = parse(line);
        if (!record?.state || record.error || last === "prepared") {
          throw failure("Unexpected preparation record.", "invalid_response");
        }
        const previous = last;
        last = record.state;
        if (last === "cancelled" || last === "failed") {
          throw failure("Preparation ended as " + last + ".", record.code ?? last);
        }
        if (!["waiting", "awaiting_approval", "downloading", "paused", "verifying", "prepared"].includes(last) ||
            record.code != null) {
          throw failure("Unexpected preparation state.", "invalid_response");
        }
        if (last !== "prepared" && last !== previous) onState?.(last);
      }
    }
    if (pending || last !== "prepared") {
      throw failure("Preparation did not finish.", "invalid_response");
    }
    signal.throwIfAborted();
    onState?.("prepared");
    return offer;
  }

  // Read once before encoding. The app may reuse its options for the next call.
  function callOptions(operation, settings) {
    const fields = operation === "transcription" ? ["backend", "language"] : ["backend"];
    for (const name of Object.keys(settings)) {
      if (name !== "signal" && !fields.includes(name)) throw new TypeError("Unsupported " + operation + " option: " + name);
    }
    const options = { signal: AbortSignal.any([signal, settings.signal].filter((s) => s !== undefined)) };
    options.signal.throwIfAborted();
    for (const name of fields) {
      const value = settings[name];
      if (value === undefined) continue;
      if (typeof value !== "string" || !value.trim()) throw new TypeError("Pass a nonempty string for " + name + ".");
      options[name] = value;
    }
    return options;
  }

  async function infer(operation, model, { backend, signal }, body, type, fileBytes) {
    signal.throwIfAborted();
    // A new listener can share credentials but require a different setup flow.
    const auth = local ? await localCredentials(url) : { key };
    if (current?.listener !== auth.listener || current?.ca !== auth.ca || current?.key !== auth.key) {
      current = { ...auth, ready: new Map() };
    }
    const { ready } = current;
    const selection = JSON.stringify([operation, model.id, backend]);
    const cached = ready.get(selection);
    if (cached && fileBytes) checkRecording(fileBytes, cached.max_file_bytes);
    try {
      const offer = cached ?? await prepare(auth, operation, model, backend, signal, fileBytes);
      signal.throwIfAborted();
      ready.set(selection, offer);
      const reply = parse(await text(await send(auth, OPERATIONS[operation].path, signal, body, type)));
      if (OPERATIONS[operation].complete(reply, model.id)) return reply;
      throw failure("The host returned an incomplete result.", "invalid_response");
    } catch (error) {
      ready.delete(selection); // The app decides whether to call again.
      signal.throwIfAborted(); // Cancelling a reply in progress otherwise looks like a lost connection.
      throw error;
    }
  }

  return {
    async generate(record, prompt, settings = {}) {
      const model = select(record);
      if (typeof prompt !== "string" || !prompt.trim()) throw new TypeError("Pass a nonblank prompt.");
      const options = callOptions("generation", settings);
      const body = jsonBody({ model: model.id, prompt, stream: false, backend: options.backend });
      return infer("generation", model, options, body);
    },
    async transcribe(record, recording, settings = {}) {
      const model = select(record);
      const options = callOptions("transcription", settings);
      const bytes = recording instanceof Blob ? recording.size :
        types.isAnyArrayBuffer(recording) || ArrayBuffer.isView(recording) ? recording.byteLength : 0;
      if (!bytes) throw new TypeError("Pass a nonempty Blob or audio bytes.");
      checkRecording(bytes);
      const form = new FormData();
      form.set("model", model.id);
      for (const name of ["backend", "language"]) if (options[name]) form.set(name, options[name]);
      form.set("file", new Blob([recording]));
      const encoded = new Response(form);
      const body = Buffer.from(await encoded.arrayBuffer());
      if (body.length > 26 * 1024 * 1024) throw failure("Multipart body exceeds 26 MiB.", "body_too_large");
      return infer("transcription", model, options, body, encoded.headers.get("Content-Type"), bytes);
    },
  };
}

if (import.meta.main) {
  const args = process.argv.slice(2);
  const address = args.length === 4 ? args.shift() : undefined;
  const [method, model, input] = args;
  if (args.length !== 3 || !["transcribe", "generate"].includes(method) || !input) {
    console.error("Usage: node client.mjs [HTTPS_ADDRESS] transcribe|generate MODEL|@RECORD.json RECORDING|PROMPT");
    process.exit(2);
  }
  const onState = (state) => console.error(state === "awaiting_approval" ? "Approve the download in BouBou." : state);
  try {
    const client = createClient(address, { key: process.env.BOUBOU_KEY, onState });
    let record = model;
    if (model.startsWith("@")) {
      const { id, pin } = JSON.parse(await readFile(model.slice(1), "utf8"));
      record = { id, pin }; // A name saved in a file is not a record.
    } else if (/\.json$/i.test(model)) {
      throw new TypeError("Use @file.json to read a model record.");
    }
    const content = method === "transcribe" ? await readFile(input) : input;
    const reply = await client[method](record, content);
    console.log(reply.text ?? reply.response);
    if (reply.done_reason === "length") console.error("The reply reached its length limit.");
  } catch (error) {
    console.error(`${error.code ?? error.name}: ${error.message}`);
    process.exitCode = 1;
  }
}
