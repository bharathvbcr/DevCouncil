import { describe, expect, it } from "bun:test";
import {
  DEFAULT_CODE_GRAPH_THEME,
  GLOBE_LABEL_MIN_DEPTH,
  paintCodeGraph,
  type CodeGraphGlobeFrame,
  type CodeGraphPaintRequest,
} from "../src/codeGraphRenderer";
import { buildCodeGraphModel, type CodeGraphModel } from "../src/graphPayload";
import { layoutOnSphere, projectOrthographic } from "../src/globeLayout";
import {
  LABEL_GRID_CELL_PX,
  RADIAL_SLOT_ORDER,
  SpatialHashGrid,
  boxesOverlap,
  placeRadialLabel,
  type LabelBox,
} from "../src/labelPlacer";

interface RecordedLabel {
  text: string;
  font: string;
  priority: boolean;
  /** Bounding box converted to CSS/screen pixels for overlap assertions. */
  box: LabelBox;
}

/**
 * Minimal stubbed CanvasRenderingContext2D that tracks the current transform
 * (translate + scale) and records every label plate (fillRect) + text (fillText)
 * drawn by `paintCodeGraph`.
 */
function createRecordingContext(): {
  ctx: CanvasRenderingContext2D;
  labels: RecordedLabel[];
} {
  let tx = 0;
  let ty = 0;
  let sx = 1;
  let sy = 1;
  const stack: Array<{ tx: number; ty: number; sx: number; sy: number }> = [];
  let lastPlate: LabelBox | null = null;
  let currentFont = "";
  const labels: RecordedLabel[] = [];

  const stub = {
    fillStyle: "",
    strokeStyle: "",
    lineWidth: 1,
    globalAlpha: 1,
    textAlign: "start",
    textBaseline: "alphabetic",
    get font() {
      return currentFont;
    },
    set font(v: string) {
      currentFont = v;
    },
    save() {
      stack.push({ tx, ty, sx, sy });
    },
    restore() {
      const prev = stack.pop();
      if (prev) {
        tx = prev.tx;
        ty = prev.ty;
        sx = prev.sx;
        sy = prev.sy;
      }
    },
    translate(x: number, y: number) {
      tx += x * sx;
      ty += y * sy;
    },
    scale(x: number, y: number) {
      sx *= x;
      sy *= y;
    },
    clearRect() {},
    fillRect(x: number, y: number, w: number, h: number) {
      // Only label plates are drawn after ctx.translate/scale; background clear
      // runs before translate/scale at (0, 0, widthCss, heightCss).
      lastPlate = {
        x: x * sx + tx,
        y: y * sy + ty,
        w: w * sx,
        h: h * sy,
      };
    },
    fillText(text: string) {
      if (!lastPlate) return;
      labels.push({
        text,
        font: currentFont,
        priority: currentFont.startsWith("600 "),
        box: lastPlate,
      });
      lastPlate = null;
    },
    beginPath() {},
    arc() {},
    fill() {},
    stroke() {},
    moveTo() {},
    lineTo() {},
  };

  return {
    ctx: stub as unknown as CanvasRenderingContext2D,
    labels,
  };
}

function countPairwiseOverlaps(boxes: readonly LabelBox[]): number {
  let overlaps = 0;
  for (let i = 0; i < boxes.length; i++) {
    for (let j = i + 1; j < boxes.length; j++) {
      if (boxesOverlap(boxes[i], boxes[j])) overlaps++;
    }
  }
  return overlaps;
}

function makeRequest(
  model: CodeGraphModel,
  overrides: Partial<CodeGraphPaintRequest> = {},
): CodeGraphPaintRequest {
  return {
    model,
    widthCss: 1280,
    heightCss: 800,
    panX: 0,
    panY: 0,
    scale: 1,
    selectedId: null,
    hoveredId: null,
    theme: DEFAULT_CODE_GRAPH_THEME,
    showLabels: true,
    ...overrides,
  };
}

