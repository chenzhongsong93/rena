/* rena 控制台 panel-datasets.js——数据集管理（批 BN 新增面板）
 * 列表（名称 + 三元组数 + 行内操作）+ 建库模态（白名单本地预检）+
 * 删库二次确认 + compact。消费：GET|POST|DELETE /$/datasets、
 * POST /$/datasets/{ds}/compact、每库 COUNT 查询（全部既有端点）。 */
"use strict";

import { $, el, clearChildren, showError, hideError, errText, toast, confirmModal, formModal, fmtNum } from "./dom.js";
import { state } from "./state.js";
import { listDatasets, createDataset, deleteDataset, compactDataset, countQuads } from "./api.js";

const NAME_RE = /^[A-Za-z0-9][A-Za-z0-9_-]{0,127}$/;

async function refreshDatasets() {
  hideError("datasets-error");
  try {
    const { status, body } = await listDatasets();
    if (status !== 200) throw new Error("HTTP " + status + "\n" + body);
    state.datasets = (JSON.parse(body).datasets || []);
    renderTable();
  } catch (e) {
    showError("datasets-error", "数据集列表拉取失败：" + errText(e));
  }
}

function renderTable() {
  const table = $("datasets-table");
  clearChildren(table);
  const thead = el("thead");
  const trh = el("tr");
  for (const c of ["dataset", "三元组数", "操作"]) trh.appendChild(el("th", "", c));
  thead.appendChild(trh);
  table.appendChild(thead);
  const tbody = el("tbody");
  if (!state.datasets.length) {
    const tr = el("tr");
    const td = el("td", "cell-lit", "（无已注册数据集——右上角「新建数据集」创建）");
    td.colSpan = 3;
    tr.appendChild(td);
    tbody.appendChild(tr);
  }
  for (const ds of state.datasets) {
    const tr = el("tr");
    tr.appendChild(el("td", "cell-iri mono", ds));
    const tdCount = el("td", "cell-lit mono", "…");
    tr.appendChild(tdCount);
    const tdOps = el("td");
    const row = el("div", "row-actions");
    const open = el("button", "btn btn-ghost", "打开");
    open.type = "button";
    open.addEventListener("click", () => {
      const sel = $("ds-select");
      sel.value = ds;
      sel.dispatchEvent(new Event("change"));
      document.querySelector('.nav-btn[data-panel="panel-query"]').click();
    });
    const compact = el("button", "btn btn-ghost", "compact");
    compact.type = "button";
    compact.addEventListener("click", async () => {
      compact.disabled = true;
      try {
        const r = await compactDataset(ds);
        if (r.status === 200) toast("ok", "compact 完成", ds);
        else toast("err", "compact 失败", "HTTP " + r.status + " " + r.body);
      } catch (e) {
        toast("err", "compact 异常", errText(e));
      } finally {
        compact.disabled = false;
      }
    });
    const del = el("button", "btn btn-danger", "删除");
    del.type = "button";
    del.addEventListener("click", async () => {
      const ok = await confirmModal({
        title: "删除数据集",
        body: "将摘除 " + ds + " 的注册（disk 数据目录保留，同名重建即恢复）。是否继续？",
        okLabel: "删除",
        danger: true,
      });
      if (!ok) return;
      try {
        const r = await deleteDataset(ds);
        if (r.status === 200) {
          toast("ok", "已删除", ds);
          await refreshDatasets();
          document.dispatchEvent(new CustomEvent("rena:datasets-changed"));
        } else {
          toast("err", "删除失败", "HTTP " + r.status + " " + r.body);
        }
      } catch (e) {
        toast("err", "删除异常", errText(e));
      }
    });
    row.appendChild(open);
    row.appendChild(compact);
    row.appendChild(del);
    tdOps.appendChild(row);
    tr.appendChild(tdOps);
    tbody.appendChild(tr);
    /* 每 dataset COUNT 独立探：失败标 n/a 不拖垮整表 */
    countQuads(ds)
      .then(({ status, body }) => {
        if (status === 200) {
          const json = JSON.parse(body);
          const n = json.results.bindings[0] && json.results.bindings[0].n;
          tdCount.textContent = n ? fmtNum(Number(n.value)) : "?";
        } else {
          tdCount.textContent = "n/a";
        }
      })
      .catch(() => {
        tdCount.textContent = "n/a";
      });
  }
  table.appendChild(tbody);
}

export async function createDatasetModal() {
  const values = await formModal({
    title: "新建数据集",
    okLabel: "创建",
    fields: [
      {
        key: "name",
        label: "名称（dbName）",
        placeholder: "如 iron-city / 项目代号",
        validate: (v) => (NAME_RE.test(v) ? null : "白名单：^[A-Za-z0-9][A-Za-z0-9_-]{0,127}$"),
      },
      {
        key: "type",
        label: "引擎（dbType）",
        type: "select",
        options: [
          { value: "rena-disk", label: "rena-disk（自研持久化引擎）" },
          { value: "rena-mem", label: "rena-mem（自研内存引擎）" },
        ],
      },
      { key: "union", label: "unionDefaultGraph（无 GRAPH 子句查询并入全部命名图）", type: "checkbox", value: false },
    ],
  });
  if (!values) return;
  try {
    const r = await createDataset(values.name, values.type, values.union);
    if (r.status === 200) {
      toast("ok", "数据集已创建", values.name);
      await refreshDatasets();
      document.dispatchEvent(new CustomEvent("rena:datasets-changed"));
    } else {
      toast("err", "创建失败", "HTTP " + r.status + " " + r.body);
    }
  } catch (e) {
    toast("err", "创建异常", errText(e));
  }
}

export function initDatasetsPanel() {
  $("btn-ds-refresh").addEventListener("click", refreshDatasets);
  $("btn-ds-create").addEventListener("click", createDatasetModal);
}

export { refreshDatasets };
