/* rena 控制台 panel-shacl.js——SHACL 校验面板（批 BN；批 I 语义保留 + 严重级过滤）
 * shapes 双来源（内置常量模板 / GSP 拉取实例图）→ /shacl 校验 →
 * conforms 徽标 + 违例表（severity 过滤 chips）+ focusNode 染红迷你图。 */
"use strict";
import {captureContext,contextCurrent,isContextChanged} from "./request-context.js";

import { $, el, clearChildren, setStatus, showError, hideError, errText, fmtMs } from "./dom.js";
import { state } from "./state.js";
import { runShacl, isSafeIri, httpText, datasetUrl, shortIri, shortPred, repairBareBnodeLabels } from "./api.js";
import { createEditor } from "./highlight.js";
import { graphOptions } from "./graph.js";

let editor = null;
let lastRows = [];
let severityFilter = null; // null = 全部

/* 内置示例 shapes（批 I T6 双审 A M-1 修复）：预置注入走内置常量模板
 * （非网络加载），干净实例可用。出处：内置示例 shapes/
 * {Character,Event}Shape.jsonld 抽 2 个迷你 NodeShape，约束裁到 4 条；
 * 零 sh:message/sh:description——rena-shacl 对未知 sh: 谓语记 WARN，本模板零 WARN。 */
const BUILTIN_SHAPES =
  "# rena 内置示例 shapes（迷你版）——出处：{Character,Event}Shape 示例\n" +
  "@prefix sh: <http://www.w3.org/ns/shacl#> .\n" +
  "@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\n" +
  "@prefix novel: <https://novelos.dev/ns/> .\n" +
  "\n" +
  "# Character：name 必填且唯一（xsd:string）+ BELONGS_TO 项目边至少一条\n" +
  "novel:CharacterShape a sh:NodeShape ;\n" +
  "  sh:targetClass novel:Character ;\n" +
  "  sh:property [ sh:path novel:name ; sh:minCount 1 ; sh:maxCount 1 ; sh:datatype xsd:string ] ;\n" +
  "  sh:property [ sh:path novel:BELONGS_TO ; sh:minCount 1 ] .\n" +
  "\n" +
  "# Event：eventId 必填唯一 + narrativeOrder 时序序号若填须为 xsd:integer\n" +
  "novel:EventShape a sh:NodeShape ;\n" +
  "  sh:targetClass novel:Event ;\n" +
  "  sh:property [ sh:path novel:eventId ; sh:minCount 1 ; sh:maxCount 1 ; sh:datatype xsd:string ] ;\n" +
  "  sh:property [ sh:path novel:narrativeOrder ; sh:maxCount 1 ; sh:datatype xsd:integer ] .\n";

function shaclTermText(term) {
  if (!term) return "";
  if (term.type === "uri") return term.value;
  if (term.type === "bnode") return term.value;
  return '"' + (term.value !== undefined ? term.value : "") + '"';
}

function severityOf(row) {
  const s = shaclTermText(row.severity);
  if (s.endsWith("Violation")) return "Violation";
  if (s.endsWith("Warning")) return "Warning";
  if (s.endsWith("Info")) return "Info";
  return s ? shortIri(s) : "Violation";
}

function renderSeverityFilters(rows) {
  const wrap = $("shacl-severity-filters");
  clearChildren(wrap);
  if (!rows.length) {
    wrap.hidden = true;
    return;
  }
  const counts = new Map();
  for (const r of rows) {
    const sev = severityOf(r);
    counts.set(sev, (counts.get(sev) || 0) + 1);
  }
  const mk = (label, value, cls) => {
    const c = el("button", "chip chip-btn" + (severityFilter === value ? " is-on" : ""), label);
    c.type = "button";
    c.addEventListener("click", () => {
      severityFilter = severityFilter === value ? null : value;
      renderShaclTable();
      renderSeverityFilters(lastRows);
    });
    if (cls) c.classList.add(cls);
    wrap.appendChild(c);
  };
  mk("全部 " + rows.length, null, "");
  for (const [sev, n] of counts) mk(sev + " " + n, sev, sev === "Violation" ? "chip-bad" : "");
  wrap.hidden = false;
}

function renderShaclTable() {
  const rows = severityFilter ? lastRows.filter((r) => severityOf(r) === severityFilter) : lastRows;
  const table = $("shacl-table");
  clearChildren(table);
  const cols = ["focusNode", "resultPath", "severity", "sourceConstraintComponent", "message"];
  const thead = el("thead");
  const trh = el("tr");
  for (const c of cols) trh.appendChild(el("th", "", c));
  thead.appendChild(trh);
  table.appendChild(thead);
  const tbody = el("tbody");
  for (const row of rows) {
    const tr = el("tr");
    for (const c of cols) {
      tr.appendChild(el("td", c === "focusNode" ? "cell-iri" : "cell-lit", shaclTermText(row[c])));
    }
    tbody.appendChild(tr);
  }
  table.appendChild(tbody);
}

