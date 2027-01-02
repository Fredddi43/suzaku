/**
 * The hero phoenix: 7,000 photo tiles drawn in one instanced WebGL2 call.
 * Tiles near the pointer turn to face you and show the photo they are made of.
 * Without WebGL2 the page keeps the still image that is already in the markup.
 */

const AMBIENT_TILES = 420;
const CAMERA = { fov: 0.62, distance: 60 };

const TILE_VS = `#version 300 es
precision highp float;
layout(location=0) in vec2 corner;
layout(location=1) in vec2 point;
layout(location=2) in vec4 tint;
uniform float time, form, scatter, lens, fov, dist, aspect;
uniform vec2 size, offset, pointer;
uniform bool side;
out vec2 uv, local;
out vec3 color;
out float tinted, fade, light;

float rand(float n) { return fract(sin(n * 12.9898) * 43758.5453); }
vec3 spin(vec3 p, vec3 a) {
  vec3 c = cos(a), s = sin(a);
  p.xy = mat2(c.z, s.z, -s.z, c.z) * p.xy;
  p.yz = mat2(c.x, s.x, -s.x, c.x) * p.yz;
  p.xz = mat2(c.y, -s.y, s.y, c.y) * p.xz;
  return p;
}
vec3 bird(vec2 p) {
  float beat = 0.42 * sin(time * 2.4);
  if (side) {
    float up = smoothstep(-0.05, 1.0, p.y) * (1.0 - 0.75 * smoothstep(0.45, 0.62, p.x) * smoothstep(0.5, 0.3, p.y));
    float tail = smoothstep(-0.05, -1.0, p.x);
    return vec3(p.x * size.x,
      p.y * size.y + sin(time * 2.1) * size.y * 0.24 * up * p.y + sin(p.x * 5.0 + time * 2.1) * size.y * 0.06 * tail,
      -sin(time * 2.1) * up * 6.0 + cos(p.x * 4.0 + time * 2.1) * 3.0 * tail);
  }
  float ax = abs(p.x);
  float wing = smoothstep(0.08, 1.0, ax) * smoothstep(-0.35, 0.1, p.y);
  float tail = smoothstep(0.0, -1.0, p.y);
  return vec3(p.x * size.x * (1.0 - (1.0 - cos(beat * 0.9)) * wing * 0.9) + sin(time * 1.1 + p.y * 4.0) * size.x * 0.03 * tail,
    p.y * size.y + sin(beat) * ax * size.y * 0.55 * wing,
    (-abs(sin(beat)) * 12.0 - sin(beat) * 9.0) * ax * wing + (1.0 - ax) * 2.0);
}

void main() {
  float id = float(gl_InstanceID);
  float a = rand(id + 1.0), b = rand(id + 2.3), c = rand(id + 5.7), d = rand(id + 9.1);
  bool loose = tint.a < 0.5;
  vec3 p, turn;
  float s, near = 0.0;
  tinted = 0.8;
  light = 0.85 + 0.25 * sin(time * 3.0 + id * 1.7);
  fade = 1.0;

  if (loose) {
    float z = mod(a * 170.0 + time * (1.2 + b * 1.6), 170.0) - 112.0;
    float angle = c * 6.283, r = 24.0 + d * 74.0;
    p = vec3(cos(angle) * r * 1.5, sin(angle) * r, z);
    turn = vec3(a * 0.6 - 0.3 + sin(time * 0.6 + id) * 0.16, b * 0.9 - 0.45, c * 0.5 - 0.25);
    s = 1.5;
    tinted = 0.0;
    fade = smoothstep(-112.0, -40.0, z) * smoothstep(50.0, 14.0, z) * form * 0.55;
  } else {
    float delay = length(point) * 0.22 + a * 0.16;
    float e = clamp((form - delay) / 0.62, 0.0, 1.0);
    e = 1.0 - pow(1.0 - e, 4.0);
    p = bird(point);
    p.z += a * 1.6;
    float swirl = (1.0 - e) * (1.6 + b * 1.6);
    vec3 away = vec3((a - 0.5) * 150.0, (b - 0.5) * 90.0, (c - 0.6) * 60.0);
    p.xy = mat2(cos(swirl), sin(swirl), -sin(swirl), cos(swirl)) * p.xy;
    p = mix(away, p, e);
    turn = vec3((c - 0.5) * 0.7 + (1.0 - e) * 4.0, (d - 0.5) * 0.8 + (1.0 - e) * 3.0 + sin(time * 1.8 + id) * 0.12, (a - 0.5) * 1.1);
    s = 0.33 * (0.62 + 0.7 * d) * size.y / 27.0;
    tinted = mix(0.1, 0.8, e);
    fade = smoothstep(0.0, 0.12, form);

    // Leaving the hero shakes the bird back into loose photos.
    float go = clamp(scatter * 1.5 - a * 0.5, 0.0, 1.0);
    go *= go;
    p += vec3((b - 0.5) * 120.0, 18.0 + c * 50.0, (d - 0.35) * 46.0) * go;
    turn += vec3(b, c, d) * go * 5.0;
    s *= 1.0 + go * 2.2;
    tinted *= 1.0 - go;

    // The pointer parts the feathers, and a few of them turn into their photo.
    vec2 gap = p.xy - pointer;
    float pull = exp(-dot(gap, gap) / 60.0) * lens;
    near = pull * step(0.962, b);
    p.xy += normalize(gap + 0.001) * pull * 2.6 + gap * near * 1.1;
    p.z += pull * 2.0 + near * (9.0 + 6.0 * c);
    turn = mix(turn, vec3(0.0, (c - 0.5) * 0.3, (a - 0.5) * 0.24), near);
    s *= 1.0 + near * 5.5;
    tinted *= 1.0 - near;
    light = mix(light, 1.0, near);
  }

  p += vec3(loose ? vec2(0.0) : offset, 0.0);
  p += spin(vec3(corner * vec2(1.6, 0.9) * s, 0.0), turn);
  float cell = floor(rand(id + 3.1) * 256.0);
  vec2 unit = corner * vec2(0.5, -0.5) + 0.5;
  uv = (vec2(mod(cell, 16.0), floor(cell / 16.0)) + mix(vec2(0.02), vec2(0.98), unit)) / 16.0;
  local = corner;
  color = tint.rgb;
  float z = dist - p.z;
  gl_Position = vec4(p.x / (fov * aspect), p.y / fov, z * 1.0 - 1.0, z);
  gl_Position.z = (z / 200.0 * 2.0 - 1.0) * z;
  // Loose photos stay out of the way of the text.
  if (loose) fade *= mix(0.15, 1.0, smoothstep(-0.35, 0.15, gl_Position.y / z));
}`;

