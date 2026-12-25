const STREAM_START = 0;
const STREAM_PACKET = 1;
const VP9_LEVELS = ["41", "51", "61", "10"];
const MAX_PENDING_PACKETS = 60;
const MAX_PENDING_BYTES = 16 * 1024 * 1024;
const MAX_DECODE_BACKLOG = 4;
const TICK_MS = 500;
const FIRST_RETRY_MS = 1000;
const LAST_RETRY_MS = 8000;
const SILENT_DECODER_MS = 3000;
const SLOW_START_MS = 8000;
const DECODER_FAILURE_LIMIT = 5;

export type StreamMessage =
  | { kind: "start"; width: number; height: number }
  | { kind: "packet"; keyframe: boolean; timestampMs: number; data: Uint8Array };

export function parseStreamMessage(buffer: ArrayBuffer): StreamMessage | null {
  const view = new DataView(buffer);
  if (view.byteLength < 1) {
    return null;
  }
  const kind = view.getUint8(0);
  if (kind === STREAM_START && view.byteLength === 9) {
    return { kind: "start", width: view.getUint32(1), height: view.getUint32(5) };
  }
  if (kind === STREAM_PACKET && view.byteLength >= 10) {
    const keyframe = view.getUint8(1) === 1;
    const timestampMs = Number(view.getBigInt64(2));
    return { kind: "packet", keyframe, timestampMs, data: new Uint8Array(buffer, 10) };
  }
  return null;
}

export type PlayerStatus = "waiting" | "slow" | "playing" | "unsupported" | "undecodable";

export type PlayerHandlers = {
  status: (status: PlayerStatus) => void;
  needKeyframe: () => void;
  consumed: (packets: number) => void;
};

type PendingPacket = { keyframe: boolean; timestampMs: number; data: Uint8Array };

async function supportedConfig(width: number, height: number): Promise<VideoDecoderConfig | null> {
  if (typeof VideoDecoder === "undefined") {
    return null;
  }
  for (const level of VP9_LEVELS) {
    const config: VideoDecoderConfig = {
      codec: `vp09.00.${level}.08`,
      codedWidth: width,
      codedHeight: height,
      optimizeForLatency: true,
    };
    try {
      const result = await VideoDecoder.isConfigSupported(config);
      if (result.supported) {
        return config;
      }
    } catch {
      continue;
    }
  }
  return null;
}

export class StreamPlayer {
  private decoder: VideoDecoder | null = null;
  private config: VideoDecoderConfig | null = null;
  private generation = 0;
  private pending: PendingPacket[] | null = null;
  private pendingBytes = 0;
  private needsKeyframe = true;
  private retryDelay = FIRST_RETRY_MS;
  private retryAt = 0;
  private waitingSince = 0;
  private undecodedSince: number | null = null;
  private failures = 0;
  private unacknowledged = 0;
  private timer: ReturnType<typeof setInterval> | null = null;
  private status: PlayerStatus = "waiting";

  constructor(
    private readonly canvas: HTMLCanvasElement,
    private readonly handlers: PlayerHandlers,
  ) {
    this.waitingSince = performance.now();
    this.timer = setInterval(() => this.tick(), TICK_MS);
  }

  async start(width: number, height: number): Promise<void> {
    this.release();
    const generation = this.generation;
    const now = performance.now();
    this.pending = [];
    this.failures = 0;
    this.waitingSince = now;
    this.retryDelay = FIRST_RETRY_MS;
    this.retryAt = now + FIRST_RETRY_MS;
    this.acknowledge(1);
    this.setStatus("waiting");
    const config = await supportedConfig(width, height);
    if (generation !== this.generation) {
      return;
    }
    const pending = this.pending ?? [];
    this.pending = null;
    this.pendingBytes = 0;
    if (!config) {
      this.setStatus("unsupported");
      return;
    }
    this.canvas.width = width;
    this.canvas.height = height;
    this.config = config;
    for (const packet of pending) {
      this.decode(packet);
    }
  }

  packet(keyframe: boolean, timestampMs: number, data: Uint8Array): void {
    this.unacknowledged += 1;
    const packet = { keyframe, timestampMs, data };
    if (this.pending) {
      this.hold(packet);
    } else if (this.config) {
      this.decode(packet);
    }
    this.settle();
  }

