/* rena 控制台 app.js——入口编排（批 BN；ES module）
 * 职责：boot 装配（dataset 下拉/服务态）、面板切换（GSAP 指示器+入场编排）、
 * 主题切换（暗默认/亮变体，localStorage + 首访跟随系统）、命令面板（Ctrl+K）、
 * 快捷键表（?）、live led 探活。
 * 面板逻辑在各 panel-*.js；本文件只做壳层编排。 */
"use strict";

import { $, el, clearChildren, icon, toast, confirmModal } from "./js/dom.js";
import { state, THEME_KEY } from "./js/state.js";
import { httpText } from "./js/api.js";
import {captureContext,changeContext,contextCurrent} from "./js/request-context.js";
import {WorkbenchPanel} from "./js/panel-workbench.js";
import * as motion from "./js/motion.js";
import { initDashboardPanel, refreshDashboard } from "./js/panel-dashboard.js";
import { initQueryPanel, openQuery } from "./js/panel-query.js";
import { initExplorePanel, ensureExploreNet } from "./js/panel-explore.js";
import { initShaclPanel } from "./js/panel-shacl.js";
import { initDataPanel } from "./js/panel-data.js";
import { initDatasetsPanel, refreshDatasets, createDatasetModal } from "./js/panel-datasets.js";
import { initHealthPanel, refreshHealth } from "./js/panel-health.js";

const PANEL_TITLES = {
  "panel-workbench": "活态本体工作台",
  "panel-dashboard": "总览",
  "panel-query": "查询工作台",
  "panel-explore": "图探索",
  "panel-shacl": "SHACL 校验",
  "panel-data": "数据管理",
  "panel-datasets": "数据集",
  "panel-health": "可观测",
};
let workbenchPanel=null;
const adminPanels=new Set(["panel-dashboard","panel-datasets","panel-health"]);

/* ---------------- 主题 ---------------- */

function applyTheme(theme) {
  document.documentElement.dataset.theme = theme;
  const btn = $("btn-theme");
  clearChildren(btn);
  btn.appendChild(icon(theme === "dark" ? "sun" : "moon"));
  btn.title = theme === "dark" ? "切换亮色主题" : "切换暗色主题";
}

function initTheme() {
  let saved = null;
  try {
    saved = localStorage.getItem(THEME_KEY);
  } catch (_e) {
    saved = null;
  }
  const theme =
    saved ||
    (window.matchMedia && window.matchMedia("(prefers-color-scheme: light)").matches ? "light" : "dark");
  applyTheme(theme);
  $("btn-theme").addEventListener("click", () => {
    const next = document.documentElement.dataset.theme === "dark" ? "light" : "dark";
    applyTheme(next);
    try {
      localStorage.setItem(THEME_KEY, next);
    } catch (_e) {
      /* 隐私模式：主题切换仅会话内生效 */
    }
    /* 图画布配色随主题——重建网络（token 经 getComputedStyle 生效） */
    for (const key of ["queryNet", "exploreNet", "shaclNet", "workbenchNet"]) {
      if (state[key]) {
        state[key].destroy();
        state[key] = null;
      }
    }
    toast("info", "主题已切换", next === "dark" ? "暗色" : "亮色");
  });
}

/* ---------------- 面板切换 ---------------- */

function switchPanel(id) {
  if(!PANEL_TITLES[id]||adminPanels.has(id)&&!state.context?.globalAdmin)return;
  if(id!=="panel-workbench")workbenchPanel?.deactivate();
  state.panel = id;
  for (const sec of document.querySelectorAll(".panel")) {
    const active = sec.id === id;
    sec.classList.toggle("is-active", active);
    sec.hidden = !active;
  }
  let activeBtn = null;
  for (const btn of document.querySelectorAll("#panel-nav .nav-btn")) {
    const on = btn.dataset.panel === id;
    btn.classList.toggle("is-active", on);
    if (on) activeBtn = btn;
  }
  $("topbar-title").textContent = PANEL_TITLES[id] || id;
  motion.moveNavIndicator($("nav-indicator"), activeBtn, $("panel-nav"));
  const sec = $(id);
  if (sec) motion.panelIn(sec);
  if (id === "panel-health") refreshHealth();
  if (id === "panel-dashboard") refreshDashboard();
  if (id === "panel-datasets") refreshDatasets();
  if (id === "panel-explore") ensureExploreNet();
  if (id === "panel-workbench")workbenchPanel?.activate();
  else history.replaceState(null,"","#"+new URLSearchParams({panel:id.replace("panel-",""),dataset:captureContext().dataset||""}));
}

