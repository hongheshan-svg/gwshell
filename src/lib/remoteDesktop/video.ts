// Parsing of encoded frames. Mirrors `VideoHeader` in
// src-tauri/src/remote/protocol.rs: 18 big-endian bytes, then Annex-B data.

export const HEADER_LEN = 18;

export interface RemoteFrame {
  codec: 'h264' | 'hevc';
  /**
   * The colour of the main picture with this `sequence`, not one of its own;
   * a picture of `width` x 2 `height`, or, for a `half`, of `width` x `height`.
   */
  colour: boolean;
  /** Of a colour picture: 0 holds U above V, 1 holds U, 2 holds V. */
  half: number;
  keyframe: boolean;
  sequence: number;
  captureUs: number;
  width: number;
  height: number;
  data: Uint8Array;
}

export function parseFrame(buffer: ArrayBuffer): RemoteFrame | null {
  if (buffer.byteLength <= HEADER_LEN) return null;
  const view = new DataView(buffer);
  const first = view.getUint8(0);
  const codec = first & 0x7f;
  if (codec !== 1 && codec !== 2) return null;
  return {
    codec: codec === 1 ? 'h264' : 'hevc',
    colour: (first & 0x80) !== 0,
    half: (view.getUint8(1) >> 4) & 3,
    keyframe: (view.getUint8(1) & 1) !== 0,
    sequence: view.getUint32(2),
    captureUs: Number(view.getBigUint64(6)),
    width: view.getUint16(14),
    height: view.getUint16(16),
    data: new Uint8Array(buffer, HEADER_LEN),
  };
}

function* nalUnits(data: Uint8Array): Generator<Uint8Array> {
  let start = -1;
  for (let i = 0; i + 2 < data.length; i++) {
    if (data[i] !== 0 || data[i + 1] !== 0 || data[i + 2] !== 1) continue;
    if (start >= 0) yield data.subarray(start, i);
    start = i + 3;
    i += 2;
  }
  if (start >= 0) yield data.subarray(start);
}

const hex = (byte: number) => byte.toString(16).padStart(2, '0');

/** RFC 6381 codec string, read from the parameter sets of a keyframe. */
export function codecString(codec: 'h264' | 'hevc', data: Uint8Array): string | null {
  for (const nal of nalUnits(data)) {
    if (codec === 'h264') {
      if ((nal[0] & 0x1f) === 7 && nal.length >= 4) {
        return `avc1.${hex(nal[1])}${hex(nal[2])}${hex(nal[3])}`;
      }
    } else if (((nal[0] >> 1) & 0x3f) === 33 && nal.length >= 15) {
      // Skip the 2-byte NAL header and 1 byte before profile_tier_level, and
      // drop emulation-prevention bytes.
      const ptl: number[] = [];
      for (let i = 3; i < nal.length && ptl.length < 12; i++) {
        if (nal[i] === 3 && nal[i - 1] === 0 && nal[i - 2] === 0) continue;
        ptl.push(nal[i]);
      }
      if (ptl.length < 12) return null;
      const profile = ptl[0] & 0x1f;
      const tier = (ptl[0] & 0x20) !== 0 ? 'H' : 'L';
      let flags = 0;
      for (let bit = 0; bit < 32; bit++) {
        if ((ptl[1 + (bit >> 3)] >> (7 - (bit & 7))) & 1) flags |= 1 << bit;
      }
      const constraints = ptl.slice(5, 11);
      while (constraints.length > 0 && constraints[constraints.length - 1] === 0) constraints.pop();
      const tail = constraints.map((b) => `.${b.toString(16).toUpperCase()}`).join('');
      return `hvc1.${profile}.${(flags >>> 0).toString(16)}.${tier}${ptl[11]}${tail}`;
    }
  }
  return null;
}
