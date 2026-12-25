import { test, mock } from "node:test";
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const directory = mkdtempSync(join(tmpdir(), "stadesk-viewer-"));
let compiled;
try {
  const compiler = "node_modules/typescript/bin/tsc";
  const flags = ["--ignoreConfig", "--target", "es2022", "--module", "esnext", "--skipLibCheck"];
  execFileSync(process.execPath, [compiler, ...flags, "--outDir", directory, "src/video.ts"]);
  compiled = readFileSync(join(directory, "video.js")).toString("base64");
} finally {
  rmSync(directory, { recursive: true });
}
const { StreamPlayer, parseStreamMessage } = await import("data:text/javascript;base64," + compiled);

let clock = 0;

function setup(options = {}) {
  clock = 0;
  mock.timers.reset();
  mock.timers.enable({ apis: ["setInterval"] });
  mock.method(performance, "now", () => clock);
  const seen = { frames: [], requests: 0, decoders: [], statuses: [], consumed: 0, closedFrames: 0 };
  globalThis.EncodedVideoChunk = class {
    constructor(fields) {
      Object.assign(this, fields);
    }
  };
  globalThis.VideoDecoder = class {
    static async isConfigSupported() {
      return { supported: options.supported ?? true };
    }
    constructor(callbacks) {
      this.callbacks = callbacks;
      this.queue = [];
      seen.decoders.push(this);
    }
    get decodeQueueSize() {
      return this.queue.length;
    }
    configure() {
      this.state = "configured";
    }
    decode(chunk) {
      this.queue.push(chunk);
      if (!options.manual) {
        this.release();
      }
    }
    release() {
      const chunk = this.queue.shift();
      this.callbacks.output({ timestamp: chunk.timestamp, close: () => (seen.closedFrames += 1) });
    }
    close() {
      this.state = "closed";
    }
  };
  const canvas = { getContext: () => ({ drawImage: (frame) => seen.frames.push(frame.timestamp / 1000) }) };
  const player = new StreamPlayer(canvas, {
    status: (status) => seen.statuses.push(status),
    needKeyframe: () => (seen.requests += 1),
    consumed: (packets) => (seen.consumed += packets),
  });
  const send = (time, keyframe = false, size = 1) => {
    const bytes = new Uint8Array(10 + size);
    bytes.set([1, Number(keyframe)]);
    new DataView(bytes.buffer).setBigInt64(2, BigInt(time));
    const message = parseStreamMessage(bytes.buffer);
    player.packet(message.keyframe, message.timestampMs, message.data);
  };
  const advance = (milliseconds) => {
    for (let elapsed = 0; elapsed < milliseconds; elapsed += 100) {
      clock += 100;
      mock.timers.tick(100);
    }
  };
  return { player, seen, send, advance };
}

test("a keyframe that arrives while the decoder is being chosen is drawn", async () => {
  const { player, seen, send } = setup();
  const ready = player.start(1920, 1080);
  send(1, true);
  send(2);
  send(3);
  await ready;
  send(4);
  assert.deepEqual(seen.frames, [1, 2, 3, 4]);
  assert.equal(seen.consumed, 5);
  player.close();
});

test("a restart while starting discards packets of the previous size", async () => {
  const { player, seen, send } = setup();
  const first = player.start(1280, 720);
  send(1, true);
  const second = player.start(1920, 1080);
  send(2, true);
  await Promise.all([first, second]);
  assert.deepEqual(seen.frames, [2]);
  player.close();
});

test("closing during start creates no decoder and stops the timer", async () => {
  const { player, seen, send, advance } = setup();
  const ready = player.start(1280, 720);
  send(1, true);
  player.close();
  await ready;
  advance(20000);
  assert.equal(seen.decoders.length, 0);
  assert.equal(seen.requests, 0);
  assert.deepEqual(seen.statuses, []);
});

