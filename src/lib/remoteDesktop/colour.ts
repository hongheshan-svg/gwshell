// "True colour" for still pictures. The main picture is ordinary 4:2:0, so its
// colour is a quarter of the screen's. The host then sends a second 4:2:0
// picture twice as high whose luma holds U on top of V at full size
// (`squeeze` in host/colour.rs), or, for large screens, two pictures of the
// size of the screen, one for U and one for V. Luma comes from the main
// picture, chroma from these, combined in a WebGL2 shader.

/** Which main picture the colour that arrived belongs to, and whether to use it. */
export class ColourPairing {
  /** The newest main picture received. */
  private newest: number | null = null;
  /** The main picture on screen. */
  private shown: number | null = null;
  private tint: number | null = null;

  /** A newer main picture makes the colour of older ones worthless. */
  mainArrived(sequence: number) {
    this.newest = sequence;
    this.tint = null;
  }

  mainShown(sequence: number) {
    this.shown = sequence;
  }

  /** False if it is not of the newest main picture. */
  colourArrived(sequence: number): boolean {
    if (sequence !== this.newest) return false;
    this.tint = sequence;
    return true;
  }

  /** The colour may be applied: both pictures are there and match. */
  ready(): boolean {
    return this.tint !== null && this.tint === this.shown && this.tint === this.newest;
  }

  /** Applied, or abandoned. */
  spent() {
    this.tint = null;
  }

  reset() {
    this.newest = this.shown = this.tint = null;
  }
}

/** The colour of one main picture as U and V, each at the size of the screen. */
export interface Chroma {
  u: Tint;
  v: Tint;
}

/** One picture of twice the height as two. */
export function splitTint(whole: Tint): Chroma {
  const height = whole.height / 2;
  const size = whole.stride * height;
  const part = (luma: Uint8Array): Tint => ({ ...whole, height, luma });
  return { u: part(whole.luma.subarray(0, size)), v: part(whole.luma.subarray(size, size * 2)) };
}

/**
 * Collects what the tint decoder hands back: a picture with both, or the two
 * halves, which may come in either order. Only the halves of one main picture
 * are ever combined.
 */
export class TintAssembly {
  private sequence: number | null = null;
  private parts: [Tint | null, Tint | null] = [null, null];

  /** The chroma of `sequence`, once all of it is here. */
  add(sequence: number, half: number, tint: Tint): Chroma | null {
    if (half === 0) {
      this.clear();
      return splitTint(tint);
    }
    if (half !== 1 && half !== 2) return null;
    if (this.sequence !== null && this.sequence !== sequence) {
      // What is half done is of an older picture, unless this one is older.
      if (((sequence - this.sequence) | 0) < 0) return null;
      this.clear();
    }
    this.sequence = sequence;
    this.parts[half - 1] = tint;
    const [u, v] = this.parts;
    if (!u || !v) return null;
    this.clear();
    return { u, v };
  }

  clear() {
    this.sequence = null;
    this.parts = [null, null];
  }
}

/**
 * The decoder's setup for a colour picture. Its luma has to be read as bytes,
 * and hardware decoders often hand out frames that cannot be (no format, or
 * BGRA), so a software decoder comes first where there is one.
 */
export async function tintConfig(config: VideoDecoderConfig): Promise<VideoDecoderConfig> {
  try {
    const soft: VideoDecoderConfig = { ...config, hardwareAcceleration: 'prefer-software' };
    const support = await VideoDecoder.isConfigSupported(soft);
    if (support.supported === true) return soft;
  } catch {
    // The plain one, then.
  }
  return config;
}

export interface Matrix {
  kr: number;
  kb: number;
}

export const BT709: Matrix = { kr: 0.2126, kb: 0.0722 };
export const BT601: Matrix = { kr: 0.299, kb: 0.114 };

/** The matrix a decoded picture says it uses; the host sends BT.709. */
export function matrixOf(name: string | null | undefined): Matrix {
  return name === 'smpte170m' || name === 'bt470bg' ? BT601 : BT709;
}

