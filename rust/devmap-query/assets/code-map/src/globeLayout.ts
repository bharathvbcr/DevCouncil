/**
 * Opt-in "globe" layout for the Files/Symbols graph canvases.
 *
 * Pure: no Svelte, store or DOM. Communities become caps on a unit sphere;
 * members spiral inside their cap; an orthographic projection turns the unit
 * points into screen coordinates for any yaw/pitch.
 *
 * Positions come back in the SAME order as `model.nodes`, so link
 * `sourceIndex`/`targetIndex` stay valid without remapping.
 */

import { normalizeArea } from "./areaTree";
import type { GraphVizNode } from "./types";

export interface SpherePoint {
  x: number;
  y: number;
  z: number;
}

/** Optional edge slice used for mild inter-sibling cap attraction. */
export interface GlobeModelLink {
  sourceIndex?: number;
  targetIndex?: number;
  source?: string;
  target?: string;
}

/** The slice of `CodeGraphModel` the layout reads. */
export interface GlobeModelInput {
  nodes: ReadonlyArray<Pick<GraphVizNode, "id" | "community" | "area" | "degree" | "val">>;
  links?: ReadonlyArray<GlobeModelLink>;
}

export interface GlobeView {
  yaw: number;
  pitch: number;
  zoom: number;
  cx: number;
  cy: number;
  radius: number;
}

export interface ProjectedPoint {
  x: number;
  y: number;
  /** Rotated z: positive faces the viewer. */
  depth: number;
  front: boolean;
}

export const MAX_PITCH = (85 * Math.PI) / 180;
/** Share of the sphere's area top-level directory regions cover before relaxation. */
const TOP_CAP_FILL = 0.68;
/** Minimum angular margin between sibling caps. */
const MIN_ANGULAR_MARGIN = 0.006;
/** Minimum angular radius for a multi-node leaf cap so members stay separated. */
const MIN_LEAF_THETA = 0.008;
const GOLDEN_ANGLE = Math.PI * (3 - Math.sqrt(5));
const MAX_RELAX_PASSES = 28;
/** Cap pair checks allowed per relaxation scope; larger flat levels relax fewer (or zero) passes. */
const RELAX_PAIR_BUDGET = 6_000_000;
/** Mild attraction step for linked sibling caps within the same parent region. */
const LINK_ATTRACTION_GAIN = 0.04;

export function clampPitch(pitch: number): number {
  if (!Number.isFinite(pitch)) return 0;
  return Math.max(-MAX_PITCH, Math.min(MAX_PITCH, pitch));
}

function compare(a: string, b: string): number {
  return a < b ? -1 : a > b ? 1 : 0;
}

function normalize(p: SpherePoint): SpherePoint {
  const len = Math.hypot(p.x, p.y, p.z);
  if (len < 1e-12) return { x: 0, y: 0, z: 1 };
  return { x: p.x / len, y: p.y / len, z: p.z / len };
}

/** Coordinate axis least aligned with `c`, used as a stable reference for tangent frames. */
function leastAlignedAxis(c: SpherePoint): SpherePoint {
  const ax = Math.abs(c.x), ay = Math.abs(c.y), az = Math.abs(c.z);
  return ax <= ay && ax <= az ? { x: 1, y: 0, z: 0 } : ay <= az ? { x: 0, y: 1, z: 0 } : { x: 0, y: 0, z: 1 };
}

/** Unit vector perpendicular to `c`, chosen from the axis least aligned with it. */
function perpendicular(c: SpherePoint): SpherePoint {
  const axis = leastAlignedAxis(c);
  return normalize({
    x: axis.y * c.z - axis.z * c.y,
    y: axis.z * c.x - axis.x * c.z,
    z: axis.x * c.y - axis.y * c.x,
  });
}

