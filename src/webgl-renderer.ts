/**
 * 基于 WebGL2 的高精度远程桌面画面渲染器：
 * - 1:1 点对点尺寸：精确 `texelFetch` 直出，零模糊；
 * - 缩小显示（如 4K 画面缩放到 1080p/Retina 窗口）：两遍可分离 Lanczos-2 GPU 下采样，
 *   相比 2D Canvas 默认双线性缩放显著提升小号中英文字体锐度；
 * - 放大显示（如 1440p 画面拉伸到 4K 屏）：仅对亮度通道做边缘感知细节增强，
 *   不改变色度分量，避免文字出现彩边或白色光晕。
 */

const VERTEX_SHADER_SRC = `#version 300 es
precision highp float;

uniform float uFlipY;
out vec2 vUv;

void main() {
  vec2 pos = vec2(float((gl_VertexID << 1) & 2), float(gl_VertexID & 2));
  gl_Position = vec4(pos * 2.0 - 1.0, 0.0, 1.0);
  vUv = vec2(pos.x, mix(pos.y, 1.0 - pos.y, uFlipY));
}
`;

const PRESENT_FRAGMENT_SRC = `#version 300 es
precision highp float;

uniform sampler2D uTex;
uniform vec2 uSrcSize;
uniform vec2 uDstSize;
uniform int uExactOneToOne;
in vec2 vUv;
out vec4 fragColor;

void main() {
  vec2 texSize = max(vec2(textureSize(uTex, 0)), vec2(1.0));
  vec2 sampleSrc = min(uSrcSize, texSize);
  if (uExactOneToOne != 0) {
    ivec2 coord = clamp(
      ivec2(floor(vUv * sampleSrc)),
      ivec2(0),
      max(ivec2(sampleSrc) - ivec2(1), ivec2(0))
    );
    fragColor = vec4(texelFetch(uTex, coord, 0).rgb, 1.0);
    return;
  }

  // 若移动端硬解驱动将带宏块对齐填充的 codedWidth/codedHeight 整张上传到纹理，
  // 按 visibleRect/displayWidth 裁剪采样范围，避免右侧/底部填充拉伸画面导致坐标线性漂移。
  vec2 uvScale = sampleSrc / texSize;
  vec2 minUv = vec2(0.5) / texSize;
  vec2 maxUv = max((sampleSrc - vec2(0.5)) / texSize, minUv);
  vec2 uv = clamp(vUv * uvScale, minUv, maxUv);
  vec3 center = texture(uTex, uv).rgb;
  float enlargement = max(uDstSize.x / max(uSrcSize.x, 1.0), uDstSize.y / max(uSrcSize.y, 1.0));
  float detailStrength = 0.18 * clamp((enlargement - 1.0) * 4.0, 0.0, 1.0);
  if (detailStrength > 0.001) {
    vec2 texel = 1.0 / texSize;
    vec3 n = texture(uTex, clamp(uv + vec2(0.0, -texel.y), minUv, maxUv)).rgb;
    vec3 s = texture(uTex, clamp(uv + vec2(0.0,  texel.y), minUv, maxUv)).rgb;
    vec3 w = texture(uTex, clamp(uv + vec2(-texel.x, 0.0), minUv, maxUv)).rgb;
    vec3 e = texture(uTex, clamp(uv + vec2( texel.x, 0.0), minUv, maxUv)).rgb;

    const vec3 LUMA = vec3(0.2126, 0.7152, 0.0722);
    float yc = dot(center, LUMA);
    float yn = dot(n, LUMA);
    float ys = dot(s, LUMA);
    float yw = dot(w, LUMA);
    float ye = dot(e, LUMA);

    float yAvg = (yn + ys + yw + ye) * 0.25;
    float yMin = min(yc, min(min(yn, ys), min(yw, ye)));
    float yMax = max(yc, max(max(yn, ys), max(yw, ye)));
    float edge = smoothstep(8.0 / 255.0, 32.0 / 255.0, yMax - yMin);

    float delta = clamp((yc - yAvg) * detailStrength * edge, -16.0 / 255.0, 16.0 / 255.0);
    float targetY = clamp(yc + delta, max(0.0, yMin - 10.0 / 255.0), min(1.0, yMax + 10.0 / 255.0));
    float applied = targetY - yc;
    center = clamp(center + vec3(applied), 0.0, 1.0);
  }

  fragColor = vec4(center, 1.0);
}
`;

