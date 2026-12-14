import { describe, expect, test } from "bun:test";
import {
  DEFAULT_CODE_GRAPH_THEME,
  GLOBE_LABEL_MIN_DEPTH,
  getCodeGraphColor,
  hitTestCodeGraph,
  paintCodeGraph,
  type CodeGraphGlobeFrame,
  type CodeGraphPaintRequest,
  type CodeGraphTheme,
} from "../src/codeGraphRenderer";
import { buildCodeGraphModel, nodeCommunity, type CodeGraphModel, type LaidOutNode } from "../src/graphPayload";
import { isUndirectedGraphLink } from "../src/graphNavigation";
import { layoutOnSphere, projectOrthographic } from "../src/globeLayout";
import type { GraphVizLink, GraphVizNode } from "../src/types";

interface CircleOp {
  x: number;
  y: number;
  r: number;
  style: string;
  alpha: number;
  lineWidth?: number;
  order: number;
}

interface LineOp {
  ax: number;
  ay: number;
  bx: number;
  by: number;
  style: string;
  alpha: number;
  lineWidth: number;
  order: number;
}

interface LabelOp {
  text: string;
  x: number;
  y: number;
  font: string;
}

interface PathSegment {
  kind: "moveTo" | "lineTo" | "arc";
  x: number;
  y: number;
  r?: number;
}

/**
 * Recording mock CanvasRenderingContext2D that tracks every fill/stroke/label
 * operation and checks that multi-circle paths never omit `moveTo(x + r, y)`.
 */
class RecordingCanvasContext {
  fillStyle = "#000";
  strokeStyle = "#000";
  lineWidth = 1;
  globalAlpha = 1;
  font = "";
  textAlign = "left";
  textBaseline = "alphabetic";

  beginPathCount = 0;
  fillCount = 0;
  strokeCount = 0;
  strayArcConnections = 0;

  filledCircles: CircleOp[] = [];
  strokedCircles: CircleOp[] = [];
  strokedLines: LineOp[] = [];
  labels: LabelOp[] = [];

  private currentPath: PathSegment[] = [];
  private opSeq = 0;

  save(): void {}
  restore(): void {}
  translate(_x: number, _y: number): void {}
  scale(_x: number, _y: number): void {}
  clearRect(_x: number, _y: number, _w: number, _h: number): void {}
  fillRect(_x: number, _y: number, _w: number, _h: number): void {}

  beginPath(): void {
    this.beginPathCount++;
    this.currentPath = [];
  }

  moveTo(x: number, y: number): void {
    this.currentPath.push({ kind: "moveTo", x, y });
  }

  lineTo(x: number, y: number): void {
    this.currentPath.push({ kind: "lineTo", x, y });
  }

  arc(x: number, y: number, r: number, _start: number, _end: number): void {
    if (this.currentPath.length > 0) {
      const prev = this.currentPath[this.currentPath.length - 1];
      const expectedX = x + r;
      if (prev.kind !== "moveTo" || Math.abs(prev.x - expectedX) > 1e-6 || Math.abs(prev.y - y) > 1e-6) {
        this.strayArcConnections++;
      }
    }
    this.currentPath.push({ kind: "arc", x, y, r });
  }

  fill(): void {
    this.fillCount++;
    for (const seg of this.currentPath) {
      if (seg.kind === "arc" && seg.r !== undefined) {
        this.filledCircles.push({
          x: seg.x,
          y: seg.y,
          r: seg.r,
          style: this.fillStyle,
          alpha: this.globalAlpha,
          order: this.opSeq++,
        });
      }
    }
  }

