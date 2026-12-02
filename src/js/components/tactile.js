// Studio Tactile Micro-Interactions & Sliding Pills for iD Interface
// - rAF-throttled cursor-tracking hover spotlight (--mx / --my) for 1kHz-8kHz mice
// - Universal theme-aware click confirmation flash (.is-clicked) across all 9 Studio themes
// - Contrast-safe --slider-pct progress bar + live paired readout highlighting on <input type="range">
// - GPU-composited sliding active pill (.ui-seg-pill) on .top-nav-tabs, .bus-tabs, .seg-group, .dsp-ch-tabs
// - Strictly keeps macOS Liquid Glass (data-theme="liquidglass") 100% pure Apple HIG

const SPOTLIGHT_SEL = [
  ".action-btn",
  ".mini-pill-btn",
  ".mon-btn",
  ".ms-btn",
  ".link-pill",
  ".tone-btn",
  ".orbit-btn",
  ".icon-btn",
  ".compact-chrome-btn",
  ".telemetry-btn",
  "button.brand-model.is-switcher",
  ".dock-wave-btn",
  ".nav-item",
  ".bus-tab",
  ".seg-btn",
  ".scene-slot-btn",
  ".scene-save-btn",
  ".lb-src-btn",
  ".rt-profile-card",
  ".rt-profile-save-btn",
  ".preamp-eq-band-tile",
  ".eq-band-pill",
  ".theme-opt-tile",
  ".custom-select-opt",
  ".tray-menu-item",
  ".hw-btn",
  ".mixer-pair:not(.is-stereo) .clickable-head",
  ".mixer-pair.is-stereo .pair-head-row:has([data-inspect-ch])",
  ".am-peak-pill",
].join(", ");

const CLICK_FLASH_SEL = `${SPOTLIGHT_SEL}, .switch-toggle, .rm-dot, .dock-select`;
const PILL_GROUP_SEL = ".top-nav-tabs, .bus-tabs, .seg-group, .dsp-ch-tabs";
const PILL_ITEM_SEL = ":scope > .nav-item.active, :scope > .bus-tab.active, :scope > .seg-btn.active";

let microReady = false;
let pillsReady = false;
let fillRaf = 0;

function isLiquidGlass() {
  return document.documentElement.dataset.theme === "liquidglass";
}

export function syncSliderFill(el) {
  if (!el || el.type !== "range") return;
  const min = el.min !== "" ? Number(el.min) : 0;
  const max = el.max !== "" ? Number(el.max) : 100;
  const val = Number(el.value);
  const span = max - min;
  const frac = span > 0 ? Math.max(0, Math.min(1, (val - min) / span)) : 0;
  el.style.setProperty("--slider-frac", frac.toFixed(5));
  el.style.setProperty("--slider-has-fill", frac > 0 ? "1" : "0");
  el.style.setProperty("--slider-pct", `${(frac * 100).toFixed(2)}%`);
}

export function syncAllSliderFills(root = document) {
  root?.querySelectorAll?.('input[type="range"]').forEach(syncSliderFill);
}

export function scheduleSliderFillSync() {
  if (fillRaf) return;
  fillRaf = requestAnimationFrame(() => {
    fillRaf = 0;
    syncAllSliderFills(document);
  });
}

function triggerClickPulse(el, clientX, clientY) {
  if (!el || el.disabled || el.classList.contains("no-flash")) return;
  // Don't interrupt explicit hardware-memory confirm/error animations
  if (el.classList.contains("hw-mem-btn") && el.classList.contains("is-pulsing")) return;

  if (clientX || clientY) {
    const rect = el.getBoundingClientRect();
    el.style.setProperty("--mx", `${(clientX - rect.left).toFixed(1)}px`);
    el.style.setProperty("--my", `${(clientY - rect.top).toFixed(1)}px`);
  } else {
    el.style.setProperty("--mx", "50%");
    el.style.setProperty("--my", "50%");
  }

  clearTimeout(el._studioClickTimer);
  el.classList.remove("is-clicked");
  void el.offsetWidth;
  el.classList.add("is-clicked");
  el._studioClickTimer = setTimeout(() => {
    el.classList.remove("is-clicked");
  }, 360);
}

function findPairedReadout(slider) {
  if (!slider) return null;
  const next = slider.nextElementSibling;
  if (
    next &&
    next.matches?.(".bus-vol-val, .hpf-freq-val, .comp-val, .insp-send-val, .ui-readout")
  ) {
    return next;
  }
  const parent = slider.parentElement;
  if (parent) {
    const candidates = parent.querySelectorAll?.(
      ":scope > .bus-vol-val, :scope > .hpf-freq-val, :scope > .comp-val, :scope > .insp-send-val, :scope > .ui-readout"
    );
    if (candidates?.length === 1) return candidates[0];
  }
  return null;
}

function pulseReadoutLive(slider, holdMs = 260) {
  if (isLiquidGlass()) return;
  const readout = findPairedReadout(slider);
  if (!readout) return;
  clearTimeout(readout._studioLiveTimer);
  readout.classList.add("is-live");
  if (holdMs > 0) {
    readout._studioLiveTimer = setTimeout(() => {
      if (!slider.classList.contains("is-dragging")) {
        readout.classList.remove("is-live");
      }
    }, holdMs);
  }
}

