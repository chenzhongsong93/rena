/* rena Proposal & Extraction Inbox 审校台（WP-P2-3c）
 * 承载 8 状态机（Draft/Verified/Rehearsed/Approved/Committed/Stale/Expired/Rejected）、
 * Tier-1 StageTurtle / Tier-2 MechanismPatch 提交、409/422 显式冲突与诊断呈现、
 * 以及基于 dataset + epoch 的迟到响应丢弃。全部节点仅经 el()/textContent 构造。 */
"use strict";

import { $, el, clearChildren, toast, confirmModal, formModal, errText, copyText } from "./dom.js";
import { captureContext, contextCurrent, isContextChanged } from "./request-context.js";
import {
  nowUtcIso,
  listProposals,
  submitOrWorkProposal,
  decideProposal,
} from "./workbench-api.js";

const SAMPLE_STAGE_TURTLE =
  "@prefix demo: <https://rena.dev/world/> .\ndemo:Alice demo:notes demo:PublicClue .\n";

const SAMPLE_PATCH_JSON = JSON.stringify(
  {
    patch_id: "patch-inbox-demo-1",
    rationale: "示例商业/机制补充补丁",
    added_dimensions: [],
    added_property_units: {},
    added_lookup_tables: {},
    added_auxiliaries: [],
    added_flows: [],
    added_thresholds: [],
    added_actions: [],
    retired_template_ids: [],
    retired_rule_ids: [],
    retired_action_ids: [],
  },
  null,
  2
);

function shortHead(h) {
  if (!h) return "—";
  return h.length > 20 ? h.slice(0, 14) + "…" + h.slice(-4) : h;
}

export class ProposalInboxPane {
  constructor(host, ctx) {
    this.host = host;
    this.ctx = ctx; // { getDataset, getBranch, getHeadDigest, getPrefix, getBaseNs, canWrite, canAdmin, onCommitted }
    this.proposals = [];
    this.statusFilter = "";
    this.anchoredAt = "";
    this.busy = false;
    this.formOpen = false;
    this.buildDom();
    this.syncWriteButtons();
  }

  buildDom() {
    clearChildren(this.host);

    const topCard = el("div", "card");
    const head = el("div", "card-head");
    head.appendChild(el("span", "card-title", "Proposal & Extraction Inbox（提案审校队列）"));
    const actions = el("span", "card-actions");

    this.filterSel = el("select", "select");
    this.filterSel.setAttribute("aria-label", "提案状态过滤");
    for (const [val, label] of [
      ["", "全部状态"],
      ["draft", "Draft"],
      ["verified", "Verified"],
      ["rehearsed", "Rehearsed"],
      ["approved", "Approved"],
      ["committed", "Committed"],
      ["stale", "Stale"],
      ["expired", "Expired"],
      ["rejected", "Rejected"],
    ]) {
      const opt = el("option", "", label);
      opt.value = val;
      this.filterSel.appendChild(opt);
    }
    this.filterSel.addEventListener("change", () => {
      this.statusFilter = this.filterSel.value;
      this.refresh();
    });

    this.anchorInput = el("input", "text-input mono");
    this.anchorInput.type = "text";
    this.anchorInput.placeholder = "anchored_at (可选 UTC)";
    this.anchorInput.setAttribute("aria-label", "审校锚定时刻");
    this.anchorInput.addEventListener("change", () => {
      this.anchoredAt = this.anchorInput.value.trim();
    });

    const btnNow = el("button", "btn btn-ghost", "当前 UTC");
    btnNow.type = "button";
    btnNow.addEventListener("click", () => {
      this.anchoredAt = nowUtcIso();
      this.anchorInput.value = this.anchoredAt;
      this.refresh();
    });

    const btnClearTime = el("button", "btn btn-ghost", "清除");
    btnClearTime.type = "button";
    btnClearTime.addEventListener("click", () => {
      this.anchoredAt = "";
      this.anchorInput.value = "";
      this.refresh();
    });

    this.btnRefresh = el("button", "btn btn-ghost", "刷新提案");
    this.btnRefresh.type = "button";
    this.btnRefresh.addEventListener("click", () => this.refresh());

    this.btnToggleForm = el("button", "btn btn-primary", "+ 新建提案");
    this.btnToggleForm.type = "button";
    this.btnToggleForm.addEventListener("click", () => {
      this.formOpen = !this.formOpen;
      this.formWrap.hidden = !this.formOpen;
    });

    actions.append(
      this.filterSel,
      this.anchorInput,
      btnNow,
      btnClearTime,
      this.btnRefresh,
      this.btnToggleForm
    );
    head.appendChild(actions);
    topCard.appendChild(head);

    this.errorBox = el("div", "error-bar");
    this.errorBox.hidden = true;
    topCard.appendChild(this.errorBox);

    this.formWrap = el("div", "wb2-subpanel");
    this.formWrap.hidden = true;
    this.buildSubmitForm();
    topCard.appendChild(this.formWrap);

    this.cardsHost = el("div", "wb2-cards");
    topCard.appendChild(this.cardsHost);
    this.host.appendChild(topCard);
  }

