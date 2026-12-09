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
  ".pan-link-pill",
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
  ".hw-mem-btn",
  ".ab-btn",
  ".dsp-preset-action-btn",
  ".dsp-del-btn",
  ".eq-flat-btn",
  ".insp-rev-pwr",
  ".mute-btn",
  ".solo-btn",
  ".rt-spk-node",
  ".set-btn",
  ".lb-src-btn",
  ".rt-profile-card",
  ".rt-profile-save-btn",
  ".preamp-eq-band-tile",
  ".eq-band-pill",
  ".theme-opt-tile",
  ".custom-select-opt",
  ".tray-menu-item",
  ".ui-tray-item",
  ".ui-btn",
  ".ui-tile",
  ".hw-btn",
  ".mixer-pair:not(.is-stereo) .clickable-head",
  ".mixer-pair.is-stereo .pair-head-row:has([data-inspect-ch])",
  ".am-peak-pill",
].join(", ");

const CLICK_FLASH_SEL = `${SPOTLIGHT_SEL}, .rm-dot, .dock-select`;
const PILL_GROUP_SEL = ".top-nav-tabs, .bus-tabs, .seg-group, .dsp-ch-tabs";
const PILL_ITEM_SEL = [
  ":scope > .nav-item.active",
  ':scope > .nav-item[aria-pressed="true"]',
  ':scope > .nav-item[aria-selected="true"]',
  ":scope > .bus-tab.active",
  ':scope > .bus-tab[aria-pressed="true"]',
  ':scope > .bus-tab[aria-selected="true"]',
  ":scope > .seg-btn.active",
  ':scope > .seg-btn[aria-pressed="true"]',
  ':scope > .seg-btn[aria-selected="true"]',
].join(", ");
const PILL_FLIP_WINDOW_MS = 450;
const lastPillRects = new Map();
const groupSizeCache = new WeakMap();

let microReady = false;
let pillsReady = false;
let fillRaf = 0;
let lastPointerX = null;
let lastPointerY = null;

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

function getPillGroupKey(group) {
  if (!group) return null;
  if (group.id) return `id:${group.id}`;
  if (group.dataset?.pillKey) return `key:${group.dataset.pillKey}`;
  const items = Array.from(group.querySelectorAll(":scope > .nav-item, :scope > .bus-tab, :scope > .seg-btn"));
  if (!items.length) return null;
  const labels = items.map((el) => (el.textContent || "").trim()).join("|");
  const owner = group.closest("[id]")?.id || group.closest(".settings-card-row, .settings-col, .dsp-panel, .topbar")?.className || "root";
  return `auto:${owner}::${labels}`;
}

function measurePillItem(group, active) {
  const gRect = group.getBoundingClientRect();
  const aRect = active.getBoundingClientRect();
  if (aRect.width <= 0 || gRect.width <= 0) return null;
  return {
    left: Number((aRect.left - gRect.left - (group.clientLeft || 0)).toFixed(2)),
    top: Number((aRect.top - gRect.top - (group.clientTop || 0)).toFixed(2)),
    width: Number(aRect.width.toFixed(2)),
    height: Number(aRect.height.toFixed(2)),
  };
}

function recordPillRect(group) {
  if (!group || !group.isConnected) return null;
  const active = group.querySelector(PILL_ITEM_SEL);
  if (!active) return null;
  const geom = measurePillItem(group, active);
  if (!geom) return null;
  const key = getPillGroupKey(group);
  const rect = {
    ...geom,
    ts: performance.now(),
  };
  if (key) {
    lastPillRects.set(key, rect);
    if (lastPillRects.size > 64) {
      const oldestKey = lastPillRects.keys().next().value;
      if (oldestKey !== undefined) lastPillRects.delete(oldestKey);
    }
  }
  return rect;
}

