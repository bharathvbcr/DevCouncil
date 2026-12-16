#!/usr/bin/env bun
/**
 * Reproducible benchmark comparing the previous Fibonacci-snake globe layout
 * (baseline) against the hash-anchored spherical caps with dependency
 * attraction (`layoutOnSphere`) across all five target corpus profiles:
 *
 *   1. DevCouncil files        (2,789 nodes)
 *   2. GitPulse files          (4,289 nodes)
 *   3. DevCouncil 5k symbols   (5,000 nodes)
 *   4. DevCouncil full symbols (48,934 raw nodes, 5,000 shown)
 *   5. GitPulse full symbols   (112,364 raw nodes, 5,000 shown)
 *
 * Usage:
 *   bun benchmarks/globe-layout-bench.ts [--json] [--csv]
 */

import {
  layoutOnSphere,
  type GlobeModelInput,
  type GlobeModelLink,
  type SpherePoint,
} from "../rust/devmap-query/assets/code-map/src/globeLayout";

const CAP_FILL = 0.8;
const GOLDEN_ANGLE = Math.PI * (3 - Math.sqrt(5));
const MAX_RELAX_PASSES = 24;
const RELAX_PAIR_BUDGET = 6_000_000;
const JUMP_THRESHOLD_CHORD = 0.1; // >5% of sphere diameter (diameter = 2.0)

function compare(a: string, b: string): number {
  return a < b ? -1 : a > b ? 1 : 0;
}

function normalize(p: SpherePoint): SpherePoint {
  const len = Math.hypot(p.x, p.y, p.z);
  if (len < 1e-12) return { x: 0, y: 0, z: 1 };
  return { x: p.x / len, y: p.y / len, z: p.z / len };
}

function perpendicular(c: SpherePoint): SpherePoint {
  const ax = Math.abs(c.x), ay = Math.abs(c.y), az = Math.abs(c.z);
  const axis: SpherePoint =
    ax <= ay && ax <= az ? { x: 1, y: 0, z: 0 } : ay <= az ? { x: 0, y: 1, z: 0 } : { x: 0, y: 0, z: 1 };
  return normalize({
    x: axis.y * c.z - axis.z * c.y,
    y: axis.z * c.x - axis.x * c.z,
    z: axis.x * c.y - axis.y * c.x,
  });
}

function communityKey(node: GlobeModelInput["nodes"][number]): string {
  return (node.community || node.area || "").trim() || "_";
}

function snakeFibonacci(count: number): SpherePoint[] {
  const raw: Array<SpherePoint & { lon: number }> = [];
  for (let i = 0; i < count; i++) {
    const z = 1 - (2 * (i + 0.5)) / count;
    const r = Math.sqrt(Math.max(0, 1 - z * z));
    const lon = i * GOLDEN_ANGLE;
    raw.push({
      x: r * Math.cos(lon),
      y: z,
      z: r * Math.sin(lon),
      lon: Math.atan2(r * Math.sin(lon), r * Math.cos(lon)),
    });
  }
  const bands = Math.max(1, Math.round(Math.sqrt(count)));
  const out: SpherePoint[] = [];
  for (let b = 0; b < bands; b++) {
    const lo = Math.floor((b * count) / bands);
    const hi = Math.floor(((b + 1) * count) / bands);
    const band = raw.slice(lo, hi).sort((p, q) => p.lon - q.lon);
    if (b % 2 === 1) band.reverse();
    for (const p of band) out.push({ x: p.x, y: p.y, z: p.z });
  }
  return out;
}

