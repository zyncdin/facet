// The repository as a city, and the agents at work in it.
//
// The city is monochrome on purpose: colour belongs to the agents. A slice an agent has
// mounted is a column of its light on every file the slice draws from; staged edits climb
// those buildings as rings; a commit sends a wave across the ground and leaves the building
// warm for a while. Nothing here moves unless something happened in the repository, apart
// from the slow drift of an idle camera.

import * as THREE from "three";
import { OrbitControls } from "three/addons/controls/OrbitControls.js";
import { EffectComposer } from "three/addons/postprocessing/EffectComposer.js";
import { RenderPass } from "three/addons/postprocessing/RenderPass.js";
import { UnrealBloomPass } from "three/addons/postprocessing/UnrealBloomPass.js";
import { OutputPass } from "three/addons/postprocessing/OutputPass.js";
import { CSS2DObject, CSS2DRenderer } from "three/addons/renderers/CSS2DRenderer.js";
import { mergeGeometries } from "three/addons/utils/BufferGeometryUtils.js";
import { planCity } from "./layout.js";
import { HEAT_HALF_LIFE, createPresence, doing, plural, reconcile, take } from "./presence.js";
import { buildOf, isOutdated } from "./renew.js";

// The city at night. The sky is darkest overhead; the haze of the city's own light sits on
// the horizon, and the far ground fades into it.
const NIGHT = 0x060912;
const HAZE = 0x17223d;
const GROUND = 0x0a0f1b;
const PLATE = 0x111a2d;
const BLOCK = 0x172138;
const PLATE_EDGE = 0x34466f;
/** A window somebody left the light on in: the only light the city has of its own. */
const WINDOW = new THREE.Color("#cdd6ec");
const AGENT_HUES = ["#ffb547", "#4fd8ff", "#ff6fae", "#b6f36a", "#a58bff", "#3ff0c0", "#ff8a4f", "#7fb0ff"];
const CONFLICT = new THREE.Color("#ff3b3b");
const PERSON = new THREE.Color("#c3d0ee");
const USES = new THREE.Color("#7fb0ff");
const USED_BY = new THREE.Color("#ffd28a");

const still = window.matchMedia("(prefers-reduced-motion: reduce)").matches;
const loadedAt = Date.now();
const $ = (id) => document.getElementById(id);

// ---------------------------------------------------------------------------------------
// Scene

const stage = $("stage");
let renderer;
try {
  renderer = new THREE.WebGLRenderer({ antialias: true, powerPreference: "high-performance" });
} catch (error) {
  fail("This view needs WebGL, which this browser did not provide.", "The classic view works without it.");
  throw error;
}
renderer.setPixelRatio(Math.min(window.devicePixelRatio, 2));
renderer.toneMapping = THREE.ACESFilmicToneMapping;
renderer.toneMappingExposure = 1.12;
stage.appendChild(renderer.domElement);

const labels = new CSS2DRenderer();
labels.domElement.className = "labels";
stage.appendChild(labels.domElement);

const scene = new THREE.Scene();
scene.background = new THREE.Color(NIGHT);
// Moonlight from one side, a faint cold light from the other, so every building has a
// bright wall, a dim wall and a roof that are told apart.
scene.add(new THREE.HemisphereLight(0xb4c2e4, 0x05070d, 0.8));
const moon = new THREE.DirectionalLight(0xe2e9ff, 2.7);
moon.position.set(0.22, 0.9, 0.8);
scene.add(moon);
const fill = new THREE.DirectionalLight(0x6176b4, 1.1);
fill.position.set(0.9, 0.4, -0.25);
scene.add(fill);

const sky = new THREE.Mesh(
  new THREE.SphereGeometry(1, 48, 24),
  new THREE.ShaderMaterial({
    side: THREE.BackSide,
    depthWrite: false,
    fog: false,
    uniforms: { night: { value: new THREE.Color(NIGHT) }, haze: { value: new THREE.Color(HAZE) } },
    vertexShader: `
      varying vec3 vDir;
      void main() {
        vDir = position;
        gl_Position = projectionMatrix * modelViewMatrix * vec4(position, 1.0);
      }`,
    fragmentShader: `
      uniform vec3 night;
      uniform vec3 haze;
      varying vec3 vDir;
      void main() {
        float up = normalize(vDir).y;
        float low = 1.0 - smoothstep(0.0, 0.3, up);
        gl_FragColor = vec4(mix(night, haze, low * low), 1.0);
      }`,
  }),
);
sky.renderOrder = -1;
scene.add(sky);

const camera = new THREE.PerspectiveCamera(30, 1, 0.5, 5000);
const controls = new OrbitControls(camera, renderer.domElement);
controls.enableDamping = true;
controls.dampingFactor = 0.08;
controls.maxPolarAngle = Math.PI * 0.47;
controls.autoRotateSpeed = 0.2;

const composer = new EffectComposer(renderer);
composer.addPass(new RenderPass(scene, camera));
const bloom = new UnrealBloomPass(new THREE.Vector2(1, 1), 0.6, 0.62, 0.8);
composer.addPass(bloom);
composer.addPass(new OutputPass());

/** Whether the view is still the one the page chose: it is fitted again when the window changes. */
let untouched = true;
function resize() {
  const { clientWidth: width, clientHeight: height } = stage;
  renderer.setSize(width, height);
  composer.setSize(width, height);
  labels.setSize(width, height);
  camera.aspect = width / Math.max(height, 1);
  camera.updateProjectionMatrix();
  if (city && untouched && !flight) home(false);
}
window.addEventListener("resize", resize);

// ---------------------------------------------------------------------------------------
// The city

/** Everything drawn for the current set of files. Rebuilt when the files change. */
let city = null;
const cityGroup = new THREE.Group();
scene.add(cityGroup);

const unitBox = new THREE.BoxGeometry(1, 1, 1).translate(0, 0.5, 0);
const matrix = new THREE.Matrix4();
const position = new THREE.Vector3();
const scale = new THREE.Vector3();
const upright = new THREE.Quaternion();

/** The size of one window, set for each city: a typical building is a few windows wide. */
const facade = { uCell: { value: 1 }, uFloor: { value: 1 }, uWindow: { value: WINDOW } };

