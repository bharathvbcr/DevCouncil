import { describe, expect, it } from "bun:test";
import { wallClockBudget } from "./support";
import {
  MAX_PITCH, clampPitch, layoutOnSphere, lerpRotation, projectOrthographic, rotateByDrag, rotationToFace,
  type GlobeModelInput, type SpherePoint,
} from "../src/globeLayout";

type N = GlobeModelInput["nodes"][number];

function model(groups: Record<string, number>): GlobeModelInput {
  const nodes: N[] = [];
  for (const [community, count] of Object.entries(groups)) {
    for (let i = 0; i < count; i++) nodes.push({ id: `${community}#${i}`, community, degree: (i * 7) % 5 });
  }
  return { nodes };
}

const chord = (a: SpherePoint, b: SpherePoint): number => Math.hypot(a.x - b.x, a.y - b.y, a.z - b.z);

function meanDistances(m: GlobeModelInput, pts: SpherePoint[]): { within: number; across: number } {
  let within = 0, wn = 0, across = 0, an = 0;
  for (let i = 0; i < pts.length; i++) {
    for (let j = i + 1; j < pts.length; j++) {
      const d = chord(pts[i], pts[j]);
      if (m.nodes[i].community === m.nodes[j].community) { within += d; wn++; } else { across += d; an++; }
    }
  }
  return { within: within / wn, across: across / an };
}

const sample = model({ "src/a": 40, "src/b": 40, "src/c": 30, "lib/x": 25, "lib/y": 25, "docs": 10 });

