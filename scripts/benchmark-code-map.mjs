#!/usr/bin/env node
/**
 * Repeatable Chromium benchmark & browser parity harness for the code-map
 * WebGL2 instanced SDF renderer and batched Canvas2D fallback.
 *
 * Zero external npm dependencies: bundles the harness with Bun, serves it on
 * localhost, and drives headless Chromium via CDP over Node's built-in WebSocket.
 *
 * Usage:
 *   node scripts/benchmark-code-map.mjs [--screenshots /tmp]
 */

import { execFileSync, spawn } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import http from "node:http";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const screenshotIdx = process.argv.indexOf("--screenshots");
const screenshotDir = screenshotIdx >= 0 ? process.argv[screenshotIdx + 1] : null;

const CHROME_CANDIDATES = [
  process.env.CHROME_BIN,
  "/usr/bin/google-chrome",
  "/usr/bin/chromium",
  "/usr/bin/chromium-browser",
].filter(Boolean);

function findChrome() {
  for (const bin of CHROME_CANDIDATES) {
    try {
      execFileSync(bin, ["--version"], { stdio: "ignore" });
      return bin;
    } catch {}
  }
  throw new Error("Could not find Chrome/Chromium binary (set CHROME_BIN)");
}

const HARNESS_TS = `
import {
  DEFAULT_CODE_GRAPH_THEME,
  hitTestCodeGraph,
  paintCodeGraph,
} from ${JSON.stringify(join(root, "rust/devmap-query/assets/code-map/src/codeGraphRenderer.ts"))};
import {
  buildCodeGraphModel,
  CODE_GRAPH_LAYOUT_HEIGHT,
  CODE_GRAPH_LAYOUT_WIDTH,
} from ${JSON.stringify(join(root, "rust/devmap-query/assets/code-map/src/graphPayload.ts"))};
import { layoutOnSphere, projectOrthographic } from ${JSON.stringify(join(root, "rust/devmap-query/assets/code-map/src/globeLayout.ts"))};
import {
  createCodeGraphRenderer,
  WEBGL_EDGE_BYTES_PER_INSTANCE,
  WEBGL_NODE_BYTES_PER_INSTANCE,
} from ${JSON.stringify(join(root, "rust/devmap-query/assets/code-map/src/webglCodeGraphRenderer.ts"))};

const LANGS = ["rust", "typescript", "python", "go", "shell", "svelte"];
const COMMUNITIES = Array.from({ length: 16 }, (_, i) => "area_" + i);

function seededRand(seed: number) {
  let s = seed >>> 0;
  return () => {
    s = (s * 1664525 + 1013904223) >>> 0;
    return s / 4294967296;
  };
}

function makeSyntheticPayload(nodeCount: number, edgeCount: number, seed = 42) {
  const rand = seededRand(seed);
  const nodes = new Array(nodeCount);
  for (let i = 0; i < nodeCount; i++) {
    const com = COMMUNITIES[i % COMMUNITIES.length];
    const lang = LANGS[i % LANGS.length];
    const cx = ((i % 4) + 0.5) * (CODE_GRAPH_LAYOUT_WIDTH / 4);
    const cy = (Math.floor((i % 16) / 4) + 0.5) * (CODE_GRAPH_LAYOUT_HEIGHT / 4);
    const angle = rand() * Math.PI * 2;
    const dist = Math.sqrt(rand()) * 110;
    nodes[i] = {
      id: com + "/mod_" + (i % 100) + ".rs::sym_" + i,
      name: "sym_" + i,
      kind: "function",
      path: com + "/mod_" + (i % 100) + ".rs",
      language: lang,
      community: com,
      x: cx + Math.cos(angle) * dist,
      y: cy + Math.sin(angle) * dist,
      degree: 1 + Math.floor(rand() * 12),
      flags: i % 37 === 0 ? [{ flag: "entry" }] : i % 53 === 0 ? [{ flag: "dead" }] : undefined,
    };
  }
  const links = new Array(edgeCount);
  for (let i = 0; i < edgeCount; i++) {
    const a = i % nodeCount;
    const b = (a + 1 + Math.floor(rand() * Math.min(40, nodeCount - 1))) % nodeCount;
    links[i] = { source: nodes[a].id, target: nodes[b].id, kind: i % 11 === 0 ? "neighbor" : "calls" };
  }
  return { level: "symbol", nodes, links };
}

function makeSyntheticModel(nodeCount: number, edgeCount: number, seed = 42) {
  const rand = seededRand(seed);
  const nodes = new Array(nodeCount);
  const comBuckets = new Map<string, number>();
  for (let i = 0; i < nodeCount; i++) {
    const com = COMMUNITIES[i % COMMUNITIES.length];
    const lang = LANGS[i % LANGS.length];
    const cx = ((i % 4) + 0.5) * (CODE_GRAPH_LAYOUT_WIDTH / 4);
    const cy = (Math.floor((i % 16) / 4) + 0.5) * (CODE_GRAPH_LAYOUT_HEIGHT / 4);
    const angle = rand() * Math.PI * 2;
    const dist = Math.sqrt(rand()) * 110;
    const degree = 1 + Math.floor(rand() * 12);
    comBuckets.set(com, (comBuckets.get(com) ?? 0) + 1);
    nodes[i] = {
      id: com + "/mod_" + (i % 100) + ".rs::sym_" + i,
      name: "sym_" + i,
      label: "sym_" + i,
      kind: "function",
      path: com + "/mod_" + (i % 100) + ".rs",
      language: lang,
      community: com,
      x: cx + Math.cos(angle) * dist,
      y: cy + Math.sin(angle) * dist,
      radius: 2.5 + Math.min(5, Math.sqrt(degree)),
      colorIndex: i % COMMUNITIES.length,
      degree,
      flags: i % 37 === 0 ? [{ flag: "entry" }] : i % 53 === 0 ? [{ flag: "dead" }] : undefined,
    };
  }
  const links = new Array(edgeCount);
  for (let i = 0; i < edgeCount; i++) {
    const si = i % nodeCount;
    const ti = (si + 1 + Math.floor(rand() * Math.min(40, nodeCount - 1))) % nodeCount;
    links[i] = {
      source: nodes[si].id,
      target: nodes[ti].id,
      sourceIndex: si,
      targetIndex: ti,
      kind: i % 11 === 0 ? "neighbor" : "calls",
    };
  }
  const communities = COMMUNITIES.map((name, idx) => ({
    name,
    label: name,
    count: comBuckets.get(name) ?? 0,
    shown: comBuckets.get(name) ?? 0,
    colorIndex: idx,
    bounds: {
      x: ((idx % 4) + 0.5) * (CODE_GRAPH_LAYOUT_WIDTH / 4),
      y: (Math.floor(idx / 4) + 0.5) * (CODE_GRAPH_LAYOUT_HEIGHT / 4),
      radius: 115,
    },
  }));
  return { nodes, links, communities, counts: null, level: "symbol", generationId: null, warnings: [] };
}

function percentile(sorted: number[], p: number) {
  const idx = Math.min(sorted.length - 1, Math.floor((p / 100) * sorted.length));
  return sorted[idx];
}

function jsHeapMB() {
  const mem = (performance as unknown as { memory?: { usedJSHeapSize: number } }).memory;
  return mem ? +(mem.usedJSHeapSize / (1024 * 1024)).toFixed(2) : null;
}

const theme = { ...DEFAULT_CODE_GRAPH_THEME, background: "#131822" };

async function runBenchmarkCase(
  label: string,
  nodeCount: number,
  edgeCount: number,
  globe: boolean,
  backendKind: "baseline2d" | "auto" | "webgl2",
  frames = 25,
) {
  const model = makeSyntheticModel(nodeCount, edgeCount, nodeCount + edgeCount);
  const unit = globe ? layoutOnSphere(model) : [];
  const scratch: ReturnType<typeof projectOrthographic> = [];

  const glCanvas = document.getElementById("gl") as HTMLCanvasElement;
  const overlay = document.getElementById("overlay") as HTMLCanvasElement;
  const W = 1280, H = 800;

  let renderer: ReturnType<typeof createCodeGraphRenderer> | null = null;
  let ctx2d: CanvasRenderingContext2D | null = null;
  if (backendKind === "baseline2d") {
    glCanvas.style.visibility = "hidden";
    overlay.width = W;
    overlay.height = H;
    ctx2d = overlay.getContext("2d")!;
  } else {
    renderer = createCodeGraphRenderer({
      glCanvas,
      overlayCanvas: overlay,
      mode: backendKind === "webgl2" ? "webgl2" : "auto",
      allowSoftwareWebGL: backendKind === "webgl2",
    });
  }

  const paintOne = (f: number) => {
    const req = {
      model,
      widthCss: W,
      heightCss: H,
      panX: -40 + f * 6,
      panY: -20 + f * 3,
      scale: 0.9 + f * 0.004,
      selectedId: model.nodes[0]?.id ?? null,
      hoveredId: null,
      showLabels: true,
      theme,
      globe: globe
        ? {
            projection: projectOrthographic(
              unit,
              { yaw: f * 0.05, pitch: 0.15, zoom: 1, cx: W / 2, cy: H / 2, radius: 340 },
              scratch,
            ),
            cx: W / 2,
            cy: H / 2,
            radius: 340,
          }
        : null,
    };
    if (backendKind === "baseline2d" && ctx2d) {
      ctx2d.setTransform(1, 0, 0, 1, 0, 0);
      paintCodeGraph(ctx2d, req);
    } else if (renderer) {
      renderer.paint(req, 1);
    }
  };

  // Warmup
  paintOne(0);
  await new Promise((r) => requestAnimationFrame(r));
  paintOne(1);
  await new Promise((r) => requestAnimationFrame(r));

  const times: number[] = [];
  const flush2d = overlay.getContext("2d");
  for (let f = 0; f < frames; f++) {
    const t0 = performance.now();
    paintOne(f + 2);
    // Force command-buffer flush so rasterization time is included in frame measurement
    if (backendKind !== "webgl2" && flush2d) flush2d.getImageData(0, 0, 1, 1);
    times.push(performance.now() - t0);
    await new Promise((r) => requestAnimationFrame(r));
  }
  times.sort((a, b) => a - b);
  const medianMs = +percentile(times, 50).toFixed(2);
  const p95Ms = +percentile(times, 95).toFixed(2);
  const fps = +(1000 / Math.max(0.01, medianMs)).toFixed(1);
  const stats = renderer?.getStats() ?? null;
  renderer?.destroy();

  return {
    label,
    nodeCount,
    edgeCount,
    globe,
    requested: backendKind,
    actualBackend: stats?.backend ?? "baseline2d",
    softwareWebGL: stats?.softwareWebGL ?? null,
    rendererInfo: stats?.rendererInfo ?? "",
    medianMs,
    p95Ms,
    fps,
    heapMB: jsHeapMB(),
    gpuBytes: stats?.gpuBytes ?? 0,
    geometryUploads: stats?.geometryUploads ?? 0,
    stateUploads: stats?.stateUploads ?? 0,
  };
}

async function runParityTests() {
  const payload = makeSyntheticPayload(120, 260, 777);
  const model = buildCodeGraphModel(payload, CODE_GRAPH_LAYOUT_WIDTH, CODE_GRAPH_LAYOUT_HEIGHT);
  const unit = layoutOnSphere(model);
  const W = 1280, H = 800;
  const visibleIds = new Set(model.nodes.slice(0, 90).map((n) => n.id));
  const traceIds = new Set(model.nodes.slice(0, 12).map((n) => n.id));
  const traceEdges = new Set([0, 1, 2, 3, 4]);

  const flatReq = {
    model, widthCss: W, heightCss: H, panX: 40, panY: 20, scale: 0.95,
    selectedId: model.nodes[0].id, hoveredId: model.nodes[5].id,
    visibleIds, traceIds, traceEdges, activeCommunity: "area_0",
    showLabels: true, theme, globe: null,
  };
  const globeFrame = {
    projection: projectOrthographic(unit, { yaw: 0.3, pitch: 0.1, zoom: 1, cx: W / 2, cy: H / 2, radius: 340 }),
    cx: W / 2, cy: H / 2, radius: 340,
  };

  // Hit-test parity
  const n0 = model.nodes[0];
  const flatHit = hitTestCodeGraph(model, n0.x * 0.95 + 40, n0.y * 0.95 + 20, 40, 20, 0.95, visibleIds);
  const hiddenNode = model.nodes[110];
  const hiddenHit = hitTestCodeGraph(model, hiddenNode.x * 0.95 + 40, hiddenNode.y * 0.95 + 20, 40, 20, 0.95, visibleIds);
  const frontIdx = globeFrame.projection.findIndex((p, i) => p.front && visibleIds.has(model.nodes[i].id));
  const globeHit = hitTestCodeGraph(model, globeFrame.projection[frontIdx].x, globeFrame.projection[frontIdx].y, 0, 0, 1, visibleIds, globeFrame);

  // WebGL2 render + context loss recovery
  const glCanvas = document.getElementById("gl") as HTMLCanvasElement;
  const overlay = document.getElementById("overlay") as HTMLCanvasElement;
  const renderer = createCodeGraphRenderer({
    glCanvas, overlayCanvas: overlay, mode: "webgl2", allowSoftwareWebGL: true,
  });
  let lostResolve: (() => void) | null = null;
  const onLost = (e: Event) => { e.preventDefault(); renderer.handleContextLost(); lostResolve?.(); };
  let restoredResolve: (() => void) | null = null;
  const onRestored = () => { renderer.handleContextRestored(); restoredResolve?.(); };
  glCanvas.addEventListener("webglcontextlost", onLost);
  glCanvas.addEventListener("webglcontextrestored", onRestored);

  renderer.paint(flatReq, 1);
  const backendBeforeLoss = renderer.getBackend();
  const gl = glCanvas.getContext("webgl2");
  const glErr = gl ? gl.getError() : -1;
  const loseExt = gl?.getExtension("WEBGL_lose_context");
  let lostFired = false;
  let restoredFired = false;
  let afterLoss = "";
  let afterRestore = "";
  let lostRecovered = false;
  if (loseExt) {
    const lostPromise = new Promise<void>((res) => { lostResolve = () => { lostFired = true; res(); }; });
    loseExt.loseContext();
    await Promise.race([lostPromise, new Promise((r) => setTimeout(r, 1500))]);
    afterLoss = renderer.getBackend();
    renderer.paint(flatReq, 1);
    const restoredPromise = new Promise<void>((res) => { restoredResolve = () => { restoredFired = true; res(); }; });
    await new Promise(r => setTimeout(r, 50)); loseExt.restoreContext();
    await Promise.race([restoredPromise, new Promise((r) => setTimeout(r, 1500))]);
    renderer.paint(flatReq, 1);
    afterRestore = renderer.getBackend();
    lostRecovered = afterLoss === "2d" && afterRestore === "webgl2";
  }
  glCanvas.removeEventListener("webglcontextlost", onLost);
  glCanvas.removeEventListener("webglcontextrestored", onRestored);
  renderer.destroy();

  return {
    flatHitMatch: flatHit?.id === n0.id,
    hiddenExcluded: hiddenHit?.id !== hiddenNode.id,
    globeHitMatch: globeHit?.id === model.nodes[frontIdx].id,
    backendBeforeLoss,
    glErr,
    lostFired,
    restoredFired,
    afterLoss,
    afterRestore,
    lostRecovered,
    nodeBytes: WEBGL_NODE_BYTES_PER_INSTANCE,
    edgeBytes: WEBGL_EDGE_BYTES_PER_INSTANCE,
  };
}

function renderForScreenshot(kind: "ref2d" | "webgl2-flat" | "webgl2-globe") {
  const payload = makeSyntheticPayload(1500, 3200, 1234);
  const model = buildCodeGraphModel(payload, CODE_GRAPH_LAYOUT_WIDTH, CODE_GRAPH_LAYOUT_HEIGHT);
  const W = 1280, H = 800;
  const glCanvas = document.getElementById("gl") as HTMLCanvasElement;
  const overlay = document.getElementById("overlay") as HTMLCanvasElement;
  const baseReq = {
    model, widthCss: W, heightCss: H, panX: 120, panY: 70, scale: 0.85,
    selectedId: model.nodes[0].id, hoveredId: null, showLabels: true, theme,
    globe: kind === "webgl2-globe"
      ? {
          projection: projectOrthographic(layoutOnSphere(model), { yaw: 0.4, pitch: 0.2, zoom: 1, cx: W / 2, cy: H / 2, radius: 340 }),
          cx: W / 2, cy: H / 2, radius: 340,
        }
      : null,
  };
  if (kind === "ref2d") {
    glCanvas.style.visibility = "hidden";
    overlay.width = W;
    overlay.height = H;
    const ctx = overlay.getContext("2d")!;
    ctx.setTransform(1, 0, 0, 1, 0, 0);
    paintCodeGraph(ctx, baseReq);
    return;
  }
  const r = createCodeGraphRenderer({ glCanvas, overlayCanvas: overlay, mode: "webgl2", allowSoftwareWebGL: true });
  r.paint(baseReq, 1);
}

(window as unknown as Record<string, unknown>).__bench = {
  runBenchmarkCase,
  runParityTests,
  renderForScreenshot,
};
`;