function buildingMaterial() {
  const material = new THREE.MeshStandardMaterial({ roughness: 0.8, metalness: 0.1 });
  // A building is a dark body with rows of windows. Few are lit while nobody is there. An
  // agent that holds the building lights them in its colour: some to read, most to edit.
  material.onBeforeCompile = (shader) => {
    Object.assign(shader.uniforms, facade);
    shader.vertexShader = shader.vertexShader
      .replace(
        "#include <common>",
        `#include <common>
        attribute vec3 glow;
        attribute vec3 dims;
        attribute float seed;
        varying vec3 vGlow;
        varying vec3 vLocal;
        varying vec3 vDims;
        varying vec3 vFace;
        varying float vSeed;`,
      )
      .replace(
        "#include <begin_vertex>",
        `#include <begin_vertex>
        vGlow = glow;
        vLocal = position;
        vDims = dims;
        vFace = normal;
        vSeed = seed;`,
      );
    shader.fragmentShader = shader.fragmentShader
      .replace(
        "#include <common>",
        `#include <common>
        uniform float uCell;
        uniform float uFloor;
        uniform vec3 uWindow;
        varying vec3 vGlow;
        varying vec3 vLocal;
        varying vec3 vDims;
        varying vec3 vFace;
        varying float vSeed;
        float windowHash(vec2 p) { return fract(sin(dot(p, vec2(127.1, 311.7))) * 43758.5453123); }`,
      )
      .replace(
        "#include <color_fragment>",
        `#include <color_fragment>
        bool roof = vFace.y > 0.5;
        float held = max(vGlow.r, max(vGlow.g, vGlow.b));
        float lit = 0.0;
        float idle = 0.0;
        if (roof) {
          // The edge of a roof catches the light, which keeps one building apart from the next.
          vec2 edge = (0.5 - abs(vLocal.xz)) * vDims.xz;
          float rim = 1.0 - smoothstep(0.0, uCell * 0.14, min(edge.x, edge.y));
          diffuseColor.rgb *= 1.0 + rim * 0.7;
        } else {
          bool side = abs(vFace.x) > 0.5;
          float wall = side ? vDims.z : vDims.x;
          float cols = max(floor(wall / uCell + 0.5), 1.0);
          float rows = max(floor(vDims.y / uFloor + 0.5), 1.0);
          vec2 at = vec2(((side ? vLocal.z : vLocal.x) + 0.5) * cols, vLocal.y * rows);
          vec2 pane = fract(at);
          float glass = smoothstep(0.16, 0.24, pane.x) * smoothstep(0.84, 0.76, pane.x)
            * smoothstep(0.3, 0.4, pane.y) * smoothstep(0.82, 0.72, pane.y);
          // Windows too small to draw give way to their average, so far buildings do not shimmer.
          float fine = 1.0 - smoothstep(0.3, 0.75, max(fwidth(at.x), fwidth(at.y)));
          float chance = windowHash(floor(at) + vec2(vSeed * 91.0 + (side ? 13.0 : 0.0), vSeed * 37.0 + (vFace.x + vFace.z > 0.0 ? 5.0 : 0.0)));
          float share = clamp(0.28 + held * 0.95, 0.0, 0.94);
          lit = mix(share * 0.3, step(1.0 - share, chance) * glass, fine);
          idle = mix(0.015, step(0.95, chance) * glass, fine);
          // Darker at street level, where the light of the sky does not reach.
          diffuseColor.rgb *= mix(0.42, 1.0, smoothstep(0.0, uFloor * 3.5, vLocal.y * vDims.y)) * mix(0.94, 1.08, vLocal.y);
          diffuseColor.rgb *= 1.0 - 0.22 * glass * fine;
        }`,
      )
      .replace(
        "#include <emissivemap_fragment>",
        `#include <emissivemap_fragment>
        totalEmissiveRadiance += roof ? vGlow * 0.3 : vGlow * (lit * 1.75 + 0.07) + uWindow * idle * 0.42;`,
      );
  };
  return material;
}

/** A number in [0, 1) that is always the same for the same path. */
function chanceOf(path) {
  let hash = 0;
  for (let i = 0; i < path.length; i += 1) hash = (hash * 31 + path.charCodeAt(i)) >>> 0;
  return (hash % 1000) / 1000;
}

function tone(path) {
  // Small differences of grey tell the kinds of file apart without spending colour on them.
  const jitter = (chanceOf(path) - 0.5) * 0.06;
  const isTest = /(^|\/)(tests?|__tests__|spec)\/|\.(test|spec)\.|_test\./.test(path);
  const isProse = /\.(md|mdx|txt|json|jsonc|toml|ya?ml|lock|sql)$/.test(path);
  const color = new THREE.Color(isTest ? 0x3d465c : isProse ? 0x6a7186 : 0x525b72);
  return color.offsetHSL(0, 0, jitter);
}

/** The light a held building throws on the streets around it. */
const poolMaterial = new THREE.ShaderMaterial({
  transparent: true,
  depthWrite: false,
  blending: THREE.AdditiveBlending,
  polygonOffset: true,
  polygonOffsetFactor: -2,
  polygonOffsetUnits: -2,
  vertexShader: `
    attribute vec3 glow;
    varying vec3 vGlow;
    varying vec2 vAt;
    void main() {
      vGlow = glow;
      vAt = uv * 2.0 - 1.0;
      // A building nobody holds throws no light, and its pool is not drawn at all.
      gl_Position = dot(glow, vec3(1.0)) < 0.004
        ? vec4(2.0, 2.0, 2.0, 1.0)
        : projectionMatrix * modelViewMatrix * instanceMatrix * vec4(position, 1.0);
    }`,
  fragmentShader: `
    varying vec3 vGlow;
    varying vec2 vAt;
    void main() {
      float fall = max(1.0 - length(vAt), 0.0);
      gl_FragColor = vec4(vGlow * fall * fall * 1.1, 1.0);
    }`,
});
const poolQuad = new THREE.PlaneGeometry(1, 1).rotateX(-Math.PI / 2);

/** The city stands in the faint light it gives off, which is what sets it apart from the dark around it. */
const lightOfTheCity = new THREE.Mesh(
  poolQuad,
  new THREE.ShaderMaterial({
    transparent: true,
    depthWrite: false,
    blending: THREE.AdditiveBlending,
    polygonOffset: true,
    polygonOffsetFactor: -4,
    polygonOffsetUnits: -4,
    uniforms: { haze: { value: new THREE.Color(HAZE) } },
    vertexShader: `
      varying vec2 vAt;
      void main() {
        vAt = uv * 2.0 - 1.0;
        gl_Position = projectionMatrix * modelViewMatrix * vec4(position, 1.0);
      }`,
    fragmentShader: `
      uniform vec3 haze;
      varying vec2 vAt;
      void main() {
        float fall = max(1.0 - length(vAt), 0.0);
        gl_FragColor = vec4(haze * fall * fall * 1.6, 1.0);
      }`,
  }),
);
scene.add(lightOfTheCity);