/** Smooth orthonormal tangent basis at `c` anchored to a fixed reference axis. */
function tangentBasis(c: SpherePoint, refAxis: SpherePoint): { u: SpherePoint; v: SpherePoint } {
  const dot = refAxis.x * c.x + refAxis.y * c.y + refAxis.z * c.z;
  const ux = refAxis.x - c.x * dot;
  const uy = refAxis.y - c.y * dot;
  const uz = refAxis.z - c.z * dot;
  const len = Math.hypot(ux, uy, uz);
  const u = len > 1e-6 ? { x: ux / len, y: uy / len, z: uz / len } : perpendicular(c);
  const v: SpherePoint = {
    x: c.y * u.z - c.z * u.y,
    y: c.z * u.x - c.x * u.z,
    z: c.x * u.y - c.y * u.x,
  };
  return { u, v };
}

/** Deterministic 32-bit FNV-1a hash with Murmur3 finalizer for strong avalanche. */
function hash32(text: string, seed: number): number {
  let h = (2166136261 ^ seed) >>> 0;
  for (let i = 0; i < text.length; i++) {
    h ^= text.charCodeAt(i);
    h = Math.imul(h, 16777619) >>> 0;
  }
  h ^= h >>> 16;
  h = Math.imul(h, 0x85ebca6b) >>> 0;
  h ^= h >>> 13;
  h = Math.imul(h, 0xc2b2ae35) >>> 0;
  h ^= h >>> 16;
  return h >>> 0;
}

/**
 * Map a top-level directory prefix string deterministically onto the unit sphere
 * using an octahedron-face quad partition keyed strictly by the prefix string.
 */
function hashToSphere(prefix: string): SpherePoint {
  const h1 = hash32(prefix, 0x9e3779b9);
  const h2 = hash32(prefix, 0x85ebca6b);
  // 3 bits select one of the 8 octahedron octants; remaining bits place within it.
  const sx = (h1 & 1) === 0 ? 1 : -1;
  const sy = (h1 & 2) === 0 ? 1 : -1;
  const sz = (h1 & 4) === 0 ? 1 : -1;
  const u = ((h1 >>> 3) + 0.5) / 536870912; // (0, 1)
  const v = (h2 + 0.5) / 4294967296; // (0, 1)
  // Area-uniform mapping within the selected octant of S^2.
  const y = sy * u;
  const r = Math.sqrt(Math.max(0, 1 - y * y));
  const phi = v * (Math.PI * 0.5);
  return normalize({
    x: sx * r * Math.cos(phi),
    y,
    z: sz * r * Math.sin(phi),
  });
}

/**
 * Deterministic quad-cap anchor in a parent's 2D tangent disk of radius `maxRadius`,
 * keyed strictly by the child path segment string.
 */
function hashToTangentQuad(segment: string, maxRadius: number): { x: number; y: number } {
  if (maxRadius <= 1e-12) return { x: 0, y: 0 };
  const h1 = hash32(segment, 0x27d4eb2d);
  const h2 = hash32(segment, 0x165667b1);
  const quadrant = h1 & 3;
  const u = ((h1 >>> 2) + 0.5) / 1073741824; // (0, 1)
  const v = (h2 + 0.5) / 4294967296; // (0, 1)
  // Place inside the selected quadrant with an interior radius bias so sibling caps spread cleanly.
  const radius = maxRadius * (0.28 + 0.68 * Math.sqrt(u));
  const angle = (quadrant + 0.08 + 0.84 * v) * (Math.PI * 0.5);
  return { x: radius * Math.cos(angle), y: radius * Math.sin(angle) };
}

/** Normalize a node's community/area path using the same rules as `normalizeArea`. */
function normalizedCommunitySegments(node: GlobeModelInput["nodes"][number]): string[] {
  const raw = (node.community || node.area || "").trim();
  const normalized = normalizeArea(raw);
  if (!normalized) return ["_"];
  return normalized.split("/");
}

interface TrieNode {
  segment: string;
  path: string;
  children: Map<string, TrieNode>;
  directMembers: number[];
  subtreeCount: number;
  /** Undirected inter-sibling link weights keyed by `"childA\0childB"` (sorted segment names). */
  siblingLinks: Map<string, number>;
}

interface LeafCap {
  members: number[];
  theta: number;
  center: SpherePoint;
  refAxis: SpherePoint;
}

