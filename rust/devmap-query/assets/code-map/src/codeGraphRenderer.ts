/**
 * Code-graph canvas renderer: a free 2D plane, or an opt-in globe.
 *
 * Pure drawing onto a CanvasRenderingContext2D the host hands in: the host owns
 * the canvas, the frame scheduler, the theme and the language palette.
 * Hit-test kinds are symbol/file oriented: `node` | `link`.
 */

import { nodeCommunity, nodeLanguageKey } from "./graphPayload";
import { isUndirectedGraphLink } from "./graphNavigation";
import type { CodeGraphModel, LaidOutNode } from "./graphPayload";
import type { ProjectedPoint } from "./globeLayout";
import type { GraphVizNode } from "./types";
import { defaultLanguageColor, type LanguageColorFor, type LanguageKey } from "./languages";

export type CodeGraphHitKind = "node" | "link";

export interface CodeGraphHit {
  kind: CodeGraphHitKind;
  /** Node id, or `source→target` for a link. */
  id: string;
  node?: LaidOutNode;
  linkIndex?: number;
}

/**
 * Every colour the renderer draws with. The host resolves its own tokens into
 * this object (a page reads its CSS custom properties); the defaults below are neutral and
 * exist only so a host that supplies nothing still draws something legible.
 */
export interface CodeGraphTheme {
  background: string | null;
  link: string;
  linkMuted: string;
  label: string;
  selection: string;
  hover: string;
  /** Opaque plate behind a label. Falls back to `background`, then this. */
  plate: string;
  /** Community field and globe limb ink; drawn at low alpha. */
  field: string;
  dead: string;
  unwired: string;
  entry: string;
  boundary?: string;
}

export const DEFAULT_CODE_GRAPH_THEME: CodeGraphTheme = {
  background: null,
  link: "rgba(120, 140, 170, 0.45)",
  linkMuted: "rgba(120, 140, 170, 0.22)",
  label: "rgba(180, 190, 210, 0.92)",
  selection: "#3d8bfd",
  hover: "#f0ad4e",
  plate: "#171e2b",
  field: "#94a3b8",
  dead: "#e35d6a",
  unwired: "#f0ad4e",
  entry: "#34d399",
  boundary: "#a78bfa",
};

/**
 * A globe frame: the host projects the unit-sphere layout for the current
 * rotation and hands the result in screen (CSS pixel) space. Pan and scale do
 * not apply; zoom is already folded into the projection.
 */
export interface CodeGraphGlobeFrame {
  /** One projected point per `model.nodes` entry, in the same order. */
  projection: readonly ProjectedPoint[];
  cx: number;
  cy: number;
  /** Sphere radius on screen, zoom included. */
  radius: number;
}

/** Nodes within this depth of the limb are foreshortened to a sliver: unlabelled. */
export const GLOBE_LABEL_MIN_DEPTH = 0.3;
const GLOBE_BACK_ALPHA = 0.18;

export interface CodeGraphPaintRequest {
  model: CodeGraphModel;
  widthCss: number;
  heightCss: number;
  /** Pan offset in content space. */
  panX: number;
  panY: number;
  scale: number;
  selectedId: string | null;
  hoveredId: string | null;
  theme: CodeGraphTheme;
  /** When true, draw name labels for nodes above a size threshold. */
  showLabels?: boolean;
  matchingIds?: ReadonlySet<string> | null;
  activeCommunity?: string | null;
  /** Hard filters affect both painting and picking. Trace sets only emphasize. */
  visibleIds?: ReadonlySet<string> | null;
  traceIds?: ReadonlySet<string> | null;
  traceEdges?: ReadonlySet<number> | null;
  light?: boolean;
  /** Colour of a node's language. Defaults to the package palette. */
  colorFor?: LanguageColorFor;
  /** Globe mode: positions come from the projection and pan/scale are ignored. */
  globe?: CodeGraphGlobeFrame | null;
}

/** On-screen radius of a node: depth shrinks it toward the limb. */
function globeRadius(node: LaidOutNode, point: ProjectedPoint): number {
  return node.radius * (point.front ? 0.7 + 0.3 * point.depth : 0.6);
}

function dist2(ax: number, ay: number, bx: number, by: number): number {
  const dx = ax - bx;
  const dy = ay - by;
  return dx * dx + dy * dy;
}

/** Distance from point P to segment AB, in content space. */
function distToSegment(
  px: number,
  py: number,
  ax: number,
  ay: number,
  bx: number,
  by: number,
): number {
  const abx = bx - ax;
  const aby = by - ay;
  const apx = px - ax;
  const apy = py - ay;
  const ab2 = abx * abx + aby * aby;
  if (ab2 < 1e-9) return Math.sqrt(dist2(px, py, ax, ay));
  let t = (apx * abx + apy * aby) / ab2;
  t = Math.max(0, Math.min(1, t));
  return Math.sqrt(dist2(px, py, ax + t * abx, ay + t * aby));
}