  buildSubmitForm() {
    const row = el("div", "wb2-grid-form");

    const fId = el("div", "form-field");
    fId.appendChild(el("label", "form-label", "proposal_id（可选，默认自动分配）"));
    this.inPropId = el("input", "text-input mono");
    this.inPropId.placeholder = "如 prop-ui-001";
    fId.appendChild(this.inPropId);

    const fKind = el("div", "form-field");
    fKind.appendChild(el("label", "form-label", "提案形态"));
    this.inKind = el("select", "select");
    for (const [val, lbl] of [
      ["stage_turtle", "Tier-1 · StageTurtle（抽取与事实提案）"],
      ["mechanism_patch", "Tier-2 · MechanismPatch（机制/规则演化）"],
    ]) {
      const opt = el("option", "", lbl);
      opt.value = val;
      this.inKind.appendChild(opt);
    }
    this.inKind.addEventListener("change", () => this.syncKindFields());
    fKind.appendChild(this.inKind);

    const fPersp = el("div", "form-field");
    fPersp.appendChild(el("label", "form-label", "视角 Perspective"));
    this.inPersp = el("select", "select");
    for (const [val, lbl] of [
      ["omniscient", "omniscient（作者全知）"],
      ["actor", "actor（角色受限视角）"],
      ["reader", "reader（在线读者视角·写入必拒）"],
    ]) {
      const opt = el("option", "", lbl);
      opt.value = val;
      this.inPersp.appendChild(opt);
    }
    fPersp.appendChild(this.inPersp);

    const fActor = el("div", "form-field");
    fActor.appendChild(el("label", "form-label", "Actor / Revealed Claims"));
    this.inActor = el("input", "text-input mono");
    this.inActor.placeholder = "actor: https://rena.dev/world/Alice";
    this.inActor.value = "https://rena.dev/world/Alice";
    fActor.appendChild(this.inActor);

    const fClaims = el("div", "form-field");
    fClaims.appendChild(el("label", "form-label", "revealed_claims（逗号分隔 IRI）"));
    this.inClaims = el("input", "text-input mono");
    this.inClaims.placeholder = "可选，如 https://rena.dev/world/SecretClaim";
    fClaims.appendChild(this.inClaims);

    const fTtl = el("div", "form-field");
    fTtl.appendChild(el("label", "form-label", "TTL 秒数 & idempotency_key"));
    const ttlRow = el("div", "wb2-toolbar");
    this.inTtl = el("input", "text-input mono");
    this.inTtl.value = "3600";
    this.inTtl.style.width = "90px";
    this.inIdem = el("input", "text-input mono");
    this.inIdem.placeholder = "idempotency_key (可选)";
    ttlRow.append(this.inTtl, this.inIdem);
    fTtl.appendChild(ttlRow);

    row.append(fId, fKind, fPersp, fActor, fClaims, fTtl);
    this.formWrap.appendChild(row);

    this.stageBlock = el("div", "form-field");
    this.stageBlock.appendChild(el("label", "form-label", "Turtle 增量内容（stage_turtle）"));
    this.inTurtle = el("textarea", "wb2-textarea");
    this.inTurtle.value = SAMPLE_STAGE_TURTLE;
    this.stageBlock.appendChild(this.inTurtle);

    this.patchBlock = el("div", "form-field");
    this.patchBlock.hidden = true;
    this.patchBlock.appendChild(el("label", "form-label", "MechanismPatch JSON & probe_horizon"));
    this.inHorizon = el("input", "text-input mono");
    this.inHorizon.value = "2.0";
    this.inHorizon.placeholder = "probe_horizon (可选，如 2.0)";
    this.inPatchJson = el("textarea", "wb2-textarea");
    this.inPatchJson.value = SAMPLE_PATCH_JSON;
    this.patchBlock.append(this.inHorizon, this.inPatchJson);

    const bar = el("div", "wb2-toolbar");
    const btnFill = el("button", "btn btn-ghost", "填充示例提案");
    btnFill.type = "button";
    btnFill.addEventListener("click", () => {
      if (this.inKind.value === "stage_turtle") {
        this.inPersp.value = "omniscient";
        this.inClaims.value = "";
        this.inTurtle.value = SAMPLE_STAGE_TURTLE;
      } else {
        this.inPatchJson.value = SAMPLE_PATCH_JSON;
        this.inHorizon.value = "2.0";
      }
    });
    this.btnSubmit = el("button", "btn btn-primary", "提交为 Draft");
    this.btnSubmit.type = "button";
    this.btnSubmit.addEventListener("click", () => this.submitNewProposal());
    bar.append(btnFill, this.btnSubmit);

    this.formWrap.append(this.stageBlock, this.patchBlock, bar);
  }

