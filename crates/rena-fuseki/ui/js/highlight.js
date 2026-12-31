/* rena 控制台 highlight.js——SPARQL/Turtle 语法高亮编辑器（批 BN）
 * 手法：透明 textarea（输入/光标）+ 底层 pre（token 化渲染）overlay 同步；
 * token 一律 createElement+textContent 注入（XSS 军规零例外——高亮渲染
 * 不经任何 HTML 字符串拼接）。
 * 大文本护栏：>400KB 直贴场景跳过高亮（纯文本渲染），不卡主线程。 */
"use strict";

import { el, clearChildren, debounce } from "./dom.js";

const KEYWORDS =
  "PREFIX|BASE|SELECT|ASK|CONSTRUCT|DESCRIBE|WHERE|FROM|NAMED|ORDER|BY|LIMIT|OFFSET|" +
  "DISTINCT|REDUCED|OPTIONAL|UNION|FILTER|BIND|VALUES|MINUS|GRAPH|SERVICE|GROUP|HAVING|" +
  "AS|INSERT|DELETE|DATA|INTO|WITH|USING|DEFAULT|ALL|CREATE|DROP|CLEAR|LOAD|SILENT|" +
  "EXISTS|NOT|IN|TRUE|FALSE";

const RE = new RegExp(
  [
    "(#[^\\n]*)", // 1 注释
    "(\"\"\"[\\s\\S]*?\"\"\"|'''[\\s\\S]*?'''|\"(?:[^\"\\\\\\n]|\\\\.)*\"|'(?:[^'\\\\\\n]|\\\\.)*')", // 2 字面量
    "(<[^<>\\s\"'{}|^`\\\\]*>)", // 3 IRIREF
    "([?$][A-Za-z_][\\w-]*)", // 4 变量
    "\\b(" + KEYWORDS + ")\\b", // 5 关键字
    "(\\ba\\b)", // 6 rdf:type 简写
    "([A-Za-z_][\\w-]*:[A-Za-z0-9_][\\w.-]*)", // 7 前缀名
    "(\\b\\d+(?:\\.\\d+)?\\b)", // 8 数
  ].join("|"),
  "gi"
);

const CLS = ["tok-comment", "tok-str", "tok-iri", "tok-var", "tok-kw", "tok-kw", "tok-pname", "tok-num"];

const HIGHLIGHT_LIMIT = 400 * 1024;

function renderTokens(pre, text) {
  clearChildren(pre);
  if (text.length > HIGHLIGHT_LIMIT) {
    pre.appendChild(document.createTextNode(text + "\n"));
    return;
  }
  RE.lastIndex = 0;
  let pos = 0;
  let m;
  while ((m = RE.exec(text)) !== null) {
    if (m.index > pos) pre.appendChild(document.createTextNode(text.slice(pos, m.index)));
    let cls = "tok-punct";
    for (let g = 1; g <= 8; g++) {
      if (m[g] !== undefined) {
        cls = CLS[g - 1];
        break;
      }
    }
    pre.appendChild(el("span", cls, m[0]));
    pos = m.index + m[0].length;
  }
  if (pos < text.length) pre.appendChild(document.createTextNode(text.slice(pos)));
  pre.appendChild(document.createTextNode("\n")); // 尾行高度对齐补偿
}

function renderGutter(gutter, text) {
  const lines = text.split("\n").length;
  const frag = document.createDocumentFragment();
  for (let i = 1; i <= lines; i++) frag.appendChild(el("div", "", String(i)));
  clearChildren(gutter);
  gutter.appendChild(frag);
}

/* frame 容器（.editor-frame）→ 编辑器实例 {value, focus, el:{ta}} */
export function createEditor(frame, opts) {
  const gutter = el("div", "editor-gutter");
  gutter.setAttribute("aria-hidden", "true");
  const body = el("div", "editor-body");
  const pre = el("pre", "editor-highlight");
  pre.setAttribute("aria-hidden", "true");
  const ta = el("textarea", "editor-input");
  ta.spellcheck = false;
  ta.setAttribute("aria-label", (opts && opts.label) || "文本编辑器");
  if (opts && opts.placeholder) ta.placeholder = opts.placeholder;
  body.appendChild(pre);
  body.appendChild(ta);
  frame.appendChild(gutter);
  frame.appendChild(body);

  const syncScroll = () => {
    pre.scrollTop = ta.scrollTop;
    pre.scrollLeft = ta.scrollLeft;
    gutter.scrollTop = ta.scrollTop;
  };
  const repaint = debounce(() => {
    renderTokens(pre, ta.value);
    renderGutter(gutter, ta.value);
    syncScroll();
  }, 120);

  ta.addEventListener("input", repaint);
  ta.addEventListener("scroll", syncScroll);
  /* Tab 键插入两空格（编辑器体感） */
  ta.addEventListener("keydown", (e) => {
    if (e.key === "Tab") {
      e.preventDefault();
      const s = ta.selectionStart;
      const t = ta.selectionEnd;
      ta.setRangeText("  ", s, t, "end");
      repaint();
    }
  });

  const api = {
    get value() {
      return ta.value;
    },
    set value(v) {
      ta.value = v;
      renderTokens(pre, ta.value);
      renderGutter(gutter, ta.value);
      syncScroll();
    },
    focus() {
      ta.focus();
    },
    onKeydown(fn) {
      ta.addEventListener("keydown", fn);
    },
  };
  api.value = (opts && opts.value) || "";
  return api;
}