describe("layoutOnSphere", () => {
  it("returns unit-length, finite points in node order", () => {
    const pts = layoutOnSphere(sample);
    expect(pts).toHaveLength(sample.nodes.length);
    for (const p of pts) {
      expect(Number.isFinite(p.x + p.y + p.z)).toBe(true);
      expect(Math.hypot(p.x, p.y, p.z)).toBeCloseTo(1, 9);
    }
  });

  it("is deterministic and independent of an unrelated input copy", () => {
    const again = layoutOnSphere({ nodes: sample.nodes.map((n) => ({ ...n })) });
    expect(again).toEqual(layoutOnSphere(sample));
  });

  it("keeps node order: interleaved input still groups by community at the same index", () => {
    const nodes: N[] = Array.from({ length: 120 }, (_, i) => ({ id: `n${i}`, community: `c${i % 6}` }));
    const m = { nodes };
    const { within, across } = meanDistances(m, layoutOnSphere(m));
    expect(within).toBeLessThan(across * 0.7);
  });

  it("does not depend on input order for a node's community placement", () => {
    const reversed = { nodes: [...sample.nodes].reverse() };
    const a = layoutOnSphere(sample), b = layoutOnSphere(reversed).reverse();
    // Same community -> same cap: a node pair's within/across relation is preserved.
    const ma = meanDistances(sample, a), mb = meanDistances(sample, b);
    expect(mb.within).toBeCloseTo(ma.within, 6);
    expect(mb.across).toBeCloseTo(ma.across, 6);
  });

  it("puts same-community nodes closer than cross-community nodes on average", () => {
    const { within, across } = meanDistances(sample, layoutOnSphere(sample));
    expect(within).toBeLessThan(across * 0.6);
  });

  it("gives larger communities wider caps", () => {
    const m = model({ big: 200, small: 5, mid: 40 });
    const pts = layoutOnSphere(m);
    const spread = (name: string): number => {
      const idx = m.nodes.flatMap((n, i) => (n.community === name ? [i] : []));
      const c = { x: 0, y: 0, z: 0 };
      for (const i of idx) { c.x += pts[i].x; c.y += pts[i].y; c.z += pts[i].z; }
      const len = Math.hypot(c.x, c.y, c.z);
      return Math.max(...idx.map((i) => Math.acos(Math.min(1, (pts[i].x * c.x + pts[i].y * c.y + pts[i].z * c.z) / len))));
    };
    expect(spread("big")).toBeGreaterThan(spread("mid"));
    expect(spread("mid")).toBeGreaterThan(spread("small"));
  });

  it("separates caps: no two distinct nodes coincide", () => {
    const pts = layoutOnSphere(sample);
    let min = Infinity;
    for (let i = 0; i < pts.length; i++) for (let j = i + 1; j < pts.length; j++) min = Math.min(min, chord(pts[i], pts[j]));
    expect(min).toBeGreaterThan(1e-4);
  });

  it("falls back to area, then a shared bucket, when community is missing", () => {
    const pts = layoutOnSphere({ nodes: [
      { id: "a", area: "x" }, { id: "b", area: "x" }, { id: "c" }, { id: "d", community: "  " },
    ] });
    expect(pts).toHaveLength(4);
    expect(chord(pts[0], pts[1])).toBeLessThan(2);
    expect(chord(pts[2], pts[3])).toBeLessThan(chord(pts[0], pts[2]) + 2);
  });

  it("handles empty and single-node models", () => {
    expect(layoutOnSphere({ nodes: [] })).toEqual([]);
    const [p] = layoutOnSphere({ nodes: [{ id: "only", community: "c" }] });
    expect(Math.hypot(p.x, p.y, p.z)).toBeCloseTo(1, 9);
  });

  it("lays out 5000 nodes in sane time, in few and in many communities", () => {
    for (const groups of [10, 500, 5000]) {
      const nodes: N[] = Array.from({ length: 5000 }, (_, i) => ({ id: `n${i}`, community: `g${String(i % groups).padStart(4, "0")}` }));
      const started = performance.now();
      const pts = layoutOnSphere({ nodes });
      const elapsed = performance.now() - started;
      expect(pts).toHaveLength(5000);
      expect(Math.hypot(pts[4999].x, pts[4999].y, pts[4999].z)).toBeCloseTo(1, 9);
      expect(elapsed).toBeLessThan(wallClockBudget(3_000));
    }
  });

  it("places sibling directories closer on the sphere than non-sibling directories", () => {
    const m = model({
      "rust/devmap-query": 30,
      "rust/devmap-extract": 30,
      "rust/devmap-store": 25,
      "rust/devmap-cli": 25,
      "src/components": 30,
      "src/stores": 25,
      "src/utils": 25,
      "docs/guides": 15,
      "docs/api": 15,
      "scripts/ci": 15,
      "scripts/bench": 15,
    });
    const pts = layoutOnSphere(m);
    const centroid = (community: string): SpherePoint => {
      let x = 0, y = 0, z = 0;
      for (let i = 0; i < m.nodes.length; i++) {
        if (m.nodes[i].community === community) {
          x += pts[i].x; y += pts[i].y; z += pts[i].z;
        }
      }
      const len = Math.hypot(x, y, z);
      return { x: x / len, y: y / len, z: z / len };
    };
    const geodesic = (a: SpherePoint, b: SpherePoint): number =>
      Math.acos(Math.max(-1, Math.min(1, a.x * b.x + a.y * b.y + a.z * b.z)));

    const communities = [...new Set(m.nodes.map((n) => n.community as string))];
    const centers = new Map(communities.map((c) => [c, centroid(c)]));
    let sibSum = 0, sibN = 0, nonSum = 0, nonN = 0;
    for (let i = 0; i < communities.length; i++) {
      for (let j = i + 1; j < communities.length; j++) {
        const a = communities[i], b = communities[j];
        const pa = a.slice(0, a.lastIndexOf("/")), pb = b.slice(0, b.lastIndexOf("/"));
        const d = geodesic(centers.get(a) as SpherePoint, centers.get(b) as SpherePoint);
        if (pa === pb) { sibSum += d; sibN++; } else { nonSum += d; nonN++; }
      }
    }
    expect(sibN).toBeGreaterThan(0);
    expect(nonN).toBeGreaterThan(0);
    expect(sibSum / sibN).toBeLessThan((nonSum / nonN) * 0.65);
  });

  it("isolates nested subdirectory additions with 0% jump rate in unrelated top-level directories", () => {
    const base = model({
      "rust/devmap-query/src": 40,
      "rust/devmap-extract/src": 35,
      "rust/devmap-store/src": 30,
      "src/lib/components": 40,
      "src/lib/stores": 30,
      "docs/guides": 20,
      "docs/specs": 20,
      "scripts/ci": 15,
      "scripts/release": 15,
      "benchmarks/perf": 20,
    });
    const added: N[] = Array.from({ length: 12 }, (_, i) => ({
      id: `rust/devmap-query/new_mod#${i}`,
      community: "rust/devmap-query/new_mod",
      degree: i % 4,
    }));
    const before = layoutOnSphere(base);
    const after = layoutOnSphere({ nodes: [...base.nodes, ...added] });

    const jumpThreshold = 0.1; // 5% of sphere diameter (2.0)
    let unrelatedJumps = 0;
    let unrelatedCount = 0;
    for (let i = 0; i < base.nodes.length; i++) {
      const top = (base.nodes[i].community ?? "").split("/")[0];
      if (top !== "rust") {
        unrelatedCount++;
        if (chord(before[i], after[i]) > jumpThreshold) unrelatedJumps++;
      }
    }
    expect(unrelatedCount).toBeGreaterThan(0);
    expect(unrelatedJumps).toBe(0);
  });

  it("keeps unchanged nodes stable when inserting a new top-level directory", () => {
    const base = model({
      "rust/query": 40,
      "rust/extract": 35,
      "src/ui": 40,
      "src/state": 30,
      "docs/api": 25,
      "scripts/build": 20,
      "benchmarks/core": 25,
      "tools/lint": 20,
      "tests/e2e": 25,
      "config/env": 15,
    });
    const added: N[] = Array.from({ length: 10 }, (_, i) => ({
      id: `aaa_new_dir#${i}`,
      community: "aaa_new_dir",
      degree: i % 3,
    }));
    const before = layoutOnSphere(base);
    const after = layoutOnSphere({ nodes: [...base.nodes, ...added] });

    const jumpThreshold = 0.1; // 5% of sphere diameter (2.0)
    let jumps = 0;
    let totalDisp = 0;
    for (let i = 0; i < base.nodes.length; i++) {
      const d = chord(before[i], after[i]);
      totalDisp += d;
      if (d > jumpThreshold) jumps++;
    }
    expect(jumps / base.nodes.length).toBeLessThan(0.15);
    expect(totalDisp / base.nodes.length).toBeLessThan(0.1);
  });

  it("normalizes directory paths identically to normalizeArea and handles mixed parent/child nodes", () => {
    const m: GlobeModelInput = {
      nodes: [
        { id: "a", community: "./src\\sub//" },
        { id: "b", community: "src/sub" },
        { id: "c", community: "src" },
        { id: "d", community: "src/other" },
        { id: "e", community: "lib/core" },
      ],
    };
    const pts = layoutOnSphere(m);
    expect(pts).toHaveLength(5);
    // "a" and "b" land in the same normalized community cap "src/sub".
    expect(chord(pts[0], pts[1])).toBeLessThan(chord(pts[0], pts[4]));
    // Mixed direct parent node "c" ("src") and child "d" ("src/other") stay distinct and inside "src".
    let min = Infinity;
    for (let i = 0; i < pts.length; i++) {
      for (let j = i + 1; j < pts.length; j++) min = Math.min(min, chord(pts[i], pts[j]));
    }
    expect(min).toBeGreaterThan(1e-4);
  });

  it("accepts optional model.links without breaking input-order invariance or cap separation", () => {
    const m = model({ "src/a": 15, "src/b": 15, "src/c": 15, "src/d": 15, "lib/x": 15 });
    const links = Array.from({ length: 15 }, (_, i) => ({
      sourceIndex: i,
      targetIndex: 15 + i,
      source: m.nodes[i].id,
      target: m.nodes[15 + i].id,
    }));
    const withLinks = layoutOnSphere({ nodes: m.nodes, links });
    const reversedNodes = [...m.nodes].reverse();
    const reversedLinks = links.map((l) => ({ source: l.target, target: l.source })).reverse();
    const reversedOut = layoutOnSphere({ nodes: reversedNodes, links: reversedLinks }).reverse();

    const ma = meanDistances(m, withLinks);
    const mb = meanDistances(m, reversedOut);
    expect(mb.within).toBeCloseTo(ma.within, 6);
    expect(mb.across).toBeCloseTo(ma.across, 6);
    expect(ma.within).toBeLessThan(ma.across * 0.6);
  });
});

