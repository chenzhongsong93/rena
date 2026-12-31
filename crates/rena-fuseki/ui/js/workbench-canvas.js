/* rena 活态本体沙盘画布与推演面板（WP-P2-3c）
 * 1) 三视角隔离投影（Omniscient / Actor / Reader）+ vis-network 图谱 + 四值 T/F/U/C 检查器 + world_context；
 * 2) Rehearse 预演、CAS 约束 Step（支持 RK4/RK45）、HybridPlanner 路径/分岔探测与 Audit 审计。
 * 全程严守 el()/textContent 构造，零 forbidden DOM API。 */
"use strict";

import { el, clearChildren, toast, confirmModal, errText } from "./dom.js";
import { state } from "./state.js";
import { captureContext, contextCurrent, isContextChanged } from "./request-context.js";
import { graphOptions, addTriplesToGraph, recolorNodes, renderLegend } from "./graph.js";
import {
  projectView,
  queryContext,
  rehearseBranch,
  stepBranch,
  planBranch,
  auditBranch,
} from "./workbench-api.js";

function toGraphTriple(entry) {
  const sRaw = String(entry[0] || "");
  const pRaw = String(entry[1] || "");
  const v = entry[2];
  const s = sRaw.startsWith("_:") ? { kind: "bnode", value: sRaw } : { kind: "iri", value: sRaw };
  let o;
  if (v && typeof v === "object") {
    if (v.Iri !== undefined) o = { kind: "iri", value: String(v.Iri) };
    else if (v.Bnode !== undefined) {
      const b = String(v.Bnode);
      o = { kind: "bnode", value: b.startsWith("_:") ? b : "_:" + b };
    } else if (v.Literal) {
      o = {
        kind: "literal",
        value: String(v.Literal.lexical ?? ""),
        dt: v.Literal.datatype || undefined,
        lang: v.Literal.lang || undefined,
      };
    } else {
      o = { kind: "literal", value: JSON.stringify(v) };
    }
  } else {
    o = { kind: "literal", value: String(v ?? "") };
  }
  return { s, p: pRaw, o };
}

function formatFactValue(v) {
  if (!v || typeof v !== "object") return String(v ?? "");
  if (v.Iri !== undefined) return v.Iri;
  if (v.Bnode !== undefined) return v.Bnode;
  if (v.Literal) return v.Literal.lexical + (v.Literal.datatype ? " ^^ " + v.Literal.datatype.split("#").pop() : "");
  return JSON.stringify(v);
}

export class WorkbenchCanvasPane {
  constructor(canvasHost, simHost, ctx) {
    this.canvasHost = canvasHost;
    this.simHost = simHost;
    this.ctx = ctx;
    this.buildCanvasDom();
    this.buildSimDom();
  }

