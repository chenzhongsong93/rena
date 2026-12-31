/* rena 活态本体统一工作台主面板（WP-P2-3c）
 * 统一挂载：分支生命周期管理（Init/Fork/Merge/Revert + OpenAPI 3.1 自检）、
 * Proposal & Extraction Inbox 审校台、三视角沙盘画布及 REHEARSE/STEP/PLAN 推演。 */
"use strict";

import { el, clearChildren, toast, confirmModal, formModal, errText } from "./dom.js";
import { state } from "./state.js";
import { captureContext, contextCurrent, isContextChanged } from "./request-context.js";
import {
  listBranches,
  initBranch,
  getBranch,
  forkBranch,
  mergeBranch,
  revertBranch,
  fetchOpenApi,
} from "./workbench-api.js";
import { ProposalInboxPane } from "./workbench-inbox.js";
import { WorkbenchCanvasPane } from "./workbench-canvas.js";

const PRESET_NARRATIVE_DRAFT = {
  contract: "rena-narrative-world/1",
  world_id: "living_ontology_sandbox",
  prefix: "demo",
  description: "Living Ontology 统一工作台默认沙盘：三视角认知隔离 + 线索断言 + 连续倒计时动力学",
  actors: [
    { id: "Alice", roles: ["Investigator"], location: "Hall" },
    { id: "Bob", roles: ["Keeper"], location: "Study" },
  ],
  locations: [{ id: "Hall" }, { id: "Study" }],
  doors: [
    { id: "HallToStudy", from: "Hall", to: "Study", bidirectional: true, locked: false },
  ],
  clues: [
    {
      id: "PublicClue",
      kind: "Clue",
      world_truth: "T",
      about: ["Hall"],
      location: "Hall",
      assertions: [{ holder: "Alice", kind: "Observed", truth: "T" }],
    },
    {
      id: "SecretClaim",
      kind: "Secret",
      world_truth: "T",
      about: ["Bob"],
      assertions: [],
    },
  ],
  timers: [
    {
      id: "TensionTimer",
      initial: 10.0,
      unit: "min",
      rate: -1.0,
      trigger_at: 0.0,
      emit_event: "demo:TimeExpired",
    },
  ],
};

export class WorkbenchPanel {
  constructor(host) {
    this.host = host;
    this.active = false;
    this.tab = "inbox";
    this.branches = [];
    this.branch = "";
    this.currentMeta = null;
    this.buildDom();
  }

  datasetPerm() {
    const ds = captureContext().dataset;
    return state.context?.datasets?.find((x) => x.name === ds) || null;
  }

  canWrite() {
    const p = this.datasetPerm();
    if (p) return !!p.canWrite;
    return state.context ? !state.context.authEnabled : false;
  }

  canAdmin() {
    const p = this.datasetPerm();
    if (p) return !!p.canAdmin || !!state.context?.globalAdmin;
    return state.context ? !state.context.authEnabled : false;
  }

