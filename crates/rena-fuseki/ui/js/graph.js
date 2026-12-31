/* rena 控制台 graph.js——vis-network 图构建共享件（批 BN 抽出；三面板复用）
 * 标签为 vis canvas 文本渲染（非 DOM HTML 注入面——批 I T6 自审结论延续）；
 * 配色随主题 token 走（cssVar 读取，主题切换后重建网络生效）。 */
"use strict";

import { el, clearChildren } from "./dom.js";
import { RDF_TYPE, TYPE_PALETTE, DEFAULT_NODE_COLOR } from "./state.js";
import { shortIri, shortPred, typeColor } from "./api.js";

function cssVar(name, fallback) {
  const v = getComputedStyle(document.documentElement).getPropertyValue(name).trim();
  return v || fallback;
}

export function graphOptions() {
  const fg = cssVar("--fg-primary", "#dde3ec");
  const dim = cssVar("--fg-dim", "#8b95a7");
  const inset = cssVar("--bg-inset", "#0d1117");
  const border = cssVar("--border-strong", "#3a4356");
  const accent = cssVar("--accent", "#2dd4bf");
  return {
    nodes: {
      shape: "dot",
      size: 11,
      borderWidth: 1.5,
      font: { color: fg, face: "JetBrains Mono", size: 11, strokeWidth: 0 },
    },
    edges: {
      color: { color: border, highlight: accent, opacity: 0.85 },
      font: { color: dim, face: "JetBrains Mono", size: 9, strokeWidth: 0, background: inset },
      arrows: { to: { enabled: true, scaleFactor: 0.5 } },
      smooth: { type: "continuous" },
    },
    physics: {
      solver: "forceAtlas2Based",
      forceAtlas2Based: { gravitationalConstant: -55, springLength: 110, springConstant: 0.08 },
      stabilization: { iterations: 140 },
    },
    interaction: { hover: true },
  };
}

export function termNodeId(term) {
  if (term.kind === "iri") return "iri:" + term.value;
  if (term.kind === "bnode") return "bn:" + term.value;
  return "lit:" + term.value + "^^" + (term.dt || "") + "@" + (term.lang || "");
}

export function termNodeLabel(term) {
  if (term.kind === "iri") return shortIri(term.value);
  if (term.kind === "bnode") {
    /* bnode 标签瘦身：update 路径 fresh 标签（__upd_...:N）过长，取尾段显示 */
    const v = term.value;
    return v.length > 14 ? "_:…" + v.slice(v.lastIndexOf(":")) : v;
  }
  let s = '"' + (term.value.length > 24 ? term.value.slice(0, 22) + "…" : term.value) + '"';
  if (term.lang) s += "@" + term.lang;
  else if (term.dt) s += "^^" + shortIri(term.dt);
  return s;
}

/* 三元组 → nodes/edges DataSet（rdf:type 边不绘，转为节点着色）；
 * typeMap 可空——空时仅用本次批内类型 */
export function addTriplesToGraph(nodes, edges, triples, typeMap) {
  const seen = new Set();
  for (const t of triples) {
    if (t.o.kind === "iri" || t.o.kind === "bnode") {
      const key = termNodeId(t.s) + "|" + t.p + "|" + termNodeId(t.o);
      if (seen.has(key)||edges.get(key)) continue;
      seen.add(key);
      if (t.p === RDF_TYPE && t.o.kind === "iri") {
        if (typeMap) typeMap.set(t.s.value, t.o.value);
        continue;
      }
      for (const term of [t.s, t.o]) {
        const id = termNodeId(term);
        if (!nodes.get(id)) {
          const isLit = term.kind === "literal";
          nodes.add({
            id,
            label: termNodeLabel(term),
            color: {
              background: isLit ? cssVar("--bg-raise", "#3f4a5e") : DEFAULT_NODE_COLOR,
              border: isLit ? cssVar("--fg-dim", "#5b6577") : "#8b95a7",
            },
            shape: isLit ? "box" : "dot",
            size: isLit ? undefined : 11,
            font: isLit
              ? { color: cssVar("--fg-secondary", "#c7cfdb"), face: "JetBrains Mono", size: 10 }
              : undefined,
          });
        }
      }
      edges.add({ id: key, from: termNodeId(t.s), to: termNodeId(t.o), label: shortPred(t.p) });
    }
  }
}

/* 按 typeMap 重染节点（typeMap key = 裸 IRI，节点 id 带 iri: 前缀） */
export function recolorNodes(nodes, typeMap) {
  const updates = [];
  nodes.forEach((n) => {
    if (!n.id.startsWith("iri:")) return;
    const color = typeColor(typeMap.get(n.id.slice(4)), TYPE_PALETTE, DEFAULT_NODE_COLOR);
    updates.push({ id: n.id, color: { background: color, border: color } });
  });
  if (updates.length) nodes.update(updates);
}

/* 图例行：typeMap 内各类型 → 色点 + 本地名（图探索面板用） */
export function renderLegend(container, typeMap) {
  clearChildren(container);
  const uniq = new Map();
  for (const t of typeMap.values()) uniq.set(t, true);
  for (const typeIri of uniq.keys()) {
    const chip = el("span", "legend-chip");
    const dot = el("span", "legend-swatch");
    dot.style.background = typeColor(typeIri, TYPE_PALETTE, DEFAULT_NODE_COLOR);
    chip.appendChild(dot);
    chip.appendChild(el("span", "", shortIri(typeIri)));
    container.appendChild(chip);
  }
}

export function destroyNet(key, state) {
  if (state[key]) {
    state[key].destroy();
    state[key] = null;
  }
}
