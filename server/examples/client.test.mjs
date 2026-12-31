import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { createHash } from "node:crypto";
import { once } from "node:events";
import { writeFileSync } from "node:fs";
import { mkdir, mkdtemp, readFile, rename, rm, writeFile } from "node:fs/promises";
import https from "node:https";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { buffer } from "node:stream/consumers";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";
import { createClient } from "./client.mjs";

const pin = `bb1.${Buffer.from('{"reader":"test"}').toString("base64url")}`;
const record = { id: `bd1.${createHash("sha256").update(pin).digest("base64url")}`, pin };
const audio = Buffer.from("RIFF private audio");
const CAPABILITIES = "/v1/capabilities";
const PREPARE = "/v1/models/prepare";
const CHECK = "/v1/models/check";
const GENERATE = "/api/generate";
const TRANSCRIBE = "/v1/audio/transcriptions";
const desktop = {
  object: "boubou.capabilities", service: "boubou", api_version: 3, model_pins: ["bb1"],
  generation: { path: GENERATE }, transcription: {}, prepare: PREPARE,
};
const standalone = { ...desktop, prepare: undefined, check: CHECK };
const answer = { model: record.id, response: "Mass attracts.", done: true, done_reason: "stop" };
const refusal = (code) => ({ error: { code, message: code } });
const localKey = "a".repeat(32);

async function identity(dir) {
  const key = join(dir, "test-key.pem");
  const cert = join(dir, "127.0.0.1/certificate.pem");
  await mkdir(join(dir, "127.0.0.1"), { recursive: true });
  await promisify(execFile)("openssl", [
    "req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1", "-nodes",
    "-subj", "/CN=localhost", "-addext", "subjectAltName=IP:127.0.0.1", "-keyout", key, "-out", cert,
  ]);
  return { key: await readFile(key), cert: await readFile(cert) };
}

