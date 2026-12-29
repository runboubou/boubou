// Send one prompt or recording to a trusted BouBou host. Needs Node 22.18 or later. Reads BOUBOU_KEY.
// node client.mjs http://127.0.0.1:2682 transcribe stt.json sample.wav
// node client.mjs http://127.0.0.1:2682 generate writer.json "Explain gravity"
import { createHash } from "node:crypto";
import { readFile } from "node:fs/promises";
import http from "node:http";
import https from "node:https";
import { text } from "node:stream/consumers";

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

function parse(reply) {
  try {
    return JSON.parse(reply);
  } catch {
    throw failure("The host returned an unreadable reply.", "invalid_response");
  }
}

function select(record) {
  if (typeof record === "string" && record.trim() && !/^b[bd]1\./.test(record)) return { id: record };
  const { id, pin } = record ?? {};
  if (typeof pin !== "string" || !pin.startsWith("bb1.") ||
      id !== `bd1.${createHash("sha256").update(pin).digest("base64url")}`) {
    throw new TypeError("Pass a built-in model name or an unchanged { id, pin } record.");
  }
  return { id, pin };
}

// Desktop may wait for its user. onState receives each new state, such as awaiting_approval.
export function createClient(address, { key, signal, onState } = {}) {
  const url = new URL(address);
  const loopback = /^(localhost|\[::1\]|127(\.\d+){3})$/.test(url.hostname);
  if (url.href.replace(/\/(v1\/?)?$/, "") !== url.origin ||
      !(url.protocol === "https:" || (url.protocol === "http:" && loopback))) {
    throw new TypeError("Use an HTTPS or loopback HTTP address, optionally ending in /v1.");
  }
  const ready = new Set();

  // Unlike fetch, node:http never repeats a POST after 421 and never follows a redirect.
  async function send(path, signal, body, type = "application/json") {
    const headers = {
      ...(key && { Authorization: `Bearer ${key}` }),
      ...(body && { "Content-Type": type }),
      ...(path === PREPARE && { Accept: APPROVAL }),
    };
    const options = { method: body ? "POST" : "GET", headers, signal, agent: false };
    const { request } = url.protocol === "https:" ? https : http;
    const response = await new Promise((resolve, reject) => {
      request(new URL(path, url), options, resolve).on("error", reject).end(body);
    });
    if (response.statusCode === 200) return response;
    const reply = await text(response);
    let error;
    try {
      ({ error } = JSON.parse(reply));
    } catch { /* A proxy may answer without JSON. */ }
    throw failure(error?.message ?? `HTTP ${response.statusCode}`, error?.code, response.statusCode);
  }

  async function prepare(operation, { id, pin }, backend, signal) {
    const host = parse(await text(await send("/v1/capabilities", signal))) ?? {};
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
    const selection = JSON.stringify({ operation, model: desktop ? (pin ?? id) : id, backend });
    const response = await send(desktop ? PREPARE : CHECK, signal, selection);
    if (standalone) {
      const result = parse(await text(response));
      if (result?.status === "ready" && !result.error) return;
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
  }

  async function infer(operation, model, options, body, type) {
    for (const [name, value] of Object.entries(options)) {
      if (name === "signal") continue;
      if (name !== "backend" && !(operation === "transcription" && name === "language")) {
        throw new TypeError("Unsupported " + operation + " option: " + name);
      }
      if (value !== undefined && (typeof value !== "string" || !value.trim())) {
        throw new TypeError("Pass a nonempty string for " + name + ".");
      }
    }
    const signals = AbortSignal.any([signal, options.signal].filter((s) => s !== undefined));
    const selection = JSON.stringify([operation, model.id, options.backend]);
    try {
      if (!ready.has(selection)) await prepare(operation, model, options.backend, signals);
      signals.throwIfAborted();
      ready.add(selection);
      const reply = parse(await text(await send(OPERATIONS[operation].path, signals, body, type)));
      if (OPERATIONS[operation].complete(reply, model.id)) return reply;
      throw failure("The host returned an incomplete result.", "invalid_response");
    } catch (error) {
      ready.delete(selection); // The app decides whether to call again.
      signals.throwIfAborted(); // Cancelling a reply in progress otherwise looks like a lost connection.
      throw error;
    }
  }

  return {
    async generate(record, prompt, options = {}) {
      const model = select(record);
      if (typeof prompt !== "string" || !prompt.trim()) throw new TypeError("Pass a nonblank prompt.");
      const body = JSON.stringify({ model: model.id, prompt, stream: false, backend: options.backend });
      return infer("generation", model, options, body);
    },
    async transcribe(record, recording, options = {}) {
      const model = select(record);
      if (!recording?.size && !recording?.byteLength) throw new TypeError("Pass a nonempty Blob or audio bytes.");
      const form = new FormData();
      form.set("model", model.id);
      for (const name of ["backend", "language"]) if (options[name]) form.set(name, options[name]);
      form.set("file", new Blob([recording]));
      const encoded = new Response(form);
      const body = Buffer.from(await encoded.arrayBuffer());
      return infer("transcription", model, options, body, encoded.headers.get("Content-Type"));
    },
  };
}

if (import.meta.main) {
  const args = process.argv.slice(2);
  const [address, method, file, input] = args;
  if (args.length !== 4 || !["transcribe", "generate"].includes(method) || !input) {
    console.error("Usage: node client.mjs ADDRESS transcribe|generate RECORD.json RECORDING|PROMPT");
    process.exit(2);
  }
  const onState = (state) => console.error(state === "awaiting_approval" ? "Approve the download in BouBou." : state);
  try {
    const client = createClient(address, { key: process.env.BOUBOU_KEY, onState });
    const content = method === "transcribe" ? await readFile(input) : input;
    const reply = await client[method](JSON.parse(await readFile(file, "utf8")), content);
    console.log(reply.text ?? reply.response);
    if (reply.done_reason === "length") console.error("The reply reached its length limit.");
  } catch (error) {
    console.error(`${error.code ?? error.name}: ${error.message}`);
    process.exitCode = 1;
  }
}
