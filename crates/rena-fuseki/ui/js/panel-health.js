/* rena 控制台 panel-health.js——可观测面板（批 BN 企业级化）
 * 八探针矩阵（批 I 语义保留）+ /$/ready 徽标 + metrics 状态类分布条 +
 * 指标明细表（10s 自动刷新开关）+ neurosym models 表（404=未挂载如实呈现）。
 * 消费：/$/ping、/$/server、/$/metrics、/$/ready、/ui、query/update/GSP/shacl
 * 探针、/$/neurosym/models（全部既有端点）。 */
"use strict";

import { $, el, clearChildren, hideError, showError, errText } from "./dom.js";
import { state } from "./state.js";
import { httpText, datasetUrl, ready as fetchReady, metricsText, neurosymModels } from "./api.js";
import * as motion from "./motion.js";

const PROBES = [
  { key: "ping", label: "/$/ping", run: () => probeGet("/$/ping", 200) },
  { key: "server", label: "/$/server", run: () => probeGet("/$/server", 200) },
  { key: "metrics", label: "/$/metrics", run: () => probeGet("/$/metrics", 200) },
  { key: "ui", label: "/ui", run: () => probeGet("/ui", 200) },
  {
    key: "query", label: "query", run: () =>
      probePost(datasetUrl("/query"), "ASK { ?s ?p ?o }", "application/sparql-query", 200),
  },
  {key:"context",label:"权限与能力",run:()=>probeGet("/$/ui/context",200)},
  { key: "gsp", label: "GSP data", run: () => probeGet(datasetUrl("/data?default"), 200) },
  {
    key: "shacl", label: "shacl", run: () =>
      probePost(
        datasetUrl("/shacl?format=json"),
        "@prefix sh: <http://www.w3.org/ns/shacl#> .",
        "text/turtle",
        200
      ),
  },
];

async function probeGet(url, expect) {
  const started = performance.now();
  try {
    const resp = await httpText(url);
    return { ok: resp.status === expect, ms: Math.round(performance.now() - started) };
  } catch (_e) {
    return { ok: false, ms: Math.round(performance.now() - started) };
  }
}

async function probePost(url, body, contentType, expect) {
  const started = performance.now();
  try {
    const resp = await httpText(url, { method: "POST", headers: { "Content-Type": contentType }, body });
    return { ok: resp.status === expect, ms: Math.round(performance.now() - started) };
  } catch (_e) {
    return { ok: false, ms: Math.round(performance.now() - started) };
  }
}

function renderProbeCell(name) {
  const cell = el("div", "probe-cell");
  cell.id = "probe-" + name;
  cell.appendChild(el("span", "led led-probe"));
  cell.appendChild(el("span", "probe-name", name));
  cell.appendChild(el("span", "probe-ms", "…"));
  return cell;
}

async function refreshProbeMatrix() {
  const matrix = $("probe-matrix");
  if (!matrix.children.length) {
    for (const p of PROBES) matrix.appendChild(renderProbeCell(p.label));
  }
  await Promise.all(
    PROBES.map(async (p, idx) => {
      const cell = matrix.children[idx];
      const led = cell.querySelector(".led");
      const msEl = cell.querySelector(".probe-ms");
      led.className = "led led-probe";
      msEl.textContent = "…";
      const r = await p.run();
      led.className = "led " + (r.ok ? "led-ok" : "led-fail");
      cell.classList.toggle("probe-ok", r.ok);
      cell.classList.toggle("probe-fail", !r.ok);
      msEl.textContent = r.ms + " ms";
      motion.pulseCell(cell);
    })
  );
}

async function refreshReadyBadge() {
  const n = $("ready-badge");
  try {
    const { status, body } = await fetchReady();
    if (status === 200) {
      n.textContent = "ready";
      n.style.color = "var(--success)";
    } else {
      n.textContent = "not ready（HTTP " + status + "）：" + body.slice(0, 120);
      n.style.color = "var(--danger)";
    }
  } catch (_e) {
    n.textContent = "不可达";
    n.style.color = "var(--danger)";
  }
}

/* metrics 文本 → {endpoint, class, count} 行（纯文本正则，不回注 HTML） */
function parseMetrics(body) {
  const re = /^rena_http_requests_total\{endpoint="([^"]+)",status_class="([^"]+)"\} (\d+)$/gm;
  const rows = [];
  let m;
  while ((m = re.exec(body)) !== null) rows.push({ endpoint: m[1], klass: m[2], count: Number(m[3]) });
  return rows;
}

