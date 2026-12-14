#!/usr/bin/env bun
/**
 * Reproducible benchmark comparing baseline synchronous `buildCodeGraphModel`
 * against the inline Blob Web Worker + hierarchical supernodes loader on the
 * three target corpora:
 *   1. DevCouncil       (48,934 symbols,  78,354 calls, 42 communities)
 *   2. GitPulse         (112,364 symbols, 131,309 calls, 19 communities)
 *   3. Scaled-100k      (100,000 symbols, 114,647 links, 32 communities)
 *
 * Run with: `bun run scripts/bench-code-map-worker.ts`
 */

import {
  buildCodeGraphModel,
  CODE_GRAPH_LAYOUT_HEIGHT,
  CODE_GRAPH_LAYOUT_WIDTH,
} from "../rust/devmap-query/assets/code-map/src/graphPayload";
import {
  createGraphWorkerController,
  reconstructModelFromTransfer,
} from "../rust/devmap-query/assets/code-map/src/graphWorkerClient";
import type { GraphVizLink, GraphVizNode, GraphVizPayload } from "../rust/devmap-query/assets/code-map/src/types";

interface CorpusSpec {
  name: string;
  symbolCount: number;
  linkCount: number;
  communityCount: number;
}

const CORPORA: CorpusSpec[] = [
  { name: "DevCouncil", symbolCount: 48_934, linkCount: 78_354, communityCount: 42 },
  { name: "GitPulse", symbolCount: 112_364, linkCount: 131_309, communityCount: 19 },
  { name: "Scaled-symbols-100k", symbolCount: 100_000, linkCount: 114_647, communityCount: 32 },
];

function generateCorpus(spec: CorpusSpec): GraphVizPayload {
  let seed = 0x12345678 ^ spec.symbolCount;
  const next = () => {
    seed ^= seed << 13;
    seed ^= seed >>> 17;
    seed ^= seed << 5;
    return seed >>> 0;
  };
  const langs = ["rust", "typescript", "svelte", "python", "go"];
  const nodes: GraphVizNode[] = new Array(spec.symbolCount);
  for (let i = 0; i < spec.symbolCount; i++) {
    const commIdx = i % spec.communityCount;
    const fileIdx = Math.floor(i / 8);
    const path = `src/mod_${commIdx}/file_${fileIdx}.ts`;
    nodes[i] = {
      id: `${path}::sym_${i}`,
      name: `sym_${i}`,
      path,
      kind: "function",
      community: `community-${commIdx}`,
      language: langs[commIdx % langs.length],
      degree: (next() % 24) + 1,
    };
  }
  const links: GraphVizLink[] = new Array(spec.linkCount);
  for (let i = 0; i < spec.linkCount; i++) {
    const s = next() % spec.symbolCount;
    // 80% intra-community, 20% cross-community
    const t =
      next() % 5 === 0
        ? next() % spec.symbolCount
        : (s + spec.communityCount * ((next() % 17) + 1)) % spec.symbolCount;
    links[i] = {
      source: nodes[s].id,
      target: nodes[t].id,
      kind: i % 10 === 0 ? "imports" : "calls",
    };
  }
  return {
    level: "symbol",
    nodes,
    links,
    counts: {
      nodes_shown: spec.symbolCount,
      nodes_total: spec.symbolCount,
      nodes_truncated: false,
      links_shown: spec.linkCount,
      links_total: spec.linkCount,
    },
  };
}