function buildCity(files, risen) {
  const plan = planCity(files);
  const count = plan.buildings.length;
  const tallest = plan.buildings.reduce((max, b) => Math.max(max, b.h), 1);
  const middle = (values) => values.sort((a, b) => a - b)[Math.floor(values.length / 2)] ?? 1;
  // The side of a typical building: the measure for everything that has to suit one building
  // whether the city holds a hundred files or ten thousand.
  const unit = middle(plan.buildings.map((b) => Math.sqrt(b.w * b.d)));
  // A typical building stands a little over twice as tall as it is wide, and the tallest
  // stays under a fifth of the city's width.
  const lift = Math.min((plan.size * 0.2) / tallest, (unit * 2.3) / middle(plan.buildings.map((b) => b.h)));
  const previous = city;

  facade.uCell.value = unit / 4.5;
  facade.uFloor.value = unit / 3.2;

  const group = new THREE.Group();
  // The ground runs out to where the haze has taken it, so the city has no edge of the world.
  const ground = new THREE.Mesh(
    new THREE.PlaneGeometry(plan.size * 60, plan.size * 60),
    new THREE.MeshStandardMaterial({ color: GROUND, roughness: 1 }),
  );
  ground.rotation.x = -Math.PI / 2;
  ground.position.y = -0.02;
  group.add(ground);

  const districtLabels = [];
  const named = plan.districts.filter((d) => d.depth <= 2);
  const outer = named.filter((d) => d.depth === 1);
  const blocks = named.filter((d) => d.depth === 2);
  const thick = plan.size * 0.004;
  const plates = new THREE.InstancedMesh(unitBox, new THREE.MeshStandardMaterial({ roughness: 1 }), named.length);
  const outline = [];
  named.forEach((district, i) => {
    // A block lies on the plate of its district, a hair above it.
    const lifted = district.depth === 2 ? thick : 0;
    matrix.compose(position.set(district.x, lifted, district.z), upright, scale.set(district.w, district.depth === 2 ? thick * 0.12 : thick, district.d));
    plates.setMatrixAt(i, matrix);
    plates.setColorAt(i, new THREE.Color(district.depth === 2 ? BLOCK : PLATE));
    const [x0, x1, z0, z1] = [district.x - district.w / 2, district.x + district.w / 2, district.z - district.d / 2, district.z + district.d / 2];
    const y = thick * (district.depth === 2 ? 1.14 : 1) + 0.02;
    outline.push(x0, y, z0, x1, y, z0, x1, y, z0, x1, y, z1, x1, y, z1, x0, y, z1, x0, y, z1, x0, y, z0);
  });
  group.add(plates);
  const lines = new THREE.BufferGeometry();
  lines.setAttribute("position", new THREE.Float32BufferAttribute(outline, 3));
  group.add(new THREE.LineSegments(lines, new THREE.LineBasicMaterial({ color: PLATE_EDGE })));
  [...named]
    .filter((district) => district.w * district.d > plan.size * plan.size * 0.004)
    .sort((a, b) => b.w * b.d - a.w * a.d)
    .slice(0, 36)
    .forEach((district) => {
      const element = document.createElement("div");
      element.className = district.depth === 1 ? "district outer" : "district";
      element.textContent = district.name;
      const label = new CSS2DObject(element);
      label.position.set(district.x, thick * 1.2, district.z + district.d / 2);
      label.center.set(0.5, 0);
      label.userData.span = Math.max(district.w, district.d);
      group.add(label);
      districtLabels.push(label);
    });

  const geometry = unitBox.clone();
  const glow = new THREE.InstancedBufferAttribute(new Float32Array(count * 3), 3);
  glow.setUsage(THREE.DynamicDrawUsage);
  geometry.setAttribute("glow", glow);
  const dims = new THREE.InstancedBufferAttribute(new Float32Array(count * 3), 3);
  const seed = new THREE.InstancedBufferAttribute(new Float32Array(count), 1);
  geometry.setAttribute("dims", dims);
  geometry.setAttribute("seed", seed);
  const mesh = new THREE.InstancedMesh(geometry, buildingMaterial(), count);
  mesh.frustumCulled = false;
  // The pools of light share the buildings' glow: one number lights the windows and the street.
  const poolGeometry = poolQuad.clone();
  poolGeometry.setAttribute("glow", glow);
  const pools = new THREE.InstancedMesh(poolGeometry, poolMaterial, count);
  pools.frustumCulled = false;
  const index = new Map();
  plan.buildings.forEach((building, i) => {
    building.h *= lift;
    // A file at the root of the repository stands on the ground, the others on their plate.
    building.base = building.district ? thick : 0;
    building.delay = (Math.hypot(building.x, building.z) / plan.size) * 1.3;
    index.set(building.path, i);
    mesh.setColorAt(i, tone(building.path));
    dims.setXYZ(i, building.w, building.h, building.d);
    seed.setX(i, chanceOf(building.path));
    const spill = Math.max(unit * 3.4, plan.size * 0.024);
    matrix.compose(position.set(building.x, building.base + thick * 0.3, building.z), upright, scale.set(building.w + spill, 1, building.d + spill));
    pools.setMatrixAt(i, matrix);
  });
  group.add(mesh);
  group.add(pools);

  const next = {
    files,
    plan,
    unit,
    group,
    mesh,
    glow,
    index,
    districtLabels,
    heat: new Float32Array(count),
    heatColor: new Float32Array(count * 3),
    held: new Float32Array(count * 3),
    hot: new Set(),
    bornAt: risen ? -Infinity : performance.now() / 1000,
    settled: false,
  };
  // What was warm stays warm across a rebuild.
  if (previous) {
    for (const i of previous.hot) {
      const j = index.get(previous.plan.buildings[i].path);
      if (j === undefined) continue;
      next.heat[j] = previous.heat[i];
      next.heatColor.set(previous.heatColor.subarray(i * 3, i * 3 + 3), j * 3);
      next.hot.add(j);
    }
    cityGroup.remove(previous.group);
    previous.districtLabels.forEach((label) => label.element.remove());
    // Buildings are numbered anew, so what was pointed at is let go.
    hovered = -1;
    fit(hoverFrame, -1);
    describe(-1);
    select(-1);
  }
  cityGroup.add(group);
  city = next;
  city.tallest = tallest * lift;
  raise(1e9 * Number(risen));
  scene.fog = new THREE.FogExp2(HAZE, 0.3 / plan.size);
  sky.scale.setScalar(plan.size * 22);
  lightOfTheCity.scale.set(plan.size * 3.4, 1, plan.size * 3.4);
  lightOfTheCity.position.y = 0.01;
  // The view reaches across the largest city, and stays precise in the smallest.
  camera.near = Math.max(0.5, plan.size * 0.002);
  camera.far = plan.size * 48;
  camera.updateProjectionMatrix();
  controls.minDistance = Math.min(plan.size * 0.08, unit * 2);
  controls.maxDistance = plan.size * 3.6;
  if (!previous) {
    home(false);
    if (!risen) arrive();
  }
  relight();
  $("counts").textContent = `${plural(count, "file")} in ${plural(blocks.length || outer.length, "district")}`;
}

const ease = (t) => (t < 0.5 ? 4 * t * t * t : 1 - Math.pow(-2 * t + 2, 3) / 2);

/** Sets every building to its height `seconds` after the city appeared. */
function raise(seconds) {
  const { plan, mesh } = city;
  let done = true;
  plan.buildings.forEach((b, i) => {
    const t = Math.min(Math.max((seconds - b.delay) / 0.9, 0), 1);
    if (t < 1) done = false;
    matrix.compose(position.set(b.x, b.base, b.z), upright, scale.set(b.w, Math.max(b.h * ease(t), 0.01), b.d));
    mesh.setMatrixAt(i, matrix);
  });
  mesh.instanceMatrix.needsUpdate = true;
  if (done) {
    mesh.computeBoundingSphere();
    city.settled = true;
  }
}

const top = (i) => {
  const b = city.plan.buildings[i];
  return new THREE.Vector3(b.x, b.h + b.base, b.z);
};

// ---------------------------------------------------------------------------------------
// Agents and what they hold

/** Who holds what, as the events say: see `presence.js`. */
const presence = createPresence();
const { agents, owners, ledger, commits } = presence;
let activeAtLoad = new Set();