/* ---------------- 命令面板（Ctrl+K） ---------------- */

const COMMANDS = [
  { icon: "lightning", label: "跳转：活态本体工作台", hint: "G W", run: () => switchPanel("panel-workbench") },
  { icon: "squares-four", label: "跳转：总览", hint: "G D", run: () => switchPanel("panel-dashboard") },
  { icon: "terminal-window", label: "跳转：查询工作台", hint: "G Q", run: () => switchPanel("panel-query") },
  { icon: "graph", label: "跳转：图探索", hint: "G E", run: () => switchPanel("panel-explore") },
  { icon: "shield-check", label: "跳转：SHACL 校验", hint: "G S", run: () => switchPanel("panel-shacl") },
  { icon: "database", label: "跳转：数据管理", hint: "G M", run: () => switchPanel("panel-data") },
  { icon: "hard-drives", label: "跳转：数据集", hint: "G B", run: () => switchPanel("panel-datasets") },
  { icon: "pulse", label: "跳转：可观测", hint: "G H", run: () => switchPanel("panel-health") },
  { icon: "play", label: "执行查询", hint: "Ctrl+Enter", run: () => { switchPanel("panel-query"); $("btn-run-query").click(); } },
  { icon: "folder-plus", label: "新建数据集", hint: "", run: () => createDatasetModal() },
  { icon: "arrow-clockwise", label: "刷新当前面板", hint: "", run: () => switchPanel(state.panel) },
  { icon: "moon", label: "切换主题", hint: "", run: () => $("btn-theme").click() },
];

let closePalette=null;
function openPalette() {
  closePalette?.();
  const previousFocus=document.activeElement,previousInert=$("app-shell").inert;
  const root = $("palette-root");
  clearChildren(root);
  const box = el("div", "palette");
  box.setAttribute("role","dialog");box.setAttribute("aria-modal","true");box.setAttribute("aria-label","命令与跳转");
  const inputRow = el("div", "palette-input-row");
  inputRow.appendChild(icon("command"));
  const input = el("input", "palette-input");
  input.placeholder = "输入命令或面板名…";
  inputRow.appendChild(input);
  box.appendChild(inputRow);
  const list = el("div", "palette-list");
  box.appendChild(list);
  root.appendChild(box);
  root.hidden = false;
  $("app-shell").inert=true;
  motion.modalIn(box);

  let sel = 0;
  const available=COMMANDS.filter(c=>state.context?.globalAdmin||!["跳转：总览","跳转：数据集","跳转：可观测","新建数据集"].includes(c.label));
  let filtered = available;
  const close = () => {
    root.hidden = true;
    clearChildren(root);
    root.onclick = null;
    document.removeEventListener("keydown",trap,true);
    $("app-shell").inert=previousInert;
    if(previousFocus instanceof HTMLElement&&previousFocus.isConnected)previousFocus.focus();
    closePalette=null;
  };
  const trap=e=>{
    if(e.key==="Escape"){e.preventDefault();e.stopPropagation();close();return;}
    if(e.key!=="Tab")return;
    const choices=[...box.querySelectorAll('input,[tabindex="0"]')],first=choices[0],last=choices.at(-1);
    if(e.shiftKey&&document.activeElement===first){e.preventDefault();last?.focus();}
    else if(!e.shiftKey&&document.activeElement===last){e.preventDefault();first?.focus();}
  };
  document.addEventListener("keydown",trap,true);closePalette=close;
  const render = () => {
    clearChildren(list);
    filtered.forEach((c, i) => {
      const item = el("div", "palette-item" + (i === sel ? " is-sel" : ""));
      item.tabIndex=0;item.setAttribute("role","button");
      item.addEventListener("keydown",e=>{if(e.key==="Enter"||e.key===" "){e.preventDefault();item.click();}});
      item.appendChild(icon(c.icon));
      item.appendChild(el("span", "", c.label));
      if (c.hint) item.appendChild(el("span", "pi-hint", c.hint));
      item.addEventListener("click", () => {
        close();
        c.run();
      });
      list.appendChild(item);
    });
    if (!filtered.length) list.appendChild(el("div", "empty-hint", "无匹配命令"));
  };
  input.addEventListener("input", () => {
    const q = input.value.trim().toLowerCase();
    filtered = available.filter((c) => !q || c.label.toLowerCase().includes(q));
    sel = 0;
    render();
  });
  input.addEventListener("keydown", (e) => {
    if (e.key === "ArrowDown") {
      e.preventDefault();
      sel = Math.min(sel + 1, filtered.length - 1);
      render();
    } else if (e.key === "ArrowUp") {
      e.preventDefault();
      sel = Math.max(sel - 1, 0);
      render();
    } else if (e.key === "Enter") {
      e.preventDefault();
      if (filtered[sel]) {
        close();
        filtered[sel].run();
      }
    } else if (e.key === "Escape") {
      close();
    }
  });
  root.onclick = (e) => {
    if (e.target === root) close();
  };
  render();
  input.focus();
}