  buildCanvasDom() {
    clearChildren(this.canvasHost);

    const bar = el("div", "card");
    const head = el("div", "card-head");
    head.appendChild(el("span", "card-title", "三视角非干涉投影与图谱沙盘（POST /view & /context）"));
    const actions = el("span", "card-actions");

    this.perspSel = el("select", "select");
    this.perspSel.setAttribute("aria-label", "沙盘视角选择");
    for (const [v, lbl] of [
      ["omniscient", "Omniscient（全知视角）"],
      ["actor", "Actor（角色受限视角）"],
      ["reader", "Reader（在线读者重放视角）"],
    ]) {
      const o = el("option", "", lbl);
      o.value = v;
      this.perspSel.appendChild(o);
    }
    this.perspSel.addEventListener("change", () => this.syncPerspControls());

    this.inActor = el("input", "text-input mono");
    this.inActor.placeholder = "Actor IRI";
    this.inActor.value = "https://rena.dev/world/Alice";

    this.inCursor = el("input", "text-input mono");
    this.inCursor.type = "number";
    this.inCursor.min = "0";
    this.inCursor.value = "0";
    this.inCursor.style.width = "88px";
    this.inCursor.placeholder = "cursor";

    this.inRevEvents = el("input", "text-input mono");
    this.inRevEvents.placeholder = "revealed_events (逗号分隔)";

    const qWrap = el("label", "auto-toggle");
    this.chkQuarantine = el("input");
    this.chkQuarantine.type = "checkbox";
    this.chkQuarantine.checked = true;
    qWrap.append(this.chkQuarantine, el("span", "", "含 :quarantine"));

    this.btnProject = el("button", "btn btn-primary", "投影视图");
    this.btnProject.type = "button";
    this.btnProject.addEventListener("click", () => this.runProjectView());

    actions.append(this.perspSel, this.inActor, this.inCursor, this.inRevEvents, qWrap, this.btnProject);
    head.appendChild(actions);
    bar.appendChild(head);

    this.viewMeta = el("div", "wb2-meta-chips");
    this.viewError = el("div", "error-bar");
    this.viewError.hidden = true;
    bar.append(this.viewMeta, this.viewError);

    const grid = el("div", "wb2-canvas-grid");

    const leftCol = el("div", "card");
    leftCol.appendChild(el("div", "card-head", "本体与事实拓扑画布"));
    this.legendEl = el("div", "wb2-meta-chips");
    this.graphEl = el("div", "wb2-graph-box");
    this.graphEl.id = "wb2-graph-canvas";
    const factsTableWrap = el("div", "table-wrap");
    factsTableWrap.style.maxHeight = "220px";
    this.factsTable = el("table", "data-table mono");
    factsTableWrap.appendChild(this.factsTable);
    leftCol.append(this.legendEl, this.graphEl, factsTableWrap);

    const rightCol = el("div", "wb2-inspector-col");

    const claimsCard = el("div", "card");
    claimsCard.appendChild(el("div", "card-head", "四值认知 Truth4 与断言（T/F/U/C）"));
    this.claimsHost = el("div", "wb2-cards");
    claimsCard.appendChild(this.claimsHost);

    const eventsCard = el("div", "card");
    eventsCard.appendChild(el("div", "card-head", "可见事件与 :quarantine 隔离记录"));
    this.eventsPre = el("pre", "wb2-pre", "（请先点击「投影视图」）");
    eventsCard.appendChild(this.eventsPre);

    const ctxCard = el("div", "card");
    const ctxHead = el("div", "card-head");
    ctxHead.appendChild(el("span", "card-title", "Mask-First PPR 上下文检索（POST /context）"));
    ctxCard.appendChild(ctxHead);
    const ctxToolbar = el("div", "wb2-toolbar");
    this.inSeeds = el("input", "text-input mono");
    this.inSeeds.placeholder = "seeds（逗号分隔，如 Alice,Hall）";
    this.inMaxNodes = el("input", "text-input mono");
    this.inMaxNodes.type = "number";
    this.inMaxNodes.value = "25";
    this.inMaxNodes.style.width = "76px";
    this.btnContext = el("button", "btn btn-ghost", "检索上下文");
    this.btnContext.type = "button";
    this.btnContext.addEventListener("click", () => this.runWorldContext());
    ctxToolbar.append(this.inSeeds, this.inMaxNodes, this.btnContext);
    this.ctxPre = el("pre", "wb2-pre", "（输入种子词并点击检索）");
    ctxCard.append(ctxToolbar, this.ctxPre);

    rightCol.append(claimsCard, eventsCard, ctxCard);
    grid.append(leftCol, rightCol);

    this.canvasHost.append(bar, grid);
    this.syncPerspControls();
  }