/** What the scene adds to an agent: its colour, and a last word that lingers in the roster. */
function dress(agent) {
  agent.color ??= new THREE.Color(AGENT_HUES[agent.order % AGENT_HUES.length]);
  agent.note ??= "";
  agent.noteUntil ??= 0;
  return agent;
}

const beamMaterial = new THREE.ShaderMaterial({
  transparent: true,
  depthWrite: false,
  blending: THREE.AdditiveBlending,
  side: THREE.DoubleSide,
  vertexShader: `
    attribute vec3 hue;
    attribute float power;
    varying vec3 vHue;
    varying vec2 vAt;
    varying float vPower;
    void main() {
      vHue = hue;
      vAt = uv;
      vPower = power;
      gl_Position = projectionMatrix * modelViewMatrix * instanceMatrix * vec4(position, 1.0);
    }`,
  fragmentShader: `
    varying vec3 vHue;
    varying vec2 vAt;
    varying float vPower;
    void main() {
      // Bright along its middle and gone at its sides, strongest where it leaves the roof.
      float across = 1.0 - abs(vAt.x - 0.5) * 2.0;
      float core = across * across * across;
      float fade = pow(1.0 - vAt.y, 2.2);
      gl_FragColor = vec4(vHue * (0.55 + core * 1.25), core * fade * vPower);
    }`,
});
/** Two upright planes crossed at a right angle: a column of light that is soft from any side. */
const beamShape = (() => {
  const plane = new THREE.PlaneGeometry(1, 1).translate(0, 0.5, 0);
  return mergeGeometries([plane, plane.clone().rotateY(Math.PI / 2)]);
})();
let beams = null;
const markers = new Map();

/** Redraws the standing light: the glow of held buildings, their beams and the agents' markers. */
function relight() {
  if (!city) return;
  city.held.fill(0);
  const columns = [];
  for (const agent of agents.values()) {
    const mine = [];
    for (const tx of agent.tx.values()) {
      for (const path of tx.files) {
        const i = city.index.get(path);
        if (i === undefined) continue;
        // A file being edited is lit more strongly than one that is only read.
        const strength = tx.edits.has(path) ? 0.7 : 0.26;
        const rgb = [agent.color.r, agent.color.g, agent.color.b];
        for (let c = 0; c < 3; c += 1) {
          city.held[i * 3 + c] = Math.max(city.held[i * 3 + c], rgb[c] * strength);
        }
        columns.push({ i, color: agent.color, power: tx.edits.has(path) ? 0.9 : 0.42 });
        mine.push(i);
      }
    }
    mark(agent, mine);
  }
  if (beams) {
    cityGroup.remove(beams);
    beams.geometry.dispose();
  }
  beams = null;
  if (columns.length > 0) {
    const geometry = beamShape.clone();
    const hue = new THREE.InstancedBufferAttribute(new Float32Array(columns.length * 3), 3);
    const power = new THREE.InstancedBufferAttribute(new Float32Array(columns.length), 1);
    geometry.setAttribute("hue", hue);
    geometry.setAttribute("power", power);
    beams = new THREE.InstancedMesh(geometry, beamMaterial, columns.length);
    beams.frustumCulled = false;
    const reach = Math.max(city.plan.size * 0.3, city.tallest * 1.4);
    columns.forEach(({ i, color, power: strength }, n) => {
      const b = city.plan.buildings[i];
      // Wide enough to be found from above the largest city.
      const width = Math.max(Math.min(b.w, b.d) * 0.8, city.unit * 0.5, city.plan.size * 0.007);
      matrix.compose(top(i), upright, scale.set(width, reach, width));
      beams.setMatrixAt(n, matrix);
      hue.setXYZ(n, color.r, color.g, color.b);
      power.setX(n, strength);
    });
    cityGroup.add(beams);
  }
  for (let i = 0; i < city.plan.buildings.length; i += 1) shine(i);
  city.glow.needsUpdate = true;
  roster();
}

/** Writes the light of building `i`: what holds it, plus what is left of its warmth. */
function shine(i) {
  const { glow, held, heat, heatColor } = city;
  // While a building is hot, its warmth shows instead of the light of whoever holds it:
  // a conflict stays red on a file an agent has lit in its own colour.
  const warmth = heat[i];
  const steady = 1 - Math.min(heat[i], 1);
  glow.setXYZ(
    i,
    held[i * 3] * steady + heatColor[i * 3] * warmth,
    held[i * 3 + 1] * steady + heatColor[i * 3 + 1] * warmth,
    held[i * 3 + 2] * steady + heatColor[i * 3 + 2] * warmth,
  );
}

function warm(paths, color, amount = 1) {
  for (const path of paths) {
    const i = city?.index.get(path);
    if (i === undefined) continue;
    city.heat[i] = Math.max(city.heat[i], amount);
    city.heatColor.set([color.r, color.g, color.b], i * 3);
    city.hot.add(i);
    shine(i);
  }
  if (city) city.glow.needsUpdate = true;
}

function cool(dt) {
  if (!city || city.hot.size === 0) return;
  const keep = Math.pow(0.5, dt / HEAT_HALF_LIFE);
  for (const i of city.hot) {
    city.heat[i] *= keep;
    if (city.heat[i] < 0.004) {
      city.heat[i] = 0;
      city.hot.delete(i);
    }
    shine(i);
  }
  city.glow.needsUpdate = true;
}

/** Keeps a named marker over the buildings an agent holds. */
function mark(agent, held) {
  let marker = markers.get(agent.id);
  if (held.length === 0) {
    if (marker) {
      scene.remove(marker.object);
      marker.element.remove();
      markers.delete(agent.id);
    }
    return;
  }
  if (!marker) {
    const element = document.createElement("div");
    element.className = "agent-marker";
    element.style.setProperty("--hue", `#${agent.color.getHexString()}`);
    const pill = document.createElement("span");
    pill.className = "pill";
    pill.textContent = agent.id;
    const stem = document.createElement("i");
    stem.className = "stem";
    element.append(pill, stem);
    const object = new CSS2DObject(element);
    object.center.set(0.5, 1);
    scene.add(object);
    marker = { object, element, goal: new THREE.Vector3(), placed: false };
    markers.set(agent.id, marker);
  }
  const centre = new THREE.Vector3();
  let highest = 0;
  for (const i of held) {
    const at = top(i);
    centre.add(at);
    highest = Math.max(highest, at.y);
  }
  marker.goal.copy(centre.divideScalar(held.length)).setY(highest + city.unit * 0.5);
  if (!marker.placed || still) marker.object.position.copy(marker.goal);
  marker.placed = true;
}

// ---------------------------------------------------------------------------------------
// Effects: what an event looks like while it happens

/** Each effect is `(elapsedSeconds) => stillRunning`. */
const effects = [];
const play = (start, step) => !still && effects.push({ start: start ?? performance.now() / 1000, step });

const squareRing = new THREE.RingGeometry(0.62, 0.7072, 4, 1, Math.PI / 4).rotateX(-Math.PI / 2);
const roundRing = new THREE.RingGeometry(0.965, 1, 96).rotateX(-Math.PI / 2);
const glowing = (color, opacity = 1) =>
  new THREE.MeshBasicMaterial({ color, transparent: true, opacity, blending: THREE.AdditiveBlending, depthWrite: false, side: THREE.DoubleSide });

