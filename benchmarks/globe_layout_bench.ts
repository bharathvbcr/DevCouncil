#!/usr/bin/env bun
/**
 * Reproducible benchmark comparing baseline flat `snakeFibonacci` globe layout
 * against hierarchical spherical quad-cap subdivision by directory prefix.
 *
 * Usage:
 *   bun run benchmarks/globe_layout_bench.ts [--devcouncil=PATH] [--gitpulse=PATH] [--json]
 */

import { execFileSync } from "node:child_process";
import { existsSync } from "node:fs";
import { resolve } from "node:path";
import {
  layoutOnSphere as layoutCandidate,
  type GlobeModelInput,
  type SpherePoint,
} from "../rust/devmap-query/assets/code-map/src/globeLayout";
import { normalizeArea } from "../rust/devmap-query/assets/code-map/src/areaTree";

// ---------------------------------------------------------------------------
// Baseline layoutOnSphere (pre-change flat alphabetical snakeFibonacci)
// ---------------------------------------------------------------------------
const BASE_CAP_FILL = 0.8;
const GOLDEN_ANGLE = Math.PI * (3 - Math.sqrt(5));
const BASE_MAX_RELAX_PASSES = 24;
const BASE_RELAX_PAIR_BUDGET = 6_000_000;

function compare(a: string, b: string): number {
  return a < b ? -1 : a > b ? 1 : 0;
}

function normalizeVec(p: SpherePoint): SpherePoint {
  const len = Math.hypot(p.x, p.y, p.z);
  if (len < 1e-12) return { x: 0, y: 0, z: 1 };
  return { x: p.x / len, y: p.y / len, z: p.z / len };
}

function perpendicular(c: SpherePoint): SpherePoint {
  const ax = Math.abs(c.x), ay = Math.abs(c.y), az = Math.abs(c.z);
  const axis: SpherePoint = ax <= ay && ax <= az ? { x: 1, y: 0, z: 0 } : ay <= az ? { x: 0, y: 1, z: 0 } : { x: 0, y: 0, z: 1 };
  return normalizeVec({
    x: axis.y * c.z - axis.z * c.y,
    y: axis.z * c.x - axis.x * c.z,
    z: axis.x * c.y - axis.y * c.x,
  });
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

function layoutBaseline(model: GlobeModelInput): SpherePoint[] {
  const nodes = model.nodes;
  const total = nodes.length;
  if (total === 0) return [];
  const byKey = new Map<string, number[]>();
  nodes.forEach((node, index) => {
    const key = (node.community || node.area || "").trim() || "_";
    const list = byKey.get(key);
    if (list) list.push(index);
    else byKey.set(key, [index]);
  });
  const keys = [...byKey.keys()].sort(compare);
  const centers = snakeFibonacci(keys.length);
  const caps = keys.map((key, i) => {
    const members = byKey.get(key) as number[];
    const cosTheta = Math.max(-1, 1 - (2 * BASE_CAP_FILL * members.length) / total);
    return { members, theta: Math.acos(cosTheta), center: centers[i] };
  });

  const n = caps.length;
  if (n >= 2) {
    const pairs = (n * (n - 1)) / 2;
    const passes = Math.min(BASE_MAX_RELAX_PASSES, Math.floor(BASE_RELAX_PAIR_BUDGET / pairs));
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
        caps[i].center = normalizeVec({ x: c.x + dx[i], y: c.y + dy[i], z: c.z + dz[i] });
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
      out[nodeIndex] = normalizeVec({
        x: c.x * cp + sp * (u.x * ca + v.x * sa),
        y: c.y * cp + sp * (u.y * ca + v.y * sa),
        z: c.z * cp + sp * (u.z * ca + v.z * sa),
      });
    });
  }
  return out;
}

