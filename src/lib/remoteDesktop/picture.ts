// Decodes one stream of frames and paints it on a canvas of its own.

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

  constructor(
    private readonly requestKeyframe: () => void,
    private readonly onPainted: () => void,
  ) {}

  push(buffer: ArrayBuffer) {
    const frame = parseFrame(buffer);
    if (!frame) return;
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
    this.resetDecoder();
    this.latest?.close();
    this.latest = null;
    this.nextSequence = null;
    this.keyframeAskedAt = 0;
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
    frame.close();
    this.paintedAt = performance.now();
    this.painted += 1;
    this.onPainted();
    this.onFrame?.();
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