/** Staged edits: rings climb the building, three in a row. */
function climb(paths, color) {
  if (still) return;
  for (const path of paths) {
    const i = city?.index.get(path);
    if (i === undefined) continue;
    const b = city.plan.buildings[i];
    for (let n = 0; n < 3; n += 1) {
      const ring = new THREE.Mesh(squareRing, glowing(color.clone().multiplyScalar(1.5)));
      ring.scale.set(b.w * 1.5, 1, b.d * 1.5);
      ring.visible = false;
      cityGroup.add(ring);
      play(performance.now() / 1000 + n * 0.28, (t) => {
        if (t < 0) return true;
        ring.visible = true;
        const k = Math.min(t / 1.1, 1);
        ring.position.set(b.x, b.h * k + b.base, b.z);
        ring.material.opacity = 1 - k * k;
        if (k < 1) return true;
        cityGroup.remove(ring);
        ring.material.dispose();
        return false;
      });
    }
  }
}

/** A check in progress: a ring travels up and down the building for as long as it runs. */
function scan(txId, paths, color) {
  if (still || !city) return;
  for (const path of paths) {
    const i = city.index.get(path);
    if (i === undefined) continue;
    const b = city.plan.buildings[i];
    const ring = new THREE.Mesh(squareRing, glowing(color.clone().multiplyScalar(1.4), 0.9));
    ring.scale.set(b.w * 1.55, 1, b.d * 1.55);
    cityGroup.add(ring);
    play(null, (t) => {
      const running = agents.get(owners.get(txId))?.tx.get(txId)?.checking && t < 900;
      ring.position.set(b.x, b.base + b.h * (0.5 - 0.5 * Math.cos(t * Math.PI)), b.z);
      if (running) return true;
      cityGroup.remove(ring);
      ring.material.dispose();
      return false;
    });
  }
}

/** A commit: a wave leaves the building across the ground. */
function wave(paths, color, reach = 0.2) {
  if (still) return;
  for (const path of paths) {
    const i = city?.index.get(path);
    if (i === undefined) continue;
    const b = city.plan.buildings[i];
    const ring = new THREE.Mesh(roundRing, glowing(color.clone().multiplyScalar(1.8)));
    // The wave is drawn over the buildings in its way: a commit is felt across the city.
    ring.material.depthTest = false;
    ring.renderOrder = 2;
    ring.position.set(b.x, city.plan.size * 0.006, b.z);
    cityGroup.add(ring);
    const radius = Math.max(b.w, b.d) + city.plan.size * reach;
    play(null, (t) => {
      const k = Math.min(t / 1.9, 1);
      const r = radius * (1 - Math.pow(1 - k, 3));
      ring.scale.set(r, 1, r);
      ring.material.opacity = Math.pow(1 - k, 1.6);
      if (k < 1) return true;
      cityGroup.remove(ring);
      ring.material.dispose();
      return false;
    });
  }
}

function arc(from, to, color, opacity) {
  const [a, b] = [top(from), top(to)];
  const mid = a.clone().add(b).multiplyScalar(0.5);
  mid.y = Math.max(a.y, b.y) + a.distanceTo(b) * 0.32 + city.plan.size * 0.01;
  const curve = new THREE.QuadraticBezierCurve3(a, mid, b);
  const geometry = new THREE.BufferGeometry().setFromPoints(curve.getPoints(28));
  return new THREE.Line(geometry, new THREE.LineBasicMaterial({ color, transparent: true, opacity, blending: THREE.AdditiveBlending, depthWrite: false }));
}

/** A conflict: the two sides are joined in red for a few seconds. */
function clash(paths, others) {
  // Red marks where the conflict is, not everything the agent holds.
  warm(others.size > 0 ? others : paths, CONFLICT, 1);
  if (still || !city) return;
  const [from, to] = [paths, others].map((set) => [...set].map((p) => city.index.get(p)).filter((i) => i !== undefined));
  const joined = [];
  for (const a of from.slice(0, 4)) for (const b of to.slice(0, 4)) if (a !== b) joined.push(arc(a, b, CONFLICT, 1));
  joined.forEach((line) => cityGroup.add(line));
  play(null, (t) => {
    const k = Math.min(t / 4, 1);
    joined.forEach((line) => (line.material.opacity = (1 - k) * (0.55 + 0.45 * Math.cos(t * 9))));
    if (k < 1) return true;
    joined.forEach((line) => {
      cityGroup.remove(line);
      line.geometry.dispose();
      line.material.dispose();
    });
    return false;
  });
}

/** An edit that policy refused: a red frame closes on the roof it was aimed at. */
function refuse(paths) {
  warm(paths, CONFLICT, 0.95);
  if (still || !city) return;
  for (const path of paths) {
    const i = city.index.get(path);
    if (i === undefined) continue;
    const b = city.plan.buildings[i];
    for (let n = 0; n < 2; n += 1) {
      const ring = new THREE.Mesh(squareRing, glowing(CONFLICT.clone().multiplyScalar(1.7)));
      ring.position.set(b.x, b.h + b.base + city.unit * 0.05, b.z);
      ring.visible = false;
      cityGroup.add(ring);
      play(performance.now() / 1000 + n * 0.45, (t) => {
        if (t < 0) return true;
        ring.visible = true;
        const k = Math.min(t / 1.5, 1);
        // It starts wide and shuts on the building.
        const wide = 1.5 + 2.2 * Math.pow(1 - k, 3);
        ring.scale.set(b.w * wide, 1, b.d * wide);
        ring.material.opacity = k < 0.7 ? 1 : 1 - (k - 0.7) / 0.3;
        if (k < 1) return true;
        cityGroup.remove(ring);
        ring.material.dispose();
        return false;
      });
    }
  }
}

// ---------------------------------------------------------------------------------------
// Events

function onEvent(event) {
  const live = event.timestamp_ms >= loadedAt - 1500;
  const plays = take(presence, event, { now: Date.now(), live, open: (tx) => activeAtLoad.has(tx) });
  agents.forEach(dress);
  const hue = (by) => (by === "person" ? PERSON : by === "trouble" ? CONFLICT : agents.get(by)?.color ?? PERSON);
  // Where the camera should go for this event, and how: the most pressing of what it plays.
  const where = [];
  let move = null;
  const press = (next, files) => {
    where.push(...files);
    if (!move || next.rank > move.rank) move = next;
  };
  for (const act of plays) {
    if (act.play === "warm") warm(act.files, hue(act.by), act.amount);
    else if (act.play === "wave") wave(act.files, hue(act.by), act.reach);
    else if (act.play === "climb") climb(act.files, hue(act.by));
    else if (act.play === "scan") scan(act.tx, act.files, hue(act.by));
    else if (act.play === "clash") clash(new Set(act.mine), new Set(act.theirs));
    else if (act.play === "block") refuse(act.files);
    else if (act.play === "say") tell(act.by ? agents.get(act.by) : null, act.text, act.at);
    else if (act.play === "note") note(agents.get(act.by), act.text);
    else if (act.play === "refresh") refresh();
    if (act.play === "clash") press(MOVES.trouble, act.theirs.length > 0 ? act.theirs : act.mine);
    else if (act.play === "block") press(MOVES.trouble, act.files);
    else if (act.play === "wave") press(MOVES.commit, act.files);
    else if (act.play === "climb") press(MOVES.edit, act.files);
    else if (act.play === "scan") press(MOVES.check, act.files);
  }
  relight();
  counters();
  if (live && event.kind === "TX_MOUNTED") press(MOVES.read, event.files ?? []);
  direct(where, move);
}