const TILE_FS = `#version 300 es
precision highp float;
uniform sampler2D photos;
uniform bool paper;
in vec2 uv, local;
in vec3 color;
in float tinted, fade, light;
out vec4 result;
void main() {
  vec2 q = abs(local) * vec2(1.6, 0.9) - vec2(1.46, 0.76);
  if (length(max(q, 0.0)) > 0.14) discard;
  vec3 photo = texture(photos, uv).rgb;
  float l = dot(photo, vec3(0.3, 0.6, 0.1));
  vec3 ember = (l * 1.3 + 0.28) * color * (paper ? 1.15 : 1.5) + photo * color * 0.4;
  result = vec4(min(mix(photo, ember, tinted) * light, 1.0) * fade, fade);
}`;

const GLOW_VS = TILE_VS
  .replace('layout(location=2) in vec4 tint;', '')
  .replace(/void main\(\) \{[\s\S]*$/, `void main() {
  vec3 p = bird(corner) + vec3(offset, -0.6);
  float z = dist - p.z;
  uv = corner * vec2(0.5, -0.5) + 0.5;
  fade = smoothstep(0.62, 1.0, form) * (1.0 - smoothstep(0.0, 0.35, scatter));
  gl_Position = vec4(p.x / (fov * aspect), p.y / fov, (z / 200.0 * 2.0 - 1.0) * z, z);
}`);

const GLOW_FS = `#version 300 es
precision highp float;
uniform sampler2D photos;
uniform bool paper;
in vec2 uv;
in float fade;
out vec4 result;
void main() {
  vec4 art = texture(photos, uv);
  result = vec4(art.rgb * art.a, art.a) * fade * (paper ? 0.8 : 0.62);
}`;

function program(gl, vertex, fragment) {
  const p = gl.createProgram();
  for (const [type, source] of [[gl.VERTEX_SHADER, vertex], [gl.FRAGMENT_SHADER, fragment]]) {
    const s = gl.createShader(type);
    gl.shaderSource(s, source);
    gl.compileShader(s);
    gl.attachShader(p, s);
  }
  gl.linkProgram(p);
  if (!gl.getProgramParameter(p, gl.LINK_STATUS)) {
    throw new Error(gl.getProgramInfoLog(p) || gl.getShaderInfoLog(gl.getAttachedShaders(p)[0]));
  }
  return { p, u: new Proxy({}, { get: (cache, name) => cache[name] ??= gl.getUniformLocation(p, name) }) };
}

async function texture(gl, src, maxLevel) {
  const image = new Image();
  image.src = src;
  await image.decode();
  const t = gl.createTexture();
  gl.bindTexture(gl.TEXTURE_2D, t);
  gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, gl.RGBA, gl.UNSIGNED_BYTE, image);
  // Stop before neighbouring photos blend into each other.
  gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAX_LEVEL, maxLevel);
  gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.LINEAR_MIPMAP_LINEAR);
  gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
  gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
  gl.generateMipmap(gl.TEXTURE_2D);
  return t;
}