  buildSimDom() {
    clearChildren(this.simHost);
    const grid = el("div", "wb2-sim-grid");

    // Left: Rehearse + CAS Step
    const left = el("div", "card");
    left.appendChild(el("div", "card-head", "预演（Rehearse）与 CAS 步进（Step）"));
    this.simErr = el("div", "error-bar");
    this.simErr.hidden = true;
    left.appendChild(this.simErr);

    const rForm = el("div", "wb2-grid-form");
    const fActor = el("div", "form-field");
    fActor.appendChild(el("label", "form-label", "执行主体 actor"));
    this.simActor = el("input", "text-input mono");
    this.simActor.value = "https://rena.dev/world/Alice";
    fActor.appendChild(this.simActor);

    const fHor = el("div", "form-field");
    fHor.appendChild(el("label", "form-label", "前瞻/推进时长 (horizon)"));
    this.simHorizon = el("input", "text-input mono");
    this.simHorizon.type = "number";
    this.simHorizon.step = "0.5";
    this.simHorizon.value = "1.0";
    fHor.appendChild(this.simHorizon);

    const fPol = el("div", "form-field");
    fPol.appendChild(el("label", "form-label", "DecisionPolicy"));
    this.simPolicy = el("select", "select");
    for (const p of ["utility_lookahead", "rule_baseline", "pointwise_calibrated"]) {
      const o = el("option", "", p);
      o.value = p;
      this.simPolicy.appendChild(o);
    }
    fPol.appendChild(this.simPolicy);

    const fInt = el("div", "form-field");
    fInt.appendChild(el("label", "form-label", "ODE 求解器（默认 Rk4）"));
    this.simIntegrator = el("select", "select");
    for (const [v, l] of [
      ["rk4", "Rk4（固定步长默认）"],
      ["rk45", "Rk45（自适应 Dormand-Prince）"],
    ]) {
      const o = el("option", "", l);
      o.value = v;
      this.simIntegrator.appendChild(o);
    }
    fInt.appendChild(this.simIntegrator);

    rForm.append(fActor, fHor, fPol, fInt);
    left.appendChild(rForm);

    const rActions = el("div", "wb2-toolbar");
    this.btnRehearse = el("button", "btn btn-ghost", "无副作用预演 Rehearse");
    this.btnRehearse.type = "button";
    this.btnRehearse.addEventListener("click", () => this.runRehearse());

    this.inSchemaId = el("input", "text-input mono");
    this.inSchemaId.placeholder = "schema_id（可选，仅推进时间可留空）";
    this.inStepArgs = el("input", "text-input mono");
    this.inStepArgs.placeholder = 'args JSON（可选，如 {"target":"Study"}）';

    this.btnStep = el("button", "btn btn-primary", "CAS 原子步进 Step");
    this.btnStep.type = "button";
    this.btnStep.addEventListener("click", () => this.runStep());

    rActions.append(this.btnRehearse, this.inSchemaId, this.inStepArgs, this.btnStep);
    left.appendChild(rActions);

    this.groundedHost = el("div", "wb2-meta-chips");
    this.simOut = el("pre", "wb2-pre", "（可点击 Rehearse 查看可执行动作与推演前瞻，或提交 CAS Step）");
    left.append(this.groundedHost, this.simOut);

    // Right: Plan + Audit
    const right = el("div", "card");
    right.appendChild(el("div", "card-head", "混合规划（Plan / TippingPoints）与视角审计（Audit）"));
    this.planErr = el("div", "error-bar");
    this.planErr.hidden = true;
    right.appendChild(this.planErr);

    const pForm = el("div", "wb2-grid-form");
    const fMode = el("div", "form-field");
    fMode.appendChild(el("label", "form-label", "规划模式"));
    this.planMode = el("select", "select");
    for (const [v, l] of [
      ["bifurcations", "bifurcations（蝴蝶效应分岔扫描）"],
      ["witnesses", "witnesses（可达见证路径搜索）"],
    ]) {
      const o = el("option", "", l);
      o.value = v;
      this.planMode.appendChild(o);
    }
    fMode.appendChild(this.planMode);

    const fTarget = el("div", "form-field");
    fTarget.appendChild(el("label", "form-label", "目标表达式（witnesses）"));
    this.planTarget = el("input", "text-input mono");
    this.planTarget.value = "stock(demo:TensionTimer, demo:value) <= 5.0";
    fTarget.appendChild(this.planTarget);

    const fAudClaims = el("div", "form-field");
    fAudClaims.appendChild(el("label", "form-label", "Audit revealed_claims（逗号分隔）"));
    this.auditClaims = el("input", "text-input mono");
    this.auditClaims.value = "https://rena.dev/world/PublicClue";
    fAudClaims.appendChild(this.auditClaims);

    pForm.append(fMode, fTarget, fAudClaims);
    right.appendChild(pForm);

    const pActions = el("div", "wb2-toolbar");
    this.btnPlan = el("button", "btn btn-primary", "运行混合规划 Plan");
    this.btnPlan.type = "button";
    this.btnPlan.addEventListener("click", () => this.runPlan());

    this.btnAudit = el("button", "btn btn-ghost", "视角防吃书审计 Audit");
    this.btnAudit.type = "button";
    this.btnAudit.addEventListener("click", () => this.runAudit());

    pActions.append(this.btnPlan, this.btnAudit);
    this.planOut = el("pre", "wb2-pre", "（可运行分岔扫描、目标见证搜索或视角防剧透审计）");
    right.append(pActions, this.planOut);

    grid.append(left, right);
    this.simHost.appendChild(grid);
  }