function note(agent, text) {
  agent.note = text;
  agent.noteUntil = Date.now() + 9000;
  setTimeout(roster, 9100);
}

// ---------------------------------------------------------------------------------------
// The overlay: who is at work, what it saved, what just happened

const compact = (n) => (n >= 1e6 ? `${(n / 1e6).toFixed(2)}M` : n >= 1e3 ? `${(n / 1e3).toFixed(n >= 1e4 ? 0 : 1)}K` : `${Math.round(n)}`);

function roster() {
  const list = $("agents");
  const rows = [];
  for (const agent of agents.values()) {
    const status = doing(agent) || (agent.noteUntil > Date.now() ? agent.note : "");
    if (!status) continue;
    const row = document.createElement("li");
    row.style.setProperty("--hue", `#${agent.color.getHexString()}`);
    const name = document.createElement("button");
    name.className = "agent";
    name.textContent = agent.id;
    name.title = "Fly to this agent";
    name.addEventListener("click", () => follow(agent));
    const what = document.createElement("span");
    what.className = "doing";
    what.textContent = status;
    const saved = document.createElement("span");
    saved.className = "saved";
    saved.textContent = agent.whole > agent.sent ? `≈ ${compact(agent.whole - agent.sent)} not sent` : "";
    row.append(name, what, saved);
    rows.push(row);
  }
  list.replaceChildren(...rows);
  $("idle").hidden = rows.length > 0;
}

/** The figure of the ledger counts up to what it has to say instead of jumping there. */
const figure = { shown: 0, from: 0, goal: 0, since: 0 };
function count(now) {
  if (figure.shown === figure.goal) return;
  const k = still ? 1 : Math.min((now - figure.since) / 0.9, 1);
  figure.shown = k >= 1 ? figure.goal : figure.from + (figure.goal - figure.from) * (1 - Math.pow(1 - k, 3));
  $("not-sent").textContent = figure.goal === 0 ? "0" : `≈ ${compact(figure.shown)}`;
}

function counters() {
  const notSent = Math.max(ledger.whole - ledger.sent, 0);
  if (notSent !== figure.goal) {
    figure.from = figure.shown;
    figure.goal = notSent;
    figure.since = performance.now() / 1000;
  }
  $("sent-part").style.width = ledger.whole > 0 ? `${Math.max((ledger.sent / ledger.whole) * 100, 1)}%` : "0";
  $("not-sent-detail").textContent =
    ledger.mounts === 0
      ? "Nothing has been mounted yet."
      : `Agents were sent ${compact(ledger.sent)} tokens. The whole files hold ${compact(ledger.whole)}.`;
  const recent = commits.filter((at) => Date.now() - at < 60000).length;
  $("commit-rate").textContent = plural(recent, "commit");
}
setInterval(counters, 5000);

function tell(agent, text, at) {
  const line = document.createElement("li");
  const time = document.createElement("time");
  time.textContent = new Date(at).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit", second: "2-digit" });
  const what = document.createElement("span");
  if (agent) {
    const who = document.createElement("b");
    who.style.color = `#${agent.color.getHexString()}`;
    who.textContent = agent.id;
    what.append(who);
  }
  what.append(document.createTextNode(text));
  line.append(time, what);
  const ticker = $("ticker");
  ticker.prepend(line);
  while (ticker.children.length > 5) ticker.lastChild.remove();
}

function fail(what, hint) {
  $("problem").hidden = false;
  $("problem-what").textContent = what;
  $("problem-hint").textContent = hint;
}

// ---------------------------------------------------------------------------------------
// Looking around

/** Where the camera looks from when it shows the whole city: about a third of the way up the sky. */
const VANTAGE = new THREE.Vector3(0.78, 0.8, 1.0).normalize();

const UP = new THREE.Vector3(0, 1, 0);

let flight = null;
/**
 * Flies to look at `target` from `distance`. `swing` turns the view round the target on the
 * way, and `height` (the sine of an angle above the horizon) sets how steeply it looks down.
 */
function fly(target, distance, turn = false, seconds = 1.1, swing = 0, height = 0) {
  const offset = camera.position.clone().sub(controls.target);
  const fromDistance = offset.length();
  const fromSide = offset.normalize();
  const toSide = turn ? VANTAGE.clone() : fromSide.clone();
  if (swing) toSide.applyAxisAngle(UP, swing);
  if (height) {
    const level = Math.hypot(toSide.x, toSide.z) || 1;
    const flat = Math.sqrt(1 - height * height);
    toSide.set((toSide.x / level) * flat, height, (toSide.z / level) * flat);
  }
  if (still) {
    controls.target.copy(target);
    camera.position.copy(target).addScaledVector(toSide, distance);
    return;
  }
  // The camera keeps looking at a point that travels from the old place to the new one, and
  // draws back on the way by as much as the way is long: it flies over the city, not through it.
  const way = controls.target.distanceTo(target);
  flight = {
    aimFrom: controls.target.clone(),
    aimTo: target.clone(),
    fromSide,
    toSide,
    fromDistance,
    toDistance: distance,
    rise: way * 0.5,
    start: performance.now() / 1000,
    seconds: seconds + Math.min(way / Math.max(city?.plan.size ?? way, 1), 1) * 0.9,
  };
}

/** The point the whole city is seen around, and the distance from which all of it fits the window. */
function wholeCity() {
  const half = city.plan.size / 2;
  const target = new THREE.Vector3(0, city.tallest * 0.15, 0);
  const corners = [];
  for (const x of [-half, half]) for (const z of [-half, half]) for (const y of [0, city.tallest]) corners.push(new THREE.Vector3(x, y, z));
  // The camera backs away until every corner of the city is inside the window, with room
  // left for the words along its edges.
  const probe = camera.clone();
  let distance = half * 1.6;
  for (let step = 0; step < 80; step += 1) {
    probe.position.copy(target).addScaledVector(VANTAGE, distance);
    probe.lookAt(target);
    probe.updateMatrixWorld();
    const fits = corners.every((corner) => {
      const seen = corner.clone().project(probe);
      return Math.abs(seen.x) < 0.9 && seen.y > -0.84 && seen.y < 0.8;
    });
    if (fits) break;
    distance *= 1.03;
  }
  return { target, distance };
}

function home(animated = true) {
  const { target, distance } = wholeCity();
  untouched = true;
  if (!animated) {
    controls.target.copy(target);
    camera.position.copy(target).addScaledVector(VANTAGE, distance);
    return;
  }
  fly(target, distance, true);
}

