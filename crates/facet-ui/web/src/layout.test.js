import { expect, test } from "bun:test";
import { planCity, strips } from "./layout.js";

const file = (path, tokens = 400, lines = 40, anchors = 4) => ({ path, tokens, lines, anchors });

const REPO = [
  file("README.md", 900, 120, 6),
  file("crates/core/src/anchor.rs", 3800, 420, 30),
  file("crates/core/src/patch.rs", 4200, 440, 28),
  file("crates/core/src/lib.rs", 300, 30, 0),
  file("crates/graph/src/index.rs", 36000, 3300, 97),
  file("crates/graph/src/query.rs", 3000, 320, 12),
  file("crates/graph/tests/links.rs", 2500, 300, 6),
  file("docs/guide/intro.md", 700, 90, 3),
  file("docs/guide/install.md", 500, 60, 2),
];

const edges = (b) => ({ left: b.x - b.w / 2, right: b.x + b.w / 2, near: b.z - b.d / 2, far: b.z + b.d / 2 });

test("every file gets a building, inside the city and apart from the others", () => {
  const plan = planCity(REPO);

  expect(plan.buildings.map((b) => b.path).sort()).toEqual(REPO.map((f) => f.path).sort());
  for (const building of plan.buildings) {
    const { left, right, near, far } = edges(building);
    expect(building.w).toBeGreaterThan(0);
    expect(building.d).toBeGreaterThan(0);
    expect(building.h).toBeGreaterThan(0);
    expect(Math.min(left, near)).toBeGreaterThanOrEqual(-plan.size / 2);
    expect(Math.max(right, far)).toBeLessThanOrEqual(plan.size / 2);
  }
  for (const a of plan.buildings) {
    for (const b of plan.buildings) {
      if (a === b) continue;
      const [ea, eb] = [edges(a), edges(b)];
      const apart = ea.right <= eb.left || eb.right <= ea.left || ea.far <= eb.near || eb.far <= ea.near;
      expect(apart).toBe(true);
    }
  }
});

test("a building stands inside the district of its directory", () => {
  const plan = planCity(REPO);
  const district = plan.districts.find((d) => d.path === "crates/graph");
  expect(district).toBeDefined();

  for (const building of plan.buildings.filter((b) => b.path.startsWith("crates/graph/"))) {
    const [b, d] = [edges(building), edges(district)];
    expect(b.left).toBeGreaterThanOrEqual(d.left);
    expect(b.right).toBeLessThanOrEqual(d.right);
    expect(b.near).toBeGreaterThanOrEqual(d.near);
    expect(b.far).toBeLessThanOrEqual(d.far);
    expect(building.district).toBe("crates");
  }
  expect(plan.buildings.find((b) => b.path === "README.md").district).toBe("");
});

test("the plan does not depend on the order the files arrive in", () => {
  const reversed = planCity([...REPO].reverse());
  expect(reversed).toEqual(planCity(REPO));
});

test("a directory that only holds one directory is one district under the longer name", () => {
  const plan = planCity(REPO);
  const names = plan.districts.map((d) => d.name);

  // `crates/core` holds only `src`, and `docs` only `guide`.
  expect(names).toContain("core/src");
  expect(names).toContain("docs/guide");
  expect(names).not.toContain("guide");
  // `crates/graph` holds `src` and `tests`: both stay districts of their own.
  expect(names).toContain("graph");
  expect(names).toContain("src");
  expect(names).toContain("tests");
});

test("a larger and richer file makes a larger and taller building", () => {
  const plan = planCity(REPO);
  const of = (path) => plan.buildings.find((b) => b.path === path);
  const [index, query] = [of("crates/graph/src/index.rs"), of("crates/graph/src/query.rs")];

  expect(index.w * index.d).toBeGreaterThan(query.w * query.d);
  expect(index.h).toBeGreaterThan(query.h);
});

test("strips fill the rectangle exactly, in the order given", () => {
  const items = [5, 3, 2, 2, 1, 1].map((weight, index) => ({ index, weight }));
  const cells = strips(items, { x: 0, z: 0, w: 7, d: 2 });

  expect(cells.map((c) => c.item.index)).toEqual([0, 1, 2, 3, 4, 5]);
  const area = cells.reduce((sum, c) => sum + c.cell.w * c.cell.d, 0);
  expect(area).toBeCloseTo(14, 6);
  for (const { cell } of cells) {
    expect(cell.x).toBeGreaterThanOrEqual(-1e-9);
    expect(cell.z).toBeGreaterThanOrEqual(-1e-9);
    expect(cell.x + cell.w).toBeLessThanOrEqual(7 + 1e-9);
    expect(cell.z + cell.d).toBeLessThanOrEqual(2 + 1e-9);
  }
  expect(strips([], { x: 0, z: 0, w: 1, d: 1 })).toEqual([]);
});