  syncKindFields() {
    const isPatch = this.inKind.value === "mechanism_patch";
    this.stageBlock.hidden = isPatch;
    this.patchBlock.hidden = !isPatch;
  }

  showErr(msg) {
    clearChildren(this.errorBox);
    this.errorBox.appendChild(el("span", "", msg));
    this.errorBox.hidden = false;
  }

  clearErr() {
    clearChildren(this.errorBox);
    this.errorBox.hidden = true;
  }

  syncWriteButtons() {
    const writeAllowed = this.ctx.canWrite() && !!this.ctx.getBranch();
    this.btnToggleForm.disabled = !writeAllowed;
    this.btnSubmit.disabled = !writeAllowed;
    if (!writeAllowed && this.formOpen) {
      this.formOpen = false;
      this.formWrap.hidden = true;
    }
  }

  reset() {
    this.proposals = [];
    this.clearErr();
    clearChildren(this.cardsHost);
    this.syncWriteButtons();
  }

  async refresh(opts = {}) {
    this.syncWriteButtons();
    const ds = this.ctx.getDataset();
    const branch = this.ctx.getBranch();
    if (!ds || !branch) {
      clearChildren(this.cardsHost);
      this.cardsHost.appendChild(el("div", "wb2-empty", "请先选择或初始化活态分支后查看提案队列。"));
      return;
    }
    const scope = captureContext();
    if (!opts.preserveError) this.clearErr();
    try {
      const res = await listProposals(
        ds,
        branch,
        { status: this.statusFilter || undefined, anchored_at: this.anchoredAt || undefined },
        scope
      );
      if (!contextCurrent(scope)) return;
      if (!res.ok) {
        this.showErr("拉取提案队列失败（" + res.errorCode + "）：" + res.errorMessage);
        return;
      }
      this.proposals = Array.isArray(res.data?.proposals) ? res.data.proposals : [];
      this.renderCards();
    } catch (e) {
      if (isContextChanged(e)) return;
      this.showErr("拉取提案队列异常：" + errText(e));
    }
  }