async function runBenchmark(): Promise<void> {
  console.log("Corpus | Baseline Sync (ms) | Baseline Navigable | Worker Main-Thread Block (ms) | Worker Overview E2E (ms) | Worker Expand (ms) | Worker Navigable | Mode");
  console.log("-------|--------------------|--------------------|-------------------------------|--------------------------|--------------------|------------------|-----");

  let allPassed = true;

  for (const spec of CORPORA) {
    const payload = generateCorpus(spec);

    // 1. Baseline synchronous buildCodeGraphModel
    const baseStart = performance.now();
    const baseModel = buildCodeGraphModel(payload, CODE_GRAPH_LAYOUT_WIDTH, CODE_GRAPH_LAYOUT_HEIGHT);
    const baseMs = performance.now() - baseStart;
    const basePct = ((baseModel.nodes.length / spec.symbolCount) * 100).toFixed(1);

    // Pre-encode JSON ArrayBuffer to simulate standalone HTML / IPC raw-buffer handoff.
    const rawJsonBytes = new TextEncoder().encode(JSON.stringify(payload));
    const rawBuffer = rawJsonBytes.buffer.slice(
      rawJsonBytes.byteOffset,
      rawJsonBytes.byteOffset + rawJsonBytes.byteLength,
    );

    // Clear baseline garbage before measuring worker main-thread blocking.
    if (typeof Bun !== "undefined" && typeof Bun.gc === "function") Bun.gc(true);

    // 2. Worker-backed hierarchical supernode loader (zero-copy ArrayBuffer transfer + lag probe)
    const controller = createGraphWorkerController();
    let maxFrameBlockMs = 0;
    let lastTick = performance.now();
    const probe = setInterval(() => {
      const now = performance.now();
      const lag = now - lastTick - 4;
      if (lag > maxFrameBlockMs) maxFrameBlockMs = lag;
      lastTick = now;
    }, 4);

    const t0 = performance.now();
    const loadPromise = controller.loadRawJson(rawBuffer, {
      width: CODE_GRAPH_LAYOUT_WIDTH,
      height: CODE_GRAPH_LAYOUT_HEIGHT,
    });
    const dispatchMs = performance.now() - t0;
    if (dispatchMs > maxFrameBlockMs) maxFrameBlockMs = dispatchMs;
    const snap = await loadPromise;
    const e2eMs = performance.now() - t0;
    clearInterval(probe);

    // Measure single-community drill-down expand.
    const targetComm = snap.model.communities[0].name;
    const tExpand = performance.now();
    const expanded = await controller.toggleCommunity(targetComm, false);
    const expandMs = performance.now() - tExpand;

    const navigablePct = ((snap.totalIndexedNodes / spec.symbolCount) * 100).toFixed(1);
    const mode = controller.mode;
    const mainThreadBlockMs = Math.max(0, maxFrameBlockMs);

    console.log(
      `${spec.name.padEnd(20)} | ${baseMs.toFixed(2).padStart(18)} | ${`${baseModel.nodes.length}/${spec.symbolCount} (${basePct}%)`.padStart(18)} | ${mainThreadBlockMs.toFixed(2).padStart(29)} | ${e2eMs.toFixed(2).padStart(24)} | ${expandMs.toFixed(2).padStart(18)} | ${`${snap.totalIndexedNodes}/${spec.symbolCount} (${navigablePct}%)`.padStart(16)} | ${mode}`,
    );

    if (snap.totalIndexedNodes !== spec.symbolCount) {
      console.error(`FAIL: ${spec.name} navigable symbols ${snap.totalIndexedNodes} !== ${spec.symbolCount}`);
      allPassed = false;
    }
    if (snap.model.nodes.length !== spec.communityCount) {
      console.error(`FAIL: ${spec.name} overview supernodes ${snap.model.nodes.length} !== ${spec.communityCount}`);
      allPassed = false;
    }
    if (!expanded.expandedCommunities.has(targetComm)) {
      console.error(`FAIL: ${spec.name} did not expand ${targetComm}`);
      allPassed = false;
    }
    if (mainThreadBlockMs >= 16) {
      console.error(`FAIL: ${spec.name} main-thread block ${mainThreadBlockMs.toFixed(2)}ms >= 16ms`);
      allPassed = false;
    }

    void reconstructModelFromTransfer;
    controller.destroy();
  }

  if (!allPassed) {
    process.exit(1);
  }
}

await runBenchmark();
