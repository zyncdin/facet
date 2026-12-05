// The plan of the city: where every file stands. A directory is a district and a file is a
// building. Children keep their name order and are packed strip by strip, so a file that
// grows moves its neighbours a little and leaves the rest of the city where it was.

const SMALLEST_FILE = 60;

/** Ground a file takes, from its size. Compressed, so one huge file does not flatten the rest. */
export function footprint(file) {
  return Math.pow(Math.max(file.tokens, SMALLEST_FILE), 0.62);
}

/** How tall a building is: by the symbols its file defines, and a little by its length. */
export function height(file) {
  return 0.5 + Math.log2(1 + file.anchors) * 1.5 + Math.sqrt(file.lines) * 0.06;
}

/**
 * Plans the city for `files` (`{ path, lines, tokens, anchors }`).
 * Returns `{ size, buildings, districts }`, centred on the origin: `x` and `z` are centres,
 * `w` and `d` the extents along them.
 */
export function planCity(files, options = {}) {
  const street = options.street ?? 1.1;
  const root = fold(tree(files));
  const side = Math.sqrt(root.weight) * (options.spread ?? 1.5);
  const plan = { size: side, buildings: [], districts: [] };
  place(root, { x: -side / 2, z: -side / 2, w: side, d: side }, 0, street, plan);
  return plan;
}

function tree(files) {
  const root = { name: "", path: "", dirs: new Map(), files: [], weight: 0 };
  for (const file of files) {
    const parts = file.path.split("/");
    let at = root;
    for (const part of parts.slice(0, -1)) {
      if (!at.dirs.has(part)) {
        const path = at.path ? `${at.path}/${part}` : part;
        at.dirs.set(part, { name: part, path, dirs: new Map(), files: [], weight: 0 });
      }
      at = at.dirs.get(part);
    }
    at.files.push(file);
  }
  weigh(root);
  return root;
}

function weigh(node) {
  let weight = 0;
  for (const file of node.files) weight += footprint(file);
  for (const dir of node.dirs.values()) weight += weigh(dir);
  // A district needs streets around what it holds.
  node.weight = weight * 1.1;
  return node.weight;
}

/** A directory that holds nothing but one directory is the same district under a longer name. */
function fold(node) {
  for (const [key, dir] of [...node.dirs]) {
    let folded = dir;
    while (folded.files.length === 0 && folded.dirs.size === 1) {
      const only = folded.dirs.values().next().value;
      folded = { ...only, name: `${folded.name}/${only.name}` };
    }
    node.dirs.set(key, fold(folded));
  }
  return node;
}

const byName = (a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0);
const byPath = (a, b) => (a.path < b.path ? -1 : a.path > b.path ? 1 : 0);

function place(node, rect, depth, street, plan) {
  if (depth > 0) {
    plan.districts.push({
      path: node.path,
      name: node.name,
      depth,
      x: rect.x + rect.w / 2,
      z: rect.z + rect.d / 2,
      w: rect.w,
      d: rect.d,
    });
  }
  const margin = Math.min(street * Math.pow(0.62, depth), Math.min(rect.w, rect.d) * 0.1);
  const inner = inset(rect, depth === 0 ? 0 : margin);
  const dirs = [...node.dirs.values()].sort(byName);
  const files = [...node.files].sort(byPath);
  const items = [
    ...dirs.map((dir) => ({ dir, weight: dir.weight })),
    ...files.map((file) => ({ file, weight: footprint(file) })),
  ];
  for (const { item, cell } of strips(items, inner)) {
    if (item.dir) {
      place(item.dir, inset(cell, margin * 0.5), depth + 1, street, plan);
      continue;
    }
    const lot = squarish(inset(cell, Math.min(cell.w, cell.d) * 0.17));
    plan.buildings.push({
      path: item.file.path,
      district: topDistrict(item.file.path, plan),
      x: lot.x + lot.w / 2,
      z: lot.z + lot.d / 2,
      w: lot.w,
      d: lot.d,
      h: height(item.file),
    });
  }
}

/** The outermost district a file stands in, or "" for a file at the root. */
function topDistrict(path, plan) {
  let found = "";
  for (const district of plan.districts) {
    if (district.depth === 1 && path.startsWith(`${district.path}/`)) found = district.path;
  }
  return found;
}

function inset(rect, by) {
  const cut = Math.min(by, rect.w / 2.5, rect.d / 2.5);
  return { x: rect.x + cut, z: rect.z + cut, w: rect.w - 2 * cut, d: rect.d - 2 * cut };
}

/** A lot much longer than it is wide gives a wall, not a building: keep it under 1.9 to 1. */
function squarish(rect) {
  const limit = 1.9;
  if (rect.w > rect.d * limit) {
    const w = rect.d * limit;
    return { ...rect, x: rect.x + (rect.w - w) / 2, w };
  }
  if (rect.d > rect.w * limit) {
    const d = rect.w * limit;
    return { ...rect, z: rect.z + (rect.d - d) / 2, d };
  }
  return rect;
}

/**
 * Packs `items` into `rect` in their given order, strip after strip along its longer side.
 * An item joins the strip being filled while that keeps the strip's cells closer to square.
 */
export function strips(items, rect) {
  const total = items.reduce((sum, item) => sum + item.weight, 0);
  if (total <= 0 || rect.w <= 0 || rect.d <= 0) return [];
  const across = rect.w >= rect.d;
  const long = across ? rect.w : rect.d;
  const short = across ? rect.d : rect.w;
  const scale = (long * short) / total;
  const cells = [];
  let offset = 0;
  let start = 0;
  while (start < items.length) {
    let end = start + 1;
    let weight = items[start].weight;
    while (end < items.length) {
      const grown = weight + items[end].weight;
      if (worst(items, start, end + 1, grown, scale, short) > worst(items, start, end, weight, scale, short)) {
        break;
      }
      weight = grown;
      end += 1;
    }
    const thickness = (weight * scale) / short;
    let along = 0;
    for (let i = start; i < end; i += 1) {
      const length = (items[i].weight * scale) / thickness;
      const cell = across
        ? { x: rect.x + offset, z: rect.z + along, w: thickness, d: length }
        : { x: rect.x + along, z: rect.z + offset, w: length, d: thickness };
      cells.push({ item: items[i], cell });
      along += length;
    }
    offset += thickness;
    start = end;
  }
  return cells;
}

/** The least square cell of a strip holding `items[start..end]`. */
function worst(items, start, end, weight, scale, short) {
  const thickness = (weight * scale) / short;
  let ratio = 1;
  for (let i = start; i < end; i += 1) {
    const length = (items[i].weight * scale) / thickness;
    ratio = Math.max(ratio, length / thickness, thickness / length);
  }
  return ratio;
}