interface RegionCap {
  node: TrieNode;
  weight: number;
  theta: number;
  center: SpherePoint;
  refAxis: SpherePoint;
}

function newTrieNode(segment: string, path: string): TrieNode {
  return {
    segment,
    path,
    children: new Map(),
    directMembers: [],
    subtreeCount: 0,
    siblingLinks: new Map(),
  };
}

function buildPrefixTrie(model: GlobeModelInput): { root: TrieNode; nodePaths: TrieNode[][] } {
  const nodes = model.nodes;
  const root = newTrieNode("", "");
  const nodePaths: TrieNode[][] = new Array(nodes.length);

  for (let i = 0; i < nodes.length; i++) {
    const segments = normalizedCommunitySegments(nodes[i]);
    let cur = root;
    cur.subtreeCount += 1;
    const chain: TrieNode[] = [root];
    for (const seg of segments) {
      let next = cur.children.get(seg);
      if (!next) {
        next = newTrieNode(seg, cur.path ? `${cur.path}/${seg}` : seg);
        cur.children.set(seg, next);
      }
      cur = next;
      cur.subtreeCount += 1;
      chain.push(cur);
    }
    cur.directMembers.push(i);
    nodePaths[i] = chain;
  }

  // If a directory has both direct members and child directories, give direct members
  // a dedicated synthetic leaf "." so they do not overlap child sub-caps.
  const promoteMixedDirectMembers = (node: TrieNode): void => {
    if (node.directMembers.length > 0 && node.children.size > 0) {
      const selfPath = node.path ? `${node.path}/.` : ".";
      const selfLeaf = newTrieNode(".", selfPath);
      selfLeaf.directMembers = node.directMembers;
      selfLeaf.subtreeCount = node.directMembers.length;
      node.directMembers = [];
      node.children.set(".", selfLeaf);
      for (const idx of selfLeaf.directMembers) {
        nodePaths[idx].push(selfLeaf);
      }
    }
    for (const child of node.children.values()) {
      promoteMixedDirectMembers(child);
    }
  };
  promoteMixedDirectMembers(root);

  // Optionally aggregate undirected inter-sibling link weights at each lowest common ancestor.
  const links = model.links;
  if (links && links.length > 0) {
    let idToIndex: Map<string, number> | null = null;
    const resolveEndpoint = (index: number | undefined, id: string | undefined): number => {
      if (typeof index === "number" && Number.isInteger(index) && index >= 0 && index < nodes.length) {
        return index;
      }
      if (typeof id === "string") {
        if (!idToIndex) {
          idToIndex = new Map<string, number>();
          for (let i = 0; i < nodes.length; i++) idToIndex.set(nodes[i].id, i);
        }
        return idToIndex.get(id) ?? -1;
      }
      return -1;
    };

    for (let i = 0; i < links.length; i++) {
      const link = links[i];
      const u = resolveEndpoint(link.sourceIndex, link.source);
      const v = resolveEndpoint(link.targetIndex, link.target);
      if (u < 0 || v < 0 || u === v) continue;
      const chainA = nodePaths[u];
      const chainB = nodePaths[v];
      const minLen = Math.min(chainA.length, chainB.length);
      let lcaIdx = 0;
      while (lcaIdx + 1 < minLen && chainA[lcaIdx + 1] === chainB[lcaIdx + 1]) {
        lcaIdx++;
      }
      if (lcaIdx + 1 < chainA.length && lcaIdx + 1 < chainB.length) {
        const lca = chainA[lcaIdx];
        const segA = chainA[lcaIdx + 1].segment;
        const segB = chainB[lcaIdx + 1].segment;
        if (segA !== segB) {
          const key = compare(segA, segB) < 0 ? `${segA}\0${segB}` : `${segB}\0${segA}`;
          lca.siblingLinks.set(key, (lca.siblingLinks.get(key) ?? 0) + 1);
        }
      }
    }
  }

  return { root, nodePaths };
}

/**
 * Push overlapping top-level caps apart along the great circle between their centres,
 * weighted inversely by subtree node count so adding a small region minimally perturbs large ones.
 */