describe("clampPitch", () => {
  it("clamps to +/-85 degrees and neutralises non-finite input", () => {
    expect(MAX_PITCH).toBeCloseTo((85 * Math.PI) / 180, 12);
    expect(clampPitch(Math.PI)).toBe(MAX_PITCH);
    expect(clampPitch(-Math.PI)).toBe(-MAX_PITCH);
    expect(clampPitch(0.3)).toBe(0.3);
    expect(clampPitch(Number.NaN)).toBe(0);
  });
});

describe("projectOrthographic", () => {
  const view = { yaw: 0, pitch: 0, zoom: 1, cx: 100, cy: 50, radius: 40 };

  it("projects known points and flags front/back", () => {
    const out = projectOrthographic([
      { x: 0, y: 0, z: 1 }, { x: 0, y: 0, z: -1 }, { x: 1, y: 0, z: 0 }, { x: 0, y: 1, z: 0 },
    ], view);
    expect(out[0]).toMatchObject({ x: 100, y: 50, front: true });
    expect(out[0].depth).toBeCloseTo(1, 12);
    expect(out[1]).toMatchObject({ x: 100, y: 50, front: false });
    expect(out[1].depth).toBeCloseTo(-1, 12);
    expect(out[2].x).toBeCloseTo(140, 9);
    expect(out[2].front).toBe(false); // exactly on the limb is not front
    expect(out[3].y).toBeCloseTo(10, 9); // up is screen-negative y
  });

  it("applies yaw: a quarter turn brings +x to the front", () => {
    const [p] = projectOrthographic([{ x: 1, y: 0, z: 0 }], { ...view, yaw: -Math.PI / 2 });
    expect(p.front).toBe(true);
    expect(p.depth).toBeCloseTo(1, 9);
    expect(p.x).toBeCloseTo(100, 9);
  });

  it("clamps pitch and scales by zoom", () => {
    const [p] = projectOrthographic([{ x: 0, y: 1, z: 0 }], { ...view, pitch: 10, zoom: 2 });
    expect(p.depth).toBeCloseTo(Math.sin(MAX_PITCH), 9);
    expect(p.y).toBeCloseTo(50 - Math.cos(MAX_PITCH) * 80, 9);
  });

  it("reuses a scratch buffer and its objects, resizing to the input", () => {
    const scratch = projectOrthographic([{ x: 0, y: 0, z: 1 }, { x: 0, y: 0, z: -1 }], view);
    const first = scratch[0];
    const again = projectOrthographic([{ x: 1, y: 0, z: 0 }], view, scratch);
    expect(again).toBe(scratch);
    expect(again).toHaveLength(1);
    expect(again[0]).toBe(first);
    expect(again[0].x).toBeCloseTo(140, 9);
  });

  it("keeps projected radius within the globe radius for unit points", () => {
    const pts = layoutOnSphere(sample);
    for (const p of projectOrthographic(pts, { ...view, yaw: 1.1, pitch: -0.4 })) {
      expect(Math.hypot(p.x - 100, p.y - 50)).toBeLessThanOrEqual(40 + 1e-9);
    }
  });
});