describe("SpatialHashGrid and 8-slot radial labeler", () => {
  it("matches brute-force AABB overlap checks across cell boundaries", () => {
    const grid = new SpatialHashGrid(LABEL_GRID_CELL_PX);
    const placed: LabelBox[] = [];
    // Deterministic LCG generating 200 boxes spanning multiple 64px cells.
    let seed = 1337;
    const next = () => {
      seed = (seed * 1664525 + 1013904223) >>> 0;
      return seed / 0x100000000;
    };
    for (let i = 0; i < 200; i++) {
      const box: LabelBox = {
        x: Math.floor(next() * 900) - 50,
        y: Math.floor(next() * 600) - 50,
        w: 30 + Math.floor(next() * 140),
        h: 18,
      };
      const expected = placed.some((b) => boxesOverlap(box, b));
      expect(grid.overlaps(box)).toBe(expected);
      if (!expected) {
        grid.insert(box);
        placed.push(box);
      }
    }
    expect(grid.size).toBe(placed.length);
  });

  it("tests all 8 radial slots in fixed order S, N, E, W, SE, SW, NE, NW", () => {
    const grid = new SpatialHashGrid(LABEL_GRID_CELL_PX);
    const chosenSlots: string[] = [];
    // With sr=36 and sw=30, all 8 radial slots around (640, 400) are mutually
    // disjoint, so 9 consecutive placements must exhaust every slot in exact
    // RADIAL_SLOT_ORDER before the 9th is rejected.
    for (let i = 0; i < 9; i++) {
      const result = placeRadialLabel(grid, 640, 400, 36, 30, 18, 1280, 800, false);
      if (result) chosenSlots.push(result.slot);
    }
    expect(chosenSlots).toEqual([...RADIAL_SLOT_ORDER]);

    // For a small node (sr=6), blocking S, N, E, and W with external obstacles
    // must deterministically fall back to SE.
    const blockedGrid = new SpatialHashGrid(LABEL_GRID_CELL_PX);
    blockedGrid.insert({ x: 635, y: 410, w: 10, h: 20 }); // blocks S
    blockedGrid.insert({ x: 635, y: 370, w: 10, h: 20 }); // blocks N
    blockedGrid.insert({ x: 650, y: 395, w: 20, h: 10 }); // blocks E
    blockedGrid.insert({ x: 610, y: 395, w: 20, h: 10 }); // blocks W
    const diagonal = placeRadialLabel(blockedGrid, 640, 400, 6, 40, 18, 1280, 800, false);
    expect(diagonal).not.toBeNull();
    expect(diagonal!.slot).toBe("SE");
  });

  it("rejects slots that clip outside the viewport and picks an in-bounds slot", () => {
    const grid = new SpatialHashGrid(LABEL_GRID_CELL_PX);
    // Anchor near the bottom edge so S clips outside heightCss=800, N fits.
    const placed = placeRadialLabel(grid, 640, 792, 6, 80, 18, 1280, 800, false);
    expect(placed).not.toBeNull();
    expect(placed!.slot).toBe("N");
    expect(placed!.box.y).toBeGreaterThanOrEqual(0);
    expect(placed!.box.y + placed!.box.h).toBeLessThanOrEqual(800);
  });
});

