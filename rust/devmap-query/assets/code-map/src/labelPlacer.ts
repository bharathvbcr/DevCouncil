/**
 * Dependency-free screen-space spatial hash grid and 8-slot radial label
 * placement for the code-graph canvas renderer.
 *
 * Pure TypeScript: no DOM, no Node, no runtime dependencies.
 */

export const LABEL_GRID_CELL_PX = 64;
export const LABEL_HEIGHT_PX = 18;
export const LABEL_CHAR_WIDTH_PX = 6.7;
export const LABEL_PAD_X_PX = 10;
export const LABEL_ANCHOR_GAP_PX = 5;
export const LABEL_MAX_CHARS = 32;
export const DEFAULT_FOCUSED_LABEL_BUDGET = 160;
export const DEFAULT_OVERVIEW_LABEL_BUDGET = 80;

export interface LabelBox {
  x: number;
  y: number;
  w: number;
  h: number;
}

export type RadialSlot = "S" | "N" | "E" | "W" | "SE" | "SW" | "NE" | "NW";

/** Deterministic order in which radial anchor slots are tested around a node. */
export const RADIAL_SLOT_ORDER: readonly RadialSlot[] = [
  "S",
  "N",
  "E",
  "W",
  "SE",
  "SW",
  "NE",
  "NW",
];

/** Truncate label text to the canvas display limit, preserving short strings verbatim. */
export function truncateLabel(text: string): string {
  return text.length > LABEL_MAX_CHARS ? text.slice(0, LABEL_MAX_CHARS - 3) + "…" : text;
}

/** Measure label plate size in screen (CSS) pixels for already-truncated text. */
export function measureLabelBoxSize(shortText: string): { w: number; h: number } {
  return {
    w: shortText.length * LABEL_CHAR_WIDTH_PX + LABEL_PAD_X_PX,
    h: LABEL_HEIGHT_PX,
  };
}

/** Strict AABB overlap check matching the renderer's collision predicate. */
export function boxesOverlap(a: LabelBox, b: LabelBox): boolean {
  return a.x < b.x + b.w && a.x + a.w > b.x && a.y < b.y + b.h && a.y + a.h > b.y;
}

/** True when `box` fits completely inside `[0, widthCss] x [0, heightCss]`. */
export function isInsideViewport(box: LabelBox, widthCss: number, heightCss: number): boolean {
  return box.x >= 0 && box.y >= 0 && box.x + box.w <= widthCss && box.y + box.h <= heightCss;
}

const CELL_KEY_BIAS = 0x100000;
const CELL_KEY_STRIDE = 0x200000;

function cellKey(cx: number, cy: number): number {
  return (cx + CELL_KEY_BIAS) * CELL_KEY_STRIDE + (cy + CELL_KEY_BIAS);
}

/**
 * Uniform spatial hash grid in screen-pixel space (default 64 px cells).
 *
 * Replaces O(K^2) linear overlap scans with O(1) expected-time cell probes
 * for bounded label boxes.
 */
export class SpatialHashGrid {
  private readonly cellSize: number;
  private readonly invCellSize: number;
  private readonly cells = new Map<number, LabelBox[]>();
  private count = 0;

  constructor(cellSize: number = LABEL_GRID_CELL_PX) {
    this.cellSize = cellSize > 0 ? cellSize : LABEL_GRID_CELL_PX;
    this.invCellSize = 1 / this.cellSize;
  }

  get size(): number {
    return this.count;
  }

  overlaps(box: LabelBox): boolean {
    const minCx = Math.floor(box.x * this.invCellSize);
    const maxCx = Math.floor((box.x + box.w) * this.invCellSize);
    const minCy = Math.floor(box.y * this.invCellSize);
    const maxCy = Math.floor((box.y + box.h) * this.invCellSize);
    for (let cx = minCx; cx <= maxCx; cx++) {
      for (let cy = minCy; cy <= maxCy; cy++) {
        const bucket = this.cells.get(cellKey(cx, cy));
        if (!bucket) continue;
        for (let i = 0; i < bucket.length; i++) {
          if (boxesOverlap(box, bucket[i])) return true;
        }
      }
    }
    return false;
  }

  insert(box: LabelBox): void {
    const minCx = Math.floor(box.x * this.invCellSize);
    const maxCx = Math.floor((box.x + box.w) * this.invCellSize);
    const minCy = Math.floor(box.y * this.invCellSize);
    const maxCy = Math.floor((box.y + box.h) * this.invCellSize);
    for (let cx = minCx; cx <= maxCx; cx++) {
      for (let cy = minCy; cy <= maxCy; cy++) {
        const key = cellKey(cx, cy);
        const bucket = this.cells.get(key);
        if (bucket) bucket.push(box);
        else this.cells.set(key, [box]);
      }
    }
    this.count++;
  }
}

/**
 * Compute the screen-pixel bounding box for a label anchored at one of the
 * 8 radial slots around a node centered at `(sx, sy)` with screen radius `sr`.
 */
export function computeRadialSlotBox(
  slot: RadialSlot,
  sx: number,
  sy: number,
  sr: number,
  sw: number,
  sh: number,
  gap: number = LABEL_ANCHOR_GAP_PX,
): LabelBox {
  const d = sr + gap;
  const diag = d * Math.SQRT1_2;
  switch (slot) {
    case "S":
      return { x: sx - sw / 2, y: sy + d, w: sw, h: sh };
    case "N":
      return { x: sx - sw / 2, y: sy - d - sh, w: sw, h: sh };
    case "E":
      return { x: sx + d, y: sy - sh / 2, w: sw, h: sh };
    case "W":
      return { x: sx - d - sw, y: sy - sh / 2, w: sw, h: sh };
    case "SE":
      return { x: sx + diag, y: sy + diag, w: sw, h: sh };
    case "SW":
      return { x: sx - diag - sw, y: sy + diag, w: sw, h: sh };
    case "NE":
      return { x: sx + diag, y: sy - diag - sh, w: sw, h: sh };
    case "NW":
      return { x: sx - diag - sw, y: sy - diag - sh, w: sw, h: sh };
  }
}

export interface PlacedRadialLabel {
  box: LabelBox;
  slot: RadialSlot;
}

/**
 * Test the 8 deterministic radial slots (S, N, E, W, SE, SW, NE, NW) around
 * `(sx, sy)` and commit the first slot that fits inside the viewport without
 * overlapping any existing box in `grid`.
 *
 * When `priority` is true (Tier 0 focused/hovered nodes), falls back
 * unconditionally to the `S` slot if all 8 slots are blocked or out of bounds.
 */
export function placeRadialLabel(
  grid: SpatialHashGrid,
  sx: number,
  sy: number,
  sr: number,
  sw: number,
  sh: number,
  widthCss: number,
  heightCss: number,
  priority = false,
  gap: number = LABEL_ANCHOR_GAP_PX,
): PlacedRadialLabel | null {
  for (let i = 0; i < RADIAL_SLOT_ORDER.length; i++) {
    const slot = RADIAL_SLOT_ORDER[i];
    const box = computeRadialSlotBox(slot, sx, sy, sr, sw, sh, gap);
    if (!isInsideViewport(box, widthCss, heightCss)) continue;
    if (grid.overlaps(box)) continue;
    grid.insert(box);
    return { box, slot };
  }
  if (!priority) return null;
  const fallback = computeRadialSlotBox("S", sx, sy, sr, sw, sh, gap);
  grid.insert(fallback);
  return { box: fallback, slot: "S" };
}
