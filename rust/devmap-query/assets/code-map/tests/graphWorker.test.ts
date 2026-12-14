import { describe, expect, it } from "bun:test";
import { buildCodeGraphModel, truncationLegend } from "../src/graphPayload";
import {
  createGraphWorkerController,
  isSupernodeId,
  supernodeCommunityName,
} from "../src/graphWorkerClient";
import type { GraphVizNode, GraphVizPayload } from "../src/types";

describe("graphWorkerController parity and hierarchical supernodes", () => {
  it("preserves honesty and truncation counts for complete, collapsed, and server-truncated payloads", async () => {
    const controller = createGraphWorkerController({ forceFallback: true });
    try {
      // 1. Complete small payload (not collapsed, not truncated)
      const completePayload: GraphVizPayload = {
        level: "symbol",
        nodes: [
          { id: "a.ts::f1", name: "f1", path: "a.ts", community: "core", degree: 2 },
          { id: "b.ts::f2", name: "f2", path: "b.ts", community: "ui", degree: 1 },
        ],
        links: [{ source: "a.ts::f1", target: "b.ts::f2", kind: "calls" }],
        counts: { nodes_shown: 2, nodes_total: 2, nodes_truncated: false, links_shown: 1, links_total: 1 },
      };
      const completeSnap = await controller.load(completePayload, { collapseThreshold: 10 });
      const completeLegend = truncationLegend(completeSnap.model.counts);
      expect(completeSnap.hierarchical).toBe(false);
      expect(completeSnap.model.counts?.nodes_shown).toBe(2);
      expect(completeSnap.model.counts?.nodes_total).toBe(2);
      expect(completeSnap.model.counts?.nodes_truncated).toBe(false);
      expect(completeLegend.nodesTruncated).toBe(false);
      expect(completeLegend.honesty).toBeNull();

      // 2. Collapsed-but-navigable payload (0% truncated!)
      const nodes: GraphVizNode[] = Array.from({ length: 60 }, (_, i) => ({
        id: `src/mod${i % 3}/sym${i}.ts::fn${i}`,
        name: `fn${i}`,
        path: `src/mod${i % 3}/sym${i}.ts`,
        community: `comm-${i % 3}`,
        degree: (i % 7) + 1,
      }));
      const links = Array.from({ length: 80 }, (_, i) => ({
        source: nodes[i % 60].id,
        target: nodes[(i * 7 + 1) % 60].id,
        kind: "calls",
      }));
      const collapsedSnap = await controller.load(
        { level: "symbol", nodes, links, counts: { nodes_shown: 60, nodes_total: 60, nodes_truncated: false, links_shown: 80, links_total: 80 } },
        { collapseThreshold: 10 },
      );
      const collapsedLegend = truncationLegend(collapsedSnap.model.counts);
      expect(collapsedSnap.hierarchical).toBe(true);
      expect(collapsedSnap.model.nodes).toHaveLength(3); // 3 community supernodes
      expect(collapsedSnap.model.nodes.every((n) => n.supernode === true)).toBe(true);
      expect(collapsedSnap.model.counts?.nodes_total).toBe(60);
      expect(collapsedSnap.model.counts?.nodes_navigable).toBe(60);
      expect(collapsedSnap.model.counts?.nodes_collapsed).toBe(60);
      expect(collapsedSnap.model.counts?.nodes_truncated).toBe(false);
      expect(collapsedLegend.nodesTruncated).toBe(false);
      expect(collapsedLegend.nodesLabel).toContain("60 nodes");
      expect(collapsedLegend.nodesLabel).toContain("collapsed");
      // Honesty must NOT claim node truncation when all 60 symbols are navigable via hierarchy.
      expect(collapsedLegend.honesty ?? "").not.toContain("This is not the whole graph");

      // 3. Server-truncated payload (genuinely truncated by backend)
      const serverTruncSnap = await controller.load(
        {
          level: "symbol",
          nodes,
          links,
          counts: {
            nodes_shown: 60,
            nodes_total: 5000,
            nodes_truncated: true,
            links_shown: 80,
            links_total: 12000,
            max_nodes: 60,
          },
        },
        { collapseThreshold: 10 },
      );
      const serverTruncLegend = truncationLegend(serverTruncSnap.model.counts);
      expect(serverTruncSnap.model.counts?.nodes_truncated).toBe(true);
      expect(serverTruncLegend.nodesTruncated).toBe(true);
      expect(serverTruncLegend.nodesLabel).toBe("60 of 5000 nodes");
      expect(serverTruncLegend.honesty).toContain("This is not the whole graph");
      expect(serverTruncLegend.honesty).toContain("cap 60");
    } finally {
      controller.destroy();
    }
  });

  it("survives 300 deterministic malformed-payload fuzz rounds with finite coords and matching diagnostics", async () => {
    const controller = createGraphWorkerController({ forceFallback: true });
    try {
      let seed = 0x5eeda11;
      const random = (limit: number) => {
        seed ^= seed << 13;
        seed ^= seed >>> 17;
        seed ^= seed << 5;
        return (seed >>> 0) % limit;
      };
      const values: unknown[] = [null, false, 7, {}, [], NaN, Infinity, "valid"];
      for (let round = 0; round < 300; round++) {
        const nodes = Array.from({ length: 40 }, (_, i) =>
          random(4) === 0
            ? values[random(values.length)]
            : {
                id: random(5) === 0 ? "ambiguous" : `n${i}`,
                name: values[random(values.length)],
                path: random(2) ? `src/file-${i}.rs` : values[random(values.length)],
                community: values[random(values.length)],
                language: values[random(values.length)],
                degree: values[random(values.length)],
                x: values[random(values.length)],
                y: values[random(values.length)],
                flags: [values[random(values.length)], { flag: values[random(values.length)] }],
              },
        );
        const links = Array.from({ length: 80 }, () =>
          random(4) === 0
            ? values[random(values.length)]
            : {
                source: `n${random(50)}`,
                target: `n${random(50)}`,
                kind: values[random(values.length)],
                confidence: values[random(values.length)],
              },
        );
        const rawPayload = { nodes, links, counts: values[random(values.length)] };
        const w = round % 2 ? 320 : NaN;
        const h = round % 3 ? 240 : Infinity;
        const baseline = buildCodeGraphModel(rawPayload, w, h);
        const snap = await controller.load(rawPayload, { width: w, height: h, collapseThreshold: 100 });
        const graph = snap.model;

        expect(new Set(graph.nodes.map((n) => n.id)).size).toBe(graph.nodes.length);
        expect(graph.nodes.length).toBe(baseline.nodes.length);
        for (const n of graph.nodes) {
          expect([n.x, n.y, n.radius].every(Number.isFinite)).toBe(true);
        }
        for (const l of graph.links) {
          expect(graph.nodes[l.sourceIndex]?.id).toBe(l.source);
          expect(graph.nodes[l.targetIndex]?.id).toBe(l.target);
        }
        expect(graph.warnings.length).toBe(baseline.warnings.length);
      }
    } finally {
      controller.destroy();
    }
  });

  it("is strictly order-invariant for both collapsed supernodes and expanded leaf layouts", async () => {
    const c1 = createGraphWorkerController({ forceFallback: true });
    const c2 = createGraphWorkerController({ forceFallback: true });
    try {
      const nodes: GraphVizNode[] = Array.from({ length: 120 }, (_, i) => ({
        id: `src/pkg-${i % 4}/file-${i}.ts`,
        name: `file-${i}.ts`,
        path: `src/pkg-${i % 4}/file-${i}.ts`,
        community: `pkg-${i % 4}`,
        degree: (i * 5) % 19,
      }));
      const links = Array.from({ length: 180 }, (_, i) => ({
        source: nodes[i % 120].id,
        target: nodes[(i * 11 + 3) % 120].id,
        kind: i % 2 === 0 ? "calls" : "imports",
      }));

      const fwd = await c1.load({ level: "symbol", nodes, links }, { width: 800, height: 560, collapseThreshold: 10, includeSphere: true });
      const rev = await c2.load(
        { level: "symbol", nodes: [...nodes].reverse(), links: [...links].reverse() },
        { width: 800, height: 560, collapseThreshold: 10, includeSphere: true },
      );

      // Collapsed supernodes must be byte-identical.
      expect(fwd.model.nodes).toEqual(rev.model.nodes);
      expect(fwd.unitPoints).toEqual(rev.unitPoints);
      expect(fwd.model.communities).toEqual(rev.model.communities);

      // Expand one community in both controllers and verify expanded leaf coordinates & colors match identically.
      const fwdExp = await c1.toggleCommunity("pkg-1", true);
      const revExp = await c2.toggleCommunity("pkg-1", true);
      expect(fwdExp.model.nodes).toEqual(revExp.model.nodes);
      expect(fwdExp.unitPoints).toEqual(revExp.unitPoints);
    } finally {
      c1.destroy();
      c2.destroy();
    }
  });

  it("supports full-graph search across collapsed communities, auto-expand on focus, and tracing", async () => {
    const controller = createGraphWorkerController({ forceFallback: true });
    try {
      const nodes: GraphVizNode[] = Array.from({ length: 80 }, (_, i) => ({
        id: `src/area-${i % 4}/sym-${i}.ts::targetSymbol${i}`,
        name: `targetSymbol${i}`,
        path: `src/area-${i % 4}/sym-${i}.ts`,
        community: `area-${i % 4}`,
        degree: i % 10,
      }));
      const links = [
        { source: nodes[0].id, target: nodes[1].id, kind: "calls" },
        { source: nodes[1].id, target: nodes[2].id, kind: "calls" },
        { source: nodes[2].id, target: nodes[3].id, kind: "calls" },
      ];

      const initial = await controller.load({ level: "symbol", nodes, links }, { collapseThreshold: 10 });
      expect(initial.model.nodes).toHaveLength(4);
      expect(isSupernodeId(initial.model.nodes[0].id)).toBe(true);
      expect(supernodeCommunityName(initial.model.nodes[0].id)).toBeTruthy();

      // Search finds a symbol inside a collapsed community!
      const searchRes = await controller.search({ query: "targetSymbol42" });
      expect(searchRes.total).toBe(1);
      expect(searchRes.matches[0].id).toBe(nodes[42].id);
      expect(searchRes.matches[0].collapsed).toBe(true);
      expect(searchRes.matches[0].community).toBe("area-2");

      // expandForNode auto-expands area-2 and makes nodes[42] visible on canvas.
      const expanded = await controller.expandForNode(nodes[42].id, false);
      expect(expanded.found).toBe(true);
      expect(expanded.community).toBe("area-2");
      expect(expanded.snapshot.expandedCommunities.has("area-2")).toBe(true);
      expect(expanded.snapshot.model.nodes.some((n) => n.id === nodes[42].id)).toBe(true);

      // Full-graph trace traverses across collapsed communities.
      const traced = await controller.trace(nodes[0].id, "outgoing", 2);
      expect(traced.ids).toContain(nodes[0].id);
      expect(traced.ids).toContain(nodes[1].id);
      expect(traced.ids).toContain(nodes[2].id);
      expect(traced.connections.length).toBe(1);
      expect(traced.connections[0].node.id).toBe(nodes[1].id);
    } finally {
      controller.destroy();
    }
  });
});
