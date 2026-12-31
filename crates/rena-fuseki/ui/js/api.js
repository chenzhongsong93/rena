/* rena 控制台 api.js——HTTP 封装 + 端点客户端（批 BN）
 * 零新增数据 API（ADR-I2 铁律）：全部消费既有端点。
 * 同源相对路径；错误体原文透传（含 traceId）由调用方面板呈现。 */
"use strict";
import {scopedText,captureContext,selectedDataset} from "./request-context.js";

export async function httpText(url, opts) {
  const method=opts?.method||"GET";
  const read=["GET","HEAD"].includes(method)||/\/(query|shacl)(\?|$)/.test(url);
  return scopedText(url,opts||{},{scope:captureContext(),mutation:!read});
}

export function currentDs() {
  return selectedDataset();
}

export function datasetUrl(path,ds=currentDs()) {
  if(!ds)throw new Error("请先选择有权限的数据集");
  return "/dataset/" + encodeURIComponent(ds) + path;
}

/* ---------------- 服务级 ---------------- */

export async function serverInfo() {
  return httpText("/$/server");
}

export async function ping() {
  return httpText("/$/ping");
}

export async function ready() {
  return httpText("/$/ready");
}

export async function metricsText() {
  return httpText("/$/metrics");
}

export async function neurosymModels() {
  return httpText("/$/neurosym/models");
}

/* ---------------- dataset 管理（/$/datasets，批 AA/AB/AC） ---------------- */

export async function listDatasets() {
  return httpText("/$/datasets");
}

export async function createDataset(name, dbType, unionDefault) {
  const qs =
    "?dbName=" + encodeURIComponent(name) +
    "&dbType=" + encodeURIComponent(dbType) +
    "&unionDefaultGraph=" + (unionDefault ? "true" : "false");
  return httpText("/$/datasets" + qs, { method: "POST" });
}

export async function deleteDataset(name) {
  return httpText("/$/datasets?dbName=" + encodeURIComponent(name), { method: "DELETE" });
}

export async function compactDataset(name) {
  return httpText("/$/datasets/" + encodeURIComponent(name) + "/compact", { method: "POST" });
}

/* ---------------- 查询 / 更新 ---------------- */

/* Accept 协商值（批 AF 协商器出口）——key = 下拉值 */
export const ACCEPT = {
  json: "application/sparql-results+json",
  xml: "application/sparql-results+xml",
  csv: "text/csv",
  tsv: "text/tab-separated-values",
  turtle: "text/turtle",
  nt: "application/n-triples",
  rdfxml: "application/rdf+xml",
  jsonld: "application/ld+json",
  trig: "application/trig",
  nq: "application/n-quads",
};

export async function runQuery(sparql, acceptMime, extra) {
  const opts = {
    method: "POST",
    headers: { "Content-Type": "application/sparql-query" },
    body: sparql,
  };
  if (acceptMime) opts.headers.Accept = acceptMime;
  let url = datasetUrl("/query");
  if (extra && extra.explain) url += "?explain=true" + (extra.analyze ? "&analyze=true" : "");
  return httpText(url, opts);
}

export async function runUpdate(updateText,ds=currentDs()) {
  return httpText(datasetUrl("/update",ds), {
    method: "POST",
    headers: { "Content-Type": "application/sparql-update" },
    body: updateText,
  });
}

export async function countQuads(ds) {
  return httpText("/dataset/" + encodeURIComponent(ds) + "/query", {
    method: "POST",
    headers: {
      "Content-Type": "application/sparql-query",
      Accept: "application/sparql-results+json",
    },
    body: "SELECT (COUNT(*) AS ?n) WHERE { ?s ?p ?o }",
  });
}

/* ---------------- GSP 四动词（/dataset/{ds}/data） ---------------- */

export function gspUrl(graph,ds=currentDs()) {
  if (!graph) return datasetUrl("/data?default",ds);
  return datasetUrl("/data?graph=" + encodeURIComponent(graph),ds);
}

export async function gspGet(graph, accept) {
  return httpText(gspUrl(graph), {
    headers: accept ? { Accept: accept } : undefined,
  });
}

export async function gspPut(graph, body, contentType,ds=currentDs()) {
  return httpText(gspUrl(graph,ds), {
    method: "PUT",
    headers: { "Content-Type": contentType },
    body,
  });
}

export async function gspPost(graph, body, contentType,ds=currentDs()) {
  return httpText(gspUrl(graph,ds), {
    method: "POST",
    headers: { "Content-Type": contentType },
    body,
  });
}

export async function gspDelete(graph,ds=currentDs()) {
  return httpText(gspUrl(graph,ds), { method: "DELETE" });
}

/* ---------------- SHACL ---------------- */

export async function runShacl(shapes, graph) {
  let url = datasetUrl("/shacl?format=json");
  if (graph) url += "&graph=" + encodeURIComponent(graph);
  return httpText(url, {
    method: "POST",
    headers: { "Content-Type": "text/turtle", Accept: "application/sparql-results+json" },
    body: shapes,
  });
}

/* ---------------- SPARQL 工具 ---------------- */