  buildDom() {
    clearChildren(this.host);
    const shell = el("div", "wb2-shell");

    const hdr = el("header", "wb2-header");
    const tg = el("div", "wb2-title-group");
    tg.append(
      el("span", "wb2-eyebrow", "LIVING ONTOLOGY · ON-HDS UNIFIED WORKBENCH"),
      el("h2", "wb2-title", "活态本体工作台 & Proposal Inbox"),
      el(
        "p",
        "wb2-sub",
        "直连 causal/v1/branches* 与 :proposals 账本：支持多分支 CoW、8 状态提案审校与三视角非干涉推演。"
      )
    );
    hdr.appendChild(tg);
    shell.appendChild(hdr);

    // Branch control strip
    const bBar = el("div", "wb2-branch-bar");
    const picker = el("label", "wb2-branch-picker");
    picker.appendChild(el("span", "", "branch"));
    this.branchSel = el("select", "select");
    this.branchSel.setAttribute("aria-label", "分支选择");
    this.branchSel.addEventListener("change", () => {
      this.branch = this.branchSel.value;
      this.refreshBranchDetails();
      this.updateHash();
    });
    picker.appendChild(this.branchSel);

    this.metaChips = el("div", "wb2-meta-chips");

    const bActs = el("div", "wb2-branch-actions");
    this.btnRefresh = el("button", "btn btn-ghost", "刷新");
    this.btnRefresh.type = "button";
    this.btnRefresh.addEventListener("click", () => this.refresh());

    this.btnInit = el("button", "btn btn-primary", "+ 新建分支");
    this.btnInit.type = "button";
    this.btnInit.addEventListener("click", () => this.openInitModal());

    this.btnFork = el("button", "btn btn-ghost", "CoW 分叉");
    this.btnFork.type = "button";
    this.btnFork.addEventListener("click", () => this.openForkModal());

    this.btnMerge = el("button", "btn btn-ghost", "合入 / 变基");
    this.btnMerge.type = "button";
    this.btnMerge.addEventListener("click", () => this.openMergeModal());

    this.btnRevert = el("button", "btn btn-danger", "撤回 Revert");
    this.btnRevert.type = "button";
    this.btnRevert.addEventListener("click", () => this.openRevertModal());

    this.btnOpenApi = el("button", "btn btn-ghost", "OpenAPI 3.1");
    this.btnOpenApi.type = "button";
    this.btnOpenApi.addEventListener("click", () => this.openApiModal());

    bActs.append(
      this.btnRefresh,
      this.btnInit,
      this.btnFork,
      this.btnMerge,
      this.btnRevert,
      this.btnOpenApi
    );
    bBar.append(picker, this.metaChips, bActs);
    shell.appendChild(bBar);

    this.errorBar = el("div", "error-bar");
    this.errorBar.hidden = true;
    shell.appendChild(this.errorBar);

    // Sub-tabs
    const tabs = el("div", "wb2-tabs");
    tabs.setAttribute("role", "tablist");
    this.tabButtons = {};
    this.tabViews = {};
    for (const [id, label] of [
      ["inbox", "提案审校 Inbox"],
      ["canvas", "活态沙盘画布"],
      ["sim", "推演与规划"],
    ]) {
      const btn = el("button", "wb2-tab" + (id === this.tab ? " is-active" : ""), label);
      btn.type = "button";
      btn.id = "wb2-tab-" + id;
      btn.setAttribute("role", "tab");
      btn.setAttribute("aria-selected", String(id === this.tab));
      btn.addEventListener("click", () => this.showTab(id));
      tabs.appendChild(btn);
      this.tabButtons[id] = btn;

      const view = el("div", "wb2-view");
      view.id = "wb2-view-" + id;
      view.hidden = id !== this.tab;
      view.setAttribute("role", "tabpanel");
      this.tabViews[id] = view;
    }
    shell.append(tabs, this.tabViews.inbox, this.tabViews.canvas, this.tabViews.sim);
    this.host.appendChild(shell);

    const ctxApi = {
      getDataset: () => captureContext().dataset,
      getBranch: () => this.branch,
      getHeadDigest: () => this.currentMeta?.head_digest || "",
      getPrefix: () => this.currentMeta?.prefix || "demo",
      getBaseNs: () => this.currentMeta?.base_ns || "https://rena.dev/world/",
      canWrite: () => this.canWrite(),
      canAdmin: () => this.canAdmin(),
      onCommitted: async () => {
        await this.refresh();
        if (this.tab === "canvas") await this.canvasPane.runProjectView();
      },
    };
    this.inboxPane = new ProposalInboxPane(this.tabViews.inbox, ctxApi);
    this.canvasPane = new WorkbenchCanvasPane(this.tabViews.canvas, this.tabViews.sim, ctxApi);
  }

  showTab(tabId, updateUrl = true) {
    if (!this.tabViews[tabId]) return;
    this.tab = tabId;
    for (const [k, btn] of Object.entries(this.tabButtons)) {
      const on = k === tabId;
      btn.classList.toggle("is-active", on);
      btn.setAttribute("aria-selected", String(on));
      this.tabViews[k].hidden = !on;
    }
    if (this.active && this.branch) {
      if (tabId === "inbox") this.inboxPane.refresh();
      if (tabId === "canvas") this.canvasPane.runProjectView();
    }
    if (updateUrl) this.updateHash();
  }

  updateHash() {
    if (!this.active) return;
    const p = new URLSearchParams({
      panel: "workbench",
      dataset: captureContext().dataset || "",
      tab: this.tab,
    });
    if (this.branch) p.set("branch", this.branch);
    history.replaceState(null, "", "#" + p.toString());
  }

  async canLeave() {
    return true;
  }

  reset() {
    this.branches = [];
    this.branch = "";
    this.currentMeta = null;
    clearChildren(this.branchSel);
    clearChildren(this.metaChips);
    clearChildren(this.errorBar);
    this.errorBar.hidden = true;
    this.inboxPane.reset();
    this.canvasPane.reset();
    this.syncButtons();
  }

  async activate() {
    this.active = true;
    await this.refresh();
  }

  deactivate() {
    this.active = false;
  }