  async submitNewProposal() {
    const ds = this.ctx.getDataset();
    const branch = this.ctx.getBranch();
    if (!ds || !branch) return;
    const scope = captureContext();
    this.clearErr();

    let payload;
    if (this.inKind.value === "stage_turtle") {
      const pKind = this.inPersp.value;
      let perspective = { kind: "omniscient" };
      if (pKind === "actor") {
        perspective = { kind: "actor", actor: this.inActor.value.trim() };
      } else if (pKind === "reader") {
        perspective = { kind: "reader", reveal_cursor: 0, revealed_events: [] };
      }
      const claims = this.inClaims.value
        .split(",")
        .map((s) => s.trim())
        .filter(Boolean);
      payload = {
        kind: "stage_turtle",
        perspective,
        turtle: this.inTurtle.value,
        revealed_claims: claims,
      };
    } else {
      let patch;
      try {
        patch = JSON.parse(this.inPatchJson.value);
      } catch (e) {
        this.showErr("MechanismPatch JSON 解析失败：" + errText(e));
        return;
      }
      const hRaw = this.inHorizon.value.trim();
      payload = {
        kind: "mechanism_patch",
        patch,
        ...(hRaw ? { probe_horizon: Number(hRaw) } : {}),
      };
    }

    const req = {
      payload,
      anchored_at: this.anchoredAt || nowUtcIso(),
    };
    const pid = this.inPropId.value.trim();
    if (pid) req.proposal_id = pid;
    const idem = this.inIdem.value.trim();
    if (idem) req.idempotency_key = idem;
    const ttl = Number(this.inTtl.value.trim());
    if (Number.isFinite(ttl) && ttl > 0) req.ttl_seconds = Math.floor(ttl);

    this.btnSubmit.disabled = true;
    try {
      const res = await submitOrWorkProposal(ds, branch, req, scope);
      if (!contextCurrent(scope)) return;
      if (!res.ok) {
        this.showErr("提交提案失败（HTTP " + res.status + " · " + res.errorCode + "）：" + res.errorMessage);
        return;
      }
      toast("ok", "提案已入队列", res.data?.proposal?.proposal_id || "Draft");
      this.inPropId.value = "";
      this.formOpen = false;
      this.formWrap.hidden = true;
      await this.refresh();
    } catch (e) {
      if (isContextChanged(e)) return;
      this.showErr("提交提案异常：" + errText(e));
    } finally {
      this.btnSubmit.disabled = !this.ctx.canWrite();
    }
  }

  async runWork(rec, action) {
    const ds = this.ctx.getDataset();
    const branch = this.ctx.getBranch();
    if (!ds || !branch) return;
    const scope = captureContext();
    this.clearErr();
    const body = { proposal_id: rec.proposal_id, action };
    if (this.anchoredAt) body.anchored_at = this.anchoredAt;
    try {
      const res = await submitOrWorkProposal(ds, branch, body, scope);
      if (!contextCurrent(scope)) return;
      if (res.status === 409) {
        this.showErr(
          "分支头冲突 (409 Conflict)：提案 " +
            rec.proposal_id +
            " 基准头已过期（" +
            res.errorMessage +
            "）。请点击 Reverify 基于最新分支头重验，绝不静默重放。"
        );
        await this.refresh({ preserveError: true });
        return;
      }
      if (res.status === 422) {
        this.showErr(
          "一致性校验拒绝 (422)：" + res.errorMessage
        );
        await this.refresh({ preserveError: true });
        return;
      }
      if (!res.ok) {
        this.showErr("操作 " + action + " 失败（HTTP " + res.status + "）：" + res.errorMessage);
        await this.refresh({ preserveError: true });
        return;
      }
      toast("ok", "提案状态已推进", rec.proposal_id + " -> " + (res.data?.proposal?.status || action));
      await this.refresh();
    } catch (e) {
      if (isContextChanged(e)) return;
      this.showErr("操作 " + action + " 异常：" + errText(e));
    }
  }