  stroke(): void {
    this.strokeCount++;
    let curX = 0;
    let curY = 0;
    for (const seg of this.currentPath) {
      if (seg.kind === "arc" && seg.r !== undefined) {
        this.strokedCircles.push({
          x: seg.x,
          y: seg.y,
          r: seg.r,
          style: this.strokeStyle,
          alpha: this.globalAlpha,
          lineWidth: this.lineWidth,
          order: this.opSeq++,
        });
      } else if (seg.kind === "moveTo") {
        curX = seg.x;
        curY = seg.y;
      } else if (seg.kind === "lineTo") {
        this.strokedLines.push({
          ax: curX,
          ay: curY,
          bx: seg.x,
          by: seg.y,
          style: this.strokeStyle,
          alpha: this.globalAlpha,
          lineWidth: this.lineWidth,
          order: this.opSeq++,
        });
        curX = seg.x;
        curY = seg.y;
      }
    }
  }

  fillText(text: string, x: number, y: number): void {
    this.labels.push({ text, x, y, font: this.font });
  }

  asCanvas2D(): CanvasRenderingContext2D {
    return this as unknown as CanvasRenderingContext2D;
  }
}

/**
 * Reference snapshot of the unbatched `paintCodeGraph` implementation used for
 * parity assertions against the batched renderer.
 */
