#!/usr/bin/env python3
"""
Repeatable Bun + Playwright headless Chromium benchmark for the code-map
Canvas2D renderer (`rust/devmap-query/assets/code-map/src/codeGraphRenderer.ts`).

Benchmarks 25 panning frames at 1280x800 across:
  - devcouncil_5k_flat (5,000 symbols, 9,463 links; real payload via --payload or repo-derived)
  - devcouncil_5k_globe (5,000 symbols, 9,463 links, orthographic globe projection)
  - synthetic_1k_flat (1,000 symbols, 1,900 links)
  - synthetic_5k_flat (5,000 symbols, 9,500 links)
  - synthetic_20k_flat (20,000 symbols, 38,000 links)
  - synthetic_100k_flat (100,000 symbols, 190,000 links)

Compares the current batched `paintCodeGraph` against an unbatched reference
snapshot, reporting median ms, p95 ms, FPS, speedup, and JS heap MB.
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path
from playwright.sync_api import sync_playwright

REPO_ROOT = Path(__file__).resolve().parent.parent
CODE_MAP_SRC = REPO_ROOT / "rust" / "devmap-query" / "assets" / "code-map" / "src"

HARNESS_TS = r"""
import {
  DEFAULT_CODE_GRAPH_THEME,
  GLOBE_LABEL_MIN_DEPTH,
  getCodeGraphColor,
  paintCodeGraph,
  type CodeGraphGlobeFrame,
  type CodeGraphPaintRequest,
  type CodeGraphTheme,
} from "__CODE_MAP_SRC__/codeGraphRenderer.ts";
import { buildCodeGraphModel, nodeCommunity, type CodeGraphModel, type LaidOutNode } from "__CODE_MAP_SRC__/graphPayload.ts";
import { isUndirectedGraphLink } from "__CODE_MAP_SRC__/graphNavigation.ts";
import { layoutOnSphere, projectOrthographic, type ProjectedPoint } from "__CODE_MAP_SRC__/globeLayout.ts";
import type { GraphVizLink, GraphVizNode } from "__CODE_MAP_SRC__/types.ts";