const clamp = (v: number) => Math.min(1, Math.max(0, v));

/**
 * What the shader does for one pixel, all values from 0 to 1: `main` is the
 * RGB of the main picture, of which only the luma is used, `u` and `v` the
 * luma of the colour picture (a byte, as a share of 255) at the pixel's place
 * in its upper and lower half, or in each of the halves.
 */
export function combine(
  main: readonly [number, number, number],
  u: number,
  v: number,
  { kr, kb }: Matrix = BT709,
): [number, number, number] {
  const kg = 1 - kr - kb;
  const y = kr * main[0] + kg * main[1] + kb * main[2];
  // Luma 16 to 235 stands for chroma from one end to the other.
  const cb = (u * 255 - 16) / 219 - 0.5;
  const cr = (v * 255 - 16) / 219 - 0.5;
  const r = y + 2 * (1 - kr) * cr;
  const b = y + 2 * (1 - kb) * cb;
  const g = (y - kr * r - kb * b) / kg;
  return [clamp(r), clamp(g), clamp(b)];
}

const VERTEX = `#version 300 es
in vec2 corner;
void main() { gl_Position = vec4(corner, 0.0, 1.0); }`;

// Fetches by whole texels, so neither picture is ever filtered or shifted.
const FRAGMENT = `#version 300 es
precision highp float;
uniform sampler2D mainPicture;
uniform sampler2D tintU;
uniform sampler2D tintV;
uniform vec2 matrix; // kr, kb
out vec4 colour;
void main() {
  ivec2 size = textureSize(mainPicture, 0);
  ivec2 at = ivec2(int(gl_FragCoord.x), size.y - 1 - int(gl_FragCoord.y));
  vec3 rgb = texelFetch(mainPicture, at, 0).rgb;
  float kr = matrix.x;
  float kb = matrix.y;
  float kg = 1.0 - kr - kb;
  float y = dot(rgb, vec3(kr, kg, kb));
  float u = texelFetch(tintU, at, 0).r;
  float v = texelFetch(tintV, at, 0).r;
  float cb = (u * 255.0 - 16.0) / 219.0 - 0.5;
  float cr = (v * 255.0 - 16.0) / 219.0 - 0.5;
  float r = y + 2.0 * (1.0 - kr) * cr;
  float b = y + 2.0 * (1.0 - kb) * cb;
  float g = (y - kr * r - kb * b) / kg;
  colour = vec4(clamp(vec3(r, g, b), 0.0, 1.0), 1.0);
}`;

/** The luma of a decoded colour picture, as it was sent. */
export interface Tint {
  width: number;
  height: number;
  stride: number;
  luma: Uint8Array;
}

/**
 * Read it without the browser's conversion to RGB: that is made for pictures,
 * and some take the wrong range for this one, which shifts every colour.
 */
export async function readTint(frame: VideoFrame): Promise<Tint> {
  // Their first plane is the luma, one byte for each pixel.
  if (frame.format !== 'I420' && frame.format !== 'NV12') {
    throw new Error(`colour picture in ${frame.format}`);
  }
  const data = new Uint8Array(frame.allocationSize());
  const [{ offset, stride }] = await frame.copyTo(data);
  const { width, height } = frame.visibleRect ?? { width: 0, height: 0 };
  return { width, height, stride, luma: data.subarray(offset, offset + stride * height) };
}

let available: boolean | null = null;

/** Whether this WebView can combine the pictures at all. */
export function colourAvailable(): boolean {
  if (available === null) {
    try {
      available = document.createElement('canvas').getContext('webgl2') !== null;
    } catch {
      available = false;
    }
  }
  return available;
}

function compile(gl: WebGL2RenderingContext, type: number, source: string): WebGLShader {
  const shader = gl.createShader(type);
  if (!shader) throw new Error('no shader');
  gl.shaderSource(shader, source);
  gl.compileShader(shader);
  if (!gl.getShaderParameter(shader, gl.COMPILE_STATUS)) {
    throw new Error(gl.getShaderInfoLog(shader) ?? 'shader failed');
  }
  return shader;
}

