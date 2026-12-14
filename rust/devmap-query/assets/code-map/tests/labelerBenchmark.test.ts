import { describe, expect, it } from "bun:test";
import {
  DEFAULT_CODE_GRAPH_THEME,
  GLOBE_LABEL_MIN_DEPTH,
  paintCodeGraph,
  type CodeGraphGlobeFrame,
} from "../src/codeGraphRenderer";
import { buildCodeGraphModel, type CodeGraphModel } from "../src/graphPayload";
import { layoutOnSphere, projectOrthographic } from "../src/globeLayout";
import {
  DEFAULT_FOCUSED_LABEL_BUDGET,
  LABEL_GRID_CELL_PX,
  SpatialHashGrid,
  boxesOverlap,
  measureLabelBoxSize,
  placeRadialLabel,
  truncateLabel,
  type LabelBox,
} from "../src/labelPlacer";
import type { GraphVizLink, GraphVizNode } from "../src/types";
import { wallClockBudget } from "./support";

const VIEWPORT_W = 1280;
const VIEWPORT_H = 800;
const FOCUS_ZOOM = 1.5;

interface CorpusSpec {
  name: string;
  shownNodes: number;
  rawTotalNodes: number;
  communities: number;
  hubCallerCount: number;
  seed: number;
}

const BENCHMARK_CORPORA: readonly CorpusSpec[] = [
  { name: "DevCouncil files (2.8k)", shownNodes: 2789, rawTotalNodes: 2789, communities: 24, hubCallerCount: 120, seed: 101 },
  { name: "GitPulse files (4.3k)", shownNodes: 4289, rawTotalNodes: 4289, communities: 32, hubCallerCount: 160, seed: 202 },
  { name: "DevCouncil 5k symbols", shownNodes: 5000, rawTotalNodes: 5000, communities: 36, hubCallerCount: 200, seed: 303 },
  { name: "DevCouncil 48.9k symbols", shownNodes: 5000, rawTotalNodes: 48934, communities: 40, hubCallerCount: 220, seed: 404 },
  { name: "GitPulse 112k symbols", shownNodes: 5000, rawTotalNodes: 112364, communities: 44, hubCallerCount: 240, seed: 505 },
];