/* 外层查询形态粗识别（去注释与 prologue 后取首个关键字；
 * 仅用于结果视图分派，服务端解析仍是唯一权威） */
export function detectForm(sparql) {
  const lines = sparql.split("\n");
  const body = [];
  for (const raw of lines) {
    const noComment = raw.replace(/#.*/, "");
    const t = noComment.trim();
    if (/^(PREFIX|BASE)\b/i.test(t)) continue;
    body.push(noComment);
  }
  const m = /\b(SELECT|ASK|CONSTRUCT|DESCRIBE)\b/i.exec(body.join("\n"));
  return m ? m[1].toUpperCase() : "SELECT";
}

/* IRI 白名单校验（XSS/SPARQL 注入防线）：拒空白与 <>"'{}|^` 反斜杠——
 * 通过后才允许以 <iri> 形态嵌入查询体 */
export function isSafeIri(iri) {
  return iri.length > 0 && !/[\s<>"'{}|\\^`]/.test(iri);
}

export function sparqlIri(iri) {
  if (!isSafeIri(iri)) throw new Error("非法 IRI（含空白或 <>\"'{}|^` 字符）：" + iri);
  return "<" + iri + ">";
}

/* IRI 缩短显示（本地名；过长中段省略） */
export function shortIri(iri) {
  if (!iri) return "";
  let s = iri;
  const cut = Math.max(s.lastIndexOf("/"), s.lastIndexOf("#"));
  if (cut >= 0 && cut < s.length - 1) s = s.slice(cut + 1);
  if (s.length > 30) s = s.slice(0, 14) + "…" + s.slice(-12);
  return s || iri;
}

export function shortPred(iri) {
  if (iri === RDF_TYPE_LOCAL) return "a";
  return shortIri(iri);
}

const RDF_TYPE_LOCAL = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";

/* 类型 → 调色板稳定哈希（同一 type IRI 跨面板同色） */
export function typeColor(typeIri, palette, defaultColor) {
  if (!typeIri) return defaultColor;
  let h = 0;
  for (let i = 0; i < typeIri.length; i++) h = (h * 31 + typeIri.charCodeAt(i)) >>> 0;
  return palette[h % palette.length];
}

/* ---------------- N-Triples 解析（CONSTRUCT/DESCRIBE 图渲染用） ---------------- */

function parseNtTerm(text, pos) {
  if (text[pos] === "<") {
    const end = text.indexOf(">", pos + 1);
    if (end < 0) return null;
    return [{ kind: "iri", value: text.slice(pos + 1, end) }, end + 1];
  }
  if (text.startsWith("_:", pos)) {
    const m = /^_:[A-Za-z0-9](?:[A-Za-z0-9.-]*[A-Za-z0-9])?/.exec(text.slice(pos));
    if (!m) return null;
    return [{ kind: "bnode", value: m[0] }, pos + m[0].length];
  }
  if (text[pos] === '"') {
    let i = pos + 1;
    let lit = "";
    while (i < text.length) {
      const c = text[i];
      if (c === "\\") {
        lit += text.slice(i, i + 2);
        i += 2;
        continue;
      }
      if (c === '"') break;
      lit += c;
      i++;
    }
    if (i >= text.length) return null;
    i++;
    const term = { kind: "literal", value: lit };
    if (text[i] === "@") {
      const m = /^@[A-Za-z0-9-]+/.exec(text.slice(i));
      if (m) {
        term.lang = m[0].slice(1);
        i += m[0].length;
      }
    } else if (text.startsWith("^^<", i)) {
      const end = text.indexOf(">", i + 3);
      if (end >= 0) {
        term.dt = text.slice(i + 3, end);
        i = end + 1;
      }
    }
    return [term, i];
  }
  return null;
}

export function parseNTriples(text) {
  const triples = [];
  for (const rawLine of text.split("\n")) {
    const line = rawLine.trim();
    if (!line || line.startsWith("#")) continue;
    const s = parseNtTerm(line, 0);
    if (!s) continue;
    let pos = s[1];
    while (line[pos] === " ") pos++;
    const p = parseNtTerm(line, pos);
    if (!p || p[0].kind !== "iri") continue;
    pos = p[1];
    while (line[pos] === " ") pos++;
    const o = parseNtTerm(line, pos);
    if (!o) continue;
    triples.push({ s: s[0], p: p[0].value, o: o[0] });
  }
  return triples;
}

/* GSP GET 产物 bnode 词法修复（批 I T6 在案旁路，债务 #41 双向锚定）：
 * update 路径 fresh bnode 裸 `__upd_X:N` 标签 → 合法 Turtle `_:bn_X_N`；
 * 仅 <...> IRI 段之外替换；仅用于「拉取 → 回投」回环。 */
export function repairBareBnodeLabels(turtle) {
  return turtle
    .split(/(<[^>]*>)/)
    .map((seg) => {
      if (seg.startsWith("<")) return seg;
      return seg.replace(/__upd_([A-Za-z0-9_]+):([A-Za-z0-9]+)/g, "_:bn_$1_$2");
    })
    .join("");
}