  close(): void {
    this.release();
    if (this.timer !== null) {
      clearInterval(this.timer);
      this.timer = null;
    }
  }

  private release(): void {
    this.generation += 1;
    this.pending = null;
    this.pendingBytes = 0;
    this.config = null;
    this.needsKeyframe = true;
    this.dropDecoder();
  }

  private dropDecoder(): void {
    const decoder = this.decoder;
    this.decoder = null;
    this.undecodedSince = null;
    if (decoder && decoder.state !== "closed") {
      decoder.close();
    }
  }

  private setStatus(status: PlayerStatus): void {
    if (status !== this.status) {
      this.status = status;
      this.handlers.status(status);
    }
  }

  private acknowledge(packets: number): void {
    if (packets > 0) {
      this.handlers.consumed(packets);
    }
  }

  private settle(): void {
    if (this.decoder && this.decoder.decodeQueueSize > MAX_DECODE_BACKLOG) {
      return;
    }
    const packets = this.unacknowledged;
    this.unacknowledged = 0;
    this.acknowledge(packets);
  }

  private hold(packet: PendingPacket): void {
    if (!this.pending) {
      return;
    }
    if (packet.keyframe) {
      this.pending.length = 0;
      this.pendingBytes = 0;
    } else if (this.pending.length === 0) {
      return;
    }
    const full =
      this.pending.length >= MAX_PENDING_PACKETS || this.pendingBytes + packet.data.byteLength > MAX_PENDING_BYTES;
    if (full) {
      this.pending.length = 0;
      this.pendingBytes = 0;
      return;
    }
    this.pending.push(packet);
    this.pendingBytes += packet.data.byteLength;
  }

  private createDecoder(): VideoDecoder | null {
    const context = this.canvas.getContext("2d");
    if (!context || !this.config) {
      return null;
    }
    const decoder = new VideoDecoder({
      output: (frame) => {
        if (decoder !== this.decoder) {
          frame.close();
          return;
        }
        try {
          context.drawImage(frame, 0, 0, this.canvas.width, this.canvas.height);
        } finally {
          frame.close();
        }
        this.failures = 0;
        this.undecodedSince = decoder.decodeQueueSize > 0 ? performance.now() : null;
        this.retryDelay = FIRST_RETRY_MS;
        this.setStatus("playing");
        this.settle();
      },
      error: () => {
        if (decoder === this.decoder) {
          this.fail();
        }
      },
    });
    decoder.configure(this.config);
    return decoder;
  }

  private decode(packet: PendingPacket): void {
    if (this.needsKeyframe && !packet.keyframe) {
      this.askForKeyframe();
      return;
    }
    try {
      if (!this.decoder || this.decoder.state === "closed") {
        this.decoder = this.createDecoder();
      }
      if (!this.decoder) {
        this.setStatus("unsupported");
        return;
      }
      this.needsKeyframe = false;
      this.undecodedSince ??= performance.now();
      this.decoder.decode(
        new EncodedVideoChunk({
          type: packet.keyframe ? "key" : "delta",
          timestamp: packet.timestampMs * 1000,
          data: packet.data,
        }),
      );
    } catch {
      this.fail();
    }
  }

  private fail(): void {
    this.failures += 1;
    this.needsKeyframe = true;
    this.dropDecoder();
    if (this.failures >= DECODER_FAILURE_LIMIT) {
      this.setStatus("undecodable");
    }
    this.askForKeyframe();
    this.settle();
  }

  private askForKeyframe(): void {
    const now = performance.now();
    if (now < this.retryAt) {
      return;
    }
    this.retryAt = now + this.retryDelay;
    this.retryDelay = Math.min(this.retryDelay * 2, LAST_RETRY_MS);
    this.handlers.needKeyframe();
  }

  private tick(): void {
    const now = performance.now();
    if (this.status === "waiting" && now - this.waitingSince >= SLOW_START_MS) {
      this.setStatus("slow");
    }
    if (this.undecodedSince !== null && now - this.undecodedSince >= SILENT_DECODER_MS) {
      this.fail();
      return;
    }
    if (this.config && this.needsKeyframe) {
      this.askForKeyframe();
    }
  }
}