  syncButtons() {
    const w = this.canWrite();
    const hasBranch = !!this.branch;
    this.btnInit.disabled = !w;
    this.btnFork.disabled = !w || !hasBranch;
    this.btnMerge.disabled = !w || !hasBranch;
    this.btnRevert.disabled = !w || !hasBranch;
    if (this.inboxPane) this.inboxPane.syncWriteButtons();
    this.canvasPane.syncPermissions();
  }

  async refresh() {
    const scope = captureContext();
    const ds = scope.dataset;
    this.syncButtons();
    clearChildren(this.errorBar);
    this.errorBar.hidden = true;
    if (!ds) {
      this.errorBar.textContent = "当前没有可用的数据集。请先在「数据集」面板创建一个数据集。";
      this.errorBar.hidden = false;
      return;
    }
    try {
      const res = await listBranches(ds, scope);
      if (!contextCurrent(scope)) return;
      if (!res.ok) {
        this.errorBar.textContent = "读取分支列表失败（" + res.errorCode + "）：" + res.errorMessage;
        this.errorBar.hidden = false;
        return;
      }
      this.branches = Array.isArray(res.data?.branches) ? res.data.branches : [];
      const prev = this.branch;
      clearChildren(this.branchSel);
      for (const b of this.branches) {
        const opt = el("option", "", b.branch);
        opt.value = b.branch;
        this.branchSel.appendChild(opt);
      }
      if (this.branches.some((b) => b.branch === prev)) {
        this.branch = prev;
      } else if (this.branches.some((b) => b.branch === "main")) {
        this.branch = "main";
      } else {
        this.branch = this.branches[0]?.branch || "";
      }
      this.branchSel.value = this.branch;
      this.branchSel.disabled = !this.branches.length;
      await this.refreshBranchDetails();
      this.updateHash();
    } catch (e) {
      if (isContextChanged(e)) return;
      this.errorBar.textContent = "刷新工作台失败：" + errText(e);
      this.errorBar.hidden = false;
    }
  }

  async refreshBranchDetails() {
    const scope = captureContext();
    const ds = scope.dataset;
    this.syncButtons();
    clearChildren(this.metaChips);
    if (!ds || !this.branch) {
      this.currentMeta = null;
      this.inboxPane.refresh();
      return;
    }
    const found = this.branches.find((b) => b.branch === this.branch) || null;
    try {
      const res = await getBranch(ds, this.branch, scope);
      if (!contextCurrent(scope)) return;
      const d = res.ok && res.data ? res.data : found || {};
      this.currentMeta = { ...found, ...d };
      const headShort = this.currentMeta.head_digest
        ? this.currentMeta.head_digest.slice(0, 18) + "…"
        : "—";
      for (const [k, v] of [
        ["head", headShort],
        ["time", String(this.currentMeta.current_time ?? 0)],
        ["quads", String(this.currentMeta.quad_count ?? "—")],
        ["schema", this.currentMeta.has_mechanisms ? "active" : "none"],
      ]) {
        const c = el("span", "wb2-chip");
        c.append(el("span", "", k + ":"), el("strong", "", v));
        this.metaChips.appendChild(c);
      }
    } catch (e) {
      if (isContextChanged(e)) return;
      this.currentMeta = found;
    }
    await this.inboxPane.refresh();
    if (this.tab === "canvas") {
      await this.canvasPane.runProjectView();
    }
  }

  async openInitModal() {
    const scope = captureContext();
    const ds = scope.dataset;
    if (!ds) return;
    const form = await formModal({
      title: "初始化活态分支（POST /branches）",
      okLabel: "初始化分支",
      fields: [
        {
          key: "branch",
          label: "分支名称",
          value: this.branches.some((b) => b.branch === "main") ? "branch-1" : "main",
          validate: (v) => (/^[A-Za-z0-9][A-Za-z0-9_.-]{0,63}$/.test(v) ? null : "仅允许字母/数字/_ . -"),
        },
        {
          key: "mode",
          label: "初始模板",
          type: "select",
          value: "preset",
          options: [
            { value: "preset", label: "内置 Living Ontology 沙盘（三视角+线索+倒计时）" },
            { value: "empty", label: "空白分支（仅建分支骨架）" },
          ],
        },
        {
          key: "inherit",
          label: "继承数据集默认图三元组（inherit_default_graph）",
          type: "checkbox",
          value: true,
        },
      ],
    });
    if (!form || !contextCurrent(scope)) return;
    const body =
      form.mode === "preset"
        ? {
            branch: form.branch,
            base_ns: "https://rena.dev/world/",
            prefix: "demo",
            inherit_default_graph: form.inherit,
            narrative: PRESET_NARRATIVE_DRAFT,
          }
        : {
            branch: form.branch,
            inherit_default_graph: form.inherit,
            turtle: "",
          };
    const res = await initBranch(ds, body, scope);
    if (!contextCurrent(scope)) return;
    if (!res.ok) {
      toast("err", "初始化分支失败", res.errorMessage);
      return;
    }
    this.branch = form.branch;
    toast("ok", "分支已就绪", ds + "/" + form.branch);
    await this.refresh();
  }

