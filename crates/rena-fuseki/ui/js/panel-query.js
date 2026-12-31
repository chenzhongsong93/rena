/* rena 控制台 panel-query.js——SPARQL 查询工作台（批 BN 企业级化）
 * 增量面：Accept 四/六出口协商（csv/tsv 落盘下载）+ EXPLAIN 计划树 +
 * EXPLAIN ANALYZE 运行时统计 + 结果分页 + 复制 curl + 历史/收藏双栏。
 * 消费端点：POST /dataset/{ds}/query（?explain=true&analyze=true 既有面）。 */
"use strict";
import {captureContext,contextCurrent,isContextChanged} from "./request-context.js";

import { $, el, clearChildren, setStatus, showError, hideError, errText, fmtMs, timeNow, downloadText, copyText, toast, formModal } from "./dom.js";
import { state, HISTORY_KEY, SAVED_KEY, HISTORY_MAX, SAVED_MAX, loadList, saveList } from "./state.js";
import { runQuery, detectForm, shortIri, parseNTriples, ACCEPT, currentDs } from "./api.js";
import { createEditor } from "./highlight.js";
import { graphOptions, addTriplesToGraph, recolorNodes } from "./graph.js";

const PAGE_SIZE = 200;
const SELECT_MAX_RENDER = 5000; // 解析入内存上限（渲染走分页，超出截断提示）

let editor = null;

/* ---------------- 历史 / 收藏 ---------------- */

function pushHistory(entry) {
  const list = loadList(HISTORY_KEY);
  list.unshift(entry);
  saveList(HISTORY_KEY, list, HISTORY_MAX);
  renderHistory();
}

function renderHistory() {
  const ul = $("history-list");
  clearChildren(ul);
  /* 读取路径与写入同 cap（批 I T6 双审 B I-3）——投毒者手写超长数组不爆量 */
  const list = loadList(HISTORY_KEY).slice(0, HISTORY_MAX);
  if (!list.length) {
    const li = el("li", "history-item");
    li.appendChild(el("div", "hi-meta", "暂无历史（上限 " + HISTORY_MAX + " 条，仅存本机浏览器）"));
    ul.appendChild(li);
    return;
  }
  for (const item of list) {
    if (!item || typeof item !== "object") continue;
    const li = el("li", "history-item");
    const meta =
      (item.ts || "") + " · " + (item.form || "?") + " · " +
      (item.rows !== undefined ? item.rows + " 行 · " : "") + (item.ms || "?") + " ms";
    const metaRow = el("div", "hi-meta");
    metaRow.appendChild(el("span", "", meta));
    metaRow.appendChild(el("span", "", item.ds || ""));
    li.appendChild(metaRow);
    li.appendChild(el("div", "hi-query", item.query || ""));
    li.addEventListener("click", () => {
      editor.value = item.query || "";
      editor.focus();
    });
    ul.appendChild(li);
  }
}

function renderSaved() {
  const ul = $("saved-list");
  clearChildren(ul);
  const list = loadList(SAVED_KEY).slice(0, SAVED_MAX);
  if (!list.length) {
    const li = el("li", "history-item");
    li.appendChild(el("div", "hi-meta", "暂无收藏（编辑器工具条「收藏」命名保存）"));
    ul.appendChild(li);
    return;
  }
  for (const item of list) {
    if (!item || typeof item !== "object") continue;
    const li = el("li", "history-item");
    const metaRow = el("div", "hi-meta");
    metaRow.appendChild(el("span", "", item.name || "未命名"));
    const del = el("span", "hi-del", "删除");
    del.addEventListener("click", (e) => {
      e.stopPropagation();
      const cur = loadList(SAVED_KEY).filter((x) => x !== item && x.name !== item.name);
      saveList(SAVED_KEY, cur, SAVED_MAX);
      renderSaved();
    });
    metaRow.appendChild(del);
    li.appendChild(metaRow);
    li.appendChild(el("div", "hi-query", item.query || ""));
    li.addEventListener("click", () => {
      editor.value = item.query || "";
      editor.focus();
    });
    ul.appendChild(li);
  }
}