function paintCodeGraphReference(ctx: CanvasRenderingContext2D, req: CodeGraphPaintRequest): void {
  const { model, widthCss, heightCss, theme } = req;
  const globe = req.globe ?? null;
  const proj = globe?.projection ?? null;
  const panX = globe ? 0 : req.panX;
  const panY = globe ? 0 : req.panY;
  const scale = globe ? 1 : req.scale;
  const left = -panX / scale;
  const right = (widthCss - panX) / scale;
  const top = -panY / scale;
  const bottom = (heightCss - panY) / scale;
  const outside = (minX: number, minY: number, maxX: number, maxY: number) =>
    maxX < left || minX > right || maxY < top || minY > bottom;
  const nx = (i: number) => (proj ? proj[i].x : model.nodes[i].x);
  const ny = (i: number) => (proj ? proj[i].y : model.nodes[i].y);
  const isFront = (i: number) => !proj || proj[i].front;
  const nr = (i: number) =>
    proj ? model.nodes[i].radius * (proj[i].front ? 0.7 + 0.3 * proj[i].depth : 0.6) : model.nodes[i].radius;

  const flagColor = (node: LaidOutNode, t: CodeGraphTheme): string | null => {
    const flags = node.flags ?? [];
    if (flags.some((f) => f.flag === "dead")) return t.dead;
    if (flags.some((f) => f.flag === "unwired")) return t.unwired;
    if (flags.some((f) => f.flag === "entry") || node.entry) return t.entry;
    if (flags.some((f) => f.flag === "boundary_hub") || node.boundary_hub) return t.boundary ?? t.selection;
    return null;
  };

  ctx.save();
  if (theme.background) {
    ctx.fillStyle = theme.background;
    ctx.fillRect(0, 0, widthCss, heightCss);
  } else {
    ctx.clearRect(0, 0, widthCss, heightCss);
  }
  ctx.translate(panX, panY);
  ctx.scale(scale, scale);

  const focus = req.selectedId || req.hoveredId;
  const neighbors = new Set<string>();
  if (focus && !req.traceIds) {
    neighbors.add(focus);
    for (const link of model.links) {
      if (link.source === focus) neighbors.add(link.target);
      if (link.target === focus) neighbors.add(link.source);
    }
  }
  const emphasized = (node: LaidOutNode) =>
    req.traceIds
      ? req.traceIds.has(node.id)
      : focus
        ? neighbors.has(node.id)
        : (!req.activeCommunity || nodeCommunity(node) === req.activeCommunity) &&
          (!req.matchingIds || req.matchingIds.has(node.id));
  const occupied: Array<{ x: number; y: number; w: number; h: number }> = [];
  const label = (text: string, x: number, y: number, priority = false) => {
    const short = text.length > 32 ? text.slice(0, 29) + "…" : text;
    const w = (short.length * 6.7) / scale + 10 / scale;
    const h = 18 / scale;
    const box = { x: x - w / 2, y, w, h };
    if (!priority && occupied.some((b) => box.x < b.x + b.w && box.x + w > b.x && y < b.y + b.h && y + h > b.y)) return;
    occupied.push(box);
    ctx.fillStyle = theme.background || theme.plate;
    ctx.fillRect(box.x, y, w, h);
    ctx.fillStyle = theme.label;
    ctx.font = `${priority ? "600 " : ""}${11 / scale}px ui-monospace, monospace`;
    ctx.textAlign = "center";
    ctx.textBaseline = "top";
    ctx.fillText(short, x, y + 3 / scale);
  };

  const visibleCommunities = new Map<string, number>();
  if (req.visibleIds) {
    for (const node of model.nodes) {
      if (req.visibleIds.has(node.id)) {
        const name = nodeCommunity(node);
        visibleCommunities.set(name, (visibleCommunities.get(name) ?? 0) + 1);
      }
    }
  }

  if (globe) {
    ctx.globalAlpha = 0.35;
    ctx.beginPath();
    ctx.arc(globe.cx, globe.cy, globe.radius, 0, Math.PI * 2);
    ctx.strokeStyle = theme.field;
    ctx.lineWidth = 1;
    ctx.stroke();
    ctx.globalAlpha = 1;
  } else {
    for (const group of model.communities) {
      if (!group.bounds || group.shown < 2) continue;
      const visibleCount = req.visibleIds ? visibleCommunities.get(group.name) ?? 0 : group.shown;
      if (!visibleCount) continue;
      const { x, y, radius } = group.bounds;
      const pad = 30 / scale;
      if (outside(x - radius - pad, y - radius - pad, x + radius + pad, y + radius + pad)) continue;
      const dim = req.activeCommunity && req.activeCommunity !== group.name ? 0.25 : 1;
      ctx.beginPath();
      ctx.arc(x, y, radius + 12 / scale, 0, Math.PI * 2);
      ctx.fillStyle = theme.field;
      ctx.globalAlpha = dim * 0.035;
      ctx.fill();
      ctx.strokeStyle = theme.field;
      ctx.globalAlpha = dim * 0.14;
      ctx.lineWidth = 1 / scale;
      ctx.stroke();
      ctx.globalAlpha = 1;
      if (radius * scale > 28 && occupied.length < 40 && y - radius >= top && y - radius <= bottom) {
        label(`${group.label} · ${visibleCount}`, x, y - radius - 26 / scale);
      }
    }
  }
  ctx.globalAlpha = 1;

  const paintNode = (i: number) => {
    const node = model.nodes[i];
    if (req.visibleIds && !req.visibleIds.has(node.id)) return;
    const x = nx(i);
    const y = ny(i);
    const r = nr(i);
    const pad = r + 6 / scale;
    if (outside(x - pad, y - pad, x + pad, y + pad)) return;
    const selected = req.selectedId === node.id;
    const hovered = req.hoveredId === node.id;
    const color = getCodeGraphColor(node, req.light, req.colorFor);
    const front = isFront(i);
    const lit = emphasized(node);
    ctx.globalAlpha = front ? (lit ? 1 : 0.16) : lit ? 0.18 : 0.09;
    if (selected || hovered) {
      ctx.beginPath();
      ctx.arc(x, y, r + 5 / scale, 0, Math.PI * 2);
      ctx.fillStyle = color + "30";
      ctx.fill();
    }
    ctx.beginPath();
    ctx.arc(x, y, r, 0, Math.PI * 2);
    ctx.fillStyle = color;
    ctx.fill();
    const flag = flagColor(node, theme);
    if (selected || hovered || flag) {
      ctx.strokeStyle = selected || hovered ? theme.selection : flag || color;
      ctx.lineWidth = (selected || hovered ? 2 : 1.5) / scale;
      ctx.stroke();
    }
  };

  const paintLinks = () => {
    const overviewAlpha = Math.min(0.35, Math.max(0.018, 0.7 / (1 + model.links.length / Math.max(1, model.nodes.length))));
    for (const [linkIndex, link] of model.links.entries()) {
      const a = model.nodes[link.sourceIndex];
      const b = model.nodes[link.targetIndex];
      if (!a || !b) continue;
      if (req.visibleIds && (!req.visibleIds.has(a.id) || !req.visibleIds.has(b.id))) continue;
      const ax = nx(link.sourceIndex);
      const ay = ny(link.sourceIndex);
      const bx = nx(link.targetIndex);
      const by = ny(link.targetIndex);
      const pad = 8 / scale;
      if (outside(Math.min(ax, bx) - pad, Math.min(ay, by) - pad, Math.max(ax, bx) + pad, Math.max(ay, by) + pad)) continue;
      const active = req.traceEdges ? req.traceEdges.has(linkIndex) : focus === a.id || focus === b.id;
      const bothFront = isFront(link.sourceIndex) && isFront(link.targetIndex);
      if (globe && !bothFront && !active) continue;
      const visible = emphasized(a) && emphasized(b);
      ctx.globalAlpha = (active ? 0.9 : visible ? overviewAlpha : 0.025) * (bothFront ? 1 : 0.3);
      ctx.beginPath();
      ctx.moveTo(ax, ay);
      ctx.lineTo(bx, by);
      ctx.strokeStyle = active ? getCodeGraphColor(a, req.light, req.colorFor) : theme.linkMuted;
      ctx.lineWidth = (active ? 1.7 : 0.7) / scale;
      ctx.stroke();
      if (active && !isUndirectedGraphLink(link)) {
        const angle = Math.atan2(by - ay, bx - ax);
        const tipX = bx - Math.cos(angle) * (nr(link.targetIndex) + 2 / scale);
        const tipY = by - Math.sin(angle) * (nr(link.targetIndex) + 2 / scale);
        ctx.beginPath();
        ctx.moveTo(tipX - Math.cos(angle - 0.5) * (6 / scale), tipY - Math.sin(angle - 0.5) * (6 / scale));
        ctx.lineTo(tipX, tipY);
        ctx.lineTo(tipX - Math.cos(angle + 0.5) * (6 / scale), tipY - Math.sin(angle + 0.5) * (6 / scale));
        ctx.stroke();
      }
    }
  };

  if (globe) {
    for (let i = 0; i < model.nodes.length; i++) if (!isFront(i)) paintNode(i);
    paintLinks();
    for (let i = 0; i < model.nodes.length; i++) if (isFront(i)) paintNode(i);
  } else {
    paintLinks();
    for (let i = 0; i < model.nodes.length; i++) paintNode(i);
  }
  ctx.globalAlpha = 1;

  if (globe && proj) {
    const caps = new Map<string, { n: number; front: number; x: number; y: number }>();
    for (let i = 0; i < model.nodes.length; i++) {
      const node = model.nodes[i];
      if (req.visibleIds && !req.visibleIds.has(node.id)) continue;
      const key = nodeCommunity(node);
      const cap = caps.get(key) ?? { n: 0, front: 0, x: 0, y: 0 };
      cap.n++;
      if (proj[i].depth > GLOBE_LABEL_MIN_DEPTH) {
        cap.front++;
        cap.x += proj[i].x;
        cap.y += proj[i].y;
      }
      caps.set(key, cap);
    }
    const ordered = model.communities
      .filter((g) => caps.has(g.name))
      .sort((a, b) => (caps.get(b.name)?.n ?? 0) - (caps.get(a.name)?.n ?? 0));
    for (const group of ordered.slice(0, 24)) {
      const cap = caps.get(group.name);
      if (!cap || cap.front === 0 || cap.front * 2 < cap.n) continue;
      if (req.activeCommunity && req.activeCommunity !== group.name) continue;
      label(`${group.label} · ${cap.n}`, cap.x / cap.front, cap.y / cap.front - 9);
    }
  }

  const candidates: LaidOutNode[] = [];
  const index = new Map<string, number>();
  for (let i = 0; i < model.nodes.length; i++) {
    const n = model.nodes[i];
    if (req.visibleIds && !req.visibleIds.has(n.id)) continue;
    if (proj && proj[i].depth <= GLOBE_LABEL_MIN_DEPTH) continue;
    const x = nx(i) * scale + panX;
    const y = ny(i) * scale + panY;
    if (
      x >= 0 &&
      x <= widthCss &&
      y >= 0 &&
      y <= heightCss &&
      (n.id === focus ||
        n.id === req.hoveredId ||
        (req.showLabels !== false && emphasized(n) && (Boolean(focus) || model.nodes.length <= 40 || scale >= 1.8 || n.radius >= 6)))
    ) {
      candidates.push(n);
      index.set(n.id, i);
    }
  }
  candidates.sort((a, b) => Number(b.id === focus) - Number(a.id === focus) || b.radius - a.radius);
  for (const node of candidates.slice(0, 80)) {
    const i = index.get(node.id) ?? 0;
    label(node.label || node.name || node.id, nx(i), ny(i) + nr(i) + 5 / scale, node.id === focus || node.id === req.selectedId);
  }
  ctx.restore();
}

