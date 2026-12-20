// Decodes one stream of frames and paints it on a canvas of its own.

import {
  ColourMixer,
  ColourPairing,
  TintAssembly,
  colourAvailable,
  matrixOf,
  readTint,
  tintConfig,
  type Chroma,
} from './colour';
import { codecString, parseFrame, type RemoteFrame } from './video';

/** Frames the decoder may hold before we jump ahead to a fresh keyframe. */
const MAX_DECODE_QUEUE = 8;
const KEYFRAME_RETRY_MS = 1000;
/** Less than a refresh of any screen: one picture in that time is enough. */
const MIN_PAINT_GAP_MS = 4;

export class RemotePicture {
  readonly canvas = document.createElement('canvas');
  /** Codec and size, such as "avc1.640033 1920x1080". */
  codec = '';

  private readonly context = this.canvas.getContext('2d', { alpha: false, desynchronized: true });
  private decoder: VideoDecoder | null = null;
  private nextSequence: number | null = null;
  private needKeyframe = true;
  private keyframeAskedAt = 0;
  private latest: VideoFrame | null = null;
  private paintScheduled = false;
  private painted = 0;
  private paintedAt = 0;
  /** The decoder fell behind since the last `tick`. */
  behind = false;
  /** Told after every painted picture, while something records. */
  onFrame: (() => void) | null = null;

  /** Full-resolution colour is asked for, so pictures are kept to combine. */
  private colourOn = false;
  private readonly pairing = new ColourPairing();
  private mixer: ColourMixer | null = null;
  private mixerFailed = false;
  private tintDecoder: VideoDecoder | null = null;
  private tintCodec = '';
  private readonly assembly = new TintAssembly();
  /**
   * What the tint decoder is at. Each is a keyframe, so they come out as they
   * went in; the timestamps do not always (WebKitGTK gave two the same).
   */
  private tintQueue: { sequence: number; half: number }[] = [];
  private tintCount = 0;
  /** Decoder setups by codec and size, and the pictures waiting for one. */
  private readonly tintConfigs = new Map<string, VideoDecoderConfig>();
  private readonly tintWaiting = new Map<string, RemoteFrame[]>();
  /** The picture on screen, kept to be combined with its colour. */
  private held: { sequence: number; frame: VideoFrame } | null = null;
  private tint: ({ sequence: number } & Chroma) | null = null;
  /** Sequence numbers by capture time, as the decoder only hands back that. */
  private readonly sequences = new Map<number, number>();

  constructor(
    private readonly requestKeyframe: () => void,
    private readonly onPainted: () => void,
  ) {}

  /** Whether to keep what colour pictures need. Only with WebGL2. */
  setColour(on: boolean) {
    this.colourOn = on && colourAvailable() && !this.mixerFailed;
    if (!this.colourOn) this.dropColour();
  }

  push(buffer: ArrayBuffer) {
    const frame = parseFrame(buffer);
    if (!frame) return;
    if (frame.colour) {
      this.pushColour(frame);
      return;
    }
    if (this.colourOn) {
      this.pairing.mainArrived(frame.sequence);
      this.sequences.set(frame.captureUs, frame.sequence);
      if (this.sequences.size > 64) this.sequences.delete(this.sequences.keys().next().value ?? 0);
      this.tint = null;
      this.assembly.clear();
    }
    const expected = this.nextSequence;
    this.nextSequence = (frame.sequence + 1) >>> 0;
    if (expected !== null && expected !== frame.sequence) this.needKeyframe = true;
    if (this.decoder && this.decoder.decodeQueueSize > MAX_DECODE_QUEUE) {
      this.needKeyframe = true;
      this.behind = true;
    }
    if (this.needKeyframe && !frame.keyframe) {
      this.askForKeyframe();
      return;
    }
    try {
      if (frame.keyframe) this.prepareDecoder(frame);
      this.decoder?.decode(
        new EncodedVideoChunk({
          type: frame.keyframe ? 'key' : 'delta',
          timestamp: frame.captureUs,
          data: frame.data,
        }),
      );
      this.needKeyframe = false;
    } catch (error) {
      console.error('Remote frame failed to decode:', error);
      this.resetDecoder();
      this.askForKeyframe();
    }
  }