async function saveCurrentQuery() {
  const q = editor.value.trim();
  if (!q) {
    toast("warn", "空查询", "编辑器为空，无可收藏内容");
    return;
  }
  const values = await formModal({
    title: "收藏查询",
    okLabel: "收藏",
    fields: [{ key: "name", label: "名称", placeholder: "如：全图计数 / 角色清单" }],
  });
  if (!values) return;
  const list = loadList(SAVED_KEY);
  list.unshift({ name: values.name || "未命名", query: q, ts: timeNow(), ds: currentDs() });
  saveList(SAVED_KEY, list, SAVED_MAX);
  renderSaved();
  switchRail("saved");
  toast("ok", "已收藏", values.name || "未命名");
}

function switchRail(which) {
  $("history-list").hidden = which !== "history";
  $("saved-list").hidden = which !== "saved";
  for (const btn of $("rail-tabs").querySelectorAll(".tab-btn")) {
    btn.classList.toggle("is-active", btn.dataset.rail === which);
  }
  if (which === "saved") renderSaved();
  else renderHistory();
}

/* ---------------- 结果渲染 ---------------- */

function renderChips(chips) {
  const row = $("query-chips");
  clearChildren(row);
  for (const c of chips) row.appendChild(el("span", "chip" + (c.accent ? " chip-accent" : ""), c.text));
}

function resetResultPanes() {
  $("result-empty").hidden = true;
  $("result-table-wrap").hidden = true;
  $("result-pager").hidden = true;
  $("result-graph-wrap").hidden = true;
  $("result-ask").hidden = true;
}

function switchResultView(which) {
  $("view-auto").hidden = which !== "view-auto";
  $("view-raw").hidden = which !== "view-raw";
  $("view-plan").hidden = which !== "view-plan";
  for (const btn of $("result-tabs").querySelectorAll(".tab-btn")) {
    if (btn.dataset.view) btn.classList.toggle("is-active", btn.dataset.view === which);
  }
}

function renderSelectPage() {
  const json = state.lastResult;
  const table = $("result-table");
  clearChildren(table);
  const vars = (json.head && json.head.vars) || [];
  const rows = (json.results && json.results.bindings) || [];
  const thead = el("thead");
  const trh = el("tr");
  for (const v of vars) trh.appendChild(el("th", "", v));
  thead.appendChild(trh);
  table.appendChild(thead);
  const tbody = el("tbody");
  const pages = Math.max(1, Math.ceil(rows.length / PAGE_SIZE));
  if (state.page >= pages) state.page = pages - 1;
  const from = state.page * PAGE_SIZE;
  const shown = rows.slice(from, from + PAGE_SIZE);
  for (const row of shown) {
    const tr = el("tr");
    for (const v of vars) {
      const term = row[v];
      let cls = "cell-lit";
      let text = "";
      if (term) {
        text = term.value !== undefined ? term.value : "";
        if (term.type === "uri") cls = "cell-iri";
        else if (term.type === "bnode") cls = "cell-bnode";
        if (term["xml:lang"]) text += "@" + term["xml:lang"];
        else if (term.datatype) text += "^^" + shortIri(term.datatype);
      }
      tr.appendChild(el("td", cls, text));
    }
    tbody.appendChild(tr);
  }
  table.appendChild(tbody);
  $("result-table-wrap").hidden = false;
  const pager = $("result-pager");
  if (rows.length > PAGE_SIZE) {
    pager.hidden = false;
    $("page-info").textContent =
      "第 " + (state.page + 1) + "/" + pages + " 页 · 行 " + (from + 1) + "-" +
      Math.min(from + PAGE_SIZE, rows.length) + " / 共 " + rows.length;
  } else {
    pager.hidden = true;
  }
}