function roundKey(n: number): string {
  return n.toFixed(3);
}

function circleSignature(c: CircleOp): string {
  return `${roundKey(c.x)},${roundKey(c.y)},${roundKey(c.r)},${c.style},${roundKey(c.alpha)},${c.lineWidth !== undefined ? roundKey(c.lineWidth) : ""}`;
}

function lineSignature(l: LineOp): string {
  return `${roundKey(l.ax)},${roundKey(l.ay)}->${roundKey(l.bx)},${roundKey(l.by)},${l.style},${roundKey(l.alpha)},${roundKey(l.lineWidth)}`;
}

function buildSampleModel(): CodeGraphModel {
  const nodes: GraphVizNode[] = [
    { id: "a", name: "alpha", path: "src/core/alpha.ts", community: "src/core", language: "typescript", x: 100, y: 120, degree: 5, flags: [{ flag: "entry" }] },
    { id: "b", name: "beta", path: "src/core/beta.rs", community: "src/core", language: "rust", x: 260, y: 140, degree: 3, flags: [{ flag: "dead" }, { flag: "entry" }] },
    { id: "c", name: "gamma", path: "src/core/gamma.ts", community: "src/core", language: "typescript", x: 200, y: 260, degree: 2, flags: [{ flag: "unwired" }] },
    { id: "d", name: "delta", path: "src/net/delta.go", community: "src/net", language: "go", x: 500, y: 180, degree: 4, boundary_hub: true },
    { id: "e", name: "epsilon", path: "src/net/epsilon.go", community: "src/net", language: "go", x: 640, y: 240, degree: 2 },
    { id: "f", name: "zeta", path: "src/net/zeta.py", community: "src/net", language: "python", x: 1400, y: 900, degree: 1 },
    { id: "g", name: "eta", path: "src/ui/eta.ts", community: "src/ui", language: "typescript", x: 350, y: 420, degree: 2 },
    { id: "h", name: "theta", path: "src/ui/theta.ts", community: "src/ui", language: "typescript", x: 480, y: 460, degree: 1 },
  ];
  const links: GraphVizLink[] = [
    { source: "a", target: "b", kind: "calls" },
    { source: "b", target: "c", kind: "calls" },
    { source: "c", target: "d", kind: "imports" },
    { source: "d", target: "e", kind: "co_changed" }, // undirected
    { source: "e", target: "f", kind: "calls" }, // crosses viewport boundary
    { source: "a", target: "g", kind: "calls" },
    { source: "g", target: "h", kind: "calls" },
  ];
  return buildCodeGraphModel({ nodes, links });
}

