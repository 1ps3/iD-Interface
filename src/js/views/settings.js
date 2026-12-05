// Monitor Settings & Device Settings View
// Matches iD Control Settings: Sample Rate, Clock Source, Buffer Size,
// Ref/Dim Levels, Volume Recall, Talkback Source, Mono Mode, Function Button,
// Optical Input (ADAT/SPDIF), Global Mute, Show Preamp Trim, Front Panel Meter

import { createKnob } from "../components/knob.js";
import { wireUpdateCheckButton } from "../components/tactile.js";
import { THEMES, COMPACT_LED_MODES, applyThemeToDocument, getVisibleThemes } from "../themes.js";
import { checkForGithubUpdate } from "../updater.js";
import { pathKey } from "../store.js";

function formatOptionTitle(raw) {
  const s = String(raw || "").trim();
  if (!s) return "";
  const fixed = {
    roomtune: "RoomTune",
    "room tune": "RoomTune",
    adat: "ADAT",
    "s/pdif": "S/PDIF",
    spdif: "S/PDIF",
    dsp: "DSP",
    "a/b": "A/B",
    hp: "HP",
  };
  const lower = s.toLowerCase();
  if (fixed[lower]) return fixed[lower];
  return s.replace(/\S+/g, (word) => {
    const wl = word.toLowerCase();
    if (fixed[wl]) return fixed[wl];
    if (/^\d/.test(word)) return word;
    if (word === word.toUpperCase() && word.length > 1) {
      return wl.charAt(0).toUpperCase() + wl.slice(1);
    }
    return word.charAt(0).toUpperCase() + word.slice(1);
  });
}

function fillSelect(sel, store, path, fallback, titleCase = false) {
  const vm = store.getVm(path);
  const opts = vm?.options?.length ? vm.options : fallback;
  const cur = store.getVal(path);
  sel.innerHTML = "";
  for (const o of opts) {
    const opt = document.createElement("option");
    opt.value = String(o.value);
    opt.textContent = titleCase ? formatOptionTitle(o.name) : o.name;
    if (o.value === cur) opt.selected = true;
    sel.appendChild(opt);
  }
}