export function syncSlidingPill(group, instant = false) {
  if (!group || !group.isConnected) return;
  let pill = group.querySelector(":scope > .ui-seg-pill");
  if (!pill) {
    pill = document.createElement("span");
    pill.className = "ui-seg-pill";
    pill.setAttribute("aria-hidden", "true");
    group.insertBefore(pill, group.firstChild);
    group.dataset.hasPill = "true";
    instant = true;
  }
  const active = group.querySelector(PILL_ITEM_SEL);
  if (!active || active.offsetWidth <= 0) {
    pill.style.opacity = "0";
    return;
  }
  if (instant) {
    pill.style.transition = "none";
  }
  pill.style.width = `${active.offsetWidth}px`;
  pill.style.height = `${active.offsetHeight}px`;
  pill.style.transform = `translate3d(${active.offsetLeft}px, ${active.offsetTop}px, 0)`;
  pill.style.opacity = "1";
  if (instant) {
    void pill.offsetWidth;
    pill.style.transition = "";
  }
}

export function syncAllSlidingPills(instant = true) {
  document.querySelectorAll(PILL_GROUP_SEL).forEach((g) => syncSlidingPill(g, instant));
}

export function initSlidingPills() {
  if (pillsReady) return;
  pillsReady = true;

  const observed = new WeakSet();
  const resizeObs =
    typeof ResizeObserver !== "undefined"
      ? new ResizeObserver((entries) => {
          for (const entry of entries) {
            syncSlidingPill(entry.target, true);
          }
        })
      : null;

  const wireGroup = (group) => {
    if (!group || observed.has(group)) return;
    observed.add(group);
    syncSlidingPill(group, true);
    resizeObs?.observe(group);
  };

  document.querySelectorAll(PILL_GROUP_SEL).forEach(wireGroup);

  if (typeof MutationObserver !== "undefined" && document.body) {
    const mutObs = new MutationObserver((muts) => {
      for (const m of muts) {
        if (m.type === "attributes" && m.attributeName === "class") {
          const parent = m.target?.parentElement;
          if (parent?.matches?.(PILL_GROUP_SEL)) {
            syncSlidingPill(parent, false);
          }
        } else if (m.type === "childList") {
          for (const node of m.addedNodes) {
            if (node.nodeType !== 1) continue;
            if (node.matches?.(PILL_GROUP_SEL)) wireGroup(node);
            else node.querySelectorAll?.(PILL_GROUP_SEL).forEach(wireGroup);
          }
          if (m.target?.matches?.(PILL_GROUP_SEL)) {
            syncSlidingPill(m.target, true);
          }
        }
      }
    });
    mutObs.observe(document.body, {
      childList: true,
      subtree: true,
      attributes: true,
      attributeFilter: ["class"],
    });
  }

  window.addEventListener("resize", () => syncAllSlidingPills(true));
}

export function initStudioTactile() {
  initSlidingPills();
  syncAllSliderFills(document);

  if (microReady) return;
  microReady = true;

  // Keep --slider-pct in sync for newly mounted views & user input
  document.addEventListener("input", (e) => {
    const el = e.target;
    if (el?.type === "range") {
      syncSliderFill(el);
      pulseReadoutLive(el, el.classList.contains("is-dragging") ? 0 : 280);
    }
  }, true);

  document.addEventListener("change", (e) => {
    if (e.target?.type === "range") syncSliderFill(e.target);
  }, true);

  if (typeof MutationObserver !== "undefined" && document.body) {
    const rangeObs = new MutationObserver((muts) => {
      let hasNewRange = false;
      for (const m of muts) {
        for (const node of m.addedNodes) {
          if (node.nodeType !== 1) continue;
          if (node.matches?.('input[type="range"]')) {
            syncSliderFill(node);
          } else if (node.querySelector?.('input[type="range"]')) {
            hasNewRange = true;
          }
        }
      }
      if (hasNewRange) scheduleSliderFillSync();
    });
    rangeObs.observe(document.body, { childList: true, subtree: true });
  }

  // rAF-throttled pointer spotlight (prevents wasted work on 1kHz-8kHz gaming mice)
  let pendingTarget = null;
  let pendingX = 0;
  let pendingY = 0;
  let moveRaf = 0;

  document.addEventListener(
    "pointermove",
    (e) => {
      if (isLiquidGlass()) return;
      const el = e.target?.closest?.(SPOTLIGHT_SEL);
      if (!el || el.disabled) return;
      pendingTarget = el;
      pendingX = e.clientX;
      pendingY = e.clientY;
      if (!moveRaf) {
        moveRaf = requestAnimationFrame(() => {
          moveRaf = 0;
          const target = pendingTarget;
          pendingTarget = null;
          if (!target || !target.isConnected || target.disabled) return;
          const rect = target.getBoundingClientRect();
          target.style.setProperty("--mx", `${(pendingX - rect.left).toFixed(1)}px`);
          target.style.setProperty("--my", `${(pendingY - rect.top).toFixed(1)}px`);
        });
      }
    },
    { passive: true }
  );

  // Universal theme-aware click confirmation flash on Studio/Windows themes
  document.addEventListener(
    "click",
    (e) => {
      if (isLiquidGlass()) return;
      const el = e.target?.closest?.(CLICK_FLASH_SEL);
      if (!el || el.disabled || el.classList.contains("no-flash")) return;
      triggerClickPulse(el, e.clientX, e.clientY);
    },
    true
  );

  // Live slider drag state + paired readout highlight
  let activeSlider = null;
  const endSliderDrag = () => {
    if (!activeSlider) return;
    const s = activeSlider;
    activeSlider = null;
    s.classList.remove("is-dragging");
    const r = findPairedReadout(s);
    if (r) r.classList.remove("is-live");
  };

  document.addEventListener(
    "pointerdown",
    (e) => {
      if (isLiquidGlass()) return;
      const slider = e.target?.closest?.('input[type="range"]');
      if (!slider || slider.disabled) return;
      activeSlider = slider;
      slider.classList.add("is-dragging");
      pulseReadoutLive(slider, 0);
    },
    true
  );

  window.addEventListener("pointerup", endSliderDrag, true);
  window.addEventListener("pointercancel", endSliderDrag, true);
}