function makeGlobeFrame(model: CodeGraphModel, yaw = 0.4, pitch = 0.2): CodeGraphGlobeFrame {
  const sphere = layoutOnSphere(model);
  const projection = projectOrthographic(sphere, { yaw, pitch, zoom: 1, cx: 400, cy: 300, radius: 240 });
  return { projection, cx: 400, cy: 300, radius: 240 };
}

function assertParity(req: CodeGraphPaintRequest): { actual: RecordingCanvasContext; expected: RecordingCanvasContext } {
  const actual = new RecordingCanvasContext();
  const expected = new RecordingCanvasContext();
  paintCodeGraph(actual.asCanvas2D(), req);
  paintCodeGraphReference(expected.asCanvas2D(), req);

  expect(actual.strayArcConnections).toBe(0);
  expect(actual.filledCircles.map(circleSignature).sort()).toEqual(expected.filledCircles.map(circleSignature).sort());
  expect(actual.strokedCircles.map(circleSignature).sort()).toEqual(expected.strokedCircles.map(circleSignature).sort());
  expect(actual.strokedLines.map(lineSignature).sort()).toEqual(expected.strokedLines.map(lineSignature).sort());
  expect(actual.labels).toEqual(expected.labels);
  return { actual, expected };
}

describe("paintCodeGraph parity with reference implementation", () => {
  const baseReq = (model: CodeGraphModel, overrides: Partial<CodeGraphPaintRequest> = {}): CodeGraphPaintRequest => ({
    model,
    widthCss: 800,
    heightCss: 600,
    panX: 0,
    panY: 0,
    scale: 1,
    selectedId: null,
    hoveredId: null,
    theme: DEFAULT_CODE_GRAPH_THEME,
    showLabels: true,
    ...overrides,
  });

  test("flat overview matches reference circles, flag rings, links, and labels", () => {
    const model = buildSampleModel();
    assertParity(baseReq(model));
  });

  test("viewport bounds culling matches reference for panned/zoomed viewports", () => {
    const model = buildSampleModel();
    assertParity(baseReq(model, { widthCss: 400, heightCss: 300, panX: -120, panY: -80, scale: 1.5 }));
  });

  test("visibleIds, matchingIds, and activeCommunity filtering match reference", () => {
    const model = buildSampleModel();
    assertParity(baseReq(model, { visibleIds: new Set(["a", "b", "c", "d", "g"]) }));
    assertParity(baseReq(model, { matchingIds: new Set(["a", "d"]) }));
    assertParity(baseReq(model, { activeCommunity: "src/core" }));
  });

  test("selectedId, hoveredId, traceIds, and traceEdges match reference including arrowheads", () => {
    const model = buildSampleModel();
    const { actual } = assertParity(baseReq(model, { selectedId: "a", hoveredId: "d" }));
    // Focused nodes (halo + selection ring) must be drawn after non-focused node fills.
    const selectionStrokes = actual.strokedCircles.filter((c) => c.style === DEFAULT_CODE_GRAPH_THEME.selection && c.lineWidth === 2);
    expect(selectionStrokes.length).toBe(2);

    // Trace sets with both directed and undirected edges (link 3 is co_changed = undirected).
    assertParity(
      baseReq(model, {
        selectedId: "a",
        traceIds: new Set(["a", "b", "c", "d", "e"]),
        traceEdges: new Set([0, 1, 2, 3]),
      }),
    );
  });

  test("globe mode preserves hemisphere ordering, limb outline, GLOBE_BACK_ALPHA, and label suppression", () => {
    const model = buildSampleModel();
    const globe = makeGlobeFrame(model, 0.6, 0.25);
    assertParity(baseReq(model, { globe }));
    assertParity(
      baseReq(model, {
        globe,
        selectedId: "a",
        traceIds: new Set(["a", "b", "c", "d", "e", "f"]),
        traceEdges: new Set([0, 1, 2, 3, 4]),
      }),
    );
  });
});