export function syncSlidingPill(group, instant = false) {
  if (!group || !group.isConnected) return;
  let pill = group.querySelector(":scope > .ui-seg-pill");
  let newlyCreated = false;
  if (!pill) {
    pill = document.createElement("span");
    pill.className = "ui-seg-pill";
    pill.setAttribute("aria-hidden", "true");
    group.insertBefore(pill, group.firstChild);
    group.dataset.hasPill = "true";
    newlyCreated = true;
  }
  const active = group.querySelector(PILL_ITEM_SEL);
  const geom = active ? measurePillItem(group, active) : null;
  if (!geom) {
    pill.style.opacity = "0";
    return;
  }

  const { left: nextLeft, top: nextTop, width: nextWidth, height: nextHeight } = geom;
  const key = getPillGroupKey(group);

  const prev = newlyCreated && key ? lastPillRects.get(key) : null;
  const canFlip =
    Boolean(prev) &&
    performance.now() - prev.ts <= PILL_FLIP_WINDOW_MS &&
    (Math.abs(prev.left - nextLeft) > 0.75 ||
      Math.abs(prev.top - nextTop) > 0.75 ||
      Math.abs(prev.width - nextWidth) > 0.75);

  if (canFlip) {
    pill.style.transition = "none";
    pill.style.width = `${prev.width}px`;
    pill.style.height = `${prev.height}px`;
    pill.style.transform = `translate3d(${prev.left}px, ${prev.top}px, 0)`;
    pill.style.opacity = "1";
    void pill.offsetWidth;
    pill.style.transition = "";
    pill.style.width = `${nextWidth}px`;
    pill.style.height = `${nextHeight}px`;
    pill.style.transform = `translate3d(${nextLeft}px, ${nextTop}px, 0)`;
    group._uiFlipUntil = performance.now() + 260;
  } else {
    const snap = instant || newlyCreated || pill.style.opacity === "0";
    if (snap) {
      pill.style.transition = "none";
    }
    pill.style.width = `${nextWidth}px`;
    pill.style.height = `${nextHeight}px`;
    pill.style.transform = `translate3d(${nextLeft}px, ${nextTop}px, 0)`;
    pill.style.opacity = "1";
    if (snap) {
      void pill.offsetWidth;
      pill.style.transition = "";
    }
  }

  if (key) {
    lastPillRects.set(key, {
      left: nextLeft,
      top: nextTop,
      width: nextWidth,
      height: nextHeight,
      ts: performance.now(),
    });
  }
}

export function syncAllSlidingPills(instant = true, root = document) {
  root?.querySelectorAll?.(PILL_GROUP_SEL).forEach((g) => syncSlidingPill(g, instant));
}

export function initSlidingPills() {
  if (pillsReady) return;
  pillsReady = true;

  const observed = new WeakSet();
  const resizeObs =
    typeof ResizeObserver !== "undefined"
      ? new ResizeObserver((entries) => {
          for (const entry of entries) {
            const g = entry.target;
            const prevSize = groupSizeCache.get(g);
            const w = Math.round(entry.contentRect.width);
            const h = Math.round(entry.contentRect.height);
            groupSizeCache.set(g, { w, h });
            if (w <= 0 || h <= 0) continue;
            const wasHidden = !prevSize || prevSize.w <= 0 || prevSize.h <= 0;
            if (!wasHidden && prevSize.w === w && prevSize.h === h) continue;
            if (!wasHidden && g._uiFlipUntil && performance.now() < g._uiFlipUntil) continue;
            syncSlidingPill(g, true);
          }
        })
      : null;

  const wireGroup = (group) => {
    if (!group || observed.has(group)) return;
    observed.add(group);
    syncSlidingPill(group, false);
    resizeObs?.observe(group);
  };

  document.querySelectorAll(PILL_GROUP_SEL).forEach((g) => {
    observed.add(g);
    syncSlidingPill(g, true);
    resizeObs?.observe(g);
  });

  const snapshotBeforeInteract = () => {
    document.querySelectorAll(PILL_GROUP_SEL).forEach(recordPillRect);
  };
  document.addEventListener("pointerdown", snapshotBeforeInteract, true);
  document.addEventListener("click", snapshotBeforeInteract, true);

  if (typeof MutationObserver !== "undefined" && document.body) {
    const mutObs = new MutationObserver((muts) => {
      for (const m of muts) {
        if (
          m.type === "attributes" &&
          (m.attributeName === "class" ||
            m.attributeName === "aria-pressed" ||
            m.attributeName === "aria-selected")
        ) {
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
            syncSlidingPill(m.target, false);
          }
        }
      }
    });
    mutObs.observe(document.body, {
      childList: true,
      subtree: true,
      attributes: true,
      attributeFilter: ["class", "aria-pressed", "aria-selected"],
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
      lastPointerX = e.clientX;
      lastPointerY = e.clientY;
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
      if (e.clientX || e.clientY) {
        lastPointerX = e.clientX;
        lastPointerY = e.clientY;
      }
      if (isLiquidGlass()) return;
      const el = e.target?.closest?.(CLICK_FLASH_SEL);
      if (!el || el.disabled || el.classList.contains("no-flash")) return;
      triggerClickPulse(el, e.clientX, e.clientY);
      requestAnimationFrame(() => {
        if (lastPointerX == null || lastPointerY == null || isLiquidGlass()) return;
        const under = document.elementFromPoint(lastPointerX, lastPointerY)?.closest?.(SPOTLIGHT_SEL);
        if (under && !under.disabled) {
          const rect = under.getBoundingClientRect();
          under.style.setProperty("--mx", `${(lastPointerX - rect.left).toFixed(1)}px`);
          under.style.setProperty("--my", `${(lastPointerY - rect.top).toFixed(1)}px`);
        }
      });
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
      if (isLiquidGlass() || e.button !== 0) return;
      const slider = e.target?.closest?.('input[type="range"]');
      if (!slider || slider.disabled) return;
      endSliderDrag();
      activeSlider = slider;
      slider.classList.add("is-dragging");
      pulseReadoutLive(slider, 0);
    },
    true
  );

  window.addEventListener("pointerup", endSliderDrag, true);
  window.addEventListener("pointercancel", endSliderDrag, true);
  window.addEventListener("blur", endSliderDrag);
}

