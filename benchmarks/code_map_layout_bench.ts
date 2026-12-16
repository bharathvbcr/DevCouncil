#!/usr/bin/env bun
/**
 * Reproducible benchmark comparing the community-quotient stress layout
 * (with optional warm-start anchoring) against the prior size-sorted
 * shelf-packing baseline across five repository-scale graph workloads:
 *
 *   - DevCouncil-files       (2,789 files)
 *   - GitPulse-files         (4,289 files)
 *   - DevCouncil-symbols-5k  (5,000 symbols)
 *   - DevCouncil-symbols-full (48,934 raw symbols, top 5,000 shown)
 *   - GitPulse-symbols-full  (112,364 raw symbols, top 5,000 shown)
 *
 * Usage:
 *   bun benchmarks/code_map_layout_bench.ts
 *   bun benchmarks/code_map_layout_bench.ts --csv
 *   bun benchmarks/code_map_layout_bench.ts --json
 *   bun benchmarks/code_map_layout_bench.ts --payload DevCouncil-files=/path/to/viz.json
 */

import { readFileSync } from "node:fs";
import {
  buildCodeGraphModel,
  CODE_GRAPH_LAYOUT_HEIGHT,
  CODE_GRAPH_LAYOUT_WIDTH,
  layoutNodes,
  nodeCommunity,
  type CommunityCenter,
  type LaidOutNode,
} from "../rust/devmap-query/assets/code-map/src/graphPayload";
import type { GraphVizLink, GraphVizNode } from "../rust/devmap-query/assets/code-map/src/types";

interface DatasetSpec {
  name: string;
  rawNodes: number;
  communities: number;
  avgDegree: number;
  crossCommunityRatio: number;
  seed: number;
}

interface DatasetGraph {
  name: string;
  rawNodesCount: number;
  nodes: GraphVizNode[];
  links: GraphVizLink[];
}

const DEFAULT_DATASETS: readonly DatasetSpec[] = [
  {
    name: "DevCouncil-files",
    rawNodes: 2_789,
    communities: 42,
    avgDegree: 5.4,
    crossCommunityRatio: 0.48,
    seed: 0x101c0de,
  },
  {
    name: "GitPulse-files",
    rawNodes: 4_289,
    communities: 56,
    avgDegree: 5.8,
    crossCommunityRatio: 0.42,
    seed: 0x202c0de,
  },
  {
    name: "DevCouncil-symbols-5k",
    rawNodes: 5_000,
    communities: 48,
    avgDegree: 7.5,
    crossCommunityRatio: 0.62,
    seed: 0x303c0de,
  },
  {
    name: "DevCouncil-symbols-full",
    rawNodes: 48_934,
    communities: 64,
    avgDegree: 8.2,
    crossCommunityRatio: 0.71,
    seed: 0x404c0de,
  },
  {
    name: "GitPulse-symbols-full",
    rawNodes: 112_364,
    communities: 78,
    avgDegree: 8.6,
    crossCommunityRatio: 0.76,
    seed: 0x505c0de,
  },
];

function createPrng(seed: number): () => number {
  let state = seed >>> 0;
  return () => {
    state ^= state << 13;
    state ^= state >>> 17;
    state ^= state << 5;
    return (state >>> 0) / 0x100000000;
  };
}

/**
 * Generate a deterministic, repository-scale graph with power-law community
 * sizes, clustered inter-community topology, and configurable cross-community
 * edge ratio. When rawNodes > 5,000, simulates the top-5,000 degree cap.
 */