async function cdpClient(wsUrl) {
  const ws = new WebSocket(wsUrl);
  await new Promise((res, rej) => {
    ws.addEventListener("open", res, { once: true });
    ws.addEventListener("error", rej, { once: true });
  });
  let seq = 0;
  const pending = new Map();
  ws.addEventListener("message", (ev) => {
    const msg = JSON.parse(String(ev.data));
    if (msg.id && pending.has(msg.id)) {
      const { res, rej } = pending.get(msg.id);
      pending.delete(msg.id);
      if (msg.error) rej(new Error(msg.error.message));
      else res(msg.result);
    }
  });
  return {
    send(method, params = {}) {
      const id = ++seq;
      return new Promise((res, rej) => {
        pending.set(id, { res, rej });
        ws.send(JSON.stringify({ id, method, params }));
      });
    },
    close() {
      ws.close();
    },
  };
}

async function main() {
  const scratch = mkdtempSync(join(tmpdir(), "code-map-bench-"));
  const entryTs = join(scratch, "harness.ts");
  const bundleJs = join(scratch, "harness.js");
  writeFileSync(entryTs, HARNESS_TS, "utf8");
  execFileSync("bun", ["build", entryTs, "--target=browser", "--format=iife", `--outfile=${bundleJs}`], {
    cwd: root,
    stdio: "inherit",
  });
  const jsCode = readFileSync(bundleJs, "utf8");
  const html = `<!doctype html><html><head><meta charset="utf-8"><style>
    html,body{margin:0;padding:0;background:#131822;overflow:hidden;width:1280px;height:800px}
    #stage{position:relative;width:1280px;height:800px}
    canvas{position:absolute;inset:0;width:1280px;height:800px}
    #gl{pointer-events:none}
  </style></head><body><div id="stage"><canvas id="gl"></canvas><canvas id="overlay"></canvas></div><script>${jsCode}</script></body></html>`;

  const server = http.createServer((_req, res) => {
    res.writeHead(200, { "content-type": "text/html; charset=utf-8" });
    res.end(html);
  });
  await new Promise((r) => server.listen(0, "127.0.0.1", r));
  const port = server.address().port;

  const chromeBin = findChrome();
  const chrome = spawn(
    chromeBin,
    [
      "--headless=new",
      "--no-sandbox",
      "--disable-gpu-sandbox",
      "--enable-unsafe-swiftshader",
      "--window-size=1280,800",
      "--remote-debugging-port=0",
      `--user-data-dir=${join(scratch, "profile")}`,
      `http://127.0.0.1:${port}/`,
    ],
    { stdio: ["ignore", "pipe", "pipe"] },
  );

  const wsUrl = await new Promise((res, rej) => {
    const timer = setTimeout(() => rej(new Error("Timed out waiting for Chrome DevTools WS")), 15000);
    let stderr = "";
    chrome.stderr.on("data", (chunk) => {
      stderr += chunk.toString();
      const m = stderr.match(/DevTools listening on (ws:\/\/[^\s]+)/);
      if (m) {
        clearTimeout(timer);
        res(m[1]);
      }
    });
    chrome.on("exit", (code) => {
      clearTimeout(timer);
      rej(new Error(`Chrome exited early (${code}): ${stderr}`));
    });
  });

  try {
    const httpPort = new URL(wsUrl).port;
    const targets = await fetch(`http://127.0.0.1:${httpPort}/json/list`).then((r) => r.json());
    const pageTarget = targets.find((t) => t.type === "page");
    const cdp = await cdpClient(pageTarget.webSocketDebuggerUrl);
    await cdp.send("Page.enable");
    await cdp.send("Emulation.setDeviceMetricsOverride", { width: 1280, height: 800, deviceScaleFactor: 1, mobile: false });
    await new Promise((r) => setTimeout(r, 400));

    const evalAsync = async (expr) => {
      const r = await cdp.send("Runtime.evaluate", { expression: expr, awaitPromise: true, returnByValue: true });
      if (r.exceptionDetails) throw new Error(JSON.stringify(r.exceptionDetails));
      return r.result.value;
    };

    const parity = await evalAsync("window.__bench.runParityTests()");
    console.log("\n=== Browser Parity Tests ===");
    console.log(JSON.stringify(parity, null, 2));
    if (!parity.flatHitMatch || !parity.hiddenExcluded || !parity.globeHitMatch || parity.backendBeforeLoss !== "webgl2" || parity.glErr !== 0 || !parity.lostRecovered) {
      throw new Error("Browser parity test failed!");
    }

    const cases = [
      ["1k flat", 1000, 1500, false],
      ["DevCouncil 5k flat", 5000, 9463, false],
      ["DevCouncil 5k globe", 5000, 9463, true],
      ["20k flat", 20000, 30000, false],
      ["100k flat", 100000, 150000, false],
    ];

    const results = [];
    for (const [label, n, e, globe] of cases) {
      results.push(await evalAsync(`window.__bench.runBenchmarkCase(${JSON.stringify(label)}, ${n}, ${e}, ${globe}, "baseline2d", 25)`));
      results.push(await evalAsync(`window.__bench.runBenchmarkCase(${JSON.stringify(label)}, ${n}, ${e}, ${globe}, "auto", 25)`));
    }
    // Also verify WebGL2 upload & memory invariants on 5k and 100k
    results.push(await evalAsync(`window.__bench.runBenchmarkCase("DevCouncil 5k flat", 5000, 9463, false, "webgl2", 5)`));
    results.push(await evalAsync(`window.__bench.runBenchmarkCase("100k flat", 100000, 150000, false, "webgl2", 3)`));

    console.log("\n=== Benchmark Results (1280x800, 25 pan frames) ===");
    console.table(
      results.map((r) => ({
        case: r.label,
        requested: r.requested,
        actual: r.actualBackend,
        swGL: r.softwareWebGL,
        medianMs: r.medianMs,
        p95Ms: r.p95Ms,
        fps: r.fps,
        heapMB: r.heapMB,
        gpuMB: +(r.gpuBytes / (1024 * 1024)).toFixed(2),
        geoUp: r.geometryUploads,
        stUp: r.stateUploads,
      })),
    );

    // Assert key invariants
    const auto5k = results.find((r) => r.label === "DevCouncil 5k flat" && r.requested === "auto");
    const base5k = results.find((r) => r.label === "DevCouncil 5k flat" && r.requested === "baseline2d");
    const auto100k = results.find((r) => r.label === "100k flat" && r.requested === "auto");
    const base100k = results.find((r) => r.label === "100k flat" && r.requested === "baseline2d");
    const gl100k = results.find((r) => r.label === "100k flat" && r.requested === "webgl2");

    if (auto5k.medianMs >= base5k.medianMs) {
      throw new Error(`Expected auto fallback (${auto5k.medianMs}ms) to beat baseline (${base5k.medianMs}ms) on 5k`);
    }
    if (auto100k.medianMs >= base100k.medianMs) {
      throw new Error(`Expected auto fallback (${auto100k.medianMs}ms) to beat baseline (${base100k.medianMs}ms) on 100k`);
    }
    if (gl100k.geometryUploads !== 1 || gl100k.stateUploads !== 1) {
      throw new Error(`Expected 1 geometry upload and 1 state upload on flat pan, got ${gl100k.geometryUploads}/${gl100k.stateUploads}`);
    }
    if (gl100k.gpuBytes >= 12 * 1024 * 1024) {
      throw new Error(`GPU memory budget exceeded at 100k/150k: ${gl100k.gpuBytes} bytes`);
    }

    if (screenshotDir) {
      for (const kind of ["ref2d", "webgl2-flat", "webgl2-globe"]) {
        await evalAsync(`window.__bench.renderForScreenshot(${JSON.stringify(kind)})`);
        await new Promise((r) => setTimeout(r, 150));
        const { data } = await cdp.send("Page.captureScreenshot", { format: "png" });
        const out = join(screenshotDir, `code-map-${kind}.png`);
        writeFileSync(out, Buffer.from(data, "base64"));
        console.log(`saved screenshot: ${out}`);
      }
    }

    cdp.close();
  } finally {
    chrome.kill("SIGKILL");
    await new Promise((r) => setTimeout(r, 150));
    server.close();
    try {
      rmSync(scratch, { recursive: true, force: true });
    } catch {}
  }
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