function renderAskCard(b) {
  const n = $("result-ask");
  n.className = "ask-card " + (b ? "ask-true" : "ask-false");
  n.textContent = b ? "TRUE" : "FALSE";
  n.hidden = false;
}

function renderQueryGraph(triples) {
  $("result-graph-wrap").hidden = false;
  const nodes = new vis.DataSet();
  const edges = new vis.DataSet();
  const typeMap = new Map();
  addTriplesToGraph(nodes, edges, triples, typeMap);
  recolorNodes(nodes, typeMap);
  if (state.queryNet) state.queryNet.destroy();
  state.queryNet = new vis.Network($("query-graph"), { nodes, edges }, graphOptions());
  return { nodes: nodes.length, edges: edges.length };
}

function renderRaw() {
  $("result-raw").textContent = state.lastRaw || "（尚无响应——先执行一次查询）";
}

/* 计划树：通用 JSON 递归渲染（op/kind/type 首字符串键为节点名） */
function renderPlanTree(container, node) {
  clearChildren(container);
  const build = (val, parent) => {
    if (val === null || typeof val !== "object") {
      parent.appendChild(el("div", "plan-node plan-meta", String(val)));
      return;
    }
    if (Array.isArray(val)) {
      for (const item of val) build(item, parent);
      return;
    }
    const name = val.op || val.kind || val.type || val.operator || null;
    const head = el("div", "plan-node");
    const headRow = el("div", "plan-node-head");
    const children = Object.entries(val).filter(
      ([k, v]) => v && typeof v === "object" && k !== "stats"
    );
    if (children.length) headRow.appendChild(el("span", "ic ic-caret-down"));
    headRow.appendChild(el("span", "plan-kind", name || "node"));
    const scalars = Object.entries(val)
      .filter(([k, v]) => typeof v !== "object" && k !== "op" && k !== "kind" && k !== "type")
      .map(([k, v]) => k + "=" + String(v));
    if (scalars.length) headRow.appendChild(el("span", "plan-meta", scalars.join("  ")));
    if (val.stats && typeof val.stats === "object") {
      const stat = Object.entries(val.stats).map(([k, v]) => k + "=" + String(v)).join("  ");
      headRow.appendChild(el("span", "plan-meta", "〔" + stat + "〕"));
    }
    head.appendChild(headRow);
    if (children.length) {
      const kids = el("div", "plan-children");
      for (const [, v] of children) build(v, kids);
      head.appendChild(kids);
      headRow.addEventListener("click", () => {
        kids.hidden = !kids.hidden;
        const caret = headRow.querySelector(".ic");
        if (caret) caret.className = kids.hidden ? "ic ic-caret-right" : "ic ic-caret-down";
      });
    }
    parent.appendChild(head);
  };
  build(node, container);
}

async function runExplain(analyze) {
  const scope=captureContext();
  if(!scope.dataset)return;
  const sparql = editor.value.trim();
  if (!sparql) {
    setStatus("query-status", "空查询——请输入 SPARQL");
    return;
  }
  hideError("query-error");
  const started = performance.now();
  setStatus("query-status", (analyze ? "EXPLAIN ANALYZE" : "EXPLAIN") + " 执行中…");
  try {
    const { status, body } = await runQuery(sparql, null, { explain: true, analyze });
    const ms = Math.round(performance.now() - started);
    if (status !== 200) {
      setStatus("query-status", "EXPLAIN 失败 · HTTP " + status + " · " + ms + " ms");
      showError("query-error", "HTTP " + status + "\n" + body);
      return;
    }
    const json = JSON.parse(body);
    renderPlanTree($("plan-tree"), json);
    switchResultView("view-plan");
    renderChips([{ text: analyze ? "ANALYZE" : "EXPLAIN", accent: true }, { text: ms + " ms" }]);
    setStatus("query-status", (analyze ? "EXPLAIN ANALYZE" : "EXPLAIN") + " · " + fmtMs(ms));
  } catch (e) {
    if(!contextCurrent(scope)||isContextChanged(e))return;
    setStatus("query-status", "请求异常");
    showError("query-error", errText(e));
  }
}