// Each route answers [status, body, headers] or handles the response itself.
async function host(t, routes) {
  const home = await mkdtemp(join(tmpdir(), "boubou-client-"));
  t.after(() => rm(home, { recursive: true }));
  process.env.BOUBOU_HOME = home;
  const dir = join(home, "serve");
  const tls = await identity(dir);
  await writeFile(join(dir, "key"), localKey, { mode: 0o600 });
  const seen = [];
  const replies = {
    [CAPABILITIES]: [200, desktop],
    [PREPARE]: [200, '{"state":"awaiting_approval"}\n{"state":"prepared"}\n'],
    [CHECK]: [200, { status: "ready" }],
    [GENERATE]: [200, answer],
    [TRANSCRIBE]: [200, { text: "Hello." }],
    ...routes,
  };
  const server = https.createServer(tls, async (request, response) => {
    seen.push({ path: request.url, headers: request.headers, body: (await buffer(request)).toString() });
    if (request.url === PREPARE) response.setHeader("Content-Type", "application/x-ndjson;approval=1");
    const reply = replies[request.url] ?? [404, ""];
    if (typeof reply === "function") return reply(response);
    const [status, body, headers] = reply;
    response.writeHead(status, headers).end(typeof body === "string" ? body : JSON.stringify(body));
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  t.after(() => {
    server.closeAllConnections();
    server.close();
  });
  const paths = () => seen.splice(0).map(({ path }) => path);
  return { address: `https://127.0.0.1:${server.address().port}/v1`, dir, server, replies, seen, paths };
}

test("default discovery pins trust, rejects foreign records and prepares again on rotation", async (t) => {
  const { dir, server, seen, paths, replies } = await host(t);
  const local = {
    version: 1, url: "https://127.0.0.1:2682", certificate: "127.0.0.1/certificate.pem",
    key: "key", default_serve: true, listener: "0".repeat(32),
  };
  // Exercise the installed record without binding or reaching the user's default port.
  const request = https.request;
  let handoff = false;
  t.mock.method(https, "request", (url, ...args) => {
    assert.equal(url.origin, local.url);
    if (handoff && url.pathname === GENERATE) {
      handoff = false;
      local.listener = "3".repeat(32);
      writeFileSync(connection, JSON.stringify(local));
    }
    url.port = server.address().port;
    return request(url, ...args);
  });
  const client = createClient();
  const connection = join(dir, "connection.json");
  await writeFile(connection, "{");
  await assert.rejects(client.generate(record, "Hi"), /Invalid BouBou connection record/);
  for (const bad of [{ version: 2 }, { listener: "" }, { listener: undefined },
    { default_serve: "false" }, { url: "https://example.com" }, { url: "https://127.0.0.1:2683" },
    { key: "../secret" }, { certificate: "/other.pem" }, { private_key: "unused" }]) {
    await writeFile(connection, JSON.stringify({ ...local, ...bad }));
    await assert.rejects(client.generate(record, "Hi"), /Invalid BouBou connection record/);
  }
  assert.deepEqual(paths(), []);
  await writeFile(connection, JSON.stringify(local));
  await client.generate(record, "Hi");
  assert.deepEqual(paths(), [CAPABILITIES, PREPARE, GENERATE]);

  // The account key, certificate and default launch options all survive a handoff.
  local.listener = "1".repeat(32);
  await writeFile(connection, JSON.stringify(local));
  replies[CAPABILITIES] = [200, standalone];
  replies[CHECK] = [503, refusal("missing_files")];
  await assert.rejects(client.generate(record, "Wait"), { code: "missing_files" });
  assert.deepEqual(paths(), [CAPABILITIES, CHECK]);
  replies[CHECK] = [200, { status: "ready" }];
  await client.generate(record, "Try again");
  await client.generate(record, "Warm");
  assert.deepEqual(paths(), [CAPABILITIES, CHECK, GENERATE, GENERATE]);

  local.listener = "2".repeat(32);
  await writeFile(connection, JSON.stringify(local));
  replies[CAPABILITIES] = [200, desktop];
  await client.generate(record, "Back to Desktop");
  assert.deepEqual(paths(), [CAPABILITIES, PREPARE, GENERATE]);

  handoff = true;
  await assert.rejects(client.generate(record, "Do not replay"), { code: "host_changed" });
  assert.deepEqual(paths(), []);
  await client.generate(record, "New call");
  assert.deepEqual(paths(), [CAPABILITIES, PREPARE, GENERATE]);

  const nextKey = "b".repeat(64);
  await writeFile(connection, JSON.stringify({ ...local, default_serve: false }));
  await writeFile(join(dir, "key"), nextKey + "\n");
  await client.generate(record, "Again");
  assert.ok(seen.every(({ headers }) => headers.authorization === `Bearer ${nextKey}`));
  assert.deepEqual(paths(), [CAPABILITIES, PREPARE, GENERATE]);

  const next = await identity(dir);
  await assert.rejects(client.generate(record, "Untrusted"), { code: "DEPTH_ZERO_SELF_SIGNED_CERT" });
  assert.deepEqual(paths(), []);
  server.setSecureContext(next);
  await client.generate(record, "Hi");
  assert.deepEqual(paths(), [CAPABILITIES, PREPARE, GENERATE]);
});

test("the installed account location works without BOUBOU_HOME", async (t) => {
  const { address, dir, paths } = await host(t);
  const root = process.env.BOUBOU_HOME;
  const env = { ...process.env, HOME: root, LOCALAPPDATA: root };
  delete env.BOUBOU_HOME;
  const run = () => promisify(execFile)(process.execPath,
    [fileURLToPath(new URL("client.mjs", import.meta.url)), address, "generate", "@model.json", "Hi"], { cwd: root, env });
  await writeFile(join(root, "model.json"), JSON.stringify(record));
  const data = join(root, process.platform === "win32" ? "BouBou" : ".boubou");
  await mkdir(data, { recursive: true });
  await rename(dir, join(data, "serve"));
  assert.deepEqual(paths(), []);
  await run();
  assert.deepEqual(paths(), [CAPABILITIES, PREPARE, GENERATE]);
});

test("Desktop receives the pin once and content carries only the ID", async (t) => {
  const { address, seen } = await host(t);
  const client = createClient(address, { key: "remote-only" });
  assert.equal((await client.transcribe(record, audio, { language: "en" })).text, "Hello.");
  assert.deepEqual(await client.generate(record, "Explain gravity", { backend: "metal" }), answer);
  await client.generate(record, "Again", { backend: "metal" });

  assert.deepEqual(seen.map(({ path }) => path),
    [CAPABILITIES, PREPARE, TRANSCRIBE, CAPABILITIES, PREPARE, GENERATE, GENERATE]);
  assert.ok(seen.every(({ headers }) => headers.authorization === `Bearer ${localKey}`));
  assert.deepEqual(JSON.parse(seen[1].body), { operation: "transcription", model: pin });
  assert.deepEqual(JSON.parse(seen[4].body), { operation: "generation", model: pin, backend: "metal" });
  assert.match(seen[2].headers["content-type"], /^multipart\/form-data; boundary=/);
  for (const part of [record.id, "en", audio.toString()]) assert.ok(seen[2].body.includes(`\r\n\r\n${part}\r\n`));
  assert.ok(!seen[2].body.includes(pin));
  assert.deepEqual(JSON.parse(seen[5].body),
    { model: record.id, prompt: "Explain gravity", stream: false, backend: "metal" });
});

test("a standalone check gates the upload and never receives the pin", async (t) => {
  const { address, replies, seen, paths } = await host(t, {
    [CAPABILITIES]: [200, standalone],
    [CHECK]: [503, refusal("missing_files")],
  });
  const client = createClient(address);
  await assert.rejects(client.transcribe(record, audio), { code: "missing_files", status: 503 });
  assert.deepEqual(JSON.parse(seen[1].body), { operation: "transcription", model: record.id });
  assert.deepEqual(paths(), [CAPABILITIES, CHECK]);
  for (const reply of [{ status: "unknown" }, { status: "ready", error: {} }, [{ status: "ready" }], "ready", ""]) {
    replies[CHECK] = [200, reply];
    await assert.rejects(client.transcribe(record, audio), { code: "invalid_response" });
    assert.deepEqual(paths(), [CAPABILITIES, CHECK]);
  }
  replies[CHECK] = [200, { status: "ready" }];
  await client.transcribe(record, audio);
  assert.deepEqual(paths(), [CAPABILITIES, CHECK, TRANSCRIBE]);
});

test("opening the Linux panel switches from a saved ID to its pin on the same listener", async (t) => {
  const { address, replies, seen, paths } = await host(t, {
    [CAPABILITIES]: [200, standalone],
    [CHECK]: [503, refusal("missing_files")],
  });
  const client = createClient(address);
  await assert.rejects(client.transcribe(record, audio), { code: "missing_files" });
  assert.deepEqual(paths(), [CAPABILITIES, CHECK]);
  replies[CAPABILITIES] = [200, desktop];
  await client.transcribe(record, audio);
  assert.equal(JSON.parse(seen[1].body).model, record.pin);
  assert.deepEqual(paths(), [CAPABILITIES, PREPARE, TRANSCRIBE]);
});

test("each call captures its backend and cancellation signal once", async (t) => {
  const { address, seen, paths } = await host(t, { [CAPABILITIES]: [200, standalone] });
  const client = createClient(address);
  const controller = new AbortController();
  const options = { signal: controller.signal, backend: "whisper.cpp" };
  const cancelled = client.transcribe(record, audio, options);
  controller.abort();
  options.signal = new AbortController().signal;
  await assert.rejects(cancelled, { name: "AbortError" });
  assert.deepEqual(paths(), []);

  const inherited = Object.create({ signal: controller.signal });
  await assert.rejects(client.transcribe(record, audio, inherited), { name: "AbortError" });
  await assert.rejects(client.transcribe(record, audio, null), TypeError);
  assert.deepEqual(paths(), []);

  const next = client.transcribe(record, audio, options);
  options.backend = "onnxruntime";
  await next;
  assert.equal(JSON.parse(seen[1].body).backend, "whisper.cpp");
  assert.ok(seen[2].body.includes("\r\n\r\nwhisper.cpp\r\n"));
  assert.deepEqual(paths(), [CAPABILITIES, CHECK, TRANSCRIBE]);

  let reads = 0;
  await client.generate(record, "Hi", { get backend() { return ++reads === 1 ? "cpu" : "metal"; } });
  assert.equal(JSON.parse(seen[1].body).backend, "cpu");
  assert.equal(JSON.parse(seen[2].body).backend, "cpu");
});

test("check encoded request sizes before consent and on warm calls", async (t) => {
  const { address, paths } = await host(t, {
    [CAPABILITIES]: [200, { ...desktop, transcription: { max_file_bytes: audio.length } }],
  });
  const client = createClient(address);
  const template = JSON.stringify({ model: record.id, prompt: "雪", stream: false });
  const prompt = "雪" + "a".repeat(64 * 1024 - Buffer.byteLength(template));
  await assert.rejects(client.generate(record, prompt + "a"), { code: "body_too_large" });
  assert.deepEqual(paths(), []);
  await client.generate(record, prompt);
  assert.deepEqual(paths(), [CAPABILITIES, PREPARE, GENERATE]);

  const tooLong = Buffer.alloc(audio.length + 1);
  await assert.rejects(client.transcribe(record, tooLong), { code: "file_too_large" });
  assert.deepEqual(paths(), [CAPABILITIES]);
  await client.transcribe(record, audio);
  assert.deepEqual(paths(), [CAPABILITIES, PREPARE, TRANSCRIBE]);
  await assert.rejects(client.transcribe(record, tooLong), { code: "file_too_large" });
  assert.deepEqual(paths(), []);
});

test("recording limits apply to the selected bytes, including shared buffers", async (t) => {
  const { address, seen, paths } = await host(t, {
    [CAPABILITIES]: [200, { ...standalone, transcription: { max_file_bytes: audio.length } }],
  });
  const client = createClient(address);
  await assert.rejects(client.transcribe(record, new ArrayBuffer(25 * 1024 * 1024 + 1)), { code: "file_too_large" });
  assert.deepEqual(paths(), []);
  const shared = new SharedArrayBuffer(audio.length);
  new Uint8Array(shared).set(audio);
  const padded = Buffer.concat([Buffer.from("x"), audio, Buffer.from("x")]);
  const view = new DataView(padded.buffer, padded.byteOffset + 1, audio.length);
  for (const bytes of [shared, view]) {
    await client.transcribe(record, bytes);
    assert.ok(seen.at(-1).body.includes(`\r\n\r\n${audio}\r\n`));
  }
  assert.deepEqual(paths(), [CAPABILITIES, CHECK, TRANSCRIBE, TRANSCRIBE]);
});

test("an incompatible host never receives the record", async (t) => {
  const { address, replies, paths } = await host(t);
  for (const change of [
    { service: undefined }, { object: "other" }, { api_version: 2 },
    { model_pins: undefined }, { model_pins: ["bb2"] },
    { generation: null }, { generation: [] }, { generation: {} }, { generation: true }, { generation: { path: "/other" } },
    { prepare: undefined }, { prepare: false }, { check: CHECK },
    { prepare: "/v1/models/../prepare" }, { prepare: "https://example.com/v1/models/prepare" },
  ]) {
    replies[CAPABILITIES] = [200, { ...desktop, ...change }];
    await assert.rejects(createClient(address).generate(record, "Hi"), { code: "incompatible_host" });
    assert.deepEqual(paths(), [CAPABILITIES], JSON.stringify(change));
  }
  replies[CAPABILITIES] = [200, "<html>Another app</html>"];
  await assert.rejects(createClient(address).generate(record, "Hi"), { code: "invalid_response" });
  assert.deepEqual(paths(), [CAPABILITIES]);
});

test("only a complete prepared outcome allows an upload", async (t) => {
  const { address, replies, paths } = await host(t);
  for (const [reply, code] of [
    [[200, '{"state":"cancelled","code":"cancelled"}\n'], "cancelled"],
    [[200, '{"state":"waiting"}\n{"state":"failed","code":"verification_failed"}\n'], "verification_failed"],
    [[200, '{"state":"downloading"}\n'], "invalid_response"],
    [[200, '{"state":"cancelled","code":"cancelled"}\n{"state":"prepared"}\n'], "cancelled"],
    [[200, '{"state":"prepared"}\n{"state":"prepared"}\n'], "invalid_response"],
    [[200, 'broken\n{"state":"prepared"}\n'], "invalid_response"],
    [[200, '{"state":"prepared","code":"download_failed"}\n'], "invalid_response"],
    [[200, '{"state":"waiting"}\n{"state":"prepared"}'], "invalid_response"],
    [[200, '{"state":"prepared"}\n', { "Content-Type": "application/json" }], "incompatible_host"],
    [[200, '{"state":"waiting"}\n{"state":"prepared"}\n', { "Content-Type": "application/x-ndjson" }], "incompatible_host"],
    [[200, ""], "invalid_response"],
    [[200, "<html>\n</html>\n"], "invalid_response"],
    [[503, refusal("runner_unavailable")], "runner_unavailable"],
    [(response) => response.write('{"state":"prepared"}\n', () => response.destroy()), "ECONNRESET"],
  ]) {
    replies[PREPARE] = reply;
    await assert.rejects(createClient(address).transcribe(record, audio), { code });
    assert.deepEqual(paths(), [CAPABILITIES, PREPARE]);
  }
});

test("a failed upload is sent once and the next call prepares again", async (t) => {
  const { address, replies, paths } = await host(t);
  const client = createClient(address);
  await client.generate(record, "Warm up");
  paths();
  for (const [reply, expected] of [
    [[503, refusal("missing_files")], { code: "missing_files", status: 503 }],
    [[400, refusal("unsupported_model")], { code: "unsupported_model", status: 400 }],
    [[421, "Misdirected"], { message: "HTTP 421", status: 421 }],
    [[307, "", { Location: "/other" }], { status: 307 }],
    [(response) => response.destroy(), { code: "ECONNRESET" }],
    [[200, { ...answer, response: " " }], { code: "invalid_response" }],
    [[200, { ...answer, model: "another-model" }], { code: "invalid_response" }],
    [[200, { ...answer, done: false }], { code: "invalid_response" }],
    [[200, `${JSON.stringify({ ...answer, done: false })}\n${JSON.stringify(answer)}\n`], { code: "invalid_response" }],
  ]) {
    replies[GENERATE] = reply;
    await assert.rejects(client.generate(record, "Hi"), expected);
    assert.deepEqual(paths(), [GENERATE]);
    replies[GENERATE] = [200, answer];
    await client.generate(record, "Hi");
    assert.deepEqual(paths(), [CAPABILITIES, PREPARE, GENERATE]);
  }
});

test("each new state is reported and either signal stops preparation before the upload", { timeout: 5000 }, async (t) => {
  for (const scope of ["client", "call"]) {
    const controller = new AbortController();
    const { signal } = controller;
    const { address, seen, paths } = await host(t, {
      [PREPARE]: (response) => {
        response.write('{"state":"waiting"}\n');
        setTimeout(() => response.write('{"state":"waiting"}\n{"state":"awaiting_approval"}\n'), 50);
      },
    });
    const states = [];
    const onState = (state) => {
      states.push(state);
      if (state === "awaiting_approval") controller.abort();
    };
    const client = createClient(address, scope === "client" ? { signal, onState } : { onState });
    await assert.rejects(client.generate(record, "Hi", scope === "call" ? { signal } : {}), { name: "AbortError" });
    assert.deepEqual(states, ["waiting", "awaiting_approval"]);
    assert.equal(seen[1].headers.accept, "application/x-ndjson;approval=1");
    assert.deepEqual(paths(), [CAPABILITIES, PREPARE]);
  }
});

test("aborting in a state callback discards later states in the same chunk", async (t) => {
  const { address, paths } = await host(t);
  const controller = new AbortController();
  const states = [];
  const client = createClient(address, {
    signal: controller.signal,
    onState(state) { states.push(state); controller.abort(); },
  });
  await assert.rejects(client.generate(record, "Hi"), { name: "AbortError" });
  assert.deepEqual(states, ["awaiting_approval"]);
  assert.deepEqual(paths(), [CAPABILITIES, PREPARE]);
});

test("invalid options never reuse a ready selection or upload content", async (t) => {
  const { address, paths } = await host(t);
  const client = createClient(address);
  await client.generate(record, "Warm up");
  await client.transcribe(record, audio);
  paths();
  for (const bad of [null, "", false, 0, [], " "]) {
    await assert.rejects(client.generate(record, "Hi", { backend: bad }), TypeError);
    await assert.rejects(client.transcribe(record, audio, { backend: bad }), TypeError);
    await assert.rejects(client.transcribe(record, audio, { language: bad }), TypeError);
  }
  await assert.rejects(client.generate(record, "Hi", { language: "en" }), TypeError);
  await assert.rejects(client.generate(record, "Hi", { temperature: 0 }), TypeError);
  await assert.rejects(client.transcribe(record, audio, { signal: false }), TypeError);
  await assert.rejects(createClient(address, { signal: null }).generate(record, "Hi"), TypeError);
  assert.deepEqual(paths(), []);
});

test("cancelling a reply in progress reports the cancellation", async (t) => {
  const { address } = await host(t, { [GENERATE]: (response) => response.write('{"response":') });
  const signal = AbortSignal.timeout(200);
  await assert.rejects(createClient(address).generate(record, "Hi", { signal }), { name: "TimeoutError" });
});

test("invalid local input makes no request", async (t) => {
  const { address, seen } = await host(t);
  for (const bad of ["http://127.0.0.1:2682", "http://[::1]:2682", "https://127.1:2682", "https://127.0.0.1:0",
    "https://localhost:2682", "https://[::1]:2682", "https://127.0.0.2:2682",
    "http://192.168.1.20:2682", "http://127.example.com", "ftp://localhost",
    "https://user@example.com", "https://example.com/other", "https://example.com/?key=secret"]) {
    assert.throws(() => createClient(bad, { key: "remote-only" }), TypeError, bad);
  }
  for (const key of [undefined, "", " ", "one two", "with\nnewline", 123]) {
    assert.throws(() => createClient("https://example.com/v1/", { key }), TypeError);
  }
  createClient("https://example.com/v1/", { key: "remote-only" });
  const client = createClient(address);
  for (const bad of [null, "", pin, record.id, " " + pin, "@model.json", "./model.json", { ...record, pin: `${pin}A` }, { ...record, id: "bd1.other" }]) {
    await assert.rejects(client.generate(bad, "Hi"), TypeError);
  }
  await assert.rejects(client.generate(record, " "), TypeError);
  for (const bad of [Buffer.alloc(0), "sample.wav"]) await assert.rejects(client.transcribe(record, bad), TypeError);
  assert.deepEqual(seen, []);
});

test("the example runs from a terminal", async (t) => {
  const { address, replies, seen, paths } = await host(t);
  const folder = await mkdtemp(join(tmpdir(), "boubou-example-"));
  t.after(() => rm(folder, { recursive: true }));
  const files = {
    "model.json": JSON.stringify(record),
    "sample.wav": audio,
    "broken.json": "{",
    "name.json": '"qwen3.5:2b"',
    "changed.json": JSON.stringify({ ...record, pin: `${pin}A` }),
  };
  await Promise.all(Object.entries(files).map(([name, content]) => writeFile(join(folder, name), content)));
  const run = (...args) => promisify(execFile)(process.execPath,
    [fileURLToPath(new URL("client.mjs", import.meta.url)), address, ...args], { cwd: folder });
  await assert.rejects(run("generate", "@model.json", "Explain", "gravity"), { code: 2, stderr: /^Usage: / });
  await assert.rejects(run("chat", "@model.json", "Hi"), { code: 2, stderr: /^Usage: / });
  assert.deepEqual(seen, []);

  for (const [method, input, route, output, alias] of [
    ["transcribe", "sample.wav", TRANSCRIBE, "Hello.\n", "whisper"],
    ["generate", "@model.json", GENERATE, "Mass attracts.\n", "qwen3.5:2b"], // The prompt stays literal.
  ]) {
    for (const [model, setup, id] of [[alias, alias, alias], ["@model.json", pin, record.id]]) {
      replies[GENERATE] = [200, { ...answer, model: id }];
      assert.equal((await run(method, model, input)).stdout, output);
      assert.equal(JSON.parse(seen[1].body).model, setup);
      const { body } = seen[2];
      if (method === "generate") assert.deepEqual(JSON.parse(body), { model: id, prompt: input, stream: false });
      else for (const part of [id, audio]) assert.ok(body.includes(`\r\n\r\n${part}\r\n`));
      assert.deepEqual(paths(), [CAPABILITIES, PREPARE, route]);
    }
  }

  await assert.rejects(run("generate", "model.json", "Hi"), { code: 1, stderr: /Use @file\.json/ });
  assert.deepEqual(paths(), []);
  for (const model of ["@", "@missing.json", "@broken.json", "@name.json", "@changed.json"]) {
    await assert.rejects(run("generate", model, "Hi"), { code: 1 }, model);
    assert.deepEqual(paths(), [], model);
  }
  replies[GENERATE] = [503, refusal("missing_files")];
  await assert.rejects(run("generate", "@model.json", "Hi"), { code: 1, stderr: /^Approve the download in BouBou\.\nprepared\nmissing_files: missing_files\n$/ });
});