/** Minimum CSS-pixel length for quiet overview edges; sub-pixel edges are skipped. */
const MIN_EDGE_SCREEN_LENGTH = 1.5;
const MIN_EDGE_SCREEN_LENGTH_SQ = MIN_EDGE_SCREEN_LENGTH * MIN_EDGE_SCREEN_LENGTH;
/** Maximum quiet overview edges painted per frame before deterministic striding engages. */
const QUIET_EDGE_BUDGET_NORMAL = 12_000;
const QUIET_EDGE_BUDGET_ZOOMED_OUT = 6_000;

/** Bitmask flags stored per node in the reusable scratch array. */
const NF_VISIBLE = 1;
const NF_FRONT = 2;
const NF_EMPHASIZED = 4;

/** Flag ring bucket indices matching `flagColor` precedence: dead > unwired > entry > boundary. */
const FLAG_DEAD = 0;
const FLAG_UNWIRED = 1;
const FLAG_ENTRY = 2;
const FLAG_BOUNDARY = 3;
const FLAG_COUNT = 4;

function flagKind(node: LaidOutNode): number {
  const flags = node.flags;
  let mask = 0;
  if (flags) {
    for (let i = 0; i < flags.length; i++) {
      const f = flags[i].flag;
      if (f === "dead") return FLAG_DEAD;
      if (f === "unwired") mask |= 1 << FLAG_UNWIRED;
      else if (f === "entry") mask |= 1 << FLAG_ENTRY;
      else if (f === "boundary_hub") mask |= 1 << FLAG_BOUNDARY;
    }
  }
  if (mask & (1 << FLAG_UNWIRED)) return FLAG_UNWIRED;
  if ((mask & (1 << FLAG_ENTRY)) || node.entry) return FLAG_ENTRY;
  if ((mask & (1 << FLAG_BOUNDARY)) || node.boundary_hub) return FLAG_BOUNDARY;
  return -1;
}

/**
 * Per-model cache of resolved language keys so pan/zoom frames do not re-run
 * string/path language resolution on every node. Keyed by WeakMap so disposed
 * models are garbage-collected automatically.
 */
const modelLangKeyCache = new WeakMap<CodeGraphModel, LanguageKey[]>();

function getModelLangKeys(model: CodeGraphModel): LanguageKey[] {
  const cached = modelLangKeyCache.get(model);
  if (cached && cached.length === model.nodes.length) return cached;
  const keys: LanguageKey[] = new Array(model.nodes.length);
  for (let i = 0; i < model.nodes.length; i++) {
    keys[i] = nodeLanguageKey(model.nodes[i]);
  }
  modelLangKeyCache.set(model, keys);
  return keys;
}

/**
 * Reusable per-frame scratch buffers so panning/zooming does not allocate
 * bucket objects or typed arrays on every animation frame.
 */
interface RenderScratch {
  nodeCap: number;
  linkCap: number;
  colorCap: number;
  nodeFlags: Uint8Array;
  nodeX: Float64Array;
  nodeY: Float64Array;
  nodeR: Float64Array;
  nodeBucketNext: Int32Array;
  nodeBucketHead: Int32Array; // 4 layers * colorCap
  flagBucketNext: Int32Array;
  flagBucketHead: Int32Array; // 4 layers * FLAG_COUNT
  quietDimLinks: Int32Array;
  quietLitLinks: Int32Array;
  activeLinkNext: Int32Array;
  activeLinkHead: Int32Array; // 2 layers (back, front) * colorCap
  neighbors: Set<string>;
  visibleCommunities: Map<string, number>;
  langToColorId: Map<LanguageKey, number>;
  colorToId: Map<string, number>;
  idToColor: string[];
  occupiedBoxes: Float64Array; // flat [x, y, w, h, ...]
  occupiedCount: number;
  topCandidates: Int32Array;
  caps: Map<string, { n: number; front: number; x: number; y: number }>;
}

function createScratch(): RenderScratch {
  const nodeCap = 1024;
  const linkCap = 2048;
  const colorCap = 32;
  return {
    nodeCap,
    linkCap,
    colorCap,
    nodeFlags: new Uint8Array(nodeCap),
    nodeX: new Float64Array(nodeCap),
    nodeY: new Float64Array(nodeCap),
    nodeR: new Float64Array(nodeCap),
    nodeBucketNext: new Int32Array(nodeCap),
    nodeBucketHead: new Int32Array(4 * colorCap).fill(-1),
    flagBucketNext: new Int32Array(nodeCap),
    flagBucketHead: new Int32Array(4 * FLAG_COUNT).fill(-1),
    quietDimLinks: new Int32Array(linkCap),
    quietLitLinks: new Int32Array(linkCap),
    activeLinkNext: new Int32Array(linkCap),
    activeLinkHead: new Int32Array(2 * colorCap).fill(-1),
    neighbors: new Set<string>(),
    visibleCommunities: new Map<string, number>(),
    langToColorId: new Map<LanguageKey, number>(),
    colorToId: new Map<string, number>(),
    idToColor: [],
    occupiedBoxes: new Float64Array(4 * 256),
    occupiedCount: 0,
    topCandidates: new Int32Array(80),
    caps: new Map(),
  };
}