describe("batching efficiency and deterministic LOD culling", () => {
  test("batches hundreds of nodes and edges into O(K) Canvas2D draw calls with zero stray arc lines", () => {
    const langs = ["typescript", "rust", "go", "python"];
    const nodes: GraphVizNode[] = [];
    const links: GraphVizLink[] = [];
    for (let i = 0; i < 400; i++) {
      const col = i % 20;
      const row = Math.floor(i / 20);
      nodes.push({
        id: `n${i}`,
        name: `sym_${i}`,
        path: `src/pkg${i % 8}/file_${i}.${langs[i % langs.length]}`,
        community: `src/pkg${i % 8}`,
        language: langs[i % langs.length],
        x: 40 + col * 38,
        y: 40 + row * 28,
        degree: 4,
        flags: i % 10 === 0 ? [{ flag: "dead" }] : i % 10 === 1 ? [{ flag: "entry" }] : undefined,
      });
    }
    for (let i = 0; i < 1200; i++) {
      links.push({ source: `n${i % 400}`, target: `n${(i * 7 + 13) % 400}`, kind: "calls" });
    }
    const model = buildCodeGraphModel({ nodes, links });
    const ctx = new RecordingCanvasContext();
    paintCodeGraph(ctx.asCanvas2D(), {
      model,
      widthCss: 1280,
      heightCss: 800,
      panX: 0,
      panY: 0,
      scale: 1,
      selectedId: null,
      hoveredId: null,
      theme: DEFAULT_CODE_GRAPH_THEME,
      showLabels: false,
    });

    expect(ctx.strayArcConnections).toBe(0);
    // 400 nodes + 1200 links would take ~1680+ fills/strokes unbatched.
    // Batched: ~8 community fills/strokes + 4 language node fills + 2 flag strokes + 1-2 link strokes < 40!
    expect(ctx.fillCount + ctx.strokeCount).toBeLessThan(40);
    expect(ctx.filledCircles.length).toBeGreaterThanOrEqual(400);
  });

  test("skips sub-pixel quiet edges (< 1.5 px) while preserving active/traced sub-pixel edges", () => {
    const model = buildCodeGraphModel({
      nodes: [
        { id: "a", name: "a", path: "a.ts", language: "typescript", x: 100, y: 100 },
        { id: "b", name: "b", path: "b.ts", language: "typescript", x: 101, y: 100 }, // 1 px away
        { id: "c", name: "c", path: "c.ts", language: "typescript", x: 200, y: 100 }, // 100 px away
      ],
      links: [
        { source: "a", target: "b", kind: "calls" },
        { source: "a", target: "c", kind: "calls" },
      ],
    });
    // Force exact coordinates to guarantee 1.0 px separation.
    model.nodes[0].x = 100;
    model.nodes[0].y = 100;
    model.nodes[1].x = 101;
    model.nodes[1].y = 100;
    model.nodes[2].x = 200;
    model.nodes[2].y = 100;

    // Quiet mode: sub-pixel edge a->b is skipped, only a->c is stroked.
    const quietCtx = new RecordingCanvasContext();
    paintCodeGraph(quietCtx.asCanvas2D(), {
      model,
      widthCss: 400,
      heightCss: 300,
      panX: 0,
      panY: 0,
      scale: 1,
      selectedId: null,
      hoveredId: null,
      theme: DEFAULT_CODE_GRAPH_THEME,
      showLabels: false,
    });
    expect(quietCtx.strokedLines.length).toBe(1);

    // Active mode: selecting "a" preserves BOTH edges (plus 2 arrowhead segments each = 6 line segments).
    const activeCtx = new RecordingCanvasContext();
    paintCodeGraph(activeCtx.asCanvas2D(), {
      model,
      widthCss: 400,
      heightCss: 300,
      panX: 0,
      panY: 0,
      scale: 1,
      selectedId: "a",
      hoveredId: null,
      theme: DEFAULT_CODE_GRAPH_THEME,
      showLabels: false,
    });
    expect(activeCtx.strokedLines.length).toBe(6);
  });

  test("deterministically strides dense quiet overview edges while keeping 100% of active edges", () => {
    const nodeCount = 200;
    const nodes: GraphVizNode[] = [];
    for (let i = 0; i < nodeCount; i++) {
      nodes.push({
        id: `n${i}`,
        name: `n${i}`,
        path: `src/f${i}.ts`,
        language: "typescript",
        x: 50 + (i % 20) * 50,
        y: 50 + Math.floor(i / 20) * 50,
      });
    }
    const links: GraphVizLink[] = [];
    // 18,000 quiet edges (> 12,000 normal budget)
    for (let i = 0; i < 18000; i++) {
      const s = i % nodeCount;
      const t = (i * 13 + 7) % nodeCount;
      if (s !== t) links.push({ source: `n${s}`, target: `n${t}`, kind: "calls" });
    }
    const model = buildCodeGraphModel({ nodes, links });
    const traceEdges = new Set<number>([1, 3, 5, 7, 9]); // odd indices that stride=2 would drop if quiet

    const run1 = new RecordingCanvasContext();
    const run2 = new RecordingCanvasContext();
    const req: CodeGraphPaintRequest = {
      model,
      widthCss: 1280,
      heightCss: 800,
      panX: 0,
      panY: 0,
      scale: 1,
      selectedId: "n0",
      hoveredId: null,
      traceIds: new Set(["n0", "n1", "n2"]),
      traceEdges,
      theme: DEFAULT_CODE_GRAPH_THEME,
      showLabels: false,
    };
    paintCodeGraph(run1.asCanvas2D(), req);
    paintCodeGraph(run2.asCanvas2D(), req);

    // Deterministic across frames.
    expect(run1.strokedLines.length).toBe(run2.strokedLines.length);
    // Striding reduced quiet edges below total link count.
    const quietLines = run1.strokedLines.filter((l) => l.style === DEFAULT_CODE_GRAPH_THEME.linkMuted);
    expect(quietLines.length).toBeGreaterThan(0);
    expect(quietLines.length).toBeLessThan(model.links.length);
    // All 5 traced edges are preserved (each directed edge emits 1 shaft + 2 arrowhead segments = 3).
    const activeLines = run1.strokedLines.filter((l) => l.style !== DEFAULT_CODE_GRAPH_THEME.linkMuted);
    expect(activeLines.length).toBe(traceEdges.size * 3);
  });
});