function generateDataset(spec: DatasetSpec): DatasetGraph {
  const rand = createPrng(spec.seed);
  const shownNodes = Math.min(5_000, spec.rawNodes);
  const commCount = spec.communities;

  // Power-law community weights so some communities are large and several
  // mid-sized communities have closely spaced sizes (typical of Louvain).
  const rawWeights: number[] = [];
  let weightSum = 0;
  for (let c = 0; c < commCount; c++) {
    const w = 1 / Math.pow(c + 1.5, 0.85);
    rawWeights.push(w);
    weightSum += w;
  }

  const commSizes: number[] = [];
  let assigned = 0;
  for (let c = 0; c < commCount; c++) {
    const count = c === commCount - 1
      ? Math.max(1, shownNodes - assigned)
      : Math.max(2, Math.round((rawWeights[c] / weightSum) * shownNodes));
    commSizes.push(count);
    assigned += count;
  }
  // Adjust last communities to hit exact shownNodes.
  while (assigned > shownNodes) {
    for (let c = 0; c < commCount && assigned > shownNodes; c++) {
      if (commSizes[c] > 2) { commSizes[c]--; assigned--; }
    }
  }
  while (assigned < shownNodes) {
    commSizes[0]++;
    assigned++;
  }

  // Create a 2D latent cluster layout for communities so cross-community edges
  // have genuine module locality (neighboring subsystems couple heavily).
  const commNeighbors: number[][] = Array.from({ length: commCount }, () => []);
  const latentX = Array.from({ length: commCount }, () => rand());
  const latentY = Array.from({ length: commCount }, () => rand());
  for (let c = 0; c < commCount; c++) {
    const ranked = Array.from({ length: commCount }, (_, j) => ({
      j,
      d: Math.hypot(latentX[c] - latentX[j], latentY[c] - latentY[j]),
    }))
      .filter(entry => entry.j !== c)
      .sort((a, b) => a.d - b.d);
    const fanout = 2 + (c % 4);
    for (let k = 0; k < Math.min(fanout, ranked.length); k++) {
      commNeighbors[c].push(ranked[k].j);
    }
  }

  const nodes: GraphVizNode[] = [];
  const commNodeRanges: Array<{ start: number; len: number }> = [];
  let nodeIdx = 0;
  for (let c = 0; c < commCount; c++) {
    const start = nodeIdx;
    const len = commSizes[c];
    const commName = `community-${c}`;
    for (let m = 0; m < len; m++) {
      const id = `pkg-${c}/mod-${m % 12}/sym-${nodeIdx}.ts`;
      const degree = Math.max(1, Math.round(1 + Math.pow(rand(), 3) * 40));
      nodes.push({
        id,
        name: `sym-${nodeIdx}.ts`,
        path: id,
        kind: spec.name.includes("files") ? "file" : "function",
        community: commName,
        degree,
      });
      nodeIdx++;
    }
    commNodeRanges.push({ start, len });
  }

  const links: GraphVizLink[] = [];
  const targetLinks = Math.min(45_000, Math.round((shownNodes * spec.avgDegree) / 2));
  const seen = new Set<string>();
  for (let e = 0; e < targetLinks; e++) {
    const cA = Math.floor(rand() * commCount);
    const rangeA = commNodeRanges[cA];
    const srcIdx = rangeA.start + Math.floor(rand() * rangeA.len);
    let dstIdx: number;
    if (rand() < spec.crossCommunityRatio && commNeighbors[cA].length > 0) {
      const neighbors = commNeighbors[cA];
      const cB = neighbors[Math.floor(rand() * neighbors.length)];
      const rangeB = commNodeRanges[cB];
      dstIdx = rangeB.start + Math.floor(rand() * rangeB.len);
    } else {
      dstIdx = rangeA.start + Math.floor(rand() * rangeA.len);
    }
    if (srcIdx === dstIdx) continue;
    const key = `${srcIdx}->${dstIdx}`;
    if (seen.has(key)) continue;
    seen.add(key);
    links.push({
      source: nodes[srcIdx].id,
      target: nodes[dstIdx].id,
      kind: "calls",
    });
  }

  return {
    name: spec.name,
    rawNodesCount: spec.rawNodes,
    nodes,
    links,
  };
}

/**
 * Exact reference copy of the prior size-sorted shelf-packing baseline +
 * 2,000,000-visit refineDependencyLayout for A/B comparison.
 */
