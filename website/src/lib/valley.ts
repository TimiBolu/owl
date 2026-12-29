// Draws the hero's painting so that it has depth: what is near moves more than what is far as the
// cursor or the page moves, the leaves stir, the river glints and light falls from the sun.
// The painting itself is an <img> under the canvas, so the page is whole without any of this.

const VERTEX = "attribute vec2 p; varying vec2 v; void main(){ v = p * .5 + .5; v.y = 1. - v.y; gl_Position = vec4(p, 0., 1.); }";

const FRAGMENT = `precision highp float;
varying vec2 v;
uniform sampler2D art; uniform vec2 size, mouse; uniform float time, down;
const float ASPECT = 16. / 9.;
const vec2 SUN = vec2(.505, .54);
float hash(vec2 p){ return fract(sin(dot(p, vec2(127.1, 311.7))) * 43758.5453); }
float noise(vec2 p){ vec2 i = floor(p), f = fract(p); f = f*f*(3.-2.*f);
  return mix(mix(hash(i), hash(i+vec2(1,0)), f.x), mix(hash(i+vec2(0,1)), hash(i+vec2(1,1)), f.x), f.y); }
// 0 is the sky and 1 the leaves in front: low in the picture is near, and so are its lower corners.
float near(vec2 p){
  float hills = smoothstep(.48, .92, p.y) * .5;
  float side = smoothstep(.27, .48, abs(p.x - .5)) * smoothstep(.45, .75, p.y);
  return clamp(max(hills + smoothstep(.8, .95, p.y) * .5, side * .95), 0., 1.);
}
void main(){
  // Cover the box, holding on to the bottom of the picture, with a little to spare at the edges.
  float box = size.x / size.y;
  vec2 p = v;
  if (box > ASPECT) p.y = 1. - (1. - p.y) * ASPECT / box; else p.x = .5 + (p.x - .5) * box / ASPECT;
  p = (p - vec2(.5, 1.)) * .95 + vec2(.5, .985);
  float d = near(p);
  p += mouse * vec2(.02, .007) * (d - .12);
  p.y += down * (d - .55) * .1;
  float leaf = smoothstep(.7, 1., d);
  p.x += (sin(time * .9 + p.y * 9. + p.x * 5.) * .0022 + sin(time * 1.7 + p.x * 21.) * .0008) * leaf;
  p.x += sin(time * .05) * .012 * smoothstep(.2, .32, abs(p.x - .5)) * smoothstep(.42, .3, p.y); // clouds
  vec3 c = texture2D(art, clamp(p, .001, .999)).rgb;

  float light = dot(c, vec3(.3, .59, .11));
  float river = smoothstep(.09, .02, abs(p.x - .52)) * smoothstep(.66, .7, p.y) * smoothstep(.87, .83, p.y) * smoothstep(.45, .7, light);
  c += vec3(1., .86, .55) * river * smoothstep(.62, .85, noise(vec2(p.x * 90., p.y * 420. - time * 1.4))) * .4;

  vec2 ray = (p - SUN) * vec2(ASPECT, 1.);
  float far = length(ray), turn = atan(ray.y, ray.x);
  float beams = noise(vec2(turn * 7., time * .12)) * .6 + noise(vec2(turn * 17., -time * .17)) * .4;
  c += vec3(1., .78, .36) * smoothstep(.45, .95, beams) * exp(-far * 2.6) * .3 * (1. - leaf);
  c += vec3(1., .8, .4) * exp(-far * 7.) * (.1 + .03 * sin(time * .8));
  gl_FragColor = vec4(c, 1.);
}`;

export function paintValley(canvas: HTMLCanvasElement, image: HTMLImageElement): () => void {
  const gl = canvas.getContext("webgl", { alpha: false, antialias: false });
  if (!gl) throw new Error("no WebGL");
  const program = gl.createProgram()!;
  for (const [kind, source] of [[gl.VERTEX_SHADER, VERTEX], [gl.FRAGMENT_SHADER, FRAGMENT]] as const) {
    const shader = gl.createShader(kind)!;
    gl.shaderSource(shader, source);
    gl.compileShader(shader);
    if (!gl.getShaderParameter(shader, gl.COMPILE_STATUS)) throw new Error(gl.getShaderInfoLog(shader) ?? "shader");
    gl.attachShader(program, shader);
  }
  gl.linkProgram(program);
  gl.useProgram(program);
  gl.bindBuffer(gl.ARRAY_BUFFER, gl.createBuffer());
  gl.bufferData(gl.ARRAY_BUFFER, new Float32Array([-1, -1, 3, -1, -1, 3]), gl.STATIC_DRAW);
  const p = gl.getAttribLocation(program, "p");
  gl.enableVertexAttribArray(p);
  gl.vertexAttribPointer(p, 2, gl.FLOAT, false, 0, 0);
  gl.bindTexture(gl.TEXTURE_2D, gl.createTexture());
  gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGB, gl.RGB, gl.UNSIGNED_BYTE, image);
  for (const [k, value] of [[gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE], [gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE], [gl.TEXTURE_MIN_FILTER, gl.LINEAR]]) gl.texParameteri(gl.TEXTURE_2D, k, value);
  const at = Object.fromEntries(["size", "mouse", "time", "down"].map((name) => [name, gl.getUniformLocation(program, name)]));

  const goal = { x: 0, y: 0 }, now = { x: 0, y: 0 };
  let frame = 0;
  const draw = (ms: number) => {
    frame = requestAnimationFrame(draw);
    const scale = Math.min(devicePixelRatio, 1.5);
    const w = Math.round(canvas.clientWidth * scale), h = Math.round(canvas.clientHeight * scale);
    if (canvas.width !== w || canvas.height !== h) {
      canvas.width = w;
      canvas.height = h;
      gl.viewport(0, 0, w, h);
    }
    now.x += (goal.x - now.x) * 0.05;
    now.y += (goal.y - now.y) * 0.05;
    gl.uniform2f(at.size, w, h);
    gl.uniform2f(at.mouse, now.x, now.y);
    gl.uniform1f(at.time, ms / 1000);
    gl.uniform1f(at.down, Math.min(1, Math.max(0, scrollY / canvas.clientHeight)));
    gl.drawArrays(gl.TRIANGLES, 0, 3);
  };
  const point = (e: globalThis.PointerEvent) => {
    goal.x = (e.clientX / innerWidth) * 2 - 1;
    goal.y = (e.clientY / innerHeight) * 2 - 1;
  };
  addEventListener("pointermove", point, { passive: true });
  // It runs only while it can be seen.
  const seen = new IntersectionObserver(([entry]) => {
    cancelAnimationFrame(frame);
    if (entry.isIntersecting) frame = requestAnimationFrame(draw);
  });
  seen.observe(canvas);
  return () => {
    cancelAnimationFrame(frame);
    seen.disconnect();
    removeEventListener("pointermove", point);
  };
}