const scratch: RenderScratch = createScratch();

function ensureNodeCapacity(s: RenderScratch, needed: number): void {
  if (needed <= s.nodeCap) return;
  let cap = s.nodeCap;
  while (cap < needed) cap *= 2;
  s.nodeCap = cap;
  s.nodeFlags = new Uint8Array(cap);
  s.nodeX = new Float64Array(cap);
  s.nodeY = new Float64Array(cap);
  s.nodeR = new Float64Array(cap);
  s.nodeBucketNext = new Int32Array(cap);
  s.flagBucketNext = new Int32Array(cap);
}

function ensureLinkCapacity(s: RenderScratch, needed: number): void {
  if (needed <= s.linkCap) return;
  let cap = s.linkCap;
  while (cap < needed) cap *= 2;
  s.linkCap = cap;
  s.quietDimLinks = new Int32Array(cap);
  s.quietLitLinks = new Int32Array(cap);
  s.activeLinkNext = new Int32Array(cap);
}

function ensureColorCapacity(s: RenderScratch, needed: number): void {
  if (needed <= s.colorCap) return;
  const oldCap = s.colorCap;
  let newCap = oldCap;
  while (newCap < needed) newCap *= 2;
  const nextNodeHead = new Int32Array(4 * newCap).fill(-1);
  for (let layer = 0; layer < 4; layer++) {
    nextNodeHead.set(s.nodeBucketHead.subarray(layer * oldCap, layer * oldCap + oldCap), layer * newCap);
  }
  const nextActiveHead = new Int32Array(2 * newCap).fill(-1);
  for (let layer = 0; layer < 2; layer++) {
    nextActiveHead.set(s.activeLinkHead.subarray(layer * oldCap, layer * oldCap + oldCap), layer * newCap);
  }
  s.colorCap = newCap;
  s.nodeBucketHead = nextNodeHead;
  s.activeLinkHead = nextActiveHead;
}

/** The node's language swatch for the theme; `colorFor` is the host's palette. */
export function getCodeGraphColor(node: GraphVizNode, light = false, colorFor: LanguageColorFor = defaultLanguageColor): string {
  return colorFor(nodeLanguageKey(node), light ? "light" : "dark");
}