  /**
   * Another stream begins. Frames of the previous one may still arrive; only a
   * keyframe of the new one restarts decoding.
   */
  restart() {
    this.needKeyframe = true;
    this.dropColour();
  }

  /** Call once a second: asks again if needed. Returns the pictures painted. */
  tick(): number {
    if (this.needKeyframe) this.askForKeyframe();
    const { painted } = this;
    this.painted = 0;
    this.behind = false;
    return painted;
  }

  reset() {
    this.dropColour();
    this.mixer?.dispose();
    this.mixer = null;
    this.resetDecoder();
    this.latest?.close();
    this.latest = null;
    this.nextSequence = null;
    this.keyframeAskedAt = 0;
  }

  private pushColour(frame: RemoteFrame) {
    // Only of the newest picture, and only while it is wanted.
    if (!this.colourOn || !frame.keyframe || !this.pairing.colourArrived(frame.sequence)) return;
    if (this.tintDecoder && this.tintDecoder.decodeQueueSize > 2) return;
    try {
      const codec = codecString('h264', frame.data);
      if (!codec) return;
      // A whole colour picture is twice as high as the screen, a half is not.
      const codedHeight = frame.half === 0 ? frame.height * 2 : frame.height;
      const key = `${codec} ${frame.width}x${codedHeight}`;
      const config = this.tintConfigs.get(key);
      if (!config) {
        // Which decoder can give back its luma is found out once.
        const waiting = this.tintWaiting.get(key);
        if (waiting) {
          waiting.push(frame);
          return;
        }
        this.tintWaiting.set(key, [frame]);
        void tintConfig({
          codec,
          codedWidth: frame.width,
          codedHeight,
          optimizeForLatency: true,
        }).then((found) => {
          this.tintConfigs.set(key, found);
          const frames = this.tintWaiting.get(key) ?? [];
          this.tintWaiting.delete(key);
          frames.forEach((f) => this.pushColour(f));
        });
        return;
      }
      if (this.tintDecoder?.state !== 'configured' || key !== this.tintCodec) {
        this.closeTintDecoder();
        const decoder = new VideoDecoder({
          output: (picture) => {
            if (this.tintDecoder === decoder) void this.tintDecoded(picture);
            else picture.close();
          },
          error: () => {
            if (this.tintDecoder === decoder) this.closeTintDecoder();
          },
        });
        decoder.configure(config);
        this.tintDecoder = decoder;
        this.tintCodec = key;
      }
      // Numbered, as timestamps have to rise and the halves come in any order.
      this.tintCount += 1;
      this.tintQueue.push({ sequence: frame.sequence, half: frame.half });
      this.tintDecoder?.decode(
        new EncodedVideoChunk({
          type: 'key',
          timestamp: this.tintCount * 1000,
          data: frame.data,
        }),
      );
    } catch (error) {
      // The main picture is there anyway.
      console.error('Remote colour picture failed to decode:', error);
      this.closeTintDecoder();
    }
  }

  private async tintDecoded(picture: VideoFrame) {
    const part = this.tintQueue.shift();
    if (!part) {
      picture.close();
      return;
    }
    const { sequence, half } = part;
    const decoder = this.tintDecoder;
    try {
      const luma = await readTint(picture);
      if (this.tintDecoder !== decoder) return;
      const chroma = this.assembly.add(sequence, half, luma);
      if (!chroma) return;
      this.tint = { sequence, ...chroma };
      this.combine();
    } catch (error) {
      this.giveUpColour(error);
    } finally {
      picture.close();
    }
  }

  /** The main picture it is, then. */
  private giveUpColour(error: unknown) {
    console.error('Remote colour could not be combined:', error);
    this.mixerFailed = true;
    this.setColour(false);
  }