const LANCZOS2_FRAGMENT_SRC = `#version 300 es
precision highp float;

uniform sampler2D uTex;
uniform vec2 uSrcSize;
uniform vec2 uAxis;
uniform float uRatio;
in vec2 vUv;
out vec4 fragColor;

const float PI = 3.14159265358979323846;

float sinc(float x) {
  float ax = abs(x);
  if (ax < 1e-5) return 1.0;
  float px = PI * x;
  return sin(px) / px;
}

float lanczos2(float x) {
  float ax = abs(x);
  if (ax >= 2.0) return 0.0;
  return sinc(ax) * sinc(ax * 0.5);
}

void main() {
  bool horizontal = uAxis.x > 0.5;
  ivec2 texDim = textureSize(uTex, 0);
  float srcAxisLen = min(
    horizontal ? uSrcSize.x : uSrcSize.y,
    float(horizontal ? texDim.x : texDim.y)
  );
  float otherAxisLen = min(
    horizontal ? uSrcSize.y : uSrcSize.x,
    float(horizontal ? texDim.y : texDim.x)
  );
  float srcCenter = (horizontal ? vUv.x : vUv.y) * srcAxisLen - 0.5;
  int otherIdx = clamp(
    int(floor((horizontal ? vUv.y : vUv.x) * otherAxisLen)),
    0,
    max(int(otherAxisLen) - 1, 0)
  );
  int baseIdx = int(floor(srcCenter));
  float scale = max(uRatio, 1.0);
  int halfWindow = clamp(int(ceil(2.0 * scale)), 2, 12);
  int maxIdx = max(int(srcAxisLen) - 1, 0);

  vec3 accum = vec3(0.0);
  float weightSum = 0.0;
  for (int i = -12; i <= 12; ++i) {
    if (abs(i) > halfWindow) continue;
    int idx = clamp(baseIdx + i, 0, maxIdx);
    float w = lanczos2((float(idx) - srcCenter) / scale);
    if (w == 0.0) continue;
    ivec2 coord = horizontal ? ivec2(idx, otherIdx) : ivec2(otherIdx, idx);
    accum += texelFetch(uTex, coord, 0).rgb * w;
    weightSum += w;
  }

  vec3 color = clamp(accum / max(weightSum, 1e-5), 0.0, 1.0);
  fragColor = vec4(color, 1.0);
}
`;

interface PresentProgram {
  program: WebGLProgram;
  uFlipY: WebGLUniformLocation | null;
  uTex: WebGLUniformLocation | null;
  uSrcSize: WebGLUniformLocation | null;
  uDstSize: WebGLUniformLocation | null;
  uExactOneToOne: WebGLUniformLocation | null;
}

interface LanczosProgram {
  program: WebGLProgram;
  uFlipY: WebGLUniformLocation | null;
  uTex: WebGLUniformLocation | null;
  uSrcSize: WebGLUniformLocation | null;
  uAxis: WebGLUniformLocation | null;
  uRatio: WebGLUniformLocation | null;
}

function compileShader(
  gl: WebGL2RenderingContext,
  type: number,
  source: string,
): WebGLShader | null {
  const shader = gl.createShader(type);
  if (!shader) return null;
  gl.shaderSource(shader, source);
  gl.compileShader(shader);
  if (!gl.getShaderParameter(shader, gl.COMPILE_STATUS)) {
    console.warn("WebGL2 着色器编译失败:", gl.getShaderInfoLog(shader));
    gl.deleteShader(shader);
    return null;
  }
  return shader;
}

function createProgram(
  gl: WebGL2RenderingContext,
  vsSource: string,
  fsSource: string,
): WebGLProgram | null {
  const vs = compileShader(gl, gl.VERTEX_SHADER, vsSource);
  const fs = compileShader(gl, gl.FRAGMENT_SHADER, fsSource);
  if (!vs || !fs) {
    if (vs) gl.deleteShader(vs);
    if (fs) gl.deleteShader(fs);
    return null;
  }
  const program = gl.createProgram();
  if (!program) {
    gl.deleteShader(vs);
    gl.deleteShader(fs);
    return null;
  }
  gl.attachShader(program, vs);
  gl.attachShader(program, fs);
  gl.linkProgram(program);
  gl.deleteShader(vs);
  gl.deleteShader(fs);
  if (!gl.getProgramParameter(program, gl.LINK_STATUS)) {
    console.warn("WebGL2 着色器链接失败:", gl.getProgramInfoLog(program));
    gl.deleteProgram(program);
    return null;
  }
  return program;
}