function renderMetricsBars(rows) {
  const wrap = $("metrics-bars");
  clearChildren(wrap);
  const byClass = new Map();
  for (const r of rows) byClass.set(r.klass, (byClass.get(r.klass) || 0) + r.count);
  const total = rows.reduce((a, r) => a + r.count, 0);
  if (!total) {
    wrap.appendChild(el("div", "empty-hint", "尚无请求样本"));
    return;
  }
  const order = ["2xx", "4xx", "5xx"];
  for (const cls of order) {
    const n = byClass.get(cls) || 0;
    const row = el("div", "mbar-row");
    row.appendChild(el("span", "mbar-label", cls));
    const track = el("div", "mbar-track");
    const fill = el("div", "mbar-fill mbar-" + cls);
    fill.style.width = Math.round((n / total) * 100) + "%";
    track.appendChild(fill);
    row.appendChild(track);
    row.appendChild(el("span", "mbar-count", n.toLocaleString("en-US") + " · " + Math.round((n / total) * 100) + "%"));
    wrap.appendChild(row);
  }
  const others = total - order.reduce((a, c) => a + (byClass.get(c) || 0), 0);
  if (others > 0) {
    const row = el("div", "mbar-row");
    row.appendChild(el("span", "mbar-label", "other"));
    const track = el("div", "mbar-track");
    const fill = el("div", "mbar-fill mbar-other");
    fill.style.width = Math.round((others / total) * 100) + "%";
    track.appendChild(fill);
    row.appendChild(track);
    row.appendChild(el("span", "mbar-count", String(others)));
    wrap.appendChild(row);
  }
}

async function refreshMetrics() {
  const table = $("metrics-table");
  clearChildren(table);
  const thead = el("thead");
  const trh = el("tr");
  for (const c of ["endpoint", "status_class", "count"]) trh.appendChild(el("th", "", c));
  thead.appendChild(trh);
  table.appendChild(thead);
  const tbody = el("tbody");
  try {
    const { status, body } = await metricsText();
    if (status !== 200) throw new Error("HTTP " + status);
    const rows = parseMetrics(body);
    renderMetricsBars(rows);
    if (!rows.length) {
      const tr = el("tr");
      const td = el("td", "cell-lit", "（尚无 rena_http_requests_total 样本）");
      td.colSpan = 3;
      tr.appendChild(td);
      tbody.appendChild(tr);
    }
    for (const r of rows) {
      const tr = el("tr");
      tr.appendChild(el("td", "cell-iri", r.endpoint));
      tr.appendChild(el("td", "cell-lit", r.klass));
      tr.appendChild(el("td", "cell-lit", String(r.count)));
      tbody.appendChild(tr);
    }
  } catch (e) {
    const tr = el("tr");
    const td = el("td", "cell-lit", "metrics 拉取失败：" + errText(e));
    td.colSpan = 3;
    tr.appendChild(td);
    tbody.appendChild(tr);
  }
  table.appendChild(tbody);
}

async function refreshModels() {
  const table = $("models-table");
  clearChildren(table);
  const thead = el("thead");
  const trh = el("tr");
  for (const c of ["model_id", "kind", "endpoint", "dim", "key"]) trh.appendChild(el("th", "", c));
  thead.appendChild(trh);
  table.appendChild(thead);
  const tbody = el("tbody");
  try {
    const { status, body } = await neurosymModels();
    if (status === 404) {
      const tr = el("tr");
      const td = el("td", "cell-lit", "（未挂载——CLI --embedding-provider / --scorer-provider 装配后可见）");
      td.colSpan = 5;
      tr.appendChild(td);
      tbody.appendChild(tr);
    } else if (status !== 200) {
      throw new Error("HTTP " + status);
    } else {
      const models = JSON.parse(body).models || [];
      if (!models.length) {
        const tr = el("tr");
        const td = el("td", "cell-lit", "（已挂载但无注册模型）");
        td.colSpan = 5;
        tr.appendChild(td);
        tbody.appendChild(tr);
      }
      for (const m of models) {
        const tr = el("tr");
        tr.appendChild(el("td", "cell-iri", m.model_id || ""));
        tr.appendChild(el("td", "cell-lit", m.kind || ""));
        tr.appendChild(el("td", "cell-lit", m.endpoint || ""));
        tr.appendChild(el("td", "cell-lit", m.dim === null || m.dim === undefined ? "—" : String(m.dim)));
        tr.appendChild(el("td", m.key === "redacted" ? "cell-lit" : "cell-bnode", m.key || ""));
        tbody.appendChild(tr);
      }
    }
  } catch (e) {
    const tr = el("tr");
    const td = el("td", "cell-lit", "拉取失败：" + errText(e));
    td.colSpan = 5;
    tr.appendChild(td);
    tbody.appendChild(tr);
  }
  table.appendChild(tbody);
}

function setAutoRefresh(on) {
  if (state.metricsTimer) {
    clearInterval(state.metricsTimer);
    state.metricsTimer = null;
  }
  if (on) {
    state.metricsTimer = setInterval(() => {
      if (state.panel === "panel-health") refreshMetrics();
    }, 10000);
  }
}

export async function refreshHealth() {
  hideError("health-error");
  try {
    await Promise.all([refreshProbeMatrix(), refreshReadyBadge(), refreshMetrics(), refreshModels()]);
  } catch (e) {
    showError("health-error", errText(e));
  }
}

export function initHealthPanel() {
  $("btn-health-refresh").addEventListener("click", refreshHealth);
  $("metrics-auto").addEventListener("change", (e) => setAutoRefresh(e.target.checked));
}