  /** Paint the colour over the picture, if both are here and belong together. */
  private combine() {
    const { held, tint } = this;
    if (tint?.sequence !== held?.sequence || !held || !tint || !this.pairing.ready()) return;
    this.pairing.spent();
    try {
      this.mixer ??= new ColourMixer();
      const matrix = matrixOf(held.frame.colorSpace.matrix);
      this.mixer.draw(held.frame, tint, matrix);
      const { canvas } = this.mixer;
      if (this.canvas.width !== canvas.width || this.canvas.height !== canvas.height) {
        this.canvas.width = canvas.width;
        this.canvas.height = canvas.height;
      }
      this.context?.drawImage(canvas, 0, 0);
      this.onFrame?.();
    } catch (error) {
      this.giveUpColour(error);
    }
    this.tint = null;
  }

  private closeTintDecoder() {
    const decoder = this.tintDecoder;
    this.tintDecoder = null;
    this.tintQueue = [];
    if (decoder && decoder.state !== 'closed') decoder.close();
  }

  private dropColour() {
    this.closeTintDecoder();
    this.held?.frame.close();
    this.held = null;
    this.tint = null;
    this.assembly.clear();
    this.tintWaiting.clear();
    this.sequences.clear();
    this.pairing.reset();
  }

  private askForKeyframe() {
    const now = performance.now();
    if (now - this.keyframeAskedAt < KEYFRAME_RETRY_MS) return;
    this.keyframeAskedAt = now;
    this.requestKeyframe();
  }

  private prepareDecoder(frame: RemoteFrame) {
    const codec = codecString(frame.codec, frame.data);
    if (!codec) throw new Error('keyframe without parameter sets');
    const key = `${codec} ${frame.width}x${frame.height}`;
    const behind = (this.decoder?.decodeQueueSize ?? 0) > MAX_DECODE_QUEUE;
    if (this.decoder?.state === 'configured' && key === this.codec && !behind) return;
    this.resetDecoder();
    const decoder = new VideoDecoder({
      output: (picture) => {
        if (this.decoder === decoder) this.present(picture);
        else picture.close();
      },
      error: (error) => {
        if (this.decoder !== decoder) return;
        console.error('Remote video decoder failed:', error);
        this.resetDecoder();
        this.askForKeyframe();
      },
    });
    // No `description`: the stream is Annex-B with in-band parameter sets.
    decoder.configure({
      codec,
      codedWidth: frame.width,
      codedHeight: frame.height,
      optimizeForLatency: true,
    });
    this.decoder = decoder;
    this.codec = key;
  }

  private resetDecoder() {
    const { decoder } = this;
    this.decoder = null;
    this.needKeyframe = true;
    if (decoder && decoder.state !== 'closed') decoder.close();
  }

  /** Only the newest decoded picture is painted; older ones are skipped. */
  private present(picture: VideoFrame) {
    this.latest?.close();
    this.latest = picture;
    if (this.paintScheduled) return;
    // Waiting for the next animation frame would cost up to a refresh.
    if (!document.hidden && performance.now() - this.paintedAt >= MIN_PAINT_GAP_MS) {
      this.paint();
      return;
    }
    this.paintScheduled = true;
    requestAnimationFrame(() => {
      this.paintScheduled = false;
      this.paint();
    });
  }

  private paint() {
    const frame = this.latest;
    this.latest = null;
    if (!frame) return;
    const { displayWidth: width, displayHeight: height } = frame;
    if (this.canvas.width !== width || this.canvas.height !== height) {
      this.canvas.width = width;
      this.canvas.height = height;
    }
    this.context?.drawImage(frame, 0, 0);
    const sequence = this.colourOn ? this.sequences.get(frame.timestamp) : undefined;
    if (sequence === undefined) {
      frame.close();
    } else {
      // Kept for its colour, which may arrive any moment.
      this.held?.frame.close();
      this.held = { sequence, frame };
      this.pairing.mainShown(sequence);
    }
    this.paintedAt = performance.now();
    this.painted += 1;
    this.onPainted();
    this.onFrame?.();
    this.combine();
  }
}

export async function supportsHevc(): Promise<boolean> {
  if (typeof VideoDecoder === 'undefined') return false;
  try {
    const support = await VideoDecoder.isConfigSupported({
      codec: 'hvc1.1.6.L153.B0',
      codedWidth: 3840,
      codedHeight: 2160,
      optimizeForLatency: true,
    });
    return support.supported === true;
  } catch {
    return false;
  }
}
