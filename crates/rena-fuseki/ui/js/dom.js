// XSS-自审-豁免-起
/* rena 控制台 dom.js——DOM 辅助 + toast + 模态（批 BN）
 *
 * 【XSS 自审登记——实现硬性要求】
 * 军规：一切服务器/用户数据注入 DOM 只经 textContent / createElement /
 * createTextNode（el() 辅助统一收口）；禁 innerHTML/outerHTML/
 * insertAdjacentHTML/document.write 拼接任何数据（静态骨架在 index.html，
 * 全部 js 模块零 HTML 字符串拼接）。
 * 本模块审计点：
 *   ① toast(title/msg)、modal(title/body 字段值)、palette(label)——
 *      一律 el() textContent 注入；
 *   ② confirm/form modal 的字段 label/placeholder——静态属性/textContent；
 *   ③ downloadText 的 Blob URL——纯二进制通道，不经 DOM HTML；
 *   ④ copyText 的 clipboard——不经 DOM。
 * 结论：本模块无 HTML 注入面。 */
// XSS-自审-豁免-止
"use strict";

/* ---------------- 基础辅助 ---------------- */

export function $(id) {
  return document.getElementById(id);
}

/* 建元素：tag + class + 文本（一律 textContent，全仓唯一建节点辅助） */
export function el(tag, cls, text) {
  const n = document.createElement(tag);
  if (cls) n.className = cls;
  if (text !== undefined && text !== null) n.textContent = String(text);
  return n;
}

/* 图标字（Phosphor vendored；cls = "graph" → .ic.ic-graph） */
export function icon(name, cls) {
  const n = el("span", "ic ic-" + name + (cls ? " " + cls : ""));
  n.setAttribute("aria-hidden", "true");
  return n;
}

export function clearChildren(node) {
  while (node.firstChild) node.removeChild(node.firstChild);
}

export function fmtNum(n) {
  if (n === null || n === undefined || isNaN(n)) return "—";
  return Number(n).toLocaleString("en-US");
}

export function fmtMs(ms) {
  if (ms === null || ms === undefined) return "—";
  if (ms < 1000) return ms + " ms";
  return (ms / 1000).toFixed(2) + " s";
}

export function timeNow() {
  return new Date().toLocaleTimeString();
}

export function debounce(fn, ms) {
  let t = null;
  return (...args) => {
    clearTimeout(t);
    t = setTimeout(() => fn(...args), ms);
  };
}

/* 文件下载（Blob 通道；csv/tsv/srx 等协商出口落盘） */
export function downloadText(filename, text, mime) {
  const blob = new Blob([text], { type: mime || "text/plain;charset=utf-8" });
  const url = URL.createObjectURL(blob);
  const a = el("a");
  a.href = url;
  a.download = filename;
  document.body.appendChild(a);
  a.click();
  a.remove();
  setTimeout(() => URL.revokeObjectURL(url), 4000);
}

export async function copyText(text) {
  try {
    await navigator.clipboard.writeText(text);
    return true;
  } catch (_e) {
    /* 降级：临时 textarea 选中复制（非安全上下文老路径） */
    const ta = el("textarea");
    ta.value = text;
    ta.style.position = "fixed";
    ta.style.opacity = "0";
    document.body.appendChild(ta);
    ta.select();
    let ok = false;
    try {
      ok = document.execCommand("copy");
    } catch (_e2) {
      ok = false;
    }
    ta.remove();
    return ok;
  }
}

/* ---------------- 状态条 / 错误条 ---------------- */

export function setStatus(id, text) {
  const n = $(id);
  if (n) n.textContent = text;
}

export function showError(id, text) {
  const n = $(id);
  if (!n) return;
  clearChildren(n);
  n.appendChild(el("span", "", text));
  n.hidden = false;
  const trace = /traceId=([0-9a-f-]+)/.exec(text);
  const bar = $("statusbar-trace");
  if (trace && bar) bar.textContent = "traceId: " + trace[1];
}

export function hideError(id) {
  const n = $(id);
  if (n) n.hidden = true;
}