/** Combines a main picture and its colour picture on a canvas of its own. */
export class ColourMixer {
  readonly canvas = document.createElement('canvas');
  private readonly gl: WebGL2RenderingContext;
  private readonly textures: [WebGLTexture, WebGLTexture, WebGLTexture];
  private readonly matrix: WebGLUniformLocation | null;

  constructor() {
    const gl = this.canvas.getContext('webgl2', {
      alpha: false,
      antialias: false,
      preserveDrawingBuffer: true,
    });
    if (!gl) throw new Error('no WebGL2');
    this.gl = gl;
    const program = gl.createProgram();
    gl.attachShader(program, compile(gl, gl.VERTEX_SHADER, VERTEX));
    gl.attachShader(program, compile(gl, gl.FRAGMENT_SHADER, FRAGMENT));
    gl.linkProgram(program);
    if (!gl.getProgramParameter(program, gl.LINK_STATUS)) throw new Error('program failed');
    gl.useProgram(program);
    const buffer = gl.createBuffer();
    gl.bindBuffer(gl.ARRAY_BUFFER, buffer);
    gl.bufferData(gl.ARRAY_BUFFER, new Float32Array([-1, -1, 3, -1, -1, 3]), gl.STATIC_DRAW);
    const corner = gl.getAttribLocation(program, 'corner');
    gl.enableVertexAttribArray(corner);
    gl.vertexAttribPointer(corner, 2, gl.FLOAT, false, 0, 0);
    const make = (unit: number, name: string) => {
      const texture = gl.createTexture();
      if (!texture) throw new Error('no texture');
      gl.activeTexture(gl.TEXTURE0 + unit);
      gl.bindTexture(gl.TEXTURE_2D, texture);
      gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.NEAREST);
      gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, gl.NEAREST);
      gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
      gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
      gl.uniform1i(gl.getUniformLocation(program, name), unit);
      return texture;
    };
    this.textures = [make(0, 'mainPicture'), make(1, 'tintU'), make(2, 'tintV')];
    this.matrix = gl.getUniformLocation(program, 'matrix');
  }

  /**
   * Draw `main` with the chroma `u` and `v`, which are as large as it. The
   * result is on `canvas`.
   */
  draw(main: VideoFrame, { u, v }: Chroma, matrix: Matrix) {
    const { gl, canvas } = this;
    const { displayWidth: width, displayHeight: height } = main;
    for (const part of [u, v]) {
      if (part.width !== width || part.height !== height) {
        throw new Error('colour picture of another size');
      }
    }
    if (canvas.width !== width || canvas.height !== height) {
      canvas.width = width;
      canvas.height = height;
    }
    gl.viewport(0, 0, width, height);
    gl.activeTexture(gl.TEXTURE0);
    gl.bindTexture(gl.TEXTURE_2D, this.textures[0]);
    gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, gl.RGBA, gl.UNSIGNED_BYTE, main);
    gl.pixelStorei(gl.UNPACK_ALIGNMENT, 1);
    const { R8, RED, UNSIGNED_BYTE } = gl;
    [u, v].forEach((part, index) => {
      gl.activeTexture(gl.TEXTURE1 + index);
      gl.bindTexture(gl.TEXTURE_2D, this.textures[1 + index]);
      gl.pixelStorei(gl.UNPACK_ROW_LENGTH, part.stride);
      gl.texImage2D(gl.TEXTURE_2D, 0, R8, width, height, 0, RED, UNSIGNED_BYTE, part.luma);
    });
    gl.pixelStorei(gl.UNPACK_ROW_LENGTH, 0);
    gl.uniform2f(this.matrix, matrix.kr, matrix.kb);
    gl.drawArrays(gl.TRIANGLES, 0, 3);
  }

  dispose() {
    this.textures.forEach((texture) => this.gl.deleteTexture(texture));
    this.gl.getExtension('WEBGL_lose_context')?.loseContext();
  }
}
