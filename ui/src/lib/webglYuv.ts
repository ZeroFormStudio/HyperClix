/**
 * Zero-copy WebGL2 NV12 / YUV420P GPU color-conversion renderer.
 * Uploads packed planar bytes straight from the binary WebSocket ArrayBuffer
 * and converts YUV -> RGB directly in the fragment shader (BT.709 video range).
 */
import { translate } from './i18n';

const VERTEX_SHADER = `#version 300 es
precision mediump float;
const vec2 POS[4] = vec2[](
  vec2(-1.0,  1.0),
  vec2(-1.0, -1.0),
  vec2( 1.0,  1.0),
  vec2( 1.0, -1.0)
);
const vec2 UV[4] = vec2[](
  vec2(0.0, 0.0),
  vec2(0.0, 1.0),
  vec2(1.0, 0.0),
  vec2(1.0, 1.0)
);
out vec2 v_uv;
void main() {
  v_uv = UV[gl_VertexID];
  gl_Position = vec4(POS[gl_VertexID], 0.0, 1.0);
}
`;

const FRAGMENT_SHADER = `#version 300 es
precision mediump float;
in vec2 v_uv;
uniform sampler2D u_tex_y;
uniform sampler2D u_tex_u;
uniform sampler2D u_tex_v;
uniform int u_format;     // 1 = NV12, 2 = YUV420P
uniform int u_full_range; // 0 = limited BT.709 video range, 1 = full JPEG range (YUVJ420P)
out vec4 fragColor;

void main() {
  float y = texture(u_tex_y, v_uv).r;
  vec2 uv;
  if (u_format == 1) {
    uv = texture(u_tex_u, v_uv).rg;
  } else {
    uv = vec2(texture(u_tex_u, v_uv).r, texture(u_tex_v, v_uv).r);
  }
  float cu = uv.x - 0.5;
  float cv = uv.y - 0.5;
  float r;
  float g;
  float b;
  if (u_full_range == 1) {
    // BT.709 full-range (JPEG / camera YUVJ420P)
    r = y + 1.574800 * cv;
    g = y - 0.187324 * cu - 0.468124 * cv;
    b = y + 1.855600 * cu;
  } else {
    // BT.709 limited-range (video stream)
    float cy = 1.164383 * (y - 0.062745);
    r = cy + 1.792741 * cv;
    g = cy - 0.213249 * cu - 0.532909 * cv;
    b = cy + 2.112402 * cu;
  }
  fragColor = vec4(clamp(vec3(r, g, b), 0.0, 1.0), 1.0);
}
`;

function compileShader(gl: WebGL2RenderingContext, type: number, source: string): WebGLShader {
  const shader = gl.createShader(type);
  if (!shader) throw new Error('WebGL2 createShader failed');
  gl.shaderSource(shader, source);
  gl.compileShader(shader);
  if (!gl.getShaderParameter(shader, gl.COMPILE_STATUS)) {
    const log = gl.getShaderInfoLog(shader) ?? 'unknown shader error';
    gl.deleteShader(shader);
    throw new Error(`WebGL2 shader compile failed: ${log}`);
  }
  return shader;
}

function createPlaneTexture(gl: WebGL2RenderingContext): WebGLTexture {
  const tex = gl.createTexture();
  if (!tex) throw new Error('WebGL2 createTexture failed');
  gl.bindTexture(gl.TEXTURE_2D, tex);
  gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.LINEAR);
  gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, gl.LINEAR);
  gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
  gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
  return tex;
}

export class WebGlYuvRenderer {
  private gl: WebGL2RenderingContext;
  private program: WebGLProgram;
  private vao: WebGLVertexArrayObject;
  private texY: WebGLTexture;
  private texU: WebGLTexture;
  private texV: WebGLTexture;
  private uFormatLoc: WebGLUniformLocation;
  private uFullRangeLoc: WebGLUniformLocation;
  private lastW = 0;
  private lastH = 0;
  private lastFmt = 0;

  constructor(private canvas: HTMLCanvasElement) {
    const gl = canvas.getContext('webgl2', {
      alpha: false,
      antialias: false,
      depth: false,
      stencil: false,
      preserveDrawingBuffer: false,
      powerPreference: 'high-performance',
    });
    if (!gl) {
      throw new Error(translate('viewer.noWebgl2'));
    }
    this.gl = gl;

    const vs = compileShader(gl, gl.VERTEX_SHADER, VERTEX_SHADER);
    const fs = compileShader(gl, gl.FRAGMENT_SHADER, FRAGMENT_SHADER);
    const program = gl.createProgram();
    if (!program) throw new Error('WebGL2 createProgram failed');
    gl.attachShader(program, vs);
    gl.attachShader(program, fs);
    gl.linkProgram(program);
    gl.deleteShader(vs);
    gl.deleteShader(fs);
    if (!gl.getProgramParameter(program, gl.LINK_STATUS)) {
      throw new Error(`WebGL2 link failed: ${gl.getProgramInfoLog(program)}`);
    }
    this.program = program;

    const vao = gl.createVertexArray();
    if (!vao) throw new Error('WebGL2 createVertexArray failed');
    this.vao = vao;

    this.texY = createPlaneTexture(gl);
    this.texU = createPlaneTexture(gl);
    this.texV = createPlaneTexture(gl);

    gl.useProgram(program);
    gl.uniform1i(gl.getUniformLocation(program, 'u_tex_y'), 0);
    gl.uniform1i(gl.getUniformLocation(program, 'u_tex_u'), 1);
    gl.uniform1i(gl.getUniformLocation(program, 'u_tex_v'), 2);
    const fmtLoc = gl.getUniformLocation(program, 'u_format');
    const rangeLoc = gl.getUniformLocation(program, 'u_full_range');
    if (!fmtLoc || !rangeLoc) throw new Error('Missing shader uniforms');
    this.uFormatLoc = fmtLoc;
    this.uFullRangeLoc = rangeLoc;
    gl.pixelStorei(gl.UNPACK_ALIGNMENT, 1);
  }