function layoutNodesShelfBaseline(
  nodes: GraphVizNode[],
  width: number,
  height: number,
  links: readonly GraphVizLink[],
): LaidOutNode[] {
  const names = [...new Set(nodes.map(nodeCommunity))].sort();
  const colors = new Map(names.map((name, index) => [name, index]));
  const byCommunity = new Map<string, LaidOutNode[]>();
  const result = nodes.map((node): LaidOutNode => {
    const degree = Math.max(1, typeof node.degree === "number" && Number.isFinite(node.degree) ? node.degree : 1);
    const laidOut: LaidOutNode = {
      ...node,
      label: node.name || node.id,
      x: 0,
      y: 0,
      radius: Math.min(9, 4 + Math.sqrt(degree)),
      colorIndex: colors.get(nodeCommunity(node)) ?? 0,
    };
    const name = nodeCommunity(node);
    const members = byCommunity.get(name) ?? [];
    members.push(laidOut);
    byCommunity.set(name, members);
    return laidOut;
  });

  const groups = [...byCommunity]
    .map(([name, members]) => ({
      name,
      members,
      radius: 24 * Math.sqrt(members.length) + 34,
      x: 0,
      y: 0,
    }))
    .sort((a, b) => b.members.length - a.members.length || a.name.localeCompare(b.name));

  const area = groups.reduce((sum, group) => sum + (group.radius * 2) ** 2, 0);
  const shelfWidth = Math.max(groups[0]?.radius * 2 || 0, Math.sqrt((area * width) / height));
  let x = 0, y = 0, rowHeight = 0, usedWidth = 0;
  for (const group of groups) {
    const size = group.radius * 2;
    if (x > 0 && x + size > shelfWidth) {
      y += rowHeight;
      x = 0;
      rowHeight = 0;
    }
    group.x = x + group.radius;
    group.y = y + group.radius;
    x += size;
    rowHeight = Math.max(rowHeight, size);
    usedWidth = Math.max(usedWidth, x);
  }
  const usedHeight = y + rowHeight;
  const fit = Math.min((width - 48) / Math.max(1, usedWidth), (height - 64) / Math.max(1, usedHeight));
  const offsetX = (width - usedWidth * fit) / 2;
  const offsetY = (height - usedHeight * fit) / 2;
  for (const group of groups) {
    group.members.sort((a, b) => b.radius - a.radius || a.id.localeCompare(b.id));
    group.members.forEach((node, index) => {
      const angle = index * Math.PI * (3 - Math.sqrt(5));
      const distance = 24 * Math.sqrt(index);
      node.x = offsetX + (group.x + Math.cos(angle) * distance) * fit;
      node.y = offsetY + (group.y + Math.sin(angle) * distance) * fit;
      node.radius *= Math.min(1.6, fit);
    });
  }

  if (links.length) {
    const byId = new Map(result.map(node => [node.id, node]));
    const neighbors = new Map<string, LaidOutNode[]>();
    for (const link of links) {
      const a = byId.get(link.source), b = byId.get(link.target);
      if (!a || !b || a === b) continue;
      const out = neighbors.get(a.id) ?? [], into = neighbors.get(b.id) ?? [];
      out.push(b);
      into.push(a);
      neighbors.set(a.id, out);
      neighbors.set(b.id, into);
    }
    for (const rows of neighbors.values()) rows.sort((a, b) => a.id.localeCompare(b.id));
    let visits = 0;
    outer: for (let pass = 0; pass < 8; pass++) {
      for (const group of groups) {
        const members = group.members;
        for (let i = 0; i < members.length; i++) {
          const a = members[i];
          for (let trial = 0; trial < 3; trial++) {
            const b = members[(i + 1 + ((i * 31 + pass * 131 + trial * 47) % members.length)) % members.length];
            if (a === b) continue;
            const from = neighbors.get(a.id) ?? [], to = neighbors.get(b.id) ?? [];
            visits += from.length + to.length;
            if (visits > 2_000_000) break outer;
            let delta = 0;
            for (const n of from) {
              if (n === b) continue;
              delta += (b.x - n.x) ** 2 + (b.y - n.y) ** 2 - (a.x - n.x) ** 2 - (a.y - n.y) ** 2;
            }
            for (const n of to) {
              if (n === a) continue;
              delta += (a.x - n.x) ** 2 + (a.y - n.y) ** 2 - (b.x - n.x) ** 2 - (b.y - n.y) ** 2;
            }
            if (delta < -1e-8) {
              [a.x, b.x] = [b.x, a.x];
              [a.y, b.y] = [b.y, a.y];
            }
          }
        }
      }
    }
  }
  return result;
}