export function errText(e) {
  return String(e && e.message ? e.message : e);
}

/* ---------------- toast 通知栈 ---------------- */

const TOAST_ICON = { ok: "check", err: "warning", warn: "warning", info: "info" };
const TOAST_MS = { ok: 3200, info: 3600, warn: 5000, err: 7000 };

export function toast(kind, title, msg) {
  const stack = $("toast-stack");
  const node = el("div", "toast toast-" + kind);
  node.appendChild(icon(TOAST_ICON[kind] || "info"));
  const body = el("div", "toast-body");
  body.appendChild(el("div", "toast-title", title));
  if (msg) body.appendChild(el("div", "toast-msg", msg));
  node.appendChild(body);
  stack.appendChild(node);
  if (window.RenaMotion) window.RenaMotion.toastIn(node);
  const ttl = TOAST_MS[kind] || 3600;
  setTimeout(() => {
    if (window.RenaMotion) window.RenaMotion.toastOut(node, () => node.remove());
    else node.remove();
  }, ttl);
}

/* ---------------- 模态（confirm / form） ---------------- */

let activeModalClose = null;
let modalSequence = 0;
function openModal(build) {
  if (activeModalClose) activeModalClose(null);
  const previousFocus = document.activeElement;
  const root = $("modal-root");
  clearChildren(root);
  const box = el("div", "modal");
  box.setAttribute("role", "dialog");
  box.setAttribute("aria-modal", "true");
  box.tabIndex = -1;
  root.appendChild(box);
  root.hidden = false;
  const inert = [];
  for (let current=root; current && current!==document.body; current=current.parentElement) {
    for (const sibling of current.parentElement?.children || []) {
      if (sibling!==current && sibling instanceof HTMLElement) {
        inert.push([sibling,sibling.inert]); sibling.inert=true;
      }
    }
  }
  if (window.RenaMotion) window.RenaMotion.modalIn(box);
  let closed = false;
  const close = (val) => {
    if (closed) return;
    closed=true;
    root.hidden = true;
    clearChildren(root);
    root.onclick = null;
    document.removeEventListener("keydown", onKey, true);
    for (const [node,value] of inert) node.inert=value;
    if (activeModalClose===close) activeModalClose=null;
    if (previousFocus instanceof HTMLElement && previousFocus.isConnected) previousFocus.focus();
    settle(val);
  };
  const onKey = (e) => {
    if (e.key === "Escape") {
      e.preventDefault();
      e.stopPropagation();
      close(null);
    }
    if (e.key === "Tab") {
      const choices=[...box.querySelectorAll('button,input,select,textarea,a[href],[tabindex]')]
        .filter(node=>!node.matches(':disabled,[tabindex="-1"]') && node.getClientRects().length);
      const first=choices[0], last=choices.at(-1);
      if (!first) { e.preventDefault(); box.focus(); }
      else if (e.shiftKey && (document.activeElement===first || !box.contains(document.activeElement))) { e.preventDefault();last.focus(); }
      else if (!e.shiftKey && (document.activeElement===last || !box.contains(document.activeElement))) { e.preventDefault();first.focus(); }
    }
  };
  document.addEventListener("keydown", onKey, true);
  root.onclick = (e) => {
    if (e.target === root) close(null);
  };
  let settle;
  const done = new Promise((resolve) => {
    settle = resolve;
  });
  activeModalClose=close;
  build(box, close);
  const title=box.querySelector(".modal-title");
  if (title) {
    title.id="rena-modal-title-"+(++modalSequence);
    box.setAttribute("aria-labelledby",title.id);
  } else box.setAttribute("aria-label","对话框");
  if (!box.contains(document.activeElement)) box.focus();
  return done;
}

