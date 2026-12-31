/* rena 活态本体工作台同源 API 客户端（WP-P2-3c）
 * 直连 /v1/api/causal/v1/datasets/{dataset}/branches* 与 GET /v1/openapi.json，
 * 全程沿用 request-context.js 的 dataset + epoch 防串台与读写隔离契约。 */
"use strict";

import { scopedText, captureContext } from "./request-context.js";

export function nowUtcIso() {
  return new Date().toISOString().replace(/\.\d{3}Z$/, "Z");
}

export function branchBase(dataset) {
  if (!dataset) throw new Error("请先选择有权限的数据集");
  return "/v1/api/causal/v1/datasets/" + encodeURIComponent(dataset) + "/branches";
}

function parseApiFailure(status, parsed, rawBody) {
  if (parsed && parsed.error && typeof parsed.error === "object") {
    return {
      code: parsed.error.code || "HTTP_" + status,
      message: parsed.error.message || "请求失败（HTTP " + status + "）",
      details: parsed.error.details || null,
    };
  }
  if (parsed && parsed.verified === false && parsed.proposal) {
    const first = parsed.proposal.diagnostics && parsed.proposal.diagnostics[0];
    return {
      code: (first && first.code) || "PROPOSAL_VERIFICATION_FAILED",
      message: (first && first.human_message) || "提案未通过一致性校验（HTTP " + status + "）",
      details: parsed.proposal,
    };
  }
  return {
    code: "HTTP_" + status,
    message: rawBody ? rawBody.slice(0, 400) : "请求失败（HTTP " + status + "）",
    details: parsed,
  };
}

export async function apiJson(url, options = {}, policy = {}) {
  const scope = policy.scope || captureContext();
  const method = (options.method || "GET").toUpperCase();
  const mutation = policy.mutation !== undefined ? !!policy.mutation : !["GET", "HEAD"].includes(method);
  const headers = { Accept: "application/json", ...(options.headers || {}) };
  let body = options.body;
  if (body !== undefined && typeof body !== "string") {
    headers["Content-Type"] = "application/json";
    body = JSON.stringify(body);
  }
  const reply = await scopedText(
    url,
    { ...options, method, headers, body },
    { scope, mutation, timeoutMs: policy.timeoutMs || 20000 }
  );
  let parsed = null;
  if (reply.body && reply.body.trim()) {
    try {
      parsed = JSON.parse(reply.body);
    } catch (_e) {
      parsed = null;
    }
  }
  const ok = reply.status >= 200 && reply.status < 300;
  const err = ok ? null : parseApiFailure(reply.status, parsed, reply.body);
  return {
    ok,
    status: reply.status,
    data: parsed,
    raw: reply.body,
    scope: reply.scope,
    outcomeUnknown: reply.outcomeUnknown,
    errorCode: err ? err.code : null,
    errorMessage: err ? err.message : null,
    errorDetails: err ? err.details : null,
  };
}

export function listBranches(dataset, scope) {
  return apiJson(branchBase(dataset), { method: "GET" }, { scope, mutation: false });
}

export function initBranch(dataset, payload, scope) {
  return apiJson(branchBase(dataset), { method: "POST", body: payload }, { scope, mutation: true });
}

export function getBranch(dataset, branch, scope) {
  return apiJson(
    branchBase(dataset) + "/" + encodeURIComponent(branch),
    { method: "GET" },
    { scope, mutation: false }
  );
}

export function forkBranch(dataset, branch, targetBranch, scope) {
  return apiJson(
    branchBase(dataset) + "/" + encodeURIComponent(branch) + "/fork",
    { method: "POST", body: { target_branch: targetBranch } },
    { scope, mutation: true }
  );
}

export function mergeBranch(dataset, targetBranch, payload, scope) {
  return apiJson(
    branchBase(dataset) + "/" + encodeURIComponent(targetBranch) + "/merge",
    { method: "POST", body: payload },
    { scope, mutation: true }
  );
}

export function revertBranch(dataset, branch, payload, scope) {
  return apiJson(
    branchBase(dataset) + "/" + encodeURIComponent(branch) + "/revert",
    { method: "POST", body: payload },
    { scope, mutation: true }
  );
}

export function projectView(dataset, branch, payload, scope) {
  return apiJson(
    branchBase(dataset) + "/" + encodeURIComponent(branch) + "/view",
    { method: "POST", body: payload },
    { scope, mutation: false }
  );
}

export function queryContext(dataset, branch, payload, scope) {
  return apiJson(
    branchBase(dataset) + "/" + encodeURIComponent(branch) + "/context",
    { method: "POST", body: payload },
    { scope, mutation: false }
  );
}

export function rehearseBranch(dataset, branch, payload, scope) {
  return apiJson(
    branchBase(dataset) + "/" + encodeURIComponent(branch) + "/rehearse",
    { method: "POST", body: payload },
    { scope, mutation: false }
  );
}

export function stepBranch(dataset, branch, payload, scope) {
  return apiJson(
    branchBase(dataset) + "/" + encodeURIComponent(branch) + "/step",
    { method: "POST", body: payload },
    { scope, mutation: true }
  );
}

export function planBranch(dataset, branch, payload, scope) {
  return apiJson(
    branchBase(dataset) + "/" + encodeURIComponent(branch) + "/plan",
    { method: "POST", body: payload },
    { scope, mutation: false }
  );
}

export function auditBranch(dataset, branch, payload, scope) {
  return apiJson(
    branchBase(dataset) + "/" + encodeURIComponent(branch) + "/audit",
    { method: "POST", body: payload },
    { scope, mutation: false }
  );
}

export function listProposals(dataset, branch, params = {}, scope) {
  const qs = new URLSearchParams();
  if (params.status) qs.set("status", params.status);
  if (params.proposal_id) qs.set("proposal_id", params.proposal_id);
  if (params.anchored_at) qs.set("anchored_at", params.anchored_at);
  const tail = qs.toString();
  const url =
    branchBase(dataset) +
    "/" +
    encodeURIComponent(branch) +
    "/proposals" +
    (tail ? "?" + tail : "");
  return apiJson(url, { method: "GET" }, { scope, mutation: false });
}

export function submitOrWorkProposal(dataset, branch, payload, scope) {
  return apiJson(
    branchBase(dataset) + "/" + encodeURIComponent(branch) + "/proposals",
    { method: "POST", body: payload },
    { scope, mutation: true }
  );
}

export function decideProposal(dataset, branch, proposalId, payload, scope) {
  return apiJson(
    branchBase(dataset) +
      "/" +
      encodeURIComponent(branch) +
      "/proposals/" +
      encodeURIComponent(proposalId) +
      "/decide",
    { method: "POST", body: payload },
    { scope, mutation: true }
  );
}

export function fetchOpenApi(scope) {
  return apiJson("/v1/openapi.json", { method: "GET" }, { scope, mutation: false });
}
