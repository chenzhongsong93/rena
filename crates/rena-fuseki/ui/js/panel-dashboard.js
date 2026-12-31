/* rena 控制台 panel-dashboard.js——总览（批 BN 新增面板）
 * KPI 卡（GSAP count-up）+ 数据集速览 + 服务态 + 最近查询。
 * 消费：/$/server、/$/ready、/$/metrics、每库 COUNT（全部既有端点）。 */
"use strict";

import { $, el, clearChildren, fmtNum, errText } from "./dom.js";
import { state, HISTORY_KEY, loadList } from "./state.js";
import { serverInfo, ready, metricsText, countQuads, listDatasets } from "./api.js";
import * as motion from "./motion.js";
import { openQuery } from "./panel-query.js";
import { createDatasetModal } from "./panel-datasets.js";

async function refreshDashboard() {
  /* 服务态 */
  serverInfo()
    .then(({ status, body }) => {
      if (status !== 200) return;
      const j = JSON.parse(body);
      $("svc-name").textContent = j.name || "rena-fuseki";
      $("svc-version").textContent = j.version || "—";
      $("side-version").textContent = "v" + (j.version || "?");
    })
    .catch(() => {});
  ready()
    .then(({ status, body }) => {
      const n = $("svc-ready");
      if (status === 200) {
        n.textContent = "ready（" + (JSON.parse(body).datasets ?? "?") + " 库）";
        n.style.color = "var(--success)";
      } else {
        n.textContent = "not ready（HTTP " + status + "）";
        n.style.color = "var(--danger)";
      }
    })
    .catch(() => {});
  const pingStart = performance.now();
  fetch("/$/ping")
    .then((r) => {
      $("svc-ping").textContent = r.status === 200 ? Math.round(performance.now() - pingStart) + " ms" : "HTTP " + r.status;
    })
    .catch(() => {
      $("svc-ping").textContent = "不可达";
    });

  /* 数据集速览 + KPI */
  try {
    const { status, body } = await listDatasets();
    if (status !== 200) throw new Error("HTTP " + status);
    state.datasets = JSON.parse(body).datasets || [];
    motion.countUp($("kpi-datasets"), String(state.datasets.length));
    $("kpi-datasets-sub").textContent = "已注册（/$/datasets）";
    renderDashTable();
  } catch (e) {
    $("kpi-datasets").textContent = "—";
    $("kpi-datasets-sub").textContent = errText(e);
  }

  /* 请求总量 / 5xx（metrics 正则抽行——不回注 HTML，纯文本解析） */
  try {
    const { status, body } = await metricsText();
    if (status !== 200) throw new Error("HTTP " + status);
    const re = /^rena_http_requests_total\{endpoint="([^"]+)",status_class="([^"]+)"\} (\d+)$/gm;
    let m;
    let total = 0;
    let err5xx = 0;
    while ((m = re.exec(body)) !== null) {
      const n = Number(m[3]);
      total += n;
      if (m[2].startsWith("5")) err5xx += n;
    }
    motion.countUp($("kpi-requests"), String(total));
    motion.countUp($("kpi-errors"), String(err5xx));
  } catch (_e) {
    $("kpi-requests").textContent = "—";
    $("kpi-errors").textContent = "—";
  }

  renderRecent();
}

function renderDashTable() {
  const table = $("dash-datasets-table");
  clearChildren(table);
  const thead = el("thead");
  const trh = el("tr");
  for (const c of ["dataset", "三元组数", ""]) trh.appendChild(el("th", "", c));
  thead.appendChild(trh);
  table.appendChild(thead);
  const tbody = el("tbody");
  if (!state.datasets.length) {
    const tr = el("tr");
    const td = el("td", "cell-lit", "（无数据集——右上「新建数据集」）");
    td.colSpan = 3;
    tr.appendChild(td);
    tbody.appendChild(tr);
  }
  let triplesTotal = 0;
  let counted = 0;
  for (const ds of state.datasets) {
    const tr = el("tr");
    tr.appendChild(el("td", "cell-iri mono", ds));
    const tdCount = el("td", "cell-lit mono", "…");
    tr.appendChild(tdCount);
    const tdOpen = el("td");
    const open = el("button", "btn btn-ghost", "查询");
    open.type = "button";
    open.addEventListener("click", () => {
      const sel = $("ds-select");
      sel.value = ds;
      sel.dispatchEvent(new Event("change"));
      openQuery();
    });
    tdOpen.appendChild(open);
    tr.appendChild(tdOpen);
    tbody.appendChild(tr);
    countQuads(ds)
      .then(({ status, body }) => {
        if (status === 200) {
          const n = JSON.parse(body).results.bindings[0]?.n;
          if (n) {
            tdCount.textContent = fmtNum(Number(n.value));
            triplesTotal += Number(n.value);
          } else {
            tdCount.textContent = "?";
          }
        } else {
          tdCount.textContent = "n/a";
        }
      })
      .catch(() => {
        tdCount.textContent = "n/a";
      })
      .finally(() => {
        counted += 1;
        if (counted === state.datasets.length && triplesTotal > 0) {
          motion.countUp($("kpi-triples"), String(triplesTotal));
          $("kpi-triples-sub").textContent = "全库合计（COUNT 逐库探）";
        } else if (counted === state.datasets.length) {
          $("kpi-triples").textContent = "0";
        }
      });
  }
  if (!state.datasets.length) $("kpi-triples").textContent = "0";
  table.appendChild(tbody);
}

function renderRecent() {
  const ul = $("dash-recent");
  clearChildren(ul);
  const list = loadList(HISTORY_KEY).slice(0, 6);
  if (!list.length) {
    const li = el("li", "history-item");
    li.appendChild(el("div", "hi-meta", "暂无查询历史（查询工作台执行后此处呈现）"));
    ul.appendChild(li);
    return;
  }
  for (const item of list) {
    const li = el("li", "history-item");
    const meta = el("div", "hi-meta");
    meta.appendChild(el("span", "", (item.ts || "") + " · " + (item.form || "?")));
    meta.appendChild(el("span", "", (item.ms || "?") + " ms"));
    li.appendChild(meta);
    li.appendChild(el("div", "hi-query", item.query || ""));
    li.addEventListener("click", () => openQuery(item.query || ""));
    ul.appendChild(li);
  }
}

export function initDashboardPanel() {
  $("btn-dash-refresh").addEventListener("click", refreshDashboard);
  $("btn-dash-create").addEventListener("click", createDatasetModal);
}

export { refreshDashboard };