export class WebGlVideoRenderer {
  private readonly canvas: HTMLCanvasElement;
  private readonly gl: WebGL2RenderingContext;
  private presentProg: PresentProgram | null = null;
  private lanczosProg: LanczosProgram | null = null;
  private vao: WebGLVertexArrayObject | null = null;
  private srcTex: WebGLTexture | null = null;
  private fbo: WebGLFramebuffer | null = null;
  private fboTex: WebGLTexture | null = null;
  private fboW = 0;
  private fboH = 0;
  private lastSrcW = 0;
  private lastSrcH = 0;
  private hasFrame = false;
  private contextLost = false;

  private readonly handleContextLost = (event: Event): void => {
    event.preventDefault();
    this.contextLost = true;
  };

  private readonly handleContextRestored = (): void => {
    this.contextLost = false;
    this.initResources();
  };

  private constructor(canvas: HTMLCanvasElement, gl: WebGL2RenderingContext) {
    this.canvas = canvas;
    this.gl = gl;
    this.canvas.addEventListener("webglcontextlost", this.handleContextLost, false);
    this.canvas.addEventListener("webglcontextrestored", this.handleContextRestored, false);
  }

  static tryCreate(canvas: HTMLCanvasElement): WebGlVideoRenderer | null {
    const gl = canvas.getContext("webgl2", {
      alpha: false,
      antialias: false,
      depth: false,
      stencil: false,
      desynchronized: true,
      preserveDrawingBuffer: false,
      powerPreference: "high-performance",
    });
    if (!gl) return null;

    const renderer = new WebGlVideoRenderer(canvas, gl);
    if (!renderer.initResources()) {
      renderer.dispose();
      return null;
    }
    return renderer;
  }