export function paintCodeGraph(
  ctx: CanvasRenderingContext2D,
  req: CodeGraphPaintRequest,
): void {
  const { model, widthCss, heightCss, theme } = req;
  const nodes = model.nodes;
  const links = model.links;
  const nodeCount = nodes.length;
  const linkCount = links.length;
  const globe = req.globe ?? null;
  const proj = globe?.projection ?? null;
  // Globe positions are already screen pixels: identity pan/scale.
  const panX = globe ? 0 : req.panX;
  const panY = globe ? 0 : req.panY;
  const scale = globe ? 1 : req.scale;
  const invScale = 1 / scale;
  const left = -panX * invScale;
  const right = (widthCss - panX) * invScale;
  const top = -panY * invScale;
  const bottom = (heightCss - panY) * invScale;

  ensureNodeCapacity(scratch, nodeCount);
  ensureLinkCapacity(scratch, linkCount);

  const nodeFlags = scratch.nodeFlags;
  const nodeX = scratch.nodeX;
  const nodeY = scratch.nodeY;
  const nodeR = scratch.nodeR;
  const nodeBucketNext = scratch.nodeBucketNext;
  const flagBucketNext = scratch.flagBucketNext;
  const flagBucketHead = scratch.flagBucketHead;
  const quietDimLinks = scratch.quietDimLinks;
  const quietLitLinks = scratch.quietLitLinks;
  const activeLinkNext = scratch.activeLinkNext;
  const neighbors = scratch.neighbors;
  const visibleCommunities = scratch.visibleCommunities;
  const langToColorId = scratch.langToColorId;
  const colorToId = scratch.colorToId;
  const idToColor = scratch.idToColor;

  neighbors.clear();
  visibleCommunities.clear();
  langToColorId.clear();
  colorToId.clear();
  idToColor.length = 0;
  scratch.nodeBucketHead.fill(-1);
  flagBucketHead.fill(-1);
  scratch.activeLinkHead.fill(-1);
  scratch.occupiedCount = 0;

  const colorMode: "light" | "dark" = req.light ? "light" : "dark";
  const colorFor = req.colorFor ?? defaultLanguageColor;
  const langKeys = getModelLangKeys(model);

  const resolveColorId = (langKey: LanguageKey): number => {
    const existing = langToColorId.get(langKey);
    if (existing !== undefined) return existing;
    const color = colorFor(langKey, colorMode);
    let cid = colorToId.get(color);
    if (cid === undefined) {
      cid = idToColor.length;
      ensureColorCapacity(scratch, cid + 1);
      idToColor.push(color);
      colorToId.set(color, cid);
    }
    langToColorId.set(langKey, cid);
    return cid;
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
  const traceIds = req.traceIds ?? null;
  const traceEdges = req.traceEdges ?? null;
  const visibleIds = req.visibleIds ?? null;
  const matchingIds = req.matchingIds ?? null;
  const activeCommunity = req.activeCommunity ?? null;

  if (focus && !traceIds) {
    neighbors.add(focus);
    for (let i = 0; i < linkCount; i++) {
      const link = links[i];
      if (link.source === focus) neighbors.add(link.target);
      if (link.target === focus) neighbors.add(link.source);
    }
  }

  const label = (text: string, x: number, y: number, priority = false) => {
    const short = text.length > 32 ? text.slice(0, 29) + "…" : text;
    const w = short.length * 6.7 * invScale + 10 * invScale;
    const h = 18 * invScale;
    const bx = x - w / 2;
    const occCount = scratch.occupiedCount;
    const boxes = scratch.occupiedBoxes;
    if (!priority) {
      for (let i = 0; i < occCount; i++) {
        const o = i * 4;
        if (bx < boxes[o] + boxes[o + 2] && bx + w > boxes[o] && y < boxes[o + 1] + boxes[o + 3] && y + h > boxes[o + 1]) {
          return;
        }
      }
    }
    if ((occCount + 1) * 4 > scratch.occupiedBoxes.length) {
      const grown = new Float64Array(scratch.occupiedBoxes.length * 2);
      grown.set(scratch.occupiedBoxes);
      scratch.occupiedBoxes = grown;
    }
    const o = occCount * 4;
    scratch.occupiedBoxes[o] = bx;
    scratch.occupiedBoxes[o + 1] = y;
    scratch.occupiedBoxes[o + 2] = w;
    scratch.occupiedBoxes[o + 3] = h;
    scratch.occupiedCount = occCount + 1;
    ctx.fillStyle = theme.background || theme.plate;
    ctx.fillRect(bx, y, w, h);
    ctx.fillStyle = theme.label;
    ctx.font = `${priority ? "600 " : ""}${11 * invScale}px ui-monospace, monospace`;
    ctx.textAlign = "center";
    ctx.textBaseline = "top";
    ctx.fillText(short, x, y + 3 * invScale);
  };

  if (visibleIds) {
    for (let i = 0; i < nodeCount; i++) {
      const node = nodes[i];
      if (visibleIds.has(node.id)) {
        const name = nodeCommunity(node);
        visibleCommunities.set(name, (visibleCommunities.get(name) ?? 0) + 1);
      }
    }
  }

  if (globe) {
    // The limb: a faint outline so the sphere reads as a sphere.
    ctx.globalAlpha = 0.35;
    ctx.beginPath();
    ctx.arc(globe.cx, globe.cy, globe.radius, 0, Math.PI * 2);
    ctx.strokeStyle = theme.field;
    ctx.lineWidth = 1;
    ctx.stroke();
    ctx.globalAlpha = 1;
  } else {
    // Subtle group fields keep disconnected files understandable without
    // inventing edges. Captions use paths while the legend retains group IDs.
    const communityPad = 30 * invScale;
    const communityRingExpand = 12 * invScale;
    const communityLineWidth = invScale;
    const communityLabelOffset = 26 * invScale;
    for (let i = 0; i < model.communities.length; i++) {
      const group = model.communities[i];
      if (!group.bounds || group.shown < 2) continue;
      const visibleCount = visibleIds ? visibleCommunities.get(group.name) ?? 0 : group.shown;
      if (!visibleCount) continue;
      const { x, y, radius } = group.bounds;
      const rPad = radius + communityPad;
      if (x + rPad < left || x - rPad > right || y + rPad < top || y - rPad > bottom) continue;
      const dim = activeCommunity && activeCommunity !== group.name ? 0.25 : 1;
      ctx.beginPath();
      ctx.arc(x, y, radius + communityRingExpand, 0, Math.PI * 2);
      ctx.fillStyle = theme.field;
      ctx.globalAlpha = dim * 0.035;
      ctx.fill();
      ctx.strokeStyle = theme.field;
      ctx.globalAlpha = dim * 0.14;
      ctx.lineWidth = communityLineWidth;
      ctx.stroke();
      ctx.globalAlpha = 1;
      if (radius * scale > 28 && scratch.occupiedCount < 40 && y - radius >= top && y - radius <= bottom) {
        label(`${group.label} · ${visibleCount}`, x, y - radius - communityLabelOffset);
      }
    }
  }
  ctx.globalAlpha = 1;

  // Single O(N) pass: evaluate visibility, emphasis, viewport culling, and bucket
  // every visible on-screen node by (hemisphere, emphasized, color) and flag kind.
  let selectedIdx = -1;
  let hoveredIdx = -1;
  const nodePadExtra = 6 * invScale;

  for (let i = 0; i < nodeCount; i++) {
    const node = nodes[i];
    if (visibleIds && !visibleIds.has(node.id)) {
      nodeFlags[i] = 0;
      continue;
    }
    const p = proj ? proj[i] : null;
    const x = p ? p.x : node.x;
    const y = p ? p.y : node.y;
    const r = p ? globeRadius(node, p) : node.radius;
    const front = !p || p.front;
    const lit = traceIds
      ? traceIds.has(node.id)
      : focus
        ? neighbors.has(node.id)
        : (!activeCommunity || nodeCommunity(node) === activeCommunity) &&
          (!matchingIds || matchingIds.has(node.id));

    nodeX[i] = x;
    nodeY[i] = y;
    nodeR[i] = r;
    nodeFlags[i] = NF_VISIBLE | (front ? NF_FRONT : 0) | (lit ? NF_EMPHASIZED : 0);

    const pad = r + nodePadExtra;
    if (x + pad < left || x - pad > right || y + pad < top || y - pad > bottom) continue;

    const isSelected = req.selectedId === node.id;
    const isHovered = req.hoveredId === node.id;
    if (isSelected || isHovered) {
      if (isSelected) selectedIdx = i;
      if (isHovered) hoveredIdx = i;
      continue;
    }

    const layer = (front ? 2 : 0) | (lit ? 1 : 0);
    const cid = resolveColorId(langKeys[i]);
    const bucketIdx = layer * scratch.colorCap + cid;
    nodeBucketNext[i] = scratch.nodeBucketHead[bucketIdx];
    scratch.nodeBucketHead[bucketIdx] = i;

    const fk = flagKind(node);
    if (fk >= 0) {
      const fIdx = layer * FLAG_COUNT + fk;
      flagBucketNext[i] = flagBucketHead[fIdx];
      flagBucketHead[fIdx] = i;
    }
  }

  const flagPalette: readonly string[] = [
    theme.dead,
    theme.unwired,
    theme.entry,
    theme.boundary ?? theme.selection,
  ];
  const flagLineWidth = 1.5 * invScale;
  const focusLineWidth = 2 * invScale;
  const focusHaloExpand = 5 * invScale;
  const twoPi = Math.PI * 2;

  const paintFocusedNode = (i: number) => {
    const flags = nodeFlags[i];
    const front = (flags & NF_FRONT) !== 0;
    const lit = (flags & NF_EMPHASIZED) !== 0;
    const x = nodeX[i];
    const y = nodeY[i];
    const r = nodeR[i];
    const cid = resolveColorId(langKeys[i]);
    const color = idToColor[cid];
    ctx.globalAlpha = front ? (lit ? 1 : 0.16) : (lit ? GLOBE_BACK_ALPHA : GLOBE_BACK_ALPHA / 2);
    ctx.beginPath();
    ctx.arc(x, y, r + focusHaloExpand, 0, twoPi);
    ctx.fillStyle = color + "30";
    ctx.fill();
    ctx.beginPath();
    ctx.arc(x, y, r, 0, twoPi);
    ctx.fillStyle = color;
    ctx.fill();
    ctx.strokeStyle = theme.selection;
    ctx.lineWidth = focusLineWidth;
    ctx.stroke();
  };

  const paintNodesLayer = (layer: number, alpha: number) => {
    const colorCount = idToColor.length;
    const colorCap = scratch.colorCap;
    const nodeHead = scratch.nodeBucketHead;
    const layerOffset = layer * colorCap;
    ctx.globalAlpha = alpha;
    for (let cid = 0; cid < colorCount; cid++) {
      let idx = nodeHead[layerOffset + cid];
      if (idx === -1) continue;
      ctx.fillStyle = idToColor[cid];
      ctx.beginPath();
      while (idx !== -1) {
        const x = nodeX[idx];
        const y = nodeY[idx];
        const r = nodeR[idx];
        ctx.moveTo(x + r, y);
        ctx.arc(x, y, r, 0, twoPi);
        idx = nodeBucketNext[idx];
      }
      ctx.fill();
    }

    ctx.lineWidth = flagLineWidth;
    const flagOffset = layer * FLAG_COUNT;
    for (let fk = 0; fk < FLAG_COUNT; fk++) {
      let idx = flagBucketHead[flagOffset + fk];
      if (idx === -1) continue;
      ctx.strokeStyle = flagPalette[fk];
      ctx.beginPath();
      while (idx !== -1) {
        const x = nodeX[idx];
        const y = nodeY[idx];
        const r = nodeR[idx];
        ctx.moveTo(x + r, y);
        ctx.arc(x, y, r, 0, twoPi);
        idx = flagBucketNext[idx];
      }
      ctx.stroke();
    }
  };

  const paintHemisphereNodes = (front: boolean) => {
    if (front) {
      paintNodesLayer(2, 0.16);
      paintNodesLayer(3, 1);
    } else {
      paintNodesLayer(0, GLOBE_BACK_ALPHA / 2);
      paintNodesLayer(1, GLOBE_BACK_ALPHA);
    }
    // Draw focused (hovered, then selected) nodes last so halos and selection rings stay crisp.
    if (hoveredIdx >= 0 && hoveredIdx !== selectedIdx && ((nodeFlags[hoveredIdx] & NF_FRONT) !== 0) === front) {
      paintFocusedNode(hoveredIdx);
    }
    if (selectedIdx >= 0 && ((nodeFlags[selectedIdx] & NF_FRONT) !== 0) === front) {
      paintFocusedNode(selectedIdx);
    }
  };

  const paintLinks = () => {
    const overviewAlpha = Math.min(0.35, Math.max(0.018, 0.7 / (1 + linkCount / Math.max(1, nodeCount))));
    const linkPad = 8 * invScale;
    const minEdgeLenSqContent = MIN_EDGE_SCREEN_LENGTH_SQ * invScale * invScale;
    let quietDimCount = 0;
    let quietLitCount = 0;
    let hasActiveBack = false;
    let hasActiveFront = false;

    for (let linkIndex = 0; linkIndex < linkCount; linkIndex++) {
      const link = links[linkIndex];
      const si = link.sourceIndex;
      const ti = link.targetIndex;
      if (si < 0 || si >= nodeCount || ti < 0 || ti >= nodeCount) continue;
      const sf = nodeFlags[si];
      const tf = nodeFlags[ti];
      if (((sf & tf) & NF_VISIBLE) === 0) continue;

      const ax = nodeX[si];
      const ay = nodeY[si];
      const bx = nodeX[ti];
      const by = nodeY[ti];
      const minX = ax < bx ? ax : bx;
      const maxX = ax < bx ? bx : ax;
      const minY = ay < by ? ay : by;
      const maxY = ay < by ? by : ay;
      if (maxX + linkPad < left || minX - linkPad > right || maxY + linkPad < top || minY - linkPad > bottom) continue;

      const active = traceEdges ? traceEdges.has(linkIndex) : (focus !== null && (nodes[si].id === focus || nodes[ti].id === focus));
      const bothFront = ((sf & tf) & NF_FRONT) !== 0;
      // Quiet overview edges only exist on the visible hemisphere; a traced or
      // selected edge that wraps round the back stays, faintly.
      if (globe && !bothFront && !active) continue;

      if (active) {
        const cid = resolveColorId(langKeys[si]);
        const bucketIdx = (bothFront ? scratch.colorCap : 0) + cid;
        activeLinkNext[linkIndex] = scratch.activeLinkHead[bucketIdx];
        scratch.activeLinkHead[bucketIdx] = linkIndex;
        if (bothFront) hasActiveFront = true;
        else hasActiveBack = true;
      } else {
        const dx = bx - ax;
        const dy = by - ay;
        if (dx * dx + dy * dy < minEdgeLenSqContent) continue;
        if (((sf & tf) & NF_EMPHASIZED) !== 0) {
          quietLitLinks[quietLitCount++] = linkIndex;
        } else {
          quietDimLinks[quietDimCount++] = linkIndex;
        }
      }
    }

    // Deterministic index-based striding when visible quiet overview edges exceed
    // the per-frame budget so overview pans stay responsive without strobing.
    const totalQuiet = quietDimCount + quietLitCount;
    const edgeBudget = !globe && scale < 0.5 ? QUIET_EDGE_BUDGET_ZOOMED_OUT : QUIET_EDGE_BUDGET_NORMAL;
    const stride = totalQuiet > edgeBudget ? Math.ceil(totalQuiet / edgeBudget) : 1;

    const strokeQuietBucket = (bucket: Int32Array, count: number, alpha: number) => {
      if (count === 0) return;
      ctx.globalAlpha = alpha;
      ctx.strokeStyle = theme.linkMuted;
      ctx.lineWidth = 0.7 * invScale;
      ctx.beginPath();
      let emitted = 0;
      if (stride === 1) {
        for (let k = 0; k < count; k++) {
          const link = links[bucket[k]];
          ctx.moveTo(nodeX[link.sourceIndex], nodeY[link.sourceIndex]);
          ctx.lineTo(nodeX[link.targetIndex], nodeY[link.targetIndex]);
          emitted++;
        }
      } else {
        for (let k = 0; k < count; k++) {
          const linkIndex = bucket[k];
          if (linkIndex % stride !== 0) continue;
          const link = links[linkIndex];
          ctx.moveTo(nodeX[link.sourceIndex], nodeY[link.sourceIndex]);
          ctx.lineTo(nodeX[link.targetIndex], nodeY[link.targetIndex]);
          emitted++;
        }
      }
      if (emitted > 0) ctx.stroke();
    };

    strokeQuietBucket(quietDimLinks, quietDimCount, 0.025);
    strokeQuietBucket(quietLitLinks, quietLitCount, overviewAlpha);

    const strokeActiveLayer = (frontLayer: number, alpha: number) => {
      const colorCount = idToColor.length;
      const colorCap = scratch.colorCap;
      const activeHead = scratch.activeLinkHead;
      const offset = frontLayer * colorCap;
      const activeLineWidth = 1.7 * invScale;
      const arrowOffset = 2 * invScale;
      const arrowLen = 6 * invScale;
      ctx.globalAlpha = alpha;
      ctx.lineWidth = activeLineWidth;
      for (let cid = 0; cid < colorCount; cid++) {
        let linkIndex = activeHead[offset + cid];
        if (linkIndex === -1) continue;
        ctx.strokeStyle = idToColor[cid];
        ctx.beginPath();
        while (linkIndex !== -1) {
          const link = links[linkIndex];
          const si = link.sourceIndex;
          const ti = link.targetIndex;
          const ax = nodeX[si];
          const ay = nodeY[si];
          const bx = nodeX[ti];
          const by = nodeY[ti];
          ctx.moveTo(ax, ay);
          ctx.lineTo(bx, by);
          if (!isUndirectedGraphLink(link)) {
            const angle = Math.atan2(by - ay, bx - ax);
            const tipDist = nodeR[ti] + arrowOffset;
            const tipX = bx - Math.cos(angle) * tipDist;
            const tipY = by - Math.sin(angle) * tipDist;
            ctx.moveTo(tipX - Math.cos(angle - 0.5) * arrowLen, tipY - Math.sin(angle - 0.5) * arrowLen);
            ctx.lineTo(tipX, tipY);
            ctx.lineTo(tipX - Math.cos(angle + 0.5) * arrowLen, tipY - Math.sin(angle + 0.5) * arrowLen);
          }
          linkIndex = activeLinkNext[linkIndex];
        }
        ctx.stroke();
      }
    };

    if (hasActiveBack) strokeActiveLayer(0, 0.9 * 0.3);
    if (hasActiveFront) strokeActiveLayer(1, 0.9);
  };

  if (globe) {
    // Back to front: the far hemisphere first, its edges and the near
    // hemisphere over it.
    paintHemisphereNodes(false);
    paintLinks();
    paintHemisphereNodes(true);
  } else {
    paintLinks();
    paintHemisphereNodes(true);
  }
  ctx.globalAlpha = 1;

  if (globe && proj) {
    // Cap captions replace the flat community outlines: one per group whose
    // members mostly face the viewer, at their visible centre.
    const caps = scratch.caps;
    caps.clear();
    for (let i = 0; i < nodeCount; i++) {
      if ((nodeFlags[i] & NF_VISIBLE) === 0) continue;
      const key = nodeCommunity(nodes[i]);
      let cap = caps.get(key);
      if (!cap) {
        cap = { n: 0, front: 0, x: 0, y: 0 };
        caps.set(key, cap);
      }
      cap.n++;
      if (proj[i].depth > GLOBE_LABEL_MIN_DEPTH) {
        cap.front++;
        cap.x += proj[i].x;
        cap.y += proj[i].y;
      }
    }
    const ordered = model.communities
      .filter((g) => caps.has(g.name))
      .sort((a, b) => (caps.get(b.name)?.n ?? 0) - (caps.get(a.name)?.n ?? 0));
    const maxCaps = Math.min(24, ordered.length);
    for (let i = 0; i < maxCaps; i++) {
      const group = ordered[i];
      const cap = caps.get(group.name);
      if (!cap || cap.front === 0 || cap.front * 2 < cap.n) continue;
      if (activeCommunity && activeCommunity !== group.name) continue;
      label(`${group.label} · ${cap.n}`, cap.x / cap.front, cap.y / cap.front - 9);
    }
  }

  // Selected/hovered labels survive density suppression; ordinary labels are
  // collision-checked and bounded so zooming into a large repo stays readable.
  // Back-face and limb-hugging nodes are never labelled.
  const topCand = scratch.topCandidates;
  const maxLabels = topCand.length;
  let topCount = 0;
  const allowOrdinary = req.showLabels !== false;
  const hasFocus = Boolean(focus);
  const smallGraph = nodeCount <= 40;
  const zoomedIn = scale >= 1.8;

  for (let i = 0; i < nodeCount; i++) {
    const flags = nodeFlags[i];
    if ((flags & NF_VISIBLE) === 0) continue;
    if (proj && proj[i].depth <= GLOBE_LABEL_MIN_DEPTH) continue;
    const sx = nodeX[i] * scale + panX;
    const sy = nodeY[i] * scale + panY;
    if (sx < 0 || sx > widthCss || sy < 0 || sy > heightCss) continue;
    const n = nodes[i];
    const isFocusNode = n.id === focus;
    if (
      !isFocusNode &&
      n.id !== req.hoveredId &&
      !(allowOrdinary && (flags & NF_EMPHASIZED) !== 0 && (hasFocus || smallGraph || zoomedIn || n.radius >= 6))
    ) {
      continue;
    }
    const r = n.radius;
    if (topCount === maxLabels) {
      const last = nodes[topCand[maxLabels - 1]];
      const lastIsFocus = last.id === focus;
      if (!isFocusNode && (lastIsFocus || r <= last.radius)) continue;
    }
    let pos = topCount < maxLabels ? topCount++ : maxLabels - 1;
    while (pos > 0) {
      const prevIdx = topCand[pos - 1];
      const prev = nodes[prevIdx];
      const prevIsFocus = prev.id === focus;
      const better = (isFocusNode && !prevIsFocus) || (isFocusNode === prevIsFocus && r > prev.radius);
      if (!better) break;
      topCand[pos] = prevIdx;
      pos--;
    }
    topCand[pos] = i;
  }

  if (topCount > 0) {
    const labelOffset = 5 * invScale;
    for (let k = 0; k < topCount; k++) {
      const i = topCand[k];
      const node = nodes[i];
      label(
        node.label || node.name || node.id,
        nodeX[i],
        nodeY[i] + nodeR[i] + labelOffset,
        node.id === focus || node.id === req.selectedId,
      );
    }
  }
  ctx.restore();
}

/**
 * Hit-test in CSS pixel space (same as the canvas element's client coords
 * relative to its top-left). Converts through pan/scale into content space.
 * In globe mode pass pan 0 / scale 1 and the frame: back-hemisphere nodes and
 * links are never hit.
 */
export function hitTestCodeGraph(
  model: CodeGraphModel,
  cssX: number,
  cssY: number,
  panX: number,
  panY: number,
  scale: number,
  visibleIds?: ReadonlySet<string> | null,
  globe?: CodeGraphGlobeFrame | null,
): CodeGraphHit | null {
  const proj = globe?.projection ?? null;
  // Globe positions are screen pixels already: pan and scale do not apply.
  if (globe) { panX = 0; panY = 0; scale = 1; }
  if (!Number.isFinite(scale) || scale <= 0) return null;
  const x = (cssX - panX) / scale;
  const y = (cssY - panY) / scale;

  // Pick the nearest center within a usable CSS-pixel target. Reverse draw
  // order breaks ties, but a neighbor's padding cannot steal a direct hit.
  let nearest: LaidOutNode | null = null;
  let nearestDistance = Infinity;
  for (let i = model.nodes.length - 1; i >= 0; i--) {
    const node = model.nodes[i];
    if (visibleIds && !visibleIds.has(node.id)) continue;
    if (proj && !proj[i].front) continue;
    const px = proj ? proj[i].x : node.x, py = proj ? proj[i].y : node.y;
    const radius = proj ? globeRadius(node, proj[i]) : node.radius;
    const r = Math.max(radius, 5 / scale) + 2 / scale;
    const distance = dist2(x, y, px, py);
    if (distance <= r * r && distance < nearestDistance) {
      nearest = node;
      nearestDistance = distance;
    }
  }
  if (nearest) return { kind: "node", id: nearest.id, node: nearest };

  // Links — thicker pick tolerance in content space.
  const linkTol = 4 / scale;
  for (let i = 0; i < model.links.length; i++) {
    const link = model.links[i];
    const a = model.nodes[link.sourceIndex];
    const b = model.nodes[link.targetIndex];
    if (!a || !b) continue;
    if (visibleIds && (!visibleIds.has(a.id) || !visibleIds.has(b.id))) continue;
    if (proj && !(proj[link.sourceIndex].front && proj[link.targetIndex].front)) continue;
    const ax = proj ? proj[link.sourceIndex].x : a.x, ay = proj ? proj[link.sourceIndex].y : a.y;
    const bx = proj ? proj[link.targetIndex].x : b.x, by = proj ? proj[link.targetIndex].y : b.y;
    if (distToSegment(x, y, ax, ay, bx, by) <= linkTol) {
      return {
        kind: "link",
        id: `${link.source}→${link.target}`,
        linkIndex: i,
      };
    }
  }

  return null;
}