/** The first look at a city: the camera comes down to it while its buildings rise. */
function arrive() {
  const { target, distance } = wholeCity();
  camera.position.copy(target).addScaledVector(new THREE.Vector3(0.5, 1.25, 0.82).normalize(), distance * 1.5);
  fly(target, distance, true, 3.2);
}

function follow(agent) {
  const marker = markers.get(agent.id);
  if (marker) fly(marker.goal.clone().setY(0), Math.min(city.plan.size * 0.62, city.unit * 40));
}

/**
 * How the camera answers what happens, most pressing last. `close` is how near it comes
 * (1 shows the files and their surroundings), `swing` how far it turns round them on the
 * way, in radians, and `height` how steeply it looks down on them.
 */
const MOVES = {
  read: { rank: 1, close: 1, swing: 0.14, height: 0.62, seconds: 2.2 },
  check: { rank: 2, close: 0.9, swing: 0.2, height: 0.7, seconds: 2.2 },
  edit: { rank: 3, close: 0.86, swing: -0.16, height: 0.7, seconds: 1.8 },
  // A commit is felt across the city, so the camera draws back to show its wave.
  commit: { rank: 4, close: 1.35, swing: -0.12, height: 0.62, seconds: 1.9 },
  // Trouble is looked at from high up: nothing in front may hide where it is.
  trouble: { rank: 5, close: 0.8, swing: 0.22, height: 0.8, seconds: 1.3 },
};

/** Following the action: the camera goes to where something happens, then back to the whole city. */
const asked = new URLSearchParams(location.search).get("follow");
let following = asked !== null ? asked !== "0" : localStorage.getItem("facet.follow") !== "0";
let directed = { at: -Infinity, rank: 0 };
/** While a person steers the camera, it is theirs. */
let steeredUntil = -Infinity;
let goHome = null;
function direct(paths, move) {
  if (!following || still || !city || !move || paths.length === 0 || selected >= 0) return;
  const now = performance.now();
  if (now < steeredUntil) return;
  // A move is left to finish unless something more pressing happens.
  if (now - directed.at < 2600 && move.rank <= directed.rank) return;
  const spots = [...new Set(paths)].map((path) => city.index.get(path)).filter((i) => i !== undefined);
  if (spots.length === 0) return;
  directed = { at: now, rank: move.rank };
  const centre = new THREE.Vector3();
  for (const i of spots) centre.add(top(i));
  centre.divideScalar(spots.length);
  let spread = 0;
  for (const i of spots) spread = Math.max(spread, top(i).distanceTo(centre));
  const whole = wholeCity().distance;
  // Near enough to see what happens to the buildings, far enough to see where in the city
  // they stand: the view holds them and their neighbourhood, which is a few buildings in a
  // large city and up to a third of a small one.
  const size = city.plan.size;
  const around = spread + Math.min(Math.max(city.unit * 9, size * 0.12), size * 0.3);
  const framed = Math.min(around / Math.tan(THREE.MathUtils.degToRad(camera.fov) / 2), whole * 0.85);
  const distance = Math.min(framed * move.close, whole);
  fly(centre.setY(centre.y * 0.35), distance, false, move.seconds, move.swing, move.height);
  clearTimeout(goHome);
  goHome = setTimeout(() => following && performance.now() >= steeredUntil && selected < 0 && home(), 8000);
}
function setFollowing(on, keep = false) {
  following = on;
  $("follow").setAttribute("aria-pressed", String(on));
  $("follow").textContent = on ? "stop following the action" : "follow the action";
  if (keep) localStorage.setItem("facet.follow", on ? "1" : "0");
  if (!on) clearTimeout(goHome);
}
$("follow").addEventListener("click", () => setFollowing(!following, true));
setFollowing(following);

const pointer = new THREE.Vector2(2, 2);
const ray = new THREE.Raycaster();
let hovered = -1;
let selected = -1;
let moved = false;
const frame = (color) => {
  const edges = new THREE.LineSegments(new THREE.EdgesGeometry(unitBox), new THREE.LineBasicMaterial({ color, transparent: true, opacity: 0.9 }));
  edges.visible = false;
  scene.add(edges);
  return edges;
};
const hoverFrame = frame(0x9fb0d6);
const selectFrame = frame(0xffffff);
const fit = (edges, i) => {
  edges.visible = i >= 0;
  if (i < 0) return;
  const b = city.plan.buildings[i];
  edges.position.set(b.x, b.base, b.z);
  edges.scale.set(b.w * 1.04, b.h * 1.01, b.d * 1.04);
};

function pick() {
  if (!city?.settled) return -1;
  ray.setFromCamera(pointer, camera);
  const hit = ray.intersectObject(city.mesh)[0];
  return hit ? hit.instanceId : -1;
}

renderer.domElement.addEventListener("pointermove", (event) => {
  const box = renderer.domElement.getBoundingClientRect();
  pointer.set(((event.clientX - box.left) / box.width) * 2 - 1, -((event.clientY - box.top) / box.height) * 2 + 1);
  moved = true;
  const tip = $("tip");
  tip.style.transform = `translate(${event.clientX + 16}px, ${event.clientY + 14}px)`;
});
renderer.domElement.addEventListener("pointerleave", () => {
  pointer.set(2, 2);
  moved = true;
});
let pressedAt = null;
renderer.domElement.addEventListener("pointerdown", (event) => (pressedAt = [event.clientX, event.clientY]));
renderer.domElement.addEventListener("pointerup", (event) => {
  // A drag turns the camera; only a press that stayed in place chooses a building.
  if (!pressedAt || Math.hypot(event.clientX - pressedAt[0], event.clientY - pressedAt[1]) > 5) return;
  select(pick());
});

function describe(i) {
  const tip = $("tip");
  tip.hidden = i < 0;
  if (i < 0) return;
  const file = city.files.find((f) => f.path === city.plan.buildings[i].path);
  const here = [...agents.values()].filter((agent) => [...agent.tx.values()].some((tx) => tx.files.has(file.path)));
  $("tip-path").textContent = file.path;
  $("tip-facts").textContent = `${plural(file.lines, "line")}, ${plural(file.anchors, "symbol")}, ≈ ${compact(file.tokens)} tokens`;
  $("tip-who").textContent = here.length > 0 ? `${here.map((agent) => agent.id).join(", ")} ${here.length === 1 ? "is" : "are"} here` : "";
}

let ties = [];
function untie() {
  ties.forEach((line) => {
    cityGroup.remove(line);
    line.geometry.dispose();
    line.material.dispose();
  });
  ties = [];
}

