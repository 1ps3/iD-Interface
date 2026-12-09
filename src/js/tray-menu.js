import { applyThemeToDocument } from "./themes.js";
import { initStudioTactile } from "./components/tactile.js";

initStudioTactile();

const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const dotEl = document.getElementById("trayDot");
const devEl = document.getElementById("trayDeviceName");
const lblShow = document.getElementById("lblShow");
const lblMode = document.getElementById("lblMode");
const btnMute = document.getElementById("btnTrayMute");
const mutePill = document.getElementById("trayMutePill");

function applyState(st) {
  if (!st) return;
  if (typeof st.theme === "string") {
    applyThemeToDocument(st.theme);
  }
  dotEl.classList.toggle("connected", Boolean(st.connected));
  const dev = (st.deviceName || "").trim();
  devEl.textContent = st.connected && dev ? dev.toUpperCase() : "iD INTERFACE";
  lblShow.textContent = st.isVisible ? "Focus iD Interface" : "Open iD Interface";
  lblMode.textContent = st.isCompact ? "Full Console Mode" : "Compact Widget";
  const muted = Boolean(st.isMuted);
  btnMute.classList.toggle("is-muted", muted);
  mutePill.textContent = muted ? "MUTED" : "LIVE";
}

document.addEventListener("contextmenu", (e) => e.preventDefault());

document.querySelectorAll(".tray-menu-item[data-action]").forEach((btn) => {
  btn.addEventListener("click", (e) => {
    e.stopPropagation();
    const action = btn.dataset.action;
    if (action) {
      invoke("tray_menu_action", { action }).catch(() => {});
    }
  });
});

window.addEventListener("keydown", (e) => {
  if (e.key === "Escape") {
    e.preventDefault();
    invoke("hide_tray_menu").catch(() => {});
  }
});

listen("tray-menu-state", (e) => applyState(e.payload));
listen("theme-changed", (e) => {
  if (typeof e.payload === "string") applyThemeToDocument(e.payload);
});

invoke("get_tray_menu_state").then(applyState).catch(() => {
  applyThemeToDocument("obsidian");
});