/**
 * Sustained width-locked confirmation flash for primary actions (Save, Apply, Copy, Reset).
 */
export function flashButton(el, { tone = "ok", label = null, duration = 1100 } = {}) {
  if (!el) return;
  clearTimeout(el._uiSustainedFlashTimer);

  const toneClass =
    tone === "warn" ? "is-flash-warn" : tone === "danger" ? "is-flash-danger" : "is-flash-ok";

  el.classList.remove("is-flash-ok", "is-flash-warn", "is-flash-danger");
  el.classList.add(toneClass);
  if (!isLiquidGlass()) {
    triggerClickPulse(el, 0, 0);
  }

  if (label != null) {
    if (!el._uiFlashOrig) {
      el._uiFlashOrig = {
        text: el.textContent,
        minWidth: el.style.minWidth,
      };
      const w = Math.ceil(el.getBoundingClientRect().width);
      if (w > 0) el.style.minWidth = `${w}px`;
    }
    el.textContent = String(label);
  }

  if (duration > 0) {
    el._uiSustainedFlashTimer = setTimeout(() => {
      el.classList.remove("is-flash-ok", "is-flash-warn", "is-flash-danger");
      if (el._uiFlashOrig) {
        el.textContent = el._uiFlashOrig.text;
        el.style.minWidth = el._uiFlashOrig.minWidth;
        el._uiFlashOrig = null;
      }
    }, duration);
  }
}

/**
 * Run an async button action with width-locked pending → confirmed/error feedback.
 */
export async function runButtonAction(
  btn,
  actionFn,
  {
    pendingLabel = "SAVING…",
    okLabel = "SAVED ✓",
    errLabel = "FAILED",
    okTone = "ok",
    errTone = "danger",
    duration = 1400,
    statusEl = null,
    statusPending = null,
    statusOk = null,
    statusErr = null,
  } = {}
) {
  if (!btn || btn.disabled) return { ok: false, skipped: true };
  clearTimeout(btn._uiSustainedFlashTimer);

  if (!btn._uiFlashOrig) {
    btn._uiFlashOrig = {
      text: btn.textContent,
      minWidth: btn.style.minWidth,
    };
    const w = Math.ceil(btn.getBoundingClientRect().width);
    if (w > 0) btn.style.minWidth = `${w}px`;
  }

  btn.disabled = true;
  btn.classList.remove("is-flash-ok", "is-flash-warn", "is-flash-danger");
  btn.textContent = pendingLabel;
  if (statusEl && statusPending != null) statusEl.textContent = statusPending;

  try {
    const value = await actionFn?.();
    btn.disabled = false;
    if (statusEl && statusOk != null) statusEl.textContent = statusOk;
    flashButton(btn, { tone: okTone, label: okLabel, duration });
    return { ok: true, value };
  } catch (error) {
    btn.disabled = false;
    if (statusEl && statusErr != null) {
      statusEl.textContent = typeof statusErr === "function" ? statusErr(error) : statusErr;
    }
    flashButton(btn, { tone: errTone, label: errLabel, duration });
    return { ok: false, error };
  }
}

/**
 * Wire a Settings "Software Updates" button with Design System v2's standard lifecycle:
 *   CHECK → CHECKING… → emerald green LATEST ✓ (auto-restores to CHECK)
 *                     → or UPDATE → UPDATING… (safe browser-fallback recovery)
 */