/** Exact pre-change `layoutOnSphere` baseline for apples-to-apples comparison. */
function layoutOnSphereBaseline(model: GlobeModelInput): SpherePoint[] {
  const nodes = model.nodes;
  const total = nodes.length;
  if (total === 0) return [];

  const byKey = new Map<string, number[]>();
  nodes.forEach((node, index) => {
    const key = communityKey(node);
    const list = byKey.get(key);
    if (list) list.push(index);
    else byKey.set(key, [index]);
  });
  const keys = [...byKey.keys()].sort(compare);
  const centers = snakeFibonacci(keys.length);
  const caps = keys.map((key, i) => {
    const members = byKey.get(key) as number[];
    const cosTheta = Math.max(-1, 1 - (2 * CAP_FILL * members.length) / total);
    return { members, theta: Math.acos(cosTheta), center: centers[i] };
  });

  const n = caps.length;
  if (n >= 2) {
    const pairs = (n * (n - 1)) / 2;
    const passes = Math.min(MAX_RELAX_PASSES, Math.floor(RELAX_PAIR_BUDGET / pairs));
    const dx = new Float64Array(n), dy = new Float64Array(n), dz = new Float64Array(n);
    for (let pass = 0; pass < passes; pass++) {
      dx.fill(0); dy.fill(0); dz.fill(0);
      let moved = false;
      for (let i = 0; i < n; i++) {
        const a = caps[i].center;
        for (let j = i + 1; j < n; j++) {
          const b = caps[j].center;
          const want = (caps[i].theta + caps[j].theta) * 0.85;
          if (want >= Math.PI) continue;
          const dot = Math.max(-1, Math.min(1, a.x * b.x + a.y * b.y + a.z * b.z));
          const gap = Math.acos(dot);
          if (gap >= want) continue;
          const tax = a.x * dot - b.x, tay = a.y * dot - b.y, taz = a.z * dot - b.z;
          const tbx = b.x * dot - a.x, tby = b.y * dot - a.y, tbz = b.z * dot - a.z;
          const la = Math.hypot(tax, tay, taz), lb = Math.hypot(tbx, tby, tbz);
          if (la < 1e-9 || lb < 1e-9) continue;
          const push = (want - gap) * 0.5;
          dx[i] += (tax / la) * push; dy[i] += (tay / la) * push; dz[i] += (taz / la) * push;
          dx[j] += (tbx / lb) * push; dy[j] += (tby / lb) * push; dz[j] += (tbz / lb) * push;
          moved = true;
        }
      }
      if (!moved) break;
      for (let i = 0; i < n; i++) {
        const c = caps[i].center;
        caps[i].center = normalize({ x: c.x + dx[i], y: c.y + dy[i], z: c.z + dz[i] });
      }
    }
  }

  const out: SpherePoint[] = new Array<SpherePoint>(total);
  for (const cap of caps) {
    const m = cap.members.length;
    const ordered = [...cap.members].sort((a, b) => {
      const da = nodes[a].degree ?? nodes[a].val ?? 0, db = nodes[b].degree ?? nodes[b].val ?? 0;
      return db - da || compare(nodes[a].id, nodes[b].id) || a - b;
    });
    const c = cap.center;
    const u = perpendicular(c);
    const v: SpherePoint = { x: c.y * u.z - c.z * u.y, y: c.z * u.x - c.x * u.z, z: c.x * u.y - c.y * u.x };
    ordered.forEach((nodeIndex, k) => {
      const phi = m === 1 ? 0 : cap.theta * Math.sqrt(k / (m - 1 + 0.5));
      const alpha = k * GOLDEN_ANGLE;
      const sp = Math.sin(phi), cp = Math.cos(phi);
      const ca = Math.cos(alpha), sa = Math.sin(alpha);
      out[nodeIndex] = normalize({
        x: c.x * cp + sp * (u.x * ca + v.x * sa),
        y: c.y * cp + sp * (u.y * ca + v.y * sa),
        z: c.z * cp + sp * (u.z * ca + v.z * sa),
      });
    });
  }
  return out;
}

/** Deterministic xorshift32 PRNG for reproducible synthetic corpora. */
function makeRng(seed: number): () => number {
  let state = seed >>> 0 || 1;
  return () => {
    state ^= state << 13;
    state ^= state >>> 17;
    state ^= state << 5;
    return (state >>> 0) / 4294967296;
  };
}

interface CorpusProfile {
  name: string;
  rawNodes: number;
  shownNodes: number;
  communities: number;
  crossEdges: number;
  seed: number;
}