function relaxSphericalCaps(caps: RegionCap[], siblingLinks: Map<string, number>): void {
  const n = caps.length;
  if (n < 2) return;
  const pairs = (n * (n - 1)) / 2;
  const passes = Math.min(MAX_RELAX_PASSES, Math.floor(RELAX_PAIR_BUDGET / pairs));
  if (passes <= 0) return;

  const dx = new Float64Array(n), dy = new Float64Array(n), dz = new Float64Array(n);
  const segIndex = new Map<string, number>();
  for (let i = 0; i < n; i++) segIndex.set(caps[i].node.segment, i);

  // Pre-extract sorted linked pairs for deterministic attraction.
  const linkedPairs: Array<{ i: number; j: number; weight: number }> = [];
  if (siblingLinks.size > 0) {
    const linkKeys = [...siblingLinks.keys()].sort(compare);
    for (const key of linkKeys) {
      const sep = key.indexOf("\0");
      if (sep < 0) continue;
      const a = segIndex.get(key.slice(0, sep));
      const b = segIndex.get(key.slice(sep + 1));
      if (a !== undefined && b !== undefined && a !== b) {
        linkedPairs.push({ i: Math.min(a, b), j: Math.max(a, b), weight: siblingLinks.get(key) as number });
      }
    }
  }

  for (let pass = 0; pass < passes; pass++) {
    dx.fill(0); dy.fill(0); dz.fill(0);
    let moved = false;

    // Mild attraction for linked top-level communities (only on early passes so separation wins).
    if (pass < 6 && linkedPairs.length > 0) {
      for (const { i, j, weight } of linkedPairs) {
        const a = caps[i].center, b = caps[j].center;
        const dot = Math.max(-1, Math.min(1, a.x * b.x + a.y * b.y + a.z * b.z));
        const gap = Math.acos(dot);
        const want = caps[i].theta + caps[j].theta + MIN_ANGULAR_MARGIN * 2;
        if (gap <= want) continue;
        const tax = b.x - a.x * dot, tay = b.y - a.y * dot, taz = b.z - a.z * dot;
        const tbx = a.x - b.x * dot, tby = a.y - b.y * dot, tbz = a.z - b.z * dot;
        const la = Math.hypot(tax, tay, taz), lb = Math.hypot(tbx, tby, tbz);
        if (la < 1e-9 || lb < 1e-9) continue;
        const pull = Math.min(0.06, (gap - want) * LINK_ATTRACTION_GAIN * Math.min(1, Math.log1p(weight) / 3));
        const wSum = caps[i].weight + caps[j].weight;
        const si = caps[j].weight / wSum;
        const sj = caps[i].weight / wSum;
        dx[i] += (tax / la) * pull * si; dy[i] += (tay / la) * pull * si; dz[i] += (taz / la) * pull * si;
        dx[j] += (tbx / lb) * pull * sj; dy[j] += (tby / lb) * pull * sj; dz[j] += (tbz / lb) * pull * sj;
        moved = true;
      }
    }

    for (let i = 0; i < n; i++) {
      const a = caps[i].center;
      for (let j = i + 1; j < n; j++) {
        const b = caps[j].center;
        const want = Math.min(Math.PI * 0.96, caps[i].theta + caps[j].theta + MIN_ANGULAR_MARGIN);
        const dot = Math.max(-1, Math.min(1, a.x * b.x + a.y * b.y + a.z * b.z));
        const gap = Math.acos(dot);
        if (gap >= want) continue;
        let tax = a.x * dot - b.x, tay = a.y * dot - b.y, taz = a.z * dot - b.z;
        let tbx = b.x * dot - a.x, tby = b.y * dot - a.y, tbz = b.z * dot - a.z;
        let la = Math.hypot(tax, tay, taz), lb = Math.hypot(tbx, tby, tbz);
        if (la < 1e-9 || lb < 1e-9) {
          const p = perpendicular(a);
          tax = p.x; tay = p.y; taz = p.z;
          tbx = -p.x; tby = -p.y; tbz = -p.z;
          la = 1; lb = 1;
        }
        const push = (want - gap) * 0.6;
        const wSum = caps[i].weight + caps[j].weight;
        const si = caps[j].weight / wSum;
        const sj = caps[i].weight / wSum;
        dx[i] += (tax / la) * push * si; dy[i] += (tay / la) * push * si; dz[i] += (taz / la) * push * si;
        dx[j] += (tbx / lb) * push * sj; dy[j] += (tby / lb) * push * sj; dz[j] += (tbz / lb) * push * sj;
        moved = true;
      }
    }
    if (!moved) return;
    for (let i = 0; i < n; i++) {
      const c = caps[i].center;
      caps[i].center = normalize({ x: c.x + dx[i], y: c.y + dy[i], z: c.z + dz[i] });
    }
  }
}