  async runDecide(rec, action) {
    const ds = this.ctx.getDataset();
    const branch = this.ctx.getBranch();
    if (!ds || !branch) return;
    const scope = captureContext();
    this.clearErr();

    let reason = null;
    let idempotencyKey = null;

    if (action === "reject") {
      const form = await formModal({
        title: "驳回提案 " + rec.proposal_id,
        okLabel: "确认驳回",
        fields: [
          {
            key: "reason",
            label: "驳回理由（可选）",
            placeholder: "如：违反视角保密契约 / 规则冗余",
          },
        ],
      });
      if (!form || !contextCurrent(scope)) return;
      reason = form.reason || "rejected in workbench inbox";
    } else if (action === "commit") {
      idempotencyKey = "commit-" + rec.proposal_id + "-" + Date.now();
      const body = el("div");
      body.appendChild(
        el(
          "div",
          "",
          "即将经唯一空气闸原子提交提案 " +
            rec.proposal_id +
            "，推进分支 " +
            branch +
            " 状态并写入 PROV-O 血缘。"
        )
      );
      body.appendChild(el("code", "", "base_head: " + rec.base_head));
      body.appendChild(el("code", "", "idempotency_key: " + idempotencyKey));
      const ok = await confirmModal({
        title: "确认原子提交提案（Commit）",
        body,
        okLabel: "原子提交 Commit",
      });
      if (!ok || !contextCurrent(scope)) return;
    }

    const req = { action };
    if (this.anchoredAt) req.anchored_at = this.anchoredAt;
    if (reason) req.reason = reason;
    if (idempotencyKey) req.idempotency_key = idempotencyKey;

    try {
      const res = await decideProposal(ds, branch, rec.proposal_id, req, scope);
      if (!contextCurrent(scope)) return;
      if (res.status === 409) {
        this.showErr(
          "提交阻断 (409 Conflict)：主分支已被其他操作推进（" +
            res.errorMessage +
            "）。请刷新后使用 Reverify 基于最新基线头重新校验。"
        );
        await this.refresh({ preserveError: true });
        return;
      }
      if (!res.ok) {
        this.showErr("审批操作 " + action + " 失败（HTTP " + res.status + "）：" + res.errorMessage);
        await this.refresh({ preserveError: true });
        return;
      }
      const nextStatus = res.data?.proposal?.status || action;
      toast("ok", "审批完成", rec.proposal_id + " -> " + nextStatus);
      if (action === "commit" && this.ctx.onCommitted) {
        await this.ctx.onCommitted(res.data?.proposal);
      } else {
        await this.refresh();
      }
    } catch (e) {
      if (isContextChanged(e)) return;
      this.showErr("审批操作异常：" + errText(e));
    }
  }