export function wireUpdateCheckButton(
  btn,
  {
    checkFn,
    onUpdateFn = null,
    statusEl = null,
    currentVersion = "",
    initialResult = null,
    onResult = null,
    idleLabel = "CHECK",
    checkingLabel = "CHECKING…",
    latestLabel = "LATEST ✓",
    updateLabel = "UPDATE",
    updatingLabel = "UPDATING…",
    confirmDuration = 2200,
  } = {}
) {
  if (!btn) return { reset() {}, getLastResult: () => null };

  let lastResult = initialResult;
  let restoreTimer = null;
  const origMinWidth = btn.style.minWidth;

  const lockWidth = () => {
    const w = Math.ceil(btn.getBoundingClientRect().width);
    if (w > 0) btn.style.minWidth = `${Math.max(w, 74)}px`;
  };

  if (lastResult?.status === "available") {
    btn.textContent = updateLabel;
    btn.classList.add("is-flash-ok");
  }

  const reset = () => {
    clearTimeout(restoreTimer);
    clearTimeout(btn._uiSustainedFlashTimer);
    btn.disabled = false;
    btn.classList.remove("is-flash-ok", "is-flash-warn", "is-flash-danger", "is-confirmed", "is-pulsing");
    btn.textContent = idleLabel;
    btn.style.minWidth = origMinWidth;
    btn._uiFlashOrig = null;
    lastResult = null;
  };

  btn.addEventListener("click", async () => {
    if (btn.disabled) return;
    clearTimeout(restoreTimer);
    clearTimeout(btn._uiSustainedFlashTimer);

    if (lastResult?.status === "available" && onUpdateFn) {
      const pendingRes = lastResult;
      lockWidth();
      btn.disabled = true;
      btn.textContent = updatingLabel;
      if (statusEl && pendingRes.latestVersion) {
        statusEl.textContent = `Downloading v${pendingRes.latestVersion} & restarting…`;
      }
      const restoreUpdateReady = (openedBrowser = false) => {
        clearTimeout(restoreTimer);
        btn.disabled = false;
        btn.textContent = updateLabel;
        btn.classList.add("is-flash-ok");
        if (openedBrowser && statusEl && pendingRes?.latestVersion) {
          statusEl.textContent = `Opened v${pendingRes.latestVersion} download page in browser`;
        }
      };
      try {
        const outcome = await onUpdateFn(pendingRes);
        if (outcome === "browser") {
          restoreUpdateReady(true);
        } else {
          restoreTimer = setTimeout(() => restoreUpdateReady(false), 3500);
        }
      } catch {
        restoreUpdateReady(true);
      }
      return;
    }

    lockWidth();
    btn.disabled = true;
    btn.classList.remove("is-flash-ok", "is-flash-warn", "is-flash-danger", "is-confirmed", "is-pulsing");
    btn.textContent = checkingLabel;
    if (statusEl) {
      const ver = typeof currentVersion === "function" ? currentVersion() : currentVersion;
      statusEl.textContent = ver
        ? `Checking releases (current v${ver})…`
        : "Checking for updates…";
    }

    let res;
    try {
      res = (await checkFn?.()) || { status: "error", message: "Update check failed" };
    } catch {
      res = { status: "error", message: "Offline or unable to reach update server" };
    }

    lastResult = res;
    onResult?.(res);
    btn.disabled = false;
    if (statusEl && res.message) statusEl.textContent = res.message;

    if (res.status === "available") {
      btn.textContent = updateLabel;
      btn.classList.add("is-flash-ok");
      if (!isLiquidGlass()) triggerClickPulse(btn, 0, 0);
    } else if (res.status === "up_to_date") {
      btn.textContent = latestLabel;
      btn.classList.add("is-flash-ok");
      if (!isLiquidGlass()) triggerClickPulse(btn, 0, 0);
      restoreTimer = setTimeout(() => {
        btn.classList.remove("is-flash-ok");
        btn.textContent = idleLabel;
        btn.style.minWidth = origMinWidth;
      }, confirmDuration);
    } else {
      const isUnconf = res.status === "unconfigured";
      btn.textContent = isUnconf ? "NO REPO" : "OFFLINE";
      btn.classList.add(isUnconf ? "is-flash-warn" : "is-flash-danger");
      if (!isLiquidGlass()) triggerClickPulse(btn, 0, 0);
      restoreTimer = setTimeout(() => {
        btn.classList.remove("is-flash-warn", "is-flash-danger");
        btn.textContent = idleLabel;
        btn.style.minWidth = origMinWidth;
      }, confirmDuration);
    }
  });

  return {
    reset,
    getLastResult: () => lastResult,
  };
}