function renderShaclGraph(rows) {
  /* 违例迷你图：focusNode 染红；path 为边标签指向 value（若有） */
  if (state.shaclNet) {
    state.shaclNet.destroy();
    state.shaclNet = null;
  }
  const nodes = new vis.DataSet();
  const edges = new vis.DataSet();
  const seen = new Set();
  for (const row of rows) {
    const focus = shaclTermText(row.focusNode);
    if (!focus) continue;
    const fid = "focus:" + focus;
    if (!nodes.get(fid)) {
      nodes.add({
        id: fid,
        label: shortIri(focus),
        color: { background: "#E0564B", border: "#f0a49e" },
        font: { color: "#f0a49e" },
      });
    }
    const val = row.value ? shaclTermText(row.value) : "";
    const path = row.resultPath ? shaclTermText(row.resultPath) : "";
    if (val && row.value && row.value.type === "uri") {
      const vid = "iri:" + val;
      if (!nodes.get(vid)) {
        nodes.add({ id: vid, label: shortIri(val), color: { background: "#64748b", border: "#8b95a7" } });
      }
      const ekey = fid + "|" + path + "|" + vid;
      if (!seen.has(ekey)) {
        seen.add(ekey);
        edges.add({ id: ekey, from: fid, to: vid, label: shortPred(path) });
      }
    }
  }
  state.shaclNet = new vis.Network($("shacl-graph-canvas"), { nodes, edges }, graphOptions());
}

function renderShaclReport(json, ms) {
  const conforms = json.head && json.head.conforms === true;
  const badge = $("shacl-conforms");
  badge.hidden = false;
  badge.className = "conforms-badge " + (conforms ? "conforms-true" : "conforms-false");
  badge.textContent = conforms ? "✓ conforms" : "✗ 违例";
  $("shacl-report-empty").hidden = true;
  $("shacl-report").hidden = false;
  lastRows = (json.results && json.results.bindings) || [];
  severityFilter = null;
  renderSeverityFilters(lastRows);
  renderShaclTable();
  renderShaclGraph(lastRows);
  setStatus(
    "shacl-status",
    (conforms ? "conforms=true" : "conforms=false · 违例 " + lastRows.length + " 条") + " · " + fmtMs(ms)
  );
}

async function executeShacl() {
  if($("btn-run-shacl").disabled)return;
  const scope=captureContext();
  if(!scope.dataset)return;
  const shapes = editor.value.trim();
  if (!shapes) {
    setStatus("shacl-status", "空 shapes——粘贴 Turtle 或点「内置示例 shapes」");
    return;
  }
  const graph = $("shacl-graph").value.trim();
  if (graph && !isSafeIri(graph)) {
    showError("shacl-error", "非法数据图 IRI");
    return;
  }
  const btn = $("btn-run-shacl");
  btn.disabled = true;
  hideError("shacl-error");
  setStatus("shacl-status", "校验中…");
  const started = performance.now();
  try {
    const { status, body } = await runShacl(shapes, graph || null);
    const ms = Math.round(performance.now() - started);
    /* 200 = conforms；422 = 违例报告（正常业务结果，非请求失败）；其余为错误 */
    if (status === 200 || status === 422) {
      renderShaclReport(JSON.parse(body), ms);
    } else {
      setStatus("shacl-status", "校验请求失败 · HTTP " + status);
      showError("shacl-error", "HTTP " + status + "\n" + body);
    }
  } catch (e) {
    if(!contextCurrent(scope)||isContextChanged(e))return;
    setStatus("shacl-status", "请求异常");
    showError("shacl-error", errText(e));
  } finally {
    if(contextCurrent(scope))btn.disabled = false;
  }
}

async function loadIronCityShapes() {
  const scope=captureContext();
  if(!scope.dataset)return;
  const btn = $("btn-load-ironcity-shapes");
  btn.disabled = true;
  hideError("shacl-error");
  try {
    const graphIri = "urn:example:iron-city:shapes";
    const { status, body } = await httpText(datasetUrl("/data?graph=" + encodeURIComponent(graphIri)));
    if (status !== 200) throw new Error("HTTP " + status + "\n" + body);
    editor.value = repairBareBnodeLabels(body);
    setStatus("shacl-status", "已拉取 " + graphIri + "（GSP GET，" + body.length + " 字符）");
  } catch (e) {
    if(!contextCurrent(scope)||isContextChanged(e))return;
    showError("shacl-error", "拉取 iron-city shapes 失败（该图为批 I T1 语料播种产物，未播种时 404）：" + errText(e));
  } finally {
    if(contextCurrent(scope))btn.disabled = false;
  }
}

export function initShaclPanel() {
  document.addEventListener("rena:context-changed",()=>{editor.value="";$("shacl-graph").value="";});
  editor = createEditor(document.querySelector('[data-editor="shacl"]'), {
    label: "SHACL shapes 文本",
    placeholder: "@prefix sh: <http://www.w3.org/ns/shacl#> .",
  });
  $("btn-load-builtin-shapes").addEventListener("click", () => {
    editor.value = BUILTIN_SHAPES;
    hideError("shacl-error");
    setStatus("shacl-status", "已注入内置示例 shapes（内置常量模板，非网络加载；Character name 必填 + Event 时序）");
  });
  $("btn-load-ironcity-shapes").addEventListener("click", loadIronCityShapes);
  $("btn-run-shacl").addEventListener("click", executeShacl);
  editor.onKeydown((e) => {
    if ((e.ctrlKey || e.metaKey) && e.key === "Enter") {
      e.preventDefault();
      executeShacl();
    }
  });
}