/* ---------------- 快捷键 ---------------- */

const GOTO_MAP = { w: "panel-workbench", d: "panel-dashboard", q: "panel-query", e: "panel-explore", s: "panel-shacl", m: "panel-data", b: "panel-datasets", h: "panel-health" };
let gPending = false;

function initShortcuts() {
  document.addEventListener("keydown", (e) => {
    const inText = ["TEXTAREA","INPUT","SELECT"].includes(e.target.tagName)||e.target.isContentEditable;
    if(!$("modal-root").hidden)return;
    if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "k") {
      e.preventDefault();
      openPalette();
      return;
    }
    if (inText) return;
    if (e.key === "?" && e.shiftKey) {
      e.preventDefault();
      showShortcuts();
      return;
    }
    if (e.key.toLowerCase() === "g" && !e.ctrlKey && !e.metaKey) {
      gPending = true;
      setTimeout(() => (gPending = false), 900);
      return;
    }
    if (gPending && GOTO_MAP[e.key.toLowerCase()]) {
      e.preventDefault();
      gPending = false;
      switchPanel(GOTO_MAP[e.key.toLowerCase()]);
    }
  });
  $("btn-palette").addEventListener("click", openPalette);
  $("btn-shortcuts").addEventListener("click", showShortcuts);
}

async function showShortcuts() {
  const rows = [
    ["Ctrl+Enter", "编辑器内执行（查询/UPDATE/SHACL）"],
    ["Ctrl+K", "命令面板"],
    ["G 然后 W/D/Q/E/S/M/B/H", "跳转面板（活态工作台/总览/查询/图探索/SHACL/数据/数据集/可观测）"],
    ["?", "本表"],
  ];
  const body = el("div");
  for (const [k, d] of rows) {
    const r = el("div", "kv-row");
    r.appendChild(el("span", "kv-k mono", k));
    r.appendChild(el("span", "kv-v", d));
    body.appendChild(r);
  }
  await confirmModal({ title: "快捷键", body, okLabel: "知道了" });
}

/* ---------------- 探活 LED ---------------- */

async function refreshLiveLed() {
  const led = $("live-led");
  led.className = "led led-probe";
  const started = performance.now();
  try {
    const resp = await fetch("/$/ping");
    await resp.text();
    led.className = "led " + (resp.status === 200 ? "led-ok" : "led-fail");
  } catch (_e) {
    led.className = "led led-fail";
  }
  void started;
}

/* ---------------- boot ---------------- */