export function createSettingsView(container, store, callbacks = {}) {
  let paramBindings = new Map();
  let unsubFnMode = null;
  let bootMsgState = null; // { msg, expiresAt }
  let memBtnState = new Map(); // btnId -> { restLabel, feedbackLabel, ok, expiresAt, pulse }
  let bootMsgTimer = null;
  let lastDeviceId = null;
  let isMacOS = /Mac|Macintosh|MacIntel/i.test(navigator.platform || navigator.userAgent || "");
  let appVersion = "0.1.0";
  let activeEngine = null;
  let lastUpdateCheck = null;

  const getClosePrefKey = () => (isMacOS ? "closeActionMac" : "closeActionWin");
  const getSavedCloseAction = () => {
    const v = store.getUiPref(getClosePrefKey(), null);
    if (v === "tray" || v === "quit") return v;
    if (!isMacOS) {
      const legacy = store.getUiPref("closeAction", null);
      if (legacy === "tray" || legacy === "quit") return legacy;
    }
    return null;
  };

  container.innerHTML = `
    <div class="view-header">
      <div>
        <h2 class="view-title">Settings</h2>
        <p class="view-subtitle">Global Audio Engine, Studio Themes, Monitor Preferences &amp; Hardware Configuration</p>
      </div>
    </div>

    <div class="settings-top-strip" id="settingsTopStrip"></div>

    <div class="settings-theme-card" id="settingsThemeCard"></div>

    <div class="settings-columns">
      <div class="settings-col" id="monSettingsCol"></div>
      <div class="settings-col" id="devSettingsCol"></div>
    </div>
  `;

  const topStrip = container.querySelector("#settingsTopStrip");
  const themeCard = container.querySelector("#settingsThemeCard");
  const monCol = container.querySelector("#monSettingsCol");
  const devCol = container.querySelector("#devSettingsCol");

  let themeCardMountedForMac = null;

  function syncThemeStudio() {
    if (themeCardMountedForMac !== isMacOS) {
      renderThemeStudio();
      return;
    }
    const curTheme = store.getUiPref("theme", isMacOS ? "liquidglass" : "obsidian");
    const curCompactLed = store.getUiPref("compactTheme", "white");
    const rmsOn = store.getUiPref("rmsMeters", true) !== false;
    const hotkeysOn = store.getUiPref("hotkeysEnabled", true) !== false;
    const compactWaveOn = store.getUiPref("compactWave", true) !== false;

    const selTheme = themeCard.querySelector("#setThemeSelect");
    if (selTheme && selTheme.value !== curTheme) selTheme.value = curTheme;
    themeCard.querySelectorAll("#setCompactLedSeg .seg-btn").forEach((b) => {
      b.classList.toggle("active", b.dataset.led === curCompactLed);
    });
    themeCard.querySelector("#togRmsMeters")?.classList.toggle("on", rmsOn);
    themeCard.querySelector("#togCompactWave")?.classList.toggle("on", compactWaveOn);
    themeCard.querySelector("#togHotkeys")?.classList.toggle("on", hotkeysOn);
  }

  function renderThemeStudio() {
    themeCardMountedForMac = isMacOS;
    const curTheme = store.getUiPref("theme", isMacOS ? "liquidglass" : "obsidian");
    const curCompactLed = store.getUiPref("compactTheme", "white");
    const rmsOn = store.getUiPref("rmsMeters", true) !== false;
    const hotkeysOn = store.getUiPref("hotkeysEnabled", true) !== false;
    const compactWaveOn = store.getUiPref("compactWave", true) !== false;

    const visibleThemes = getVisibleThemes(isMacOS);

    themeCard.innerHTML = `
      <div class="theme-card-head">
        <div>
          <div class="dock-title">Appearance &amp; Studio Workflow</div>
          <div class="set-row-desc">Console theme, compact LED palette, metering, and studio hotkeys</div>
        </div>
        <div class="theme-card-controls">
          <div class="theme-sub-ctrl">
            <span class="micro-label">THEME</span>
            <select class="dock-select set-select" id="setThemeSelect">
              ${visibleThemes
                .map(
                  (t) =>
                    `<option value="${t.id}" ${t.id === curTheme ? "selected" : ""}>${t.name}</option>`
                )
                .join("")}
            </select>
          </div>
          <div class="theme-sub-ctrl">
            <span class="micro-label">COMPACT LEDS</span>
            <div class="seg-group" id="setCompactLedSeg" data-pill-key="compact-led">
              ${COMPACT_LED_MODES.map(
                (m) => `<button type="button" class="seg-btn ${m.id === curCompactLed ? "active" : ""}" data-led="${m.id}">${m.label}</button>`
              ).join("")}
            </div>
          </div>
        </div>
      </div>

      <div class="theme-workflow-row">
        <div class="theme-wf-item">
          <div>
            <div class="set-row-title">Dual Peak + RMS Meters</div>
            <div class="set-row-desc">Inner RMS loudness density + click peak pills to clear latched clips</div>
          </div>
          <button type="button" class="switch-toggle ${rmsOn ? "on" : ""}" id="togRmsMeters"></button>
        </div>

        <div class="theme-wf-item">
          <div>
            <div class="set-row-title">Compact Waveform</div>
            <div class="set-row-desc">Subtle faded audio history waveform along the bottom of Compact Mode</div>
          </div>
          <button type="button" class="switch-toggle ${compactWaveOn ? "on" : ""}" id="togCompactWave"></button>
        </div>

        <div class="theme-wf-item">
          <div>
            <div class="set-row-title">Studio Hotkeys</div>
            <div class="set-row-desc">M Mute · D Dim · O Mono · T Talk · C Compact · ${isMacOS ? "⌥1–4" : "Alt+1–4"} Scenes</div>
          </div>
          <button type="button" class="switch-toggle ${hotkeysOn ? "on" : ""}" id="togHotkeys"></button>
        </div>
      </div>
    `;

    const selTheme = themeCard.querySelector("#setThemeSelect");
    selTheme?.addEventListener("change", () => {
      const id = selTheme.value;
      applyThemeToDocument(id);
      store.saveUiPref("theme", id);
      if (callbacks.onThemeChange) callbacks.onThemeChange(id);
      syncThemeStudio();
    });

    const ledBtns = Array.from(themeCard.querySelectorAll("#setCompactLedSeg .seg-btn"));
    ledBtns.forEach((btn) => {
      btn.addEventListener("click", () => {
        const mode = btn.dataset.led;
        store.saveUiPref("compactTheme", mode);
        ledBtns.forEach((b) => b.classList.toggle("active", b === btn));
        if (callbacks.onCompactLedChange) callbacks.onCompactLedChange(mode);
      });
    });

    const togRms = themeCard.querySelector("#togRmsMeters");
    togRms.addEventListener("click", () => {
      const next = !(store.getUiPref("rmsMeters", true) !== false);
      store.saveUiPref("rmsMeters", next);
      document.documentElement.dataset.rms = next ? "on" : "off";
      togRms.classList.toggle("on", next);
    });

    const togWave = themeCard.querySelector("#togCompactWave");
    togWave.addEventListener("click", () => {
      const next = !(store.getUiPref("compactWave", true) !== false);
      store.saveUiPref("compactWave", next);
      togWave.classList.toggle("on", next);
      if (callbacks.onCompactWaveChange) callbacks.onCompactWaveChange(next);
    });

    const togHotkeys = themeCard.querySelector("#togHotkeys");
    togHotkeys.addEventListener("click", () => {
      const next = !(store.getUiPref("hotkeysEnabled", true) !== false);
      store.saveUiPref("hotkeysEnabled", next);
      togHotkeys.classList.toggle("on", next);
    });
  }

  renderThemeStudio();

  function bind(path, fn) {
    if (!path) return;
    const k = pathKey(path);
    if (!paramBindings.has(k)) paramBindings.set(k, []);
    paramBindings.get(k).push(fn);
  }

  function bindUpdateCheckBtn(btn, statusEl, invoke) {
    if (!btn) return;
    wireUpdateCheckButton(btn, {
      statusEl,
      currentVersion: () => appVersion,
      initialResult: lastUpdateCheck,
      onResult: (res) => {
        lastUpdateCheck = res;
      },
      checkFn: () => checkForGithubUpdate(appVersion, isMacOS),
      onUpdateFn: invoke
        ? async (res) => {
            const targetUrl = res?.downloadUrl || res?.releaseUrl || "";
            if (!targetUrl) return "browser";
            try {
              return await invoke("install_app_update", {
                portableUrl: res.portableUrl || "",
                setupUrl: res.setupUrl || "",
                fallbackUrl: targetUrl,
              });
            } catch {
              invoke("open_external_url", { url: targetUrl }).catch(() => {});
              return "browser";
            }
          }
        : null,
    });
  }

  function rebuild() {
    if (unsubFnMode) {
      unsubFnMode();
      unsubFnMode = null;
    }
    paramBindings.clear();
    topStrip.innerHTML = "";
    monCol.innerHTML = "";
    devCol.innerHTML = "";

    const p = store.paths;
    const curDevId = p.system && p.monitorControl ? store.getDeviceId() : null;
    if (curDevId !== lastDeviceId) {
      lastDeviceId = curDevId;
      bootMsgState = null;
      memBtnState.clear();
      clearTimeout(bootMsgTimer);
      bootMsgTimer = null;
    }
    const invoke = window.__TAURI__?.core?.invoke;
    if (!p.system || !p.monitorControl) {
      topStrip.innerHTML = `<div class="phase-placeholder" style="grid-column: 1 / -1;"><span class="phase-tag">SETTINGS</span><h3>Waiting for device…</h3></div>`;
      monCol.innerHTML = `
        <div class="dock-title">Monitor Settings</div>
        <div class="phase-placeholder"><span class="phase-tag">NO DEVICE</span><h3>Connect an Audient iD MK3</h3><p>Monitor level, Dim, Ref, Talkback, and Function button settings appear once connected.</p></div>
      `;
      const curPosMode = store.getUiPref("compactPositionMode", "anchor_right") === "remember" ? "remember" : "anchor_right";
      const curClose = getSavedCloseAction();
      devCol.innerHTML = `
        <div class="dock-title">App &amp; Software Settings</div>
        <div class="settings-card-row">
          <div>
            <div class="set-row-title">Hardware Engine</div>
            <div class="set-row-desc">Switch between Direct USB and Audient Device Manager</div>
          </div>
          <select class="dock-select set-select" id="setOfflineEngine">
            <option value="direct_usb">Direct USB</option>
            <option value="adm">Audient Device Manager</option>
          </select>
        </div>
        <div class="settings-card-row">
          <div>
            <div class="set-row-title">Compact Position</div>
            <div class="set-row-desc single-line-desc">Collapse to window top-right or remember last spot</div>
          </div>
          <div class="seg-group" id="compactPosSeg" data-pill-key="compact-pos">
            <button type="button" class="seg-btn ${curPosMode === "anchor_right" ? "active" : ""}" data-val="anchor_right">TOP-RIGHT</button>
            <button type="button" class="seg-btn ${curPosMode === "remember" ? "active" : ""}" data-val="remember">REMEMBER</button>
          </div>
        </div>
        <div class="settings-card-row">
          <div>
            <div class="set-row-title">Close Button (×)</div>
            <div class="set-row-desc" id="closeActionDesc">${
              isMacOS
                ? "Choose whether pressing × hides to the top menu bar or quits the app"
                : "Choose whether pressing × minimizes to the system tray or quits the app"
            }</div>
          </div>
          <div class="seg-group" id="closeActionSeg" data-pill-key="close-action">
            <button type="button" class="seg-btn ${curClose === "tray" ? "active" : ""}" data-val="tray" id="btnCloseOptTray">${isMacOS ? "MENU BAR" : "TRAY"}</button>
            <button type="button" class="seg-btn ${curClose === "quit" ? "active" : ""}" data-val="quit">QUIT</button>
          </div>
        </div>
        <div class="settings-card-row">
          <div>
            <div class="set-row-title">Software Updates</div>
            <div class="set-row-desc" id="updateStatusDesc"></div>
          </div>
          <button type="button" class="mini-pill-btn hw-mem-btn ui-btn--row${
            lastUpdateCheck?.status === "available" ? " is-flash-ok" : ""
          }" id="btnCheckUpdates">${
            lastUpdateCheck?.status === "available" ? "UPDATE" : "CHECK"
          }</button>
        </div>
      `;
      const selOfflineEngine = devCol.querySelector("#setOfflineEngine");
      const updateStatusDesc = devCol.querySelector("#updateStatusDesc");
      const closeActionDesc = devCol.querySelector("#closeActionDesc");
      const btnCloseOptTray = devCol.querySelector("#btnCloseOptTray");
      if (updateStatusDesc) {
        updateStatusDesc.textContent = lastUpdateCheck?.message || `iD Interface v${appVersion} · Checks GitHub Releases`;
      }
      const offlinePosBtns = Array.from(devCol.querySelectorAll("#compactPosSeg .seg-btn"));
      offlinePosBtns.forEach((b) => {
        b.addEventListener("click", () => {
          const next = b.dataset.val === "remember" ? "remember" : "anchor_right";
          store.saveUiPref("compactPositionMode", next);
          offlinePosBtns.forEach((btn) => btn.classList.toggle("active", btn.dataset.val === next));
        });
      });
      const offlineCloseBtns = Array.from(devCol.querySelectorAll("#closeActionSeg .seg-btn"));
      offlineCloseBtns.forEach((b) => {
        b.addEventListener("click", () => {
          store.saveUiPref(getClosePrefKey(), b.dataset.val);
          offlineCloseBtns.forEach((btn) => btn.classList.toggle("active", btn.dataset.val === b.dataset.val));
          window.dispatchEvent(new CustomEvent("close-action-changed", { detail: b.dataset.val }));
        });
      });
      const btnCheckUpdates = devCol.querySelector("#btnCheckUpdates");
      if (invoke) {
        invoke("get_backend_info")
          .then((info) => {
            if (info?.platform) isMacOS = info.platform === "macos";
            if (info?.appVersion) appVersion = info.appVersion;
            if (info?.activeEngine) activeEngine = info.activeEngine;
            if (info?.mode && selOfflineEngine) selOfflineEngine.value = info.mode;
            if (info && !info.directAvailable && selOfflineEngine) {
              const directOpt = selOfflineEngine.querySelector('option[value="direct_usb"]');
              if (directOpt) {
                directOpt.disabled = true;
                directOpt.textContent = "Direct USB (Unavailable)";
              }
            }
            if (btnCloseOptTray) btnCloseOptTray.textContent = isMacOS ? "MENU BAR" : "TRAY";
            if (closeActionDesc) {
              closeActionDesc.textContent = isMacOS
                ? "Choose whether pressing × hides to the top menu bar or quits the app"
                : "Choose whether pressing × minimizes to the system tray or quits the app";
            }
            if (updateStatusDesc && !lastUpdateCheck) {
              updateStatusDesc.textContent = `iD Interface v${appVersion} · Checks GitHub Releases`;
            }
            syncThemeStudio();
          })
          .catch(() => {});
        selOfflineEngine?.addEventListener("change", () => {
          invoke("set_backend_mode", { mode: selOfflineEngine.value }).catch(() => {});
        });
      }
      bindUpdateCheckBtn(btnCheckUpdates, updateStatusDesc, invoke);
      return;
    }

    // --- Top Audio Engine Bar (Hardware Engine, Sample Rate, Clock Source, Buffer Size) ---
    topStrip.innerHTML = `
      <div class="setting-pill-card">
        <span class="micro-label">HARDWARE ENGINE</span>
        <select class="dock-select" id="setEngine">
          <option value="direct_usb">Direct USB</option>
          <option value="adm">Audient Device Manager</option>
        </select>
      </div>
      <div class="setting-pill-card">
        <span class="micro-label">SAMPLE RATE</span>
        <select class="dock-select" id="setSr"></select>
      </div>
      <div class="setting-pill-card">
        <span class="micro-label">BUFFER SIZE</span>
        <select class="dock-select" id="setBuf"></select>
      </div>
      <div class="setting-pill-card">
        <span class="micro-label">CLOCK SOURCE</span>
        <select class="dock-select" id="setClk"></select>
      </div>
    `;

    const selEngine = topStrip.querySelector("#setEngine");
    const selSr = topStrip.querySelector("#setSr");
    const selClk = topStrip.querySelector("#setClk");
    const selBuf = topStrip.querySelector("#setBuf");

    if (invoke && selEngine) {
      invoke("get_backend_info")
        .then((info) => {
          if (info?.platform) isMacOS = info.platform === "macos";
          if (info?.appVersion) appVersion = info.appVersion;
          if (info?.activeEngine) activeEngine = info.activeEngine;
          if (info?.mode) selEngine.value = info.mode;
          if (info && !info.directAvailable) {
            const directOpt = selEngine.querySelector('option[value="direct_usb"]');
            if (directOpt) {
              directOpt.disabled = true;
              directOpt.textContent = "Direct USB (Unavailable)";
            }
          }
          syncPlatformSettingsUi();
        })
        .catch(() => {});
      selEngine.addEventListener("change", () => {
        invoke("set_backend_mode", { mode: selEngine.value }).catch(() => {});
      });
    }

    const syncTop = () => {
      fillSelect(selSr, store, p.sampleRate, [
        { value: 44100, name: "44.1kHz" },
        { value: 48000, name: "48kHz" },
        { value: 88200, name: "88.2kHz" },
        { value: 96000, name: "96kHz" },
        { value: 176400, name: "176.4kHz" },
        { value: 192000, name: "192kHz" },
      ]);
      fillSelect(
        selClk,
        store,
        p.clockSource,
        [
          { value: 0, name: "Internal" },
          { value: 1, name: "Optical" },
        ],
        true
      );
      fillSelect(selBuf, store, p.bufferSize, [
        { value: 16, name: "16 Samples" },
        { value: 32, name: "32 Samples" },
        { value: 64, name: "64 Samples" },
        { value: 128, name: "128 Samples" },
        { value: 256, name: "256 Samples" },
        { value: 512, name: "512 Samples" },
        { value: 1024, name: "1024 Samples" },
        { value: 2048, name: "2048 Samples" },
      ]);
    };

    selSr.addEventListener("change", () => store.setParam(p.sampleRate, Number(selSr.value)));
    selClk.addEventListener("change", () => store.setParam(p.clockSource, Number(selClk.value)));
    selBuf.addEventListener("change", () => store.setParam(p.bufferSize, Number(selBuf.value)));
    bind(p.sampleRate, syncTop);
    bind(p.clockSource, syncTop);
    bind(p.bufferSize, syncTop);
    syncTop();

    // --- Left Column: Monitor Settings ---
    monCol.innerHTML = `
      <div class="dock-title">Monitor Settings</div>

      <div class="settings-knob-pair">
        <div class="settings-card-row knob-card">
          <div>
            <div class="set-row-title">Dim Depth</div>
            <div class="set-row-desc">Attenuation applied when Dim is active</div>
          </div>
          <div class="set-knob-host" id="dimDepthKnob"></div>
        </div>
        <div class="settings-card-row knob-card">
          <div>
            <div class="set-row-title">Ref Level</div>
            <div class="set-row-desc">Target dB when recalling Reference Level</div>
          </div>
          <div class="set-knob-host" id="refVolKnob"></div>
        </div>
      </div>

      <div class="settings-card-row">
        <div>
          <div class="set-row-title">Volume Recall</div>
          <div class="set-row-desc">Restore last monitor level on power-up</div>
        </div>
        <button class="switch-toggle" id="togVolRecall"></button>
      </div>

      <div class="settings-card-row">
        <div>
          <div class="set-row-title">Talkback Source</div>
          <div class="set-row-desc">Input channel routed to Cue mixes when Talk is active</div>
        </div>
        <select class="dock-select set-select" id="selTalkSrc"></select>
      </div>

      <div class="settings-card-col">
        <div class="set-row-title">Mono Mode</div>
        <div class="seg-group full-width" id="monoModeSeg" data-pill-key="mono-mode">
          <button class="seg-btn" data-val="0">LEFT</button>
          <button class="seg-btn" data-val="1">CENTRE</button>
          <button class="seg-btn" data-val="2">RIGHT</button>
        </div>
      </div>

      <div class="settings-card-row">
        <div>
          <div class="set-row-title">Function Button</div>
          <div class="set-row-desc" id="fnKeyDesc">Action assigned to the physical iD function key</div>
        </div>
        <select class="dock-select set-select" id="selFnKey"></select>
      </div>
    `;

    const refKnob = createKnob(monCol.querySelector("#refVolKnob"), {
      min: -128,
      max: 0,
      muteAtMin: false,
      unit: "dB",
      compact: true,
      formatValue: (v) => (v <= -128 ? "-∞" : String(Math.round(v))),
      defaultValue: store.getVal(p.refVol, -21),
      onChange: (v) => store.setParam(p.refVol, Math.round(v)),
    });
    bind(p.refVol, (v) => refKnob.setValue(v));

    const dimKnob = createKnob(monCol.querySelector("#dimDepthKnob"), {
      min: -128,
      max: 0,
      muteAtMin: false,
      unit: "dB",
      compact: true,
      formatValue: (v) => (v <= -128 ? "-∞" : String(Math.round(v))),
      defaultValue: store.getVal(p.dimAtten, -15),
      onChange: (v) => store.setParam(p.dimAtten, Math.round(v)),
    });
    bind(p.dimAtten, (v) => dimKnob.setValue(v));

    const togRecall = monCol.querySelector("#togVolRecall");
    const syncRecall = () => togRecall.classList.toggle("on", Boolean(store.getVal(p.volRecall, 0)));
    togRecall.addEventListener("click", () => store.toggleParam(p.volRecall));
    bind(p.volRecall, syncRecall);
    syncRecall();

    const selTalk = monCol.querySelector("#selTalkSrc");
    const syncTalk = () =>
      fillSelect(selTalk, store, p.talkbackSrc, [{ value: -1, name: "None" }]);
    selTalk.addEventListener("change", () => store.setParam(p.talkbackSrc, Number(selTalk.value)));
    bind(p.talkbackSrc, syncTalk);
    syncTalk();

    const monoBtns = Array.from(monCol.querySelectorAll("#monoModeSeg .seg-btn"));
    const syncMonoMode = () => {
      const v = store.getVal(p.monoChnl, 1);
      monoBtns.forEach((b) => b.classList.toggle("active", Number(b.dataset.val) === v));
    };
    monoBtns.forEach((b) => b.addEventListener("click", () => store.setParam(p.monoChnl, Number(b.dataset.val))));
    bind(p.monoChnl, syncMonoMode);
    syncMonoMode();

    const selFn = monCol.querySelector("#selFnKey");
    const fnKeyDesc = monCol.querySelector("#fnKeyDesc");
    const CUSTOM_FN_OPTIONS = [
      { value: "mute_mics", name: "Mute All Mics", desc: "Toggle hardware preamp mute on all mic channels (cough button)" },
      { value: "mute_mic1", name: "Mute Mic 1", desc: "Toggle hardware preamp mute on Mic 1" },
      { value: "mute_mic2", name: "Mute Mic 2", desc: "Toggle hardware preamp mute on Mic 2" },
      { value: "mute_headphones", name: "Mute Headphones", desc: "Toggle Headphones (HP 1) mute to prevent room bleed" },
      { value: "swap_spk_hp", name: "Speakers / Headphones Swap", desc: "Alternate between Main Speakers and Headphones (mutes one, unmutes the other)" },
      { value: "mid_side", name: "Mid / Side Check", desc: "Toggle Monitor Mid/Side difference check for stereo width & phase" },
      { value: "ref_level", name: "Reference Level Recall", desc: "Jump Main Monitor to calibrated Ref Level and toggle back to previous volume" },
      { value: "global_mute", name: "Global Mute (All Outputs)", desc: "Mute or unmute all physical outputs (Speakers, Alt & Headphones) together" },
      { value: "bypass_dsp", name: "Bypass Input DSP (A/B)", desc: "Bypass all analog mic EQ + Compressor together for instant wet/dry comparison" },
      { value: "toggle_scene1", name: "Toggle Scene 1", desc: "Switch between Saved Scene 1 and your Live Working Scene from the hardware button" },
      { value: "toggle_scene2", name: "Toggle Scene 2", desc: "Switch between Saved Scene 2 and your Live Working Scene from the hardware button" },
      { value: "toggle_scene3", name: "Toggle Scene 3", desc: "Switch between Saved Scene 3 and your Live Working Scene from the hardware button" },
      { value: "toggle_scene4", name: "Toggle Scene 4", desc: "Switch between Saved Scene 4 and your Live Working Scene from the hardware button" },
    ];
    const syncFn = () => {
      const vm = store.getVm(p.fnKeyMode);
      const hwOpts = vm?.options?.length ? vm.options : [{ value: 0, name: "Off" }];
      const curHw = store.getVal(p.fnKeyMode, 0);
      const isDirect = activeEngine === "direct_usb";
      const custom = isDirect ? store.customFnMode || "none" : "none";

      selFn.innerHTML = "";
      if (isDirect) {
        const grpHw = document.createElement("optgroup");
        grpHw.label = "Standard";
        for (const o of hwOpts) {
          const opt = document.createElement("option");
          opt.value = `hw:${o.value}`;
          opt.textContent = formatOptionTitle(o.name);
          if (custom === "none" && o.value === curHw) opt.selected = true;
          grpHw.appendChild(opt);
        }
        selFn.appendChild(grpHw);

        const grpCustom = document.createElement("optgroup");
        grpCustom.label = "Custom Studio Actions";
        for (const o of CUSTOM_FN_OPTIONS) {
          const opt = document.createElement("option");
          opt.value = `custom:${o.value}`;
          opt.textContent = o.name;
          if (custom === o.value) opt.selected = true;
          grpCustom.appendChild(opt);
        }
        selFn.appendChild(grpCustom);
      } else {
        for (const o of hwOpts) {
          const opt = document.createElement("option");
          opt.value = `hw:${o.value}`;
          opt.textContent = formatOptionTitle(o.name);
          if (o.value === curHw) opt.selected = true;
          selFn.appendChild(opt);
        }
      }

      const matchedCustom = isDirect ? CUSTOM_FN_OPTIONS.find((o) => o.value === custom) : null;
      fnKeyDesc.textContent = matchedCustom
        ? matchedCustom.desc
        : "Action assigned to the physical iD function key";
    };
    selFn.addEventListener("change", async () => {
      const val = selFn.value || "";
      if (val.startsWith("custom:")) {
        await store.setCustomFnMode(val.slice(7));
      } else if (val.startsWith("hw:")) {
        await store.setParam(p.fnKeyMode, Number(val.slice(3)));
        // Custom Studio Actions belong to Direct USB; never clear the saved one while on ADM
        if (activeEngine === "direct_usb" && (store.customFnMode || "none") !== "none") {
          await store.setCustomFnMode("none");
        }
      }
      syncFn();
    });
    bind(p.fnKeyMode, syncFn);
    if (unsubFnMode) unsubFnMode();
    unsubFnMode = store.onCustomFnMode(syncFn);
    syncFn();

    // --- Right Column: Device Settings ---
    const digInput0 = p.digitalInputs ? store.findChildPath(p.digitalInputs, (c) => c.tag === "DigitalInput") : null;
    const optModePath = digInput0 ? store.findParamPath(digInput0, "OptMode") : null;
    const showTrimPath = p.inputs ? store.findParamPath(p.inputs, "Trim") : null;

    devCol.innerHTML = `
      <div class="dock-title">Device Settings</div>

      <div class="settings-card-row">
        <div>
          <div class="set-row-title">Optical Input</div>
          <div class="set-row-desc">Switch digital optical input between ADAT &amp; S/PDIF</div>
        </div>
        <div class="seg-group" id="optModeSeg" data-pill-key="opt-mode">
          <button class="seg-btn" data-val="0">ADAT</button>
          <button class="seg-btn" data-val="1">SPDIF</button>
        </div>
      </div>

      <div class="settings-card-row">
        <div>
          <div class="set-row-title">Global Mute</div>
          <div class="set-row-desc">Mute all outputs together (Speakers, Main &amp; Alt)</div>
        </div>
        <button class="switch-toggle" id="togGlobalMute"></button>
      </div>

      <div class="settings-card-row">
        <div>
          <div class="set-row-title">Show Preamp Trim</div>
          <div class="set-row-desc">Display digital Trim (0–15 dB) alongside preamp Gain</div>
        </div>
        <button class="switch-toggle" id="togPreampTrim"></button>
      </div>

      ${
        p.fpMtrSrc
          ? `
      <div class="settings-card-row">
        <div>
          <div class="set-row-title">Front Panel Meters</div>
          <div class="set-row-desc">Choose whether hardware LEDs meter Main Outputs or Inputs</div>
        </div>
        <div class="seg-group" id="fpMtrSeg" data-pill-key="fp-mtr">
          <button type="button" class="seg-btn" data-val="0">MAIN OUT</button>
          <button type="button" class="seg-btn" data-val="1">INPUTS</button>
        </div>
      </div>`
          : ""
      }

      <div class="settings-card-row" id="rowOnboardMemory">
        <div>
          <div class="set-row-title">Onboard Memory</div>
          <div class="set-row-desc single-line-desc" id="hwBootDesc">Save or reload running desk state on hardware flash</div>
        </div>
        <div class="rt-toggles" id="hwMemBtns">
          <button type="button" class="mini-pill-btn hw-mem-btn ui-btn--row" id="btnLoadBoot" title="Reload saved Boot State from hardware flash">RELOAD</button>
          <button type="button" class="mini-pill-btn hw-mem-btn ui-btn--row" id="btnSaveBoot" title="Save current live state to iD2 onboard flash">SAVE</button>
        </div>
      </div>

      <div class="settings-card-row">
        <div>
          <div class="set-row-title">Compact Position</div>
          <div class="set-row-desc single-line-desc">Collapse to window top-right or remember last spot</div>
        </div>
        <div class="seg-group" id="compactPosSeg" data-pill-key="compact-pos">
          <button type="button" class="seg-btn" data-val="anchor_right">TOP-RIGHT</button>
          <button type="button" class="seg-btn" data-val="remember">REMEMBER</button>
        </div>
      </div>

      <div class="settings-card-row">
        <div>
          <div class="set-row-title">Close Button (×)</div>
          <div class="set-row-desc" id="closeActionDesc">${
            isMacOS
              ? "Choose whether pressing × hides to the top menu bar or quits the app"
              : "Choose whether pressing × minimizes to the system tray or quits the app"
          }</div>
        </div>
        <div class="seg-group" id="closeActionSeg" data-pill-key="close-action">
          <button type="button" class="seg-btn" data-val="tray" id="btnCloseOptTray">${isMacOS ? "MENU BAR" : "TRAY"}</button>
          <button type="button" class="seg-btn" data-val="quit">QUIT</button>
        </div>
      </div>

      <div class="settings-card-row">
        <div>
          <div class="set-row-title">Software Updates</div>
          <div class="set-row-desc single-line-desc" id="updateStatusDesc"></div>
        </div>
        <div class="rt-toggles">
          <button type="button" class="mini-pill-btn hw-mem-btn ui-btn--row${
            lastUpdateCheck?.status === "available" ? " is-flash-ok" : ""
          }" id="btnCheckUpdates" title="Check GitHub Releases for a newer version">${
            lastUpdateCheck?.status === "available" ? "UPDATE" : "CHECK"
          }</button>
        </div>
      </div>
    `;

    const optBtns = Array.from(devCol.querySelectorAll("#optModeSeg .seg-btn"));
    const syncOpt = () => {
      const v = store.getVal(optModePath, 0);
      optBtns.forEach((b) => b.classList.toggle("active", Number(b.dataset.val) === v));
    };
    optBtns.forEach((b) => b.addEventListener("click", () => optModePath && store.setParam(optModePath, Number(b.dataset.val))));
    bind(optModePath, syncOpt);

    const fpBtns = Array.from(devCol.querySelectorAll("#fpMtrSeg .seg-btn"));
    if (fpBtns.length && p.fpMtrSrc) {
      const syncFp = () => {
        const v = Number(store.getVal(p.fpMtrSrc, 0));
        fpBtns.forEach((b) => b.classList.toggle("active", Number(b.dataset.val) === v));
      };
      fpBtns.forEach((b) => b.addEventListener("click", () => store.setParam(p.fpMtrSrc, Number(b.dataset.val))));
      bind(p.fpMtrSrc, syncFp);
      syncFp();
    }
    syncOpt();

    const togGM = devCol.querySelector("#togGlobalMute");
    const syncGM = () => togGM.classList.toggle("on", Boolean(store.getVal(p.globalMute, 0)));
    togGM.addEventListener("click", () => store.toggleParam(p.globalMute));
    bind(p.globalMute, syncGM);
    syncGM();

    const togTrim = devCol.querySelector("#togPreampTrim");
    const syncTrim = () => togTrim.classList.toggle("on", Boolean(store.getVal(showTrimPath, 0)));
    togTrim.addEventListener("click", () => showTrimPath && store.toggleParam(showTrimPath));
    bind(showTrimPath, syncTrim);
    syncTrim();

    const btnSaveBoot = devCol.querySelector("#btnSaveBoot");
    const btnLoadBoot = devCol.querySelector("#btnLoadBoot");
    const hwBootDesc = devCol.querySelector("#hwBootDesc");
    const DEFAULT_BOOT_DESC = "Save or reload running desk state on hardware flash";

    const applyBootDesc = () => {
      if (!hwBootDesc) return;
      if (bootMsgState && bootMsgState.expiresAt > Date.now()) {
        hwBootDesc.textContent = bootMsgState.msg;
        clearTimeout(bootMsgTimer);
        bootMsgTimer = setTimeout(() => {
          bootMsgState = null;
          if (hwBootDesc.isConnected) hwBootDesc.textContent = DEFAULT_BOOT_DESC;
        }, Math.max(50, bootMsgState.expiresAt - Date.now()));
      } else {
        bootMsgState = null;
        hwBootDesc.textContent = DEFAULT_BOOT_DESC;
      }
    };

    const flashBootMsg = (msg) => {
      bootMsgState = { msg, expiresAt: Date.now() + 2400 };
      applyBootDesc();
    };

    const applyMemBtnState = (btn, withPulse = false) => {
      if (!btn) return;
      const st = memBtnState.get(btn.id);
      clearTimeout(btn._animTimer);
      if (st && st.expiresAt > Date.now()) {
        btn.classList.remove("is-confirmed", "is-error", "is-flash-ok", "is-flash-danger", "is-pulsing");
        if (withPulse) void btn.offsetWidth;
        btn.textContent = st.feedbackLabel;
        btn.classList.add(st.ok ? "is-confirmed" : "is-error", st.ok ? "is-flash-ok" : "is-flash-danger");
        if (withPulse) btn.classList.add("is-pulsing");
        btn._animTimer = setTimeout(() => {
          memBtnState.delete(btn.id);
          if (!btn.isConnected) return;
          btn.classList.remove("is-confirmed", "is-error", "is-flash-ok", "is-flash-danger", "is-pulsing");
          btn.textContent = st.restLabel;
        }, Math.max(50, st.expiresAt - Date.now()));
      }
    };

    const animateMemBtn = (btn, restLabel, feedbackLabel, ok) => {
      if (!btn) return;
      memBtnState.set(btn.id, {
        restLabel,
        feedbackLabel,
        ok,
        expiresAt: Date.now() + 1350,
      });
      applyMemBtnState(btn, true);
    };

    applyBootDesc();
    applyMemBtnState(btnSaveBoot, false);
    applyMemBtnState(btnLoadBoot, false);

    btnSaveBoot?.addEventListener("click", async () => {
      if (!invoke) return;
      try {
        await invoke("save_hardware_boot_state");
        animateMemBtn(btnSaveBoot, "SAVE", "SAVED ✓", true);
        flashBootMsg("Saved current running state to onboard hardware flash");
      } catch {
        animateMemBtn(btnSaveBoot, "SAVE", "FAILED", false);
        flashBootMsg("Hardware save unavailable in current mode");
      }
    });
    btnLoadBoot?.addEventListener("click", async () => {
      if (!invoke) return;
      try {
        await invoke("load_hardware_boot_state");
        animateMemBtn(btnLoadBoot, "RELOAD", "LOADED ✓", true);
        flashBootMsg("Reloaded saved Boot State from hardware flash");
      } catch {
        animateMemBtn(btnLoadBoot, "RELOAD", "FAILED", false);
        flashBootMsg("Hardware reload unavailable in current mode");
      }
    });

    const compactPosBtns = Array.from(devCol.querySelectorAll("#compactPosSeg .seg-btn"));
    const syncCompactPos = () => {
      const cur = store.getUiPref("compactPositionMode", "anchor_right") === "remember" ? "remember" : "anchor_right";
      compactPosBtns.forEach((b) => b.classList.toggle("active", b.dataset.val === cur));
    };
    compactPosBtns.forEach((b) => {
      b.addEventListener("click", () => {
        const next = b.dataset.val === "remember" ? "remember" : "anchor_right";
        store.saveUiPref("compactPositionMode", next);
        syncCompactPos();
      });
    });
    syncCompactPos();

    const closeActionBtns = Array.from(devCol.querySelectorAll("#closeActionSeg .seg-btn"));
    const closeActionDesc = devCol.querySelector("#closeActionDesc");
    const btnCloseOptTray = devCol.querySelector("#btnCloseOptTray");
    const rowOnboardMemory = devCol.querySelector("#rowOnboardMemory");
    const updateStatusDesc = devCol.querySelector("#updateStatusDesc");
    const btnCheckUpdates = devCol.querySelector("#btnCheckUpdates");

    const syncCloseAction = () => {
      const cur = getSavedCloseAction();
      closeActionBtns.forEach((b) => b.classList.toggle("active", b.dataset.val === cur));
    };

    const syncPlatformSettingsUi = () => {
      if (btnCloseOptTray) btnCloseOptTray.textContent = isMacOS ? "MENU BAR" : "TRAY";
      if (closeActionDesc) {
        closeActionDesc.textContent = isMacOS
          ? "Choose whether pressing × hides to the top menu bar or quits the app"
          : "Choose whether pressing × minimizes to the system tray or quits the app";
      }
      if (rowOnboardMemory) {
        rowOnboardMemory.style.display = activeEngine === "direct_usb" ? "" : "none";
      }
      if (updateStatusDesc) {
        updateStatusDesc.textContent = lastUpdateCheck?.message || `iD Interface v${appVersion} · Checks GitHub Releases`;
      }
      syncFn();
      syncCloseAction();
    };

    closeActionBtns.forEach((b) =>
      b.addEventListener("click", () => {
        store.saveUiPref(getClosePrefKey(), b.dataset.val);
        syncCloseAction();
        window.dispatchEvent(new CustomEvent("close-action-changed", { detail: b.dataset.val }));
      })
    );

    bindUpdateCheckBtn(btnCheckUpdates, updateStatusDesc, invoke);

    syncPlatformSettingsUi();
  }

  window.__TAURI__?.event?.listen("backend-info", (e) => {
    const info = e.payload;
    if (!info) return;
    if (info.platform) isMacOS = info.platform === "macos";
    if (info.appVersion) appVersion = info.appVersion;
    if (info.activeEngine && info.activeEngine !== activeEngine) {
      activeEngine = info.activeEngine;
      rebuild();
    }
  });

  window.addEventListener("close-action-changed", (e) => {
    const cur = e.detail ?? getSavedCloseAction();
    devCol.querySelectorAll("#closeActionSeg .seg-btn").forEach((b) => {
      b.classList.toggle("active", b.dataset.val === cur);
    });
  });

  store.onUiPrefs(() => {
    syncThemeStudio();
    const cur = getSavedCloseAction();
    devCol.querySelectorAll("#closeActionSeg .seg-btn").forEach((b) => {
      b.classList.toggle("active", b.dataset.val === cur);
    });
    const curPos = store.getUiPref("compactPositionMode", "anchor_right") === "remember" ? "remember" : "anchor_right";
    devCol.querySelectorAll("#compactPosSeg .seg-btn").forEach((b) => {
      b.classList.toggle("active", b.dataset.val === curPos);
    });
  });

  store.onSnapshot(rebuild);
  store.onParam((changedPath, prop, value) => {
    if (prop !== "value") return;
    const cbs = paramBindings.get(pathKey(changedPath));
    if (cbs) cbs.forEach((fn) => fn(value));
  });

  rebuild();
}