  syncPerspControls() {
    const k = this.perspSel.value;
    this.inActor.hidden = k !== "actor";
    this.inCursor.hidden = k !== "reader";
    this.inRevEvents.hidden = k !== "reader";
  }

  currentPerspectiveSpec() {
    const k = this.perspSel.value;
    if (k === "actor") {
      return { kind: "actor", actor: this.inActor.value.trim() };
    }
    if (k === "reader") {
      const evs = this.inRevEvents.value
        .split(",")
        .map((s) => s.trim())
        .filter(Boolean);
      return {
        kind: "reader",
        reveal_cursor: Math.max(0, Number(this.inCursor.value) || 0),
        revealed_events: evs,
      };
    }
    return { kind: "omniscient" };
  }

  destroyNetwork() {
    if (state.workbenchNet) {
      state.workbenchNet.destroy();
      state.workbenchNet = null;
    }
  }

  reset() {
    this.destroyNetwork();
    clearChildren(this.viewMeta);
    clearChildren(this.legendEl);
    clearChildren(this.factsTable);
    clearChildren(this.claimsHost);
    this.eventsPre.textContent = "（请先点击「投影视图」）";
    this.ctxPre.textContent = "（输入种子词并点击检索）";
    this.simOut.textContent = "（可点击 Rehearse 查看可执行动作与推演前瞻，或提交 CAS Step）";
    this.planOut.textContent = "（可运行分岔扫描、目标见证搜索或视角防剧透审计）";
    clearChildren(this.groundedHost);
    this.viewError.hidden = true;
    this.simErr.hidden = true;
    this.planErr.hidden = true;
  }

  syncPermissions() {
    this.btnStep.disabled = !this.ctx.canWrite();
  }

  async runProjectView() {
    const ds = this.ctx.getDataset();
    const branch = this.ctx.getBranch();
    if (!ds || !branch) return;
    const scope = captureContext();
    clearChildren(this.viewError);
    this.viewError.hidden = true;
    try {
      const res = await projectView(
        ds,
        branch,
        {
          perspective: this.currentPerspectiveSpec(),
          include_quarantine: this.chkQuarantine.checked,
        },
        scope
      );
      if (!contextCurrent(scope)) return;
      if (!res.ok) {
        this.viewError.textContent = "视图投影失败（" + res.errorCode + "）：" + res.errorMessage;
        this.viewError.hidden = false;
        return;
      }
      this.renderViewResult(res.data);
    } catch (e) {
      if (isContextChanged(e)) return;
      this.viewError.textContent = "视图投影异常：" + errText(e);
      this.viewError.hidden = false;
    }
  }