function median(values: number[]): number {
  const sorted = [...values].sort((a, b) => a - b);
  return sorted[Math.floor(sorted.length / 2)];
}

function measureMs(fn: () => void, runs = 5): number {
  fn(); // warmup
  const samples: number[] = [];
  for (let i = 0; i < runs; i++) {
    const start = performance.now();
    fn();
    samples.push(performance.now() - start);
  }
  return median(samples);
}

function meanCrossCommunityEdgeLength(nodes: readonly LaidOutNode[], links: readonly GraphVizLink[]): number {
  const byId = new Map(nodes.map(n => [n.id, n]));
  let total = 0;
  let count = 0;
  for (const link of links) {
    const a = byId.get(link.source);
    const b = byId.get(link.target);
    if (!a || !b) continue;
    if (nodeCommunity(a) === nodeCommunity(b)) continue;
    total += Math.hypot(a.x - b.x, a.y - b.y);
    count++;
  }
  return count > 0 ? total / count : 0;
}

function editStability(
  before: readonly LaidOutNode[],
  after: readonly LaidOutNode[],
  width: number,
  height: number,
): { jumpRatePct: number; meanDispPct: number } {
  const diag = Math.hypot(width, height);
  const afterById = new Map(after.map(n => [n.id, n]));
  let jumps = 0;
  let dispSum = 0;
  let compared = 0;
  for (const prev of before) {
    const next = afterById.get(prev.id);
    if (!next) continue;
    const d = Math.hypot(next.x - prev.x, next.y - prev.y) / diag;
    if (d > 0.05) jumps++;
    dispSum += d;
    compared++;
  }
  return {
    jumpRatePct: compared > 0 ? (jumps / compared) * 100 : 0,
    meanDispPct: compared > 0 ? (dispSum / compared) * 100 : 0,
  };
}

function extractCenters(nodes: readonly LaidOutNode[]): Record<string, CommunityCenter> {
  const buckets = new Map<string, { minX: number; maxX: number; minY: number; maxY: number }>();
  for (const n of nodes) {
    const c = nodeCommunity(n);
    const cur = buckets.get(c);
    if (!cur) {
      buckets.set(c, { minX: n.x - n.radius, maxX: n.x + n.radius, minY: n.y - n.radius, maxY: n.y + n.radius });
    } else {
      cur.minX = Math.min(cur.minX, n.x - n.radius);
      cur.maxX = Math.max(cur.maxX, n.x + n.radius);
      cur.minY = Math.min(cur.minY, n.y - n.radius);
      cur.maxY = Math.max(cur.maxY, n.y + n.radius);
    }
  }
  const centers: Record<string, CommunityCenter> = {};
  for (const [name, b] of buckets) {
    centers[name] = { x: (b.minX + b.maxX) / 2, y: (b.minY + b.maxY) / 2 };
  }
  return centers;
}

