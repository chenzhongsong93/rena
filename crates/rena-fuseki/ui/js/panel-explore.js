/* rena 控制台 panel-explore.js——图探索（批 BN；批 I 交互语义保留）
 * IRI 起步 → 邻居扩展（双击/属性面板按钮）→ rdf:type 着色 + 类型图例行；
 * 工具栏：适配画布 / 物理布局开关 / 清空画布。 */
"use strict";
import {captureContext,contextCurrent,isContextChanged} from "./request-context.js";

import { $, el, clearChildren, setStatus, showError, hideError, errText } from "./dom.js";
import { state } from "./state.js";
import { isSafeIri, sparqlIri, shortIri, httpText, datasetUrl, typeColor } from "./api.js";
import { graphOptions, addTriplesToGraph, recolorNodes, renderLegend } from "./graph.js";
import { TYPE_PALETTE, DEFAULT_NODE_COLOR } from "./state.js";

function exploreNeighborsQuery(iri) {
  const i = sparqlIri(iri);
  return (
    "SELECT ?s ?p ?o WHERE {\n" +
    "  { " + i + " ?p ?o . BIND(" + i + " AS ?s) }\n" +
    "  UNION\n" +
    "  { ?s ?p " + i + " . BIND(" + i + " AS ?o) }\n" +
    "} LIMIT 200"
  );
}

function ensureExploreNet() {
  if (state.exploreNet) return;
  state.exploreNodes = new vis.DataSet();
  state.exploreEdges = new vis.DataSet();
  state.exploreNet = new vis.Network(
    $("explore-canvas"),
    { nodes: state.exploreNodes, edges: state.exploreEdges },
    graphOptions()
  );
  state.exploreNet.on("click", (params) => {
    if (params.nodes && params.nodes.length) {
      state.exploreSelected = params.nodes[0];
      renderProps(params.nodes[0]);
    }
  });
  state.exploreNet.on("doubleClick", (params) => {
    if (params.nodes && params.nodes.length) {
      const id = params.nodes[0];
      if (id.startsWith("iri:")) expandNode(id.slice(4));
    }
  });
}

async function exploreFetchNeighbors(iri) {
  const started = performance.now();
  const { status, body } = await httpText(datasetUrl("/query"), {
    method: "POST",
    headers: { "Content-Type": "application/sparql-query", Accept: "application/sparql-results+json" },
    body: exploreNeighborsQuery(iri),
  });
  const ms = Math.round(performance.now() - started);
  if (status !== 200) throw new Error("HTTP " + status + "\n" + body);
  const json = JSON.parse(body);
  const triples = [];
  for (const row of (json.results && json.results.bindings) || []) {
    const toTerm = (t) => {
      if (!t) return null;
      if (t.type === "uri") return { kind: "iri", value: t.value };
      if (t.type === "bnode") return { kind: "bnode", value: t.value };
      return { kind: "literal", value: t.value, dt: t.datatype, lang: t["xml:lang"] };
    };
    const s = toTerm(row.s);
    const p = toTerm(row.p);
    const o = toTerm(row.o);
    if (s && p && o) triples.push({ s, p: p.value, o });
  }
  return { triples, ms };
}

async function expandNode(iri) {
  const scope=captureContext();
  if(!scope.dataset)return;
  ensureExploreNet();
  hideError("explore-error");
  setStatus("explore-status", "扩展中：" + shortIri(iri) + " …");
  try {
    const { triples, ms } = await exploreFetchNeighbors(iri);
    const beforeN = state.exploreNodes.length;
    const beforeE = state.exploreEdges.length;
    addTriplesToGraph(state.exploreNodes, state.exploreEdges, triples, state.exploreTypes);
    recolorNodes(state.exploreNodes, state.exploreTypes);
    renderLegend($("explore-legend"), state.exploreTypes);
    setStatus(
      "explore-status",
      "节点 " + state.exploreNodes.length + "（+" + (state.exploreNodes.length - beforeN) +
        "）· 边 " + state.exploreEdges.length + "（+" + (state.exploreEdges.length - beforeE) +
        "）· " + ms + " ms · LIMIT 200 截断"
    );
  } catch (e) {
    if(!contextCurrent(scope)||isContextChanged(e))return;
    setStatus("explore-status", "扩展失败");
    showError("explore-error", errText(e));
  }
}