  renderViewResult(data) {
    clearChildren(this.viewMeta);
    const facts = Array.isArray(data.visible_facts) ? data.visible_facts : [];
    const events = Array.isArray(data.visible_events) ? data.visible_events : [];
    const quarantine = Array.isArray(data.quarantine) ? data.quarantine : [];
    for (const [k, v] of [
      ["perspective", data.perspective?.kind || "omniscient"],
      ["view_digest", (data.view_digest || "—").slice(0, 22)],
      ["as_of_time", String(data.as_of_time ?? "0")],
      ["facts", String(facts.length)],
      ["events", String(events.length)],
      ["quarantine", String(quarantine.length)],
    ]) {
      const c = el("span", "wb2-chip");
      c.append(el("span", "", k + ":"), el("strong", "", v));
      this.viewMeta.appendChild(c);
    }

    // Graph canvas
    this.destroyNetwork();
    if (window.vis && window.vis.DataSet && window.vis.Network) {
      const nodes = new window.vis.DataSet();
      const edges = new window.vis.DataSet();
      const typeMap = new Map();
      const triples = facts.map(toGraphTriple);
      addTriplesToGraph(nodes, edges, triples, typeMap);
      recolorNodes(nodes, typeMap);
      renderLegend(this.legendEl, typeMap);
      state.workbenchNet = new window.vis.Network(
        this.graphEl,
        { nodes, edges },
        graphOptions()
      );
    }

    // Facts table (shows scalar stocks & literals clearly)
    clearChildren(this.factsTable);
    const thead = el("thead");
    const trh = el("tr");
    for (const h of ["subject", "predicate", "object"]) trh.appendChild(el("th", "", h));
    thead.appendChild(trh);
    this.factsTable.appendChild(thead);
    const tbody = el("tbody");
    for (const f of facts.slice(0, 120)) {
      const tr = el("tr");
      tr.append(
        el("td", "", String(f[0] || "")),
        el("td", "", String(f[1] || "")),
        el("td", "", formatFactValue(f[2]))
      );
      tbody.appendChild(tr);
    }
    this.factsTable.appendChild(tbody);

    // Claims & Truth4 badges
    clearChildren(this.claimsHost);
    const truths = data.claim_truths || {};
    const assertions = Array.isArray(data.assertions) ? data.assertions : [];
    const keys = Object.keys(truths);
    if (!keys.length && !assertions.length) {
      this.claimsHost.appendChild(el("div", "wb2-empty", "当前视角下无可见断言或 Claim"));
    } else {
      for (const claim of keys) {
        const t = String(truths[claim] || "U");
        const row = el("div", "kv-row");
        row.appendChild(el("span", "kv-k mono", claim));
        row.appendChild(el("span", "wb2-truth-pill wb2-truth-" + t, t));
        this.claimsHost.appendChild(row);
      }
      for (const a of assertions.slice(0, 40)) {
        const t = String(a.truth || "U");
        const row = el("div", "kv-row");
        row.appendChild(
          el("span", "kv-k mono", (a.holder || "") + " [" + (a.kind || "") + "] " + (a.claim || ""))
        );
        row.appendChild(el("span", "wb2-truth-pill wb2-truth-" + t, t));
        this.claimsHost.appendChild(row);
      }
    }

    this.eventsPre.textContent = JSON.stringify({ visible_events: events, quarantine }, null, 2);
  }

  async runWorldContext() {
    const ds = this.ctx.getDataset();
    const branch = this.ctx.getBranch();
    if (!ds || !branch) return;
    const scope = captureContext();
    const seeds = this.inSeeds.value
      .split(",")
      .map((s) => s.trim())
      .filter(Boolean);
    const maxNodes = Math.min(200, Math.max(1, Number(this.inMaxNodes.value) || 25));
    try {
      const res = await queryContext(
        ds,
        branch,
        {
          perspective: this.currentPerspectiveSpec(),
          seeds,
          max_nodes: maxNodes,
        },
        scope
      );
      if (!contextCurrent(scope)) return;
      if (!res.ok) {
        this.ctxPre.textContent = "检索失败（" + res.errorCode + "）：" + res.errorMessage;
        return;
      }
      this.ctxPre.textContent = JSON.stringify(res.data, null, 2);
    } catch (e) {
      if (isContextChanged(e)) return;
      this.ctxPre.textContent = "检索异常：" + errText(e);
    }
  }

  async runRehearse() {
    const ds = this.ctx.getDataset();
    const branch = this.ctx.getBranch();
    if (!ds || !branch) return;
    const scope = captureContext();
    this.simErr.hidden = true;
    try {
      const res = await rehearseBranch(
        ds,
        branch,
        {
          actor: this.simActor.value.trim(),
          horizon_days: Number(this.simHorizon.value) || 1.0,
          policy: this.simPolicy.value,
        },
        scope
      );
      if (!contextCurrent(scope)) return;
      if (!res.ok) {
        this.simErr.textContent = "Rehearse 失败：" + res.errorMessage;
        this.simErr.hidden = false;
        return;
      }
      clearChildren(this.groundedHost);
      const actions = Array.isArray(res.data?.grounded_actions) ? res.data.grounded_actions : [];
      for (const a of actions.slice(0, 12)) {
        const b = el("button", "btn btn-ghost", (a.schema_id || "action") + " " + JSON.stringify(a.args || {}));
        b.type = "button";
        b.addEventListener("click", () => {
          this.inSchemaId.value = a.schema_id || "";
          this.inStepArgs.value = JSON.stringify(a.args || {});
        });
        this.groundedHost.appendChild(b);
      }
      this.simOut.textContent = JSON.stringify(
        {
          head_digest: res.data?.head_digest,
          recommended: res.data?.recommended || null,
          previews: res.data?.previews || [],
        },
        null,
        2
      );
    } catch (e) {
      if (isContextChanged(e)) return;
      this.simErr.textContent = "Rehearse 异常：" + errText(e);
      this.simErr.hidden = false;
    }
  }