const PROFILES: CorpusProfile[] = [
  { name: "DevCouncil files", rawNodes: 2_789, shownNodes: 2_789, communities: 85, crossEdges: 4_200, seed: 101 },
  { name: "GitPulse files", rawNodes: 4_289, shownNodes: 4_289, communities: 110, crossEdges: 6_800, seed: 202 },
  { name: "DevCouncil 5k symbols", rawNodes: 5_000, shownNodes: 5_000, communities: 140, crossEdges: 9_500, seed: 303 },
  { name: "DevCouncil full symbols", rawNodes: 48_934, shownNodes: 5_000, communities: 180, crossEdges: 11_000, seed: 404 },
  { name: "GitPulse full symbols", rawNodes: 112_364, shownNodes: 5_000, communities: 220, crossEdges: 12_500, seed: 505 },
];

function generateCorpus(profile: CorpusProfile): { before: GlobeModelInput; after: GlobeModelInput } {
  const rng = makeRng(profile.seed);
  const communityNames = Array.from({ length: profile.communities }, (_, c) => {
    const tier = ["rust", "src", "backend", "lib", "packages"][c % 5];
    return `${tier}/mod_${String(c).padStart(3, "0")}`;
  });

  // Zipf-weighted community assignment so cap sizes match real repository trees.
  const cdf: number[] = [];
  let sum = 0;
  for (let c = 0; c < profile.communities; c++) {
    sum += 1 / Math.pow(c + 1, 0.85);
    cdf.push(sum);
  }
  const pickCommunity = (): number => {
    const target = rng() * sum;
    let lo = 0, hi = cdf.length - 1;
    while (lo < hi) {
      const mid = (lo + hi) >> 1;
      if (cdf[mid] < target) lo = mid + 1;
      else hi = mid;
    }
    return lo;
  };

  // Sample raw nodes and keep top `shownNodes` by degree to mirror DevMap truncation.
  const raw: Array<{ id: string; community: string; commIdx: number; degree: number }> = [];
  for (let i = 0; i < profile.rawNodes; i++) {
    const commIdx = pickCommunity();
    const community = communityNames[commIdx];
    const degree = Math.floor(Math.pow(rng(), 4) * 80) + 1;
    raw.push({ id: `${community}/n_${i}`, community, commIdx, degree });
  }
  if (profile.rawNodes > profile.shownNodes) {
    raw.sort((a, b) => b.degree - a.degree || compare(a.id, b.id));
    raw.length = profile.shownNodes;
  }

  const nodes = raw.map(({ id, community, degree }) => ({ id, community, degree }));
  const membersByComm: number[][] = Array.from({ length: profile.communities }, () => []);
  raw.forEach((n, idx) => membersByComm[n.commIdx].push(idx));
  const populated = membersByComm.map((m, i) => (m.length > 0 ? i : -1)).filter((i) => i >= 0);

  // Clustered inter-community dependencies (each community calls ~2-4 neighbor modules heavily).
  const links: GlobeModelLink[] = [];
  for (let e = 0; e < profile.crossEdges; e++) {
    const ca = populated[Math.floor(rng() * populated.length)];
    const partnerOffset = 1 + Math.floor(rng() * 3);
    const cb = populated[(populated.indexOf(ca) + partnerOffset) % populated.length];
    if (ca === cb) continue;
    const ma = membersByComm[ca];
    const mb = membersByComm[cb];
    links.push({
      sourceIndex: ma[Math.floor(rng() * ma.length)],
      targetIndex: mb[Math.floor(rng() * mb.length)],
    });
  }

  const addedNodes = Array.from({ length: 12 }, (_, i) => ({
    id: `aaa_new_pkg/n_${i}`,
    community: "aaa_new_pkg",
    degree: i + 1,
  }));

  return {
    before: { nodes, links },
    after: { nodes: [...nodes, ...addedNodes], links },
  };
}

function chord(a: SpherePoint, b: SpherePoint): number {
  return Math.hypot(a.x - b.x, a.y - b.y, a.z - b.z);
}

interface Metrics {
  layoutMs: number;
  jumpRatePct: number;
  meanDispPct: number;
  meanCrossEdgeChord: number;
}