test("a lost keyframe on a still desktop is requested again without further packets", async () => {
  const { player, seen, send, advance } = setup();
  await player.start(1920, 1080);
  advance(20000);
  assert.ok(seen.requests >= 3 && seen.requests <= 6, `requests ${seen.requests}`);
  assert.deepEqual(seen.statuses, ["slow"]);
  send(9, true);
  assert.deepEqual(seen.frames, [9]);
  assert.deepEqual(seen.statuses, ["slow", "playing"]);
  const settled = seen.requests;
  advance(60000);
  assert.equal(seen.requests, settled);
  player.close();
});

test("delta frames without a keyframe are never decoded and requests are limited", async () => {
  const { player, seen, send, advance } = setup();
  await player.start(1920, 1080);
  for (let time = 1; time < 300; time += 1) {
    send(time);
  }
  assert.equal(seen.requests, 0);
  advance(1500);
  assert.equal(seen.requests, 1);
  send(300, true);
  send(301);
  assert.deepEqual(seen.frames, [300, 301]);
  player.close();
});

test("an overflowing start buffer is dropped whole and recovers at a keyframe", async () => {
  const { player, seen, send } = setup();
  const ready = player.start(1920, 1080);
  send(1, true);
  for (let time = 2; time < 200; time += 1) {
    send(time);
  }
  await ready;
  assert.deepEqual(seen.frames, []);
  send(200, true);
  assert.deepEqual(seen.frames, [200]);
  player.close();
});

test("the start buffer is bounded by bytes", async () => {
  const { player, seen, send } = setup();
  const ready = player.start(1920, 1080);
  send(1, true, 10 * 1024 * 1024);
  send(2, false, 10 * 1024 * 1024);
  await ready;
  assert.deepEqual(seen.frames, []);
  player.close();
});

test("callbacks of an old decoder cannot touch the next stream", async () => {
  const { player, seen, send } = setup();
  await player.start(1920, 1080);
  send(1, true);
  await player.start(1280, 720);
  seen.decoders[0].callbacks.error();
  seen.decoders[0].callbacks.output({ timestamp: 0, close: () => (seen.closedFrames += 1) });
  send(3, true);
  assert.equal(seen.requests, 0);
  assert.deepEqual(seen.frames, [1, 3]);
  assert.equal(seen.closedFrames, 3);
  player.close();
});

test("packets are acknowledged only while the decoder keeps up", async () => {
  const { player, seen, send } = setup({ manual: true });
  await player.start(1920, 1080);
  assert.equal(seen.consumed, 1);
  send(1, true);
  for (let time = 2; time <= 10; time += 1) {
    send(time);
  }
  assert.equal(seen.consumed, 5);
  while (seen.decoders[0].queue.length > 0) {
    seen.decoders[0].release();
  }
  assert.equal(seen.consumed, 11);
  assert.equal(seen.frames.length, 10);
  player.close();
});

test("a decoder that stays silent is replaced and a keyframe is requested", async () => {
  const { player, seen, send, advance } = setup({ manual: true });
  await player.start(1920, 1080);
  send(1, true);
  advance(3500);
  assert.equal(seen.decoders[0].state, "closed");
  assert.equal(seen.requests, 1);
  send(2, true);
  seen.decoders[1].release();
  assert.deepEqual(seen.frames, [2]);
  player.close();
});

test("repeated decoder failures are reported and playback can still recover", async () => {
  const { player, seen, send } = setup({ manual: true });
  await player.start(1920, 1080);
  for (let attempt = 0; attempt < 5; attempt += 1) {
    send(attempt, true);
    seen.decoders.at(-1).callbacks.error();
  }
  assert.deepEqual(seen.statuses, ["undecodable"]);
  send(9, true);
  seen.decoders.at(-1).release();
  assert.deepEqual(seen.statuses, ["undecodable", "playing"]);
  player.close();
});

test("a missing decoder is reported and packets are still acknowledged", async () => {
  const { player, seen, send, advance } = setup({ supported: false });
  await player.start(1920, 1080);
  send(1, true);
  advance(20000);
  assert.deepEqual(seen.statuses, ["unsupported"]);
  assert.equal(seen.consumed, 2);
  assert.equal(seen.requests, 0);
  player.close();
});
