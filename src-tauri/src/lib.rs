mod direct_usb;
mod valuetree;

use direct_usb::{
    build_direct_context_for_device, collect_mixer_relatch_targets, is_driver_dll_available,
    is_fatal_ep0_status, load_boot_state, poll_hardware_events, poll_hardware_meters,
    poll_watched_front_panel, read_hardware_serial, relatch_mixer_slice, save_boot_state,
    write_fn_key_mode, write_param_batch_to_hardware, BackendInfo, BackendMode, DirectUsbSettings,
    TusbApi, UsbDeviceInfo,
};
use mdns_sd::{ServiceDaemon, ServiceEvent};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, LogicalSize, Manager, PhysicalPosition, Position, Size, State};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::{mpsc, watch, Mutex};
use tokio::time::Instant;
use valuetree::{
    apply_sync_change, encode_property_change, extract_frames, parse_diff_frame,
    parse_full_sync_frame, parse_meter_packet, JuceVar, MeterFrame, ParamChangeEvent, SyncChange,
    ValueTreeNode,
};

const HANDSHAKE: [u8; 90] = [
    0x08, 0x27, 0x00, 0x00, 0x52, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x4a, 0x00, 0x00, 0x27, 0x08,
    0x64, 0x00, 0x00, 0x00, 0x01, 0x64, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xd2, 0xaf, 0x00, 0x00, 0xfa, 0x86, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x6e, 0xc9, 0x04, 0x54,
    0x83, 0x76, 0x00, 0x00, 0x00, 0x13, 0x41, 0x75, 0x64, 0x69, 0x65, 0x6e, 0x74, 0x20, 0x69, 0x44,
    0x20, 0x43, 0x6f, 0x6e, 0x74, 0x72, 0x6f, 0x6c, 0x00, 0x00,
];

const DEFAULT_HP1_VOL_PATH: [usize; 6] = [0, 1, 3, 3, 16, 1];
static CONFIG_SAVE_GEN: AtomicU64 = AtomicU64::new(0);

fn schedule_debounced_config_save(store: Arc<Mutex<AdmStore>>) {
    let gen = CONFIG_SAVE_GEN.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_millis(350)).await;
        if CONFIG_SAVE_GEN.load(Ordering::Relaxed) != gen {
            return;
        }
        let mut st = store.lock().await;
        if CONFIG_SAVE_GEN.load(Ordering::Relaxed) == gen {
            st.save_current_config();
        }
    });
}