  private initResources(): boolean {
    const gl = this.gl;
    this.fboW = 0;
    this.fboH = 0;
    this.lastSrcW = 0;
    this.lastSrcH = 0;
    this.hasFrame = false;

    const presentProgram = createProgram(gl, VERTEX_SHADER_SRC, PRESENT_FRAGMENT_SRC);
    const lanczosProgram = createProgram(gl, VERTEX_SHADER_SRC, LANCZOS2_FRAGMENT_SRC);
    if (!presentProgram || !lanczosProgram) {
      if (presentProgram) gl.deleteProgram(presentProgram);
      if (lanczosProgram) gl.deleteProgram(lanczosProgram);
      return false;
    }

    this.presentProg = {
      program: presentProgram,
      uFlipY: gl.getUniformLocation(presentProgram, "uFlipY"),
      uTex: gl.getUniformLocation(presentProgram, "uTex"),
      uSrcSize: gl.getUniformLocation(presentProgram, "uSrcSize"),
      uDstSize: gl.getUniformLocation(presentProgram, "uDstSize"),
      uExactOneToOne: gl.getUniformLocation(presentProgram, "uExactOneToOne"),
    };
    this.lanczosProg = {
      program: lanczosProgram,
      uFlipY: gl.getUniformLocation(lanczosProgram, "uFlipY"),
      uTex: gl.getUniformLocation(lanczosProgram, "uTex"),
      uSrcSize: gl.getUniformLocation(lanczosProgram, "uSrcSize"),
      uAxis: gl.getUniformLocation(lanczosProgram, "uAxis"),
      uRatio: gl.getUniformLocation(lanczosProgram, "uRatio"),
    };

    this.vao = gl.createVertexArray();
    this.srcTex = gl.createTexture();
    this.fbo = gl.createFramebuffer();
    this.fboTex = gl.createTexture();
    if (!this.vao || !this.srcTex || !this.fbo || !this.fboTex) {
      return false;
    }

    for (const tex of [this.srcTex, this.fboTex]) {
      gl.bindTexture(gl.TEXTURE_2D, tex);
      gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
      gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
      gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.LINEAR);
      gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, gl.LINEAR);
    }

    gl.disable(gl.BLEND);
    gl.disable(gl.DEPTH_TEST);
    gl.disable(gl.CULL_FACE);
    gl.clearColor(0, 0, 0, 1);
    // 保持 UNPACK_FLIP_Y_WEBGL = 0，避免 VideoFrame 上传触发额外拷贝或 CPU 读回；
    // 翻转交由最终呈现 pass 的顶点着色器完成。
    gl.pixelStorei(gl.UNPACK_FLIP_Y_WEBGL, 0);
    return true;
  }

  private ensureIntermediateFbo(width: number, height: number): boolean {
    if (this.fboW === width && this.fboH === height) return true;
    if (!this.fbo || !this.fboTex) return false;
    const gl = this.gl;
    gl.bindTexture(gl.TEXTURE_2D, this.fboTex);
    gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA8, width, height, 0, gl.RGBA, gl.UNSIGNED_BYTE, null);
    gl.bindFramebuffer(gl.FRAMEBUFFER, this.fbo);
    gl.framebufferTexture2D(gl.FRAMEBUFFER, gl.COLOR_ATTACHMENT0, gl.TEXTURE_2D, this.fboTex, 0);
    const status = gl.checkFramebufferStatus(gl.FRAMEBUFFER);
    gl.bindFramebuffer(gl.FRAMEBUFFER, null);
    if (status !== gl.FRAMEBUFFER_COMPLETE) {
      return false;
    }
    this.fboW = width;
    this.fboH = height;
    return true;
  }

  hasCachedFrame(): boolean {
    return this.hasFrame && !this.contextLost && this.lastSrcW > 0 && this.lastSrcH > 0;
  }

  private drawCurrentTexture(
    srcW: number,
    srcH: number,
    backingW: number,
    backingH: number,
    dx: number,
    dy: number,
    dw: number,
    dh: number,
  ): boolean {
    if (
      this.contextLost ||
      !this.presentProg ||
      !this.lanczosProg ||
      !this.vao ||
      !this.srcTex ||
      !this.fbo ||
      !this.fboTex
    ) {
      return false;
    }

    const gl = this.gl;
    const dbW = gl.drawingBufferWidth;
    const dbH = gl.drawingBufferHeight;
    if (dbW <= 0 || dbH <= 0 || backingW <= 0 || backingH <= 0) {
      return false;
    }
    const vpDx = dbW === backingW ? dx : Math.round((dx * dbW) / backingW);
    const vpDy = dbH === backingH ? dy : Math.round((dy * dbH) / backingH);
    const vpDw = dbW === backingW ? dw : Math.max(1, Math.round((dw * dbW) / backingW));
    const vpDh = dbH === backingH ? dh : Math.max(1, Math.round((dh * dbH) / backingH));

    gl.activeTexture(gl.TEXTURE0);
    gl.bindVertexArray(this.vao);
    const glY = Math.max(0, dbH - vpDy - vpDh);
    const needLetterboxClear = vpDx > 0 || vpDy > 0 || vpDw < dbW || vpDh < dbH;

    // 缩小显示（任一轴明显缩小）：两遍可分离 Lanczos-2 下采样，杜绝小字双线性糊边。
    const shouldDownscale = vpDw < srcW && vpDh < srcH;
    if (shouldDownscale && this.ensureIntermediateFbo(vpDw, srcH)) {
      const lp = this.lanczosProg;
      gl.useProgram(lp.program);
      gl.uniform1i(lp.uTex, 0);

      // Pass 1: 水平 Lanczos-2 (srcW x srcH -> vpDw x srcH)，保持 top-down 纹理方向
      gl.bindFramebuffer(gl.FRAMEBUFFER, this.fbo);
      gl.viewport(0, 0, vpDw, srcH);
      gl.bindTexture(gl.TEXTURE_2D, this.srcTex);
      gl.uniform1f(lp.uFlipY, 0.0);
      gl.uniform2f(lp.uSrcSize, srcW, srcH);
      gl.uniform2f(lp.uAxis, 1.0, 0.0);
      gl.uniform1f(lp.uRatio, srcW / vpDw);
      gl.drawArrays(gl.TRIANGLES, 0, 3);

      // Pass 2: 垂直 Lanczos-2 (vpDw x srcH -> vpDw x vpDh)，翻转写入主帧缓冲呈现
      gl.bindFramebuffer(gl.FRAMEBUFFER, null);
      if (needLetterboxClear) {
        gl.viewport(0, 0, dbW, dbH);
        gl.clear(gl.COLOR_BUFFER_BIT);
      }
      gl.viewport(vpDx, glY, vpDw, vpDh);
      gl.bindTexture(gl.TEXTURE_2D, this.fboTex);
      gl.uniform1f(lp.uFlipY, 1.0);
      gl.uniform2f(lp.uSrcSize, vpDw, srcH);
      gl.uniform2f(lp.uAxis, 0.0, 1.0);
      gl.uniform1f(lp.uRatio, srcH / vpDh);
      gl.drawArrays(gl.TRIANGLES, 0, 3);
      return true;
    }

    // 1:1 精确直出或放大（仅做亮度边缘增强，无色度彩边）
    const pp = this.presentProg;
    const exactOneToOne = vpDw === srcW && vpDh === srcH;
    gl.bindFramebuffer(gl.FRAMEBUFFER, null);
    if (needLetterboxClear) {
      gl.viewport(0, 0, dbW, dbH);
      gl.clear(gl.COLOR_BUFFER_BIT);
    }
    gl.viewport(vpDx, glY, vpDw, vpDh);
    gl.useProgram(pp.program);
    gl.bindTexture(gl.TEXTURE_2D, this.srcTex);
    gl.uniform1i(pp.uTex, 0);
    gl.uniform1f(pp.uFlipY, 1.0);
    gl.uniform2f(pp.uSrcSize, srcW, srcH);
    gl.uniform2f(pp.uDstSize, vpDw, vpDh);
    gl.uniform1i(pp.uExactOneToOne, exactOneToOne ? 1 : 0);
    gl.drawArrays(gl.TRIANGLES, 0, 3);
    return true;
  }

  render(
    source: ImageBitmap | VideoFrame,
    srcW: number,
    srcH: number,
    backingW: number,
    backingH: number,
    dx: number,
    dy: number,
    dw: number,
    dh: number,
  ): boolean {
    if (this.contextLost || !this.srcTex) {
      return false;
    }

    const gl = this.gl;
    gl.activeTexture(gl.TEXTURE0);
    gl.bindTexture(gl.TEXTURE_2D, this.srcTex);
    try {
      gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, gl.RGBA, gl.UNSIGNED_BYTE, source);
    } catch {
      return false;
    }

    const sampleSrcW =
      typeof VideoFrame !== "undefined" &&
      source instanceof VideoFrame &&
      source.visibleRect &&
      source.visibleRect.width > 0
        ? source.visibleRect.width
        : srcW;
    const sampleSrcH =
      typeof VideoFrame !== "undefined" &&
      source instanceof VideoFrame &&
      source.visibleRect &&
      source.visibleRect.height > 0
        ? source.visibleRect.height
        : srcH;

    this.lastSrcW = sampleSrcW;
    this.lastSrcH = sampleSrcH;
    this.hasFrame = true;
    return this.drawCurrentTexture(sampleSrcW, sampleSrcH, backingW, backingH, dx, dy, dw, dh);
  }

  /** 窗口缩放 / 切换全屏时零延迟重绘 GPU 内缓存的上一帧，避免等待新关键帧期间画布被拉伸。 */
  redrawLast(
    backingW: number,
    backingH: number,
    dx: number,
    dy: number,
    dw: number,
    dh: number,
  ): boolean {
    if (!this.hasCachedFrame()) {
      return false;
    }
    return this.drawCurrentTexture(
      this.lastSrcW,
      this.lastSrcH,
      backingW,
      backingH,
      dx,
      dy,
      dw,
      dh,
    );
  }

  clear(): void {
    this.hasFrame = false;
    this.lastSrcW = 0;
    this.lastSrcH = 0;
    if (this.contextLost) return;
    const gl = this.gl;
    gl.bindFramebuffer(gl.FRAMEBUFFER, null);
    gl.viewport(0, 0, this.canvas.width, this.canvas.height);
    gl.clear(gl.COLOR_BUFFER_BIT);
  }

  dispose(): void {
    this.canvas.removeEventListener("webglcontextlost", this.handleContextLost, false);
    this.canvas.removeEventListener("webglcontextrestored", this.handleContextRestored, false);
    if (!this.contextLost) {
      const gl = this.gl;
      if (this.presentProg) gl.deleteProgram(this.presentProg.program);
      if (this.lanczosProg) gl.deleteProgram(this.lanczosProg.program);
      if (this.vao) gl.deleteVertexArray(this.vao);
      if (this.srcTex) gl.deleteTexture(this.srcTex);
      if (this.fbo) gl.deleteFramebuffer(this.fbo);
      if (this.fboTex) gl.deleteTexture(this.fboTex);
    }
    this.presentProg = null;
    this.lanczosProg = null;
    this.vao = null;
    this.srcTex = null;
    this.fbo = null;
    this.fboTex = null;
  }
}