/**
 * Recursively subdivide a parent spherical cap into nested child sub-caps in the parent's
 * 2D tangent plane, run bounded local sibling separation, and project back onto the unit sphere.
 */
function subdivideRegion(
  parent: TrieNode,
  center: SpherePoint,
  theta: number,
  refAxis: SpherePoint,
  leafCaps: LeafCap[],
): void {
  if (parent.children.size === 0) {
    if (parent.directMembers.length > 0) {
      leafCaps.push({ members: parent.directMembers, theta, center, refAxis });
    }
    return;
  }

  const children = [...parent.children.values()].sort((a, b) => compare(a.segment, b.segment));
  const m = children.length;

  // Single-child folder chain inherits the parent cap directly without shrinking.
  if (m === 1) {
    subdivideRegion(children[0], center, theta, refAxis, leafCaps);
    return;
  }

  // Packing-aware fill factor ensures 2, 3, 4+ sibling circles fit strictly inside the parent disk.
  const fill = m === 2 ? 0.45 : m === 3 ? 0.56 : 0.65;
  const parentAreaFactor = 1 - Math.cos(theta);
  const parentWeight = parent.subtreeCount;
  const margin = Math.min(MIN_ANGULAR_MARGIN, theta * 0.04);

  const radii = new Float64Array(m);
  const px = new Float64Array(m);
  const py = new Float64Array(m);
  const maxOffsets = new Float64Array(m);

  for (let i = 0; i < m; i++) {
    const child = children[i];
    const cosT = Math.max(-1, Math.min(1, 1 - parentAreaFactor * fill * (child.subtreeCount / parentWeight)));
    let childTheta = Math.acos(cosT);
    const maxChildTheta = theta * (m === 2 ? 0.47 : 0.8);
    childTheta = Math.min(childTheta, maxChildTheta);
    if (child.subtreeCount > 1) {
      childTheta = Math.max(childTheta, Math.min(MIN_LEAF_THETA, theta * 0.25));
    }
    radii[i] = childTheta;
    const maxOffset = Math.max(0, theta - childTheta);
    maxOffsets[i] = maxOffset;
    const anchor = hashToTangentQuad(child.segment, maxOffset);
    px[i] = anchor.x;
    py[i] = anchor.y;
  }

  // Bounded local tangent-space sibling relaxation (with optional mild inter-sibling link attraction).
  const pairs = (m * (m - 1)) / 2;
  const passes = Math.min(MAX_RELAX_PASSES, Math.floor(RELAX_PAIR_BUDGET / pairs));
  if (passes > 0) {
    const dx = new Float64Array(m);
    const dy = new Float64Array(m);
    const segIndex = new Map<string, number>();
    for (let i = 0; i < m; i++) segIndex.set(children[i].segment, i);

    const linkedPairs: Array<{ i: number; j: number; weight: number }> = [];
    if (parent.siblingLinks.size > 0) {
      const linkKeys = [...parent.siblingLinks.keys()].sort(compare);
      for (const key of linkKeys) {
        const sep = key.indexOf("\0");
        if (sep < 0) continue;
        const a = segIndex.get(key.slice(0, sep));
        const b = segIndex.get(key.slice(sep + 1));
        if (a !== undefined && b !== undefined && a !== b) {
          linkedPairs.push({ i: Math.min(a, b), j: Math.max(a, b), weight: parent.siblingLinks.get(key) as number });
        }
      }
    }

    for (let pass = 0; pass < passes; pass++) {
      dx.fill(0);
      dy.fill(0);
      let moved = false;

      if (pass < 6 && linkedPairs.length > 0) {
        for (const { i, j, weight } of linkedPairs) {
          const vx = px[j] - px[i];
          const vy = py[j] - py[i];
          const dist = Math.hypot(vx, vy);
          const want = radii[i] + radii[j] + margin * 2;
          if (dist <= want || dist < 1e-9) continue;
          const pull = Math.min(theta * 0.08, (dist - want) * LINK_ATTRACTION_GAIN * Math.min(1, Math.log1p(weight) / 3));
          const wi = children[i].subtreeCount;
          const wj = children[j].subtreeCount;
          const si = wj / (wi + wj);
          const sj = wi / (wi + wj);
          dx[i] += (vx / dist) * pull * si;
          dy[i] += (vy / dist) * pull * si;
          dx[j] -= (vx / dist) * pull * sj;
          dy[j] -= (vy / dist) * pull * sj;
          moved = true;
        }
      }

      for (let i = 0; i < m; i++) {
        for (let j = i + 1; j < m; j++) {
          let vx = px[i] - px[j];
          let vy = py[i] - py[j];
          let dist = Math.hypot(vx, vy);
          const want = radii[i] + radii[j] + margin;
          if (dist >= want) continue;
          if (dist < 1e-9) {
            const angle = ((i * 7 + j * 13) % 16) * (Math.PI / 8);
            vx = Math.cos(angle);
            vy = Math.sin(angle);
            dist = 1;
          }
          const push = (want - dist) * 0.6;
          const wi = children[i].subtreeCount;
          const wj = children[j].subtreeCount;
          const si = wj / (wi + wj);
          const sj = wi / (wi + wj);
          dx[i] += (vx / dist) * push * si;
          dy[i] += (vy / dist) * push * si;
          dx[j] -= (vx / dist) * push * sj;
          dy[j] -= (vy / dist) * push * sj;
          moved = true;
        }
      }

      if (!moved) break;
      for (let i = 0; i < m; i++) {
        let nx = px[i] + dx[i];
        let ny = py[i] + dy[i];
        const r = Math.hypot(nx, ny);
        const maxR = maxOffsets[i];
        if (r > maxR && r > 1e-12) {
          const scale = maxR / r;
          nx *= scale;
          ny *= scale;
        }
        px[i] = nx;
        py[i] = ny;
      }
    }
  }

  // Project each sibling's 2D tangent-plane centre back onto the unit sphere via the exponential map.
  const { u, v } = tangentBasis(center, refAxis);

  for (let i = 0; i < m; i++) {
    const rho = Math.hypot(px[i], py[i]);
    let childCenter: SpherePoint;
    if (rho < 1e-12) {
      childCenter = center;
    } else {
      const cr = Math.cos(rho);
      const sr = Math.sin(rho) / rho;
      childCenter = normalize({
        x: center.x * cr + sr * (px[i] * u.x + py[i] * v.x),
        y: center.y * cr + sr * (px[i] * u.y + py[i] * v.y),
        z: center.z * cr + sr * (px[i] * u.z + py[i] * v.z),
      });
    }
    subdivideRegion(children[i], childCenter, radii[i], u, leafCaps);
  }
}