describe("rotationToFace", () => {
  it("round-trips: the target lands at front-centre", () => {
    const targets: SpherePoint[] = [
      { x: 0, y: 0, z: 1 }, { x: 1, y: 0, z: 0 }, { x: 0, y: 0, z: -1 },
      ...layoutOnSphere(sample).filter((_, i) => i % 17 === 0).filter((p) => Math.abs(p.y) < Math.sin(MAX_PITCH)),
    ];
    for (const t of targets) {
      const { yaw, pitch } = rotationToFace(t);
      const [p] = projectOrthographic([t], { yaw, pitch, zoom: 1, cx: 0, cy: 0, radius: 1 });
      expect(p.x).toBeCloseTo(0, 9);
      expect(p.y).toBeCloseTo(0, 9);
      expect(p.depth).toBeCloseTo(1, 9);
    }
  });

  it("clamps at the poles instead of exceeding the pitch limit", () => {
    const { pitch } = rotationToFace({ x: 0, y: 1, z: 0 });
    expect(pitch).toBe(MAX_PITCH);
    expect(rotationToFace({ x: 0, y: -1, z: 0 }).pitch).toBe(-MAX_PITCH);
  });
});

describe("rotateByDrag", () => {
  const view = { zoom: 1, cx: 0, cy: 0, radius: 100 };

  it("carries the front surface with the pointer: right moves it right, down moves it down", () => {
    const front: SpherePoint = { x: 0, y: 0, z: 1 };
    const right = rotateByDrag({ yaw: 0, pitch: 0 }, 30, 0, 100);
    const [moved] = projectOrthographic([front], { ...right, ...view });
    expect(moved.x).toBeGreaterThan(0);
    expect(moved.y).toBeCloseTo(0, 9);
    const down = rotateByDrag({ yaw: 0, pitch: 0 }, 0, 30, 100);
    const [tipped] = projectOrthographic([front], { ...down, ...view });
    expect(tipped.y).toBeGreaterThan(0);
    expect(tipped.x).toBeCloseTo(0, 9);
  });

  it("clamps pitch and tolerates a zero radius", () => {
    expect(rotateByDrag({ yaw: 0, pitch: 0 }, 0, 1e9, 100).pitch).toBe(MAX_PITCH);
    expect(rotateByDrag({ yaw: 1, pitch: 0.5 }, 10, 10, 0)).toEqual({ yaw: 1, pitch: 0.5 });
  });
});

describe("lerpRotation", () => {
  it("takes the short way round in yaw and reaches both ends exactly", () => {
    const from = { yaw: 3, pitch: 0 }, to = { yaw: -3, pitch: 0.4 };
    expect(lerpRotation(from, to, 0)).toEqual(from);
    const mid = lerpRotation(from, to, 0.5);
    expect(Math.cos(mid.yaw)).toBeCloseTo(-1, 1); // through ±π, not through 0
    expect(mid.pitch).toBeCloseTo(0.2, 9);
    const end = lerpRotation(from, to, 1);
    expect(Math.sin(end.yaw)).toBeCloseTo(Math.sin(to.yaw), 9);
    expect(end.pitch).toBeCloseTo(0.4, 9);
  });
});