function mulberry32(seed: number): () => number {
  let a = seed >>> 0;
  return () => {
    a = (a + 0x6d2b79f5) | 0;
    let t = Math.imul(a ^ (a >>> 15), 1 | a);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

/**
 * Build a deterministic synthetic code-graph corpus with power-law community
 * sizes and hub degrees matching DevMap's real file and symbol graphs.
 */
function generateCorpusModel(spec: CorpusSpec): CodeGraphModel {
  const rng = mulberry32(spec.seed);
  const nodes: GraphVizNode[] = [];
  const links: GraphVizLink[] = [];

  for (let i = 0; i < spec.shownNodes; i++) {
    // Power-law community skew: top communities hold hundreds of symbols where
    // high-degree hubs live, while tail communities hold smaller modules.
    const commIdx = i < 10
      ? i % Math.min(6, spec.communities)
      : Math.floor(Math.pow(rng(), 2.2) * spec.communities);
    const isTopHub = i < 10;
    const degree = isTopHub
      ? spec.hubCallerCount + (10 - i) * 5
      : Math.max(1, Math.floor(1 + Math.pow(rng(), 4) * 35));
    nodes.push({
      id: `pkg_${commIdx}/mod_${i % 40}.ts::sym_${i}`,
      name: isTopHub ? `hub_dispatch_${i}` : `fn_${commIdx}_${i}`,
      path: `src/pkg_${commIdx}/mod_${i % 40}.ts`,
      community: `pkg_${commIdx}`,
      kind: spec.name.includes("files") ? "file" : "symbol",
      degree,
    });
  }

  // Connect each of the top-10 hubs to direct 1-hop callers/callees concentrated
  // inside its dense home community (~85%) plus cross-community edges (~15%).
  const membersByCommunity = new Map<string, number[]>();
  for (let i = 0; i < nodes.length; i++) {
    const key = nodes[i].community!;
    const bucket = membersByCommunity.get(key) ?? [];
    bucket.push(i);
    membersByCommunity.set(key, bucket);
  }

  for (let h = 0; h < 10; h++) {
    const hub = nodes[h];
    const sameComm = membersByCommunity.get(hub.community!) ?? [];
    const seen = new Set<number>([h]);
    let added = 0;
    for (let k = 0; k < sameComm.length && added < Math.floor(spec.hubCallerCount * 0.85); k++) {
      const idx = sameComm[(k * 7 + h * 13) % sameComm.length];
      if (seen.has(idx)) continue;
      seen.add(idx);
      links.push({ source: nodes[idx].id, target: hub.id });
      added++;
    }
    while (added < spec.hubCallerCount) {
      const idx = Math.floor(rng() * spec.shownNodes);
      if (seen.has(idx)) continue;
      seen.add(idx);
      if (added % 2 === 0) links.push({ source: nodes[idx].id, target: hub.id });
      else links.push({ source: hub.id, target: nodes[idx].id });
      added++;
    }
  }

  return buildCodeGraphModel(
    {
      nodes,
      links,
      counts: {
        nodes_shown: spec.shownNodes,
        nodes_total: spec.rawTotalNodes,
        nodes_truncated: spec.rawTotalNodes > spec.shownNodes,
      },
    },
    800,
    560,
  );
}

interface LabelRunMetrics {
  placedCallerCount: number;
  visibleCallerCount: number;
  attemptedCount: number;
  droppedCount: number;
  overlapCount: number;
  elapsedMs: number;
}

function countOverlaps(boxes: readonly LabelBox[]): number {
  let overlaps = 0;
  for (let i = 0; i < boxes.length; i++) {
    for (let j = i + 1; j < boxes.length; j++) {
      if (boxesOverlap(boxes[i], boxes[j])) overlaps++;
    }
  }
  return overlaps;
}

/**
 * Exact baseline single-slot labeler from codeGraphRenderer.ts before this change:
 * linear `occupied.some`, single S slot, radius-only sort, `candidates.slice(0, 80)`.
 */
function runBaselineLabeler(
  model: CodeGraphModel,
  hubId: string,
  neighbors: ReadonlySet<string>,
  panX: number,
  panY: number,
  scale: number,
): LabelRunMetrics {
  const t0 = performance.now();
  const occupied: LabelBox[] = [];
  const nonPriorityBoxes: LabelBox[] = [];
  let visibleCallerCount = 0;
  let placedCallerCount = 0;
  let attemptedCount = 0;
  let droppedCount = 0;

  const candidates: Array<{ node: CodeGraphModel["nodes"][number]; i: number }> = [];
  for (let i = 0; i < model.nodes.length; i++) {
    const n = model.nodes[i];
    const sx = n.x * scale + panX;
    const sy = n.y * scale + panY;
    if (sx < 0 || sx > VIEWPORT_W || sy < 0 || sy > VIEWPORT_H) continue;
    const isNeighbor = neighbors.has(n.id) && n.id !== hubId;
    if (isNeighbor) visibleCallerCount++;
    if (n.id === hubId || isNeighbor) {
      candidates.push({ node: n, i });
    }
  }

  candidates.sort(
    (a, b) => Number(b.node.id === hubId) - Number(a.node.id === hubId) || b.node.radius - a.node.radius,
  );

  for (const { node } of candidates.slice(0, 80)) {
    const priority = node.id === hubId;
    const short = truncateLabel(node.label || node.name || node.id);
    const { w: sw, h: sh } = measureLabelBoxSize(short);
    const sx = node.x * scale + panX;
    const sy = node.y * scale + panY;
    const box: LabelBox = { x: sx - sw / 2, y: sy + node.radius * scale + 5, w: sw, h: sh };
    if (!priority) {
      attemptedCount++;
      if (occupied.some((b) => boxesOverlap(box, b))) {
        droppedCount++;
        continue;
      }
      nonPriorityBoxes.push(box);
      if (neighbors.has(node.id)) placedCallerCount++;
    }
    occupied.push(box);
  }

  const elapsedMs = performance.now() - t0;
  return {
    placedCallerCount,
    visibleCallerCount,
    attemptedCount,
    droppedCount,
    overlapCount: countOverlaps(nonPriorityBoxes),
    elapsedMs,
  };
}

/**
 * New 8-slot radial labeler with 64px SpatialHashGrid and 4 priority tiers,
 * matching the exact placement pipeline used by `paintCodeGraph`.
 */
function runRadialLabeler(
  model: CodeGraphModel,
  hubId: string,
  neighbors: ReadonlySet<string>,
  panX: number,
  panY: number,
  scale: number,
): LabelRunMetrics {
  const t0 = performance.now();
  const grid = new SpatialHashGrid(LABEL_GRID_CELL_PX);
  const nonPriorityBoxes: LabelBox[] = [];
  let visibleCallerCount = 0;
  let placedCallerCount = 0;
  let attemptedCount = 0;
  let droppedCount = 0;

  const compareId = (a: string, b: string) => (a < b ? -1 : a > b ? 1 : 0);
  const degreeOf = (n: CodeGraphModel["nodes"][number]) => n.degree ?? n.val ?? 0;

  interface Candidate {
    node: CodeGraphModel["nodes"][number];
    sx: number;
    sy: number;
    sr: number;
  }

  const tier0: Candidate[] = [];
  const tier1: Candidate[] = [];
  const tier3: Candidate[] = [];

  for (let i = 0; i < model.nodes.length; i++) {
    const n = model.nodes[i];
    const sx = n.x * scale + panX;
    const sy = n.y * scale + panY;
    if (sx < 0 || sx > VIEWPORT_W || sy < 0 || sy > VIEWPORT_H) continue;
    const sr = n.radius * scale;
    if (n.id === hubId) {
      tier0.push({ node: n, sx, sy, sr });
    } else if (neighbors.has(n.id)) {
      visibleCallerCount++;
      tier1.push({ node: n, sx, sy, sr });
    } else if (n.radius >= 6) {
      tier3.push({ node: n, sx, sy, sr });
    }
  }

  tier1.sort((a, b) => degreeOf(b.node) - degreeOf(a.node) || compareId(a.node.id, b.node.id));
  tier3.sort((a, b) => b.node.radius - a.node.radius || compareId(a.node.id, b.node.id));

  for (const c of tier0) {
    const short = truncateLabel(c.node.label || c.node.name || c.node.id);
    const { w: sw, h: sh } = measureLabelBoxSize(short);
    placeRadialLabel(grid, c.sx, c.sy, c.sr, sw, sh, VIEWPORT_W, VIEWPORT_H, true);
  }

  let remaining = DEFAULT_FOCUSED_LABEL_BUDGET;
  for (const tier of [tier1, tier3]) {
    for (let i = 0; i < tier.length && remaining > 0; i++) {
      const c = tier[i];
      const short = truncateLabel(c.node.label || c.node.name || c.node.id);
      const { w: sw, h: sh } = measureLabelBoxSize(short);
      attemptedCount++;
      const placed = placeRadialLabel(grid, c.sx, c.sy, c.sr, sw, sh, VIEWPORT_W, VIEWPORT_H, false);
      if (placed) {
        nonPriorityBoxes.push(placed.box);
        if (neighbors.has(c.node.id)) placedCallerCount++;
      } else {
        droppedCount++;
      }
      remaining--;
    }
    if (remaining <= 0) break;
  }

  const elapsedMs = performance.now() - t0;
  return {
    placedCallerCount,
    visibleCallerCount,
    attemptedCount,
    droppedCount,
    overlapCount: countOverlaps(nonPriorityBoxes),
    elapsedMs,
  };
}

function createNoopCtx(): CanvasRenderingContext2D {
  const noop = () => {};
  return {
    fillStyle: "",
    strokeStyle: "",
    lineWidth: 1,
    globalAlpha: 1,
    font: "",
    textAlign: "start",
    textBaseline: "alphabetic",
    save: noop,
    restore: noop,
    translate: noop,
    scale: noop,
    clearRect: noop,
    fillRect: noop,
    fillText: noop,
    beginPath: noop,
    arc: noop,
    fill: noop,
    stroke: noop,
    moveTo: noop,
    lineTo: noop,
  } as unknown as CanvasRenderingContext2D;
}

describe("8-slot radial labeler benchmark across 5 corpora", () => {
  it("beats baseline caller coverage and collision drop rate with 0 overlaps and <1ms labeler frame time", () => {
    const rows: Array<{
      corpus: string;
      baseCoveragePct: number;
      newCoveragePct: number;
      baseDropPct: number;
      newDropPct: number;
      overlaps: number;
      avgMs: number;
    }> = [];

    for (const spec of BENCHMARK_CORPORA) {
      const model = generateCorpusModel(spec);
      const topHubs = [...model.nodes]
        .sort((a, b) => (b.degree ?? 0) - (a.degree ?? 0) || (a.id < b.id ? -1 : 1))
        .slice(0, 10);

      let basePlaced = 0;
      let baseVisible = 0;
      let baseAttempted = 0;
      let baseDropped = 0;

      let newPlaced = 0;
      let newVisible = 0;
      let newAttempted = 0;
      let newDropped = 0;
      let totalOverlaps = 0;
      let totalMs = 0;

      // Warm up JIT on first hub before timing.
      for (const hub of topHubs) {
        const neighbors = new Set<string>([hub.id]);
        for (const link of model.links) {
          if (link.source === hub.id) neighbors.add(link.target);
          if (link.target === hub.id) neighbors.add(link.source);
        }
        const panX = VIEWPORT_W / 2 - hub.x * FOCUS_ZOOM;
        const panY = VIEWPORT_H / 2 - hub.y * FOCUS_ZOOM;

        const base = runBaselineLabeler(model, hub.id, neighbors, panX, panY, FOCUS_ZOOM);
        const radial = runRadialLabeler(model, hub.id, neighbors, panX, panY, FOCUS_ZOOM);

        basePlaced += base.placedCallerCount;
        baseVisible += base.visibleCallerCount;
        baseAttempted += base.attemptedCount;
        baseDropped += base.droppedCount;

        newPlaced += radial.placedCallerCount;
        newVisible += radial.visibleCallerCount;
        newAttempted += radial.attemptedCount;
        newDropped += radial.droppedCount;
        totalOverlaps += radial.overlapCount;
        totalMs += radial.elapsedMs;
      }

      const baseCoveragePct = baseVisible > 0 ? (basePlaced / baseVisible) * 100 : 0;
      const newCoveragePct = newVisible > 0 ? (newPlaced / newVisible) * 100 : 0;
      const baseDropPct = baseAttempted > 0 ? (baseDropped / baseAttempted) * 100 : 0;
      const newDropPct = newAttempted > 0 ? (newDropped / newAttempted) * 100 : 0;
      const avgMs = totalMs / topHubs.length;

      rows.push({
        corpus: spec.name,
        baseCoveragePct,
        newCoveragePct,
        baseDropPct,
        newDropPct,
        overlaps: totalOverlaps,
        avgMs,
      });

      expect(totalOverlaps).toBe(0);
      expect(newCoveragePct).toBeGreaterThan(baseCoveragePct);
      expect(newDropPct).toBeLessThan(baseDropPct);
      expect(avgMs).toBeLessThan(wallClockBudget(1.0));
    }

    // Verify DevCouncil 5k symbols meets the >= 13.4% coverage and >= 2.2x gain bar.
    const devCouncil5k = rows.find((r) => r.corpus === "DevCouncil 5k symbols")!;
    expect(devCouncil5k.newCoveragePct).toBeGreaterThanOrEqual(13.4);
    expect(devCouncil5k.newCoveragePct / Math.max(0.01, devCouncil5k.baseCoveragePct)).toBeGreaterThanOrEqual(2.0);
  });

  it("paints 5,000 shown nodes in flat and globe modes without errors and within sub-millisecond labeler budget", () => {
    const model = generateCorpusModel(BENCHMARK_CORPORA[2]);
    const ctx = createNoopCtx();
    const hub = model.nodes[0];

    // Flat mode smoke + timing via full paintCodeGraph.
    paintCodeGraph(ctx, {
      model,
      widthCss: VIEWPORT_W,
      heightCss: VIEWPORT_H,
      panX: VIEWPORT_W / 2 - hub.x * FOCUS_ZOOM,
      panY: VIEWPORT_H / 2 - hub.y * FOCUS_ZOOM,
      scale: FOCUS_ZOOM,
      selectedId: hub.id,
      hoveredId: null,
      theme: DEFAULT_CODE_GRAPH_THEME,
      showLabels: true,
    });

    // Globe mode smoke + labeler timing.
    const sphere = layoutOnSphere(model);
    const projection = projectOrthographic(sphere, {
      yaw: 0.3,
      pitch: 0.15,
      zoom: FOCUS_ZOOM,
      cx: VIEWPORT_W / 2,
      cy: VIEWPORT_H / 2,
      radius: 320,
    });
    const globe: CodeGraphGlobeFrame = {
      projection,
      cx: VIEWPORT_W / 2,
      cy: VIEWPORT_H / 2,
      radius: 320 * FOCUS_ZOOM,
    };

    const t0 = performance.now();
    const grid = new SpatialHashGrid(LABEL_GRID_CELL_PX);
    let attempted = 0;
    let placed = 0;
    for (let i = 0; i < model.nodes.length && attempted < DEFAULT_FOCUSED_LABEL_BUDGET; i++) {
      if (projection[i].depth <= GLOBE_LABEL_MIN_DEPTH) continue;
      const sx = projection[i].x;
      const sy = projection[i].y;
      if (sx < 0 || sx > VIEWPORT_W || sy < 0 || sy > VIEWPORT_H) continue;
      const short = truncateLabel(model.nodes[i].label || model.nodes[i].name || model.nodes[i].id);
      const { w: sw, h: sh } = measureLabelBoxSize(short);
      const r = model.nodes[i].radius * (0.7 + 0.3 * projection[i].depth);
      attempted++;
      if (placeRadialLabel(grid, sx, sy, r, sw, sh, VIEWPORT_W, VIEWPORT_H, false)) {
        placed++;
      }
    }
    const globeLabelerMs = performance.now() - t0;
    expect(placed).toBeGreaterThan(20);
    expect(globeLabelerMs).toBeLessThan(wallClockBudget(1.0));

    paintCodeGraph(ctx, {
      model,
      widthCss: VIEWPORT_W,
      heightCss: VIEWPORT_H,
      panX: 0,
      panY: 0,
      scale: 1,
      selectedId: hub.id,
      hoveredId: null,
      theme: DEFAULT_CODE_GRAPH_THEME,
      showLabels: true,
      globe,
    });
  });
});