async function exploreLoad() {
  const iri = $("explore-iri").value.trim();
  if (!isSafeIri(iri)) {
    showError("explore-error", "非法 IRI（含空白或 <>\"'{}|^` 字符）——输入完整 IRI，不带尖括号");
    return;
  }
  ensureExploreNet();
  state.exploreNodes.clear();
  state.exploreEdges.clear();
  state.exploreTypes.clear();
  state.exploreSelected = null;
  clearChildren($("explore-legend"));
  await expandNode(iri);
}

/* 属性面板：基于已加载子图列出该节点的出边谓词/值 + 类型 + 计数 */
function renderProps(nodeId) {
  const panel = $("explore-props");
  clearChildren(panel);
  const isIri = nodeId.startsWith("iri:");
  const bare = isIri ? nodeId.slice(4) : nodeId;
  panel.appendChild(el("div", "props-iri mono", isIri ? bare : nodeId));
  const type = isIri ? state.exploreTypes.get(bare) : null;
  if (type) {
    panel.appendChild(el("div", "props-section", "rdf:type"));
    const chip = el("div", "props-row");
    const chipColor = el("span", "", "●");
    chipColor.style.color = typeColor(type, TYPE_PALETTE, DEFAULT_NODE_COLOR);
    chip.appendChild(chipColor);
    chip.appendChild(el("span", "props-val val-iri mono", type));
    panel.appendChild(chip);
  }
  const out = state.exploreEdges.get().filter((e) => e.from === nodeId);
  const inc = state.exploreEdges.get().filter((e) => e.to === nodeId);
  panel.appendChild(el("div", "props-section", "出边 " + out.length + " · 入边 " + inc.length + "（已加载子图内计数）"));
  const byPred = new Map();
  for (const e of out) {
    const list = byPred.get(e.label) || [];
    list.push(e);
    byPred.set(e.label, list);
  }
  for (const [pred, list] of byPred) {
    const row = el("div", "props-row");
    row.appendChild(el("span", "props-pred mono", pred));
    const vals = list
      .map((e) => {
        const to = state.exploreNodes.get(e.to);
        return to ? to.label : e.to;
      })
      .join("，");
    row.appendChild(el("span", "props-val", vals + (list.length > 1 ? "（×" + list.length + "）" : "")));
    panel.appendChild(row);
  }
  if (isIri) {
    const btn = el("button", "btn btn-ghost", "▸ 展开该节点邻居");
    btn.type = "button";
    btn.addEventListener("click", () => expandNode(bare));
    panel.appendChild(el("div", "props-section", ""));
    panel.appendChild(btn);
  }
}

export function initExplorePanel() {
  $("explore-iri").value = "https://novelos.dev/ns/iron-city/char/pei";
  $("btn-explore-load").addEventListener("click", exploreLoad);
  $("explore-iri").addEventListener("keydown", (e) => {
    if (e.key === "Enter") exploreLoad();
  });
  $("btn-explore-fit").addEventListener("click", () => {
    if (state.exploreNet) state.exploreNet.fit({ animation: { duration: 300, easingFunction: "easeInOutQuad" } });
  });
  $("btn-explore-physics").addEventListener("click", (e) => {
    if (!state.exploreNet) return;
    const btn = e.currentTarget;
    const on = !btn.classList.contains("is-on");
    btn.classList.toggle("is-on", on);
    state.exploreNet.setOptions({ physics: { enabled: on } });
  });
  $("btn-explore-clear").addEventListener("click", () => {
    if (!state.exploreNet) return;
    state.exploreNodes.clear();
    state.exploreEdges.clear();
    state.exploreTypes.clear();
    state.exploreSelected = null;
    clearChildren($("explore-legend"));
    clearChildren($("explore-props"));
    $("explore-props").appendChild(el("div", "props-empty empty-hint", "点击节点查看属性"));
    setStatus("explore-status", "画布已清空 · 双击节点扩展一跳");
  });
}

export { ensureExploreNet };