function addSingleSymbolEdit(dataset: DatasetGraph): { nodes: GraphVizNode[]; links: GraphVizLink[] } {
  // Pick a community whose size is close to another community so shelf-packing
  // size-sorting stress is exercised realistically.
  const counts = new Map<string, GraphVizNode[]>();
  for (const n of dataset.nodes) {
    const c = nodeCommunity(n);
    const list = counts.get(c) ?? [];
    list.push(n);
    counts.set(c, list);
  }
  const ordered = [...counts.entries()].sort((a, b) => b[1].length - a[1].length || a[0].localeCompare(b[0]));
  let targetIdx = ordered.findIndex((entry, idx) => idx > 0 && entry[1].length === ordered[idx - 1][1].length);
  if (targetIdx < 0) {
    targetIdx = Math.min(ordered.length - 1, Math.max(1, Math.floor(ordered.length * 0.2)));
  }
  const [targetComm, members] = ordered[targetIdx];
  const otherCommMembers = ordered[(targetIdx + 1) % ordered.length][1];

  const added: GraphVizNode = {
    id: `${targetComm}/added_incremental_symbol.ts`,
    name: "added_incremental_symbol.ts",
    path: `${targetComm}/added_incremental_symbol.ts`,
    kind: members[0]?.kind ?? "function",
    community: targetComm,
    degree: 4,
  };
  const extraLinks: GraphVizLink[] = [
    { source: added.id, target: members[0].id, kind: "calls" },
    ...(members[1] ? [{ source: added.id, target: members[1].id, kind: "calls" }] : []),
    ...(otherCommMembers[0] ? [{ source: added.id, target: otherCommMembers[0].id, kind: "calls" }] : []),
  ];
  return {
    nodes: [...dataset.nodes, added],
    links: [...dataset.links, ...extraLinks],
  };
}

function loadPayloadOverride(name: string, filePath: string): DatasetGraph {
  const raw = JSON.parse(readFileSync(filePath, "utf8"));
  const model = buildCodeGraphModel(raw, CODE_GRAPH_LAYOUT_WIDTH, CODE_GRAPH_LAYOUT_HEIGHT);
  const rawNodesCount = Array.isArray(raw?.nodes) ? raw.nodes.length : model.nodes.length;
  const nodes: GraphVizNode[] = model.nodes.map(({ label: _l, x: _x, y: _y, radius: _r, colorIndex: _c, ...rest }) => rest);
  const links: GraphVizLink[] = model.links.map(({ sourceIndex: _s, targetIndex: _t, ...rest }) => rest);
  return { name, rawNodesCount, nodes, links };
}

interface BenchmarkRow {
  dataset: string;
  rawNodes: number;
  shownNodes: number;
  links: number;
  baselineMs: number;
  quotientColdMs: number;
  quotientWarmMs: number;
  speedup: number;
  baselineJumpPct: number;
  quotientJumpPct: number;
  baselineDispPct: number;
  quotientDispPct: number;
  baselineCrossEdgeLen: number;
  quotientCrossEdgeLen: number;
  crossEdgeDeltaPct: number;
  outOfBounds: number;
}

