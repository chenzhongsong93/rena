/* rena 控制台 state.js——共享状态与配置常量（批 BN）
 * 单源消费：各面板模块 import；不触 DOM（dom.js 职责）。 */
"use strict";

export const state = {
  context: null,
  datasets: [],
  panel: "panel-dashboard",
  exploreNet: null,
  exploreNodes: null,
  exploreEdges: null,
  exploreTypes: new Map(),
  exploreSelected: null,
  queryNet: null,
  shaclNet: null,
  workbenchNet: null,
  lastRaw: "", // 最近一次查询响应原文（原始视图/下载共用）
  lastRawMeta: { filename: "result.txt", mime: "text/plain" },
  lastResult: null, // 最近一次 SELECT 解析结果（分页数据源）
  page: 0,
  metricsTimer: null,
};

/* rdf:type 节点调色板（9 槽 + 默认色；批 I T6 双审 A I-1 ΔE 校准史在案——
 * 换板必须重算最小两两 ΔE ≥ 27，禁随手改） */
export const TYPE_PALETTE = [
  "#2dd4bf", "#fbbf24", "#a78bfa", "#fb7185",
  "#38bdf8", "#a3e635", "#fb923c", "#e879f9", "#4ade80",
];
export const DEFAULT_NODE_COLOR = "#64748b";
export const RDF_TYPE = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";

export const HISTORY_KEY = "rena.ui.history";
export const SAVED_KEY = "rena.ui.saved";
export const THEME_KEY = "rena.ui.theme";
export const HISTORY_MAX = 50;
export const SAVED_MAX = 100;

export function loadList(key) {
  const identity=state.context?.identity;
  if(!identity?.tenant||!identity?.user)return [];
  key += "."+encodeURIComponent(JSON.stringify([identity.tenant,identity.user]));
  try {
    const raw = localStorage.getItem(key);
    const arr = raw ? JSON.parse(raw) : [];
    if (!Array.isArray(arr)) return [];
    /* 投毒砖化防御（批 I T6 双审 B M-1）：localStorage 可被任意改写，
     * 原始类型/缺 query 串的项在此滤除，渲染层不再裸取字段 */
    return arr.filter((x) => x && typeof x === "object" && typeof x.query === "string");
  } catch (_e) {
    return []; // localStorage 不可用/损坏：降级为空，不阻断
  }
}

export function saveList(key, list, max) {
  const identity=state.context?.identity;
  if(!identity?.tenant||!identity?.user)return;
  key += "."+encodeURIComponent(JSON.stringify([identity.tenant,identity.user]));
  try {
    localStorage.setItem(key, JSON.stringify(list.slice(0, max)));
  } catch (_e) {
    /* 写入失败（隐私模式/超限）：静默降级——便利功能非关键路径 */
  }
}

export function canWriteDataset(name){return !!state.context?.datasets.find(x=>x.name===name)?.canWrite;}