// Unbatched baseline snapshot for direct A/B comparison in the same browser session.
function paintCodeGraphUnbatched(ctx: CanvasRenderingContext2D, req: CodeGraphPaintRequest): void {
  const { model, widthCss, heightCss, theme } = req;
  const globe = req.globe ?? null;
  const proj = globe?.projection ?? null;
  const panX = globe ? 0 : req.panX, panY = globe ? 0 : req.panY, scale = globe ? 1 : req.scale;
  const left = -panX / scale, right = (widthCss - panX) / scale;
  const top = -panY / scale, bottom = (heightCss - panY) / scale;
  const outside = (minX: number, minY: number, maxX: number, maxY: number) =>
    maxX < left || minX > right || maxY < top || minY > bottom;
  const nx = (i: number) => proj ? proj[i].x : model.nodes[i].x;
  const ny = (i: number) => proj ? proj[i].y : model.nodes[i].y;
  const isFront = (i: number) => !proj || proj[i].front;
  const nr = (i: number) => proj ? model.nodes[i].radius * (proj[i].front ? 0.7 + 0.3 * proj[i].depth : 0.6) : model.nodes[i].radius;
  const flagColor = (node: LaidOutNode, t: CodeGraphTheme): string | null => {
    const flags = node.flags ?? [];
    if (flags.some((f) => f.flag === "dead")) return t.dead;
    if (flags.some((f) => f.flag === "unwired")) return t.unwired;
    if (flags.some((f) => f.flag === "entry") || node.entry) return t.entry;
    if (flags.some((f) => f.flag === "boundary_hub") || node.boundary_hub) return t.boundary ?? t.selection;
    return null;
  };
  ctx.save();
  if (theme.background) { ctx.fillStyle = theme.background; ctx.fillRect(0, 0, widthCss, heightCss); }
  else ctx.clearRect(0, 0, widthCss, heightCss);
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
  const emphasized = (node: LaidOutNode) => req.traceIds ? req.traceIds.has(node.id) : focus ? neighbors.has(node.id) :
    (!req.activeCommunity || nodeCommunity(node) === req.activeCommunity) && (!req.matchingIds || req.matchingIds.has(node.id));
  const occupied: Array<{ x: number; y: number; w: number; h: number }> = [];
  const label = (text: string, x: number, y: number, priority = false) => {
    const short = text.length > 32 ? text.slice(0, 29) + "…" : text;
    const w = short.length * 6.7 / scale + 10 / scale, h = 18 / scale;
    const box = { x: x - w / 2, y, w, h };
    if (!priority && occupied.some(b => box.x < b.x + b.w && box.x + w > b.x && y < b.y + b.h && y + h > b.y)) return;
    occupied.push(box);
    ctx.fillStyle = theme.background || theme.plate;
    ctx.fillRect(box.x, y, w, h);
    ctx.fillStyle = theme.label;
    ctx.font = `${priority ? "600 " : ""}${11 / scale}px ui-monospace, monospace`;
    ctx.textAlign = "center";
    ctx.textBaseline = "top";
    ctx.fillText(short, x, y + 3 / scale);
  };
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
      if (radius * scale > 28 && occupied.length < 40 && y - radius >= top && y - radius <= bottom) label(`${group.label} · ${group.shown}`, x, y - radius - 26 / scale);
    }
  }
  ctx.globalAlpha = 1;
  const paintNode = (i: number) => {
    const node = model.nodes[i];
    if (req.visibleIds && !req.visibleIds.has(node.id)) return;
    const x = nx(i), y = ny(i), r = nr(i);
    const pad = r + 6 / scale;
    if (outside(x - pad, y - pad, x + pad, y + pad)) return;
    const selected = req.selectedId === node.id, hovered = req.hoveredId === node.id;
    const color = getCodeGraphColor(node, req.light, req.colorFor);
    const front = isFront(i);
    const lit = emphasized(node);
    ctx.globalAlpha = front ? (lit ? 1 : 0.16) : (lit ? 0.18 : 0.09);
    if (selected || hovered) {
      ctx.beginPath(); ctx.arc(x, y, r + 5 / scale, 0, Math.PI * 2); ctx.fillStyle = color + "30"; ctx.fill();
    }
    ctx.beginPath(); ctx.arc(x, y, r, 0, Math.PI * 2); ctx.fillStyle = color; ctx.fill();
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
      const a = model.nodes[link.sourceIndex], b = model.nodes[link.targetIndex];
      if (!a || !b) continue;
      if (req.visibleIds && (!req.visibleIds.has(a.id) || !req.visibleIds.has(b.id))) continue;
      const ax = nx(link.sourceIndex), ay = ny(link.sourceIndex), bx = nx(link.targetIndex), by = ny(link.targetIndex);
      const pad = 8 / scale;
      if (outside(Math.min(ax, bx) - pad, Math.min(ay, by) - pad, Math.max(ax, bx) + pad, Math.max(ay, by) + pad)) continue;
      const active = req.traceEdges ? req.traceEdges.has(linkIndex) : focus === a.id || focus === b.id;
      const bothFront = isFront(link.sourceIndex) && isFront(link.targetIndex);
      if (globe && !bothFront && !active) continue;
      const visible = emphasized(a) && emphasized(b);
      ctx.globalAlpha = (active ? 0.9 : (visible ? overviewAlpha : 0.025)) * (bothFront ? 1 : 0.3);
      ctx.beginPath(); ctx.moveTo(ax, ay); ctx.lineTo(bx, by);
      ctx.strokeStyle = active ? getCodeGraphColor(a, req.light, req.colorFor) : theme.linkMuted;
      ctx.lineWidth = (active ? 1.7 : 0.7) / scale;
      ctx.stroke();
      if (active && !isUndirectedGraphLink(link)) {
        const angle = Math.atan2(by - ay, bx - ax);
        const tipX = bx - Math.cos(angle) * (nr(link.targetIndex) + 2 / scale);
        const tipY = by - Math.sin(angle) * (nr(link.targetIndex) + 2 / scale);
        ctx.beginPath();
        ctx.moveTo(tipX - Math.cos(angle - 0.5) * 6 / scale, tipY - Math.sin(angle - 0.5) * 6 / scale);
        ctx.lineTo(tipX, tipY);
        ctx.lineTo(tipX - Math.cos(angle + 0.5) * 6 / scale, tipY - Math.sin(angle + 0.5) * 6 / scale);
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
      const key = nodeCommunity(node);
      const cap = caps.get(key) ?? { n: 0, front: 0, x: 0, y: 0 };
      cap.n++;
      if (proj[i].depth > GLOBE_LABEL_MIN_DEPTH) { cap.front++; cap.x += proj[i].x; cap.y += proj[i].y; }
      caps.set(key, cap);
    }
    const ordered = model.communities.filter(g => caps.has(g.name)).sort((a, b) => (caps.get(b.name)?.n ?? 0) - (caps.get(a.name)?.n ?? 0));
    for (const group of ordered.slice(0, 24)) {
      const cap = caps.get(group.name);
      if (!cap || cap.front === 0 || cap.front * 2 < cap.n) continue;
      label(`${group.label} · ${cap.n}`, cap.x / cap.front, cap.y / cap.front - 9);
    }
  }
  const candidates: LaidOutNode[] = [];
  const index = new Map<string, number>();
  for (let i = 0; i < model.nodes.length; i++) {
    const n = model.nodes[i];
    if (proj && proj[i].depth <= GLOBE_LABEL_MIN_DEPTH) continue;
    const x = nx(i) * scale + panX, y = ny(i) * scale + panY;
    if (x >= 0 && x <= widthCss && y >= 0 && y <= heightCss &&
      (n.id === focus || n.id === req.hoveredId ||
      (req.showLabels !== false && emphasized(n) && (Boolean(focus) || model.nodes.length <= 40 || scale >= 1.8 || n.radius >= 6)))) {
      candidates.push(n); index.set(n.id, i);
    }
  }
  candidates.sort((a, b) => Number(b.id === focus) - Number(a.id === focus) || b.radius - a.radius);
  for (const node of candidates.slice(0, 80)) {
    const i = index.get(node.id) ?? 0;
    label(node.label || node.name || node.id, nx(i), ny(i) + nr(i) + 5 / scale, node.id === focus || node.id === req.selectedId);
  }
  ctx.restore();
}