/* 确认模态：{title, body, okLabel, danger} → Promise<bool> */
export function confirmModal(opts) {
  return openModal((box, close) => {
    const head = el("div", "modal-title");
    head.appendChild(icon(opts.danger ? "warning" : "info"));
    head.appendChild(el("span", "", opts.title));
    box.appendChild(head);
    const body = el("div", "modal-body");
    if (typeof opts.body === "string") body.appendChild(el("div", "", opts.body));
    else if (opts.body) body.appendChild(opts.body);
    box.appendChild(body);
    const actions = el("div", "modal-actions");
    const cancel = el("button", "btn btn-ghost", "取消");
    cancel.type = "button";
    cancel.addEventListener("click", () => close(false));
    const okBtn = el("button", "btn " + (opts.danger ? "btn-danger" : "btn-primary"), opts.okLabel || "确认");
    okBtn.type = "button";
    okBtn.addEventListener("click", () => close(true));
    actions.appendChild(cancel);
    actions.appendChild(okBtn);
    box.appendChild(actions);
    cancel.focus();
  }).then((v) => v === true);
}

/* 表单模态：fields = [{key,label,type("text"|"select"|"checkbox"),placeholder,value,options,validate(msg|null)}]
 * → Promise<values|null>（提交前跑 validate，错误行内呈现） */
export function formModal(opts) {
  return openModal((box, close) => {
    box.appendChild(el("div", "modal-title", opts.title));
    const body = el("div", "modal-body");
    const inputs = new Map();
    for (const f of opts.fields) {
      const wrap = el("div", "form-field");
      const label=el("label", "form-label", f.label);
      wrap.appendChild(label);
      let input;
      if (f.type === "select") {
        input = el("select", "select");
        for (const o of f.options) {
          const opt = el("option", "", o.label);
          opt.value = o.value;
          input.appendChild(opt);
        }
        if (f.value !== undefined) input.value = f.value;
      } else if (f.type === "checkbox") {
        input = el("input");
        input.type = "checkbox";
        input.checked = !!f.value;
        input.style.accentColor = "var(--accent)";
        input.style.width = "16px";
        input.style.height = "16px";
      } else {
        input = el("input", "text-input mono");
        input.type = "text";
        input.spellcheck = false;
        if (f.placeholder) input.placeholder = f.placeholder;
        if (f.value !== undefined) input.value = f.value;
      }
      const errEl = el("div", "form-error");
      input.id="rena-modal-field-"+(++modalSequence);
      label.htmlFor=input.id;
      errEl.id=input.id+"-error";
      input.setAttribute("aria-describedby",errEl.id);
      wrap.appendChild(input);
      wrap.appendChild(errEl);
      body.appendChild(wrap);
      inputs.set(f.key, { input, errEl, field: f });
    }
    box.appendChild(body);
    const actions = el("div", "modal-actions");
    const cancel = el("button", "btn btn-ghost", "取消");
    cancel.type = "button";
    cancel.addEventListener("click", () => close(null));
    const okBtn = el("button", "btn btn-primary", opts.okLabel || "确认");
    okBtn.type = "button";
    okBtn.addEventListener("click", () => {
      const values = {};
      let valid = true;
      for (const [key, rec] of inputs) {
        rec.errEl.textContent = "";
        rec.input.removeAttribute("aria-invalid");
        const v = rec.field.type === "checkbox" ? rec.input.checked : rec.input.value.trim();
        if (rec.field.validate) {
          const msg = rec.field.validate(v);
          if (msg) {
            rec.errEl.textContent = msg;
            rec.input.setAttribute("aria-invalid","true");
            valid = false;
          }
        }
        values[key] = v;
      }
      if (!valid) {
        const invalid=[...inputs.values()].find(rec=>rec.input.getAttribute("aria-invalid")==="true");
        invalid?.input.focus();
      }
      if (valid) close(values);
    });
    actions.appendChild(cancel);
    actions.appendChild(okBtn);
    box.appendChild(actions);
    const first = inputs.values().next().value;
    if (first) first.input.focus();
    /* Enter 提交（text 输入框上） */
    box.addEventListener("keydown", (e) => {
      if (e.key === "Enter" && e.target.tagName === "INPUT" && e.target.type === "text") {
        e.preventDefault();
        okBtn.click();
      }
    });
  });
}