function evaluate(
  fn: (m: GlobeModelInput) => SpherePoint[],
  beforeModel: GlobeModelInput,
  afterModel: GlobeModelInput,
): Metrics {
  // Warm up JIT once, then time 3 runs and take median.
  fn(beforeModel);
  const times: number[] = [];
  let beforePts: SpherePoint[] = [];
  for (let r = 0; r < 3; r++) {
    const t0 = performance.now();
    beforePts = fn(beforeModel);
    times.push(performance.now() - t0);
  }
  times.sort((a, b) => a - b);
  const layoutMs = times[1];

  const afterPts = fn(afterModel);
  const unchangedCount = beforeModel.nodes.length;
  let jumped = 0;
  let dispSum = 0;
  for (let i = 0; i < unchangedCount; i++) {
    const d = chord(beforePts[i], afterPts[i]);
    dispSum += d;
    if (d > JUMP_THRESHOLD_CHORD) jumped++;
  }

  let edgeChordSum = 0;
  let edgeCount = 0;
  for (const link of beforeModel.links ?? []) {
    if (communityKey(beforeModel.nodes[link.sourceIndex]) === communityKey(beforeModel.nodes[link.targetIndex])) {
      continue;
    }
    edgeChordSum += chord(beforePts[link.sourceIndex], beforePts[link.targetIndex]);
    edgeCount++;
  }

  return {
    layoutMs,
    jumpRatePct: (jumped / unchangedCount) * 100,
    meanDispPct: (dispSum / unchangedCount / 2) * 100,
    meanCrossEdgeChord: edgeCount > 0 ? edgeChordSum / edgeCount : 0,
  };
}

interface Row {
  corpus: string;
  rawNodes: number;
  shownNodes: number;
  baseline: Metrics;
  candidate: Metrics;
}

const rows: Row[] = PROFILES.map((profile) => {
  const { before, after } = generateCorpus(profile);
  return {
    corpus: profile.name,
    rawNodes: profile.rawNodes,
    shownNodes: profile.shownNodes,
    baseline: evaluate(layoutOnSphereBaseline, before, after),
    candidate: evaluate(layoutOnSphere, before, after),
  };
});

const args = new Set(process.argv.slice(2));
if (args.has("--json")) {
  console.log(JSON.stringify(rows, null, 2));
} else if (args.has("--csv")) {
  console.log(
    "corpus,raw_nodes,shown_nodes,base_ms,cand_ms,base_jump_pct,cand_jump_pct,base_disp_pct,cand_disp_pct,base_edge_chord,cand_edge_chord",
  );
  for (const r of rows) {
    console.log(
      [
        `"${r.corpus}"`,
        r.rawNodes,
        r.shownNodes,
        r.baseline.layoutMs.toFixed(2),
        r.candidate.layoutMs.toFixed(2),
        r.baseline.jumpRatePct.toFixed(2),
        r.candidate.jumpRatePct.toFixed(2),
        r.baseline.meanDispPct.toFixed(3),
        r.candidate.meanDispPct.toFixed(3),
        r.baseline.meanCrossEdgeChord.toFixed(4),
        r.candidate.meanCrossEdgeChord.toFixed(4),
      ].join(","),
    );
  }
} else {
  const pad = (s: string, w: number) => s.padEnd(w);
  const rpad = (s: string, w: number) => s.padStart(w);
  console.log(
    `${pad("Corpus", 24)} ${rpad("Shown", 6)} | ${rpad("Base ms", 8)} ${rpad("Cand ms", 8)} | ${rpad("Base Jump%", 10)} ${rpad("Cand Jump%", 10)} | ${rpad("Base Disp%", 10)} ${rpad("Cand Disp%", 10)} | ${rpad("Base Edge", 9)} ${rpad("Cand Edge", 9)}`,
  );
  console.log("-".repeat(124));
  for (const r of rows) {
    console.log(
      `${pad(r.corpus, 24)} ${rpad(String(r.shownNodes), 6)} | ` +
        `${rpad(r.baseline.layoutMs.toFixed(2), 8)} ${rpad(r.candidate.layoutMs.toFixed(2), 8)} | ` +
        `${rpad(r.baseline.jumpRatePct.toFixed(2) + "%", 10)} ${rpad(r.candidate.jumpRatePct.toFixed(2) + "%", 10)} | ` +
        `${rpad(r.baseline.meanDispPct.toFixed(3) + "%", 10)} ${rpad(r.candidate.meanDispPct.toFixed(3) + "%", 10)} | ` +
        `${rpad(r.baseline.meanCrossEdgeChord.toFixed(4), 9)} ${rpad(r.candidate.meanCrossEdgeChord.toFixed(4), 9)}`,
    );
  }
}