/* Accept 协商 → 渲染分派：
 * auto = SELECT/ASK→json 表格/布尔卡；CONSTRUCT/DESCRIBE→nt 图；
 * csv/tsv = 直接落盘下载；xml/jsonld/trig/nq/turtle/rdfxml = 原始文本视图 */
function resolveAccept(form) {
  const sel = $("query-accept").value;
  if (sel === "auto") {
    return form === "CONSTRUCT" || form === "DESCRIBE" ? { key: "nt", mime: ACCEPT.nt } : { key: "json", mime: ACCEPT.json };
  }
  return { key: sel, mime: ACCEPT[sel] };
}

async function executeQuery() {
  if($("btn-run-query").disabled)return;
  const scope=captureContext();
  if(!scope.dataset)return;
  const sparql = editor.value.trim();
  if (!sparql) {
    setStatus("query-status", "空查询——请输入 SPARQL");
    return;
  }
  const btn = $("btn-run-query");
  btn.disabled = true;
  hideError("query-error");
  const form = detectForm(sparql);
  const accept = resolveAccept(form);
  const started = performance.now();
  setStatus("query-status", form + " 执行中…");
  try {
    const { status, body } = await runQuery(sparql, accept.mime, null);
    const ms = Math.round(performance.now() - started);
    if (status !== 200) {
      setStatus("query-status", form + " 失败 · HTTP " + status + " · " + ms + " ms");
      showError("query-error", "HTTP " + status + "\n" + body);
      return;
    }
    state.lastRaw = body;
    state.lastRawMeta = {
      filename: "result-" + form.toLowerCase() + "." + (accept.key === "json" ? "json" : accept.key === "nt" ? "nt" : accept.key === "turtle" ? "ttl" : accept.key),
      mime: accept.mime || "text/plain",
    };
    resetResultPanes();
    switchResultView("view-auto");
    let rows = 0;
    if (accept.key === "csv" || accept.key === "tsv") {
      downloadText(state.lastRawMeta.filename, body, accept.mime);
      setStatus("query-status", form + " · 已下载 " + body.length + " 字符 · " + ms + " ms");
      $("result-empty").hidden = false;
      $("result-empty").textContent = "结果已按 " + accept.key.toUpperCase() + " 落盘下载（原始视图可回看）";
    } else if (accept.key !== "json" && accept.key !== "nt") {
      switchResultView("view-raw");
      renderRaw();
      setStatus("query-status", form + " · " + body.length + " 字符 · " + ms + " ms");
    } else if (form === "ASK") {
      const json = JSON.parse(body);
      renderAskCard(json.boolean === true);
      setStatus("query-status", "ASK · " + (json.boolean === true) + " · " + ms + " ms");
      renderChips([{ text: "ASK", accent: true }, { text: String(json.boolean === true) }, { text: ms + " ms" }]);
    } else if (form === "SELECT") {
      const json = JSON.parse(body);
      const total = ((json.results && json.results.bindings) || []).length;
      state.lastResult = total > SELECT_MAX_RENDER
        ? { head: json.head, results: { bindings: json.results.bindings.slice(0, SELECT_MAX_RENDER) } }
        : json;
      state.page = 0;
      renderSelectPage();
      rows = total;
      setStatus("query-status", "SELECT · " + total + " 行 · " + ms + " ms" +
        (total > SELECT_MAX_RENDER ? "（渲染截断 " + SELECT_MAX_RENDER + "）" : ""));
      renderChips([
        { text: "SELECT", accent: true },
        { text: total + " 行" },
        { text: ms + " ms" },
      ]);
    } else {
      const triples = parseNTriples(body);
      const g = renderQueryGraph(triples);
      rows = triples.length;
      setStatus("query-status",
        form + " · " + triples.length + " 三元组 · 节点 " + g.nodes + " · 边 " + g.edges + " · " + ms + " ms");
      renderChips([
        { text: form, accent: true },
        { text: triples.length + " 三元组" },
        { text: "节点 " + g.nodes },
        { text: ms + " ms" },
      ]);
    }
    pushHistory({ ts: timeNow(), form, rows, ms, query: sparql, ds: scope.dataset });
  } catch (e) {
    if(!contextCurrent(scope)||isContextChanged(e))return;
    setStatus("query-status", "请求异常");
    showError("query-error", errText(e));
  } finally {
    if(contextCurrent(scope))btn.disabled = false;
  }
}