describe("paintCodeGraph parity tests", () => {
  it("produces zero bounding-box overlaps among all non-priority placed labels", () => {
    const nodes = Array.from({ length: 120 }, (_, i) => ({
      id: `sym_${i}`,
      name: `handler_${i}`,
      community: `comm_${i % 4}`,
      degree: i === 0 ? 60 : 5 + (i % 15),
      x: 400 + Math.cos(i * 0.45) * (15 + (i % 25) * 8),
      y: 300 + Math.sin(i * 0.45) * (15 + (i % 25) * 8),
    }));
    const links = Array.from({ length: 60 }, (_, i) => ({
      source: `sym_${i + 1}`,
      target: "sym_0",
    }));
    const model = buildCodeGraphModel({ nodes, links }, 800, 560);

    const { ctx, labels } = createRecordingContext();
    paintCodeGraph(
      ctx,
      makeRequest(model, {
        selectedId: "sym_0",
        scale: 1.5,
        panX: 640 - model.nodes[0].x * 1.5,
        panY: 400 - model.nodes[0].y * 1.5,
      }),
    );

    const nonPriority = labels.filter((l) => !l.priority);
    expect(nonPriority.length).toBeGreaterThan(15);
    expect(countPairwiseOverlaps(nonPriority.map((l) => l.box))).toBe(0);
  });

  it("always places focused (selectedId) and hovered (hoveredId) labels with 600 priority font weight", () => {
    const nodes = Array.from({ length: 30 }, (_, i) => ({
      id: `n${i}`,
      name: `node_${i}`,
      degree: 10,
      // Stack nodes tightly around (400, 300) to force heavy label contention.
      x: 400 + (i % 3) * 2,
      y: 300 + Math.floor(i / 3) * 2,
    }));
    const model = buildCodeGraphModel({ nodes, links: [] }, 800, 560);

    // Even with showLabels: false, both selectedId and hoveredId must render with priority weight.
    const { ctx, labels } = createRecordingContext();
    paintCodeGraph(
      ctx,
      makeRequest(model, {
        selectedId: "n0",
        hoveredId: "n1",
        showLabels: false,
      }),
    );

    const selected = labels.find((l) => l.text === "node_0");
    const hovered = labels.find((l) => l.text === "node_1");
    expect(selected).toBeDefined();
    expect(selected!.priority).toBe(true);
    expect(hovered).toBeDefined();
    expect(hovered!.priority).toBe(true);
    expect(labels.length).toBe(2);
  });

  it("suppresses labels on globe nodes with depth <= GLOBE_LABEL_MIN_DEPTH and keeps front labels non-overlapping", () => {
    const nodes = Array.from({ length: 80 }, (_, i) => ({
      id: `g${i}`,
      name: `globe_sym_${i}`,
      community: `cap_${i % 5}`,
      degree: i === 0 ? 30 : 4 + (i % 10),
    }));
    const links = Array.from({ length: 25 }, (_, i) => ({
      source: `g${i + 1}`,
      target: "g0",
    }));
    const model = buildCodeGraphModel({ nodes, links }, 800, 560);
    const sphere = layoutOnSphere(model);
    const projection = projectOrthographic(sphere, {
      yaw: 0.4,
      pitch: 0.2,
      zoom: 1.5,
      cx: 640,
      cy: 400,
      radius: 300,
    });
    const globe: CodeGraphGlobeFrame = {
      projection,
      cx: 640,
      cy: 400,
      radius: 300 * 1.5,
    };

    const { ctx, labels } = createRecordingContext();
    paintCodeGraph(
      ctx,
      makeRequest(model, {
        globe,
        selectedId: null,
        showLabels: true,
      }),
    );

    const limbOrBackNames = new Set(
      model.nodes
        .filter((_, i) => projection[i].depth <= GLOBE_LABEL_MIN_DEPTH)
        .map((n) => n.label || n.name || n.id),
    );
    const placedTexts = labels.map((l) => l.text);
    for (const text of placedTexts) {
      expect(limbOrBackNames.has(text)).toBe(false);
    }

    // Globe cap captions ("cap_X · N") should be present and collision-checked
    // in the same grid as node labels.
    const capCaptions = labels.filter((l) => l.text.includes(" · "));
    expect(capCaptions.length).toBeGreaterThan(0);

    const nonPriority = labels.filter((l) => !l.priority);
    expect(countPairwiseOverlaps(nonPriority.map((l) => l.box))).toBe(0);
  });

  it("renders disambiguated labels verbatim and truncates only beyond 32 characters", () => {
    const longName = "very_long_disambiguated_symbol_name_exceeding_32_chars";
    const model = buildCodeGraphModel(
      {
        nodes: [
          { id: "a/mod.ts", name: "mod.ts", path: "src/alpha/mod.ts", kind: "file", degree: 10, x: 200, y: 200 },
          { id: "b/mod.ts", name: "mod.ts", path: "src/beta/mod.ts", kind: "file", degree: 10, x: 450, y: 200 },
          { id: "c/long", name: longName, path: "src/gamma/long.ts", kind: "symbol", degree: 10, x: 700, y: 200 },
        ],
        links: [],
      },
      800,
      560,
    );

    const { ctx, labels } = createRecordingContext();
    paintCodeGraph(ctx, makeRequest(model, { showLabels: true }));

    const texts = new Set(labels.map((l) => l.text));
    expect(texts.has("alpha/mod.ts")).toBe(true);
    expect(texts.has("beta/mod.ts")).toBe(true);
    expect(texts.has(longName.slice(0, 29) + "…")).toBe(true);
  });

  it("keeps flat community captions visible and prevents node labels from overlapping them", () => {
    const nodes = [
      ...Array.from({ length: 12 }, (_, i) => ({
        id: `a${i}`,
        name: `alpha_${i}`,
        community: "alpha",
        degree: 6,
      })),
      ...Array.from({ length: 12 }, (_, i) => ({
        id: `b${i}`,
        name: `beta_${i}`,
        community: "beta",
        degree: 6,
      })),
    ];
    const model = buildCodeGraphModel({ nodes, links: [] }, 800, 560);

    const { ctx, labels } = createRecordingContext();
    paintCodeGraph(ctx, makeRequest(model, { scale: 1.4, panX: 100, panY: 80 }));

    const communityCaptions = labels.filter((l) => l.text === "alpha · 12" || l.text === "beta · 12");
    expect(communityCaptions.length).toBe(2);
    expect(countPairwiseOverlaps(labels.map((l) => l.box))).toBe(0);
  });

  it("prioritizes Tier 1 direct callers over Tier 2 matches and Tier 3 background hubs and is deterministic", () => {
    // Place a hub at center, 1 direct caller (low degree/radius), 1 search match,
    // and 1 large background hub all at nearly the same coordinates so only a
    // limited candidate budget decides who wins.
    const model = buildCodeGraphModel(
      {
        nodes: [
          { id: "hub", name: "hub", degree: 20, x: 400, y: 300 },
          { id: "caller", name: "caller", degree: 2, x: 400, y: 340 },
          { id: "match", name: "match", degree: 8, x: 520, y: 340 },
          { id: "bg_hub", name: "bg_hub", degree: 50, x: 640, y: 340 },
        ],
        links: [{ source: "caller", target: "hub" }],
      },
      800,
      560,
    );

    const req = makeRequest(model, {
      selectedId: "hub",
      matchingIds: new Set(["match"]),
      maxLabelCandidates: 1,
    });

    const run1 = createRecordingContext();
    paintCodeGraph(run1.ctx, req);
    const run2 = createRecordingContext();
    paintCodeGraph(run2.ctx, req);

    // Deterministic across runs.
    expect(run1.labels).toEqual(run2.labels);

    // With budget=1 non-priority candidate, Tier 0 ("hub") and Tier 1 ("caller")
    // must win over Tier 2 ("match") and Tier 3 ("bg_hub").
    const placed = new Set(run1.labels.map((l) => l.text));
    expect(placed.has("hub")).toBe(true);
    expect(placed.has("caller")).toBe(true);
    expect(placed.has("match")).toBe(false);
    expect(placed.has("bg_hub")).toBe(false);
  });
});
