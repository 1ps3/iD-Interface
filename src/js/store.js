// Live two-way synced ValueTree & UDP meter store for AudientDeviceManager

const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

export function pathKey(path) {
  return path.join(".");
}

export function escapeHtml(str) {
  return String(str ?? "")
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;")
    .replace(/'/g, "&#39;");
}

class AdmClientStore {
  constructor() {
    this.connected = false;
    this.root = null;
    this.devicePath = null;
    this.vmMap = new Map(); // vmId -> { type, valType, options, range }
    this.paths = {}; // named resolved paths for quick access

    this.meters = this._silentMeters();

    this._statusSubs = new Set();
    this._snapshotSubs = new Set();
    this._paramSubs = new Set();
    this._meterSubs = new Set();
    this._fnModeSubs = new Set();
    this._prefsSubs = new Set();
    this._mixBusSubs = new Set();
    this._deviceSubs = new Set();
    this.devices = [];
    this.activeEngine = "direct_usb";
    this.activeMixBus = 0; // 0=Main Mix, 1=Mix A, 2=Mix B, 3=Reverb
    this.customFnMode = "none";
    this.uiPrefs = {};
    this._prefsLoaded = false;
    this._pendingPrefs = {};
    this._prefsSaveTimer = null;
    this._prefsSaveResolvers = [];
    this._switchingDevice = false;
    this._switchTimer = null;
    this._lastSent = new Map(); // pathKey -> { value, ts, lastLocalEditMs, timer, pendingVal, pendingPath, inFlight, inFlightPromise }
  }

  _silentMeters() {
    return {
      analogue: [-128, -128],
      digital: [-128, -128, -128, -128, -128, -128, -128, -128],
      host: [-128, -128, -128, -128, -128, -128],
      reverb: [-128, -128],
      mixbus: [-128, -128, -128, -128, -128, -128, -128, -128],
      room: [-128, -128, -128, -128, -128, -128],
      comp_gr: [0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
    };
  }

  _notify(subs, ...args) {
    subs.forEach((fn) => {
      try {
        fn(...args);
      } catch (err) {
        console.error("[store] subscriber error:", err);
      }
    });
  }

  _clearSlotTimers(slot) {
    if (!slot) return;
    if (slot.timer) {
      clearTimeout(slot.timer);
      slot.timer = null;
    }
    if (slot.settleTimer) {
      clearTimeout(slot.settleTimer);
      slot.settleTimer = null;
    }
  }

  async init() {
    if (this._initPromise) return this._initPromise;
    this._initPromise = this._initInner();
    return this._initPromise;
  }

  async _initInner() {
    let seenStatusEvent = false;
    let seenSnapEvent = false;
    let seenFnEvent = false;
    let seenDevEvent = false;

    await Promise.all([
      listen("adm-status", (e) => {
        seenStatusEvent = true;
        const next = Boolean(e.payload);
        const hadState = this.connected || Boolean(this.root);
        this.connected = next;
        if (!next && hadState) {
          this._clearState();
        }
        this._notify(this._statusSubs, this.connected);
      }),
      listen("state-snapshot", (e) => {
        seenSnapEvent = true;
        this._loadSnapshot(e.payload);
      }),
      listen("param-changed", (e) => {
        if (this._switchingDevice) return;
        const { path, prop, value } = e.payload;
        if (prop === "value") {
          const k = pathKey(path);
          const slot = this._lastSent.get(k);
          if (slot) {
            const elapsed = performance.now() - slot.lastLocalEditMs;
            if (slot.timer || slot.inFlight || elapsed < 240) {
              slot.deferredRemoteVal = value;
              slot.deferredRemotePath = path;
              const scheduleSettle = (delayMs) => {
                if (slot.settleTimer) clearTimeout(slot.settleTimer);
                slot.settleTimer = setTimeout(() => {
                  slot.settleTimer = null;
                  if (this._switchingDevice) return;
                  if (slot.timer || slot.inFlight) {
                    scheduleSettle(60);
                    return;
                  }
                  const sinceEdit = performance.now() - slot.lastLocalEditMs;
                  if (sinceEdit < 220) {
                    scheduleSettle(Math.max(40, 240 - sinceEdit));
                    return;
                  }
                  const deferred = slot.deferredRemoteVal;
                  const deferredPath = slot.deferredRemotePath || path;
                  slot.deferredRemoteVal = undefined;
                  slot.deferredRemotePath = undefined;
                  if (deferred !== undefined && this.getVal(deferredPath) !== deferred) {
                    slot.value = deferred;
                    this._applyLocal(deferredPath, "value", deferred);
                    this._notify(this._paramSubs, deferredPath, "value", deferred, false);
                  }
                }, delayMs);
              };
              scheduleSettle(Math.max(40, 250 - Math.max(0, elapsed)));
              return;
            }
            slot.deferredRemoteVal = undefined;
            slot.deferredRemotePath = undefined;
            slot.value = value;
          }
        }
        this._applyLocal(path, prop, value);
        this._notify(this._paramSubs, path, prop, value, false);
      }),
      listen("meter-frame", (e) => {
        if (this._switchingDevice) return;
        this.meters = e.payload;
        this._notify(this._meterSubs, this.meters);
      }),
      listen("custom-fn-mode", (e) => {
        seenFnEvent = true;
        this.customFnMode = e.payload || "none";
        this._notify(this._fnModeSubs, this.customFnMode);
      }),
      listen("device-list", (e) => {
        seenDevEvent = true;
        this.devices = Array.isArray(e.payload) ? e.payload : [];
        this._notify(this._deviceSubs, this.devices);
      }),
      listen("backend-info", (e) => {
        if (e.payload && typeof e.payload.active_engine === "string") {
          this.activeEngine = e.payload.active_engine;
        }
      }),
    ]);

    const [status, snap, customFn, uiPrefs, devices, backendInfo] = await Promise.all([
      invoke("get_adm_status").catch(() => false),
      invoke("get_full_state").catch(() => null),
      invoke("get_custom_fn_mode").catch(() => "none"),
      invoke("get_ui_prefs").catch(() => ({})),
      invoke("list_devices").catch(() => []),
      invoke("get_backend_info").catch(() => null),
    ]);
    if (backendInfo && typeof backendInfo.active_engine === "string") {
      this.activeEngine = backendInfo.active_engine;
    }
    if (!seenDevEvent) {
      this.devices = Array.isArray(devices) ? devices : [];
      this._notify(this._deviceSubs, this.devices);
    }

    const loadedPrefs = uiPrefs && typeof uiPrefs === "object" && !Array.isArray(uiPrefs) ? { ...uiPrefs } : {};
    // Merge any prefs saved before the persisted prefs finished loading (never wipe theme/scenes/deviceData)
    const pending = this._pendingPrefs;
    this.uiPrefs = { ...loadedPrefs, ...pending };
    if (
      loadedPrefs.deviceData &&
      typeof loadedPrefs.deviceData === "object" &&
      pending.deviceData &&
      typeof pending.deviceData === "object"
    ) {
      this.uiPrefs.deviceData = { ...loadedPrefs.deviceData, ...pending.deviceData };
    }
    this._prefsLoaded = true;
    this._pendingPrefs = {};
    if (Object.keys(pending).length) {
      invoke("save_ui_prefs", { prefs: { ...this.uiPrefs } }).catch(() => {});
    }
    this._notify(this._prefsSubs, this.uiPrefs);
    if (!seenFnEvent) {
      this.customFnMode = customFn || "none";
      this._notify(this._fnModeSubs, this.customFnMode);
    }
    if (!seenStatusEvent) {
      this.connected = Boolean(status);
      this._notify(this._statusSubs, this.connected);
    }
    if (snap && !seenSnapEvent && this.connected) {
      this._loadSnapshot(snap);
    } else if (!this.root) {
      // Safety net: if backend finished connecting right as WebView mounted, pull snapshot once
      setTimeout(async () => {
        if (this.root) return;
        const [lateStatus, lateSnap] = await Promise.all([
          invoke("get_adm_status").catch(() => false),
          invoke("get_full_state").catch(() => null),
        ]);
        if (lateStatus && lateSnap && !this.root) {
          this.connected = true;
          this._notify(this._statusSubs, this.connected);
          this._loadSnapshot(lateSnap);
        }
      }, 900);
    }
  }

  onUiPrefs(fn) {
    this._prefsSubs.add(fn);
    return () => this._prefsSubs.delete(fn);
  }

  onMixBus(fn) {
    this._mixBusSubs.add(fn);
    return () => this._mixBusSubs.delete(fn);
  }

  onDevices(fn) {
    this._deviceSubs.add(fn);
    return () => this._deviceSubs.delete(fn);
  }

  async selectDevice(deviceId) {
    if (!deviceId || this._switchingDevice) return;
    this._switchingDevice = true;
    clearTimeout(this._switchTimer);
    this._switchTimer = setTimeout(() => {
      this._switchingDevice = false;
      this._switchTimer = null;
    }, 4000);
    try {
      await this.flushPendingParams();
      this._lastSent.forEach((s) => this._clearSlotTimers(s));
      this._lastSent.clear();
      this.activeMixBus = 0;
      this.uiPrefs.mixerBus = 0;
      this._notify(this._mixBusSubs, 0);
      await invoke("select_device", { deviceId });
    } catch {
      this._switchingDevice = false;
      clearTimeout(this._switchTimer);
      this._switchTimer = null;
    }
  }

  async setDeviceNickname(deviceId, nickname) {
    if (!deviceId) return;
    const updated = await invoke("set_device_nickname", { deviceId, nickname }).catch(() => null);
    if (Array.isArray(updated)) {
      this.devices = updated;
      this._notify(this._deviceSubs, this.devices);
    }
  }

  getActiveDeviceEntry() {
    return this.devices.find((d) => d.active) || null;
  }

  setActiveMixBus(busIdx) {
    if (!Number.isInteger(busIdx) || busIdx < 0 || busIdx > 3) return;
    if (this.activeMixBus === busIdx) return;
    this.activeMixBus = busIdx;
    this._notify(this._mixBusSubs, busIdx);
  }

  isPrefsLoaded() {
    return this._prefsLoaded;
  }

  getUiPref(key, fallback) {
    return this.uiPrefs[key] !== undefined ? this.uiPrefs[key] : fallback;
  }

  _drainPrefsSaveResolvers() {
    const resolvers = this._prefsSaveResolvers;
    this._prefsSaveResolvers = [];
    for (const r of resolvers) {
      try { r(); } catch {}
    }
  }

  saveUiPref(key, value) {
    const isPrimitive = value === null || typeof value !== "object";
    if (isPrimitive && this.uiPrefs[key] === value) return Promise.resolve();
    const stored = isPrimitive ? value : Array.isArray(value) ? [...value] : { ...value };
    this.uiPrefs[key] = stored;
    if (!this._prefsLoaded) {
      this._pendingPrefs[key] = stored;
      return Promise.resolve();
    }
    this._notify(this._prefsSubs, this.uiPrefs);
    if (this._prefsSaveTimer) clearTimeout(this._prefsSaveTimer);
    return new Promise((resolve) => {
      this._prefsSaveResolvers.push(resolve);
      this._prefsSaveTimer = setTimeout(() => {
        this._prefsSaveTimer = null;
        invoke("save_ui_prefs", { prefs: { ...this.uiPrefs } })
          .catch(() => {})
          .finally(() => this._drainPrefsSaveResolvers());
      }, 60);
    });
  }

  async flushPendingParams() {
    if (this._prefsSaveTimer) {
      clearTimeout(this._prefsSaveTimer);
      this._prefsSaveTimer = null;
      await invoke("save_ui_prefs", { prefs: { ...this.uiPrefs } })
        .catch(() => {})
        .finally(() => this._drainPrefsSaveResolvers());
    }
    const sends = [];
    this._lastSent.forEach((slot) => {
      if (slot.timer) {
        clearTimeout(slot.timer);
        slot.timer = null;
      }
      const runSlot = async () => {
        if (slot.inFlightPromise) {
          await slot.inFlightPromise.catch(() => {});
        }
        if (slot.pendingVal !== undefined && slot.pendingVal !== slot.value) {
          const valToSend = slot.pendingVal;
          const pToSend = slot.pendingPath;
          slot.pendingVal = undefined;
          slot.value = valToSend;
          slot.ts = performance.now();
          slot.inFlight = true;
          const p = invoke("set_param", { path: pToSend, value: valToSend })
            .catch(() => {
              if (slot.value === valToSend) slot.value = undefined;
            })
            .finally(() => {
              slot.inFlight = false;
              if (slot.inFlightPromise === p) slot.inFlightPromise = null;
            });
          slot.inFlightPromise = p;
          await p;
        }
      };
      if (slot.inFlightPromise || (slot.pendingVal !== undefined && slot.pendingVal !== slot.value)) {
        sends.push(runSlot());
      }
    });
    if (sends.length) await Promise.all(sends);
  }

  onCustomFnMode(fn) {
    this._fnModeSubs.add(fn);
    return () => this._fnModeSubs.delete(fn);
  }

  async setCustomFnMode(mode) {
    if (this._switchingDevice) return;
    this.customFnMode = mode;
    this._notify(this._fnModeSubs, this.customFnMode);
    await invoke("set_custom_fn_mode", { mode }).catch(() => {});
  }

  onStatus(fn) {
    this._statusSubs.add(fn);
    return () => this._statusSubs.delete(fn);
  }

  onSnapshot(fn) {
    this._snapshotSubs.add(fn);
    return () => this._snapshotSubs.delete(fn);
  }

  onParam(fn) {
    this._paramSubs.add(fn);
    return () => this._paramSubs.delete(fn);
  }

  onMeters(fn) {
    this._meterSubs.add(fn);
    return () => this._meterSubs.delete(fn);
  }

  _clearState() {
    this._switchingDevice = false;
    clearTimeout(this._switchTimer);
    this._switchTimer = null;
    this._lastSent.forEach((s) => this._clearSlotTimers(s));
    this._lastSent.clear();
    this.meters = this._silentMeters();
    this.root = null;
    this.devicePath = null;
    this.paths = {};
    this.vmMap.clear();
    this._notify(this._meterSubs, this.meters);
    this._notify(this._snapshotSubs, this);
  }

  _loadSnapshot(snap) {
    if (!snap || !snap.root || !snap.devicePath) return;
    const prevDevId = this.root ? this.getDeviceId() : null;
    const wasSwitching = this._switchingDevice;
    this._switchingDevice = false;
    clearTimeout(this._switchTimer);
    this._switchTimer = null;
    this._lastSent.forEach((s) => this._clearSlotTimers(s));
    this._lastSent.clear();
    this.root = snap.root;
    this.devicePath = snap.devicePath;
    this._indexVMs();
    this._resolveKnownPaths();
    const nextDevId = this.getDeviceId();
    if (!prevDevId || wasSwitching || prevDevId !== nextDevId) {
      this.meters = this._silentMeters();
      this._notify(this._meterSubs, this.meters);
    }
    this._notify(this._snapshotSubs, this);
  }

  _applyLocal(path, prop, value) {
    if (prop === "__proto__" || prop === "constructor" || prop === "prototype") return;
    const node = this.getNode(path);
    if (node && node.props) {
      node.props[prop] = value;
    }
  }

  getNode(path) {
    if (!this.root || !Array.isArray(path)) return null;
    let cur = this.root;
    for (const idx of path) {
      if (!Array.isArray(cur.children) || !Number.isInteger(idx) || idx < 0 || idx >= cur.children.length) {
        return null;
      }
      cur = cur.children[idx];
    }
    return cur;
  }

  getVal(path, fallback = null) {
    const node = this.getNode(path);
    if (!node || !node.props || node.props.value === undefined || node.props.value === null) {
      return fallback;
    }
    return node.props.value;
  }

  isEditable(path) {
    const node = this.getNode(path);
    if (!node || !node.props) return false;
    return node.props.editable !== false;
  }

  getVm(path) {
    const node = this.getNode(path);
    if (!node || !node.props || node.props.key == null) return null;
    return this.vmMap.get(node.props.key) || null;
  }

  getOptionLabel(path, fallback = "") {
    const val = this.getVal(path);
    const vm = this.getVm(path);
    if (vm && vm.options) {
      const hit = vm.options.find((o) => o.value === val);
      if (hit && hit.name) return hit.name;
    }
    return val != null ? String(val) : fallback;
  }

  findChildPath(parentPath, predicate) {
    const parent = this.getNode(parentPath);
    if (!parent || !parent.children) return null;
    const idx = parent.children.findIndex(predicate);
    if (idx === -1) return null;
    return [...parentPath, idx];
  }

  findParamPath(parentPath, paramName) {
    return this.findChildPath(
      parentPath,
      (c) => c.tag === "param" && c.props && c.props.name === paramName
    );
  }

  _indexVMs() {
    this.vmMap.clear();
    const vmsPath = this.findChildPath(this.devicePath, (c) => c.tag === "VMs");
    const vmsNode = this.getNode(vmsPath);
    if (!vmsNode || !vmsNode.children) return;
    for (const vm of vmsNode.children) {
      const id = vm.props?.vmId;
      if (id == null) continue;
      const type = vm.props.type;
      const valType = vm.props.valType;
      if (type === "lookup") {
        const options = (vm.children || []).map((c) => ({
          value: c.props?.value,
          name: c.props?.name ?? String(c.props?.value ?? ""),
        }));
        this.vmMap.set(id, { type, valType, options });
      } else if (type === "range") {
        const r = vm.children?.[0]?.props || {};
        this.vmMap.set(id, { type, valType, range: r });
      }
    }
  }

  _resolveKnownPaths() {
    const p = {};
    const statePath = this.findChildPath(this.devicePath, (c) => c.tag === "State");
    if (!statePath) {
      this.paths = p;
      return;
    }
    p.device = this.devicePath;
    p.state = statePath;

    const sys = this.findChildPath(statePath, (c) => c.tag === "System");
    const dig = this.findChildPath(statePath, (c) => c.tag === "DigitalInputs");
    const inputs = this.findChildPath(statePath, (c) => c.tag === "Inputs");
    const mc = this.findChildPath(statePath, (c) => c.tag === "MonitorControl");
    const routers = this.findChildPath(statePath, (c) => c.tag === "Routers");
    const mixer = this.findChildPath(statePath, (c) => c.tag === "Mixer");
    const outputs = this.findChildPath(statePath, (c) => c.tag === "Outputs");

    p.system = sys;
    p.digitalInputs = dig;
    p.inputs = inputs;
    p.monitorControl = mc;
    p.routers = routers;
    p.mixer = mixer;
    p.outputs = outputs;

    if (sys) {
      p.sampleRate = this.findParamPath(sys, "SR");
      p.bufferSize = this.findParamPath(sys, "BufferSize");
      p.fnKeyMode = this.findParamPath(sys, "FnKeyModeSt");
      p.globalMute = this.findParamPath(sys, "Mute");
      p.fpMtrSrc = this.findParamPath(sys, "FpMtrSrc");
      const clks = this.findChildPath(sys, (c) => c.tag === "ClockSources");
      if (clks) {
        p.clockSource = this.findParamPath(clks, "CurClkSrc");
      }
    }

    if (mc) {
      p.mainVol = this.findParamPath(mc, "Vol");
      p.refVol = this.findParamPath(mc, "RefVol");
      p.setToRef = this.findParamPath(mc, "SetToRef");
      p.volRecall = this.findParamPath(mc, "VolRecall");
      p.dimAtten = this.findParamPath(mc, "DimAtten");
      p.mainMute = this.findParamPath(mc, "Mute");
      p.mono = this.findParamPath(mc, "mono");
      p.midSide = this.findParamPath(mc, "midSide");
      p.dim = this.findParamPath(mc, "Dim");
      p.talkback = this.findParamPath(mc, "Tlkbck");
      p.talkbackSrc = this.findParamPath(mc, "intTlkBckSrc");
      p.monoChnl = this.findParamPath(mc, "MonoChnl");
      p.mainSrc = this.findParamPath(mc, "Src");

      const hp1 = this.findChildPath(mc, (c) => c.tag === "Channel" && c.props?.name === "HP1");
      if (hp1) {
        p.hp1 = hp1;
        p.hp1Src = this.findParamPath(hp1, "Src");
        p.hp1Vol = this.findParamPath(hp1, "Vol");
        p.hp1Mute = this.findParamPath(hp1, "Mute");
      }

      const rc = this.findChildPath(mc, (c) => c.tag === "RoomCorrection");
      if (rc) {
        p.roomCorr = rc;
        p.roomByps = this.findParamPath(rc, "byps");
        p.roomMainByps = this.findParamPath(rc, "MainByps");
        p.roomAltByps = this.findParamPath(rc, "AltByps");
      }
    }

    if (routers) {
      const outRouter = this.findChildPath(
        routers,
        (c) => c.tag === "Router" && c.props?.name === "Output Router"
      );
      if (outRouter) {
        p.outputRouter = outRouter;
        p.speakerSel = this.findParamPath(outRouter, "Src"); // 0 = MAIN, 1 = ALT
      }
      const lbRouter = this.findChildPath(
        routers,
        (c) => c.tag === "Router" && c.props?.name === "Loopback Router"
      );
      if (lbRouter) {
        p.loopbackRouter = lbRouter;
      }
    }

    this.paths = p;
  }

  getDeviceName() {
    const dev = this.getNode(this.devicePath);
    return dev?.props?.name || "";
  }

  getDeviceId() {
    const dev = this.getNode(this.devicePath);
    return dev?.props?.deviceId || dev?.props?.serial || this.getDeviceName() || "default";
  }

  // Dynamically inspects the live Audient ValueTree to support iD1, iD2, iD2+, iD4, iD14, iD24, iD44, etc.
  getDeviceTopology() {
    const fullName = this.getDeviceName();
    const shortName = fullName.replace(/^Audient\s+/i, "").replace(/\s+MK(?:\d+|[IVX]+)$/i, "").trim() || "iD2";

    const inputChannels = [];
    let analogCount = 0;
    let digitalCount = 0;

    if (this.paths.inputs) {
      const inputsNode = this.getNode(this.paths.inputs);
      if (inputsNode?.children) {
        const chEntries = [];
        inputsNode.children.forEach((c, idx) => {
          if (c.tag === "Channel") {
            const chPath = [...this.paths.inputs, idx];
            const chIdx = typeof c.props?.index === "number" ? c.props.index : chEntries.length;
            const rawName = String(c.props?.name || "");
            const hasPreamp = Boolean(
              this.findParamPath(chPath, "G") ||
                this.findParamPath(chPath, "48V") ||
                (!this.paths.digitalInputs && !/dig|adat|spdif/i.test(rawName))
            );
            chEntries.push({ chIdx, hasPreamp, name: rawName });
          }
        });
        chEntries.sort((a, b) => a.chIdx - b.chIdx);
        for (const entry of chEntries) {
          if (entry.hasPreamp) {
            analogCount++;
            inputChannels.push({
              index: entry.chIdx,
              isAnalog: true,
              num: analogCount,
              label: `MIC ${analogCount}`,
              longLabel: analogCount === 1 ? "MIC / LINE / INST 1" : `MIC / LINE ${analogCount}`,
            });
          } else {
            digitalCount++;
            inputChannels.push({
              index: entry.chIdx,
              isAnalog: false,
              num: digitalCount,
              label: `DIG ${digitalCount}`,
              longLabel: `DIG ${digitalCount}`,
            });
          }
        }
      }
    }

    // Fallback defaults before ADM connects
    if (inputChannels.length === 0) {
      analogCount = 2;
      digitalCount = 8;
      for (let i = 0; i < 2; i++) {
        inputChannels.push({ index: i, isAnalog: true, num: i + 1, label: `MIC ${i + 1}`, longLabel: i === 0 ? "MIC / LINE / INST 1" : `MIC / LINE ${i + 1}` });
      }
      for (let i = 0; i < 8; i++) {
        inputChannels.push({ index: 2 + i, isAnalog: false, num: i + 1, label: `DIG ${i + 1}`, longLabel: `DIG ${i + 1}` });
      }
    }

    const analogChs = inputChannels.filter((c) => c.isAnalog);
    const digitalChs = inputChannels.filter((c) => !c.isAnalog);
    const analogPairs = Math.ceil(analogCount / 2);
    const digitalPairs = Math.ceil(digitalCount / 2);
    const pairs = [];
    let totalMixPairs = analogPairs + digitalPairs + 4; // default: analog + dig + 3 host + 1 reverb
    let bus0Pairs = null;
    let hasReverbEngine = false;

    if (this.paths.mixer) {
      const bus0Node = this.getNode([...this.paths.mixer, 0]);
      if (bus0Node?.children) {
        bus0Pairs = bus0Node.children.filter((c) => c.tag === "Pair");
        if (bus0Pairs.length > 0) totalMixPairs = bus0Pairs.length;
      }
      const bus3Path = [...this.paths.mixer, 3];
      hasReverbEngine = Boolean(this.findParamPath(bus3Path, "Decay"));
    }

    let reverbPairIdx = -1;
    let hostIdx = 0;
    let digCursor = 0;
    let anaCursor = 0;
    let chNumCursor = 1;

    for (let pIdx = 0; pIdx < totalMixPairs; pIdx++) {
      const pairNode = bus0Pairs?.[pIdx];
      const ch0Name = pairNode?.children?.find((c) => c.tag === "Channel")?.props?.name || "";
      const looksReverb = bus0Pairs
        ? /reverb|fx/i.test(ch0Name) || (hasReverbEngine && pIdx === totalMixPairs - 1 && !ch0Name)
        : pIdx === totalMixPairs - 1 && totalMixPairs > analogPairs + digitalPairs + 1;

      if (pIdx < analogPairs) {
        const i0 = analogChs[anaCursor]?.index ?? anaCursor;
        const hasSecond = anaCursor + 1 < analogCount;
        const i1 = hasSecond ? (analogChs[anaCursor + 1]?.index ?? null) : null;
        const nums = hasSecond ? [chNumCursor, chNumCursor + 1] : [chNumCursor, null];
        chNumCursor += hasSecond ? 2 : 1;
        pairs.push({
          pairIdx: pIdx,
          nums,
          group: "analogue",
          base: anaCursor,
          isDig: false,
          isAnalog: true,
          isReverb: false,
          accent: "accent-mic",
          tag: `${shortName} · IN`,
          tags: [String(anaCursor + 1), hasSecond ? String(anaCursor + 2) : ""],
          inputChs: [i0, i1],
        });
        anaCursor += 2;
      } else if (pIdx < analogPairs + digitalPairs) {
        const i0 = digitalChs[digCursor]?.index ?? (analogCount + digCursor);
        const hasSecond = digCursor + 1 < digitalCount;
        const i1 = hasSecond ? (digitalChs[digCursor + 1]?.index ?? null) : null;
        const nums = hasSecond ? [chNumCursor, chNumCursor + 1] : [chNumCursor, null];
        chNumCursor += hasSecond ? 2 : 1;
        pairs.push({
          pairIdx: pIdx,
          nums,
          group: "digital",
          base: digCursor,
          isDig: true,
          isAnalog: false,
          isReverb: false,
          accent: "accent-dig",
          tag: `${shortName} · DIG`,
          tags: [String(digCursor + 1), hasSecond ? String(digCursor + 2) : ""],
          inputChs: [i0, i1],
        });
        digCursor += 2;
      } else if (looksReverb) {
        const nums = [chNumCursor, chNumCursor + 1];
        chNumCursor += 2;
        reverbPairIdx = pIdx;
        pairs.push({
          pairIdx: pIdx,
          nums,
          group: "reverb",
          base: 0,
          isDig: false,
          isAnalog: false,
          isReverb: true,
          accent: "accent-rev",
          tag: `${shortName} · FX`,
          tags: ["L", "R"],
          inputChs: null,
        });
      } else {
        const nums = [chNumCursor, chNumCursor + 1];
        chNumCursor += 2;
        pairs.push({
          pairIdx: pIdx,
          nums,
          group: "host",
          base: hostIdx,
          isDig: false,
          isAnalog: false,
          isReverb: false,
          accent: "accent-out",
          tag: `${shortName} · VIRT`,
          tags: [String(hostIdx + 1), String(hostIdx + 2)],
          inputChs: null,
        });
        hostIdx += 2;
      }
    }

    const reverbChannelId = -1;

    return {
      fullName,
      shortName,
      analogCount,
      digitalCount,
      hasDigital: digitalCount > 0,
      inputChannels,
      pairs,
      reverbPairIdx,
      reverbChannelId,
    };
  }

  _coerceParamValue(path, raw) {
    if (raw === undefined) return undefined;
    if (typeof raw === "number" && !Number.isFinite(raw)) return undefined;
    const prev = this.getVal(path);
    const vm = this.getVm(path);
    if (vm?.valType === "int") {
      const n = typeof raw === "boolean" ? (raw ? 1 : 0) : Number(raw);
      return Number.isFinite(n) ? Math.round(n) : undefined;
    }
    if (vm?.valType === "float" || vm?.valType === "double" || typeof prev === "number") {
      if (typeof raw === "boolean") return raw ? 1 : 0;
      const n = Number(raw);
      if (!Number.isFinite(n)) return undefined;
      return Number.isInteger(prev) && vm?.options ? Math.round(n) : n;
    }
    return raw;
  }

  _pumpSlot(slot) {
    if (slot.inFlight || slot.timer) return;
    if (slot.pendingVal === undefined || slot.pendingVal === slot.value) {
      slot.pendingVal = undefined;
      return;
    }
    const elapsed = performance.now() - slot.ts;
    if (elapsed < 16) {
      slot.timer = setTimeout(() => {
        slot.timer = null;
        this._pumpSlot(slot);
      }, Math.max(4, 16 - elapsed));
      return;
    }
    const valToSend = slot.pendingVal;
    const pToSend = slot.pendingPath;
    slot.pendingVal = undefined;
    slot.value = valToSend;
    slot.ts = performance.now();
    slot.inFlight = true;
    const req = invoke("set_param", { path: pToSend, value: valToSend })
      .catch(() => {
        if (slot.value === valToSend) slot.value = undefined;
      })
      .finally(() => {
        slot.inFlight = false;
        if (slot.inFlightPromise === req) slot.inFlightPromise = null;
        if (slot.pendingVal !== undefined) {
          this._pumpSlot(slot);
        }
      });
    slot.inFlightPromise = req;
  }

  async setParam(path, rawValue, opts = null) {
    if (!path || this._switchingDevice) return;
    const value = this._coerceParamValue(path, rawValue);
    if (value === undefined) return;
    const k = pathKey(path);
    const prevLocal = this.getVal(path);
    this._applyLocal(path, "value", value);
    if (prevLocal !== value && !(opts && opts.silent)) {
      this._notify(this._paramSubs, path, "value", value, true);
    }

    // Deduplicate, coalesce (~16ms / 60Hz), and serialize IPC calls per path so out-of-order
    // async tasks never overwrite the final slider drag position.
    const now = performance.now();
    let slot = this._lastSent.get(k);
    if (!slot) {
      slot = {
        value: undefined,
        ts: 0,
        lastLocalEditMs: 0,
        timer: null,
        settleTimer: null,
        deferredRemoteVal: undefined,
        inFlight: false,
        pendingVal: undefined,
        pendingPath: path,
      };
      this._lastSent.set(k, slot);
    }
    slot.lastLocalEditMs = now;
    slot.deferredRemoteVal = undefined;

    if (slot.value === value && slot.pendingVal === undefined && !slot.timer && !slot.inFlight) {
      return;
    }

    slot.pendingVal = value;
    slot.pendingPath = path;
    this._pumpSlot(slot);
  }

  async toggleParam(path) {
    if (!path) return;
    const cur = this.getVal(path, 0);
    await this.setParam(path, cur ? 0 : 1);
  }
}

export const store = new AdmClientStore();