function mulberry32(seed: number) {
  let a = seed >>> 0;
  return () => {
    a |= 0; a = (a + 0x6d2b79f5) | 0;
    let t = Math.imul(a ^ (a >>> 15), 1 | a);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

function makeSyntheticModel(nodeCount: number, linkCount: number, seed = 42): CodeGraphModel {
  const rand = mulberry32(seed);
  const langs = ["rust", "go", "typescript", "python", "javascript", "shell"];
  const communities = [
    "rust/devmap-query", "rust/devmap-store", "rust/devmap-resolve", "rust/devmap-extract",
    "rust/devmap-analyze", "rust/devmap-cli", "rust/devmap-serve", "rust/dc-verify",
    "backend/go_orchestrator/devcouncil", "backend/go_orchestrator/policy",
    "backend/go_orchestrator/gate", "backend/go_orchestrator/repomap",
    "scripts", "benchmarks", "rust/devmap-query/assets/code-map", "rust/dc-grep",
  ];
  const nodes: LaidOutNode[] = new Array(nodeCount);
  const commCount = communities.length;
  const cols = Math.ceil(Math.sqrt(commCount));
  const spacingX = 1100 / cols;
  const spacingY = 700 / Math.ceil(commCount / cols);
  const commStats = communities.map((name, idx) => ({
    name,
    label: name.split("/").pop() || name,
    count: 0,
    shown: 0,
    colorIndex: idx,
    cx: 90 + (idx % cols) * spacingX + spacingX * 0.45,
    cy: 70 + Math.floor(idx / cols) * spacingY + spacingY * 0.45,
    maxR: 0,
  }));

  for (let i = 0; i < nodeCount; i++) {
    const ci = Math.floor(rand() * commCount);
    const c = commStats[ci];
    const angle = rand() * Math.PI * 2;
    const dist = Math.sqrt(rand()) * Math.min(spacingX, spacingY) * 0.42;
    const x = c.cx + Math.cos(angle) * dist;
    const y = c.cy + Math.sin(angle) * dist;
    const deg = Math.floor(Math.pow(rand(), 4) * 24) + 1;
    const radius = Math.min(9, 2.2 + Math.sqrt(deg) * 0.9);
    const lang = langs[(ci + Math.floor(rand() * 2)) % langs.length];
    const flagRoll = rand();
    const flags =
      flagRoll < 0.03 ? [{ flag: "dead" }] :
      flagRoll < 0.05 ? [{ flag: "unwired" }] :
      flagRoll < 0.07 ? [{ flag: "entry" }] :
      flagRoll < 0.09 ? [{ flag: "boundary_hub" }] : undefined;
    c.count++;
    c.shown++;
    if (dist + radius > c.maxR) c.maxR = dist + radius;
    nodes[i] = {
      id: `sym_${i}`,
      name: `symbol_${i}`,
      label: `symbol_${i}`,
      path: `${c.name}/mod_${i % 40}.${lang === "rust" ? "rs" : lang === "go" ? "go" : lang === "typescript" ? "ts" : "py"}`,
      community: c.name,
      language: lang,
      degree: deg,
      flags,
      x,
      y,
      radius,
      colorIndex: ci,
    };
  }

  const links: Array<GraphVizLink & { sourceIndex: number; targetIndex: number }> = new Array(linkCount);
  for (let i = 0; i < linkCount; i++) {
    const si = Math.floor(rand() * nodeCount);
    // 75% intra-community locality, 25% cross-community
    let ti = rand() < 0.75
      ? (si + 1 + Math.floor(rand() * Math.max(2, Math.min(60, nodeCount - 1)))) % nodeCount
      : Math.floor(rand() * nodeCount);
    if (ti === si) ti = (si + 1) % nodeCount;
    links[i] = {
      source: nodes[si].id,
      target: nodes[ti].id,
      sourceIndex: si,
      targetIndex: ti,
      kind: i % 11 === 0 ? "co_changed" : "calls",
    };
  }

  return {
    nodes,
    links,
    communities: commStats.map((c) => ({
      name: c.name,
      label: c.label,
      count: c.count,
      shown: c.shown,
      colorIndex: c.colorIndex,
      bounds: c.shown >= 2 ? { x: c.cx, y: c.cy, radius: c.maxR } : null,
    })),
    counts: { nodes_shown: nodeCount, nodes_total: nodeCount, nodes_truncated: false, links_shown: linkCount, links_total: linkCount },
    level: "symbol",
    generationId: "bench",
    warnings: [],
  };
}

function percentile(sorted: number[], p: number): number {
  const idx = Math.min(sorted.length - 1, Math.floor((sorted.length - 1) * p));
  return sorted[idx];
}

(window as unknown as Record<string, unknown>).__runBench = async (opts: {
  name: string;
  nodes: number;
  links: number;
  globe: boolean;
  frames: number;
  payload?: unknown;
  renderFocusForScreenshot?: boolean;
}) => {
  const canvas = document.getElementById("c") as HTMLCanvasElement;
  const ctx = canvas.getContext("2d")!;
  const widthCss = 1280;
  const heightCss = 800;
  canvas.width = widthCss;
  canvas.height = heightCss;
  const theme: CodeGraphTheme = { ...DEFAULT_CODE_GRAPH_THEME, background: "#0f141d" };

  const model: CodeGraphModel = opts.payload
    ? buildCodeGraphModel(opts.payload, 1280, 800)
    : makeSyntheticModel(opts.nodes, opts.links, 42 + opts.nodes);

  const unitPoints = opts.globe ? layoutOnSphere(model) : null;
  const projScratch: ProjectedPoint[] = [];

  const nextFrame = () => new Promise<void>((resolve) => requestAnimationFrame(() => resolve()));

  const measure = async (fn: typeof paintCodeGraph) => {
    const times: number[] = [];
    const warmup = 5;
    const total = warmup + opts.frames;
    for (let f = 0; f < total; f++) {
      await nextFrame();
      let globe: CodeGraphGlobeFrame | null = null;
      if (unitPoints) {
        const yaw = 0.25 + f * 0.06;
        const pitch = 0.15 + Math.sin(f * 0.2) * 0.08;
        const projection = projectOrthographic(
          unitPoints,
          { yaw, pitch, zoom: 1, cx: widthCss / 2, cy: heightCss / 2, radius: 340 },
          projScratch,
        );
        globe = { projection, cx: widthCss / 2, cy: heightCss / 2, radius: 340 };
      }
      const req: CodeGraphPaintRequest = {
        model,
        widthCss,
        heightCss,
        panX: opts.globe ? 0 : -40 + f * 8,
        panY: opts.globe ? 0 : -20 + Math.sin(f * 0.3) * 18,
        scale: 1,
        selectedId: null,
        hoveredId: null,
        theme,
        showLabels: true,
        globe,
      };
      const t0 = performance.now();
      fn(ctx, req);
      const t1 = performance.now();
      if (f >= warmup) times.push(t1 - t0);
    }
    times.sort((a, b) => a - b);
    const med = percentile(times, 0.5);
    const p95 = percentile(times, 0.95);
    const mem = (performance as unknown as { memory?: { usedJSHeapSize: number } }).memory;
    const heapMb = mem ? mem.usedJSHeapSize / (1024 * 1024) : 0;
    return { medianMs: med, p95Ms: p95, fps: 1000 / Math.max(0.01, med), heapMb };
  };

  const unbatched = await measure(paintCodeGraphUnbatched);
  const batched = await measure(paintCodeGraph);

  if (opts.renderFocusForScreenshot) {
    // Paint a clear hero frame with a selected node so screenshots show halos, active edges, arrowheads, and labels.
    const focusNode = model.nodes[0];
    let globe: CodeGraphGlobeFrame | null = null;
    if (unitPoints) {
      const projection = projectOrthographic(
        unitPoints,
        { yaw: 0.4, pitch: 0.2, zoom: 1, cx: widthCss / 2, cy: heightCss / 2, radius: 340 },
        projScratch,
      );
      globe = { projection, cx: widthCss / 2, cy: heightCss / 2, radius: 340 };
    }
    paintCodeGraph(ctx, {
      model,
      widthCss,
      heightCss,
      panX: 40,
      panY: 30,
      scale: 1,
      selectedId: focusNode?.id ?? null,
      hoveredId: null,
      theme,
      showLabels: true,
      globe,
    });
  }

  return {
    name: opts.name,
    nodes: model.nodes.length,
    links: model.links.length,
    unbatched,
    batched,
    speedup: unbatched.medianMs / Math.max(0.01, batched.medianMs),
  };
};
"""


def find_bun() -> str:
    bun = shutil.which("bun")
    if not bun:
        raise RuntimeError("bun executable not found on PATH")
    return bun


def build_harness(tmp_dir: Path) -> Path:
    entry = tmp_dir / "harness.ts"
    bundle = tmp_dir / "harness.js"
    entry.write_text(HARNESS_TS.replace("__CODE_MAP_SRC__", str(CODE_MAP_SRC)), encoding="utf-8")
    subprocess.run(
        [find_bun(), "build", str(entry), "--target=browser", "--format=iife", f"--outfile={bundle}"],
        check=True,
        capture_output=True,
        text=True,
    )
    return bundle


def main() -> int:
    parser = argparse.ArgumentParser(description="Benchmark Canvas2D code-map renderer in headless Chromium.")
    parser.add_argument("--frames", type=int, default=25, help="Measured panning frames per scenario (default: 25)")
    parser.add_argument("--payload", type=Path, default=None, help="Optional real devmap viz JSON payload for 5k graph")
    parser.add_argument("--screenshot-dir", type=Path, default=None, help="Optional directory to save 5k flat/globe screenshots")
    parser.add_argument("--json-out", type=Path, default=None, help="Optional JSON output path")
    args = parser.parse_args()

    payload_data = None
    if args.payload:
        payload_data = json.loads(args.payload.read_text(encoding="utf-8"))

    scenarios = [
        {"name": "devcouncil_5k_flat", "nodes": 5000, "links": 9463, "globe": False, "use_payload": True, "shot": True},
        {"name": "devcouncil_5k_globe", "nodes": 5000, "links": 9463, "globe": True, "use_payload": True, "shot": True},
        {"name": "synthetic_1k_flat", "nodes": 1000, "links": 1900, "globe": False, "use_payload": False, "shot": False},
        {"name": "synthetic_5k_flat", "nodes": 5000, "links": 9500, "globe": False, "use_payload": False, "shot": False},
        {"name": "synthetic_20k_flat", "nodes": 20000, "links": 38000, "globe": False, "use_payload": False, "shot": False},
        {"name": "synthetic_100k_flat", "nodes": 100000, "links": 190000, "globe": False, "use_payload": False, "shot": False},
    ]

    with tempfile.TemporaryDirectory(prefix="code-map-bench-") as tmp:
        tmp_path = Path(tmp)
        bundle = build_harness(tmp_path)
        html = tmp_path / "index.html"
        html.write_text(
            f"<!doctype html><html><body style='margin:0;background:#0f141d;overflow:hidden'>"
            f"<canvas id='c' style='width:1280px;height:800px;display:block'></canvas>"
            f"<script>{bundle.read_text(encoding='utf-8')}</script></body></html>",
            encoding="utf-8",
        )

        results = []
        with sync_playwright() as p:
            browser = p.chromium.launch(
                headless=True,
                args=["--no-sandbox", "--enable-precise-memory-info"],
            )
            page = browser.new_page(viewport={"width": 1280, "height": 800})
            page.goto(html.as_uri())

            for sc in scenarios:
                res = page.evaluate(
                    "opts => window.__runBench(opts)",
                    {
                        "name": sc["name"],
                        "nodes": sc["nodes"],
                        "links": sc["links"],
                        "globe": sc["globe"],
                        "frames": args.frames,
                        "payload": payload_data if sc["use_payload"] else None,
                        "renderFocusForScreenshot": bool(args.screenshot_dir and sc["shot"]),
                    },
                )
                results.append(res)
                if args.screenshot_dir and sc["shot"]:
                    args.screenshot_dir.mkdir(parents=True, exist_ok=True)
                    page.screenshot(path=str(args.screenshot_dir / f"{sc['name']}.png"))
            browser.close()

    header = f"{'Scenario':<22} | {'Unbatched med/p95 (FPS)':<26} | {'Batched med/p95 (FPS)':<26} | {'Speedup':>7} | {'Heap MB':>7}"
    print(header)
    print("-" * len(header))
    for r in results:
        u = r["unbatched"]
        b = r["batched"]
        u_str = f"{u['medianMs']:.2f}/{u['p95Ms']:.2f}ms ({u['fps']:.1f})"
        b_str = f"{b['medianMs']:.2f}/{b['p95Ms']:.2f}ms ({b['fps']:.1f})"
        print(f"{r['name']:<22} | {u_str:<26} | {b_str:<26} | {r['speedup']:>6.2f}x | {b['heapMb']:>7.1f}")

    if args.json_out:
        args.json_out.write_text(json.dumps(results, indent=2), encoding="utf-8")

    # Verify batched renderer beats unbatched on all scenarios and hits <= 9.0 ms on 5k flat.
    failed = []
    for r in results:
        if r["batched"]["medianMs"] >= r["unbatched"]["medianMs"]:
            failed.append(f"{r['name']}: batched ({r['batched']['medianMs']:.2f}ms) did not beat unbatched ({r['unbatched']['medianMs']:.2f}ms)")
        if r["name"] == "devcouncil_5k_flat" and r["batched"]["medianMs"] > 9.0:
            failed.append(f"devcouncil_5k_flat: batched median {r['batched']['medianMs']:.2f}ms exceeded 9.0ms target")
        if r["name"] == "synthetic_20k_flat" and r["batched"]["medianMs"] > 16.6:
            failed.append(f"synthetic_20k_flat: batched median {r['batched']['medianMs']:.2f}ms exceeded 16.6ms (60 FPS) target")

    if failed:
        print("\nBENCHMARK ASSERTIONS FAILED:", file=sys.stderr)
        for msg in failed:
            print(f"  - {msg}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