async function select(i, andFly = false) {
  selected = i;
  fit(selectFrame, i);
  untie();
  const drawer = $("file");
  drawer.hidden = i < 0;
  if (i < 0) return;
  const building = city.plan.buildings[i];
  const file = city.files.find((f) => f.path === building.path);
  $("file-path").textContent = file.path;
  $("file-facts").textContent = `${plural(file.lines, "line")}, ${plural(file.anchors, "symbol")}, ≈ ${compact(file.tokens)} tokens`;
  $("file-symbols").replaceChildren();
  $("file-ties").textContent = "";
  if (andFly) {
    // Near enough to read the building, far enough to see what it is tied to.
    const reach = Math.max(building.w, building.d, building.h) * 4 + Math.min(city.plan.size * 0.3, city.unit * 9);
    fly(new THREE.Vector3(building.x, building.h * 0.4, building.z), reach);
  }
  try {
    const detail = await (await fetch(`/api/city/file?path=${encodeURIComponent(file.path)}`)).json();
    if (selected !== i || detail.error) return;
    $("file-symbols").replaceChildren(
      ...detail.symbols.map((symbol) => {
        const row = document.createElement("li");
        const name = document.createElement("span");
        name.className = "path";
        name.textContent = symbol.name;
        const kind = document.createElement("span");
        kind.className = "kind";
        kind.textContent = symbol.kind.replaceAll("_", " ");
        row.append(name, kind);
        return row;
      }),
    );
    $("file-ties").textContent = `It uses ${plural(detail.uses.length, "file")} and is used by ${plural(detail.used_by.length, "file")}.`;
    const draw = (paths, color) =>
      paths.forEach((path) => {
        const j = city.index.get(path);
        if (j === undefined || j === i) return;
        const line = arc(i, j, color, 0.55);
        cityGroup.add(line);
        ties.push(line);
      });
    draw(detail.uses, USES);
    draw(detail.used_by, USED_BY);
  } catch {
    $("file-ties").textContent = "Its links could not be loaded.";
  }
}
$("file-close").addEventListener("click", () => select(-1));

// Search: any part of a path.
const search = $("search");
const results = $("results");
search.addEventListener("input", () => {
  const wanted = search.value.trim().toLowerCase();
  const found = wanted ? city.plan.buildings.map((b, i) => [b.path, i]).filter(([path]) => path.toLowerCase().includes(wanted)).slice(0, 8) : [];
  results.replaceChildren(
    ...found.map(([path, i]) => {
      const row = document.createElement("li");
      const go = document.createElement("button");
      go.className = "path";
      go.textContent = path;
      go.addEventListener("click", () => {
        select(i, true);
        results.replaceChildren();
        search.value = "";
      });
      row.append(go);
      return row;
    }),
  );
  $("no-results").hidden = !wanted || found.length > 0;
});
search.addEventListener("keydown", (event) => {
  if (event.key === "Enter") results.querySelector("button")?.click();
  if (event.key === "Escape") search.blur();
});
window.addEventListener("keydown", (event) => {
  if (event.target === search) return;
  if (event.key === "/") {
    event.preventDefault();
    search.focus();
  } else if (event.key === "Escape") select(-1);
  else if (event.key === "h") home();
  else if (event.key === "f") setFollowing(!following, true);
});

let lastTouch = -Infinity;
controls.addEventListener("start", () => {
  lastTouch = performance.now();
  // The camera is the person's for a while: nothing that happens takes it from them.
  steeredUntil = lastTouch + 20000;
  clearTimeout(goHome);
  flight = null;
  untouched = false;
});

/** A district is named while its name has room: about a hand's width of the window. */
function nameDistricts() {
  const perUnit = stage.clientHeight / (2 * Math.tan(THREE.MathUtils.degToRad(camera.fov) / 2));
  for (const label of city.districtLabels) {
    const wide = (label.userData.span / camera.position.distanceTo(label.position)) * perUnit;
    label.element.style.opacity = wide > 104 ? "1" : "0";
  }
}

// ---------------------------------------------------------------------------------------
// Loading and keeping up

/** The build of Facet this page was served by. */
const BUILD = buildOf(import.meta.url);

let signature = "";
async function load() {
  const response = await fetch("/api/city");
  if (!response.ok) throw new Error(`the server answered ${response.status}`);
  const body = await response.json();
  if (body.error) throw new Error(body.error);
  // The daemon behind this page was replaced by another build of Facet: the page is the old one.
  if (isOutdated(BUILD, body.build, sessionStorage.getItem("facet.renewed"))) {
    sessionStorage.setItem("facet.renewed", body.build);
    location.reload();
    return;
  }
  $("repo").textContent = body.repo;
  document.title = `${body.repo} in Facet`;
  $("lsn").textContent = `change ${body.lsn}`;
  activeAtLoad = new Set(body.active.map((tx) => tx.tx_id));
  // A slice that ended while nobody watched leaves no event behind: drop what is gone.
  reconcile(presence, activeAtLoad, Date.now());
  const next = body.files.map((f) => `${f.path}:${f.lines}:${f.tokens}:${f.anchors}`).join("|");
  if (next !== signature) {
    signature = next;
    if (body.files.length === 0) {
      fail("This repository has no indexed files yet.", "Add source files, or check the include rules in facet.toml.");
      return;
    }
    buildCity(body.files, city !== null || still);
  } else relight();
}

let pending = null;
function refresh() {
  clearTimeout(pending);
  pending = setTimeout(() => load().catch(() => {}), 700);
}
setInterval(() => load().catch(() => {}), 20000);

let clock = performance.now() / 1000;
let frames = 0;
function tick() {
  requestAnimationFrame(tick);
  const now = performance.now() / 1000;
  const dt = Math.min(now - clock, 0.1);
  clock = now;
  frames += 1;
  count(now);
  if (city) {
    if (!city.settled) raise(now - city.bornAt);
    cool(dt);
    for (let n = effects.length - 1; n >= 0; n -= 1) {
      if (!effects[n].step(now - effects[n].start)) effects.splice(n, 1);
    }
    for (const marker of markers.values()) marker.object.position.lerp(marker.goal, Math.min(dt * 3, 1));
    if (flight) {
      const k = Math.min((now - flight.start) / flight.seconds, 1);
      const e = ease(k);
      controls.target.lerpVectors(flight.aimFrom, flight.aimTo, e);
      const side = flight.fromSide.clone().lerp(flight.toSide, e).normalize();
      const away = flight.fromDistance + (flight.toDistance - flight.fromDistance) * e + flight.rise * Math.sin(Math.PI * e);
      camera.position.copy(controls.target).addScaledVector(side, away);
      if (k >= 1) flight = null;
    }
    if (frames % 12 === 0) nameDistricts();
    sky.position.copy(controls.target);
    if (moved) {
      moved = false;
      const i = pick();
      if (i !== hovered) {
        hovered = i;
        fit(hoverFrame, i === selected ? -1 : i);
        describe(i);
      }
    }
  }
  // An idle camera drifts slowly around the city; any touch stops it for a while.
  controls.autoRotate = !still && !flight && performance.now() - lastTouch > 10000 && selected < 0;
  controls.update();
  composer.render();
  labels.render(scene, camera);
}

resize();
load()
  .then(() => {
    const stream = new EventSource("/api/events");
    stream.onmessage = (message) => onEvent(JSON.parse(message.data));
    stream.onerror = () => $("offline").removeAttribute("hidden");
    // A stream that opens again missed what happened meanwhile, and may be that of another
    // daemon: the city is asked for again.
    stream.onopen = () => {
      $("offline").setAttribute("hidden", "");
      refresh();
    };
    counters();
    roster();
    tick();
  })
  .catch((error) => fail("The map of the repository could not be loaded.", `Check that the Facet daemon is still running, then reload. (${error.message})`));