async function refreshContext() {
  let cursor=null,context=null,items=[];
  do {
    const reply=await httpText("/$/ui/context"+(cursor?"?cursor="+encodeURIComponent(cursor):""));
    if(reply.status!==200)throw new Error("无法读取登录身份与数据集权限（HTTP "+reply.status+"）");
    const page=JSON.parse(reply.body);
    if(!Array.isArray(page.datasets)||page.datasets.some(x=>typeof x.name!=="string"||x.canRead!==true))throw new Error("权限响应格式无效");
    context=context||page;items.push(...page.datasets);
    if(items.length>10000||page.nextCursor&&page.nextCursor===cursor)throw new Error("数据集发现超过页面预算");
    cursor=page.nextCursor;
  }while(cursor);
  context.datasets=items;state.context=context;state.datasets=items.map(x=>x.name);
  const sel=$("ds-select"),previous=captureContext().dataset;
  clearChildren(sel);
  for(const ds of items){const opt=el("option","",ds.name);opt.value=ds.name;sel.appendChild(opt);}
  const wanted=new URLSearchParams(location.hash.slice(1)).get("dataset");
  sel.value=state.datasets.includes(previous)?previous:state.datasets.includes(wanted)?wanted:state.datasets[0]||"";
  changeContext(sel.value);sel.disabled=!items.length;
  $("side-version").textContent="v"+context.version;
  $("ui-identity").textContent=context.identity?context.identity.tenant+" / "+context.identity.user:context.authEnabled?"已认证身份":"未启用认证";
  for(const btn of document.querySelectorAll("#panel-nav .nav-btn"))btn.hidden=adminPanels.has(btn.dataset.panel)&&!context.globalAdmin;
  for(const label of document.querySelectorAll(".nav-group-label")){
    let sibling=label.nextElementSibling,visible=false;
    while(sibling&&!sibling.classList.contains("nav-group-label")){if(sibling.matches(".nav-btn")&&!sibling.hidden)visible=true;sibling=sibling.nextElementSibling;}
    label.hidden=!visible;
  }
  applyDatasetPermissions();
}
function applyDatasetPermissions() {
  const ds=captureContext().dataset,permission=state.context?.datasets.find(x=>x.name===ds);
  $("statusbar-endpoint").textContent=ds?"数据集："+ds+" · "+(permission?.canWrite?"可写":"只读"):"当前身份没有可访问的数据集";
  for(const id of ["btn-gsp-post","btn-gsp-put","btn-gsp-delete","btn-run-update","btn-update-template"]){$(id).disabled=!permission?.canWrite;}
  for(const id of ["btn-run-query","btn-explain","btn-analyze","btn-gsp-get","btn-run-shacl","btn-explore-load"]){$(id).disabled=!permission?.canRead;}
}
function resetDatasetViews() {
  for(const key of ["queryNet","exploreNet","shaclNet","workbenchNet"]){state[key]?.destroy();state[key]=null;}
  state.exploreNodes=null;state.exploreEdges=null;state.exploreTypes.clear();state.exploreSelected=null;
  state.lastRaw="";state.lastResult=null;state.page=0;
  for(const id of ["result-table","result-raw","plan-tree","result-ask","explore-props","explore-legend","shacl-table","query-chips"]){clearChildren($(id));}
  for(const id of ["result-table-wrap","result-pager","result-graph-wrap","result-ask","shacl-report","shacl-conforms"]){$(id).hidden=true;}
  for(const id of ["query-error","gsp-error","update-error","explore-error","shacl-error"]){clearChildren($(id));$(id).hidden=true;}
  $("result-empty").hidden=false;$("shacl-report-empty").hidden=false;
  document.dispatchEvent(new Event("rena:context-changed"));
  workbenchPanel?.reset();applyDatasetPermissions();
}
async function boot() {
  initTheme();
  const bootError=$("ui-boot-error");
  try{await refreshContext();}catch(error){bootError.hidden=false;bootError.textContent=error.message+"。请确认登录身份后刷新页面。";for(const section of document.querySelectorAll(".panel"))section.hidden=true;return;}
  initShortcuts();initDashboardPanel();initQueryPanel();initExplorePanel();initShaclPanel();initDataPanel();initDatasetsPanel();initHealthPanel();
  workbenchPanel=new WorkbenchPanel($("panel-workbench"));applyDatasetPermissions();
  for(const btn of document.querySelectorAll("#panel-nav .nav-btn"))btn.addEventListener("click",()=>switchPanel(btn.dataset.panel));
  document.addEventListener("rena:open-workbench",()=>switchPanel("panel-workbench"));
  const sel=$("ds-select");
  sel.addEventListener("change",async()=>{
    const old=captureContext(),next=sel.value;sel.value=old.dataset||"";sel.disabled=true;
    try{if(!await workbenchPanel.canLeave()||!contextCurrent(old))return;sel.value=next;changeContext(next);resetDatasetViews();switchPanel(state.panel);}finally{sel.disabled=!state.datasets.length;}
  });
  document.addEventListener("rena:datasets-changed",async()=>{try{if(!await workbenchPanel.canLeave())return;await refreshContext();changeContext(sel.value,true);resetDatasetViews();switchPanel(state.panel);}catch(error){toast("warn","刷新权限失败",error.message);}});
  const route=new URLSearchParams(location.hash.slice(1));
  const first="panel-"+(route.get("panel")||"workbench");
  if(first==="panel-workbench"){
    if(route.get("branch"))workbenchPanel.branch=route.get("branch");
    if(route.get("tab")&&workbenchPanel.tabViews[route.get("tab")])workbenchPanel.showTab(route.get("tab"),false);
  }
  switchPanel(PANEL_TITLES[first]&&(!adminPanels.has(first)||state.context.globalAdmin)?first:"panel-workbench");
  refreshLiveLed();setInterval(refreshLiveLed,30000);
  void openQuery;
}
boot();