  async runStep() {
    const ds = this.ctx.getDataset();
    const branch = this.ctx.getBranch();
    const expectedHead = this.ctx.getHeadDigest();
    if (!ds || !branch) return;
    const scope = captureContext();
    this.simErr.hidden = true;

    let argsMap = {};
    if (this.inStepArgs.value.trim()) {
      try {
        argsMap = JSON.parse(this.inStepArgs.value);
      } catch (e) {
        this.simErr.textContent = "args JSON 解析失败：" + errText(e);
        this.simErr.hidden = false;
        return;
      }
    }

    const ok = await confirmModal({
      title: "确认 CAS 原子步进（POST /step）",
      body:
        "将在分支 " +
        branch +
        " 提交步进并推进连续积分（integrator=" +
        this.simIntegrator.value +
        "），expected_head=" +
        (expectedHead || "none"),
      okLabel: "提交步进",
    });
    if (!ok || !contextCurrent(scope)) return;

    const payload = {
      expected_head: expectedHead,
      advance_horizon: Number(this.simHorizon.value) || 0.0,
      integration_budget: {
        dt: 0.1,
        max_substeps: 10000,
        root_tol: 1e-7,
        boundary_id: "default",
        integrator: this.simIntegrator.value,
      },
    };
    const sid = this.inSchemaId.value.trim();
    if (sid) {
      payload.schema_id = sid;
      payload.actor = this.simActor.value.trim();
      payload.args = argsMap;
    }

    try {
      const res = await stepBranch(ds, branch, payload, scope);
      if (!contextCurrent(scope)) return;
      if (!res.ok) {
        this.simErr.textContent = "Step 失败（HTTP " + res.status + "）：" + res.errorMessage;
        this.simErr.hidden = false;
        return;
      }
      this.simOut.textContent = JSON.stringify(res.data, null, 2);
      toast("ok", "步进已提交", "time=" + res.data?.current_time);
      if (this.ctx.onCommitted) await this.ctx.onCommitted(res.data);
    } catch (e) {
      if (isContextChanged(e)) return;
      this.simErr.textContent = "Step 异常：" + errText(e);
      this.simErr.hidden = false;
    }
  }

  async runPlan() {
    const ds = this.ctx.getDataset();
    const branch = this.ctx.getBranch();
    if (!ds || !branch) return;
    const scope = captureContext();
    this.planErr.hidden = true;
    const payload = {
      mode: this.planMode.value,
      horizon: Number(this.simHorizon.value) || 5.0,
    };
    if (this.planMode.value === "witnesses") {
      payload.target_expression = this.planTarget.value.trim();
    }
    try {
      const res = await planBranch(ds, branch, payload, scope);
      if (!contextCurrent(scope)) return;
      if (!res.ok) {
        this.planErr.textContent = "Plan 失败：" + res.errorMessage;
        this.planErr.hidden = false;
        return;
      }
      this.planOut.textContent = JSON.stringify(res.data, null, 2);
    } catch (e) {
      if (isContextChanged(e)) return;
      this.planErr.textContent = "Plan 异常：" + errText(e);
      this.planErr.hidden = false;
    }
  }

  async runAudit() {
    const ds = this.ctx.getDataset();
    const branch = this.ctx.getBranch();
    if (!ds || !branch) return;
    const scope = captureContext();
    this.planErr.hidden = true;
    const claims = this.auditClaims.value
      .split(",")
      .map((s) => s.trim())
      .filter(Boolean);
    try {
      const res = await auditBranch(
        ds,
        branch,
        { actor: this.simActor.value.trim(), revealed_claims: claims },
        scope
      );
      if (!contextCurrent(scope)) return;
      if (!res.ok) {
        this.planErr.textContent = "Audit 失败：" + res.errorMessage;
        this.planErr.hidden = false;
        return;
      }
      this.planOut.textContent = JSON.stringify(res.data, null, 2);
    } catch (e) {
      if (isContextChanged(e)) return;
      this.planErr.textContent = "Audit 异常：" + errText(e);
      this.planErr.hidden = false;
    }
  }
}