function main(): void {
  const args = process.argv.slice(2);
  const csvMode = args.includes("--csv");
  const jsonMode = args.includes("--json");
  const overrides = new Map<string, string>();
  for (let i = 0; i < args.length; i++) {
    if (args[i] === "--payload" && args[i + 1]) {
      const eq = args[i + 1].indexOf("=");
      if (eq > 0) {
        overrides.set(args[i + 1].slice(0, eq), args[i + 1].slice(eq + 1));
      }
      i++;
    }
  }

  const width = CODE_GRAPH_LAYOUT_WIDTH;
  const height = CODE_GRAPH_LAYOUT_HEIGHT;
  const rows: BenchmarkRow[] = [];

  for (const spec of DEFAULT_DATASETS) {
    const overridePath = overrides.get(spec.name);
    const dataset = overridePath ? loadPayloadOverride(spec.name, overridePath) : generateDataset(spec);
    const edited = addSingleSymbolEdit(dataset);

    const baselineBefore = layoutNodesShelfBaseline(dataset.nodes, width, height, dataset.links);
    const baselineAfter = layoutNodesShelfBaseline(edited.nodes, width, height, edited.links);
    const baselineMs = measureMs(() => layoutNodesShelfBaseline(dataset.nodes, width, height, dataset.links));

    const quotientBefore = layoutNodes(dataset.nodes, width, height, { links: dataset.links });
    const prevCenters = extractCenters(quotientBefore);
    const quotientAfter = layoutNodes(edited.nodes, width, height, { links: edited.links, prevCenters });
    const quotientColdMs = measureMs(() => layoutNodes(dataset.nodes, width, height, { links: dataset.links }));
    const quotientWarmMs = measureMs(() => layoutNodes(edited.nodes, width, height, { links: edited.links, prevCenters }));

    const baseStab = editStability(baselineBefore, baselineAfter, width, height);
    const quotStab = editStability(quotientBefore, quotientAfter, width, height);

    const baselineCross = meanCrossCommunityEdgeLength(baselineBefore, dataset.links);
    const quotientCross = meanCrossCommunityEdgeLength(quotientBefore, dataset.links);
    const crossDeltaPct = baselineCross > 0 ? ((quotientCross - baselineCross) / baselineCross) * 100 : 0;

    let outOfBounds = 0;
    for (const n of quotientBefore) {
      if (n.x - n.radius < 0 || n.x + n.radius > width || n.y - n.radius < 0 || n.y + n.radius > height) {
        outOfBounds++;
      }
    }

    rows.push({
      dataset: dataset.name,
      rawNodes: dataset.rawNodesCount,
      shownNodes: dataset.nodes.length,
      links: dataset.links.length,
      baselineMs,
      quotientColdMs,
      quotientWarmMs,
      speedup: quotientColdMs > 0 ? baselineMs / quotientColdMs : 0,
      baselineJumpPct: baseStab.jumpRatePct,
      quotientJumpPct: quotStab.jumpRatePct,
      baselineDispPct: baseStab.meanDispPct,
      quotientDispPct: quotStab.meanDispPct,
      baselineCrossEdgeLen: baselineCross,
      quotientCrossEdgeLen: quotientCross,
      crossEdgeDeltaPct: crossDeltaPct,
      outOfBounds,
    });
  }

  if (jsonMode) {
    console.log(JSON.stringify(rows, null, 2));
    return;
  }

  if (csvMode) {
    console.log(
      "dataset,raw_nodes,shown_nodes,links,baseline_ms,quotient_cold_ms,quotient_warm_ms,speedup,baseline_jump_pct,quotient_jump_pct,baseline_disp_pct,quotient_disp_pct,baseline_cross_len,quotient_cross_len,cross_delta_pct,out_of_bounds",
    );
    for (const r of rows) {
      console.log(
        [
          r.dataset, r.rawNodes, r.shownNodes, r.links,
          r.baselineMs.toFixed(2), r.quotientColdMs.toFixed(2), r.quotientWarmMs.toFixed(2), r.speedup.toFixed(2),
          r.baselineJumpPct.toFixed(2), r.quotientJumpPct.toFixed(2),
          r.baselineDispPct.toFixed(2), r.quotientDispPct.toFixed(2),
          r.baselineCrossEdgeLen.toFixed(2), r.quotientCrossEdgeLen.toFixed(2),
          r.crossEdgeDeltaPct.toFixed(2), r.outOfBounds,
        ].join(","),
      );
    }
    return;
  }

  console.log(
    "Dataset                   | Shown | Base ms | Quot ms | Warm ms | Jump% (B->Q)   | Disp% (B->Q)   | CrossLen (B->Q)   | OOB",
  );
  console.log(
    "--------------------------+-------+---------+---------+---------+----------------+----------------+-------------------+----",
  );
  for (const r of rows) {
    const name = r.dataset.padEnd(25);
    const shown = String(r.shownNodes).padStart(5);
    const bMs = r.baselineMs.toFixed(1).padStart(7);
    const qMs = r.quotientColdMs.toFixed(1).padStart(7);
    const wMs = r.quotientWarmMs.toFixed(1).padStart(7);
    const jump = `${r.baselineJumpPct.toFixed(1)}->${r.quotientJumpPct.toFixed(2)}%`.padStart(14);
    const disp = `${r.baselineDispPct.toFixed(2)}->${r.quotientDispPct.toFixed(2)}%`.padStart(14);
    const cross = `${r.baselineCrossEdgeLen.toFixed(0)}->${r.quotientCrossEdgeLen.toFixed(0)} (${r.crossEdgeDeltaPct.toFixed(1)}%)`.padStart(17);
    const oob = String(r.outOfBounds).padStart(3);
    console.log(`${name} | ${shown} | ${bMs} | ${qMs} | ${wMs} | ${jump} | ${disp} | ${cross} | ${oob}`);
  }
}

main();
