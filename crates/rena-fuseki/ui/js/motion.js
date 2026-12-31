/* rena 控制台 motion.js——GSAP 动效层（批 BN）
 * 纪律（taste 技能）：动效只服务状态迁移/层级引导/反馈确认；
 * 循环装饰零件；一切动画对 prefers-reduced-motion 短路为瞬时终态。
 * GSAP 未加载（极端降级）时全部助手回落为无动画直写终态。 */
"use strict";

const reduced = () =>
  window.matchMedia && window.matchMedia("(prefers-reduced-motion: reduce)").matches;

const hasGsap = () => typeof window.gsap !== "undefined";

function instant(el, props) {
  for (const k of Object.keys(props)) {
    if (k === "opacity") el.style.opacity = String(props[k]);
  }
}

/* 面板切换入场：内容区 fade+rise 编排（卡片 stagger） */
export function panelIn(section) {
  if (!hasGsap() || reduced()) return;
  const cards = section.querySelectorAll(".card, .kpi-card");
  window.gsap.fromTo(
    cards,
    { opacity: 0, y: 14 },
    { opacity: 1, y: 0, duration: 0.36, ease: "power3.out", stagger: 0.045, clearProps: "opacity,transform" }
  );
}

/* 侧栏 active 指示器滑动到目标按钮 */
export function moveNavIndicator(indicator, btn, nav) {
  if (!btn) return;
  const navRect = nav.getBoundingClientRect();
  const btnRect = btn.getBoundingClientRect();
  const y = btnRect.top - navRect.top + btnRect.height / 2 - 9;
  if (!hasGsap() || reduced()) {
    indicator.style.opacity = "1";
    indicator.style.transform = "translateY(" + y + "px)";
    return;
  }
  window.gsap.to(indicator, { y, opacity: 1, duration: 0.28, ease: "power3.out" });
}

/* KPI 数字 count-up（snap 取整；非数字文本直写） */
export function countUp(el, toText) {
  const target = Number(toText);
  if (!hasGsap() || reduced() || isNaN(target)) {
    el.textContent = toText;
    return;
  }
  const from = { v: 0 };
  const start = Number(el.dataset.rawValue || 0);
  from.v = isNaN(start) ? 0 : start;
  el.dataset.rawValue = String(target);
  window.gsap.to(from, {
    v: target,
    duration: 0.7,
    ease: "power2.out",
    snap: { v: 1 },
    onUpdate: () => {
      el.textContent = Number(from.v).toLocaleString("en-US");
    },
  });
}

export function toastIn(node) {
  if (!hasGsap() || reduced()) return;
  window.gsap.fromTo(
    node,
    { opacity: 0, x: 24 },
    { opacity: 1, x: 0, duration: 0.26, ease: "power3.out" }
  );
}

export function toastOut(node, done) {
  if (!hasGsap() || reduced()) {
    done();
    return;
  }
  window.gsap.to(node, { opacity: 0, x: 24, duration: 0.2, ease: "power2.in", onComplete: done });
}

export function modalIn(box) {
  if (!hasGsap() || reduced()) return;
  window.gsap.fromTo(
    box,
    { opacity: 0, y: -12, scale: 0.98 },
    { opacity: 1, y: 0, scale: 1, duration: 0.22, ease: "power3.out" }
  );
}

/* 探针格状态翻转微反馈 */
export function pulseCell(cell) {
  if (!hasGsap() || reduced()) return;
  window.gsap.fromTo(cell, { scale: 0.985 }, { scale: 1, duration: 0.2, ease: "power2.out" });
}

/* 通用 appear（列表项/表格容器首渲） */
export function appear(el) {
  if (!hasGsap() || reduced()) return;
  window.gsap.fromTo(el, { opacity: 0 }, { opacity: 1, duration: 0.25, ease: "power2.out" });
}

/* 挂到 window 供 dom.js（非 module 兜底路径）调用 */
window.RenaMotion = { toastIn, toastOut, modalIn };
void instant;