  async openForkModal() {
    const scope = captureContext();
    const ds = scope.dataset;
    if (!ds || !this.branch) return;
    const form = await formModal({
      title: "CoW 分叉新分支（来源：" + this.branch + "）",
      okLabel: "创建分叉",
      fields: [
        {
          key: "target",
          label: "目标分支名",
          placeholder: "如 what-if-1",
          validate: (v) => (/^[A-Za-z0-9][A-Za-z0-9_.-]{0,63}$/.test(v) ? null : "仅允许字母/数字/_ . -"),
        },
      ],
    });
    if (!form || !contextCurrent(scope)) return;
    const res = await forkBranch(ds, this.branch, form.target, scope);
    if (!contextCurrent(scope)) return;
    if (!res.ok) {
      toast("err", "CoW 分叉失败", res.errorMessage);
      return;
    }
    this.branch = form.target;
    toast("ok", "CoW 分叉已建立", form.target);
    await this.refresh();
  }

  async openMergeModal() {
    const scope = captureContext();
    const ds = scope.dataset;
    if (!ds || !this.branch) return;
    const others = this.branches.filter((b) => b.branch !== this.branch);
    if (!others.length) {
      toast("warn", "没有可合入源分支", "请先分叉或新建另一条分支后再合入当前目标分支。");
      return;
    }
    const form = await formModal({
      title: "Canonize / Rebase 合入至 " + this.branch,
      okLabel: "执行合入",
      fields: [
        {
          key: "source",
          label: "源分支（source_branch）",
          type: "select",
          options: others.map((b) => ({ value: b.branch, label: b.branch })),
        },
        {
          key: "integrator",
          label: "目标积分器（target_integrator）",
          type: "select",
          value: "rk4",
          options: [
            { value: "rk4", label: "rk4（固定步长默认）" },
            { value: "rk45", label: "rk45（自适应重仿真标记）" },
          ],
        },
      ],
    });
    if (!form || !contextCurrent(scope)) return;
    const res = await mergeBranch(
      ds,
      this.branch,
      {
        source_branch: form.source,
        expected_head: this.currentMeta?.head_digest || undefined,
        target_integrator: form.integrator,
      },
      scope
    );
    if (!contextCurrent(scope)) return;
    if (!res.ok) {
      toast("err", "合入失败", res.errorMessage);
      return;
    }
    toast("ok", "分支合入完成", "strategy=" + (res.data?.strategy || "ok"));
    await this.refresh();
  }

  async openRevertModal() {
    const scope = captureContext();
    const ds = scope.dataset;
    if (!ds || !this.branch) return;
    const form = await formModal({
      title: "原子撤回 Commit（POST /revert）",
      okLabel: "确认撤回",
      fields: [
        {
          key: "exec_id",
          label: "待撤回 exec_id",
          placeholder: "可从 Inbox Committed 卡片复制",
          validate: (v) => (v ? null : "exec_id 不能为空"),
        },
      ],
    });
    if (!form || !contextCurrent(scope)) return;
    const res = await revertBranch(
      ds,
      this.branch,
      {
        exec_id: form.exec_id,
        expected_head: this.currentMeta?.head_digest || undefined,
      },
      scope
    );
    if (!contextCurrent(scope)) return;
    if (!res.ok) {
      toast("err", "撤回失败", res.errorMessage);
      return;
    }
    toast("ok", "已原子撤回", res.data?.restored_head || "");
    await this.refresh();
  }

  async openApiModal() {
    const scope = captureContext();
    const res = await fetchOpenApi(scope);
    if (!contextCurrent(scope)) return;
    if (!res.ok || !res.data) {
      toast("err", "读取 OpenAPI 3.1 失败", res.errorMessage);
      return;
    }
    const paths = Object.keys(res.data.paths || {});
    const body = el("div");
    body.appendChild(
      el(
        "div",
        "",
        "OpenAPI 版本：" +
          (res.data.openapi || "—") +
          " · 发现路径数：" +
          paths.length +
          "（源自 ApiServerState + PluginRegistry 单一真相源）"
      )
    );
    body.appendChild(el("pre", "wb2-pre", paths.join("\n")));
    await confirmModal({ title: "GET /v1/openapi.json", body, okLabel: "关闭" });
  }
}