describe("hitTestCodeGraph contract", () => {
  test("picks nodes and links identically in flat and globe modes", () => {
    const model = buildSampleModel();
    const n0 = model.nodes[0];
    const hitNode = hitTestCodeGraph(model, n0.x, n0.y, 0, 0, 1);
    expect(hitNode?.kind).toBe("node");
    expect(hitNode?.id).toBe(n0.id);

    // Hidden node via visibleIds cannot be picked.
    const hidden = hitTestCodeGraph(model, n0.x, n0.y, 0, 0, 1, new Set(["b", "c"]));
    expect(hidden?.id).not.toBe(n0.id);

    // Link midpoint pick.
    const link0 = model.links[0];
    const a = model.nodes[link0.sourceIndex];
    const b = model.nodes[link0.targetIndex];
    const hitLink = hitTestCodeGraph(model, (a.x + b.x) / 2, (a.y + b.y) / 2, 0, 0, 1);
    expect(hitLink?.kind).toBe("link");
    expect(hitLink?.id).toBe(`${link0.source}→${link0.target}`);

    // Globe mode ignores back-hemisphere nodes.
    const globe = makeGlobeFrame(model, 0.5, 0.2);
    const backIndex = globe.projection.findIndex((p) => !p.front);
    if (backIndex >= 0) {
      const bp = globe.projection[backIndex];
      const backHit = hitTestCodeGraph(model, bp.x, bp.y, 0, 0, 1, null, globe);
      expect(backHit?.id).not.toBe(model.nodes[backIndex].id);
    }
  });
});