#[derive(Debug, Clone)]
struct OutboundPropertyChange {
    path: Vec<usize>,
    prop: String,
    value: JuceVar,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct StateSnapshot {
    device_path: Vec<usize>,
    root: serde_json::Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum CustomFnMode {
    None,
    MuteMics,
    MuteMic1,
    MuteMic2,
    MuteHeadphones,
    SwapSpkHp,
    MidSide,
    RefLevel,
    GlobalMute,
    BypassDsp,
    ToggleScene1,
    ToggleScene2,
    ToggleScene3,
    ToggleScene4,
}

impl Default for CustomFnMode {
    fn default() -> Self {
        Self::None
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct SavedWindowBounds {
    x: Option<i32>,
    y: Option<i32>,
    width: Option<u32>,
    height: Option<u32>,
    maximized: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct SavedWindowLayout {
    mode: Option<String>,
    full: SavedWindowBounds,
    compact: SavedWindowBounds,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct DeviceProfileConfig {
    direct_usb: DirectUsbSettings,
    custom_fn_mode: CustomFnMode,
    nickname: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    saved_session_tree: Option<ValueTreeNode>,
}

fn compact_tree_for_persistence(tree: &ValueTreeNode) -> ValueTreeNode {
    let mut clone = tree.clone();
    if let Some(dev) = clone.get_path_mut(&[0, 0]) {
        for child in &mut dev.children {
            if child.tag == "VMs" {
                child.children.clear();
            }
        }
    }
    clone
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct DeviceListEntry {
    id: String,
    model: String,
    nickname: String,
    display_name: String,
    engine: String,
    active: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct PersistedConfig {
    backend_mode: BackendMode,
    custom_fn_mode: CustomFnMode,
    fn_key_mode: Option<i32>,
    sample_rate: Option<i32>,
    buffer_size: Option<i32>,
    clock_source: Option<i32>,
    direct_usb: DirectUsbSettings,
    selected_device_id: Option<String>,
    devices: BTreeMap<String, DeviceProfileConfig>,
    ui_prefs: serde_json::Value,
    window_layout: SavedWindowLayout,
}

fn load_config(path: &Option<PathBuf>) -> PersistedConfig {
    let Some(p) = path else {
        return PersistedConfig::default();
    };
    if let Some(cfg) = std::fs::read_to_string(p)
        .ok()
        .filter(|s| !s.trim().is_empty())
        .and_then(|s| serde_json::from_str(&s).ok())
    {
        return cfg;
    }
    let bak = p.with_extension("json.bak");
    std::fs::read_to_string(&bak)
        .ok()
        .filter(|s| !s.trim().is_empty())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_config(path: &Option<PathBuf>, cfg: &PersistedConfig) {
    use std::io::Write;
    let Some(p) = path else { return };
    if let Some(parent) = p.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let Ok(json) = serde_json::to_string_pretty(cfg) else {
        return;
    };
    let tmp = p.with_extension("json.tmp");
    let bak = p.with_extension("json.bak");
    let wrote_ok = (|| -> std::io::Result<()> {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(json.as_bytes())?;
        f.sync_all()?;
        Ok(())
    })()
    .is_ok();

    if !wrote_ok {
        let _ = std::fs::remove_file(&tmp);
        return;
    }
    if p.exists() {
        let _ = std::fs::copy(p, &bak);
    }
    for attempt in 0..4 {
        if std::fs::rename(&tmp, p).is_ok() {
            return;
        }
        if attempt < 3 {
            std::thread::sleep(Duration::from_millis(15));
        }
    }
    if !p.exists() {
        let _ = std::fs::write(p, json);
    }
    let _ = std::fs::remove_file(&tmp);
}

fn find_child_idx(node: &ValueTreeNode, pred: impl Fn(&ValueTreeNode) -> bool) -> Option<usize> {
    node.children.iter().position(pred)
}

fn find_param_path(root: &ValueTreeNode, parent: &[usize], name: &str) -> Option<Vec<usize>> {
    let node = root.get_path(parent)?;
    let idx = find_child_idx(node, |c| {
        c.tag == "param" && c.props.get("name").and_then(|v| v.as_str()) == Some(name)
    })?;
    let mut p = parent.to_vec();
    p.push(idx);
    Some(p)
}

struct AdmStore {
    connected: bool,
    root: Option<ValueTreeNode>,
    device_path: Option<Vec<usize>>,
    vm_types: BTreeMap<i64, String>,
    hp1_vol_path: Vec<usize>,
    sr_path: Option<Vec<usize>>,
    buf_path: Option<Vec<usize>>,
    clk_path: Option<Vec<usize>>,
    fn_mode_path: Option<Vec<usize>>,
    fn_active_path: Option<Vec<usize>>,
    talkback_path: Option<Vec<usize>>,
    tb_src_path: Option<Vec<usize>>,
    vol_recall_path: Option<Vec<usize>>,
    mono_chnl_path: Option<Vec<usize>>,
    dim_atten_path: Option<Vec<usize>>,
    ref_vol_path: Option<Vec<usize>>,
    opt_mode_path: Option<Vec<usize>>,
    show_trim_path: Option<Vec<usize>>,
    room_byps_path: Option<Vec<usize>>,
    mic1_mute_path: Option<Vec<usize>>,
    mic2_mute_path: Option<Vec<usize>>,
    mic_mute_paths: Vec<Vec<usize>>,
    hp1_mute_path: Option<Vec<usize>>,
    main_mute_path: Option<Vec<usize>>,
    main_vol_path: Option<Vec<usize>>,
    dim_path: Option<Vec<usize>>,
    mono_path: Option<Vec<usize>>,
    speaker_sel_path: Option<Vec<usize>>,
    mid_side_path: Option<Vec<usize>>,
    global_mute_path: Option<Vec<usize>>,
    dsp_bypass_paths: Vec<Vec<usize>>,
    prev_main_vol_before_ref: Option<f64>,
    last_fn_active: Option<bool>,
    last_fn_scene_trigger: Option<std::time::Instant>,
    /// Per-device last live Direct USB trees stashed on unplug so a hot-plug can restore the session
    last_direct_trees: HashMap<String, ValueTreeNode>,
    active_device_id: String,
    pending_switch_id: Option<String>,
    available_devices: Vec<UsbDeviceInfo>,
    custom_fn_mode: CustomFnMode,
    config: PersistedConfig,
    startup_restored: bool,
    config_path: Option<PathBuf>,
    current_db: f64,
}

impl AdmStore {
    fn new(config_path: Option<PathBuf>) -> Self {
        let mut cfg = load_config(&config_path);
        let active_device_id = cfg.selected_device_id.clone().unwrap_or_default();
        if !active_device_id.is_empty() {
            if let Some(existing) = cfg.devices.get(&active_device_id).cloned() {
                cfg.direct_usb = existing.direct_usb;
                cfg.custom_fn_mode = existing.custom_fn_mode;
            }
        }
        let custom_fn_mode = cfg.custom_fn_mode;
        let prev_ref = cfg.direct_usb.prev_main_vol_before_ref;
        Self {
            connected: false,
            root: None,
            device_path: None,
            vm_types: BTreeMap::new(),
            hp1_vol_path: DEFAULT_HP1_VOL_PATH.to_vec(),
            sr_path: None,
            buf_path: None,
            clk_path: None,
            fn_mode_path: None,
            fn_active_path: None,
            talkback_path: None,
            tb_src_path: None,
            vol_recall_path: None,
            mono_chnl_path: None,
            dim_atten_path: None,
            ref_vol_path: None,
            opt_mode_path: None,
            show_trim_path: None,
            room_byps_path: None,
            mic1_mute_path: None,
            mic2_mute_path: None,
            mic_mute_paths: Vec::new(),
            hp1_mute_path: None,
            main_mute_path: None,
            main_vol_path: None,
            dim_path: None,
            mono_path: None,
            speaker_sel_path: None,
            mid_side_path: None,
            global_mute_path: None,
            dsp_bypass_paths: Vec::new(),
            prev_main_vol_before_ref: prev_ref,
            last_fn_active: None,
            last_fn_scene_trigger: None,
            last_direct_trees: HashMap::new(),
            active_device_id,
            pending_switch_id: None,
            available_devices: Vec::new(),
            custom_fn_mode,
            config: cfg,
            startup_restored: false,
            config_path,
            current_db: -35.0,
        }
    }

    fn save_current_config(&mut self) {
        CONFIG_SAVE_GEN.fetch_add(1, Ordering::Relaxed);
        self.config.direct_usb.prev_main_vol_before_ref = self.prev_main_vol_before_ref;
        if !self.active_device_id.is_empty() {
            let saved_tree = if self.config.backend_mode == BackendMode::DirectUsb {
                self.root.as_ref().map(compact_tree_for_persistence)
            } else {
                None
            };
            let entry = self
                .config
                .devices
                .entry(self.active_device_id.clone())
                .or_default();
            entry.direct_usb = self.config.direct_usb.clone();
            entry.custom_fn_mode = self.custom_fn_mode;
            if let Some(t) = saved_tree {
                entry.saved_session_tree = Some(t);
            }
        }
        save_config(&self.config_path, &self.config);
    }

    fn active_saved_session_tree(&self) -> Option<ValueTreeNode> {
        if self.active_device_id.is_empty() {
            return None;
        }
        self.config
            .devices
            .get(&self.active_device_id)
            .and_then(|e| e.saved_session_tree.clone())
    }

    fn switch_active_device_profile(&mut self, device_id: &str) {
        if device_id.is_empty() {
            return;
        }
        // Already on this device's profile: sync in-place without clobbering unsaved
        // in-memory mixer_vols / mixer_pans / comp_blend.
        if self.active_device_id == device_id && self.config.devices.contains_key(device_id) {
            self.config.selected_device_id = Some(device_id.to_string());
            self.last_fn_active = None;
            self.save_current_config();
            return;
        }
        // Save outgoing active device state into its per-device profile slot
        if !self.active_device_id.is_empty() && self.active_device_id != device_id {
            self.config.direct_usb.prev_main_vol_before_ref = self.prev_main_vol_before_ref;
            let saved_tree = if self.config.backend_mode == BackendMode::DirectUsb {
                self.root.as_ref().map(compact_tree_for_persistence)
            } else {
                None
            };
            let prev_entry = self
                .config
                .devices
                .entry(self.active_device_id.clone())
                .or_default();
            prev_entry.direct_usb = self.config.direct_usb.clone();
            prev_entry.custom_fn_mode = self.custom_fn_mode;
            if let Some(t) = saved_tree {
                prev_entry.saved_session_tree = Some(t);
            }
        }

        let is_first_migration = self.config.devices.is_empty() && self.config.direct_usb.initialized;
        if let Some(existing) = self.config.devices.get(device_id).cloned() {
            self.config.direct_usb = existing.direct_usb;
            self.custom_fn_mode = existing.custom_fn_mode;
            self.config.custom_fn_mode = existing.custom_fn_mode;
        } else if is_first_migration {
            // Seamlessly migrate legacy single-device config to this device's per-device slot
            let migrated = DeviceProfileConfig {
                direct_usb: self.config.direct_usb.clone(),
                custom_fn_mode: self.custom_fn_mode,
                nickname: String::new(),
                saved_session_tree: None,
            };
            self.config.devices.insert(device_id.to_string(), migrated);
        } else {
            // Brand-new secondary device starts clean without inheriting another model's settings
            self.config.direct_usb = DirectUsbSettings::default();
            self.custom_fn_mode = CustomFnMode::None;
            self.config.custom_fn_mode = CustomFnMode::None;
            self.config
                .devices
                .insert(device_id.to_string(), DeviceProfileConfig::default());
        }

        self.active_device_id = device_id.to_string();
        self.config.selected_device_id = Some(device_id.to_string());
        self.prev_main_vol_before_ref = self.config.direct_usb.prev_main_vol_before_ref;
        self.last_fn_active = None;
        self.save_current_config();
    }

    fn device_list_entries(&self) -> Vec<DeviceListEntry> {
        let mut model_counts: BTreeMap<String, usize> = BTreeMap::new();
        for d in &self.available_devices {
            *model_counts.entry(d.model.clone()).or_insert(0) += 1;
        }
        let mut seen_idx: BTreeMap<String, usize> = BTreeMap::new();
        self.available_devices
            .iter()
            .map(|d| {
                let nick = self
                    .config
                    .devices
                    .get(&d.id)
                    .map(|p| p.nickname.trim().to_string())
                    .unwrap_or_default();
                let count = model_counts.get(&d.model).copied().unwrap_or(1);
                let num = {
                    let c = seen_idx.entry(d.model.clone()).or_insert(0);
                    *c += 1;
                    *c
                };
                let display_name = if !nick.is_empty() {
                    nick.clone()
                } else if count > 1 {
                    format!("{} #{}", d.model, num)
                } else {
                    d.model.clone()
                };
                DeviceListEntry {
                    id: d.id.clone(),
                    model: d.model.clone(),
                    nickname: nick,
                    display_name,
                    engine: d.engine.clone(),
                    active: d.id == self.active_device_id,
                }
            })
            .collect()
    }

    fn record_engine_setting(&mut self, path: &[usize], value: &JuceVar) -> bool {
        // Keep ADM settings owned by ADM and Direct USB settings owned by Direct USB.
        if self.config.backend_mode != BackendMode::DirectUsb || self.pending_switch_id.is_some() {
            return false;
        }
        let mut dirty = false;
        let mut soft_dirty = false;
        if let Some(v) = value.as_i64().map(|n| n as i32) {
            let d = &mut self.config.direct_usb;
            if self.sr_path.as_deref() == Some(path) && d.sample_rate != Some(v) {
                d.sample_rate = Some(v);
                dirty = true;
            } else if self.buf_path.as_deref() == Some(path) && d.buffer_size != v {
                d.buffer_size = v;
                dirty = true;
            } else if self.clk_path.as_deref() == Some(path) && d.clock_source != Some(v) {
                d.clock_source = Some(v);
                dirty = true;
            } else if self.fn_mode_path.as_deref() == Some(path) && d.fn_key_mode != v {
                d.fn_key_mode = v;
                dirty = true;
            } else if self.vol_recall_path.as_deref() == Some(path) && d.vol_recall != v {
                d.vol_recall = v;
                dirty = true;
            } else if self.mono_chnl_path.as_deref() == Some(path) && d.mono_mode != v {
                d.mono_mode = v;
                dirty = true;
            } else if self.tb_src_path.as_deref() == Some(path) && d.talkback_src != v {
                d.talkback_src = v;
                dirty = true;
            } else if self.opt_mode_path.as_deref() == Some(path) && d.opt_mode != v {
                d.opt_mode = v;
                dirty = true;
            } else if self.show_trim_path.as_deref() == Some(path) && d.show_preamp_trim != v {
                d.show_preamp_trim = v;
                dirty = true;
            }
        }
        if let Some(f) = value.as_f64() {
            let d = &mut self.config.direct_usb;
            if self.dim_atten_path.as_deref() == Some(path) && (d.dim_atten - f).abs() > 1e-4 {
                d.dim_atten = f;
                dirty = true;
            } else if self.ref_vol_path.as_deref() == Some(path) && (d.ref_vol - f).abs() > 1e-4 {
                d.ref_vol = f;
                dirty = true;
            } else if self.main_vol_path.as_deref() == Some(path) {
                // If user manually turns Main Volume away from Ref Level while RefLevel is active,
                // clear the stale pre-Ref snapshot so the next Fn press doesn't jump unexpectedly.
                let ref_target = d.ref_vol;
                if self.prev_main_vol_before_ref.is_some() && (f - ref_target).abs() > 0.25 {
                    self.prev_main_vol_before_ref = None;
                    d.prev_main_vol_before_ref = None;
                    soft_dirty = true;
                }
            } else {
                // Any continuous hardware parameter change (Preamp Gain/Trim/HPF/EQ/Comp/RoomTune/Output Vol)
                // should also trigger a debounced session-tree save so PC restarts preserve the full desk.
                soft_dirty = true;
            }
        } else if value.as_i64().is_some() && !dirty {
            soft_dirty = true;
        }

        // Persist software-only mixer/routing/DSP states that hardware registers don't store independently
        // (Bus Master Vol, StereoLink on Mixer/Inputs/Output Router, Mixer Channel Mute + Vol/Pan, EQ Bypass,
        // Polarity, Comp pre-bypass Blend, Reverb, FpMtrSrc, Main Src, Loopback VirtOut).
        enum SoftUpdate {
            FpMtrSrc(i32),
            BusVol(u8, f64),
            ReverbDecay(f64),
            ReverbDamping(f64),
            ReverbBlend(f64),
            MixerLink(String, i32),
            MixerMute(String, i32, Option<f64>, Option<i32>),
            MixerVol(String, f64),
            MixerPan(String, i32),
            OutRouterLink(usize, i32),
            LbVirtOut(i32),
            InputStereoLink(u8, i32),
            EqBypass(u8, i32),
            InputPolarity(u8, i32),
            CompBlend(u8, f64),
            MainSrc(i32),
        }

        let soft_update: Option<SoftUpdate> = (|| {
            let root = self.root.as_ref()?;
            let mut chain: Vec<(&ValueTreeNode, usize)> = Vec::with_capacity(path.len());
            let mut cur = root;
            for &idx in path {
                let next = cur.children.get(idx)?;
                chain.push((next, idx));
                cur = next;
            }
            let state_pos = chain.iter().position(|(n, _)| n.tag == "State")?;
            let rel = &chain[state_pos + 1..];
            if rel.len() < 2 {
                return None;
            }
            let section = rel[0].0.tag.as_str();
            let leaf = rel.last()?.0;
            let param_name = leaf.props.get("name").and_then(|v| v.as_str())?;

            match section {
                "System" => {
                    if rel.len() == 2 && param_name == "FpMtrSrc" {
                        return Some(SoftUpdate::FpMtrSrc(value.as_i64()? as i32));
                    }
                    None
                }
                "Mixer" => {
                    if rel.len() == 3 && rel[1].0.tag == "Mix" {
                        match param_name {
                            "Vol" => return Some(SoftUpdate::BusVol(rel[1].1 as u8, value.as_f64()?)),
                            "Decay" if rel[1].1 == 3 => return Some(SoftUpdate::ReverbDecay(value.as_f64()?)),
                            "Damping" if rel[1].1 == 3 => return Some(SoftUpdate::ReverbDamping(value.as_f64()?)),
                            "Blend" if rel[1].1 == 3 => return Some(SoftUpdate::ReverbBlend(value.as_f64()?)),
                            _ => return None,
                        }
                    }
                    if rel.len() < 4 || rel[1].0.tag != "Mix" || rel[2].0.tag != "Pair" {
                        return None;
                    }
                    let bus = rel[1].1;
                    let pair = rel[2]
                        .0
                        .props
                        .get("index")
                        .and_then(|v| v.as_i64())
                        .map(|n| n as usize)?;
                    if rel.len() == 4 && param_name == "StereoLink" {
                        let v = value.as_i64()? as i32;
                        return Some(SoftUpdate::MixerLink(format!("{bus}:{pair}"), v));
                    }
                    if rel.len() == 5 && rel[3].0.tag == "Channel" {
                        let mix_node = rel[1].0;
                        let pair_child_idx = rel[2].1;
                        let ch_node = rel[3].0;
                        let side = ch_node
                            .props
                            .get("index")
                            .and_then(|v| v.as_i64())
                            .map(|n| n as usize)?;
                        let preceding_chs: usize = mix_node
                            .children
                            .iter()
                            .take(pair_child_idx)
                            .filter(|n| n.tag == "Pair")
                            .map(|p| p.children.iter().filter(|c| c.tag == "Channel").count())
                            .sum();
                        let src = preceding_chs + side;
                        let key = format!("{bus}:{src}");
                        match param_name {
                            "Mute" => {
                                let v = value.as_i64()? as i32;
                                let sib_vol = ch_node
                                    .children
                                    .iter()
                                    .find(|c| c.props.get("name").and_then(|s| s.as_str()) == Some("Vol"))
                                    .and_then(|c| c.props.get("value"))
                                    .and_then(|val| val.as_f64());
                                let sib_pan = ch_node
                                    .children
                                    .iter()
                                    .find(|c| c.props.get("name").and_then(|s| s.as_str()) == Some("Pan"))
                                    .and_then(|c| c.props.get("value"))
                                    .and_then(|val| val.as_i64())
                                    .map(|n| n as i32);
                                return Some(SoftUpdate::MixerMute(key, v, sib_vol, sib_pan));
                            }
                            "Vol" => return Some(SoftUpdate::MixerVol(key, value.as_f64()?)),
                            "Pan" => return Some(SoftUpdate::MixerPan(key, value.as_i64()? as i32)),
                            _ => {}
                        }
                    }
                    None
                }
                "Routers" => {
                    if rel.len() < 4 || rel[1].0.tag != "Router" {
                        return None;
                    }
                    let rname = rel[1].0.props.get("name").and_then(|v| v.as_str())?;
                    if rname == "Output Router" && rel[2].0.tag == "Pair" && param_name == "StereoLink" {
                        let pair_idx = rel[2]
                            .0
                            .props
                            .get("index")
                            .and_then(|v| v.as_i64())
                            .map(|n| n as usize)?;
                        return Some(SoftUpdate::OutRouterLink(pair_idx, value.as_i64()? as i32));
                    }
                    if rname == "Loopback Router" && rel[2].0.tag == "Channel" && param_name == "VirtOut" {
                        return Some(SoftUpdate::LbVirtOut(value.as_i64()? as i32));
                    }
                    None
                }
                "Inputs" => {
                    if rel.len() < 3 || rel[1].0.tag != "Channel" {
                        return None;
                    }
                    let ch = rel[1]
                        .0
                        .props
                        .get("index")
                        .and_then(|v| v.as_i64())
                        .map(|n| n as u8)?;
                    if rel.len() == 3 && param_name == "plrty" {
                        return Some(SoftUpdate::InputPolarity(ch, value.as_i64()? as i32));
                    }
                    if rel.len() == 3 && param_name == "StereoLink" {
                        return Some(SoftUpdate::InputStereoLink(ch, value.as_i64()? as i32));
                    }
                    if rel.len() == 4 && rel[2].0.tag == "EQ" && param_name == "eqByps" {
                        return Some(SoftUpdate::EqBypass(ch, value.as_i64()? as i32));
                    }
                    if rel.len() == 4 && rel[2].0.tag == "Compressor" && param_name == "Blend" {
                        return Some(SoftUpdate::CompBlend(ch, value.as_f64()?));
                    }
                    None
                }
                "MonitorControl" => {
                    if rel.len() == 2 && param_name == "Src" {
                        return Some(SoftUpdate::MainSrc(value.as_i64()? as i32));
                    }
                    None
                }
                _ => None,
            }
        })();

        if let Some(upd) = soft_update {
            let d = &mut self.config.direct_usb;
            match upd {
                SoftUpdate::FpMtrSrc(v) => {
                    if d.fp_mtr_src != Some(v) {
                        d.fp_mtr_src = Some(v);
                        dirty = true;
                    }
                }
                SoftUpdate::BusVol(bus, f) => {
                    if d.bus_vols.get(&bus).map(|&cur| (cur - f).abs() > 1e-4).unwrap_or(true) {
                        d.bus_vols.insert(bus, f);
                        soft_dirty = true;
                    }
                }
                SoftUpdate::ReverbDecay(f) => {
                    if d.reverb_decay.map(|cur| (cur - f).abs() > 1e-4).unwrap_or(true) {
                        d.reverb_decay = Some(f);
                        soft_dirty = true;
                    }
                }
                SoftUpdate::ReverbDamping(f) => {
                    if d.reverb_damping.map(|cur| (cur - f).abs() > 1e-2).unwrap_or(true) {
                        d.reverb_damping = Some(f);
                        soft_dirty = true;
                    }
                }
                SoftUpdate::ReverbBlend(f) => {
                    if d.reverb_blend.map(|cur| (cur - f).abs() > 1e-4).unwrap_or(true) {
                        d.reverb_blend = Some(f);
                        soft_dirty = true;
                    }
                }
                SoftUpdate::MixerLink(k, v) => {
                    if d.mixer_links.get(&k).copied() != Some(v) {
                        d.mixer_links.insert(k, v);
                        dirty = true;
                    }
                }
                SoftUpdate::MixerMute(k, v, sib_vol, sib_pan) => {
                    d.mixer_mutes.insert(k.clone(), v);
                    if let Some(sv) = sib_vol {
                        if sv > -127.5 || !d.mixer_vols.contains_key(&k) {
                            d.mixer_vols.insert(k.clone(), sv);
                        }
                    }
                    if let Some(sp) = sib_pan {
                        d.mixer_pans.insert(k, sp);
                    }
                    dirty = true;
                }
                SoftUpdate::MixerVol(k, f) => {
                    if d.mixer_vols.get(&k).map(|&cur| (cur - f).abs() > 1e-4).unwrap_or(true) {
                        d.mixer_vols.insert(k, f);
                        soft_dirty = true;
                    }
                }
                SoftUpdate::MixerPan(k, v) => {
                    if d.mixer_pans.get(&k).copied() != Some(v) {
                        d.mixer_pans.insert(k, v);
                        soft_dirty = true;
                    }
                }
                SoftUpdate::OutRouterLink(idx, v) => {
                    if d.out_router_links.get(&idx).copied() != Some(v) {
                        d.out_router_links.insert(idx, v);
                        dirty = true;
                    }
                }
                SoftUpdate::LbVirtOut(v) => {
                    if d.lb_virt_out != v {
                        d.lb_virt_out = v;
                        dirty = true;
                    }
                }
                SoftUpdate::InputStereoLink(ch, v) => {
                    if d.input_stereo_links.get(&ch).copied() != Some(v) {
                        d.input_stereo_links.insert(ch, v);
                        dirty = true;
                    }
                }
                SoftUpdate::EqBypass(ch, v) => {
                    if d.eq_bypass.get(&ch).copied() != Some(v) {
                        d.eq_bypass.insert(ch, v);
                        dirty = true;
                    }
                }
                SoftUpdate::InputPolarity(ch, v) => {
                    if d.input_polarity.get(&ch).copied() != Some(v) {
                        d.input_polarity.insert(ch, v);
                        dirty = true;
                    }
                }
                SoftUpdate::CompBlend(ch, f) => {
                    if d.comp_blend.get(&ch).map(|&cur| (cur - f).abs() > 1e-4).unwrap_or(true) {
                        d.comp_blend.insert(ch, f);
                        soft_dirty = true;
                    }
                }
                SoftUpdate::MainSrc(v) => {
                    if d.main_src != v {
                        d.main_src = v;
                        dirty = true;
                    }
                }
            }
        }

        if dirty {
            self.config.direct_usb.initialized = true;
            self.save_current_config();
            false
        } else if soft_dirty {
            self.config.direct_usb.initialized = true;
            true
        } else {
            false
        }
    }

    fn sync_mixer_settings_from_tree(&mut self, overwrite: bool) -> bool {
        let Some(dev_path) = self.device_path.as_ref() else {
            return false;
        };
        let Some(root) = self.root.as_ref() else {
            return false;
        };
        let Some(dev_node) = root.get_path(dev_path) else {
            return false;
        };
        let Some(state_node) = dev_node.children.iter().find(|n| n.tag == "State") else {
            return false;
        };
        let Some(mixer_node) = state_node.children.iter().find(|n| n.tag == "Mixer") else {
            return false;
        };

        let d = &mut self.config.direct_usb;
        let mut changed = false;

        for (bus_idx, mix_node) in mixer_node
            .children
            .iter()
            .filter(|n| n.tag == "Mix")
            .enumerate()
        {
            let bus_u8 = bus_idx as u8;
            if let Some(bv) = mix_node
                .children
                .iter()
                .find(|c| c.props.get("name").and_then(|v| v.as_str()) == Some("Vol"))
                .and_then(|c| c.props.get("value"))
                .and_then(|v| v.as_f64())
            {
                if overwrite || !d.bus_vols.contains_key(&bus_u8) {
                    if d.bus_vols
                        .get(&bus_u8)
                        .map(|&cur| (cur - bv).abs() > 1e-4)
                        .unwrap_or(true)
                    {
                        d.bus_vols.insert(bus_u8, bv);
                        changed = true;
                    }
                }
            }

            let mut src_offset: usize = 0;
            for pair_node in mix_node.children.iter().filter(|n| n.tag == "Pair") {
                if let Some(pair_idx) = pair_node
                    .props
                    .get("index")
                    .and_then(|v| v.as_i64())
                    .map(|n| n as usize)
                {
                    if let Some(link) = pair_node
                        .children
                        .iter()
                        .find(|c| c.props.get("name").and_then(|v| v.as_str()) == Some("StereoLink"))
                        .and_then(|c| c.props.get("value"))
                        .and_then(|v| v.as_i64())
                        .map(|n| n as i32)
                    {
                        let lk = format!("{bus_idx}:{pair_idx}");
                        if overwrite || !d.mixer_links.contains_key(&lk) {
                            if d.mixer_links.get(&lk).copied() != Some(link) {
                                d.mixer_links.insert(lk, link);
                                changed = true;
                            }
                        }
                    }
                }

                let ch_count = pair_node.children.iter().filter(|c| c.tag == "Channel").count();
                for ch_node in pair_node.children.iter().filter(|c| c.tag == "Channel") {
                    let side = ch_node
                        .props
                        .get("index")
                        .and_then(|v| v.as_i64())
                        .unwrap_or(0) as usize;
                    let src = src_offset + side;
                    let key = format!("{bus_idx}:{src}");

                    let ch_vol = ch_node
                        .children
                        .iter()
                        .find(|c| c.props.get("name").and_then(|v| v.as_str()) == Some("Vol"))
                        .and_then(|c| c.props.get("value"))
                        .and_then(|v| v.as_f64());
                    let ch_pan = ch_node
                        .children
                        .iter()
                        .find(|c| c.props.get("name").and_then(|v| v.as_str()) == Some("Pan"))
                        .and_then(|c| c.props.get("value"))
                        .and_then(|v| v.as_i64())
                        .map(|n| n as i32);
                    let ch_mute = ch_node
                        .children
                        .iter()
                        .find(|c| c.props.get("name").and_then(|v| v.as_str()) == Some("Mute"))
                        .and_then(|c| c.props.get("value"))
                        .and_then(|v| v.as_i64())
                        .map(|n| n as i32);

                    if let Some(m) = ch_mute {
                        if overwrite || !d.mixer_mutes.contains_key(&key) {
                            if d.mixer_mutes.get(&key).copied() != Some(m) {
                                d.mixer_mutes.insert(key.clone(), m);
                                changed = true;
                            }
                        }
                    }
                    if let Some(v) = ch_vol {
                        if overwrite || !d.mixer_vols.contains_key(&key) {
                            if d.mixer_vols
                                .get(&key)
                                .map(|&cur| (cur - v).abs() > 1e-4)
                                .unwrap_or(true)
                            {
                                d.mixer_vols.insert(key.clone(), v);
                                changed = true;
                            }
                        }
                    }
                    if let Some(p) = ch_pan {
                        if overwrite || !d.mixer_pans.contains_key(&key) {
                            if d.mixer_pans.get(&key).copied() != Some(p) {
                                d.mixer_pans.insert(key, p);
                                changed = true;
                            }
                        }
                    }
                }
                src_offset += ch_count;
            }
        }
        changed
    }

    fn get_int_val(&self, opt_path: &Option<Vec<usize>>) -> i32 {
        opt_path
            .as_ref()
            .and_then(|p| self.root.as_ref()?.get_path(p))
            .and_then(|n| n.props.get("value"))
            .and_then(|v| v.as_i64())
            .unwrap_or(0) as i32
    }

    fn get_f64_val(&self, opt_path: &Option<Vec<usize>>, fallback: f64) -> f64 {
        opt_path
            .as_ref()
            .and_then(|p| self.root.as_ref()?.get_path(p))
            .and_then(|n| n.props.get("value"))
            .and_then(|v| v.as_f64())
            .unwrap_or(fallback)
    }

    #[allow(dead_code)]
    fn custom_fn_is_active(&self) -> bool {
        match self.custom_fn_mode {
            CustomFnMode::MuteMics => {
                !self.mic_mute_paths.is_empty()
                    && self
                        .mic_mute_paths
                        .iter()
                        .all(|p| self.get_int_val(&Some(p.clone())) != 0)
            }
            CustomFnMode::MuteMic1 => self.get_int_val(&self.mic1_mute_path) != 0,
            CustomFnMode::MuteMic2 => self.get_int_val(&self.mic2_mute_path) != 0,
            CustomFnMode::MuteHeadphones => self.get_int_val(&self.hp1_mute_path) != 0,
            CustomFnMode::SwapSpkHp => {
                self.get_int_val(&self.main_mute_path) != 0 && self.get_int_val(&self.hp1_mute_path) == 0
            }
            CustomFnMode::MidSide => self.get_int_val(&self.mid_side_path) != 0,
            CustomFnMode::RefLevel => self.prev_main_vol_before_ref.is_some(),
            CustomFnMode::GlobalMute => self.get_int_val(&self.global_mute_path) != 0,
            CustomFnMode::BypassDsp => {
                !self.dsp_bypass_paths.is_empty()
                    && self.dsp_bypass_paths.iter().all(|p| {
                        self.root
                            .as_ref()
                            .and_then(|r| r.get_path(p))
                            .and_then(|n| n.props.get("value"))
                            .and_then(|v| v.as_i64())
                            .unwrap_or(0)
                            != 0
                    })
            }
            CustomFnMode::ToggleScene1
            | CustomFnMode::ToggleScene2
            | CustomFnMode::ToggleScene3
            | CustomFnMode::ToggleScene4
            | CustomFnMode::None => false,
        }
    }

    fn apply_custom_fn_trigger(&mut self, active: bool) -> (Vec<(Vec<usize>, JuceVar)>, Option<usize>) {
        let mut cmds: Vec<(Vec<usize>, JuceVar)> = Vec::new();
        let mut scene_toggle: Option<usize> = None;
        let bit = if active { 1 } else { 0 };

        let mut set_val = |root: &mut Option<ValueTreeNode>, path_opt: Option<Vec<usize>>, val: JuceVar| {
            if let Some(tp) = path_opt {
                if let Some(r) = root.as_mut() {
                    if let Some(n) = r.get_path_mut(&tp) {
                        n.props.insert("value".into(), val.clone());
                    }
                }
                cmds.push((tp, val));
            }
        };

        match self.custom_fn_mode {
            CustomFnMode::None => {}
            CustomFnMode::MuteMics => {
                let paths = self.mic_mute_paths.clone();
                for tp in paths {
                    set_val(&mut self.root, Some(tp), JuceVar::Int(bit));
                }
            }
            CustomFnMode::MuteMic1 => {
                let p1 = self.mic1_mute_path.clone();
                set_val(&mut self.root, p1, JuceVar::Int(bit));
            }
            CustomFnMode::MuteMic2 => {
                let p2 = self.mic2_mute_path.clone();
                set_val(&mut self.root, p2, JuceVar::Int(bit));
            }
            CustomFnMode::MuteHeadphones => {
                let p = self.hp1_mute_path.clone();
                set_val(&mut self.root, p, JuceVar::Int(bit));
            }
            CustomFnMode::SwapSpkHp => {
                // active=true -> Headphones live (mute Main speakers, unmute HP1)
                // active=false -> Speakers live (unmute Main speakers, mute HP1)
                let pm = self.main_mute_path.clone();
                let ph = self.hp1_mute_path.clone();
                set_val(&mut self.root, pm, JuceVar::Int(if active { 1 } else { 0 }));
                set_val(&mut self.root, ph, JuceVar::Int(if active { 0 } else { 1 }));
            }
            CustomFnMode::MidSide => {
                let p = self.mid_side_path.clone();
                set_val(&mut self.root, p, JuceVar::Int(bit));
            }
            CustomFnMode::RefLevel => {
                let mv_path = self.main_vol_path.clone();
                if active {
                    if self.prev_main_vol_before_ref.is_none() {
                        let cur = self.get_f64_val(&self.main_vol_path, -35.0);
                        self.prev_main_vol_before_ref = Some(cur);
                        self.config.direct_usb.prev_main_vol_before_ref = Some(cur);
                    }
                    let target = self.get_f64_val(&self.ref_vol_path, -18.0);
                    set_val(&mut self.root, mv_path, JuceVar::Double(target));
                } else if let Some(prev) = self
                    .prev_main_vol_before_ref
                    .take()
                    .or_else(|| self.config.direct_usb.prev_main_vol_before_ref.take())
                {
                    self.config.direct_usb.prev_main_vol_before_ref = None;
                    set_val(&mut self.root, mv_path, JuceVar::Double(prev));
                }
            }
            CustomFnMode::GlobalMute => {
                let p = self.global_mute_path.clone();
                set_val(&mut self.root, p, JuceVar::Int(bit));
            }
            CustomFnMode::BypassDsp => {
                let paths = self.dsp_bypass_paths.clone();
                if active {
                    self.config.direct_usb.pre_bypass_dsp.clear();
                    for tp in paths {
                        let key = tp.iter().map(|n| n.to_string()).collect::<Vec<_>>().join(".");
                        let cur = self.get_int_val(&Some(tp.clone()));
                        self.config.direct_usb.pre_bypass_dsp.insert(key, cur);
                        set_val(&mut self.root, Some(tp), JuceVar::Int(1));
                    }
                } else {
                    for tp in paths {
                        let key = tp.iter().map(|n| n.to_string()).collect::<Vec<_>>().join(".");
                        let restore_v = self
                            .config
                            .direct_usb
                            .pre_bypass_dsp
                            .get(&key)
                            .copied()
                            .unwrap_or(1);
                        set_val(&mut self.root, Some(tp), JuceVar::Int(restore_v));
                    }
                    self.config.direct_usb.pre_bypass_dsp.clear();
                }
            }
            CustomFnMode::ToggleScene1
            | CustomFnMode::ToggleScene2
            | CustomFnMode::ToggleScene3
            | CustomFnMode::ToggleScene4 => {
                let now = std::time::Instant::now();
                let too_fast = self
                    .last_fn_scene_trigger
                    .map(|t| now.duration_since(t) < Duration::from_millis(250))
                    .unwrap_or(false);
                if !too_fast {
                    self.last_fn_scene_trigger = Some(now);
                    scene_toggle = Some(match self.custom_fn_mode {
                        CustomFnMode::ToggleScene1 => 0,
                        CustomFnMode::ToggleScene2 => 1,
                        CustomFnMode::ToggleScene3 => 2,
                        CustomFnMode::ToggleScene4 => 3,
                        _ => 0,
                    });
                }
            }
        }
        let mut soft_changed = false;
        for (tp, val) in &cmds {
            if self.record_engine_setting(tp, val) {
                soft_changed = true;
            }
        }
        if soft_changed {
            self.save_current_config();
        }
        (cmds, scene_toggle)
    }

    fn apply_standard_fn_trigger(&mut self, active: bool) -> Vec<(Vec<usize>, JuceVar)> {
        let mut cmds: Vec<(Vec<usize>, JuceVar)> = Vec::new();
        let bit = if active { 1 } else { 0 };
        let fn_mode = self.get_int_val(&self.fn_mode_path);

        let mut set_val = |root: &mut Option<ValueTreeNode>, path_opt: Option<Vec<usize>>, val: JuceVar| {
            if let Some(tp) = path_opt {
                if let Some(r) = root.as_mut() {
                    if let Some(n) = r.get_path_mut(&tp) {
                        n.props.insert("value".into(), val.clone());
                    }
                }
                cmds.push((tp, val));
            }
        };

        // Matches VMs lookup 4: 0=Off, 1=Dim, 2=Alt Speaker, 3=Talkback, 4=Mono, 5=Polarity, 6=Main Mute, 7=RoomTune
        match fn_mode {
            1 => set_val(&mut self.root, self.dim_path.clone(), JuceVar::Int(bit)),
            2 => set_val(&mut self.root, self.speaker_sel_path.clone(), JuceVar::Int(bit)),
            3 => set_val(&mut self.root, self.talkback_path.clone(), JuceVar::Int(bit)),
            4 => set_val(&mut self.root, self.mono_path.clone(), JuceVar::Int(bit)),
            5 => set_val(&mut self.root, self.mid_side_path.clone(), JuceVar::Int(bit)),
            6 => set_val(&mut self.root, self.main_mute_path.clone(), JuceVar::Int(bit)),
            7 => set_val(&mut self.root, self.room_byps_path.clone(), JuceVar::Int(if active { 0 } else { 1 })),
            _ => {}
        }

        let mut soft_changed = false;
        for (tp, val) in &cmds {
            if self.record_engine_setting(tp, val) {
                soft_changed = true;
            }
        }
        if soft_changed {
            self.save_current_config();
        }
        cmds
    }

    fn build_startup_restore_cmds(&mut self) -> Vec<OutboundPropertyChange> {
        // In ADM mode, let ADM own its engine/monitor & Function button settings completely.
        // Custom Studio Actions are exclusive to Direct USB mode.
        self.startup_restored = true;
        Vec::new()
    }

    fn snapshot(&self) -> Option<StateSnapshot> {
        let root = self.root.as_ref()?;
        let device_path = self.device_path.clone()?;
        Some(StateSnapshot {
            device_path,
            root: root.to_json(),
        })
    }

    fn load_tree(&mut self, tree: ValueTreeNode) {
        let device_path = tree.find_device_path();
        self.sr_path = None;
        self.buf_path = None;
        self.clk_path = None;
        self.fn_mode_path = None;
        self.fn_active_path = None;
        self.talkback_path = None;
        self.tb_src_path = None;
        self.vol_recall_path = None;
        self.mono_chnl_path = None;
        self.dim_atten_path = None;
        self.ref_vol_path = None;
        self.opt_mode_path = None;
        self.show_trim_path = None;
        self.room_byps_path = None;
        self.mic1_mute_path = None;
        self.mic2_mute_path = None;
        self.mic_mute_paths.clear();
        self.hp1_mute_path = None;
        self.main_mute_path = None;
        self.main_vol_path = None;
        self.dim_path = None;
        self.mono_path = None;
        self.speaker_sel_path = None;
        self.mid_side_path = None;
        self.global_mute_path = None;
        self.dsp_bypass_paths.clear();

        if let Some(ref dp) = device_path {
            self.vm_types = tree.build_vm_types(dp);
            if let Some(hp_path) = tree.find_hp1_vol_path(dp) {
                self.hp1_vol_path = hp_path;
            }
            if let Some(dev) = tree.get_path(dp) {
                if let Some(state_idx) = find_child_idx(dev, |c| c.tag == "State") {
                    let mut state_path = dp.clone();
                    state_path.push(state_idx);
                    if let Some(state_node) = tree.get_path(&state_path) {
                        if let Some(sys_idx) = find_child_idx(state_node, |c| c.tag == "System") {
                            let mut sys_path = state_path.clone();
                            sys_path.push(sys_idx);
                            self.sr_path = find_param_path(&tree, &sys_path, "SR");
                            self.buf_path = find_param_path(&tree, &sys_path, "BufferSize");
                            if let Some(sys_node) = tree.get_path(&sys_path) {
                                if let Some(clks_idx) =
                                    find_child_idx(sys_node, |c| c.tag == "ClockSources")
                                {
                                    let mut clks_path = sys_path.clone();
                                    clks_path.push(clks_idx);
                                    self.clk_path =
                                        find_param_path(&tree, &clks_path, "CurClkSrc");
                                }
                            }
                            self.fn_mode_path = find_param_path(&tree, &sys_path, "FnKeyModeSt");
                            self.fn_active_path = find_param_path(&tree, &sys_path, "FnActive");
                            self.global_mute_path = find_param_path(&tree, &sys_path, "Mute");
                        }
                        if let Some(dig_idx) =
                            find_child_idx(state_node, |c| c.tag == "DigitalInputs")
                        {
                            let mut dig_path = state_path.clone();
                            dig_path.push(dig_idx);
                            if let Some(dig_node) = tree.get_path(&dig_path) {
                                if let Some(d0) =
                                    find_child_idx(dig_node, |c| c.tag == "DigitalInput")
                                {
                                    let mut d0_path = dig_path.clone();
                                    d0_path.push(d0);
                                    self.opt_mode_path =
                                        find_param_path(&tree, &d0_path, "OptMode");
                                }
                            }
                        }
                        if let Some(mc_idx) =
                            find_child_idx(state_node, |c| c.tag == "MonitorControl")
                        {
                            let mut mc_path = state_path.clone();
                            mc_path.push(mc_idx);
                            self.talkback_path = find_param_path(&tree, &mc_path, "Tlkbck");
                            self.tb_src_path = find_param_path(&tree, &mc_path, "intTlkBckSrc");
                            self.vol_recall_path = find_param_path(&tree, &mc_path, "VolRecall");
                            self.mono_chnl_path = find_param_path(&tree, &mc_path, "MonoChnl");
                            self.dim_atten_path = find_param_path(&tree, &mc_path, "DimAtten");
                            self.ref_vol_path = find_param_path(&tree, &mc_path, "RefVol");
                            self.main_vol_path = find_param_path(&tree, &mc_path, "Vol");
                            self.main_mute_path = find_param_path(&tree, &mc_path, "Mute");
                            self.dim_path = find_param_path(&tree, &mc_path, "Dim");
                            self.mono_path = find_param_path(&tree, &mc_path, "mono");
                            self.mid_side_path = find_param_path(&tree, &mc_path, "midSide");
                            if let Some(mc_node) = tree.get_path(&mc_path) {
                                if let Some(hp_idx) = find_child_idx(mc_node, |c| {
                                    c.tag == "Channel"
                                        && c.props.get("name").and_then(|v| v.as_str()) == Some("HP1")
                                }) {
                                    let mut hp_path = mc_path.clone();
                                    hp_path.push(hp_idx);
                                    self.hp1_mute_path = find_param_path(&tree, &hp_path, "Mute");
                                }
                                if let Some(rc_idx) =
                                    find_child_idx(mc_node, |c| c.tag == "RoomCorrection")
                                {
                                    let mut rc_path = mc_path.clone();
                                    rc_path.push(rc_idx);
                                    self.room_byps_path =
                                        find_param_path(&tree, &rc_path, "byps");
                                }
                            }
                        }
                        if let Some(r_idx) = find_child_idx(state_node, |c| c.tag == "Routers") {
                            let mut r_path = state_path.clone();
                            r_path.push(r_idx);
                            if let Some(r_node) = tree.get_path(&r_path) {
                                if let Some(or_idx) = find_child_idx(r_node, |c| {
                                    c.tag == "Router"
                                        && c.props.get("name").and_then(|v| v.as_str())
                                            == Some("Output Router")
                                }) {
                                    let mut or_path = r_path.clone();
                                    or_path.push(or_idx);
                                    self.speaker_sel_path = find_param_path(&tree, &or_path, "Src");
                                }
                            }
                        }
                        if let Some(in_idx) = find_child_idx(state_node, |c| c.tag == "Inputs") {
                            let mut in_path = state_path.clone();
                            in_path.push(in_idx);
                            self.show_trim_path = find_param_path(&tree, &in_path, "Trim");
                            if let Some(in_node) = tree.get_path(&in_path) {
                                for (ci, ch_node) in in_node.children.iter().enumerate() {
                                    if ch_node.tag != "Channel" {
                                        continue;
                                    }
                                    let Some(ch_idx) = ch_node.props.get("index").and_then(|v| v.as_i64()) else {
                                        continue;
                                    };
                                    let mut p = in_path.clone();
                                    p.push(ci);
                                    if let Some(mp) = find_param_path(&tree, &p, "Mute") {
                                        if ch_idx == 0 {
                                            self.mic1_mute_path = Some(mp.clone());
                                        } else if ch_idx == 1 {
                                            self.mic2_mute_path = Some(mp.clone());
                                        }
                                        self.mic_mute_paths.push(mp);
                                    }
                                    let is_analog_ch = find_param_path(&tree, &p, "G").is_some()
                                        || find_param_path(&tree, &p, "48V").is_some();
                                    if is_analog_ch {
                                        if let Some(eq_i) = find_child_idx(ch_node, |c| c.tag == "EQ") {
                                            let mut eq_p = p.clone();
                                            eq_p.push(eq_i);
                                            if let Some(bp) = find_param_path(&tree, &eq_p, "eqByps") {
                                                self.dsp_bypass_paths.push(bp);
                                            }
                                        }
                                        if let Some(cp_i) =
                                            find_child_idx(ch_node, |c| c.tag == "Compressor")
                                        {
                                            let mut cp_p = p.clone();
                                            cp_p.push(cp_i);
                                            if let Some(bp) = find_param_path(&tree, &cp_p, "byps") {
                                                self.dsp_bypass_paths.push(bp);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        if let Some(db) = tree
            .get_path(&self.hp1_vol_path)
            .and_then(|n| n.props.get("value"))
            .and_then(|v| v.as_f64())
        {
            self.current_db = db.clamp(-128.0, 0.0);
        }
        self.device_path = device_path;
        self.root = Some(tree);
        self.last_fn_active = Some(self.get_int_val(&self.fn_active_path) != 0);
    }

    fn coerce_property_value(
        &self,
        path: &[usize],
        prop: &str,
        value: &serde_json::Value,
    ) -> Result<JuceVar, String> {
        let node = self.root.as_ref().and_then(|r| r.get_path(path));
        let existing = node.and_then(|n| n.props.get(prop));
        let vm_val_type = if prop == "value" {
            node.and_then(|n| n.props.get("key"))
                .and_then(|k| k.as_i64())
                .and_then(|id| self.vm_types.get(&id))
                .map(|s| s.as_str())
        } else {
            None
        };
        JuceVar::from_json_with_hint(value, existing, vm_val_type)
    }
}

struct AppState {
    cmd_tx: mpsc::UnboundedSender<OutboundPropertyChange>,
    mode_tx: watch::Sender<BackendMode>,
    backend_info: Arc<Mutex<BackendInfo>>,
    store: Arc<Mutex<AdmStore>>,
}

#[tauri::command]
async fn get_backend_info(state: State<'_, AppState>) -> Result<BackendInfo, String> {
    Ok(state.backend_info.lock().await.clone())
}

#[tauri::command]
async fn list_devices(state: State<'_, AppState>) -> Result<Vec<DeviceListEntry>, String> {
    Ok(state.store.lock().await.device_list_entries())
}

#[tauri::command]
async fn select_device(
    device_id: String,
    _app: AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    if device_id.is_empty() {
        return Err("Empty device_id".into());
    }
    {
        let mut st = state.store.lock().await;
        if st.config.backend_mode != BackendMode::DirectUsb {
            return Err("Device switching is only available in Direct USB mode".into());
        }
        if st.active_device_id == device_id && st.connected && st.pending_switch_id.is_none() {
            return Ok(());
        }
        // Flush outgoing device's in-memory settings into its own slot before switching,
        // without prematurely swapping `st.config.direct_usb` while the old tree is still active.
        st.save_current_config();
        st.pending_switch_id = Some(device_id.clone());
        st.config.selected_device_id = Some(device_id.clone());
    }
    state
        .cmd_tx
        .send(OutboundPropertyChange {
            path: Vec::new(),
            prop: "__hw_select_device".into(),
            value: JuceVar::String(device_id),
        })
        .map_err(|e| format!("Failed to queue device switch: {e}"))
}

#[tauri::command]
async fn set_device_nickname(
    device_id: String,
    nickname: String,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<Vec<DeviceListEntry>, String> {
    if device_id.trim().is_empty() {
        return Err("Empty device_id".into());
    }
    let entries = {
        let mut st = state.store.lock().await;
        let entry = st.config.devices.entry(device_id).or_default();
        entry.nickname = nickname.trim().chars().take(32).collect();
        st.save_current_config();
        st.device_list_entries()
    };
    let _ = app.emit("device-list", &entries);
    Ok(entries)
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct SystemAppearance {
    accent: Option<i32>,
    reduce_transparency: bool,
}

#[tauri::command]
fn get_system_accent() -> Option<i32> {
    get_system_appearance().accent
}

#[tauri::command]
fn get_system_appearance() -> SystemAppearance {
    #[cfg(target_os = "macos")]
    {
        let accent = std::process::Command::new("defaults")
            .args(["read", "-g", "AppleAccentColor"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse::<i32>().ok());
        let reduce_transparency = std::process::Command::new("defaults")
            .args(["read", "com.apple.universalaccess", "reduceTransparency"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "1")
            .unwrap_or(false);
        return SystemAppearance {
            accent,
            reduce_transparency,
        };
    }
    #[cfg(not(target_os = "macos"))]
    {
        SystemAppearance {
            accent: None,
            reduce_transparency: false,
        }
    }
}

#[cfg(target_os = "macos")]
fn macos_sync_window_mode(window: &tauri::WebviewWindow, is_full: bool) {
    extern "C" {
        fn macos_set_compact_window_style(ns_window_ptr: *mut std::ffi::c_void, is_compact: std::ffi::c_int);
    }
    if let Ok(ns_win) = window.ns_window() {
        unsafe {
            macos_set_compact_window_style(ns_win, if is_full { 0 } else { 1 });
        }
    }
}

#[tauri::command]
async fn set_backend_mode(
    mode: BackendMode,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<BackendInfo, String> {
    if mode == BackendMode::DirectUsb && !state.backend_info.lock().await.direct_available {
        return Err("Direct USB is unavailable: the Audient USB driver was not found".into());
    }
    {
        let mut st = state.store.lock().await;
        st.pending_switch_id = None;
        st.config.backend_mode = mode;
        st.save_current_config();
    }
    let info = {
        let mut bi = state.backend_info.lock().await;
        bi.mode = mode;
        bi.active_engine = if mode == BackendMode::DirectUsb {
            "direct_usb".into()
        } else {
            "adm".into()
        };
        bi.clone()
    };
    let _ = state.mode_tx.send(mode);
    let _ = app.emit("backend-info", &info);
    Ok(info)
}

#[tauri::command]
async fn get_adm_status(state: State<'_, AppState>) -> Result<bool, String> {
    Ok(state.store.lock().await.connected)
}

#[tauri::command]
async fn get_full_state(state: State<'_, AppState>) -> Result<Option<StateSnapshot>, String> {
    Ok(state.store.lock().await.snapshot())
}

#[tauri::command]
async fn save_hardware_boot_state(state: State<'_, AppState>) -> Result<(), String> {
    {
        let mut st = state.store.lock().await;
        if st.pending_switch_id.is_some() {
            return Err("Device switch in progress".into());
        }
        st.save_current_config();
    }
    state
        .cmd_tx
        .send(OutboundPropertyChange {
            path: Vec::new(),
            prop: "__hw_save_boot".to_string(),
            value: JuceVar::Int(1),
        })
        .map_err(|e| format!("Failed to queue save boot state: {e}"))
}

#[tauri::command]
async fn load_hardware_boot_state(state: State<'_, AppState>) -> Result<(), String> {
    {
        let st = state.store.lock().await;
        if st.pending_switch_id.is_some() {
            return Err("Device switch in progress".into());
        }
    }
    state
        .cmd_tx
        .send(OutboundPropertyChange {
            path: Vec::new(),
            prop: "__hw_load_boot".to_string(),
            value: JuceVar::Int(1),
        })
        .map_err(|e| format!("Failed to queue load boot state: {e}"))
}

#[tauri::command]
async fn set_param(
    path: Vec<usize>,
    value: serde_json::Value,
    state: State<'_, AppState>,
) -> Result<(), String> {
    set_property_inner(path, "value".to_string(), value, &state).await
}

#[tauri::command]
async fn set_property(
    path: Vec<usize>,
    prop: String,
    value: serde_json::Value,
    state: State<'_, AppState>,
) -> Result<(), String> {
    set_property_inner(path, prop, value, &state).await
}

async fn set_property_inner(
    path: Vec<usize>,
    prop: String,
    value: serde_json::Value,
    state: &State<'_, AppState>,
) -> Result<(), String> {
    if prop.is_empty() || prop.starts_with("__hw_") || prop.contains('\0') {
        return Err("Invalid property name".into());
    }
    let (juce_val, needs_debounced_save) = {
        let mut store = state.store.lock().await;
        if store.pending_switch_id.is_some() {
            return Ok(());
        }
        let coerced = store.coerce_property_value(&path, &prop, &value)?;
        if let Some(root) = store.root.as_mut() {
            if let Some(node) = root.get_path_mut(&path) {
                node.props.insert(prop.clone(), coerced.clone());
            }
        }
        if path == store.hp1_vol_path && prop == "value" {
            if let Some(db) = coerced.as_f64() {
                store.current_db = db.clamp(-128.0, 0.0);
            }
        }
        let soft_save = if prop == "value" {
            store.record_engine_setting(&path, &coerced)
        } else {
            false
        };
        (coerced, soft_save)
    };
    if needs_debounced_save {
        schedule_debounced_config_save(state.store.clone());
    }

    state
        .cmd_tx
        .send(OutboundPropertyChange {
            path,
            prop,
            value: juce_val,
        })
        .map_err(|e| format!("Failed to queue command: {e}"))
}

#[tauri::command]
async fn set_volume(db: f64, app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    if !db.is_finite() {
        return Err("Invalid volume value".into());
    }
    let clamped = db.clamp(-128.0, 0.0);
    let (path, needs_debounced_save) = {
        let mut store = state.store.lock().await;
        if store.pending_switch_id.is_some() {
            return Ok(());
        }
        store.current_db = clamped;
        let path = store.hp1_vol_path.clone();
        if let Some(root) = store.root.as_mut() {
            if let Some(node) = root.get_path_mut(&path) {
                node.props
                    .insert("value".to_string(), JuceVar::Double(clamped));
            }
        }
        let soft_save = store.record_engine_setting(&path, &JuceVar::Double(clamped));
        (path, soft_save)
    };
    if needs_debounced_save {
        schedule_debounced_config_save(state.store.clone());
    }
    let _ = app.emit("volume-changed", clamped);
    let _ = app.emit(
        "param-changed",
        ParamChangeEvent {
            path: path.clone(),
            prop: "value".into(),
            value: serde_json::json!(clamped),
        },
    );

    state
        .cmd_tx
        .send(OutboundPropertyChange {
            path,
            prop: "value".to_string(),
            value: JuceVar::Double(clamped),
        })
        .map_err(|e| format!("Failed to queue command: {e}"))
}

#[tauri::command]
async fn get_volume(state: State<'_, AppState>) -> Result<f64, String> {
    Ok(state.store.lock().await.current_db)
}

#[tauri::command]
async fn get_ui_prefs(state: State<'_, AppState>) -> Result<serde_json::Value, String> {
    Ok(state.store.lock().await.config.ui_prefs.clone())
}

#[tauri::command]
async fn save_ui_prefs(
    app: AppHandle,
    prefs: serde_json::Value,
    state: State<'_, AppState>,
) -> Result<(), String> {
    if !prefs.is_object() {
        return Err("Preferences payload must be a JSON object".into());
    }
    let theme = prefs
        .get("theme")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    {
        let mut st = state.store.lock().await;
        st.config.ui_prefs = prefs;
        st.save_current_config();
    }
    if let Some(theme_id) = theme {
        if let Some(tray_win) = app.get_webview_window("tray-menu") {
            let _ = tray_win.emit("theme-changed", theme_id);
        }
    }
    Ok(())
}

#[tauri::command]
async fn get_custom_fn_mode(state: State<'_, AppState>) -> Result<CustomFnMode, String> {
    Ok(state.store.lock().await.custom_fn_mode)
}

/// Hardware Fn binding (`ENT_MONITOR, cs=0x0D` = `[cs, ch, entity, 0]`) for each Custom Studio Action.
/// Verified on iD2 MK3 hardware: binding `cs=0x0D` to `[0x0E, 0x00, 0x04, 0x00]` (`FnActive`)
/// lights up the physical Fn button LED bright white on toggle with zero side effects on RoomTune
/// or any audio/monitor DSP, and fires `apply_custom_fn_trigger` in ~16-30 ms.
fn custom_fn_binding(mode: CustomFnMode) -> Option<[u8; 4]> {
    match mode {
        CustomFnMode::None => None,
        _ => Some([0x0E, 0x00, 0x04, 0x00]),
    }
}

#[tauri::command]
async fn set_custom_fn_mode(
    mode: CustomFnMode,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let fn_key_mode = {
        let mut st = state.store.lock().await;
        if st.pending_switch_id.is_some() {
            return Err("Device switch in progress".into());
        }
        if st.custom_fn_mode != mode {
            // Never let a stale Reference Level "previous volume" survive a mode change
            st.prev_main_vol_before_ref = None;
            st.last_fn_active = None;
        }
        st.custom_fn_mode = mode;
        st.config.custom_fn_mode = mode;
        st.save_current_config();
        st.config.direct_usb.fn_key_mode
    };

    let _ = state.cmd_tx.send(OutboundPropertyChange {
        path: Vec::new(),
        prop: "__hw_fn_mode".into(),
        value: JuceVar::Int(if mode != CustomFnMode::None { -1 } else { fn_key_mode }),
    });
    let _ = app.emit("custom-fn-mode", mode);
    Ok(())
}

static CURRENT_WINDOW_IS_FULL: AtomicBool = AtomicBool::new(true);
static WINDOW_LAYOUT_READY: AtomicBool = AtomicBool::new(false);
static APP_EXITING: AtomicBool = AtomicBool::new(false);
static USB_WORKER_ACTIVE: AtomicBool = AtomicBool::new(false);
static DIRECT_USB_ACTIVE: AtomicBool = AtomicBool::new(false);
static UI_SURFACE_ACTIVE: AtomicBool = AtomicBool::new(true);

fn wait_for_usb_worker_shutdown() {
    APP_EXITING.store(true, Ordering::SeqCst);
    for _ in 0..120 {
        if !USB_WORKER_ACTIVE.load(Ordering::SeqCst) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn current_window_mode_str() -> &'static str {
    if CURRENT_WINDOW_IS_FULL.load(Ordering::Relaxed) {
        "full"
    } else {
        "compact"
    }
}

fn validate_window_position(
    window: &tauri::WebviewWindow,
    x: i32,
    y: i32,
    phys_w: i32,
    phys_h: i32,
) -> PhysicalPosition<i32> {
    if let Ok(monitors) = window.available_monitors() {
        let min_visible_w = phys_w.min(80).max(1);
        let min_visible_h = phys_h.min(50).max(1);
        for mon in &monitors {
            let mp = mon.position();
            let ms = mon.size();
            let mon_r = mp.x + ms.width as i32;
            let mon_b = mp.y + ms.height as i32;
            let ov_w = (x + phys_w).min(mon_r) - x.max(mp.x);
            let ov_h = (y + phys_h).min(mon_b) - y.max(mp.y);
            if ov_w >= min_visible_w && ov_h >= min_visible_h {
                return PhysicalPosition::new(x, y);
            }
        }
        if let Ok(Some(primary)) = window.primary_monitor() {
            let mp = primary.position();
            let ms = primary.size();
            let max_x = mp.x + (ms.width as i32 - phys_w).max(0);
            let max_y = mp.y + (ms.height as i32 - phys_h).max(0);
            return PhysicalPosition::new(x.clamp(mp.x, max_x), y.clamp(mp.y, max_y));
        }
    }
    PhysicalPosition::new(x, y)
}

fn set_window_rect_atomic(
    window: &tauri::WebviewWindow,
    pos: PhysicalPosition<i32>,
    phys_w: i32,
    phys_h: i32,
) {
    #[cfg(target_os = "windows")]
    if let Ok(hwnd) = window.hwnd() {
        #[link(name = "user32")]
        extern "system" {
            fn SetWindowPos(
                hwnd: *mut std::ffi::c_void,
                hwnd_insert_after: *mut std::ffi::c_void,
                x: i32,
                y: i32,
                cx: i32,
                cy: i32,
                u_flags: u32,
            ) -> i32;
        }
        const SWP_NOZORDER: u32 = 0x0004;
        const SWP_NOACTIVATE: u32 = 0x0010;
        unsafe {
            SetWindowPos(
                hwnd.0,
                std::ptr::null_mut(),
                pos.x,
                pos.y,
                phys_w,
                phys_h,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        return;
    }

    let _ = window.set_size(Size::Physical(tauri::PhysicalSize::new(
        phys_w.max(1) as u32,
        phys_h.max(1) as u32,
    )));
    let _ = window.set_position(Position::Physical(pos));
}

/// Live window geometry captured WITHOUT holding the store lock.
/// Window getters called off the main thread block on the event loop, so they must never run
/// while `store` is locked (the main thread may be waiting on that same lock → permanent hang).
struct WindowBoundsSnapshot {
    is_full: bool,
    minimized: bool,
    state: WindowFrameState,
    pos: Option<PhysicalPosition<i32>>,
    size: Option<tauri::PhysicalSize<u32>>,
}

fn snapshot_window_bounds(window: &tauri::WebviewWindow) -> WindowBoundsSnapshot {
    let is_full = CURRENT_WINDOW_IS_FULL.load(Ordering::Relaxed);
    let minimized = window.is_minimized().unwrap_or(false);
    let state = query_window_state(window);
    WindowBoundsSnapshot {
        is_full,
        minimized,
        state,
        pos: window.outer_position().ok(),
        size: window.outer_size().ok(),
    }
}

fn apply_window_bounds(snap: &WindowBoundsSnapshot, cfg: &mut PersistedConfig) {
    let is_full = snap.is_full;
    cfg.window_layout.mode = Some(if is_full { "full" } else { "compact" }.to_string());

    if snap.minimized {
        return;
    }

    if is_full {
        let state = snap.state;
        cfg.window_layout.full.maximized = state.maximized;
        if !state.maximized && !state.fullscreen && !state.snapped {
            if let (Some(pos), Some(size)) = (snap.pos, snap.size) {
                if pos.x > -30000 && pos.y > -30000 && size.width >= 600 && size.height >= 400 {
                    cfg.window_layout.full.x = Some(pos.x);
                    cfg.window_layout.full.y = Some(pos.y);
                    cfg.window_layout.full.width = Some(size.width);
                    cfg.window_layout.full.height = Some(size.height);
                }
            }
        }
    } else if let (Some(pos), Some(size)) = (snap.pos, snap.size) {
        if pos.x > -30000 && pos.y > -30000 && size.width >= 200 && size.height >= 140 {
            cfg.window_layout.compact.x = Some(pos.x);
            cfg.window_layout.compact.y = Some(pos.y);
            cfg.window_layout.compact.width = Some(size.width);
            cfg.window_layout.compact.height = Some(size.height);
            cfg.window_layout.compact.maximized = false;
        }
    }
}

static LAYOUT_SAVE_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Cancel any pending debounced layout save (e.g. right before a Compact <-> Full mode switch).
fn cancel_pending_layout_save() {
    LAYOUT_SAVE_GEN.fetch_add(1, Ordering::Relaxed);
}

fn schedule_window_layout_save(window: tauri::WebviewWindow) {
    if !WINDOW_LAYOUT_READY.load(Ordering::Relaxed) {
        return;
    }
    let save_gen = LAYOUT_SAVE_GEN.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_millis(350)).await;
        if LAYOUT_SAVE_GEN.load(Ordering::Relaxed) != save_gen {
            return;
        }
        let snap = snapshot_window_bounds(&window);
        let app_state = window.state::<AppState>();
        let mut st = app_state.store.lock().await;
        if LAYOUT_SAVE_GEN.load(Ordering::Relaxed) != save_gen {
            return;
        }
        apply_window_bounds(&snap, &mut st.config);
        st.save_current_config();
    });
}

#[tauri::command]
async fn set_window_size(
    width: f64,
    height: f64,
    min_width: Option<f64>,
    min_height: Option<f64>,
    anchor_right: Option<bool>,
    resizable: Option<bool>,
    is_full: Option<bool>,
    window: tauri::WebviewWindow,
    state: State<'_, AppState>,
) -> Result<(), String> {
    if !width.is_finite()
        || !height.is_finite()
        || min_width.is_some_and(|v| !v.is_finite())
        || min_height.is_some_and(|v| !v.is_finite())
    {
        return Err("Invalid window dimensions".into());
    }
    let target_full = is_full.unwrap_or_else(|| resizable.unwrap_or(true));
    let prev_full = CURRENT_WINDOW_IS_FULL.load(Ordering::Relaxed);
    cancel_pending_layout_save();

    // Capture live pre-switch window geometry BEFORE unmaximizing so "anchor_right"
    // collapses smoothly to the exact top-right corner of the current window (even if maximized).
    let pre_switch_rect = (
        window.outer_position().ok(),
        window.outer_size().ok(),
        window.current_monitor().ok().flatten(),
    );
    let outgoing_snap = if prev_full != target_full {
        Some(snapshot_window_bounds(&window))
    } else {
        None
    };

    // Save outgoing mode's exact monitor/position/maximized state before switching
    let (saved_target_bounds, remember_mode_pos) = {
        let mut st = state.store.lock().await;
        if let Some(ref snap) = outgoing_snap {
            apply_window_bounds(snap, &mut st.config);
        }
        st.config.window_layout.mode =
            Some(if target_full { "full" } else { "compact" }.to_string());
        st.save_current_config();
        let remember = st
            .config
            .ui_prefs
            .get("compactPositionMode")
            .and_then(|v| v.as_str())
            == Some("remember");
        let bounds = if target_full {
            st.config.window_layout.full.clone()
        } else {
            st.config.window_layout.compact.clone()
        };
        (bounds, remember)
    };

    CURRENT_WINDOW_IS_FULL.store(target_full, Ordering::Relaxed);

    if window.is_fullscreen().unwrap_or(false) {
        let _ = window.set_fullscreen(false);
    }
    if window.is_maximized().unwrap_or(false) {
        let _ = window.unmaximize();
    }
    #[cfg(target_os = "windows")]
    win32_sync_dwm_frame(&window, target_full);
    #[cfg(target_os = "macos")]
    macos_sync_window_mode(&window, target_full);

    if let Some(can_resize) = resizable {
        let _ = window.set_resizable(can_resize);
    }

    let scale = window.scale_factor().unwrap_or(1.0);
    let default_phys_w = (width * scale).round() as i32;
    let default_phys_h = (height * scale).round() as i32;
    let (phys_w, phys_h) = if target_full {
        let w = saved_target_bounds
            .width
            .map(|v| (v as i32).max(default_phys_w))
            .unwrap_or(default_phys_w);
        let h = saved_target_bounds
            .height
            .map(|v| (v as i32).max(default_phys_h))
            .unwrap_or(default_phys_h);
        (w, h)
    } else {
        (default_phys_w, default_phys_h)
    };

    let target_pos = if remember_mode_pos {
        if let (Some(sx), Some(sy)) = (saved_target_bounds.x, saved_target_bounds.y) {
            Some(validate_window_position(&window, sx, sy, phys_w, phys_h))
        } else {
            None
        }
    } else {
        None
    }
    .or_else(|| {
        if !anchor_right.unwrap_or(false) {
            return None;
        }
        let (Some(pos), Some(size)) = (pre_switch_rect.0, pre_switch_rect.1) else {
            return None;
        };
        let right_edge = pos.x + size.width as i32;
        let mut new_x = right_edge - phys_w;
        let mut new_y = pos.y;
        if let Some(mon) = pre_switch_rect.2.as_ref() {
            let mon_pos = mon.position();
            let mon_size = mon.size();
            let min_x = mon_pos.x;
            let max_x = mon_pos.x + mon_size.width as i32 - phys_w;
            let min_y = mon_pos.y;
            let max_y = mon_pos.y + mon_size.height as i32 - phys_h;
            new_x = new_x.clamp(min_x, max_x.max(min_x));
            new_y = new_y.clamp(min_y, max_y.max(min_y));
        }
        Some(PhysicalPosition::new(new_x, new_y))
    });

    if let (Some(mw), Some(mh)) = (min_width, min_height) {
        window
            .set_min_size(Some(Size::Logical(LogicalSize {
                width: mw,
                height: mh,
            })))
            .map_err(|e| format!("Failed to set min size: {e}"))?;
    }

    if let Some(pos) = target_pos {
        set_window_rect_atomic(&window, pos, phys_w, phys_h);
    } else if target_full {
        // Restore the user's saved Full Console size (never shrink back to the default)
        window
            .set_size(Size::Physical(tauri::PhysicalSize::new(
                phys_w.max(1) as u32,
                phys_h.max(1) as u32,
            )))
            .map_err(|e| format!("Failed to resize window: {e}"))?;
    } else {
        window
            .set_size(Size::Logical(LogicalSize { width, height }))
            .map_err(|e| format!("Failed to resize window: {e}"))?;
    }

    if target_full && saved_target_bounds.maximized {
        let _ = window.maximize();
    }

    let _ = emit_window_state_if_changed(&window, true);
    Ok(())
}

#[tauri::command]
async fn resize_compact_window(
    width: f64,
    height: f64,
    window: tauri::WebviewWindow,
) -> Result<(), String> {
    if !width.is_finite() || !height.is_finite() {
        return Err("Invalid compact window dimensions".into());
    }
    let clamped_w = width.clamp(320.0, 660.0);
    let clamped_h = height.clamp(215.0, 444.0);

    #[cfg(target_os = "windows")]
    if let Ok(hwnd) = window.hwnd() {
        let scale = window.scale_factor().unwrap_or(1.0);
        let phys_w = (clamped_w * scale).round() as i32;
        let phys_h = (clamped_h * scale).round() as i32;
        #[link(name = "user32")]
        extern "system" {
            fn SetWindowPos(
                hwnd: *mut std::ffi::c_void,
                hwnd_insert_after: *mut std::ffi::c_void,
                x: i32,
                y: i32,
                cx: i32,
                cy: i32,
                u_flags: u32,
            ) -> i32;
        }
        const SWP_NOMOVE: u32 = 0x0002;
        const SWP_NOZORDER: u32 = 0x0004;
        const SWP_NOACTIVATE: u32 = 0x0010;
        unsafe {
            SetWindowPos(
                hwnd.0,
                std::ptr::null_mut(),
                0,
                0,
                phys_w,
                phys_h,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        return Ok(());
    }

    window
        .set_size(Size::Logical(LogicalSize {
            width: clamped_w,
            height: clamped_h,
        }))
        .map_err(|e| format!("Failed to resize compact window: {e}"))
}

#[tauri::command]
async fn set_always_on_top(on_top: bool, window: tauri::WebviewWindow) -> Result<(), String> {
    window
        .set_always_on_top(on_top)
        .map_err(|e| format!("Failed to set always-on-top: {e}"))
}

#[tauri::command]
async fn minimize_window(window: tauri::WebviewWindow) -> Result<(), String> {
    UI_SURFACE_ACTIVE.store(false, Ordering::Relaxed);
    window
        .minimize()
        .map_err(|e| format!("Failed to minimize window: {e}"))
}

#[tauri::command]
fn set_ui_visible(visible: bool) {
    UI_SURFACE_ACTIVE.store(visible, Ordering::Relaxed);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct WindowFrameState {
    mode: &'static str,
    maximized: bool,
    fullscreen: bool,
    snapped: bool,
}

impl WindowFrameState {
    fn bits(self) -> u8 {
        (self.maximized as u8)
            | ((self.fullscreen as u8) << 1)
            | ((self.snapped as u8) << 2)
            | (((self.mode == "compact") as u8) << 3)
    }
}

#[cfg(target_os = "windows")]
mod win32_frame {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicU8, Ordering};

    static LAST_DWM_EDGE_MODE: AtomicU8 = AtomicU8::new(0xFF);

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    #[repr(C)]
    struct MonitorInfo {
        cb_size: u32,
        rc_monitor: Rect,
        rc_work: Rect,
        dw_flags: u32,
    }

    #[repr(C)]
    struct DwmBlurBehind {
        dw_flags: u32,
        f_enable: i32,
        h_rgn_blur: *mut c_void,
        f_transition_on_maximized: i32,
    }

    #[link(name = "user32")]
    extern "system" {
        fn IsZoomed(hwnd: *mut c_void) -> i32;
        fn GetWindowRect(hwnd: *mut c_void, lp_rect: *mut Rect) -> i32;
        fn MonitorFromWindow(hwnd: *mut c_void, dw_flags: u32) -> *mut c_void;
        fn GetMonitorInfoW(h_monitor: *mut c_void, lpmi: *mut MonitorInfo) -> i32;
        fn SetWindowPos(
            hwnd: *mut c_void,
            hwnd_insert_after: *mut c_void,
            x: i32,
            y: i32,
            cx: i32,
            cy: i32,
            u_flags: u32,
        ) -> i32;
    }

    #[link(name = "gdi32")]
    extern "system" {
        fn CreateRectRgn(x1: i32, y1: i32, x2: i32, y2: i32) -> *mut c_void;
        fn DeleteObject(ho: *mut c_void) -> i32;
    }

    #[link(name = "dwmapi")]
    extern "system" {
        fn DwmEnableBlurBehindWindow(hwnd: *mut c_void, p_blur_behind: *const DwmBlurBehind)
            -> i32;
        fn DwmSetWindowAttribute(
            hwnd: *mut c_void,
            dw_attribute: u32,
            pv_attribute: *const c_void,
            cb_attribute: u32,
        ) -> i32;
    }

    const MONITOR_DEFAULTTONEAREST: u32 = 2;
    const DWM_BB_ENABLE: u32 = 0x0000_0001;
    const DWM_BB_BLURREGION: u32 = 0x0000_0002;
    const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
    const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
    const DWMWCP_DEFAULT: u32 = 0;
    const DWMWCP_DONOTROUND: u32 = 1;
    const DWMWA_BORDER_COLOR: u32 = 34;
    const DWMWA_COLOR_DEFAULT: u32 = 0xFFFF_FFFF;
    const DWMWA_COLOR_NONE: u32 = 0xFFFF_FFFE;
    const SWP_NOSIZE: u32 = 0x0001;
    const SWP_NOMOVE: u32 = 0x0002;
    const SWP_NOZORDER: u32 = 0x0004;
    const SWP_NOACTIVATE: u32 = 0x0010;
    const SWP_FRAMECHANGED: u32 = 0x0020;

    pub fn is_zoomed(hwnd: *mut c_void) -> bool {
        unsafe { IsZoomed(hwnd) != 0 }
    }

    pub fn is_snapped(hwnd: *mut c_void) -> bool {
        unsafe {
            let mut wr = Rect::default();
            if GetWindowRect(hwnd, &mut wr) == 0 {
                return false;
            }
            let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            if hmon.is_null() {
                return false;
            }
            let mut mi = MonitorInfo {
                cb_size: std::mem::size_of::<MonitorInfo>() as u32,
                rc_monitor: Rect::default(),
                rc_work: Rect::default(),
                dw_flags: 0,
            };
            if GetMonitorInfoW(hmon, &mut mi) == 0 {
                return false;
            }
            let work = mi.rc_work;
            let work_h = work.bottom - work.top;
            let win_h = wr.bottom - wr.top;
            let full_height =
                win_h >= work_h - 12 && (wr.top - work.top).abs() <= 12;
            let touches_side =
                (wr.left - work.left).abs() <= 12 || (wr.right - work.right).abs() <= 12;
            full_height && touches_side
        }
    }

    /// Configures Windows DWM to behave identically to native custom-titlebar apps (Discord, VS Code)
    /// when in Full Console Mode (native theme border, native corners, native shadow & Snap/tiling support),
    /// and switches cleanly to a transparent floating hardware faceplate in Compact Mode.
    pub fn apply_mode_dwm(hwnd: *mut c_void, native_full_frame: bool) {
        let mode = if native_full_frame { 1 } else { 0 };
        if LAST_DWM_EDGE_MODE.swap(mode, Ordering::Relaxed) == mode {
            return;
        }
        unsafe {
            let dark: i32 = 1;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                (&dark as *const i32).cast(),
                std::mem::size_of::<i32>() as u32,
            );

            if native_full_frame {
                // Full Console Mode: opaque native DWM surface + default Windows theme border & corners.
                let bb = DwmBlurBehind {
                    dw_flags: DWM_BB_ENABLE,
                    f_enable: 0,
                    h_rgn_blur: std::ptr::null_mut(),
                    f_transition_on_maximized: 0,
                };
                let _ = DwmEnableBlurBehindWindow(hwnd, &bb);

                let corner = DWMWCP_DEFAULT;
                let _ = DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_WINDOW_CORNER_PREFERENCE,
                    (&corner as *const u32).cast(),
                    std::mem::size_of::<u32>() as u32,
                );
                let border = DWMWA_COLOR_DEFAULT;
                let _ = DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_BORDER_COLOR,
                    (&border as *const u32).cast(),
                    std::mem::size_of::<u32>() as u32,
                );
            } else {
                // Compact Widget Mode: floating transparent rounded hardware faceplate with no OS border.
                let corner = DWMWCP_DONOTROUND;
                let _ = DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_WINDOW_CORNER_PREFERENCE,
                    (&corner as *const u32).cast(),
                    std::mem::size_of::<u32>() as u32,
                );
                let border = DWMWA_COLOR_NONE;
                let _ = DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_BORDER_COLOR,
                    (&border as *const u32).cast(),
                    std::mem::size_of::<u32>() as u32,
                );

                let region = CreateRectRgn(0, 0, -1, -1);
                let bb = DwmBlurBehind {
                    dw_flags: DWM_BB_ENABLE | DWM_BB_BLURREGION,
                    f_enable: 1,
                    h_rgn_blur: region,
                    f_transition_on_maximized: 0,
                };
                let _ = DwmEnableBlurBehindWindow(hwnd, &bb);
                if !region.is_null() {
                    let _ = DeleteObject(region);
                }
            }

            SetWindowPos(
                hwnd,
                std::ptr::null_mut(),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
    }

    pub fn apply_transparent_popup_dwm(hwnd: *mut c_void) {
        unsafe {
            let corner = DWMWCP_DONOTROUND;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                (&corner as *const u32).cast(),
                std::mem::size_of::<u32>() as u32,
            );
            let border = DWMWA_COLOR_NONE;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_BORDER_COLOR,
                (&border as *const u32).cast(),
                std::mem::size_of::<u32>() as u32,
            );
            let region = CreateRectRgn(0, 0, -1, -1);
            let bb = DwmBlurBehind {
                dw_flags: DWM_BB_ENABLE | DWM_BB_BLURREGION,
                f_enable: 1,
                h_rgn_blur: region,
                f_transition_on_maximized: 0,
            };
            let _ = DwmEnableBlurBehindWindow(hwnd, &bb);
            if !region.is_null() {
                let _ = DeleteObject(region);
            }
        }
    }
}

#[cfg(target_os = "windows")]
fn win32_sync_dwm_frame(window: &tauri::WebviewWindow, native_full_frame: bool) {
    static LAST_SHADOW_MODE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0xFF);
    let m = if native_full_frame { 1 } else { 0 };
    if LAST_SHADOW_MODE.swap(m, Ordering::Relaxed) != m {
        let _ = window.set_shadow(native_full_frame);
    }
    if let Ok(hwnd) = window.hwnd() {
        win32_frame::apply_mode_dwm(hwnd.0, native_full_frame);
    }
}

fn query_window_state(window: &tauri::WebviewWindow) -> WindowFrameState {
    let fullscreen = window.is_fullscreen().unwrap_or(false);
    #[cfg(target_os = "windows")]
    let (maximized, snapped) = if let Ok(hwnd) = window.hwnd() {
        let maxed =
            !fullscreen && (win32_frame::is_zoomed(hwnd.0) || window.is_maximized().unwrap_or(false));
        let snap = !fullscreen
            && !maxed
            && window.is_resizable().unwrap_or(true)
            && win32_frame::is_snapped(hwnd.0);
        (maxed, snap)
    } else {
        (!fullscreen && window.is_maximized().unwrap_or(false), false)
    };
    #[cfg(not(target_os = "windows"))]
    let (maximized, snapped) = (!fullscreen && window.is_maximized().unwrap_or(false), false);

    WindowFrameState {
        mode: current_window_mode_str(),
        maximized,
        fullscreen,
        snapped,
    }
}

fn emit_window_state_if_changed(window: &tauri::WebviewWindow, force: bool) -> WindowFrameState {
    use std::sync::atomic::{AtomicU8, Ordering};
    static LAST_STATE_BITS: AtomicU8 = AtomicU8::new(0xFF);

    let state = query_window_state(window);
    #[cfg(target_os = "windows")]
    win32_sync_dwm_frame(window, CURRENT_WINDOW_IS_FULL.load(Ordering::Relaxed));

    let bits = state.bits();
    let prev = LAST_STATE_BITS.swap(bits, Ordering::Relaxed);
    if force || prev != bits {
        let _ = window.emit("window-state-changed", state);
    }
    state
}

#[tauri::command]
async fn get_window_state(window: tauri::WebviewWindow) -> Result<WindowFrameState, String> {
    let state = query_window_state(&window);
    #[cfg(target_os = "windows")]
    win32_sync_dwm_frame(&window, CURRENT_WINDOW_IS_FULL.load(Ordering::Relaxed));
    Ok(state)
}

#[tauri::command]
async fn toggle_maximize_window(window: tauri::WebviewWindow) -> Result<WindowFrameState, String> {
    if window.is_fullscreen().unwrap_or(false) {
        window
            .set_fullscreen(false)
            .map_err(|e| format!("Failed to exit fullscreen: {e}"))?;
        let state = WindowFrameState {
            mode: current_window_mode_str(),
            maximized: false,
            fullscreen: false,
            snapped: false,
        };
        let _ = window.emit("window-state-changed", state);
        return Ok(state);
    }

    let is_max = query_window_state(&window).maximized;
    let next_max = !is_max;
    if is_max {
        window
            .unmaximize()
            .map_err(|e| format!("Failed to unmaximize window: {e}"))?;
    } else {
        window
            .maximize()
            .map_err(|e| format!("Failed to maximize window: {e}"))?;
    }
    let state = WindowFrameState {
        mode: current_window_mode_str(),
        maximized: next_max,
        fullscreen: false,
        snapped: false,
    };
    let _ = window.emit("window-state-changed", state);
    Ok(state)
}

#[tauri::command]
async fn toggle_fullscreen_window(window: tauri::WebviewWindow) -> Result<WindowFrameState, String> {
    let next_fs = !window.is_fullscreen().unwrap_or(false);
    window
        .set_fullscreen(next_fs)
        .map_err(|e| format!("Failed to toggle fullscreen: {e}"))?;
    let state = WindowFrameState {
        mode: current_window_mode_str(),
        maximized: false,
        fullscreen: next_fs,
        snapped: false,
    };
    let _ = window.emit("window-state-changed", state);
    Ok(state)
}

const TRAY_MENU_W: f64 = 224.0;
const TRAY_MENU_H: f64 = 196.0;

static LAST_TRAY_BLUR_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct TrayMenuState {
    theme: String,
    connected: bool,
    device_name: String,
    is_compact: bool,
    is_muted: bool,
    is_visible: bool,
}

fn build_tray_menu_state_nonblocking(app: &AppHandle) -> Option<TrayMenuState> {
    let state = app.state::<AppState>();
    let default_theme = if cfg!(target_os = "macos") { "liquidglass" } else { "obsidian" };
    let (theme, connected, is_muted) = match state.store.try_lock() {
        Ok(st) => {
            let theme = st
                .config
                .ui_prefs
                .get("theme")
                .and_then(|v| v.as_str())
                .unwrap_or(default_theme)
                .to_string();
            let muted = st.get_int_val(&st.main_mute_path) != 0
                || st.get_int_val(&st.global_mute_path) != 0;
            (theme, st.connected, muted)
        }
        Err(_) => return None,
    };
    let device_name = match state.backend_info.try_lock() {
        Ok(bi) => bi.device_name.clone(),
        Err(_) => return None,
    };
    let is_visible = app
        .get_webview_window("main")
        .and_then(|w| w.is_visible().ok())
        .unwrap_or(false);
    Some(TrayMenuState {
        theme,
        connected,
        device_name,
        is_compact: !CURRENT_WINDOW_IS_FULL.load(Ordering::Relaxed),
        is_muted,
        is_visible,
    })
}

async fn build_tray_menu_state_async(app: &AppHandle) -> TrayMenuState {
    let state = app.state::<AppState>();
    let (theme, connected, is_muted) = {
        let st = state.store.lock().await;
        let default_theme = if cfg!(target_os = "macos") { "liquidglass" } else { "obsidian" };
        let theme = st
            .config
            .ui_prefs
            .get("theme")
            .and_then(|v| v.as_str())
            .unwrap_or(default_theme)
            .to_string();
        let muted = st.get_int_val(&st.main_mute_path) != 0
            || st.get_int_val(&st.global_mute_path) != 0;
        (theme, st.connected, muted)
    };
    let device_name = {
        let bi = state.backend_info.lock().await;
        bi.device_name.clone()
    };
    let is_visible = app
        .get_webview_window("main")
        .and_then(|w| w.is_visible().ok())
        .unwrap_or(false);
    TrayMenuState {
        theme,
        connected,
        device_name,
        is_compact: !CURRENT_WINDOW_IS_FULL.load(Ordering::Relaxed),
        is_muted,
        is_visible,
    }
}

fn ensure_tray_menu_window(app: &AppHandle) -> Option<tauri::WebviewWindow> {
    if let Some(existing) = app.get_webview_window("tray-menu") {
        return Some(existing);
    }
    let builder = tauri::WebviewWindowBuilder::new(
        app,
        "tray-menu",
        tauri::WebviewUrl::App("tray-menu.html".into()),
    )
    .title("iD Interface Menu")
    .inner_size(TRAY_MENU_W, TRAY_MENU_H)
    .resizable(false)
    .decorations(false)
    .transparent(true)
    .shadow(false)
    .skip_taskbar(true)
    .always_on_top(true)
    .visible(false);

    let win = builder.build().ok()?;
    #[cfg(target_os = "windows")]
    if let Ok(hwnd) = win.hwnd() {
        win32_frame::apply_transparent_popup_dwm(hwnd.0);
    }
    Some(win)
}

fn show_tray_menu_at(app: &AppHandle, click_pos: PhysicalPosition<f64>) {
    let Some(tray_win) = ensure_tray_menu_window(app) else {
        return;
    };

    if tray_win.is_visible().unwrap_or(false) {
        let _ = tray_win.hide();
        return;
    }

    // If the popup just closed from clicking the tray icon on mouse-down, treat as toggle-close
    if now_epoch_ms().saturating_sub(LAST_TRAY_BLUR_MS.load(Ordering::Relaxed)) < 160 {
        return;
    }

    let scale = tray_win.scale_factor().unwrap_or(1.0);
    let phys_w = (TRAY_MENU_W * scale).round() as i32;
    let phys_h = (TRAY_MENU_H * scale).round() as i32;
    let cx = click_pos.x.round() as i32;
    let cy = click_pos.y.round() as i32;

    let mut target_x = cx - phys_w / 2;
    let mut target_y = cy - phys_h - 6;

    if let Ok(monitors) = tray_win.available_monitors() {
        let hit_mon = monitors
            .iter()
            .find(|m| {
                let mp = m.position();
                let ms = m.size();
                cx >= mp.x
                    && cx < mp.x + ms.width as i32
                    && cy >= mp.y
                    && cy < mp.y + ms.height as i32
            })
            .or_else(|| monitors.first());

        if let Some(mon) = hit_mon {
            let mp = mon.position();
            let ms = mon.size();
            let mon_r = mp.x + ms.width as i32;
            let mon_b = mp.y + ms.height as i32;
            let pad = (8.0 * scale).round() as i32;

            // Open above cursor for bottom taskbars (Windows) and below cursor for top bars (macOS)
            if cy > mp.y + (ms.height as i32) / 2 {
                target_y = cy - phys_h - (6.0 * scale).round() as i32;
            } else {
                target_y = cy + (6.0 * scale).round() as i32;
            }
            target_x = target_x.clamp(mp.x + pad, (mon_r - phys_w - pad).max(mp.x + pad));
            target_y = target_y.clamp(mp.y + pad, (mon_b - phys_h - pad).max(mp.y + pad));
        }
    }

    set_window_rect_atomic(&tray_win, PhysicalPosition::new(target_x, target_y), phys_w, phys_h);
    if let Some(menu_state) = build_tray_menu_state_nonblocking(app) {
        let _ = tray_win.emit("tray-menu-state", menu_state);
    } else {
        // Store mutex was momentarily contended on the GUI thread; push authoritative state asynchronously
        let app_clone = app.clone();
        let win_clone = tray_win.clone();
        tauri::async_runtime::spawn(async move {
            let menu_state = build_tray_menu_state_async(&app_clone).await;
            let _ = win_clone.emit("tray-menu-state", menu_state);
        });
    }
    let _ = tray_win.show();
    let _ = tray_win.set_focus();
}

#[tauri::command]
async fn get_tray_menu_state(app: AppHandle) -> Result<TrayMenuState, String> {
    Ok(build_tray_menu_state_async(&app).await)
}

#[tauri::command]
async fn hide_tray_menu(app: AppHandle) -> Result<(), String> {
    if let Some(w) = app.get_webview_window("tray-menu") {
        let _ = w.hide();
    }
    Ok(())
}

#[tauri::command]
async fn tray_menu_action(
    action: String,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    if let Some(w) = app.get_webview_window("tray-menu") {
        let _ = w.hide();
    }
    match action.as_str() {
        "show" => {
            show_main_window(&app);
        }
        "toggle_mode" => {
            show_main_window(&app);
            if let Some(main_w) = app.get_webview_window("main") {
                let _ = main_w.emit("tray-toggle-mode", ());
            }
        }
        "toggle_mute" => {
            let changes = {
                let mut st = state.store.lock().await;
                let mut out: Vec<(Vec<usize>, JuceVar)> = Vec::new();
                if st.pending_switch_id.is_none() {
                    let global_muted = st.get_int_val(&st.global_mute_path) != 0;
                    let main_muted = st.get_int_val(&st.main_mute_path) != 0;
                    if global_muted {
                        // Tray menu shows "MUTED" when either Global Mute or Main Mute is active;
                        // clicking it while Global Mute is active must unmute rather than muting Main.
                        if let Some(gp) = st.global_mute_path.clone() {
                            out.push((gp, JuceVar::Int(0)));
                        }
                        if main_muted {
                            if let Some(mp) = st.main_mute_path.clone() {
                                out.push((mp, JuceVar::Int(0)));
                            }
                        }
                    } else if let Some(path) = st.main_mute_path.clone() {
                        let next = if main_muted { 0 } else { 1 };
                        out.push((path, JuceVar::Int(next)));
                    }
                    let mut config_dirty = false;
                    for (path, val) in &out {
                        if let Some(root) = st.root.as_mut() {
                            if let Some(node) = root.get_path_mut(path) {
                                node.props.insert("value".into(), val.clone());
                            }
                        }
                        if st.record_engine_setting(path, val) {
                            config_dirty = true;
                        }
                    }
                    if config_dirty {
                        st.save_current_config();
                    }
                }
                out
            };
            for (path, val) in changes {
                let _ = state.cmd_tx.send(OutboundPropertyChange {
                    path: path.clone(),
                    prop: "value".into(),
                    value: val.clone(),
                });
                let _ = app.emit(
                    "param-changed",
                    ParamChangeEvent {
                        path,
                        prop: "value".into(),
                        value: val.to_json(),
                    },
                );
            }
        }
        "quit" => {
            let snap = app.get_webview_window("main").map(|w| snapshot_window_bounds(&w));
            {
                let mut st = state.store.lock().await;
                if let Some(ref s) = snap {
                    apply_window_bounds(s, &mut st.config);
                }
                st.save_current_config();
            }
            finish_quit(app.clone()).await;
        }
        _ => {}
    }
    Ok(())
}

fn show_main_window(app: &AppHandle) {
    UI_SURFACE_ACTIVE.store(true, Ordering::Relaxed);
    #[cfg(target_os = "macos")]
    {
        let _ = app.set_activation_policy(tauri::ActivationPolicy::Regular);
    }
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

fn close_action_pref_key() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "closeActionMac"
    }
    #[cfg(not(target_os = "macos"))]
    {
        "closeActionWin"
    }
}

#[tauri::command]
async fn hide_to_tray(
    app: AppHandle,
    window: tauri::WebviewWindow,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let snap = snapshot_window_bounds(&window);
    {
        let mut st = state.store.lock().await;
        apply_window_bounds(&snap, &mut st.config);
        st.save_current_config();
    }
    UI_SURFACE_ACTIVE.store(false, Ordering::Relaxed);
    window
        .hide()
        .map_err(|e| format!("Failed to hide window: {e}"))?;
    #[cfg(target_os = "macos")]
    {
        let _ = app.set_activation_policy(tauri::ActivationPolicy::Accessory);
    }
    let _ = app;
    Ok(())
}

#[tauri::command]
async fn quit_app(
    app: AppHandle,
    window: tauri::WebviewWindow,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let snap = snapshot_window_bounds(&window);
    {
        let mut st = state.store.lock().await;
        apply_window_bounds(&snap, &mut st.config);
        st.save_current_config();
    }
    finish_quit(app).await;
    Ok(())
}

/// Let the USB worker release any open device handle cleanly, then exit.
/// Uses `app.exit(0)` (not a window close) because the hidden tray-menu window would otherwise
/// keep the process alive headless after the main window is destroyed.
async fn finish_quit(app: AppHandle) {
    UI_SURFACE_ACTIVE.store(false, Ordering::Relaxed);
    let _ = tokio::task::spawn_blocking(wait_for_usb_worker_shutdown).await;
    app.exit(0);
}

#[tauri::command]
async fn install_app_update(
    portable_url: String,
    setup_url: String,
    fallback_url: String,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<String, String> {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let allowed = |u: &str| {
            u.starts_with("https://github.com/1ps3/iD-Interface/releases/download/")
                && !u.contains("..")
                && u.is_ascii()
                && !u.chars().any(|c| c.is_whitespace() || c.is_control())
        };

        let cur_exe = std::env::current_exe().map_err(|e| format!("current_exe failed: {e}"))?;
        let cur_dir = cur_exe.parent().ok_or("missing exe dir")?;
        let in_prog_files = cur_exe
            .to_string_lossy()
            .to_ascii_lowercase()
            .contains("\\program files");

        // Flush local config before replacing/restarting (onboard flash is manual-only)
        let snap = app.get_webview_window("main").map(|w| snapshot_window_bounds(&w));
        {
            let mut st = state.store.lock().await;
            if let Some(ref s) = snap {
                apply_window_bounds(s, &mut st.config);
            }
            st.save_current_config();
        }

        // Portable mode: download new exe next to current exe, swap & relaunch automatically
        if !in_prog_files && allowed(&portable_url) {
            let new_exe = cur_dir.join("id-interface.exe.update");
            let dl_url = portable_url.clone();
            let dl_out = new_exe.clone();
            let dl = tokio::task::spawn_blocking(move || {
                std::process::Command::new("powershell")
                    .args([
                        "-NoProfile",
                        "-NonInteractive",
                        "-Command",
                        "$ProgressPreference='SilentlyContinue'; [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12; Invoke-WebRequest -UseBasicParsing -Uri $env:ID_UPD_URL -OutFile $env:ID_UPD_OUT",
                    ])
                    .env("ID_UPD_URL", &dl_url)
                    .env("ID_UPD_OUT", &dl_out)
                    .creation_flags(CREATE_NO_WINDOW)
                    .status()
            })
            .await
            .map_err(|e| format!("download join error: {e}"))?
            .map_err(|e| format!("download failed: {e}"))?;

            if !dl.success() {
                let _ = std::fs::remove_file(&new_exe);
                return Err("Failed to download update binary".into());
            }
            // Sanity-check valid PE executable header ("MZ") & non-trivial size
            let meta = std::fs::metadata(&new_exe).map_err(|e| format!("stat failed: {e}"))?;
            let header = std::fs::read(&new_exe)
                .map(|b| b.len() >= 2 && b[0] == b'M' && b[1] == b'Z')
                .unwrap_or(false);
            if meta.len() < 500_000 || !header {
                let _ = std::fs::remove_file(&new_exe);
                return Err("Downloaded file is not a valid Windows executable".into());
            }

            let cur_clean = cur_exe
                .to_string_lossy()
                .trim_start_matches(r"\\?\")
                .to_string();
            let new_clean = new_exe
                .to_string_lossy()
                .trim_start_matches(r"\\?\")
                .to_string();
            std::process::Command::new("powershell")
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-WindowStyle",
                    "Hidden",
                    "-Command",
                    "for ($i=0; $i -lt 10; $i++) { Start-Sleep -Milliseconds 400; try { Move-Item -Force -LiteralPath $env:ID_UPD_SRC -Destination $env:ID_UPD_DST -ErrorAction Stop; break } catch {} }; Start-Process -FilePath $env:ID_UPD_DST",
                ])
                .env("ID_UPD_SRC", &new_clean)
                .env("ID_UPD_DST", &cur_clean)
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
                .map_err(|e| format!("Failed to spawn updater: {e}"))?;

            tokio::time::sleep(Duration::from_millis(80)).await;
            let _ = tokio::task::spawn_blocking(wait_for_usb_worker_shutdown).await;
            app.exit(0);
            return Ok("restarting".into());
        }

        // Installed copy (Program Files): download & launch the NSIS installer directly
        if allowed(&setup_url) {
            let tmp_setup = std::env::temp_dir().join("iD-Interface-setup.exe");
            let dl_url = setup_url.clone();
            let dl_out = tmp_setup.clone();
            let dl = tokio::task::spawn_blocking(move || {
                std::process::Command::new("powershell")
                    .args([
                        "-NoProfile",
                        "-NonInteractive",
                        "-Command",
                        "$ProgressPreference='SilentlyContinue'; [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12; Invoke-WebRequest -UseBasicParsing -Uri $env:ID_UPD_URL -OutFile $env:ID_UPD_OUT",
                    ])
                    .env("ID_UPD_URL", &dl_url)
                    .env("ID_UPD_OUT", &dl_out)
                    .creation_flags(CREATE_NO_WINDOW)
                    .status()
            })
            .await
            .map_err(|e| format!("download join error: {e}"))?
            .map_err(|e| format!("download failed: {e}"))?;

            if dl.success() && tmp_setup.exists() {
                let valid_pe = std::fs::metadata(&tmp_setup)
                    .map(|m| m.len() >= 500_000)
                    .unwrap_or(false)
                    && std::fs::read(&tmp_setup)
                        .map(|b| b.len() >= 2 && b[0] == b'M' && b[1] == b'Z')
                        .unwrap_or(false);
                if !valid_pe {
                    let _ = std::fs::remove_file(&tmp_setup);
                    return Err("Downloaded installer is not a valid Windows executable".into());
                }
                let _ = std::process::Command::new(&tmp_setup).spawn();
                tokio::time::sleep(Duration::from_millis(80)).await;
                let _ = tokio::task::spawn_blocking(wait_for_usb_worker_shutdown).await;
                app.exit(0);
                return Ok("restarting".into());
            }
            let _ = std::fs::remove_file(&tmp_setup);
        }

        open_external_url(fallback_url).await?;
        Ok("browser".into())
    }

    #[cfg(target_os = "macos")]
    {
        let _ = (portable_url, setup_url);
        let allowed = fallback_url.starts_with("https://github.com/1ps3/iD-Interface/releases/download/")
            && !fallback_url.contains("..")
            && fallback_url.is_ascii()
            && !fallback_url.chars().any(|c| c.is_whitespace() || c.is_control());
        if !allowed || !fallback_url.to_ascii_lowercase().ends_with(".dmg") {
            open_external_url(fallback_url).await?;
            return Ok("browser".into());
        }

        // Locate enclosing .app bundle (e.g. /Applications/iD Interface.app)
        let cur_exe = std::env::current_exe().map_err(|e| format!("current_exe failed: {e}"))?;
        let app_bundle = cur_exe
            .ancestors()
            .find(|p| p.extension().and_then(|e| e.to_str()) == Some("app"))
            .map(|p| p.to_path_buf());
        let Some(app_bundle) = app_bundle else {
            open_external_url(fallback_url).await?;
            return Ok("browser".into());
        };

        // Flush local config before replacing/restarting (onboard flash is manual-only)
        let snap = app.get_webview_window("main").map(|w| snapshot_window_bounds(&w));
        {
            let mut st = state.store.lock().await;
            if let Some(ref s) = snap {
                apply_window_bounds(s, &mut st.config);
            }
            st.save_current_config();
        }

        let tmp_dmg = std::env::temp_dir().join("id-interface-update.dmg");
        let dmg_str = tmp_dmg.to_string_lossy().to_string();
        let url_clone = fallback_url.clone();
        let dl = tokio::task::spawn_blocking(move || {
            std::process::Command::new("curl")
                .args(["-fSL", "-o", &dmg_str, &url_clone])
                .status()
        })
        .await
        .map_err(|e| format!("download join error: {e}"))?
        .map_err(|e| format!("download failed: {e}"))?;

        if !dl.success() || std::fs::metadata(&tmp_dmg).map(|m| m.len()).unwrap_or(0) < 500_000 {
            let _ = std::fs::remove_file(&tmp_dmg);
            open_external_url(fallback_url).await?;
            return Ok("browser".into());
        }

        let mnt_dir = std::env::temp_dir().join("id-interface-update-mnt");
        let script_path = std::env::temp_dir().join("id-interface-updater.sh");
        let log_path = std::env::temp_dir().join("id-interface-updater.log");
        let app_esc = app_bundle.to_string_lossy().replace('\'', "'\\''");
        let dmg_esc = tmp_dmg.to_string_lossy().replace('\'', "'\\''");
        let mnt_esc = mnt_dir.to_string_lossy().replace('\'', "'\\''");
        let script_esc = script_path.to_string_lossy().replace('\'', "'\\''");
        let log_esc = log_path.to_string_lossy().replace('\'', "'\\''");
        let pid = std::process::id();
        let script = format!(
            "#!/bin/sh\n\
             for i in $(seq 1 60); do kill -0 {pid} 2>/dev/null || break; sleep 0.1; done\n\
             rm -rf '{mnt}' '{mnt}-stage'\n\
             mkdir -p '{mnt}' '{mnt}-stage'\n\
             hdiutil attach '{dmg}' -nobrowse -quiet -mountpoint '{mnt}' || exit 1\n\
             NEW_APP=$(find '{mnt}' -maxdepth 2 -name '*.app' | head -n 1)\n\
             if [ -n \"$NEW_APP\" ]; then\n\
               STAGE_APP='{mnt}-stage/iD Interface.app'\n\
               rm -rf '{app}.old'\n\
               if ditto \"$NEW_APP\" \"$STAGE_APP\" && [ -f \"$STAGE_APP/Contents/Info.plist\" ]; then\n\
                 if mv '{app}' '{app}.old'; then\n\
                   if mv \"$STAGE_APP\" '{app}'; then\n\
                     rm -rf '{app}.old'\n\
                     xattr -dr com.apple.quarantine '{app}' 2>/dev/null || true\n\
                     touch '{app}'\n\
                     /System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister -f '{app}' 2>/dev/null || true\n\
                   else\n\
                     mv '{app}.old' '{app}' 2>/dev/null || true\n\
                   fi\n\
                 fi\n\
               fi\n\
             fi\n\
             hdiutil detach '{mnt}' -quiet 2>/dev/null || true\n\
             rm -rf '{mnt}' '{mnt}-stage' '{dmg}'\n\
             sleep 0.4\n\
             open '{app}' || open -n '{app}'\n\
             rm -f '{script}'\n",
            pid = pid,
            mnt = mnt_esc,
            dmg = dmg_esc,
            app = app_esc,
            script = script_esc,
        );

        std::fs::write(&script_path, &script)
            .map_err(|e| format!("Failed to write macOS updater script: {e}"))?;

        let launch_cmd = format!("nohup /bin/sh '{}' >'{}' 2>&1 &", script_esc, log_esc);
        std::process::Command::new("/bin/sh")
            .args(["-c", &launch_cmd])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|e| format!("Failed to spawn macOS updater: {e}"))?;

        tokio::time::sleep(Duration::from_millis(120)).await;
        let _ = tokio::task::spawn_blocking(wait_for_usb_worker_shutdown).await;
        app.exit(0);
        Ok("restarting".into())
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let _ = (portable_url, setup_url, app, state);
        open_external_url(fallback_url).await?;
        Ok("browser".into())
    }
}

#[tauri::command]
async fn open_external_url(url: String) -> Result<(), String> {
    if !url.starts_with("https://") && !url.starts_with("http://") {
        return Err("Only http/https URLs are allowed".into());
    }
    if url.chars().any(|c| c.is_control()) {
        return Err("Invalid characters in URL".into());
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "shell32")]
        extern "system" {
            fn ShellExecuteW(
                hwnd: *mut std::ffi::c_void,
                lp_operation: *const u16,
                lp_file: *const u16,
                lp_parameters: *const u16,
                lp_directory: *const u16,
                n_show_cmd: i32,
            ) -> isize;
        }
        const SW_SHOWNORMAL: i32 = 1;
        let op: Vec<u16> = std::ffi::OsStr::new("open")
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let target: Vec<u16> = std::ffi::OsStr::new(&url)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let rc = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                op.as_ptr(),
                target.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        if rc <= 32 {
            return Err(format!("Failed to open URL (ShellExecuteW code {rc})"));
        }
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(&url)
            .spawn()
            .map_err(|e| format!("Failed to open URL: {e}"))?;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-open")
            .arg(&url)
            .spawn()
            .map_err(|e| format!("Failed to open URL: {e}"))?;
    }
    Ok(())
}

fn generate_peer_id() -> [u8; 6] {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x1d20_0001_0001);
    let pid = std::process::id() as u64;
    let mut x = nanos ^ pid.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 31;
    let b = x.to_be_bytes();
    [b[2], b[3], b[4], b[5], b[6], b[7]]
}

fn spawn_mdns_browser(addr_tx: watch::Sender<Option<SocketAddr>>) {
    // On macOS, Apple's mDNSResponder + Local Network privacy often blocks raw multicast
    // sockets or LAN IPs. Probe the local AudientDeviceManager listening TCP port directly
    // via `lsof` and connect over 127.0.0.1 so macOS connects reliably even with Wi-Fi off.
    #[cfg(target_os = "macos")]
    {
        let mac_tx = addr_tx.clone();
        std::thread::spawn(move || {
            let mut last_port: Option<u16> = None;
            while !APP_EXITING.load(Ordering::Relaxed) {
                if DIRECT_USB_ACTIVE.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(500));
                    continue;
                }
                let mut found: Option<u16> = None;
                if let Ok(out) = std::process::Command::new("lsof")
                    .args(["-nP", "-a", "-c", "AudientDevice", "-iTCP", "-sTCP:LISTEN"])
                    .output()
                {
                    let stdout = String::from_utf8_lossy(&out.stdout);
                    for line in stdout.lines().skip(1) {
                        // Look for `*:PORT (LISTEN)` or `127.0.0.1:PORT (LISTEN)`
                        if let Some(listen_part) = line.split_whitespace().rev().nth(1) {
                            if let Some(port_str) = listen_part.rsplit(':').next() {
                                if let Ok(p) = port_str.parse::<u16>() {
                                    if p >= 1024 {
                                        found = Some(p);
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
                if let Some(p) = found {
                    if last_port != Some(p) {
                        last_port = Some(p);
                        let _ = mac_tx.send(Some(SocketAddr::new(
                            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
                            p,
                        )));
                    }
                } else if last_port.take().is_some() {
                    let _ = mac_tx.send(None);
                }
                std::thread::sleep(Duration::from_millis(1200));
            }
        });
    }

    std::thread::spawn(move || {
        // Keep `addr_tx` alive and retry with backoff if mDNS init fails so `run_adm_session`
        // never enters a tight `RecvError` spin loop.
        loop {
            // Defer starting mDNS multicast sockets while Direct USB mode is active so Direct USB
            // users never trigger Windows Firewall prompts or background mDNS traffic.
            while DIRECT_USB_ACTIVE.load(Ordering::Relaxed) {
                if APP_EXITING.load(Ordering::Relaxed) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(500));
            }
            if APP_EXITING.load(Ordering::Relaxed) {
                return;
            }
            let Ok(mdns) = ServiceDaemon::new() else {
                std::thread::sleep(Duration::from_secs(5));
                continue;
            };
            let Ok(receiver) = mdns.browse("_adm._tcp.local.") else {
                let _ = mdns.shutdown();
                std::thread::sleep(Duration::from_secs(5));
                continue;
            };

            while let Ok(event) = receiver.recv() {
                if APP_EXITING.load(Ordering::Relaxed) {
                    let _ = mdns.shutdown();
                    return;
                }
                match event {
                    ServiceEvent::ServiceResolved(info) => {
                        // Only connect to AudientDeviceManager (TXT type=Server), never to iD Control clients
                        let is_server = info
                            .get_property_val_str("type")
                            .map(|t| t.eq_ignore_ascii_case("Server"))
                            .unwrap_or_else(|| info.get_fullname().starts_with("ADM"));
                        if !is_server {
                            continue;
                        }
                        let port = info.get_port();
                        // Always connect over local loopback so we never hijack a neighbor's interface on shared studio Wi-Fi
                        let ip = std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
                        let _ = addr_tx.send(Some(SocketAddr::new(ip, port)));
                    }
                    ServiceEvent::ServiceRemoved(_, fullname) => {
                        if fullname.starts_with("ADM") {
                            let _ = addr_tx.send(None);
                        }
                    }
                    _ => {}
                }
            }
            let _ = mdns.shutdown();
            if APP_EXITING.load(Ordering::Relaxed) {
                return;
            }
            std::thread::sleep(Duration::from_secs(5));
        }
    });
}

async fn emit_disconnected(app: &AppHandle, store: &Arc<Mutex<AdmStore>>) {
    {
        let mut st = store.lock().await;
        st.connected = false;
        st.root = None;
        st.device_path = None;
    }
    let silent = MeterFrame::silent();
    let _ = app.emit("adm-status", false);
    let _ = app.emit("meter-levels", silent.main_stereo());
    let _ = app.emit("meter-frame", &silent);
}

async fn handle_adm_frame(
    app: &AppHandle,
    store: &Arc<Mutex<AdmStore>>,
    backend_info: &Arc<Mutex<BackendInfo>>,
    cmd_tx: &mpsc::UnboundedSender<OutboundPropertyChange>,
    frame: &[u8],
) {
    if frame.len() < 17 {
        return;
    }
    match frame[16] {
        0x68 => {
            if let Some(tree) = parse_full_sync_frame(frame) {
                let adm_dev_name = tree
                    .find_device_path()
                    .and_then(|dp| tree.get_path(&dp))
                    .and_then(|n| n.props.get("name"))
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                let (has_dev, snapshot, current_db, restore_cmds) = {
                    let mut st = store.lock().await;
                    st.load_tree(tree);
                    let has_dev = st.device_path.is_some();
                    st.connected = has_dev;
                    let restore_cmds = if has_dev {
                        st.build_startup_restore_cmds()
                    } else {
                        Vec::new()
                    };
                    (has_dev, st.snapshot(), st.current_db, restore_cmds)
                };
                {
                    let mut bi = backend_info.lock().await;
                    bi.active_engine = "adm".into();
                    bi.device_id.clear();
                    bi.serial.clear();
                    bi.device_name = adm_dev_name.unwrap_or_else(|| "Audient".into());
                    let _ = app.emit("backend-info", &*bi);
                }
                let _ = app.emit("adm-status", has_dev);
                for cmd in restore_cmds {
                    let _ = cmd_tx.send(cmd);
                }
                if has_dev {
                    let _ = app.emit("volume-changed", current_db);
                    if let Some(snap) = snapshot {
                        let _ = app.emit("state-snapshot", &snap);
                    }
                }
            }
        }
        0x69 => {
            let changes = parse_diff_frame(frame);
            if changes.is_empty() {
                return;
            }

            let mut param_events: Vec<ParamChangeEvent> = Vec::new();
            let mut auto_cmds: Vec<(Vec<usize>, JuceVar)> = Vec::new();
            let mut scene_toggle: Option<usize> = None;
            let mut hp1_db: Option<f64> = None;
            let mut needs_snapshot = changes.len() > 16;
            let mut structural_change = false;
            let mut tree_already_loaded = false;

            let snapshot = {
                let mut st = store.lock().await;
                for change in changes {
                    match change {
                        SyncChange::PropertyChanged { path, prop, value } => {
                            let json_val = value.to_json();
                            if let Some(root) = st.root.as_mut() {
                                if let Some(node) = root.get_path_mut(&path) {
                                    node.props.insert(prop.clone(), value.clone());
                                }
                            }

                            // Intercept physical Function button presses for Custom Studio Actions
                            // (Custom Studio Actions are exclusive to Direct USB mode)
                            if prop == "value"
                                && st.config.backend_mode == BackendMode::DirectUsb
                                && st.custom_fn_mode != CustomFnMode::None
                                && st.fn_active_path.as_ref() == Some(&path)
                            {
                                if let Some(active) = value.as_i64() {
                                    let (cmds, sc) = st.apply_custom_fn_trigger(active != 0);
                                    auto_cmds.extend(cmds);
                                    if sc.is_some() {
                                        scene_toggle = sc;
                                    }
                                }
                            }

                            if path == st.hp1_vol_path && prop == "value" {
                                if let Some(db) = value.as_f64() {
                                    let clamped = db.clamp(-128.0, 0.0);
                                    st.current_db = clamped;
                                    hp1_db = Some(clamped);
                                }
                            }

                            if prop == "value" && st.startup_restored {
                                if st.record_engine_setting(&path, &value) {
                                    st.save_current_config();
                                }
                            }

                            if !needs_snapshot {
                                param_events.push(ParamChangeEvent {
                                    path,
                                    prop,
                                    value: json_val,
                                });
                            }
                        }
                        other => {
                            needs_snapshot = true;
                            if let Some(root) = st.root.as_mut() {
                                apply_sync_change(root, &other);
                                structural_change = true;
                            } else if let SyncChange::FullSync(tree) = other {
                                st.load_tree(tree);
                                structural_change = true;
                                tree_already_loaded = true;
                            }
                        }
                    }
                }
                // Child add/remove/move or a full re-sync shifts tree indices, so re-resolve every
                // cached param path (HP1 vol, Main Mute, FnActive, SR, ...) against the new layout.
                let mut conn_transition: Option<(bool, Option<String>)> = None;
                if structural_change {
                    let was_conn = st.connected;
                    if !tree_already_loaded {
                        if let Some(tree) = st.root.take() {
                            st.load_tree(tree);
                        }
                    }
                    let now_conn = st.device_path.is_some();
                    st.connected = now_conn;
                    if now_conn != was_conn {
                        let dev_nm = st
                            .device_path
                            .as_ref()
                            .and_then(|dp| st.root.as_ref()?.get_path(dp))
                            .and_then(|n| n.props.get("name"))
                            .and_then(|v| v.as_str())
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty());
                        conn_transition = Some((now_conn, dev_nm));
                    }
                }
                let snap = if needs_snapshot { st.snapshot() } else { None };
                (snap, conn_transition)
            };
            let (snapshot, conn_transition) = snapshot;

            if let Some((now_conn, dev_nm)) = conn_transition {
                {
                    let mut bi = backend_info.lock().await;
                    bi.device_name = dev_nm.unwrap_or_else(|| "Audient".into());
                    let _ = app.emit("backend-info", &*bi);
                }
                let _ = app.emit("adm-status", now_conn);
                if !now_conn {
                    let silent = MeterFrame::silent();
                    let _ = app.emit("meter-levels", silent.main_stereo());
                    let _ = app.emit("meter-frame", &silent);
                }
            }

            if let Some(snap) = snapshot {
                let _ = app.emit("state-snapshot", &snap);
            } else {
                for ev in param_events {
                    let _ = app.emit("param-changed", &ev);
                }
            }
            if let Some(db) = hp1_db {
                let _ = app.emit("volume-changed", db);
            }
            for (tp, mv) in auto_cmds {
                let json_mv = mv.to_json();
                let _ = cmd_tx.send(OutboundPropertyChange {
                    path: tp.clone(),
                    prop: "value".into(),
                    value: mv,
                });
                let _ = app.emit(
                    "param-changed",
                    &ParamChangeEvent {
                        path: tp,
                        prop: "value".into(),
                        value: json_mv,
                    },
                );
            }
            if let Some(sc_idx) = scene_toggle {
                let _ = app.emit("fn-toggle-scene", sc_idx);
            }
        }
        _ => {}
    }
}

async fn run_direct_usb_session(
    app: &AppHandle,
    mode_rx: &mut watch::Receiver<BackendMode>,
    cmd_rx: &mut mpsc::UnboundedReceiver<OutboundPropertyChange>,
    store: &Arc<Mutex<AdmStore>>,
    backend_info: &Arc<Mutex<BackendInfo>>,
) {
    struct DirectSessionGuard;
    impl Drop for DirectSessionGuard {
        fn drop(&mut self) {
            DIRECT_USB_ACTIVE.store(false, Ordering::Relaxed);
        }
    }
    DIRECT_USB_ACTIVE.store(true, Ordering::Relaxed);
    let _session_guard = DirectSessionGuard;
    while cmd_rx.try_recv().is_ok() {}
    {
        let mut bi = backend_info.lock().await;
        bi.active_engine = "direct_usb".into();
        bi.device_id.clear();
        bi.serial.clear();
        bi.device_name = "Audient".into();
        let _ = app.emit("backend-info", &*bi);
    }

    #[derive(Clone, Default)]
    struct WorkerProfiles {
        devices: BTreeMap<String, DeviceProfileConfig>,
        legacy_direct: DirectUsbSettings,
        legacy_custom_fn: CustomFnMode,
    }

    impl WorkerProfiles {
        fn from_store(st: &AdmStore) -> Self {
            let mut devices = st.config.devices.clone();
            if !st.active_device_id.is_empty() {
                let entry = devices.entry(st.active_device_id.clone()).or_default();
                entry.direct_usb = st.config.direct_usb.clone();
                entry.custom_fn_mode = st.custom_fn_mode;
            }
            Self {
                devices,
                legacy_direct: st.config.direct_usb.clone(),
                legacy_custom_fn: st.custom_fn_mode,
            }
        }

        fn profile_for(&self, device_id: &str) -> (DirectUsbSettings, Option<[u8; 4]>) {
            if let Some(p) = self.devices.get(device_id) {
                (p.direct_usb.clone(), custom_fn_binding(p.custom_fn_mode))
            } else if device_id.to_ascii_uppercase().starts_with("USB\\") && self.devices.len() == 1 {
                if let Some(p) = self.devices.values().next() {
                    if p.direct_usb.initialized {
                        return (p.direct_usb.clone(), custom_fn_binding(p.custom_fn_mode));
                    }
                }
                (DirectUsbSettings::default(), None)
            } else if self.devices.is_empty() && self.legacy_direct.initialized {
                (
                    self.legacy_direct.clone(),
                    custom_fn_binding(self.legacy_custom_fn),
                )
            } else {
                (DirectUsbSettings::default(), None)
            }
        }
    }

    enum UsbEvent {
        DeviceList(Vec<UsbDeviceInfo>),
        Connected {
            tree: ValueTreeNode,
            info: UsbDeviceInfo,
            from_boot_reload: bool,
        },
        SwitchCleared {
            device_id: String,
        },
        ParamUpdated {
            device_id: String,
            path: Vec<usize>,
            value: JuceVar,
        },
        Meters {
            device_id: String,
            frame: MeterFrame,
        },
        Disconnected {
            device_id: Option<String>,
        },
    }

    enum UsbCmd {
        SetParam {
            device_id: String,
            path: Vec<usize>,
            value: JuceVar,
            tree: ValueTreeNode,
        },
        SetFnKeyMode {
            device_id: String,
            mode: i32,
            custom: Option<[u8; 4]>,
        },
        SaveBootState {
            device_id: String,
        },
        LoadBootState {
            device_id: String,
        },
        SelectDevice(String),
    }

    fn interruptible_sleep(
        total_ms: u64,
        stop_worker: &AtomicBool,
        cmd_rx: &std::sync::mpsc::Receiver<UsbCmd>,
        desired_device_id: &mut Option<String>,
        intentional_switch: &mut bool,
    ) {
        let mut remaining = total_ms;
        while remaining > 0 {
            if stop_worker.load(Ordering::Relaxed) || APP_EXITING.load(Ordering::Relaxed) {
                break;
            }
            let mut got_switch = false;
            while let Ok(cmd) = cmd_rx.try_recv() {
                if let UsbCmd::SelectDevice(id) = cmd {
                    *desired_device_id = Some(id);
                    *intentional_switch = true;
                    got_switch = true;
                }
            }
            if got_switch {
                break;
            }
            let slice = remaining.min(50);
            std::thread::sleep(Duration::from_millis(slice));
            remaining = remaining.saturating_sub(slice);
        }
    }

    fn usb_log(log_path: Option<&PathBuf>, msg: &str) {
        eprintln!("[DirectUSB] {msg}");
        if let Some(p) = log_path {
            use std::io::Write;
            let ts = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| format!("{}.{:03}", d.as_secs(), d.subsec_millis()))
                .unwrap_or_else(|_| "0.000".into());
            let truncate = std::fs::metadata(p).map(|m| m.len() > 131_072).unwrap_or(false);
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(truncate)
                .append(!truncate)
                .open(p)
            {
                let _ = writeln!(f, "[{ts}] {msg}");
            }
        }
    }

    let (usb_cmd_tx, usb_cmd_rx) = std::sync::mpsc::channel::<UsbCmd>();
    let (usb_ev_tx, mut usb_ev_rx) = mpsc::unbounded_channel::<UsbEvent>();
    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_worker = stop_flag.clone();
    let (init_profiles, init_selected_id, log_path) = {
        let st = store.lock().await;
        let lp = st
            .config_path
            .as_ref()
            .and_then(|p| p.parent().map(|d| d.join("direct_usb.log")));
        (
            WorkerProfiles::from_store(&st),
            st.config.selected_device_id.clone(),
            lp,
        )
    };
    let worker_log_path = log_path.clone();
    let live_profiles = Arc::new(std::sync::Mutex::new(init_profiles));
    let worker_profiles = live_profiles.clone();

    let worker = std::thread::spawn(move || {
        struct ActiveGuard;
        impl Drop for ActiveGuard {
            fn drop(&mut self) {
                USB_WORKER_ACTIVE.store(false, Ordering::SeqCst);
            }
        }
        USB_WORKER_ACTIVE.store(true, Ordering::SeqCst);
        let _active_guard = ActiveGuard;

        #[cfg_attr(not(target_os = "windows"), allow(unused_mut))]
        let mut api = match TusbApi::load() {
            Ok(a) => a,
            Err(err) => {
                eprintln!("[DirectUSB] Failed to load USB driver API: {err}");
                let _ = usb_ev_tx.send(UsbEvent::Disconnected { device_id: None });
                return;
            }
        };

        #[cfg(target_os = "windows")]
        let mut needs_api_reload = false;
        #[cfg(target_os = "windows")]
        let mut fail_streak: u32 = 0;
        let mut had_disconnected = false;
        let mut intentional_switch = false;
        let mut notified_disconnected = false;
        let mut last_err_msg = String::new();
        let mut desired_device_id: Option<String> = init_selected_id;
        let mut last_devices: Vec<UsbDeviceInfo> = Vec::new();

        while !stop_worker.load(Ordering::Relaxed) && !APP_EXITING.load(Ordering::Relaxed) {
            #[cfg(target_os = "windows")]
            if needs_api_reload {
                needs_api_reload = false;
                drop(api);
                interruptible_sleep(
                    200,
                    &stop_worker,
                    &usb_cmd_rx,
                    &mut desired_device_id,
                    &mut intentional_switch,
                );
                if stop_worker.load(Ordering::Relaxed) || APP_EXITING.load(Ordering::Relaxed) {
                    break;
                }
                api = match TusbApi::load() {
                    Ok(fresh) => fresh,
                    Err(load_err) => {
                        eprintln!("[DirectUSB] Failed to reload USB driver API: {load_err}");
                        let _ = usb_ev_tx.send(UsbEvent::Disconnected { device_id: None });
                        return;
                    }
                };
            }

            // Explicit block guarantees all `TusbDevice<'_>` borrows of `api` end strictly before
            // the next iteration (allowing `drop(api)` + fresh `LoadLibraryW` reload on Windows).
            {
                // Drain any pending SelectDevice commands before opening
                while let Ok(cmd) = usb_cmd_rx.try_recv() {
                    if let UsbCmd::SelectDevice(id) = cmd {
                        desired_device_id = Some(id);
                        intentional_switch = true;
                    }
                }

                // On Windows hot-plug (`had_disconnected && !intentional_switch`), watch PnP
                // passively first until BOTH the USB composite device AND the WDM/KS audio driver
                // (`TUSBAUDIO_ENUM\VID_2708...`) have started, then let Windows `AudioEndpointBuilder`
                // (all 12 WDM endpoints) and `AudioSrv` finish their EP0 bring-up BEFORE we call
                // `TUSBAUDIO_EnumerateDevices` / `OpenDeviceByIndex` (avoids EP0 collisions that
                // cause `0xEF000011` `XACT_ERROR` and wedge Windows WDM audio playback).
                #[cfg(target_os = "windows")]
                let mut windows_pre_settled = false;
                #[cfg(target_os = "windows")]
                if had_disconnected && !intentional_switch {
                    if let Some(passive) = api.list_devices_passive() {
                        if passive.is_empty() {
                            if !last_devices.is_empty() {
                                last_devices.clear();
                                let _ = usb_ev_tx.send(UsbEvent::DeviceList(Vec::new()));
                            }
                            if !notified_disconnected {
                                notified_disconnected = true;
                                let _ = usb_ev_tx.send(UsbEvent::Disconnected { device_id: None });
                            }
                            fail_streak = 0;
                            interruptible_sleep(
                                1000,
                                &stop_worker,
                                &usb_cmd_rx,
                                &mut desired_device_id,
                                &mut intentional_switch,
                            );
                            continue;
                        }
                        if fail_streak == 0 {
                            usb_log(
                                worker_log_path.as_ref(),
                                "Hot-plug detected on PnP; waiting for WDM/KS audio driver + settle...",
                            );
                            // Wait up to 6 s for `audientusbaudio.sys` to bring up `TUSBAUDIO_ENUM`
                            let mut ks_wait_ms = 0u64;
                            while ks_wait_ms < 6000
                                && !api.is_audio_driver_ready_passive()
                                && !stop_worker.load(Ordering::Relaxed)
                                && !APP_EXITING.load(Ordering::Relaxed)
                            {
                                interruptible_sleep(
                                    250,
                                    &stop_worker,
                                    &usb_cmd_rx,
                                    &mut desired_device_id,
                                    &mut intentional_switch,
                                );
                                ks_wait_ms += 250;
                            }
                            if stop_worker.load(Ordering::Relaxed)
                                || APP_EXITING.load(Ordering::Relaxed)
                            {
                                break;
                            }
                            // Give Windows AudioEndpointBuilder + AudioSrv 3.5 s to finish opening
                            // WDM endpoints before touching EP0.
                            interruptible_sleep(
                                3500,
                                &stop_worker,
                                &usb_cmd_rx,
                                &mut desired_device_id,
                                &mut intentional_switch,
                            );
                            if stop_worker.load(Ordering::Relaxed)
                                || APP_EXITING.load(Ordering::Relaxed)
                            {
                                break;
                            }
                            windows_pre_settled = true;
                        }
                    }
                }

                let (open_res, scanned) = api.scan_and_open(desired_device_id.as_deref());
                if scanned != last_devices {
                    last_devices = scanned.clone();
                    let _ = usb_ev_tx.send(UsbEvent::DeviceList(scanned.clone()));
                }

                let (mut dev, mut info) = match open_res {
                    Ok(pair) => pair,
                    Err(err) => {
                        #[cfg(target_os = "windows")]
                        {
                            fail_streak = fail_streak.saturating_add(1);
                        }
                        #[cfg(target_os = "windows")]
                        let is_ep0_unresponsive = err.contains("unresponsive");
                        #[cfg(target_os = "windows")]
                        let is_still_initializing = err.contains("still initializing");
                        if err != last_err_msg {
                            usb_log(worker_log_path.as_ref(), &err);
                            last_err_msg = err;
                        }
                        had_disconnected = true;
                        intentional_switch = false;
                        if !notified_disconnected {
                            notified_disconnected = true;
                            let _ = usb_ev_tx.send(UsbEvent::Disconnected { device_id: None });
                        }
                        #[cfg(target_os = "windows")]
                        let disconnect_sleep_ms = {
                            // Only reload `audientusbaudioapi_x64.dll` when Windows PnP sees a
                            // physically connected MK3 that Thesycon's DLL failed to open (with
                            // capped backoff) — NEVER churn `FreeLibrary`/`LoadLibraryExW` while
                            // unplugged, while firmware is still booting (`DEVICE_INITIALISED==0`),
                            // or when hardware EP0 returned XACT_ERROR.
                            let pnp_sees_mk3 = !scanned.is_empty()
                                || api
                                    .list_devices_passive()
                                    .map(|v| !v.is_empty())
                                    .unwrap_or(false);
                            if pnp_sees_mk3 {
                                let should_reload = !is_ep0_unresponsive
                                    && !is_still_initializing
                                    && (fail_streak == 6
                                        || (fail_streak <= 36 && fail_streak % 15 == 0));
                                if should_reload {
                                    usb_log(
                                        worker_log_path.as_ref(),
                                        &format!(
                                            "Reloading USB driver API (fail_streak={fail_streak}, pnp_present=true)"
                                        ),
                                    );
                                    needs_api_reload = true;
                                }
                                if is_ep0_unresponsive {
                                    if fail_streak >= 3 { 5000 } else { 2500 }
                                } else if is_still_initializing {
                                    500
                                } else {
                                    800
                                }
                            } else {
                                fail_streak = 0;
                                1200
                            }
                        };
                        #[cfg(not(target_os = "windows"))]
                        let disconnect_sleep_ms = 800;

                        interruptible_sleep(
                            disconnect_sleep_ms,
                            &stop_worker,
                            &usb_cmd_rx,
                            &mut desired_device_id,
                            &mut intentional_switch,
                        );
                        continue;
                    }
                };

                // On macOS / Linux hot-plug reconnect (where Windows pre-settle didn't already run),
                // release the handle briefly so MK3 firmware + OS audio endpoints finish booting.
                #[cfg(target_os = "windows")]
                let need_post_open_settle = had_disconnected && !intentional_switch && !windows_pre_settled;
                #[cfg(not(target_os = "windows"))]
                let need_post_open_settle = had_disconnected && !intentional_switch;

                if need_post_open_settle {
                    drop(dev);
                    interruptible_sleep(
                        1800,
                        &stop_worker,
                        &usb_cmd_rx,
                        &mut desired_device_id,
                        &mut intentional_switch,
                    );
                    if stop_worker.load(Ordering::Relaxed) || APP_EXITING.load(Ordering::Relaxed) {
                        break;
                    }
                    let (reopen_res, reopen_scanned) = api.scan_and_open(desired_device_id.as_deref());
                    if reopen_scanned != last_devices {
                        last_devices = reopen_scanned.clone();
                        let _ = usb_ev_tx.send(UsbEvent::DeviceList(reopen_scanned));
                    }
                    match reopen_res {
                        Ok((ready_dev, ready_info)) => {
                            dev = ready_dev;
                            info = ready_info;
                        }
                        Err(err) => {
                            eprintln!("[DirectUSB] Re-open after hot-plug settle failed: {err}");
                            #[cfg(target_os = "windows")]
                            {
                                needs_api_reload = true;
                            }
                            continue;
                        }
                    }
                }
                had_disconnected = false;
                intentional_switch = false;
                notified_disconnected = false;
                #[cfg(target_os = "windows")]
                {
                    fail_streak = 0;
                }
                last_err_msg.clear();
                let orig_scan_id = info.id.clone();
                if info.serial.is_empty() {
                    let hw_ser = read_hardware_serial(&dev);
                    if !hw_ser.is_empty() {
                        info.serial = hw_ser.clone();
                        info.id = hw_ser;
                    }
                }
                desired_device_id = Some(info.id.clone());
                usb_log(
                    worker_log_path.as_ref(),
                    &format!("Connected: {} (PID {:04X}, id={})", info.model, info.pid, info.id),
                );

                let (snap_settings, snap_custom_fn) = worker_profiles
                    .lock()
                    .map(|g| g.profile_for(&info.id))
                    .unwrap_or_else(|_| (DirectUsbSettings::default(), None));
                let mut ctx = build_direct_context_for_device(
                    &dev,
                    &info,
                    &snap_settings,
                    snap_custom_fn,
                    true,
                );
                if info.serial.is_empty() && !ctx.serial.is_empty() {
                    info.serial = ctx.serial.clone();
                    info.id = ctx.serial.clone();
                    ctx.device_id = info.id.clone();
                    if let Some(dev_node) = ctx.tree.get_path_mut(&[0, 0]) {
                        dev_node.props.insert("deviceId".into(), JuceVar::String(info.id.clone()));
                    }
                    desired_device_id = Some(info.id.clone());
                }
                if orig_scan_id != info.id {
                    last_devices.retain(|d| d.id != orig_scan_id);
                }
                if let Some(existing) = last_devices.iter_mut().find(|d| d.id == info.id) {
                    *existing = info.clone();
                } else {
                    last_devices.push(info.clone());
                    last_devices.sort_by(|a, b| a.model.cmp(&b.model).then_with(|| a.id.cmp(&b.id)));
                }
                let _ = usb_ev_tx.send(UsbEvent::DeviceList(last_devices.clone()));
                let _ = usb_ev_tx.send(UsbEvent::Connected {
                    tree: ctx.tree.clone(),
                    info: info.clone(),
                    from_boot_reload: false,
                });

                let connect_instant = std::time::Instant::now();
                let mut last_event_poll = connect_instant + Duration::from_millis(50);
                let mut last_panel_poll = connect_instant + Duration::from_millis(90);
                // Delay meter polling for 1.5 s after connect so hot-plug restore + WDM audio
                // bring-up never collide with 4x EP0 meter bursts.
                let mut last_meter_poll = connect_instant + Duration::from_millis(1500);
                let mut last_dev_scan = connect_instant;
                let mut err_streak = 0u32;
                let mut last_err_status: u32 = 0;
                // Two gentle post-connect mixer drip-relatch passes (+1.8s and +4.5s) guarantee that
                // XMOS Tile 1's live audio mixer (`Virt 3/4`, etc.) matches the UI faders even if
                // Windows `AudioSrv` opens WDM `Virtual Output` streams seconds after USB plug-in.
                let mut relatch_pass: u8 = 0;
                let mut relatch_queue: Vec<(u8, u8)> = Vec::new();
                let mut relatch_cursor: usize = 0;
                let mut last_relatch_step = connect_instant;

                while !stop_worker.load(Ordering::Relaxed) && !APP_EXITING.load(Ordering::Relaxed) {
                    // Drain all queued outbound writes for THIS device (coalescing duplicates per path)
                    let mut latest_tree: Option<ValueTreeNode> = None;
                    let mut batch: BTreeMap<Vec<usize>, JuceVar> = BTreeMap::new();
                    let mut do_save_boot = false;
                    let mut do_load_boot = false;
                    let mut pending_fn_mode: Option<(i32, Option<[u8; 4]>)> = None;
                    let mut switch_target: Option<String> = None;
                    while let Ok(cmd) = usb_cmd_rx.try_recv() {
                        match cmd {
                            UsbCmd::SetParam {
                                device_id,
                                path,
                                value,
                                tree,
                            } => {
                                if device_id == info.id {
                                    batch.insert(path, value);
                                    latest_tree = Some(tree);
                                }
                            }
                            UsbCmd::SetFnKeyMode {
                                device_id,
                                mode,
                                custom,
                            } => {
                                if device_id == info.id {
                                    pending_fn_mode = Some((mode, custom));
                                }
                            }
                            UsbCmd::SaveBootState { device_id } => {
                                if device_id == info.id {
                                    do_save_boot = true;
                                }
                            }
                            UsbCmd::LoadBootState { device_id } => {
                                if device_id == info.id {
                                    do_load_boot = true;
                                }
                            }
                            UsbCmd::SelectDevice(id) => switch_target = Some(id),
                        }
                    }
                    // Flush any queued writes targeting the outgoing device BEFORE switching away
                    if let Some((mode, custom)) = pending_fn_mode {
                        ctx.custom_fn_binding = custom;
                        let (w, b) = write_fn_key_mode(&dev, mode, custom);
                        ctx.fn_watch = w;
                        ctx.expected_fn_bytes = b;
                    }
                    if let Some(ref tree_snap) = latest_tree {
                        let corrections = write_param_batch_to_hardware(&dev, &mut ctx, tree_snap, &batch);
                        ctx.tree = tree_snap.clone();
                        for (cp, cv) in corrections {
                            if let Some(n) = ctx.tree.get_path_mut(&cp) {
                                n.props.insert("value".into(), cv.clone());
                            }
                            let _ = usb_ev_tx.send(UsbEvent::ParamUpdated {
                                device_id: info.id.clone(),
                                path: cp,
                                value: cv,
                            });
                        }
                    }
                    if do_save_boot {
                        if let Err(st) = save_boot_state(&dev) {
                            eprintln!("[DirectUSB] save_boot_state failed (0x{st:08X})");
                        }
                    }
                    if let Some(next_id) = switch_target {
                        if next_id != info.id {
                            desired_device_id = Some(next_id);
                            intentional_switch = true;
                            break;
                        } else {
                            // Already connected to requested device; clear pending switch without
                            // overwriting AdmStore.root with the stale connect-time ctx.tree.
                            let _ = usb_ev_tx.send(UsbEvent::SwitchCleared {
                                device_id: info.id.clone(),
                            });
                        }
                    }
                    if do_load_boot {
                        match load_boot_state(&dev) {
                            Ok(()) => {
                                std::thread::sleep(Duration::from_millis(80));
                                let (reload_settings, reload_custom_fn) = worker_profiles
                                    .lock()
                                    .map(|g| g.profile_for(&info.id))
                                    .unwrap_or_else(|_| (DirectUsbSettings::default(), None));
                                ctx = build_direct_context_for_device(
                                    &dev,
                                    &info,
                                    &reload_settings,
                                    reload_custom_fn,
                                    false,
                                );
                                relatch_pass = 2;
                                relatch_queue.clear();
                                let _ = usb_ev_tx.send(UsbEvent::Connected {
                                    tree: ctx.tree.clone(),
                                    info: info.clone(),
                                    from_boot_reload: true,
                                });
                            }
                            Err(st) => {
                                eprintln!("[DirectUSB] load_boot_state failed (0x{st:08X})");
                            }
                        }
                    }

                    let ui_active = UI_SURFACE_ACTIVE.load(Ordering::Relaxed);
                    #[cfg(target_os = "windows")]
                    let (event_interval, panel_interval, meter_interval) = (
                        Duration::from_millis(if ui_active { 50 } else { 120 }),
                        Duration::from_millis(if ui_active { 80 } else { 200 }),
                        Duration::from_millis(50),
                    );
                    #[cfg(not(target_os = "windows"))]
                    let (event_interval, panel_interval, meter_interval) = (
                        Duration::from_millis(if ui_active { 35 } else { 100 }),
                        Duration::from_millis(if ui_active { 65 } else { 180 }),
                        Duration::from_millis(40),
                    );

                    let now = std::time::Instant::now();
                    let since_connect_ms = now.saturating_duration_since(connect_instant).as_millis();
                    if relatch_pass == 0 && since_connect_ms >= 2500 {
                        relatch_pass = 1;
                        relatch_queue = collect_mixer_relatch_targets(&ctx);
                        relatch_cursor = 0;
                        usb_log(
                            worker_log_path.as_ref(),
                            &format!(
                                "Starting mixer relatch pass {} ({} channels)",
                                relatch_pass,
                                relatch_queue.len()
                            ),
                        );
                    }

                    let mut tick_ctrl_ok = false;
                    let mut tick_ctrl_err: Option<u32> = None;
                    let mut did_ep0_this_tick = false;

                    if relatch_cursor < relatch_queue.len()
                        && now.saturating_duration_since(last_relatch_step) >= Duration::from_millis(80)
                    {
                        last_relatch_step = now;
                        did_ep0_this_tick = true;
                        let end = (relatch_cursor + 2).min(relatch_queue.len());
                        let include_bus = relatch_cursor == 0;
                        match relatch_mixer_slice(&dev, &ctx, &relatch_queue[relatch_cursor..end], include_bus) {
                            Ok(()) => {
                                tick_ctrl_ok = true;
                                relatch_cursor = end;
                                if relatch_cursor >= relatch_queue.len() {
                                    relatch_queue.clear();
                                }
                            }
                            Err(st) => {
                                usb_log(
                                    worker_log_path.as_ref(),
                                    &format!("Mixer relatch pass {relatch_pass} failed (0x{st:08X})"),
                                );
                                relatch_queue.clear();
                                relatch_cursor = 0;
                                if is_fatal_ep0_status(st) {
                                    tick_ctrl_err = Some(st);
                                }
                            }
                        }
                    }

                    // Run at most ONE poll category per loop tick so EP0 never receives stacked
                    // bursts from events + front panel + meters simultaneously.
                    if !did_ep0_this_tick
                        && tick_ctrl_err.is_none()
                        && now >= last_event_poll
                        && now.duration_since(last_event_poll) >= event_interval
                    {
                        last_event_poll = now;
                        did_ep0_this_tick = true;
                        match poll_hardware_events(&dev, &mut ctx) {
                            Ok(updates) => {
                                tick_ctrl_ok = true;
                                for (path, value) in updates {
                                    if let Some(n) = ctx.tree.get_path_mut(&path) {
                                        n.props.insert("value".into(), value.clone());
                                    }
                                    let _ = usb_ev_tx.send(UsbEvent::ParamUpdated {
                                        device_id: info.id.clone(),
                                        path,
                                        value,
                                    });
                                }
                            }
                            Err(st) => {
                                tick_ctrl_err = Some(st);
                            }
                        }
                    }

                    if !did_ep0_this_tick
                        && tick_ctrl_err.is_none()
                        && now >= last_panel_poll
                        && now.duration_since(last_panel_poll) >= panel_interval
                    {
                        last_panel_poll = now;
                        did_ep0_this_tick = true;
                        match poll_watched_front_panel(&dev, &mut ctx, false) {
                            Ok(updates) => {
                                tick_ctrl_ok = true;
                                for (path, value) in updates {
                                    if let Some(n) = ctx.tree.get_path_mut(&path) {
                                        n.props.insert("value".into(), value.clone());
                                    }
                                    let _ = usb_ev_tx.send(UsbEvent::ParamUpdated {
                                        device_id: info.id.clone(),
                                        path,
                                        value,
                                    });
                                }
                            }
                            Err(st) => {
                                tick_ctrl_err = Some(st);
                            }
                        }
                    }

                    // Skip EP0 meter polling when minimized/hidden, while relatching, or if another
                    // EP0 poll already ran this tick.
                    if ui_active
                        && !did_ep0_this_tick
                        && relatch_queue.is_empty()
                        && tick_ctrl_err.is_none()
                        && now >= last_meter_poll
                        && now.duration_since(last_meter_poll) >= meter_interval
                    {
                        last_meter_poll = now;
                        match poll_hardware_meters(&dev, ctx.analog_count, ctx.digital_count) {
                            Ok(frame) => {
                                let _ = usb_ev_tx.send(UsbEvent::Meters {
                                    device_id: info.id.clone(),
                                    frame,
                                });
                            }
                            Err(st) if is_fatal_ep0_status(st) => {
                                tick_ctrl_err = Some(st);
                            }
                            Err(_) => {}
                        }
                    }

                    if tick_ctrl_ok {
                        err_streak = 0;
                    } else if let Some(st) = tick_ctrl_err {
                        err_streak += 1;
                        last_err_status = st;
                        if err_streak == 1 || err_streak == 3 {
                            usb_log(
                                worker_log_path.as_ref(),
                                &format!("EP0 poll error (status=0x{st:08X}, err_streak={err_streak})"),
                            );
                        }
                        #[cfg(target_os = "windows")]
                        let max_errs = {
                            let fatal_ep0 = is_fatal_ep0_status(st);
                            let unplugged = api
                                .list_devices_passive()
                                .map(|v| v.is_empty())
                                .unwrap_or(false);
                            if fatal_ep0 || unplugged { 3 } else { 12 }
                        };
                        #[cfg(not(target_os = "windows"))]
                        let max_errs = {
                            let _ = st;
                            6
                        };
                        if err_streak >= max_errs {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(25));
                    }

                    // Passively scan for newly plugged/unplugged MK3 interfaces without invalidating `dev`
                    if now.duration_since(last_dev_scan) >= Duration::from_millis(if ui_active { 1800 } else { 3600 }) {
                        last_dev_scan = now;
                        if let Some(mut scanned) = api.list_devices_passive() {
                            // Preserve the active open device's authoritative ID/serial so passive PnP
                            // normalization never flickers `active` state in the Device Switcher.
                            let mut matched_open = false;
                            for d in &mut scanned {
                                let same_serial =
                                    !info.serial.is_empty() && d.serial.eq_ignore_ascii_case(&info.serial);
                                let same_id = d.id.eq_ignore_ascii_case(&info.id);
                                let same_pnp = !info.instance_id.is_empty()
                                    && d.instance_id.to_ascii_uppercase().starts_with("USB\\")
                                    && info
                                        .instance_id
                                        .to_ascii_uppercase()
                                        .contains(&d.instance_id.replace('\\', "#").to_ascii_uppercase());
                                if same_serial || same_id || same_pnp {
                                    *d = info.clone();
                                    matched_open = true;
                                    break;
                                }
                            }
                            if !matched_open {
                                let same_pid_count = scanned.iter().filter(|d| d.pid == info.pid).count();
                                if same_pid_count == 1 {
                                    if let Some(d) = scanned.iter_mut().find(|d| d.pid == info.pid) {
                                        *d = info.clone();
                                    }
                                }
                            }
                            scanned.sort_by(|a, b| a.model.cmp(&b.model).then_with(|| a.id.cmp(&b.id)));
                            if scanned != last_devices {
                                last_devices = scanned.clone();
                                let _ = usb_ev_tx.send(UsbEvent::DeviceList(scanned));
                            }
                        }
                    }

                    std::thread::sleep(Duration::from_millis(if ui_active { 3 } else { 12 }));
                }

                // Release the USB handle immediately before sleeping or re-enumerating
                drop(dev);

                if !intentional_switch {
                    usb_log(
                        worker_log_path.as_ref(),
                        &format!(
                            "Disconnected: {} (err_streak={err_streak}, last_status=0x{last_err_status:08X})",
                            info.model
                        ),
                    );
                    had_disconnected = true;
                    notified_disconnected = true;
                    let _ = usb_ev_tx.send(UsbEvent::Disconnected {
                        device_id: Some(info.id.clone()),
                    });
                    if !stop_worker.load(Ordering::Relaxed) && !APP_EXITING.load(Ordering::Relaxed) {
                        interruptible_sleep(
                            800,
                            &stop_worker,
                            &usb_cmd_rx,
                            &mut desired_device_id,
                            &mut intentional_switch,
                        );
                    }
                }
            }
        }
    });

    let mut local_active_id = String::new();
    let mut local_switching = false;

    loop {
        tokio::select! {
            ev = usb_ev_rx.recv() => {
                let Some(ev) = ev else { break };
                match ev {
                    UsbEvent::DeviceList(devs) => {
                        let entries = {
                            let mut st = store.lock().await;
                            st.available_devices = devs;
                            st.device_list_entries()
                        };
                        let _ = app.emit("device-list", &entries);
                    }
                    UsbEvent::SwitchCleared { device_id } => {
                        let (snapshot, entries) = {
                            let mut st = store.lock().await;
                            st.pending_switch_id = None;
                            st.config.selected_device_id = Some(device_id.clone());
                            (st.snapshot(), st.device_list_entries())
                        };
                        local_active_id = device_id;
                        local_switching = false;
                        let _ = app.emit("device-list", &entries);
                        if let Some(snap) = snapshot {
                            let _ = app.emit("state-snapshot", &snap);
                        }
                    }
                    UsbEvent::Connected {
                        tree,
                        info: dev_info,
                        from_boot_reload,
                    } => {
                        let (snapshot, current_db, restore_tree, restore_cmds, entries, cur_fn_mode, prof_snap) = {
                            let mut st = store.lock().await;
                            // Preserve outgoing device's live session tree across intentional multi-device switches
                            if !st.active_device_id.is_empty() && st.active_device_id != dev_info.id {
                                let outgoing_id = st.active_device_id.clone();
                                if let Some(old_root) = st.root.clone() {
                                    st.last_direct_trees.insert(outgoing_id, old_root);
                                }
                            }
                            st.pending_switch_id = None;
                            st.connected = true;
                            st.switch_active_device_profile(&dev_info.id);
                            let prev_tree = st
                                .last_direct_trees
                                .remove(&dev_info.id)
                                .or_else(|| st.active_saved_session_tree());
                            st.load_tree(tree);
                            let mut restore_cmds: Vec<(Vec<usize>, JuceVar)> = Vec::new();
                            if from_boot_reload {
                                // User explicitly loaded hardware flash Boot State: adopt the loaded
                                // values instead of overwriting them with `prev_tree` / `saved_session_tree`.
                                st.config.direct_usb.eq_bypass.clear();
                                st.config.direct_usb.input_polarity.clear();
                                st.config.direct_usb.comp_blend.clear();
                                st.config.direct_usb.input_stereo_links.clear();
                                st.config.direct_usb.reverb_decay = None;
                                st.config.direct_usb.reverb_damping = None;
                                st.config.direct_usb.reverb_blend = None;
                                let _ = st.sync_mixer_settings_from_tree(true);
                                st.config.direct_usb.initialized = true;
                                st.save_current_config();
                            } else {
                                // Hot-plug or PC restart: restore the user's saved live session back onto
                                // the unit (never restores 48V; skips MainVol/HP1Vol unless VolRecall == 1).
                                if let Some(prev_tree) = prev_tree {
                                    let mut skip = Vec::new();
                                    if st.config.direct_usb.vol_recall == 0 {
                                        skip.push(st.hp1_vol_path.clone());
                                        if let Some(mv) = st.main_vol_path.clone() {
                                            skip.push(mv);
                                        }
                                    }
                                    if let Some(root) = st.root.as_ref() {
                                        restore_cmds = direct_usb::collect_hotplug_restore(root, &prev_tree, &skip);
                                    }
                                    let hp1_p = st.hp1_vol_path.clone();
                                    let mv_p = st.main_vol_path.clone();
                                    let mut restored_hp1_db: Option<f64> = None;
                                    for (p, v) in &mut restore_cmds {
                                        if *p == hp1_p || mv_p.as_ref() == Some(p) {
                                            if let Some(d) = v.as_f64() {
                                                *v = JuceVar::Double(d.clamp(-128.0, 0.0));
                                            }
                                        }
                                        if *p == hp1_p {
                                            if let Some(db) = v.as_f64() {
                                                restored_hp1_db = Some(db);
                                            }
                                        }
                                    }
                                    if let Some(root) = st.root.as_mut() {
                                        for (p, v) in &restore_cmds {
                                            if let Some(n) = root.get_path_mut(p) {
                                                n.props.insert("value".into(), v.clone());
                                            }
                                        }
                                    }
                                    if let Some(db) = restored_hp1_db {
                                        st.current_db = db;
                                    }
                                    for (p, v) in &restore_cmds {
                                        let _ = st.record_engine_setting(p, v);
                                    }
                                }
                                let seeded = st.sync_mixer_settings_from_tree(false);
                                st.config.direct_usb.initialized = true;
                                let _ = seeded;
                                st.save_current_config();
                            }
                            let restore_tree = if restore_cmds.is_empty() { None } else { st.root.clone() };
                            let prof_snap = WorkerProfiles::from_store(&st);
                            (
                                st.snapshot(),
                                st.current_db,
                                restore_tree,
                                restore_cmds,
                                st.device_list_entries(),
                                st.custom_fn_mode,
                                prof_snap,
                            )
                        };
                        if let Ok(mut g) = live_profiles.lock() {
                            *g = prof_snap;
                        }
                        local_active_id = dev_info.id.clone();
                        local_switching = false;
                        if let Some(ref t) = restore_tree {
                            let sample_names: Vec<String> = restore_cmds
                                .iter()
                                .take(10)
                                .map(|(p, _)| {
                                    t.get_path(p)
                                        .and_then(|n| n.props.get("name"))
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("?")
                                        .to_string()
                                })
                                .collect();
                            usb_log(
                                log_path.as_ref(),
                                &format!(
                                    "Queuing {} hot-plug restore params for {} [{}]",
                                    restore_cmds.len(),
                                    dev_info.model,
                                    sample_names.join(", ")
                                ),
                            );
                            for (p, v) in restore_cmds {
                                let _ = usb_cmd_tx.send(UsbCmd::SetParam {
                                    device_id: dev_info.id.clone(),
                                    path: p,
                                    value: v,
                                    tree: t.clone(),
                                });
                            }
                        }
                        let info = {
                            let mut bi = backend_info.lock().await;
                            bi.active_engine = "direct_usb".into();
                            bi.device_id = dev_info.id;
                            bi.device_name = dev_info.model;
                            bi.serial = dev_info.serial;
                            bi.clone()
                        };
                        let _ = app.emit("adm-status", true);
                        let _ = app.emit("backend-info", &info);
                        let _ = app.emit("device-list", &entries);
                        let _ = app.emit("custom-fn-mode", cur_fn_mode);
                        let _ = app.emit("volume-changed", current_db);
                        if let Some(snap) = snapshot {
                            let _ = app.emit("state-snapshot", &snap);
                        }
                    }
                    UsbEvent::ParamUpdated { device_id, path, value } => {
                        let json_val = value.to_json();
                        let mut auto_cmds: Vec<(Vec<usize>, JuceVar)> = Vec::new();
                        let mut scene_toggle: Option<usize> = None;
                        let mut dsp_editable_updates: Option<(bool, Vec<Vec<usize>>)> = None;
                        let (accepted, hp1_db, tree_snap_for_auto, prof_snap) = {
                            let mut st = store.lock().await;
                            if st.pending_switch_id.is_some() || st.active_device_id != device_id {
                                (false, None, None, None)
                            } else {
                                let is_sr = st.sr_path.as_ref() == Some(&path);
                                if let Some(root) = st.root.as_mut() {
                                    if let Some(node) = root.get_path_mut(&path) {
                                        node.props.insert("value".into(), value.clone());
                                    }
                                    if is_sr {
                                        if let Some(sr) = value.as_i64() {
                                            let sr_u32 = sr as u32;
                                            let paths = direct_usb::set_dsp_editable_for_sr(root, sr_u32);
                                            if !paths.is_empty() {
                                                dsp_editable_updates = Some((sr_u32 <= 96000, paths));
                                            }
                                        }
                                    }
                                }
                                if is_sr || st.main_vol_path.as_ref() == Some(&path) {
                                    let had_ref_snap = st.prev_main_vol_before_ref.is_some();
                                    let dirty = st.record_engine_setting(&path, &value);
                                    if dirty || (had_ref_snap && st.prev_main_vol_before_ref.is_none()) {
                                        st.save_current_config();
                                    }
                                }

                                if st.fn_active_path.as_ref() == Some(&path) {
                                    if let Some(active_raw) = value.as_i64() {
                                        let active = active_raw != 0;
                                        if st.last_fn_active != Some(active) {
                                            st.last_fn_active = Some(active);
                                            if st.custom_fn_mode != CustomFnMode::None {
                                                let (cmds, sc) = st.apply_custom_fn_trigger(active);
                                                auto_cmds.extend(cmds);
                                                scene_toggle = sc;
                                            } else {
                                                let cmds = st.apply_standard_fn_trigger(active);
                                                auto_cmds.extend(cmds);
                                            }
                                        }
                                    }
                                }

                                let hp1 = if path == st.hp1_vol_path {
                                    value.as_f64().map(|d| {
                                        let c = d.clamp(-128.0, 0.0);
                                        st.current_db = c;
                                        c
                                    })
                                } else {
                                    None
                                };
                                let snap = if auto_cmds.is_empty() { None } else { st.root.clone() };
                                let ps = if is_sr || !auto_cmds.is_empty() {
                                    Some(WorkerProfiles::from_store(&st))
                                } else {
                                    None
                                };
                                (true, hp1, snap, ps)
                            }
                        };
                        if !accepted {
                            continue;
                        }
                        if let Some(ps) = prof_snap {
                            if let Ok(mut g) = live_profiles.lock() {
                                *g = ps;
                            }
                        }
                        let _ = app.emit("param-changed", &ParamChangeEvent {
                            path,
                            prop: "value".into(),
                            value: json_val,
                        });
                        if let Some((ed, ed_paths)) = dsp_editable_updates {
                            for ep in ed_paths {
                                let _ = app.emit(
                                    "param-changed",
                                    &ParamChangeEvent {
                                        path: ep,
                                        prop: "editable".into(),
                                        value: serde_json::json!(ed),
                                    },
                                );
                            }
                        }
                        if let Some(db) = hp1_db {
                            let _ = app.emit("volume-changed", db);
                        }
                        if let Some(ref tree_snap) = tree_snap_for_auto {
                            for (tp, mv) in auto_cmds {
                                let json_mv = mv.to_json();
                                let _ = usb_cmd_tx.send(UsbCmd::SetParam {
                                    device_id: device_id.clone(),
                                    path: tp.clone(),
                                    value: mv,
                                    tree: tree_snap.clone(),
                                });
                                let _ = app.emit(
                                    "param-changed",
                                    &ParamChangeEvent {
                                        path: tp,
                                        prop: "value".into(),
                                        value: json_mv,
                                    },
                                );
                            }
                        }
                        if let Some(sc_idx) = scene_toggle {
                            let _ = app.emit("fn-toggle-scene", sc_idx);
                        }
                    }
                    UsbEvent::Meters { device_id, frame } => {
                        if !local_switching && local_active_id == device_id {
                            let _ = app.emit("meter-levels", frame.main_stereo());
                            let _ = app.emit("meter-frame", &frame);
                        }
                    }
                    UsbEvent::Disconnected { device_id } => {
                        local_switching = false;
                        local_active_id.clear();
                        let fallback_id = backend_info.lock().await.device_id.clone();
                        let dev_id = device_id.unwrap_or(fallback_id);
                        let prof_snap = {
                            let mut st = store.lock().await;
                            st.pending_switch_id = None;
                            if !dev_id.is_empty() {
                                if let Some(root) = st.root.clone() {
                                    st.last_direct_trees.insert(dev_id, root);
                                }
                                if st.config.backend_mode == BackendMode::DirectUsb
                                    && st.config.direct_usb.initialized
                                {
                                    st.save_current_config();
                                }
                            }
                            WorkerProfiles::from_store(&st)
                        };
                        if let Ok(mut g) = live_profiles.lock() {
                            *g = prof_snap;
                        }
                        emit_disconnected(app, store).await;
                    }
                }
            }
            Some(cmd) = cmd_rx.recv() => {
                if cmd.prop == "__hw_select_device" {
                    if let Some(target_id) = cmd.value.as_str() {
                        local_switching = true;
                        let prof_snap = {
                            let st = store.lock().await;
                            WorkerProfiles::from_store(&st)
                        };
                        if let Ok(mut g) = live_profiles.lock() {
                            *g = prof_snap;
                        }
                        let _ = usb_cmd_tx.send(UsbCmd::SelectDevice(target_id.to_string()));
                    }
                } else if cmd.prop == "__hw_save_boot" {
                    let (dev_id, prof_snap) = {
                        let st = store.lock().await;
                        if st.pending_switch_id.is_some() || st.active_device_id.is_empty() {
                            (None, None)
                        } else {
                            (Some(st.active_device_id.clone()), Some(WorkerProfiles::from_store(&st)))
                        }
                    };
                    if let Some(ps) = prof_snap {
                        if let Ok(mut g) = live_profiles.lock() {
                            *g = ps;
                        }
                    }
                    if let Some(device_id) = dev_id {
                        let _ = usb_cmd_tx.send(UsbCmd::SaveBootState { device_id });
                    }
                } else if cmd.prop == "__hw_load_boot" {
                    let (dev_id, prof_snap) = {
                        let st = store.lock().await;
                        if st.pending_switch_id.is_some() || st.active_device_id.is_empty() {
                            (None, None)
                        } else {
                            (Some(st.active_device_id.clone()), Some(WorkerProfiles::from_store(&st)))
                        }
                    };
                    if let Some(ps) = prof_snap {
                        if let Ok(mut g) = live_profiles.lock() {
                            *g = ps;
                        }
                    }
                    if let Some(device_id) = dev_id {
                        let _ = usb_cmd_tx.send(UsbCmd::LoadBootState { device_id });
                    }
                } else if cmd.prop == "__hw_fn_mode" {
                    let payload = {
                        let st = store.lock().await;
                        if st.pending_switch_id.is_some() || st.active_device_id.is_empty() {
                            None
                        } else {
                            Some((
                                st.active_device_id.clone(),
                                st.config.direct_usb.fn_key_mode,
                                custom_fn_binding(st.custom_fn_mode),
                                WorkerProfiles::from_store(&st),
                            ))
                        }
                    };
                    if let Some((device_id, mode, custom, ps)) = payload {
                        if let Ok(mut g) = live_profiles.lock() {
                            *g = ps;
                        }
                        let _ = usb_cmd_tx.send(UsbCmd::SetFnKeyMode {
                            device_id,
                            mode,
                            custom,
                        });
                    }
                } else if cmd.prop == "value" {
                    let (dev_id, tree_opt, sr_ed_updates, prof_snap) = {
                        let mut st = store.lock().await;
                        if st.pending_switch_id.is_some() || st.active_device_id.is_empty() {
                            (None, None, None, None)
                        } else {
                            let is_sr = st.sr_path.as_ref() == Some(&cmd.path);
                            let ed_upd = if is_sr {
                                cmd.value.as_i64().and_then(|sr| {
                                    let sr_u32 = sr as u32;
                                    st.root.as_mut().map(|root| {
                                        let paths = direct_usb::set_dsp_editable_for_sr(root, sr_u32);
                                        (sr_u32 <= 96000, paths)
                                    })
                                })
                            } else {
                                None
                            };
                            (
                                Some(st.active_device_id.clone()),
                                st.root.clone(),
                                ed_upd,
                                Some(WorkerProfiles::from_store(&st)),
                            )
                        }
                    };
                    if let Some(ps) = prof_snap {
                        if let Ok(mut g) = live_profiles.lock() {
                            *g = ps;
                        }
                    }
                    if let Some((ed, ed_paths)) = sr_ed_updates {
                        for ep in ed_paths {
                            let _ = app.emit(
                                "param-changed",
                                &ParamChangeEvent {
                                    path: ep,
                                    prop: "editable".into(),
                                    value: serde_json::json!(ed),
                                },
                            );
                        }
                    }
                    if let (Some(device_id), Some(tree_snap)) = (dev_id, tree_opt) {
                        let _ = usb_cmd_tx.send(UsbCmd::SetParam {
                            device_id,
                            path: cmd.path,
                            value: cmd.value,
                            tree: tree_snap,
                        });
                    }
                }
            }
            Ok(_) = mode_rx.changed() => {
                if *mode_rx.borrow() != BackendMode::DirectUsb {
                    break;
                }
            }
        }
    }

    stop_flag.store(true, Ordering::Relaxed);
    let _ = tokio::task::spawn_blocking(move || {
        let _ = worker.join();
    })
    .await;
    {
        let mut st = store.lock().await;
        st.available_devices.clear();
        st.last_direct_trees.clear();
        st.pending_switch_id = None;
    }
    let cleared_info = {
        let mut bi = backend_info.lock().await;
        bi.device_id.clear();
        bi.serial.clear();
        bi.clone()
    };
    let _ = app.emit("device-list", &Vec::<DeviceListEntry>::new());
    let _ = app.emit("backend-info", &cleared_info);
    emit_disconnected(app, store).await;
}

async fn run_adm_session(
    app: &AppHandle,
    addr_rx: &mut watch::Receiver<Option<SocketAddr>>,
    mode_rx: &mut watch::Receiver<BackendMode>,
    cmd_tx: &mpsc::UnboundedSender<OutboundPropertyChange>,
    cmd_rx: &mut mpsc::UnboundedReceiver<OutboundPropertyChange>,
    store: &Arc<Mutex<AdmStore>>,
    backend_info: &Arc<Mutex<BackendInfo>>,
) {
    while cmd_rx.try_recv().is_ok() {}
    {
        let mut st = store.lock().await;
        st.available_devices.clear();
        st.last_direct_trees.clear();
        st.pending_switch_id = None;
    }
    let adm_info = {
        let mut bi = backend_info.lock().await;
        bi.active_engine = "adm".into();
        bi.device_id.clear();
        bi.serial.clear();
        bi.device_name = "Audient".into();
        bi.clone()
    };
    let _ = app.emit("device-list", &Vec::<DeviceListEntry>::new());
    let _ = app.emit("backend-info", &adm_info);

    let _ = tokio::task::spawn_blocking(ensure_audient_device_manager_running).await;

    let udp_sock = UdpSocket::bind("127.0.0.1:0").await.ok();
    let udp_port = udp_sock
        .as_ref()
        .and_then(|s| s.local_addr().ok())
        .map(|a| a.port());
    let peer_id = generate_peer_id();
    let mut seq: u16 = 1;

    while *mode_rx.borrow() == BackendMode::Adm {
        while cmd_rx.try_recv().is_ok() {}
        let target = *addr_rx.borrow();
        let Some(addr) = target else {
            emit_disconnected(app, store).await;
            tokio::select! {
                r = addr_rx.changed() => { if r.is_err() { break; } }
                r = mode_rx.changed() => { if r.is_err() || *mode_rx.borrow() != BackendMode::Adm { break; } }
            }
            continue;
        };

        let loopback = SocketAddr::from(([127, 0, 0, 1], addr.port()));
        let stream = tokio::select! {
            res = tokio::time::timeout(Duration::from_millis(1500), TcpStream::connect(loopback)) => {
                match res {
                    Ok(Ok(s)) => Ok(s),
                    _ => Err(()),
                }
            }
            _ = mode_rx.changed() => {
                if *mode_rx.borrow() != BackendMode::Adm { break; }
                Err(())
            }
        };

        let Ok(mut stream) = stream else {
            emit_disconnected(app, store).await;
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                _ = mode_rx.changed() => { if *mode_rx.borrow() != BackendMode::Adm { break; } }
            }
            continue;
        };

        let _ = stream.set_nodelay(true);

        let mut handshake = HANDSHAKE;
        handshake[40..42].copy_from_slice(&udp_port.unwrap_or(0).to_be_bytes());
        handshake[44..46].copy_from_slice(&0u16.to_be_bytes());
        handshake[60..66].copy_from_slice(&peer_id);

        if tokio::time::timeout(Duration::from_secs(2), stream.write_all(&handshake))
            .await
            .map(|r| r.is_err())
            .unwrap_or(true)
        {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                _ = mode_rx.changed() => { if *mode_rx.borrow() != BackendMode::Adm { break; } }
            }
            continue;
        }

        {
            let mut bi = backend_info.lock().await;
            bi.active_engine = "adm".into();
            let _ = app.emit("backend-info", &*bi);
        }

        let (mut reader, mut writer) = stream.into_split();
        let mut tcp_buf = Vec::with_capacity(262_144);
        let mut chunk = [0u8; 8192];
        let mut udp_buf = [0u8; 2048];

        const MIN_FLUSH_INTERVAL: Duration = Duration::from_millis(16);
        let mut pending: BTreeMap<(Vec<usize>, String), JuceVar> = BTreeMap::new();
        let mut last_flush = Instant::now() - MIN_FLUSH_INTERVAL;
        let flush_sleep = tokio::time::sleep(Duration::from_secs(3600));
        tokio::pin!(flush_sleep);
        let mut flush_armed = false;

        loop {
            tokio::select! {
                read_res = reader.read(&mut chunk) => {
                    match read_res {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            tcp_buf.extend_from_slice(&chunk[..n]);
                            for frame in extract_frames(&mut tcp_buf) {
                                handle_adm_frame(app, store, backend_info, cmd_tx, &frame).await;
                            }
                        }
                    }
                }
                udp_res = async {
                    match &udp_sock {
                        Some(sock) => sock.recv_from(&mut udp_buf).await,
                        None => std::future::pending().await,
                    }
                } => {
                    if let Ok((n, src)) = udp_res {
                        if src.ip().is_loopback() {
                            if let Some(mf) = parse_meter_packet(&udp_buf[..n]) {
                                let _ = app.emit("meter-levels", mf.main_stereo());
                                let _ = app.emit("meter-frame", &mf);
                            }
                        }
                    }
                }
                Some(cmd) = cmd_rx.recv() => {
                    // Internal Direct-USB-only control messages must never reach ADM's ValueTree
                    if cmd.prop.starts_with("__hw_") {
                        continue;
                    }
                    if store.lock().await.device_path.is_none() {
                        continue;
                    }
                    let now = Instant::now();
                    if pending.is_empty() && now.duration_since(last_flush) >= MIN_FLUSH_INTERVAL {
                        let pkt = encode_property_change(&cmd.path, &cmd.prop, &cmd.value, seq);
                        seq = seq.wrapping_add(1);
                        last_flush = now;
                        if tokio::time::timeout(Duration::from_secs(2), writer.write_all(&pkt))
                            .await
                            .map(|r| r.is_err())
                            .unwrap_or(true)
                        {
                            break;
                        }
                    } else {
                        pending.insert((cmd.path, cmd.prop), cmd.value);
                        if !flush_armed {
                            let deadline = last_flush + MIN_FLUSH_INTERVAL;
                            flush_sleep.as_mut().reset(deadline);
                            flush_armed = true;
                        }
                    }
                }
                _ = &mut flush_sleep, if flush_armed => {
                    flush_armed = false;
                    if !pending.is_empty() {
                        let batch = std::mem::take(&mut pending);
                        let mut out = Vec::with_capacity(batch.len() * 80);
                        for ((path, prop), value) in batch {
                            let pkt = encode_property_change(&path, &prop, &value, seq);
                            seq = seq.wrapping_add(1);
                            out.extend_from_slice(&pkt);
                        }
                        last_flush = Instant::now();
                        if tokio::time::timeout(Duration::from_secs(2), writer.write_all(&out))
                            .await
                            .map(|r| r.is_err())
                            .unwrap_or(true)
                        {
                            break;
                        }
                    }
                }
                Ok(_) = addr_rx.changed() => {
                    if *addr_rx.borrow() != Some(addr) {
                        break;
                    }
                }
                Ok(_) = mode_rx.changed() => {
                    if *mode_rx.borrow() != BackendMode::Adm {
                        break;
                    }
                }
            }
        }

        emit_disconnected(app, store).await;
        if *mode_rx.borrow() != BackendMode::Adm {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

async fn run_backend_coordinator(
    app: AppHandle,
    mut addr_rx: watch::Receiver<Option<SocketAddr>>,
    mut mode_rx: watch::Receiver<BackendMode>,
    cmd_tx: mpsc::UnboundedSender<OutboundPropertyChange>,
    mut cmd_rx: mpsc::UnboundedReceiver<OutboundPropertyChange>,
    store: Arc<Mutex<AdmStore>>,
    backend_info: Arc<Mutex<BackendInfo>>,
) {
    loop {
        if APP_EXITING.load(Ordering::Relaxed) {
            break;
        }
        let mode = *mode_rx.borrow();
        match mode {
            BackendMode::DirectUsb => {
                run_direct_usb_session(&app, &mut mode_rx, &mut cmd_rx, &store, &backend_info).await;
                // If the USB worker ended on its own (e.g. driver failed to load) rather than
                // because the user switched engines, back off instead of respawning in a hot loop.
                if *mode_rx.borrow() == BackendMode::DirectUsb && !APP_EXITING.load(Ordering::Relaxed) {
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                        _ = mode_rx.changed() => {}
                    }
                }
            }
            BackendMode::Adm => {
                run_adm_session(
                    &app,
                    &mut addr_rx,
                    &mut mode_rx,
                    &cmd_tx,
                    &mut cmd_rx,
                    &store,
                    &backend_info,
                )
                .await;
                if *mode_rx.borrow() == BackendMode::Adm && !APP_EXITING.load(Ordering::Relaxed) {
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                        _ = mode_rx.changed() => {}
                    }
                }
            }
        }
    }
}

#[cfg(target_os = "windows")]
fn find_exe_recursive(dir: &std::path::Path, target_lower: &str, depth: usize) -> Option<PathBuf> {
    if depth == 0 {
        return None;
    }
    let entries = std::fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() {
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                if name.eq_ignore_ascii_case(target_lower) {
                    return Some(path);
                }
            }
        } else if path.is_dir() {
            if let Some(found) = find_exe_recursive(&path, target_lower, depth - 1) {
                return Some(found);
            }
        }
    }
    None
}

fn ensure_audient_device_manager_running() {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const DETACHED_PROCESS: u32 = 0x0000_0008;

        // Check if AudientDeviceManager.exe is already running (without flashing a console)
        if let Ok(out) = std::process::Command::new("tasklist")
            .args(["/FI", "IMAGENAME eq AudientDeviceManager.exe", "/NH"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
        {
            let stdout = String::from_utf8_lossy(&out.stdout);
            if stdout.to_ascii_lowercase().contains("audientdevicemanager.exe") {
                return;
            }
        }

        // Locate AudientDeviceManager.exe across standard Audient install roots
        let mut roots: Vec<PathBuf> = Vec::new();
        for env_key in ["ProgramW6432", "ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"] {
            if let Ok(base) = std::env::var(env_key) {
                let p = PathBuf::from(&base).join("Audient");
                if p.exists() {
                    roots.push(p);
                }
                let p_prog = PathBuf::from(&base).join("Programs").join("Audient");
                if p_prog.exists() {
                    roots.push(p_prog);
                }
            }
        }

        for root in roots {
            if let Some(exe) = find_exe_recursive(&root, "audientdevicemanager.exe", 4) {
                let mut cmd = std::process::Command::new(&exe);
                if let Some(parent) = exe.parent() {
                    cmd.current_dir(parent);
                }
                let _ = cmd
                    .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS)
                    .spawn();
                return;
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        let running = std::process::Command::new("pgrep")
            .args(["-x", "AudientDeviceManager"])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if running {
            return;
        }
            let candidates = [
                "/Library/Application Support/Audient/AudientDeviceManager.app/Contents/MacOS/AudientDeviceManager",
                "/Library/Application Support/Audient/iD/AudientDeviceManager.app/Contents/MacOS/AudientDeviceManager",
                "/Library/Application Support/Audient/AudientDeviceManager",
                "/Applications/iD.app/Contents/MacOS/AudientDeviceManager",
                "/Applications/iD.app/Contents/Resources/AudientDeviceManager",
                "/Applications/iD Control.app/Contents/MacOS/AudientDeviceManager",
                "/Applications/iD Control.app/Contents/Resources/AudientDeviceManager",
                "/Applications/Audient/iD.app/Contents/Resources/AudientDeviceManager",
            ];
            for c in candidates {
                let p = PathBuf::from(c);
                if p.exists() {
                    let _ = std::process::Command::new(&p).spawn();
                    return;
                }
            }
            let _ = std::process::Command::new("open")
                .args(["-gj", "-a", "AudientDeviceManager"])
                .spawn();
    }
}

#[cfg(target_os = "macos")]
fn macos_tray_template_icon() -> tauri::image::Image<'static> {
    // 44x44 (@2x Retina = 22pt) monochrome alpha-only silhouette matching the Option A app icon:
    // 270° outer level arc (7:30..2:00 at 100% alpha, 2:00..4:30 unlit track at 32% alpha)
    // + inner rotary knob ring + rounded indicator pointer at 2 o'clock.
    // Marked as a macOS template image (`icon_as_template(true)`), so macOS automatically
    // tints it white on Dark Mode menu bars and dark on Light Mode menu bars while preserving
    // the subtle 32% alpha track contrast (just like native macOS Wi-Fi / Volume icons).
    const SIZE: usize = 44;
    let cx = 22.0_f32;
    let cy = 22.5_f32;

    let arc_r = 16.5_f32;
    let arc_hw = 1.9_f32;
    let gap_start = 45.0_f32.to_radians();  // 4:30 o'clock (screen +y down)
    let gap_end = 135.0_f32.to_radians();   // 7:30 o'clock
    let lit_end = (-30.6_f32).to_radians(); // ~2:00 o'clock (72% of 270° sweep)

    let cap_unlit_x = cx + arc_r * gap_start.cos();
    let cap_unlit_y = cy + arc_r * gap_start.sin();
    let cap_start_x = cx + arc_r * gap_end.cos();
    let cap_start_y = cy + arc_r * gap_end.sin();
    let cap_lit_x = cx + arc_r * lit_end.cos();
    let cap_lit_y = cy + arc_r * lit_end.sin();

    // Match Option A's knob-to-arc proportion (~0.64)
    let ring_r = 10.6_f32;
    let ring_hw = 1.5_f32;

    // Rounded pointer aligned with lit arc end (-30.6°), cleanly inset from center & rim
    let px0 = cx + 4.2 * lit_end.cos();
    let py0 = cy + 4.2 * lit_end.sin();
    let px1 = cx + 7.9 * lit_end.cos();
    let py1 = cy + 7.9 * lit_end.sin();
    let ptr_hw = 1.55_f32;
    let seg_dx = px1 - px0;
    let seg_dy = py1 - py0;
    let seg_len_sq = seg_dx * seg_dx + seg_dy * seg_dy;

    let mut rgba = vec![0u8; SIZE * SIZE * 4];
    for y in 0..SIZE {
        for x in 0..SIZE {
            let mut alpha_sum = 0.0_f32;
            // 4x4 supersampling for crisp Retina anti-aliasing
            for sy in 0..4 {
                let fy = (y as f32) + (sy as f32 + 0.5) * 0.25;
                let dy = fy - cy;
                for sx in 0..4 {
                    let fx = (x as f32) + (sx as f32 + 0.5) * 0.25;
                    let dx = fx - cx;
                    let r = (dx * dx + dy * dy).sqrt();
                    let ang = dy.atan2(dx);

                    let in_arc_band = (r - arc_r).abs() <= arc_hw;
                    let in_gap = ang > gap_start && ang < gap_end;
                    let in_unlit_span = ang > lit_end && ang <= gap_start;

                    // 1. Active lit arc (7:30 clockwise to 2:00) with rounded endcaps
                    let on_lit_arc = (in_arc_band && !in_gap && !in_unlit_span)
                        || ((fx - cap_start_x).hypot(fy - cap_start_y) <= arc_hw)
                        || ((fx - cap_lit_x).hypot(fy - cap_lit_y) <= arc_hw);

                    // 2. Unlit track tail (2:00 to 4:30) with rounded endcap
                    let on_unlit_arc = (in_arc_band && in_unlit_span)
                        || ((fx - cap_unlit_x).hypot(fy - cap_unlit_y) <= arc_hw);

                    // 3. Inner rotary knob ring
                    let on_ring = (r - ring_r).abs() <= ring_hw;

                    // 4. Rounded indicator pointer inside knob
                    let t = (((fx - px0) * seg_dx + (fy - py0) * seg_dy) / seg_len_sq).clamp(0.0, 1.0);
                    let on_ptr = (fx - (px0 + t * seg_dx)).hypot(fy - (py0 + t * seg_dy)) <= ptr_hw;

                    if on_lit_arc || on_ring || on_ptr {
                        alpha_sum += 1.0;
                    } else if on_unlit_arc {
                        alpha_sum += 0.32;
                    }
                }
            }
            if alpha_sum > 0.0 {
                let alpha = ((alpha_sum / 16.0) * 255.0).round().clamp(0.0, 255.0) as u8;
                let idx = (y * SIZE + x) * 4;
                rgba[idx] = 0;
                rgba[idx + 1] = 0;
                rgba[idx + 2] = 0;
                rgba[idx + 3] = alpha;
            }
        }
    }
    tauri::image::Image::new_owned(rgba, SIZE as u32, SIZE as u32)
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (addr_tx, addr_rx) = watch::channel(None);

    let cmd_tx_loop = cmd_tx.clone();
    let builder = tauri::Builder::default();
    #[cfg(not(target_os = "macos"))]
    let builder = builder.plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
        show_main_window(app);
    }));
    builder
        .invoke_handler(tauri::generate_handler![
            get_adm_status,
            get_backend_info,
            list_devices,
            select_device,
            set_device_nickname,
            get_system_accent,
            get_system_appearance,
            set_backend_mode,
            get_full_state,
            save_hardware_boot_state,
            load_hardware_boot_state,
            set_param,
            set_property,
            set_volume,
            get_volume,
            get_custom_fn_mode,
            set_custom_fn_mode,
            get_ui_prefs,
            save_ui_prefs,
            set_window_size,
            resize_compact_window,
            set_always_on_top,
            minimize_window,
            set_ui_visible,
            get_window_state,
            toggle_maximize_window,
            toggle_fullscreen_window,
            hide_to_tray,
            quit_app,
            install_app_update,
            open_external_url,
            get_tray_menu_state,
            hide_tray_menu,
            tray_menu_action
        ])
        .setup(move |app| {
            let config_path = app
                .path()
                .app_config_dir()
                .ok()
                .map(|d| d.join("config.json"));
            let mut adm_store = AdmStore::new(config_path);
            let direct_ok = is_driver_dll_available();
            let initial_mode = if adm_store.config.backend_mode == BackendMode::DirectUsb && !direct_ok {
                adm_store.config.backend_mode = BackendMode::Adm;
                BackendMode::Adm
            } else {
                adm_store.config.backend_mode
            };
            DIRECT_USB_ACTIVE.store(initial_mode == BackendMode::DirectUsb, Ordering::SeqCst);
            spawn_mdns_browser(addr_tx);
            let (mode_tx, mode_rx) = watch::channel(initial_mode);
            let backend_info = Arc::new(Mutex::new(BackendInfo {
                mode: initial_mode,
                active_engine: if initial_mode == BackendMode::DirectUsb {
                    "direct_usb".into()
                } else {
                    "adm".into()
                },
                direct_available: direct_ok,
                device_id: adm_store.active_device_id.clone(),
                device_name: "Audient".into(),
                serial: String::new(),
                platform: std::env::consts::OS.to_string(),
                app_version: env!("CARGO_PKG_VERSION").to_string(),
            }));
            let saved_layout = adm_store.config.window_layout.clone();
            let saved_ui_prefs = adm_store.config.ui_prefs.clone();
            let store = Arc::new(Mutex::new(adm_store));
            app.manage(AppState {
                cmd_tx,
                mode_tx,
                backend_info: backend_info.clone(),
                store: store.clone(),
            });

            if let Some(window) = app.get_webview_window("main") {
                let start_compact = saved_layout.mode.as_deref() == Some("compact");
                CURRENT_WINDOW_IS_FULL.store(!start_compact, Ordering::Relaxed);
                #[cfg(target_os = "windows")]
                win32_sync_dwm_frame(&window, !start_compact);
                #[cfg(target_os = "macos")]
                macos_sync_window_mode(&window, !start_compact);
                let scale = window.scale_factor().unwrap_or(1.0);

                if start_compact {
                    let compact_aspect = 512.0 / 344.0;
                    let pref_w = saved_ui_prefs
                        .get("compactWidth")
                        .and_then(|v| v.as_f64())
                        .unwrap_or(440.0)
                        .clamp(320.0, 640.0);
                    let pref_h = (pref_w / compact_aspect).round();
                    let phys_w = saved_layout
                        .compact
                        .width
                        .map(|v| v as i32)
                        .unwrap_or_else(|| (pref_w * scale).round() as i32)
                        .max((320.0 * scale).round() as i32);
                    let phys_h = saved_layout
                        .compact
                        .height
                        .map(|v| v as i32)
                        .unwrap_or_else(|| (pref_h * scale).round() as i32)
                        .max((215.0 * scale).round() as i32);

                    let _ = window.set_resizable(false);
                    let _ = window.set_min_size(Some(Size::Logical(LogicalSize {
                        width: 320.0,
                        height: (320.0 / compact_aspect).round(),
                    })));
                    let pinned_compact = saved_ui_prefs
                        .get("pinnedCompact")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    let _ = window.set_always_on_top(pinned_compact);

                    if let (Some(sx), Some(sy)) = (saved_layout.compact.x, saved_layout.compact.y) {
                        let pos = validate_window_position(&window, sx, sy, phys_w, phys_h);
                        set_window_rect_atomic(&window, pos, phys_w, phys_h);
                    } else {
                        let _ = window.set_size(Size::Logical(LogicalSize {
                            width: pref_w,
                            height: pref_h,
                        }));
                    }
                } else {
                    let pinned_full = saved_ui_prefs
                        .get("pinned")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    let _ = window.set_always_on_top(pinned_full);

                    let min_phys_w = (1330.0 * scale).round() as i32;
                    let min_phys_h = (790.0 * scale).round() as i32;
                    if let (Some(sx), Some(sy)) = (saved_layout.full.x, saved_layout.full.y) {
                        let phys_w = saved_layout
                            .full
                            .width
                            .map(|v| (v as i32).max(min_phys_w))
                            .unwrap_or(min_phys_w);
                        let phys_h = saved_layout
                            .full
                            .height
                            .map(|v| (v as i32).max(min_phys_h))
                            .unwrap_or(min_phys_h);
                        let pos = validate_window_position(&window, sx, sy, phys_w, phys_h);
                        set_window_rect_atomic(&window, pos, phys_w, phys_h);
                    }
                    if saved_layout.full.maximized {
                        let _ = window.maximize();
                    }
                }
                WINDOW_LAYOUT_READY.store(true, Ordering::Relaxed);
            }

            let _ = ensure_tray_menu_window(app.handle());

            let mut tray_builder = TrayIconBuilder::with_id("main-tray")
                .tooltip("iD Interface")
                .show_menu_on_left_click(false)
                .on_tray_icon_event(|tray, event| match event {
                    TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    }
                    | TrayIconEvent::DoubleClick {
                        button: MouseButton::Left,
                        ..
                    } => {
                        if let Some(tw) = tray.app_handle().get_webview_window("tray-menu") {
                            let _ = tw.hide();
                        }
                        show_main_window(tray.app_handle());
                    }
                    TrayIconEvent::Click {
                        button: MouseButton::Right,
                        button_state: MouseButtonState::Up,
                        position,
                        ..
                    } => {
                        show_tray_menu_at(tray.app_handle(), position);
                    }
                    _ => {}
                });

            #[cfg(target_os = "macos")]
            {
                tray_builder = tray_builder
                    .icon(macos_tray_template_icon())
                    .icon_as_template(true);
            }
            #[cfg(not(target_os = "macos"))]
            if let Some(icon) = app.default_window_icon().cloned() {
                tray_builder = tray_builder.icon(icon);
            }
            let _ = tray_builder.build(app);

            let handle = app.handle().clone();
            tauri::async_runtime::spawn(run_backend_coordinator(
                handle,
                addr_rx,
                mode_rx,
                cmd_tx_loop,
                cmd_rx,
                store,
                backend_info,
            ));
            Ok(())
        })
        .on_window_event(|window, event| {
            if window.label() == "tray-menu" {
                match event {
                    tauri::WindowEvent::Focused(false) => {
                        LAST_TRAY_BLUR_MS.store(now_epoch_ms(), Ordering::Relaxed);
                        let _ = window.hide();
                    }
                    tauri::WindowEvent::CloseRequested { api, .. } => {
                        api.prevent_close();
                        let _ = window.hide();
                    }
                    _ => {}
                }
                return;
            }
            if window.label() != "main" {
                return;
            }
            match event {
                tauri::WindowEvent::Resized(_) | tauri::WindowEvent::Moved(_) => {
                    if let Some(wv) = window.app_handle().get_webview_window(window.label()) {
                        if let Ok(min) = wv.is_minimized() {
                            if min {
                                UI_SURFACE_ACTIVE.store(false, Ordering::Relaxed);
                            } else if wv.is_visible().unwrap_or(true) {
                                UI_SURFACE_ACTIVE.store(true, Ordering::Relaxed);
                            }
                        }
                        let _ = emit_window_state_if_changed(&wv, false);
                        schedule_window_layout_save(wv);
                    }
                }
                tauri::WindowEvent::Focused(true) => {
                    UI_SURFACE_ACTIVE.store(true, Ordering::Relaxed);
                }
                tauri::WindowEvent::CloseRequested { api, .. } => {
                    // Always prevent synchronous close on the GUI thread and never call
                    // `blocking_lock()` on `state.store` (prevents main-thread Win32 deadlocks).
                    api.prevent_close();
                    let pref_key = close_action_pref_key();
                    let snap = window
                        .app_handle()
                        .get_webview_window(window.label())
                        .map(|wv| snapshot_window_bounds(&wv));
                    let app_handle = window.app_handle().clone();
                    let win_clone = window.clone();
                    tauri::async_runtime::spawn(async move {
                        let close_action = {
                            let state = app_handle.state::<AppState>();
                            let mut st = state.store.lock().await;
                            if let Some(ref s) = snap {
                                apply_window_bounds(s, &mut st.config);
                            }
                            st.save_current_config();
                            st.config
                                .ui_prefs
                                .get(pref_key)
                                .or_else(|| {
                                    #[cfg(not(target_os = "macos"))]
                                    {
                                        st.config.ui_prefs.get("closeAction")
                                    }
                                    #[cfg(target_os = "macos")]
                                    {
                                        None
                                    }
                                })
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string())
                        };
                        match close_action.as_deref() {
                            Some("tray") => {
                                UI_SURFACE_ACTIVE.store(false, Ordering::Relaxed);
                                let _ = win_clone.hide();
                                #[cfg(target_os = "macos")]
                                {
                                    let _ = app_handle
                                        .set_activation_policy(tauri::ActivationPolicy::Accessory);
                                }
                            }
                            Some("quit") => {
                                finish_quit(app_handle).await;
                            }
                            _ => {
                                let _ = win_clone.emit("request-close-prompt", ());
                            }
                        }
                    });
                }
                _ => {}
            }
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app_handle, event| {
            match event {
                #[cfg(target_os = "macos")]
                tauri::RunEvent::Reopen { .. } => {
                    show_main_window(app_handle);
                }
                tauri::RunEvent::Exit => {
                    // Wait for the Direct USB worker to finish any in-flight USB control transfer
                    // and release IOKit cleanly (prevents iD2 EP0 kIOReturnNotResponding 0xe00002ed on reopen).
                    wait_for_usb_worker_shutdown();
                }
                _ => {}
            }
            let _ = app_handle;
        });
}