// ---------------------------------------------------------------------------
// Corpus builders (real git file trees with deterministic fallback)
// ---------------------------------------------------------------------------
function mulberry32(seed: number): () => number {
  let a = seed >>> 0;
  return () => {
    a = (a + 0x6d2b79f5) >>> 0;
    let t = Math.imul(a ^ (a >>> 15), 1 | a);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

function listGitFiles(repoDir: string): string[] | null {
  if (!existsSync(repoDir)) return null;
  try {
    const out = execFileSync("git", ["-C", repoDir, "ls-files"], { encoding: "utf8", maxBuffer: 64 * 1024 * 1024 });
    return out.split(/\r?\n/).filter(Boolean).sort(compare);
  } catch {
    return null;
  }
}

function fileToCommunity(filePath: string): string {
  const parts = normalizeArea(filePath).split("/").filter(Boolean);
  if (parts.length <= 1) return "_";
  const dirParts = parts.slice(0, -1);
  // Keep up to 3 directory segments to reflect real DevMap subsystem/folder nesting.
  return dirParts.slice(0, 3).join("/");
}

function syntheticGitPulseFiles(): string[] {
  const buckets: Array<[string, number]> = [
    ["src/lib/components", 780],
    ["src/lib/stores", 420],
    ["src/lib/codeintel", 360],
    ["src/lib/utils", 320],
    ["src/lib/views", 283],
    ["src-tauri/src/commands", 320],
    ["src-tauri/src/git", 260],
    ["src-tauri/src/mcp", 254],
    ["src-tauri/framework/core", 240],
    ["src-tauri/framework/ui", 212],
    ["src-tauri/vendored/devmap-query", 210],
    ["src-tauri/vendored/devmap-store", 187],
    ["scripts/fixtures", 140],
    ["scripts/checks", 139],
    ["src-tauri/tests", 169],
    ["harness/scenarios", 123],
    ["apps/mobile/src", 59],
    ["docs/guides", 55],
    ["packages/waylode-core", 34],
    ["tests/e2e", 32],
    ["_", 34],
  ];
  const files: string[] = [];
  for (const [dir, count] of buckets) {
    for (let i = 0; i < count; i++) {
      files.push(dir === "_" ? `root_${i}.ts` : `${dir}/file_${i}.ts`);
    }
  }
  return files;
}

type NodeInput = GlobeModelInput["nodes"][number];

function buildFileCorpus(files: string[], targetCount: number, seed: number): NodeInput[] {
  const rand = mulberry32(seed);
  const selected: string[] = [];
  if (files.length >= targetCount) {
    // Deterministic stride sampling to preserve directory proportions.
    for (let i = 0; i < targetCount; i++) {
      const idx = Math.floor((i * files.length) / targetCount);
      selected.push(files[idx]);
    }
  } else {
    for (let i = 0; i < targetCount; i++) {
      selected.push(files[i % files.length]);
    }
  }
  return selected.map((file, i) => ({
    id: `${file}#${i}`,
    community: fileToCommunity(file),
    degree: Math.floor(Math.pow(rand(), 3) * 40),
  }));
}

function buildSymbolCorpus(
  files: string[],
  rawCount: number,
  shownCount: number,
  seed: number,
): { rawCount: number; nodes: NodeInput[] } {
  const rand = mulberry32(seed);
  const raw: Array<{ id: string; community: string; degree: number; rank: number }> = new Array(rawCount);
  for (let i = 0; i < rawCount; i++) {
    const file = files[i % files.length];
    const degree = Math.floor(Math.pow(rand(), 4) * 120);
    raw[i] = {
      id: `${file}::sym_${i}`,
      community: fileToCommunity(file),
      degree,
      rank: degree * 1000 + Math.floor(rand() * 1000),
    };
  }
  raw.sort((a, b) => b.rank - a.rank || compare(a.id, b.id));
  const shown = raw.slice(0, shownCount).map(({ id, community, degree }) => ({ id, community, degree }));
  return { rawCount, nodes: shown };
}

// ---------------------------------------------------------------------------
// Metrics
// ---------------------------------------------------------------------------
const JUMP_THRESHOLD_CHORD = 0.1; // 5% of sphere diameter (2.0)

function chord(a: SpherePoint, b: SpherePoint): number {
  return Math.hypot(a.x - b.x, a.y - b.y, a.z - b.z);
}

function geodesic(a: SpherePoint, b: SpherePoint): number {
  const dot = Math.max(-1, Math.min(1, a.x * b.x + a.y * b.y + a.z * b.z));
  return Math.acos(dot);
}

function topPrefix(community: string): string {
  const norm = normalizeArea(community);
  if (!norm) return "_";
  const slash = norm.indexOf("/");
  return slash < 0 ? norm : norm.slice(0, slash);
}

function parentPrefix(community: string): string {
  const norm = normalizeArea(community);
  if (!norm) return "";
  const slash = norm.lastIndexOf("/");
  return slash < 0 ? "" : norm.slice(0, slash);
}

function measureEdit(
  layoutFn: (m: GlobeModelInput) => SpherePoint[],
  baseNodes: NodeInput[],
  addedNodes: NodeInput[],
  unrelatedFilter?: (node: NodeInput) => boolean,
): {
  jumpRate: number;
  meanChord: number;
  unrelatedJumpRate: number;
  unrelatedMeanChord: number;
} {
  const before = layoutFn({ nodes: baseNodes });
  const after = layoutFn({ nodes: [...baseNodes, ...addedNodes] });

  let jumps = 0;
  let sumChord = 0;
  let uCount = 0;
  let uJumps = 0;
  let uSumChord = 0;

  for (let i = 0; i < baseNodes.length; i++) {
    const d = chord(before[i], after[i]);
    sumChord += d;
    if (d > JUMP_THRESHOLD_CHORD) jumps++;
    if (unrelatedFilter && unrelatedFilter(baseNodes[i])) {
      uCount++;
      uSumChord += d;
      if (d > JUMP_THRESHOLD_CHORD) uJumps++;
    }
  }

  return {
    jumpRate: jumps / baseNodes.length,
    meanChord: sumChord / baseNodes.length,
    unrelatedJumpRate: uCount > 0 ? uJumps / uCount : 0,
    unrelatedMeanChord: uCount > 0 ? uSumChord / uCount : 0,
  };
}

function measureLocality(nodes: NodeInput[], pts: SpherePoint[]): {
  siblingRad: number;
  nonSiblingRad: number;
  ratio: number;
} {
  const sums = new Map<string, { x: number; y: number; z: number }>();
  for (let i = 0; i < nodes.length; i++) {
    const key = normalizeArea(nodes[i].community || nodes[i].area || "") || "_";
    const cur = sums.get(key) ?? { x: 0, y: 0, z: 0 };
    cur.x += pts[i].x;
    cur.y += pts[i].y;
    cur.z += pts[i].z;
    sums.set(key, cur);
  }
  const entries = [...sums.entries()].map(([key, v]) => ({
    key,
    parent: parentPrefix(key),
    center: normalizeVec(v),
  }));

  let sibSum = 0, sibN = 0, nonSum = 0, nonN = 0;
  for (let i = 0; i < entries.length; i++) {
    for (let j = i + 1; j < entries.length; j++) {
      const d = geodesic(entries[i].center, entries[j].center);
      if (entries[i].parent !== "" && entries[i].parent === entries[j].parent) {
        sibSum += d;
        sibN++;
      } else {
        nonSum += d;
        nonN++;
      }
    }
  }
  const siblingRad = sibN > 0 ? sibSum / sibN : 0;
  const nonSiblingRad = nonN > 0 ? nonSum / nonN : 0;
  return {
    siblingRad,
    nonSiblingRad,
    ratio: nonSiblingRad > 0 ? siblingRad / nonSiblingRad : 0,
  };
}

function medianLayoutMs(layoutFn: (m: GlobeModelInput) => SpherePoint[], nodes: NodeInput[]): number {
  const times: number[] = [];
  for (let r = 0; r < 3; r++) {
    const t0 = performance.now();
    layoutFn({ nodes });
    times.push(performance.now() - t0);
  }
  times.sort((a, b) => a - b);
  return times[1];
}

// ---------------------------------------------------------------------------
// Main
// ---------------------------------------------------------------------------
const args = process.argv.slice(2);
const asJson = args.includes("--json");
const devCouncilArg = args.find((a) => a.startsWith("--devcouncil="))?.split("=")[1];
const gitPulseArg = args.find((a) => a.startsWith("--gitpulse="))?.split("=")[1];

const devCouncilDir = resolve(devCouncilArg ?? ".");
const gitPulseDir = resolve(gitPulseArg ?? "../GitPulse");

const devCouncilFiles = listGitFiles(devCouncilDir);
if (!devCouncilFiles || devCouncilFiles.length === 0) {
  console.error(`Failed to list git files in DevCouncil repo at ${devCouncilDir}`);
  process.exit(1);
}
const gitPulseFiles = listGitFiles(gitPulseDir) ?? syntheticGitPulseFiles();

interface CorpusSpec {
  name: string;
  rawNodes: number;
  nodes: NodeInput[];
  nestedTargetParent: string;
  nestedAddedCommunity: string;
}

const corpora: CorpusSpec[] = [
  {
    name: "DevCouncil files",
    rawNodes: 2_789,
    nodes: buildFileCorpus(devCouncilFiles, 2_789, 101),
    nestedTargetParent: "rust",
    nestedAddedCommunity: "rust/devmap-query/new_mod",
  },
  {
    name: "GitPulse files",
    rawNodes: 4_289,
    nodes: buildFileCorpus(gitPulseFiles, 4_289, 202),
    nestedTargetParent: "src",
    nestedAddedCommunity: "src/lib/new_mod",
  },
  {
    name: "DevCouncil 5k symbols",
    rawNodes: 5_000,
    nodes: buildSymbolCorpus(devCouncilFiles, 5_000, 5_000, 303).nodes,
    nestedTargetParent: "rust",
    nestedAddedCommunity: "rust/devmap-query/new_mod",
  },
  {
    name: "DevCouncil 48.9k symbols",
    rawNodes: 48_934,
    nodes: buildSymbolCorpus(devCouncilFiles, 48_934, 5_000, 404).nodes,
    nestedTargetParent: "rust",
    nestedAddedCommunity: "rust/devmap-query/new_mod",
  },
  {
    name: "GitPulse 112k symbols",
    rawNodes: 112_364,
    nodes: buildSymbolCorpus(gitPulseFiles, 112_364, 5_000, 505).nodes,
    nestedTargetParent: "src",
    nestedAddedCommunity: "src/lib/new_mod",
  },
];

interface VariantResult {
  layoutMs: number;
  topEditJumpPct: number;
  topEditMeanDispPct: number;
  nestedEditJumpPct: number;
  nestedEditMeanDispPct: number;
  unrelatedTopJumpPct: number;
  unrelatedTopMeanDispPct: number;
  siblingGeodesicRad: number;
  nonSiblingGeodesicRad: number;
  localityRatio: number;
}

function evaluateVariant(
  layoutFn: (m: GlobeModelInput) => SpherePoint[],
  corpus: CorpusSpec,
): VariantResult {
  const layoutMs = medianLayoutMs(layoutFn, corpus.nodes);
  const topAdded: NodeInput[] = Array.from({ length: 12 }, (_, i) => ({
    id: `__added_top__#${i}`,
    community: "new_top_subsystem",
    degree: i % 5,
  }));
  const nestedAdded: NodeInput[] = Array.from({ length: 12 }, (_, i) => ({
    id: `__added_nested__#${i}`,
    community: corpus.nestedAddedCommunity,
    degree: i % 5,
  }));

  const topEdit = measureEdit(layoutFn, corpus.nodes, topAdded);
  const nestedEdit = measureEdit(
    layoutFn,
    corpus.nodes,
    nestedAdded,
    (node) => topPrefix(node.community || node.area || "") !== corpus.nestedTargetParent,
  );
  const locality = measureLocality(corpus.nodes, layoutFn({ nodes: corpus.nodes }));

  return {
    layoutMs,
    topEditJumpPct: topEdit.jumpRate * 100,
    topEditMeanDispPct: (topEdit.meanChord / 2) * 100,
    nestedEditJumpPct: nestedEdit.jumpRate * 100,
    nestedEditMeanDispPct: (nestedEdit.meanChord / 2) * 100,
    unrelatedTopJumpPct: nestedEdit.unrelatedJumpRate * 100,
    unrelatedTopMeanDispPct: (nestedEdit.unrelatedMeanChord / 2) * 100,
    siblingGeodesicRad: locality.siblingRad,
    nonSiblingGeodesicRad: locality.nonSiblingRad,
    localityRatio: locality.ratio,
  };
}

const results = corpora.map((corpus) => ({
  corpus: corpus.name,
  rawNodes: corpus.rawNodes,
  shownNodes: corpus.nodes.length,
  baseline: evaluateVariant(layoutBaseline, corpus),
  candidate: evaluateVariant(layoutCandidate, corpus),
}));

if (asJson) {
  console.log(JSON.stringify(results, null, 2));
} else {
  console.log(
    "Corpus | Raw/Shown | Variant | Time(ms) | TopAdd Jump% | TopAdd Disp% | Nested Jump% | UnrelatedTop Jump% | Sibling(rad) | NonSib(rad) | Ratio",
  );
  console.log(
    "--- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---:",
  );
  for (const r of results) {
    for (const [label, v] of [["baseline", r.baseline], ["candidate", r.candidate]] as const) {
      console.log(
        `${r.corpus} | ${r.rawNodes}/${r.shownNodes} | ${label} | ${v.layoutMs.toFixed(1)} | ${v.topEditJumpPct.toFixed(2)}% | ${v.topEditMeanDispPct.toFixed(2)}% | ${v.nestedEditJumpPct.toFixed(2)}% | ${v.unrelatedTopJumpPct.toFixed(2)}% | ${v.siblingGeodesicRad.toFixed(3)} | ${v.nonSiblingGeodesicRad.toFixed(3)} | ${v.localityRatio.toFixed(3)}`,
      );
    }
  }
}