function copyCurl() {
  const q = editor.value;
  const accept = resolveAccept(detectForm(q));
  const url = location.origin + "/dataset/" + currentDs() + "/query";
  const curl =
    "curl -X POST '" + url + "' \\\n" +
    "  -H 'Content-Type: application/sparql-query' \\\n" +
    "  -H 'Accept: " + accept.mime + "' \\\n" +
    "  --data-binary @query.rq";
  copyText(curl).then((ok) => {
    toast(ok ? "ok" : "warn", ok ? "已复制 curl" : "复制失败", ok ? "查询体存为 query.rq 后可直接执行" : "浏览器剪贴板不可用");
  });
}

/* 供总览/命令面板复用：切到查询台并装填 */
export function openQuery(sparql) {
  if (sparql !== undefined) editor.value = sparql;
  document.querySelector('.nav-btn[data-panel="panel-query"]').click();
  editor.focus();
}

export function initQueryPanel() {
  document.addEventListener("rena:context-changed",()=>{editor.value="";renderHistory();renderSaved();});
  editor = createEditor(document.querySelector('[data-editor="query"]'), {
    label: "SPARQL 查询编辑器",
    value:
      "PREFIX novel: <https://novelos.dev/ns/>\n" +
      "SELECT ?s ?p ?o\n" +
      "WHERE { ?s ?p ?o }\n" +
      "LIMIT 25\n",
  });
  $("btn-run-query").addEventListener("click", executeQuery);
  $("btn-insert-prefix").addEventListener("click", () => {
    const tpl =
      "PREFIX novel: <https://novelos.dev/ns/>\n" +
      "PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>\n" +
      "PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>\n";
    if (!editor.value.includes("PREFIX novel:")) editor.value = tpl + editor.value;
    editor.focus();
  });
  $("btn-explain").addEventListener("click", () => runExplain(false));
  $("btn-analyze").addEventListener("click", () => runExplain(true));
  $("btn-curl").addEventListener("click", copyCurl);
  $("btn-save-query").addEventListener("click", saveCurrentQuery);
  $("btn-download").addEventListener("click", () => {
    if (!state.lastRaw) {
      toast("warn", "无结果", "先执行一次查询再下载");
      return;
    }
    downloadText(state.lastRawMeta.filename, state.lastRaw, state.lastRawMeta.mime);
  });
  $("btn-clear-history").addEventListener("click", () => {
    saveList(HISTORY_KEY, [], HISTORY_MAX);
    renderHistory();
  });
  $("btn-page-prev").addEventListener("click", () => {
    if (state.page > 0) {
      state.page -= 1;
      renderSelectPage();
    }
  });
  $("btn-page-next").addEventListener("click", () => {
    state.page += 1;
    renderSelectPage();
  });
  editor.onKeydown((e) => {
    if ((e.ctrlKey || e.metaKey) && e.key === "Enter") {
      e.preventDefault();
      executeQuery();
    }
  });
  for (const btn of $("result-tabs").querySelectorAll(".tab-btn")) {
    if (!btn.dataset.view) continue;
    btn.addEventListener("click", () => {
      switchResultView(btn.dataset.view);
      if (btn.dataset.view === "view-raw") renderRaw();
    });
  }
  for (const btn of $("rail-tabs").querySelectorAll(".tab-btn")) {
    btn.addEventListener("click", () => switchRail(btn.dataset.rail));
  }
  renderHistory();
}