export function layoutOnSphere(model: GlobeModelInput): SpherePoint[] {
  const nodes = model.nodes;
  const total = nodes.length;
  if (total === 0) return [];

  const { root } = buildPrefixTrie(model);
  const topNodes = [...root.children.values()].sort((a, b) => compare(a.segment, b.segment));

  const topCaps: RegionCap[] = topNodes.map((node) => {
    const cosTheta = Math.max(-1, Math.min(1, 1 - (2 * TOP_CAP_FILL * node.subtreeCount) / total));
    const rawTheta = Math.acos(cosTheta);
    const theta = topNodes.length === 1 && node.children.size > 0
      ? Math.min(rawTheta, Math.PI * 0.72)
      : rawTheta;
    const anchor = hashToSphere(node.segment);
    return {
      node,
      weight: node.subtreeCount,
      theta,
      center: anchor,
      refAxis: leastAlignedAxis(anchor),
    };
  });

  relaxSphericalCaps(topCaps, root.siblingLinks);

  const leafCaps: LeafCap[] = [];
  for (const topCap of topCaps) {
    subdivideRegion(topCap.node, topCap.center, topCap.theta, topCap.refAxis, leafCaps);
  }

  const out: SpherePoint[] = new Array<SpherePoint>(total);
  for (const cap of leafCaps) {
    const n = cap.members.length;
    // Hubs sit at the cap's centre, as the flat layout does; ids break ties.
    const ordered = [...cap.members].sort((a, b) => {
      const da = nodes[a].degree ?? nodes[a].val ?? 0, db = nodes[b].degree ?? nodes[b].val ?? 0;
      return db - da || compare(nodes[a].id, nodes[b].id) || a - b;
    });
    const c = cap.center;
    const { u, v } = tangentBasis(c, cap.refAxis);
    ordered.forEach((nodeIndex, k) => {
      const phi = n === 1 ? 0 : cap.theta * Math.sqrt(k / (n - 1 + 0.5));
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

/**
 * Orthographic projection: yaw about the vertical axis, then pitch about the
 * horizontal one. Screen +x is right and +y is down; positive depth faces the
 * viewer. Pass `out` to reuse one scratch array (and its objects) across frames.
 */
export function projectOrthographic(
  points: readonly SpherePoint[],
  view: GlobeView,
  out: ProjectedPoint[] = [],
): ProjectedPoint[] {
  const pitch = clampPitch(view.pitch);
  const cy_ = Math.cos(view.yaw), sy = Math.sin(view.yaw);
  const cp = Math.cos(pitch), sp = Math.sin(pitch);
  const scale = view.radius * view.zoom;
  for (let i = 0; i < points.length; i++) {
    const p = points[i];
    const x1 = p.x * cy_ + p.z * sy;
    const z1 = -p.x * sy + p.z * cy_;
    const y2 = p.y * cp - z1 * sp;
    const z2 = p.y * sp + z1 * cp;
    const slot = out[i];
    if (slot) {
      slot.x = view.cx + x1 * scale;
      slot.y = view.cy - y2 * scale;
      slot.depth = z2;
      slot.front = z2 > 0;
    } else {
      out[i] = { x: view.cx + x1 * scale, y: view.cy - y2 * scale, depth: z2, front: z2 > 0 };
    }
  }
  out.length = points.length;
  return out;
}

/** The yaw/pitch that bring `point` to the front-centre of the globe. */
export function rotationToFace(point: SpherePoint): { yaw: number; pitch: number } {
  const horizontal = Math.hypot(point.x, point.z);
  const yaw = horizontal < 1e-12 ? 0 : Math.atan2(-point.x, point.z);
  return { yaw, pitch: clampPitch(Math.atan2(point.y, horizontal)) };
}

/**
 * Drag rotation: the surface follows the pointer. Dragging right turns the
 * front face right (yaw grows), dragging down tips it down (pitch grows).
 * `radius` is the on-screen sphere radius, so one radius of drag is one radian.
 */
export function rotateByDrag(
  rotation: { yaw: number; pitch: number },
  dx: number,
  dy: number,
  radius: number,
): { yaw: number; pitch: number } {
  const per = radius > 0 ? 1 / radius : 0;
  return { yaw: rotation.yaw + dx * per, pitch: clampPitch(rotation.pitch + dy * per) };
}

/** Interpolate between two rotations, taking the short way round in yaw. */
export function lerpRotation(
  from: { yaw: number; pitch: number },
  to: { yaw: number; pitch: number },
  t: number,
): { yaw: number; pitch: number } {
  const turn = Math.PI * 2;
  let delta = (to.yaw - from.yaw) % turn;
  if (delta > Math.PI) delta -= turn;
  else if (delta < -Math.PI) delta += turn;
  return { yaw: from.yaw + delta * t, pitch: from.pitch + (to.pitch - from.pitch) * t };
}