/** Where the bird sits: behind the right of the headline on wide screens, above it on tall ones. */
export function phoenixLayout(width, height) {
  const aspect = width / height;
  const half = CAMERA.fov * CAMERA.distance;
  const side = aspect > 1.05;
  if (side) {
    const w = Math.min(half * aspect * 0.6, half * 1.1);
    return { side, size: [w, w / 1.5], offset: [half * aspect * 0.95 - w * 1.08, half * 0.3] };
  }
  const w = Math.min(half * aspect * 1.04, half * 0.6);
  const h = w / 1.094;
  return { side, size: [w, h], offset: [0, half * 0.8 - h] };
}

export async function createPhoenix(canvas, { base = './assets/phoenix/', isPaper = () => false } = {}) {
  const gl = canvas.getContext('webgl2', { antialias: true, alpha: true, premultipliedAlpha: true });
  if (!gl) return null;
  const tiles = program(gl, TILE_VS, TILE_FS);
  const glow = program(gl, GLOW_VS, GLOW_FS);
  const side = phoenixLayout(canvas.clientWidth, canvas.clientHeight).side;
  const shapes = {};

  async function shape(wide) {
    const name = wide ? 'side' : 'front';
    return shapes[name] ??= Promise.all([
      fetch(`${base}${name}.bin`).then((r) => {
        if (!r.ok) throw new Error(`${name}.bin ${r.status}`);
        return r.arrayBuffer();
      }),
      texture(gl, `${base}${name}.webp`, 8),
    ]).then(([points, art]) => {
      const count = points.byteLength / 8 + AMBIENT_TILES;
      const data = new Uint8Array(count * 8);
      data.set(new Uint8Array(points));
      const vao = gl.createVertexArray();
      gl.bindVertexArray(vao);
      gl.bindBuffer(gl.ARRAY_BUFFER, gl.createBuffer());
      gl.bufferData(gl.ARRAY_BUFFER, new Float32Array([-1, -1, 1, -1, -1, 1, 1, 1]), gl.STATIC_DRAW);
      gl.enableVertexAttribArray(0);
      gl.vertexAttribPointer(0, 2, gl.FLOAT, false, 0, 0);
      gl.bindBuffer(gl.ARRAY_BUFFER, gl.createBuffer());
      gl.bufferData(gl.ARRAY_BUFFER, data, gl.STATIC_DRAW);
      for (const [slot, n, type, at] of [[1, 2, gl.SHORT, 0], [2, 4, gl.UNSIGNED_BYTE, 4]]) {
        gl.enableVertexAttribArray(slot);
        gl.vertexAttribPointer(slot, n, type, true, 8, at);
        gl.vertexAttribDivisor(slot, 1);
      }
      return { count, vao, art };
    });
  }

  const [photos, first] = await Promise.all([texture(gl, `${base}photos.webp`, 3), shape(side)]);
  let current = { side, ...first };

  // A grid, so the soft painting underneath bends with the wings.
  const cells = 40;
  const grid = [];
  for (let y = 0; y < cells; y++) {
    for (let x = 0; x < cells; x++) {
      for (const [dx, dy] of [[0, 0], [1, 0], [0, 1], [0, 1], [1, 0], [1, 1]]) {
        grid.push((x + dx) / cells * 2 - 1, (y + dy) / cells * 2 - 1);
      }
    }
  }
  const sheet = gl.createVertexArray();
  gl.bindVertexArray(sheet);
  gl.bindBuffer(gl.ARRAY_BUFFER, gl.createBuffer());
  gl.bufferData(gl.ARRAY_BUFFER, new Float32Array(grid), gl.STATIC_DRAW);
  gl.enableVertexAttribArray(0);
  gl.vertexAttribPointer(0, 2, gl.FLOAT, false, 0, 0);

  gl.enable(gl.BLEND);
  gl.blendFunc(gl.ONE, gl.ONE_MINUS_SRC_ALPHA);

  function draw({ time = 0, form = 1, scatter = 0, pointer = [0, 0], lens = 0 } = {}) {
    const ratio = Math.min(window.devicePixelRatio || 1, 2);
    const width = Math.round(canvas.clientWidth * ratio);
    const height = Math.round(canvas.clientHeight * ratio);
    if (!width || !height) return;
    if (canvas.width !== width || canvas.height !== height) {
      canvas.width = width;
      canvas.height = height;
    }
    const layout = phoenixLayout(width, height);
    if (layout.side !== current.side) {
      // Keep drawing the old bird until the other one has loaded.
      void shape(layout.side).then((next) => { current = { side: layout.side, ...next }; }, () => {});
    }
    const aspect = width / height;
    const half = CAMERA.fov * CAMERA.distance;
    gl.viewport(0, 0, width, height);
    gl.clearColor(0, 0, 0, 0);
    gl.clear(gl.COLOR_BUFFER_BIT | gl.DEPTH_BUFFER_BIT);

    for (const pass of [glow, tiles]) {
      const u = pass.u;
      gl.useProgram(pass.p);
      gl.uniform1f(u.time, time);
      gl.uniform1f(u.form, form);
      gl.uniform1f(u.scatter, scatter);
      gl.uniform1f(u.lens, lens);
      gl.uniform1f(u.fov, CAMERA.fov);
      gl.uniform1f(u.dist, CAMERA.distance);
      gl.uniform1f(u.aspect, aspect);
      gl.uniform2fv(u.size, layout.size);
      gl.uniform2fv(u.offset, layout.offset);
      gl.uniform2f(u.pointer, pointer[0] * half * aspect - layout.offset[0], pointer[1] * half - layout.offset[1]);
      gl.uniform1i(u.side, current.side ? 1 : 0);
      gl.uniform1i(u.paper, isPaper() ? 1 : 0);
      gl.uniform1i(u.photos, 0);
      gl.activeTexture(gl.TEXTURE0);
      if (pass === glow) {
        gl.disable(gl.DEPTH_TEST);
        gl.bindTexture(gl.TEXTURE_2D, current.art);
        gl.bindVertexArray(sheet);
        gl.drawArrays(gl.TRIANGLES, 0, cells * cells * 6);
      } else {
        gl.enable(gl.DEPTH_TEST);
        gl.bindTexture(gl.TEXTURE_2D, photos);
        gl.bindVertexArray(current.vao);
        gl.drawArraysInstanced(gl.TRIANGLE_STRIP, 0, 4, current.count);
      }
    }
  }

  return { draw };
}