  renderCards() {
    clearChildren(this.cardsHost);
    this.syncWriteButtons();
    const writeAllowed = this.ctx.canWrite();
    const adminAllowed = this.ctx.canAdmin();
    const currentHead = this.ctx.getHeadDigest();

    if (!this.proposals.length) {
      this.cardsHost.appendChild(
        el("div", "wb2-empty", "当前分支与过滤条件下暂无提案记录。可点击「+ 新建提案」或通过 Agent / HTTP 提交 Draft。")
      );
      return;
    }

    for (const rec of this.proposals) {
      const status = String(rec.status || "draft").toLowerCase();
      const terminal = ["committed", "expired", "rejected"].includes(status);
      const drifted = !terminal && !!currentHead && rec.base_head !== currentHead;

      const card = el(
        "article",
        "wb2-proposal-card" + (status === "stale" || drifted ? " is-stale" : status === "committed" ? " is-committed" : "")
      );
      card.dataset.proposalId = rec.proposal_id;

      const head = el("div", "wb2-proposal-head");
      head.appendChild(el("span", "wb2-prop-id", rec.proposal_id));

      const pill = el("span", "wb2-status-pill status-" + status, status);
      head.appendChild(pill);

      const kindLabel = rec.payload?.kind === "mechanism_patch" ? "Tier-2 MechanismPatch" : "Tier-1 StageTurtle";
      head.appendChild(el("span", "wb2-chip", kindLabel));

      if (drifted || status === "stale") {
        head.appendChild(el("span", "wb2-drift-badge", "基准头已漂移 · 需 Reverify"));
      }
      card.appendChild(head);

      const meta = el("div", "wb2-prop-meta");
      const headBtn = el("button", "btn btn-ghost", "base: " + shortHead(rec.base_head));
      headBtn.type = "button";
      headBtn.title = rec.base_head || "";
      headBtn.addEventListener("click", async () => {
        if (rec.base_head) {
          await copyText(rec.base_head);
          toast("info", "已复制 base_head", rec.base_head);
        }
      });
      meta.appendChild(headBtn);
      meta.appendChild(el("span", "", "digest: " + shortHead(rec.payload_digest)));
      if (rec.created_by) meta.appendChild(el("span", "", "by: " + rec.created_by));
      if (rec.decided_by) meta.appendChild(el("span", "", "decided: " + rec.decided_by));
      meta.appendChild(el("span", "", "expires: " + (rec.expires_at || "—")));
      if (rec.committed_exec_id) {
        meta.appendChild(el("span", "", "exec_id: " + rec.committed_exec_id));
      }
      card.appendChild(meta);

      if (Array.isArray(rec.diagnostics) && rec.diagnostics.length) {
        const dList = el("div", "wb2-diag-list");
        for (const d of rec.diagnostics) {
          const item = el(
            "div",
            "wb2-diag-item",
            "[" + (d.code || "DIAG") + "] " + (d.human_message || "") + (d.repair_hint ? " · 建议：" + d.repair_hint : "")
          );
          dList.appendChild(item);
        }
        card.appendChild(dList);
      }

      const det = el("details");
      det.appendChild(el("summary", "wb2-chip", "查看载荷与试演摘要"));
      const pre = el("pre", "wb2-pre", JSON.stringify({ payload: rec.payload, rehearsal_summary: rec.rehearsal_summary || null }, null, 2));
      det.appendChild(pre);
      card.appendChild(det);

      if (!terminal) {
        const bar = el("div", "wb2-prop-actions");
        const addBtn = (label, cls, allowed, titleHint, onClick) => {
          const b = el("button", "btn " + cls, label);
          b.type = "button";
          b.disabled = !allowed;
          if (!allowed) b.title = titleHint;
          b.addEventListener("click", onClick);
          bar.appendChild(b);
        };

        if (status === "stale" || drifted) {
          addBtn("Reverify", "btn-primary", writeAllowed, "需 Write 权限", () => this.runWork(rec, "reverify"));
        } else if (status === "draft") {
          addBtn("Verify", "btn-primary", writeAllowed, "需 Write 权限", () => this.runWork(rec, "verify"));
        } else if (status === "verified") {
          addBtn("Rehearse", "btn-ghost", writeAllowed, "需 Write 权限", () => this.runWork(rec, "rehearse"));
          addBtn("Approve", "btn-primary", adminAllowed, "需 Admin 权限", () => this.runDecide(rec, "approve"));
        } else if (status === "rehearsed") {
          addBtn("Approve", "btn-primary", adminAllowed, "需 Admin 权限", () => this.runDecide(rec, "approve"));
        } else if (status === "approved") {
          addBtn("Commit", "btn-primary", adminAllowed, "需 Admin 权限", () => this.runDecide(rec, "commit"));
        }

        addBtn("Reject", "btn-danger", adminAllowed, "需 Admin 权限", () => this.runDecide(rec, "reject"));
        card.appendChild(bar);
      }

      this.cardsHost.appendChild(card);
    }
  }
}
