/* rena 控制台 panel-data.js——数据管理（批 BN 新增面板）
 * GSP 四动词（GET 读入编辑器 / POST 追加 / PUT 替换 / DELETE 清空带确认）+
 * 七格式 Content-Type 分派 + SPARQL UPDATE 执行器（204 口径）。
 * 消费端点：/dataset/{ds}/data + /dataset/{ds}/update（全部既有）。 */
"use strict";
import {captureContext,contextCurrent,isContextChanged} from "./request-context.js";

import { $, setStatus, showError, hideError, errText, toast, confirmModal } from "./dom.js";
import { isSafeIri, gspGet, gspPut, gspPost, gspDelete, runUpdate } from "./api.js";
import {canWriteDataset} from "./state.js";
import { createEditor } from "./highlight.js";

let gspEditor = null;
let updateEditor = null;

/* 格式下拉 → Content-Type（RDFa 形态实际发 text/html，gsp.rs 分派表同形） */
function selectedContentType() {
  const v = $("gsp-format").value;
  if (v === "application/vnd.hdt") return "text/html"; // RDFa 装载通道
  return v;
}

function readGraph() {
  const g = $("gsp-graph").value.trim();
  if (g && !isSafeIri(g)) {
    showError("gsp-error", "非法图 IRI（含空白或 <>\"'{}|^` 字符）");
    return null;
  }
  hideError("gsp-error");
  return g;
}

async function doGet() {
  const scope=captureContext();
  if(!scope.dataset)return;
  const g = readGraph();
  if (g === null) return;
  setStatus("gsp-status", "读取中…");
  try {
    const { status, body } = await gspGet(g, null);
    if (status !== 200) throw new Error("HTTP " + status + "\n" + body);
    gspEditor.value = body;
    setStatus("gsp-status", "已读取 " + (g || "默认图") + " · " + body.length + " 字符");
    toast("ok", "GSP GET 完成", g || "默认图");
  } catch (e) {
    if(!contextCurrent(scope)||isContextChanged(e))return;
    setStatus("gsp-status", "读取失败");
    showError("gsp-error", errText(e));
  }
}

async function doWrite(verb) {
  const scope=captureContext();
  if(!scope.dataset||!canWriteDataset(scope.dataset))return;
  const g = readGraph();
  if (g === null) return;
  const body = gspEditor.value;
  if (!body.trim()) {
    toast("warn", "空内容", "编辑器为空——先粘贴/读取 RDF 内容");
    return;
  }
  const ct = selectedContentType();
  if(verb==="PUT"&&!await confirmModal({title:"替换整张图",body:"数据集："+scope.dataset+"\n目标图："+(g||"默认图")+"\n现有图内容将被完全替换。",danger:true,okLabel:"替换"}))return;
  if(!contextCurrent(scope))return;
  setStatus("gsp-status", verb + " 写入中…");
  try {
    const { status, body: respBody } = verb === "PUT" ? await gspPut(g, body, ct,scope.dataset) : await gspPost(g, body, ct,scope.dataset);
    if (status >= 200 && status < 300) {
      setStatus("gsp-status", verb + " 成功 · HTTP " + status + " · " + (g || "默认图") + " · " + body.length + " 字符");
      toast("ok", "GSP " + verb + " 成功", g || "默认图");
    } else {
      throw new Error("HTTP " + status + "\n" + respBody);
    }
  } catch (e) {
    if(!contextCurrent(scope)||isContextChanged(e))return;
    setStatus("gsp-status", verb + " 失败");
    showError("gsp-error", errText(e));
  }
}

async function doDelete() {
  const scope=captureContext();
  if(!scope.dataset||!canWriteDataset(scope.dataset))return;
  const g = readGraph();
  if (g === null) return;
  const ok = await confirmModal({
    title: "清空目标图",
    body: "数据集："+scope.dataset+"\n将 DELETE " + (g || "默认图") + " 的全部三元组（GSP DELETE 语义）。该操作即时生效，是否继续？",
    okLabel: "清空",
    danger: true,
  });
  if (!ok||!contextCurrent(scope)) return;
  setStatus("gsp-status", "清空中…");
  try {
    const { status, body } = await gspDelete(g,scope.dataset);
    if (status >= 200 && status < 300) {
      setStatus("gsp-status", "DELETE 成功 · HTTP " + status + " · " + (g || "默认图"));
      toast("ok", "GSP DELETE 成功", g || "默认图");
    } else {
      throw new Error("HTTP " + status + "\n" + body);
    }
  } catch (e) {
    if(!contextCurrent(scope)||isContextChanged(e))return;
    setStatus("gsp-status", "DELETE 失败");
    showError("gsp-error", errText(e));
  }
}

const UPDATE_TEMPLATE = "# 请填写目标命名图与经过确认的 SPARQL UPDATE。\n";

async function doUpdate() {
  const scope=captureContext();
  if(!scope.dataset||!canWriteDataset(scope.dataset))return;
  if($("btn-run-update").disabled)return;
  const text = updateEditor.value.trim();
  if (!text) {
    setStatus("update-status", "空 UPDATE——请输入 SPARQL Update");
    return;
  }
  if(!await confirmModal({title:"执行 SPARQL UPDATE",body:"数据集："+scope.dataset+"\n\n"+text,okLabel:"执行写入",danger:true})||!contextCurrent(scope))return;
  const btn = $("btn-run-update");
  btn.disabled = true;
  hideError("update-error");
  setStatus("update-status", "UPDATE 执行中…");
  const started = performance.now();
  try {
    const { status, body } = await runUpdate(text,scope.dataset);
    const ms = Math.round(performance.now() - started);
    if (status === 204) {
      setStatus("update-status", "UPDATE 成功 · HTTP 204 · " + ms + " ms");
      toast("ok", "UPDATE 成功", ms + " ms");
    } else {
      setStatus("update-status", "UPDATE 失败 · HTTP " + status + " · " + ms + " ms");
      showError("update-error", "HTTP " + status + "\n" + body);
    }
  } catch (e) {
    if(!contextCurrent(scope)||isContextChanged(e))return;
    setStatus("update-status", "请求异常");
    showError("update-error", errText(e));
  } finally {
    if(contextCurrent(scope))btn.disabled = false;
  }
}

export function initDataPanel() {
  document.addEventListener("rena:context-changed",()=>{gspEditor.value="";updateEditor.value="";$("gsp-graph").value="";});
  gspEditor = createEditor(document.querySelector('[data-editor="gsp"]'), {
    label: "GSP 图内容",
    placeholder: "@prefix : <http://example.org/> .",
  });
  updateEditor = createEditor(document.querySelector('[data-editor="update"]'), {
    label: "SPARQL UPDATE",
    placeholder: "INSERT DATA { ... } / DELETE WHERE { ... }",
  });
  $("btn-gsp-get").addEventListener("click", doGet);
  $("btn-gsp-post").addEventListener("click", () => doWrite("POST"));
  $("btn-gsp-put").addEventListener("click", () => doWrite("PUT"));
  $("btn-gsp-delete").addEventListener("click", doDelete);
  $("btn-update-template").addEventListener("click", () => {
    if (!updateEditor.value.trim()) updateEditor.value = UPDATE_TEMPLATE;
    updateEditor.focus();
  });
  $("btn-run-update").addEventListener("click", doUpdate);
  updateEditor.onKeydown((e) => {
    if ((e.ctrlKey || e.metaKey) && e.key === "Enter") {
      e.preventDefault();
      doUpdate();
    }
  });
}