  renderPacket(buffer: ArrayBuffer): { width: number; height: number } | null {
    if (buffer.byteLength < 20) return null;
    const header = new DataView(buffer, 0, 20);
    const width = header.getUint32(0, true);
    const height = header.getUint32(4, true);
    const format = header.getUint8(8);
    const flags = header.getUint8(9);
    const fullRange = (flags & 1) !== 0 ? 1 : 0;
    if (width === 0 || height === 0 || (format !== 1 && format !== 2)) {
      return null;
    }

    const cw = Math.ceil(width / 2);
    const ch = Math.ceil(height / 2);
    const ySize = width * height;
    const chromaSize = cw * ch * 2;
    if (20 + ySize + chromaSize > buffer.byteLength) {
      return null;
    }

    const gl = this.gl;
    const resized = width !== this.lastW || height !== this.lastH || format !== this.lastFmt;
    if (resized) {
      this.canvas.width = width;
      this.canvas.height = height;
      gl.viewport(0, 0, width, height);
    }

    const yView = new Uint8Array(buffer, 20, ySize);
    gl.activeTexture(gl.TEXTURE0);
    gl.bindTexture(gl.TEXTURE_2D, this.texY);
    if (resized) {
      gl.texImage2D(gl.TEXTURE_2D, 0, gl.R8, width, height, 0, gl.RED, gl.UNSIGNED_BYTE, yView);
    } else {
      gl.texSubImage2D(gl.TEXTURE_2D, 0, 0, 0, width, height, gl.RED, gl.UNSIGNED_BYTE, yView);
    }

    if (format === 1) {
      // NV12: interleaved UV plane (cw * ch * 2)
      const uvSize = cw * ch * 2;
      const uvView = new Uint8Array(buffer, 20 + ySize, uvSize);
      gl.activeTexture(gl.TEXTURE1);
      gl.bindTexture(gl.TEXTURE_2D, this.texU);
      if (resized) {
        gl.texImage2D(gl.TEXTURE_2D, 0, gl.RG8, cw, ch, 0, gl.RG, gl.UNSIGNED_BYTE, uvView);
      } else {
        gl.texSubImage2D(gl.TEXTURE_2D, 0, 0, 0, cw, ch, gl.RG, gl.UNSIGNED_BYTE, uvView);
      }
    } else {
      // YUV420P: separate U and V planes
      const planeSize = cw * ch;
      const uView = new Uint8Array(buffer, 20 + ySize, planeSize);
      const vView = new Uint8Array(buffer, 20 + ySize + planeSize, planeSize);
      gl.activeTexture(gl.TEXTURE1);
      gl.bindTexture(gl.TEXTURE_2D, this.texU);
      if (resized) {
        gl.texImage2D(gl.TEXTURE_2D, 0, gl.R8, cw, ch, 0, gl.RED, gl.UNSIGNED_BYTE, uView);
      } else {
        gl.texSubImage2D(gl.TEXTURE_2D, 0, 0, 0, cw, ch, gl.RED, gl.UNSIGNED_BYTE, uView);
      }
      gl.activeTexture(gl.TEXTURE2);
      gl.bindTexture(gl.TEXTURE_2D, this.texV);
      if (resized) {
        gl.texImage2D(gl.TEXTURE_2D, 0, gl.R8, cw, ch, 0, gl.RED, gl.UNSIGNED_BYTE, vView);
      } else {
        gl.texSubImage2D(gl.TEXTURE_2D, 0, 0, 0, cw, ch, gl.RED, gl.UNSIGNED_BYTE, vView);
      }
    }

    this.lastW = width;
    this.lastH = height;
    this.lastFmt = format;

    gl.useProgram(this.program);
    gl.uniform1i(this.uFormatLoc, format);
    gl.uniform1i(this.uFullRangeLoc, fullRange);
    gl.bindVertexArray(this.vao);
    gl.drawArrays(gl.TRIANGLE_STRIP, 0, 4);
    return { width, height };
  }

  dispose() {
    const gl = this.gl;
    gl.deleteTexture(this.texY);
    gl.deleteTexture(this.texU);
    gl.deleteTexture(this.texV);
    gl.deleteVertexArray(this.vao);
    gl.deleteProgram(this.program);
  }
}
