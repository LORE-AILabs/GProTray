//! Read-only HID++ 2.0 device discovery and state reading for Logitech mice.
//!
//! P0 stage performs strictly read-only HID++ queries:
//! - Root (0x0000), FeatureSet (0x0001), DeviceInfo (0x0003), DeviceName (0x0005)
//! - AdjustableDPI (0x2201) / ExtendedAdjustableDPI (0x2202)
//! - ReportRate (0x8060) / ExtendedReportRate (0x8061)
//! - OnboardProfiles (0x8100)
//! - Receiver pairing info (HID++ 1.0 Reg 0x02 / 0xB5) when mouse is asleep.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::dpi_restore::DpiScope;
use crate::hidpp::{
    CollectionLayout, Error, EventSink, ReadBudget, Result, Transport, DIRECT_INDEX, HIDPP_LONG_USAGE, HIDPP_SHORT_USAGE,
    HIDPP_USAGE_PAGE,
};
use crate::onboard::{self, LedEffect, OnboardInfo, OnboardSnapshot, ProfileEdit, ProfileRead, ProfileRevision};
use crate::win_hid::{enumerate_logitech_hid, HidInterfaceInfo};

pub mod feature {
    pub const ROOT: u16 = 0x0000;
    pub const FEATURE_SET: u16 = 0x0001;
    pub const DEVICE_INFO: u16 = 0x0003;
    pub const DEVICE_NAME: u16 = 0x0005;
    pub const ADJUSTABLE_DPI: u16 = 0x2201;
    pub const EXTENDED_DPI: u16 = 0x2202;
    pub const REPORT_RATE: u16 = 0x8060;
    pub const EXTENDED_REPORT_RATE: u16 = 0x8061;
    pub const COLOR_LED_EFFECTS: u16 = 0x8070;
    pub const ONBOARD_PROFILES: u16 = 0x8100;
}

const RECEIVER_PIDS: &[u16] = &[
    0xC517, 0xC52B, 0xC52F, 0xC531, 0xC532, 0xC534, 0xC539, 0xC53A, 0xC53D, 0xC53F, 0xC541,
    0xC545, 0xC547, 0xC548, 0xC54D,
];

const PROBE_TIMEOUT: Duration = Duration::from_millis(350);
const TIMEOUT: Duration = Duration::from_millis(1500);
const SCAN_TIMEOUT: Duration = Duration::from_secs(5);
const FULL_SCAN_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_FEATURES: u8 = 96;
const MAX_FIRMWARE_ENTITIES: u8 = 16;
const MAX_DEVICE_NAME_BYTES: usize = 64;
const EXTENDED_RATES: [u32; 7] = [125, 250, 500, 1000, 2000, 4000, 8000];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionStatus {
    Connected,
    Sleeping,
    Disconnected,
}

#[derive(Debug, Clone)]
pub struct FeatureEntry {
    pub id: u16,
    pub index: u8,
    pub flags: u8,
    pub version: u8,
}

#[derive(Debug, Clone)]
pub struct DpiInfo {
    pub feature_id: u16,
    pub current: u16,
    pub default: Option<u16>,
    pub min: u16,
    pub max: u16,
    pub supported: Vec<u16>,
}

#[derive(Debug, Clone)]
pub struct ReportRateInfo {
    pub feature_id: u16,
    pub current_hz: u32,
    pub supported_hz: Vec<u32>,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct MouseSnapshot {
    pub status: ConnectionStatus,
    pub transport_path: String,
    pub device_index: u8,
    pub generation: u64,
    pub receiver_vid: u16,
    pub receiver_pid: u16,
    pub receiver_product: String,
    pub name: String,
    pub firmware_name: Option<String>,
    pub unit_id: Option<String>,
    pub model_ids: Vec<u16>,
    pub firmware_version: Option<String>,
    pub protocol: Option<(u8, u8)>,
    pub features: BTreeMap<u16, FeatureEntry>,
    pub(crate) discovery_complete: bool,
    pub dpi: Option<DpiInfo>,
    pub report_rate: Option<ReportRateInfo>,
    pub onboard: Option<OnboardSnapshot>,
    pub warnings: Vec<String>,
    pub receiver_notification_warning: Option<String>,
}

impl Default for MouseSnapshot {
    fn default() -> Self {
        Self {
            status: ConnectionStatus::Disconnected,
            transport_path: String::new(),
            device_index: 0,
            generation: 0,
            receiver_vid: 0,
            receiver_pid: 0,
            receiver_product: String::new(),
            name: "Logicoolマウス".into(),
            firmware_name: None,
            unit_id: None,
            model_ids: Vec::new(),
            firmware_version: None,
            protocol: None,
            features: BTreeMap::new(),
            discovery_complete: false,
            dpi: None,
            report_rate: None,
            onboard: None,
            warnings: Vec::new(),
            receiver_notification_warning: None,
        }
    }
}

pub fn is_receiver(pid: u16, product: &str) -> bool {
    RECEIVER_PIDS.contains(&pid) || product.to_ascii_lowercase().contains("receiver")
}

/// Shared interface key for pairing short (`col01`) and long (`col02`) HID++ collections.
pub fn interface_key(path: &str) -> String {
    let lower = path.to_ascii_lowercase();
    let mut key = match lower.find("&col") {
        Some(i) => format!("{}{}", &lower[..i], &lower[(i + 6).min(lower.len())..]),
        None => lower,
    };
    if let Some(i) = key.find("#{") {
        key.truncate(i);
    }
    if let Some(i) = key.rfind('&') {
        key.truncate(i);
    }
    key
}

fn be16(hi: u8, lo: u8) -> u16 {
    u16::from_be_bytes([hi, lo])
}

/// Decodes HID++ DPI list (0x2201/0x2202): big-endian u16 values until 0,
/// where `0b111x_xxxx_xxxx_xxxx` encodes step size up to the next value.
fn parse_dpi_list(bytes: &[u8]) -> Result<Vec<u16>> {
    let mut out = Vec::new();
    let mut words = bytes.chunks_exact(2).map(|pair| be16(pair[0], pair[1]));
    let invalid = || Error::Other("対応DPI一覧のステップ範囲が不正です".into());
    while let Some(value) = words.next() {
        if value == 0 {
            break;
        }
        if value >> 13 == 0b111 {
            let step = u32::from(value & 0x1FFF);
            let start = u32::from(*out.last().ok_or_else(invalid)?);
            let end = u32::from(words.next().ok_or_else(invalid)?);
            if step == 0 || start + step > end || end > 0xDFFF {
                return Err(invalid());
            }
            out.extend(((start + step)..=end).step_by(step as usize).map(|dpi| dpi as u16));
        } else {
            out.push(value);
        }
    }
    Ok(out)
}

pub fn parse_model_ids(r: &[u8]) -> Vec<u16> {
    if r.len() < 13 {
        return Vec::new();
    }
    let transports = r[6];
    let mut ids = Vec::new();
    let mut off = 7;
    for flag in [0x01u8, 0x02, 0x04, 0x08] {
        if (transports & flag) != 0 && off + 1 < 13 {
            let pid = be16(r[off], r[off + 1]);
            if pid != 0 {
                ids.push(pid);
            }
            off += 2;
        }
    }
    ids
}

const G_PRO_WIRELESS_PIDS: &[u16] = &[0x4079, 0xC088, 0xAADF];

fn supported_model(device_index: u8, usb_pid: u16, model_ids: &[u16]) -> bool {
    if device_index == DIRECT_INDEX {
        G_PRO_WIRELESS_PIDS.contains(&usb_pid)
            && model_ids.iter().all(|id| G_PRO_WIRELESS_PIDS.contains(id))
    } else {
        !model_ids.is_empty() && model_ids.iter().all(|id| G_PRO_WIRELESS_PIDS.contains(id))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceTarget {
    path: String,
    index: u8,
    generation: u64,
    unit_id: String,
}

#[derive(Debug, Clone)]
pub struct WriteTarget {
    pub device: DeviceTarget,
    active: (u8, u16),
}

impl MouseSnapshot {
    fn is_supported_model(&self) -> bool {
        supported_model(self.device_index, self.receiver_pid, &self.model_ids)
    }

    pub fn device_target(&self) -> Option<DeviceTarget> {
        if self.status != ConnectionStatus::Connected || !self.discovery_complete || !self.is_supported_model() {
            return None;
        }
        let unit_id = self.unit_id.as_ref()?;
        if unit_id == "00000000" || unit_id == "ffffffff" {
            return None;
        }
        Some(DeviceTarget {
            path: self.transport_path.clone(),
            index: self.device_index,
            generation: self.generation,
            unit_id: unit_id.clone(),
        })
    }

    pub fn write_target(&self) -> Option<WriteTarget> {
        let onboard = self.onboard.as_ref().filter(|ob| ob.info.supports_writes())?;
        if onboard.directory_status != onboard::ProfileReadStatus::Ready {
            return None;
        }
        let active = (onboard.mode, onboard.active_sector);
        if active != (2, 0) && (active.0 != 1 || !onboard.profiles.iter().any(|p| p.sector == active.1 && p.enabled)) {
            return None;
        }
        Some(WriteTarget { device: self.device_target()?, active })
    }
}

fn target_changed() -> Error {
    Error::Other("操作対象のマウスまたはプロファイルが変わりました。状態を再読み込みしてください".into())
}

#[derive(Debug)]
pub enum LiveDpiError {
    Unavailable(Error),
    Failed(Error),
}

impl LiveDpiError {
    fn into_error(self) -> Error {
        match self {
            Self::Unavailable(error) | Self::Failed(error) => error,
        }
    }
}

impl From<Error> for LiveDpiError {
    fn from(error: Error) -> Self {
        match error {
            Error::Timeout | Error::Disconnected | Error::ReadInterrupted => Self::Unavailable(error),
            _ => Self::Failed(error),
        }
    }
}

fn marketing_name(pid: u16) -> Option<&'static str> {
    match pid {
        0x4079 | 0xC088 | 0xAADF => Some("G PRO Wireless"),
        0x4093 | 0xC094 | 0xAB00 => Some("G PRO X SUPERLIGHT"),
        _ => None,
    }
}

pub struct HidCollectionPair {
    pub long: HidInterfaceInfo,
    pub short: Option<HidInterfaceInfo>,
}

fn find_hidpp_collections(keep_scanning: impl Fn() -> bool) -> Vec<HidCollectionPair> {
    let all = enumerate_logitech_hid(keep_scanning);
    let mut shorts: HashMap<String, HidInterfaceInfo> = HashMap::new();
    let mut longs = Vec::new();

    for iface in all {
        if iface.usage_page != HIDPP_USAGE_PAGE {
            continue;
        }
        if iface.usage == HIDPP_SHORT_USAGE {
            shorts.insert(interface_key(&iface.path), iface);
        } else if iface.usage == HIDPP_LONG_USAGE {
            longs.push(iface);
        }
    }

    longs
        .into_iter()
        .map(|long| {
            let short = shorts.remove(&interface_key(&long.path));
            HidCollectionPair { long, short }
        })
        .collect()
}

pub struct MouseManager {
    transports: HashMap<String, Transport>,
    events: EventSink,
    last_connected: Option<MouseSnapshot>,
    enable_notifications: bool,
    notification_errors: HashMap<String, String>,
    pending_notifications: HashSet<String>,
    stop: Arc<AtomicBool>,
    generation: u64,
}

impl MouseManager {
    pub fn new(events: EventSink) -> Self {
        Self {
            transports: HashMap::new(),
            events,
            last_connected: None,
            enable_notifications: false,
            notification_errors: HashMap::new(),
            pending_notifications: HashSet::new(),
            stop: Arc::new(AtomicBool::new(false)),
            generation: 0,
        }
    }

    pub fn new_with_notifications(events: EventSink, stop: Arc<AtomicBool>) -> Self {
        Self { enable_notifications: true, stop, ..Self::new(events) }
    }

    pub fn scan_and_read(&mut self) -> MouseSnapshot {
        self.scan(ProfileRead::Live)
    }

    pub fn scan(&mut self, read: ProfileRead) -> MouseSnapshot {
        let budget = self.read_budget(read);
        self.scan_with_budget(read, &budget)
    }

    pub fn resync(&mut self, read: ProfileRead) -> MouseSnapshot {
        let budget = self.read_budget(read);
        self.refresh_selected_with_budget(read, None, &budget)
            .unwrap_or_else(|_| self.scan_with_budget(read, &budget))
    }

    fn read_budget(&self, read: ProfileRead) -> Arc<ReadBudget> {
        let timeout = if read == ProfileRead::Full { FULL_SCAN_TIMEOUT } else { SCAN_TIMEOUT };
        ReadBudget::new(timeout, &self.stop)
    }

    fn scan_with_budget(&mut self, read: ProfileRead, budget: &Arc<ReadBudget>) -> MouseSnapshot {
        let mut snapshot = self.scan_once(read, budget);
        let needs_reopen = if snapshot.status == ConnectionStatus::Connected {
            self.transports.get(&snapshot.transport_path).is_some_and(Transport::needs_reopen)
        } else {
            self.transports.values().any(Transport::needs_reopen)
        };
        if budget.time_left().is_ok() && needs_reopen {
            snapshot = self.scan_once(read, budget);
        }
        snapshot
    }

    // Feature indices, identity and capability lists belong to this connection.
    // Topology changes discard the snapshot, and each sync rechecks the unit ID.
    // The onboard cache also expires on a mode/sector change or onboard notification.
    // Manual refresh and the editor read the device again, including silent external edits.
    pub fn invalidate_connection(&mut self) {
        self.last_connected = None;
    }

    pub fn prepare_resume(&mut self) {
        if let Some(snap) = &mut self.last_connected {
            self.generation += 1;
            snap.generation = self.generation;
            snap.onboard = None;
        }
    }

    fn scan_once(&mut self, read: ProfileRead, budget: &Arc<ReadBudget>) -> MouseSnapshot {
        let mut pairs = find_hidpp_collections(|| budget.time_left().is_ok());
        if budget.time_left().is_err() {
            self.invalidate_connection();
            return MouseSnapshot { warnings: vec!["機器の探索を中断しました".into()], ..Default::default() };
        }
        let previous_path = self.last_connected.as_ref().map(|s| s.transport_path.as_str());
        pairs.sort_by_key(|p| (Some(p.long.path.as_str()) != previous_path,
            !G_PRO_WIRELESS_PIDS.contains(&p.long.pid)));
        let layouts: HashMap<_, _> = pairs.iter().map(|p| {
            (p.long.path.as_str(), CollectionLayout::new(&p.long, p.short.as_ref()))
        }).collect();
        let mut retired = HashSet::new();
        self.transports.retain(|path, tr| {
            if !layouts.get(path.as_str()).is_some_and(|layout| tr.matches_collections(layout))
                || tr.needs_reopen()
            {
                retired.insert(path.clone());
                return tr.wait_for_retired_reads(budget).is_err();
            }
            true
        });
        if previous_path.is_some_and(|path| retired.contains(path)) {
            self.invalidate_connection();
        }

        let mut warnings = Vec::new();
        self.notification_errors.retain(|path, _| layouts.contains_key(path.as_str()));
        self.pending_notifications.retain(|path| layouts.contains_key(path.as_str()));
        for pair in &pairs {
            if budget.time_left().is_err() {
                break;
            }
            if !self.transports.contains_key(&pair.long.path) {
                match Transport::open(&pair.long, pair.short.as_ref(), self.events.clone()) {
                    Ok(t) => {
                        self.transports.insert(pair.long.path.clone(), t);
                        if self.enable_notifications && is_receiver(pair.long.pid, &pair.long.product) {
                            self.pending_notifications.insert(pair.long.path.clone());
                        }
                    }
                    Err(e) => warnings.push(format!("HIDオープン失敗 ({}): {e}", pair.long.product)),
                }
            }
        }

        let mut sleeping_fallback: Option<MouseSnapshot> = None;

        let mut read_only = None;
        for pair in &pairs {
            if budget.time_left().is_err() {
                break;
            }
            let Some(tr) = self.transports.get(&pair.long.path) else {
                continue;
            };
            let recv = is_receiver(pair.long.pid, &pair.long.product);
            if tr.needs_reopen() {
                continue;
            }
            let paired_info = if recv {
                tr.with_read_budget(budget, || read_receiver_paired_slots(tr))
            } else {
                HashMap::new()
            };
            let known_pairing = paired_info.values().any(|(pid, _)| G_PRO_WIRELESS_PIDS.contains(pid));
            if recv && known_pairing {
                refresh_receiver_notifications(tr, &pair.long.path, budget, &mut self.pending_notifications,
                    &mut self.notification_errors);
            }
            let mut indices = if recv { receiver_probe_order(&paired_info) } else { vec![DIRECT_INDEX] };
            indices.sort_by_key(|index| {
                let selected = self.last_connected.as_ref().is_some_and(|s|
                    s.transport_path == pair.long.path && s.device_index == *index && s.is_supported_model());
                let supported = paired_info.get(index).is_some_and(|(pid, _)| G_PRO_WIRELESS_PIDS.contains(pid));
                (!selected, !supported)
            });
            let notification_warning = self.notification_errors.get(&pair.long.path).cloned();

            for idx in indices {
                if budget.time_left().is_err() {
                    break;
                }
                match tr.with_read_budget(budget, || tr.ping(idx, PROBE_TIMEOUT)) {
                    Ok(ping) if ping[0] >= 2 => {
                        let protocol = (ping[0], ping[1]);
                        let identity = tr.with_read_budget(budget, || read_root_identity(tr, idx, PROBE_TIMEOUT));
                        let supported = identity.as_ref().is_ok_and(|(_, _, models)| {
                            supported_model(idx, pair.long.pid, models)
                                && paired_info.get(&idx).is_none_or(|(pid, _)|
                                    *pid == 0 || G_PRO_WIRELESS_PIDS.contains(pid))
                        });
                        if !supported && read_only.is_none() {
                            read_only = Some((pair, idx, protocol, paired_info.get(&idx).cloned()));
                        }
                        if !supported {
                            continue;
                        }

                        if recv && !known_pairing {
                            refresh_receiver_notifications(tr, &pair.long.path, budget, &mut self.pending_notifications,
                                &mut self.notification_errors);
                        }
                        let previous = self.last_connected.as_ref().filter(|s|
                            s.transport_path == pair.long.path && s.device_index == idx);
                        let cached = previous.filter(|s| identity.as_ref().is_ok_and(|(index, unit, models)| {
                            identity_matches(s, protocol, *index, unit, models)
                        }));
                        let mut snap = tr.with_read_budget(budget, || {
                            let mut snap = cached.cloned().unwrap_or_else(||
                                read_connected_device(tr, &pair.long, idx, protocol, paired_info.get(&idx)));
                            if cached.is_some() {
                                snap.warnings.clear();
                            }
                            refresh_state(tr, &mut snap, read);
                            snap
                        });
                        if snap.generation == 0 {
                            self.generation += 1;
                            snap.generation = self.generation;
                        }
                        snap.receiver_notification_warning = self.notification_errors.get(&pair.long.path).cloned();
                        snap.warnings.extend(warnings);
                        self.last_connected = Some(snap.clone());
                        return snap;
                    }
                    Ok(_) => {}
                    Err(Error::Timeout | Error::Hidpp10(_)) => {
                        if let Some((wpid, rname)) = paired_info.get(&idx) {
                            if sleeping_fallback.as_ref().is_none_or(|sleeping| {
                                G_PRO_WIRELESS_PIDS.contains(wpid)
                                    && !sleeping.model_ids.iter().any(|pid| G_PRO_WIRELESS_PIDS.contains(pid))
                            }) {
                                let name = marketing_name(*wpid)
                                    .map(str::to_string)
                                    .or_else(|| (!rname.is_empty()).then(|| rname.clone()))
                                    .unwrap_or_else(|| "Logicoolワイヤレスマウス".into());
                                sleeping_fallback = Some(MouseSnapshot {
                                    status: ConnectionStatus::Sleeping,
                                    transport_path: pair.long.path.clone(),
                                    device_index: idx,
                                    receiver_vid: pair.long.vid,
                                    receiver_pid: pair.long.pid,
                                    receiver_product: pair.long.product.clone(),
                                    name,
                                    model_ids: (*wpid != 0).then(|| vec![*wpid]).unwrap_or_default(),
                                    receiver_notification_warning: notification_warning.clone(),
                                    ..Default::default()
                                });
                            }
                        }
                    }
                    Err(e) => warnings.push(format!("プローブエラー (slot {idx}): {e}")),
                }
            }
        }

        if budget.time_left().is_err() {
            warnings.push("機器の探索を中断しました".into());
        }
        let supported_sleeping = sleeping_fallback.as_ref().is_some_and(|s|
            s.model_ids.iter().any(|pid| G_PRO_WIRELESS_PIDS.contains(pid)));
        if let Some((pair, idx, protocol, hint)) = read_only.filter(|_| !supported_sleeping) {
            let tr = &self.transports[&pair.long.path];
            let mut snap = tr.with_read_budget(budget, || {
                let mut snap = read_connected_device(tr, &pair.long, idx, protocol, hint.as_ref());
                refresh_state(tr, &mut snap, read);
                snap
            });
            // Only selection through a successfully identified supported device can enable writes.
            snap.discovery_complete = false;
            snap.receiver_notification_warning = self.notification_errors.get(&pair.long.path).cloned();
            snap.warnings.extend(warnings);
            self.last_connected = Some(snap.clone());
            return snap;
        }
        self.last_connected = None;
        if let Some(mut snap) = sleeping_fallback {
            snap.warnings.extend(warnings);
            return snap;
        }

        MouseSnapshot {
            warnings,
            receiver_notification_warning: self.notification_errors.values().next().cloned(),
            ..Default::default()
        }
    }

    pub fn recheck_receiver_notifications(&mut self) {
        if !self.enable_notifications {
            return;
        }
        // Resume may use the previous target before discovery completes. Other receivers
        // are checked by the next scan after identifying a supported pairing.
        let Some(snap) = self.last_connected.as_ref().filter(|snap|
            snap.is_supported_model() && is_receiver(snap.receiver_pid, &snap.receiver_product)) else {
            return;
        };
        let path = snap.transport_path.clone();
        let budget = ReadBudget::new(Duration::from_secs(2), &self.stop);
        let pair = find_hidpp_collections(|| budget.time_left().is_ok()).into_iter()
            .find(|p| p.long.path == path);
        let Some((pair, tr)) = pair.zip(self.transports.get(&path)) else {
            self.invalidate_connection();
            return;
        };
        if !tr.matches_collections(&CollectionLayout::new(&pair.long, pair.short.as_ref())) || tr.needs_reopen() {
            if tr.wait_for_retired_reads(&budget).is_ok() {
                self.transports.remove(&path);
            }
            self.invalidate_connection();
            return;
        }
        let confirmed = tr.with_read_budget(&budget, || {
            read_receiver_slot_wpid(tr, snap.device_index).is_some_and(|pid| G_PRO_WIRELESS_PIDS.contains(&pid))
                || (tr.ping(snap.device_index, PROBE_TIMEOUT).is_ok()
                    && read_cached_identity(tr, snap, snap.protocol.unwrap_or_default()).is_ok())
        });
        self.pending_notifications.insert(path.clone());
        if confirmed {
            refresh_receiver_notifications(tr, &path, &budget, &mut self.pending_notifications, &mut self.notification_errors);
        }
        if let Some(snap) = self.last_connected.as_mut() {
            snap.receiver_notification_warning = self.notification_errors.get(&path).cloned();
        }
    }

    fn connected_target(&self) -> Result<(&Transport, MouseSnapshot)> {
        let snap = self
            .last_connected
            .as_ref()
            .filter(|s| s.status == ConnectionStatus::Connected)
            .cloned()
            .ok_or(Error::Disconnected)?;
        let tr = self
            .transports
            .get(&snap.transport_path)
            .filter(|t| !t.needs_reopen())
            .ok_or(Error::Disconnected)?;
        Ok((tr, snap))
    }

    pub fn read_editor(&mut self, expected: &DeviceTarget) -> Result<MouseSnapshot> {
        let budget = self.read_budget(ProfileRead::Full);
        self.refresh_selected_with_budget(ProfileRead::Full, Some(expected), &budget)
    }

    fn refresh_selected_with_budget(
        &mut self, read: ProfileRead, expected: Option<&DeviceTarget>, budget: &Arc<ReadBudget>,
    ) -> Result<MouseSnapshot> {
        let (tr, mut snap) = self.connected_target()?;
        let result = tr.with_read_budget(budget, || {
            if let Some(target) = expected {
                verify_device(tr, &snap, target, PROBE_TIMEOUT)?;
            } else {
                read_cached_identity(tr, &snap, snap.protocol.ok_or(Error::Disconnected)?)
                    .map_err(LiveDpiError::into_error)?;
            }
            snap.warnings.clear();
            refresh_state(tr, &mut snap, read);
            if self.stop.load(Ordering::Acquire) {
                return Err(Error::ReadInterrupted);
            }
            Ok(snap)
        });
        self.last_connected = result.as_ref().ok().cloned();
        result
    }

    /// Refreshes the selected profile and live DPI using cached feature indices.
    pub fn read_live_dpi(&mut self) -> std::result::Result<(MouseSnapshot, Option<DpiScope>), LiveDpiError> {
        let (tr, mut snap) = self.connected_target()?;
        let budget = ReadBudget::new(SCAN_TIMEOUT, &self.stop);
        let result = tr.with_read_budget(&budget, || {
            read_cached_identity(tr, &snap, snap.protocol.ok_or(Error::Disconnected)?)?;
            let idx = snap.device_index;
            let dpi = snap.dpi.as_mut().ok_or(Error::Unsupported(feature::ADJUSTABLE_DPI))?;
            dpi.current = read_current_dpi(tr, idx, &snap.features, dpi.feature_id)?;
            if let Some(f) = snap.features.get(&feature::ONBOARD_PROFILES) {
                snap.onboard = Some(onboard::refresh_snapshot(tr, idx, f.index, snap.onboard.take(), ProfileRead::Live)?);
            }
            let scope = snap.write_target().and_then(|_| DpiScope::from_snapshot(&snap));
            Ok((snap, scope))
        });
        self.last_connected = result.as_ref().ok().map(|(snap, _)| snap.clone());
        result
    }

    fn writable_target(&self, expected: Option<&WriteTarget>) -> Result<(&Transport, MouseSnapshot, WriteTarget)> {
        if self.stop.load(Ordering::Acquire) {
            return Err(Error::ReadInterrupted);
        }
        let (tr, snap) = self.connected_target()?;
        let target = snap.write_target().ok_or_else(|| Error::Other(
            "機器またはオンボード形式を確認できないため、設定は読み取り専用です".into()
        ))?;
        if expected.is_some_and(|expected| expected.device != target.device || expected.active != target.active) {
            return Err(target_changed());
        }
        verify_active(tr, &snap, &target, TIMEOUT)?;
        Ok((tr, snap, target))
    }

    pub fn set_user_dpi(&mut self, dpi: u16, persistent: bool, expected: Option<&WriteTarget>) -> Result<MouseSnapshot> {
        let snap = self.set_dpi(dpi, expected, None)?;
        if persistent {
            let completed = format!("DPI は {dpi} に変更・確認済みです");
            let scope = DpiScope::from_snapshot(&snap).ok_or_else(|| Error::Other(
                "保存先となる機器・プロファイルを識別できません".into()
            ).after(&completed))?;
            scope.save(dpi).map_err(|e| Error::Other(format!("復元 DPI の保存に失敗しました: {e}")).after(&completed))?;
        }
        Ok(snap)
    }

    /// Checks identity and profile from the device before any automatic write.
    pub fn set_scoped_dpi(&mut self, dpi: u16, scope: &DpiScope) -> Result<MouseSnapshot> {
        self.set_dpi(dpi, None, Some(scope))
    }

    fn set_dpi(&mut self, dpi: u16, expected: Option<&WriteTarget>, scope: Option<&DpiScope>) -> Result<MouseSnapshot> {
        let (tr, mut snap, target) = self.writable_target(expected)?;
        if scope.is_some_and(|scope| DpiScope::from_snapshot(&snap).as_ref() != Some(scope)) {
            return Err(target_changed());
        }
        writable_board(tr, &snap)?;
        let info = snap.dpi.as_ref().ok_or(Error::Unsupported(feature::ADJUSTABLE_DPI))?;
        validate_dpi(info, dpi)?;
        let actual = write_dpi_verified(tr, snap.device_index, &snap.features, info.feature_id, dpi, || {
            if self.stop.load(Ordering::Acquire) {
                return Err(Error::ReadInterrupted);
            }
            verify_active(tr, &snap, &target, TIMEOUT)?;
            if self.stop.load(Ordering::Acquire) {
                return Err(Error::ReadInterrupted);
            }
            Ok(())
        })?;
        verify_active(tr, &snap, &target, TIMEOUT)
            .map_err(|error| error.after(format!("DPI を {dpi} に変更しました")))?;
        snap.dpi.as_mut().expect("DPI feature was checked").current = actual.x;
        self.last_connected = Some(snap.clone());
        Ok(snap)
    }

    pub fn set_report_rate(&mut self, hz: u32, expected: Option<&WriteTarget>) -> Result<MouseSnapshot> {
        let (tr, mut snap, target) = self.writable_target(expected)?;
        let board = writable_board(tr, &snap)?;
        let rate = snap.report_rate.as_ref().ok_or(Error::Unsupported(feature::REPORT_RATE))?;
        if !rate.supported_hz.contains(&hz) {
            return Err(Error::Other(format!("{hz} Hz はこのマウスでサポートされていません")));
        }
        let dev_idx = snap.device_index;
        let feat_idx = onboard_feature_index(&snap)?;
        if target.active.0 == 1 {
            let profile = onboard::ActiveProfileSector::read(tr, dev_idx, feat_idx, &board, target.active)?;
            let patched = profile.patch_rate(hz)?;
            let dpi = snap.dpi.as_ref().ok_or(Error::Unsupported(feature::ADJUSTABLE_DPI))?;
            let (changed, previous) = profile.save(tr, dev_idx, feat_idx, Some(&target.device.unit_id), &patched, || {
                let sample = read_dpi_sample(tr, dev_idx, &snap.features, dpi.feature_id, TIMEOUT)?;
                verify_active(tr, &snap, &target, TIMEOUT)?;
                Ok(sample)
            }, || verify_onboard_target(tr, &snap, &target.device, TIMEOUT))?;
            let completed = format!("{hz} Hz をオンボードに保存済みです");
            if changed {
                let reload = verify_onboard_target(tr, &snap, &target.device, TIMEOUT)
                    .and_then(|()| onboard::reload_active_profile(tr, dev_idx, feat_idx, profile.sector));
                // Rate verification and DPI recovery are independent after a verified flash write.
                let live_rate = verify_live_rate(tr, dev_idx, &snap.features, rate.feature_id, hz);
                let restored = self.restore_profile_dpi(&snap, &target, previous);
                let mut errors = Vec::new();
                if let Err(error) = reload { errors.push(format!("再適用失敗: {error}")); }
                if let Err(error) = live_rate { errors.push(format!("動作中のレート検証失敗: {error}")); }
                if let Err(error) = restored { errors.push(format!("DPI 復元失敗: {error}")); }
                if !errors.is_empty() {
                    return Err(Error::Other(errors.join("。")).after(&completed));
                }
            } else {
                verify_live_rate(tr, dev_idx, &snap.features, rate.feature_id, hz)?;
            }
            snap.report_rate.as_mut().expect("rate feature was checked").current_hz = hz;
            return self.refresh_after_profile_change(snap, profile.sector, &patched, previous, &completed);
        }

        let feature = snap.features.get(&rate.feature_id).ok_or(Error::Unsupported(rate.feature_id))?;
        verify_active(tr, &snap, &target, TIMEOUT)?;
        verify_feature_index(tr, dev_idx, rate.feature_id, feature.index, TIMEOUT)?;
        if rate.feature_id == feature::EXTENDED_REPORT_RATE {
            let rate_index = EXTENDED_RATES.iter().position(|&value| value == hz)
                .ok_or_else(|| Error::Other(format!("未対応のポーリングレート: {hz} Hz")))? as u8;
            tr.request20(dev_idx, feature.index, 3, &[rate_index], TIMEOUT, 0)?;
        } else {
            let period_ms = report_rate_period_ms(hz)?;
            tr.request20(dev_idx, feature.index, 2, &[period_ms], TIMEOUT, 0)?;
        }
        verify_live_rate(tr, dev_idx, &snap.features, rate.feature_id, hz)?;
        snap.warnings.clear();
        snap.dpi = read_dpi(tr, dev_idx, &snap.features, snap.dpi.as_ref(), &mut snap.warnings);
        snap.report_rate.as_mut().expect("rate feature was checked").current_hz = hz;
        self.last_connected = Some(snap.clone());
        Ok(snap)
    }

    pub fn set_active_profile(&mut self, expected: &WriteTarget, slot: u8, sector: u16) -> Result<MouseSnapshot> {
        let (tr, mut snap, target) = self.writable_target(Some(expected))?;
        let dev_idx = snap.device_index;
        let feat_idx = onboard_feature_index(&snap)?;
        let info = writable_board(tr, &snap)?;

        let (directory, profile) = onboard::set_active_profile(tr, dev_idx, feat_idx, &info, slot, sector, target.active, || {
            verify_onboard_target(tr, &snap, &target.device, TIMEOUT)
        })?;
        let ob = snap.onboard.as_mut().expect("onboard feature was checked");
        ob.replace_verified_directory(&directory)?;
        if let Some(entry) = ob.profiles.iter_mut().find(|p| p.sector == sector) {
            *entry = profile;
        }
        ob.refresh_live(tr, dev_idx, feat_idx)?;
        if (ob.mode, ob.active_sector) != (1, sector) {
            return Err(target_changed());
        }
        refresh_values(tr, &mut snap);
        self.last_connected = Some(snap.clone());
        Ok(snap)
    }

    pub fn set_onboard_mode(&mut self, expected: &WriteTarget, host_mode: bool) -> Result<MouseSnapshot> {
        let (tr, mut snap, target) = self.writable_target(Some(expected))?;
        let dev_idx = snap.device_index;
        let feat_idx = onboard_feature_index(&snap)?;
        writable_board(tr, &snap)?;
        verify_active(tr, &snap, &target, TIMEOUT)?;
        onboard::set_mode(tr, dev_idx, feat_idx, host_mode)?;

        snap.onboard = Some(onboard::refresh_snapshot(tr, dev_idx, feat_idx, snap.onboard.take(), ProfileRead::Directory)?);
        refresh_values(tr, &mut snap);
        self.last_connected = Some(snap.clone());
        Ok(snap)
    }

    pub fn set_slot_enabled(&mut self, expected: &WriteTarget, slot: u8, sector: u16, enabled: bool) -> Result<MouseSnapshot> {
        let (tr, mut snap, target) = self.writable_target(Some(expected))?;
        let dev_idx = snap.device_index;
        let feat_idx = onboard_feature_index(&snap)?;
        writable_board(tr, &snap)?;
        let directory = onboard::set_slot_enabled(tr, dev_idx, feat_idx, &target.device.unit_id, slot, sector, enabled, || {
            verify_active(tr, &snap, &target, TIMEOUT)
        })?;

        let ob = snap.onboard.as_mut().expect("onboard feature was checked");
        ob.update_verified_directory(&directory).map_err(|e| e.after("スロットの有効状態は保存済みです"))?;
        self.last_connected = Some(snap.clone());
        Ok(snap)
    }

    pub fn save_profile_edit(
        &mut self,
        target: &DeviceTarget,
        revision: ProfileRevision,
        edit: ProfileEdit,
    ) -> Result<(MouseSnapshot, onboard::ProfileEditOutcome, Option<u16>)> {
        let (tr, mut snap) = self.connected_target()?;
        verify_onboard_target(tr, &snap, target, TIMEOUT)?;
        writable_board(tr, &snap)?;
        let dev_idx = snap.device_index;
        let feat_idx = onboard_feature_index(&snap)?;
        let dpi = snap.dpi.as_ref().ok_or(Error::Unsupported(feature::ADJUSTABLE_DPI))?;
        let original_active = onboard::read_active_profile(tr, dev_idx, feat_idx)?;
        let previous_dpi = read_dpi_sample(tr, dev_idx, &snap.features, dpi.feature_id, TIMEOUT)?;
        let mut outcome = onboard::apply_profile_edit(
            tr, dev_idx, feat_idx, Some(&target.unit_id), &edit, &dpi.supported, revision,
            || verify_onboard_target(tr, &snap, target, TIMEOUT),
        )?;
        let active_target = WriteTarget { device: target.clone(), active: (1, outcome.sector) };
        if edit.leds.is_some() && outcome.reload_attempted {
            if let Some(f) = snap.features.get(&feature::COLOR_LED_EFFECTS) {
                let switched = verify_active(tr, &snap, &active_target, TIMEOUT)
                    .and_then(|()| verify_feature_index(tr, dev_idx, feature::COLOR_LED_EFFECTS, f.index, TIMEOUT))
                    .and_then(|()| onboard::release_led_sw_control(tr, dev_idx, f.index));
                if let Err(error) = switched {
                    outcome.record_followup_error(format!("LED 制御切替失敗: {error}"));
                }
            }
        }
        let preserve = (outcome.reload_attempted && outcome.changed_default_dpi.is_none()
            && original_active == active_target.active).then_some(previous_dpi.x);
        if preserve.is_some() {
            let restored = verify_active(tr, &snap, &active_target, TIMEOUT).and_then(|()|
                write_dpi_sample(tr, dev_idx, &snap.features, dpi.feature_id, previous_dpi, TIMEOUT));
            if let Err(error) = restored {
                outcome.record_followup_error(format!("編集中の DPI を復元できませんでした: {error}"));
            }
        }
        refresh_values(tr, &mut snap);
        let mut ob = snap.onboard.take();
        let refreshed: Result<Option<OnboardSnapshot>> = (|| {
            if let (Some(directory), Some(state)) = (outcome.directory.as_ref(), ob.as_mut()) {
                state.update_verified_directory(directory)?;
                state.update_verified_profile(outcome.sector, &outcome.profile);
                let active = (state.mode, state.active_sector);
                state.refresh_live(tr, dev_idx, feat_idx)?;
                if active == (state.mode, state.active_sector) {
                    return Ok(ob);
                }
            }
            // A failed directory write or a concurrent profile switch invalidates cached entries.
            let mut state = onboard::refresh_snapshot(tr, dev_idx, feat_idx, ob, ProfileRead::Directory)?;
            state.update_verified_profile(outcome.sector, &outcome.profile);
            Ok(Some(state))
        })();
        match refreshed {
            Ok(ob) => snap.onboard = ob,
            Err(error) => outcome.record_followup_error(format!("保存後のプロファイル一覧を更新できませんでした: {error}")),
        }
        let preserve = preserve.filter(|_| snap.onboard.as_ref().is_some_and(|ob|
            (ob.mode, ob.active_sector) == active_target.active));
        self.last_connected = Some(snap.clone());
        Ok((snap, outcome, preserve))
    }

    pub fn set_simple_rgb(&mut self, expected: &WriteTarget, effect: LedEffect) -> Result<MouseSnapshot> {
        let (tr, snap, target) = self.writable_target(Some(expected))?;
        let dev_idx = snap.device_index;
        let feat_idx = onboard_feature_index(&snap)?;
        let info = writable_board(tr, &snap)?;
        let profile = onboard::ActiveProfileSector::read(tr, dev_idx, feat_idx, &info, target.active)?;
        let patched = profile.patch_rgb(effect)?;
        let dpi = snap.dpi.as_ref().ok_or(Error::Unsupported(feature::ADJUSTABLE_DPI))?;
        let (_, previous) = profile.save(tr, dev_idx, feat_idx, Some(&target.device.unit_id), &patched, || {
            let sample = read_dpi_sample(tr, dev_idx, &snap.features, dpi.feature_id, TIMEOUT)?;
            verify_active(tr, &snap, &target, TIMEOUT)?;
            Ok(sample)
        }, || verify_onboard_target(tr, &snap, &target.device, TIMEOUT))?;
        let reload = verify_onboard_target(tr, &snap, &target.device, TIMEOUT)
            .and_then(|()| onboard::reload_active_profile(tr, dev_idx, feat_idx, profile.sector));
        let led = snap.features.get(&feature::COLOR_LED_EFFECTS).map(|f| {
            verify_active(tr, &snap, &target, TIMEOUT)?;
            verify_feature_index(tr, dev_idx, feature::COLOR_LED_EFFECTS, f.index, TIMEOUT)?;
            onboard::release_led_sw_control(tr, dev_idx, f.index)
        }).transpose();
        let restored = self.restore_profile_dpi(&snap, &target, previous);
        let mut errors = Vec::new();
        if let Err(error) = reload { errors.push(format!("再適用失敗: {error}")); }
        if let Err(error) = led { errors.push(format!("LED 制御切替失敗: {error}")); }
        if let Err(error) = restored { errors.push(format!("DPI 復元失敗: {error}")); }
        let completed = "RGB 設定はオンボードに保存済みです";
        if !errors.is_empty() {
            return Err(Error::Other(errors.join("。")).after(completed));
        }
        self.refresh_after_profile_change(snap, profile.sector, &patched, previous, completed)
    }

    pub fn save_current_dpi_to_onboard(
        &mut self, expected: &WriteTarget, scope: &DpiScope, dpi: u16, preview: &onboard::DefaultDpiChange,
    ) -> Result<MouseSnapshot> {
        let (tr, snap, target) = self.writable_target(Some(expected))?;
        let dev_idx = snap.device_index;
        let feat_idx = onboard_feature_index(&snap)?;
        let info = snap.dpi.as_ref().ok_or(Error::Unsupported(feature::ADJUSTABLE_DPI))?;
        let dpi_feature_id = info.feature_id;
        onboard::validate_profile_dpis(&[Some(dpi), None, None, None, None], 0, &info.supported)?;
        let board = writable_board(tr, &snap)?;
        let profile = onboard::ActiveProfileSector::read(tr, dev_idx, feat_idx, &board, target.active)?;
        let unit = &target.device.unit_id;
        let changed_target = || Error::Other("確認画面を開いた後にマウス、プロファイル、または現在のDPIが変わりました。再度確認してください".into());
        if DpiScope::new(unit, 1, profile.sector).as_ref() != Some(scope)
            || profile.default_dpi_change(dpi)? != *preview
        {
            return Err(changed_target());
        }

        let patched = profile.patch_default_dpi(dpi)?;
        let (_, live) = profile.save(tr, dev_idx, feat_idx, Some(unit), &patched, || {
            let live = read_dpi_sample(tr, dev_idx, &snap.features, dpi_feature_id, TIMEOUT)?;
            if live.x != dpi {
                return Err(changed_target());
            }
            verify_active(tr, &snap, &target, TIMEOUT)?;
            Ok(live)
        }, || verify_onboard_target(tr, &snap, &target.device, TIMEOUT))?;
        let reload = verify_onboard_target(tr, &snap, &target.device, TIMEOUT)
            .and_then(|()| onboard::reload_active_profile(tr, dev_idx, feat_idx, profile.sector));
        let restore = self.restore_profile_dpi(&snap, &target, live);
        let completed = format!("オンボード初期値は {dpi} DPI に保存済みです");
        match (reload, restore) {
            (Ok(()), Ok(_)) => {}
            (Err(reload), Ok(_)) => return Err(reload.after(&completed)),
            (Ok(()), Err(restore)) => return Err(Error::Other(format!("DPI 復元失敗: {restore}")).after(&completed)),
            (Err(reload), Err(restore)) => return Err(Error::Other(format!("再適用失敗: {reload}。DPI 復元失敗: {restore}")).after(&completed)),
        }

        let mut snap = self.refresh_after_profile_change(snap, profile.sector, &patched, live, &completed)?;
        let saved_dpi = snap.onboard.as_ref().and_then(|ob| ob.profiles.iter().find(|p| {
            p.sector == ob.active_sector && p.read_status == onboard::ProfileReadStatus::Ready
        })).and_then(|p| p.default_dpi());
        let tr = self.transports.get(&snap.transport_path).ok_or(Error::Disconnected)?;
        let active = onboard::read_active_profile(tr, dev_idx, feat_idx).map_err(|e| e.after(&completed))?;
        let actual_unit = read_identity(tr, &snap, TIMEOUT).map_err(|e| e.after(&completed))?.0;
        let sample = read_dpi_sample(tr, dev_idx, &snap.features, dpi_feature_id, TIMEOUT)
            .map_err(|e| e.after(&completed))?;
        verify_dpi_sample(live, sample).map_err(|e| e.after(&completed))?;
        if !confirmed_default_save(dpi, saved_dpi, sample.x)
            || DpiScope::new(&actual_unit, active.0, active.1).as_ref() != Some(scope)
            || DpiScope::from_snapshot(&snap).as_ref() != Some(scope)
        {
            return Err(Error::Other("保存値、現在のDPI、プロファイルの一致を確認できませんでした".into()).after(&completed));
        }
        snap.dpi.as_mut().expect("DPI feature was checked").current = sample.x;
        self.last_connected = Some(snap.clone());
        Ok(snap)
    }

    fn refresh_after_profile_change(
        &mut self,
        mut snap: MouseSnapshot,
        sector: u16,
        bytes: &[u8],
        expected: DpiSample,
        completed: &str,
    ) -> Result<MouseSnapshot> {
        let tr = self.transports.get(&snap.transport_path).filter(|tr| tr.is_alive())
            .ok_or_else(|| Error::Disconnected.after(completed))?;
        if self.pending_notifications.remove(&snap.transport_path) {
            record_notification_result(
                &mut self.notification_errors, &snap.transport_path, ensure_receiver_notifications(tr),
            );
        }
        let dev_idx = snap.device_index;
        let feat_idx = onboard_feature_index(&snap)?;
        let ob = snap.onboard.as_mut().expect("onboard feature was checked");
        ob.refresh_live(tr, dev_idx, feat_idx).map_err(|e| e.after(completed))?;
        if ob.mode != 1 || ob.active_sector != sector {
            return Err(Error::Other("プロファイルが切り替わりました".into()).after(completed));
        }
        ob.update_verified_profile(sector, bytes);
        snap.generation = self.generation;
        let dpi = snap.dpi.as_mut().expect("DPI feature was checked");
        let actual = read_dpi_sample(tr, dev_idx, &snap.features, dpi.feature_id, TIMEOUT)
            .and_then(|actual| verify_dpi_sample(expected, actual).map(|()| actual))
            .map_err(|e| Error::Other(format!("復元後のDPI確認失敗: {e}")).after(completed))?;
        dpi.current = actual.x;
        snap.receiver_notification_warning = self.notification_errors.get(&snap.transport_path).cloned();
        self.last_connected = Some(snap.clone());
        Ok(snap)
    }

    fn restore_profile_dpi(&mut self, snap: &MouseSnapshot, target: &WriteTarget, expected: DpiSample) -> Result<DpiSample> {
        let dev_idx = snap.device_index;
        let feat_idx = onboard_feature_index(snap)?;
        let dpi = snap.dpi.as_ref().ok_or(Error::Unsupported(feature::ADJUSTABLE_DPI))?;
        let start = Instant::now();
        let deadline = Duration::from_secs(3);
        let mut reason = Error::Other("制限時間内にDPIの安定を確認できませんでした".into());
        let mut matched = false;
        let checks = [100, 350, 800, 1500, 2400];
        for (i, delay_ms) in checks.into_iter().enumerate() {
            std::thread::sleep(Duration::from_millis(delay_ms).saturating_sub(start.elapsed()));
            if start.elapsed() >= deadline {
                break;
            }
            let final_check = i + 1 == checks.len();
            let result = (|| {
                let reopen = self.transports.get(&snap.transport_path).is_none_or(Transport::needs_reopen);
                if reopen {
                    let pair = find_hidpp_collections(|| start.elapsed() < deadline).into_iter().find(|p| p.long.path == snap.transport_path)
                        .ok_or(Error::Disconnected)?;
                    if let Some(old) = self.transports.remove(&snap.transport_path) {
                        old.wait_for_retired_replies();
                    }
                    let t = Transport::open(&pair.long, pair.short.as_ref(), self.events.clone())?;
                    verify_device(&t, snap, &target.device, PROBE_TIMEOUT)?;
                    self.generation += 1;
                    self.invalidate_connection();
                    self.transports.insert(pair.long.path.clone(), t);
                    if self.enable_notifications && is_receiver(pair.long.pid, &pair.long.product) {
                        self.pending_notifications.insert(pair.long.path);
                    }
                }
                let tr = self.transports.get(&snap.transport_path).ok_or(Error::Disconnected)?;
                if onboard::read_active_profile_with_timeout(tr, dev_idx, feat_idx, PROBE_TIMEOUT)? != target.active {
                    return Ok(None);
                }
                let current = read_dpi_sample(tr, dev_idx, &snap.features, dpi.feature_id, PROBE_TIMEOUT)?;
                let verified = verify_dpi_sample(expected, current);
                if verified.is_err() && !final_check && start.elapsed() < deadline {
                    verify_active(tr, snap, target, PROBE_TIMEOUT)?;
                    write_dpi_sample(tr, dev_idx, &snap.features, dpi.feature_id, expected, PROBE_TIMEOUT)?;
                }
                Ok(Some((current, verified)))
            })();
            match result {
                Ok(None) => return Err(Error::Other("DPI 復元中にプロファイルが切り替わりました".into())),
                Ok(Some((sample, Ok(())))) => {
                    if matched && start.elapsed() >= Duration::from_millis(800) && start.elapsed() < deadline {
                        return Ok(sample);
                    }
                    matched = true;
                }
                Ok(Some((_, Err(error)))) | Err(error) => {
                    matched = false;
                    reason = error;
                }
            }
        }
        Err(reason)
    }

    pub fn clear_transports(&mut self) {
        self.transports.clear();
        self.last_connected = None;
    }
}

fn refresh_receiver_notifications(
    tr: &Transport,
    path: &str,
    budget: &Arc<ReadBudget>,
    pending: &mut HashSet<String>,
    errors: &mut HashMap<String, String>,
) {
    if pending.remove(path) || errors.contains_key(path) {
        record_notification_result(errors, path, tr.with_read_budget(budget, || ensure_receiver_notifications(tr)));
    }
}

fn record_notification_result(errors: &mut HashMap<String, String>, path: &str, result: Result<()>) {
    match result {
        Ok(()) => { errors.remove(path); }
        Err(error) => {
            let warning = format!("レシーバー通知設定エラー: {error}");
            if errors.get(path) != Some(&warning) {
                let logged = (|| -> std::io::Result<()> {
                    let dir = crate::dpi_restore::settings_directory()?;
                    std::fs::create_dir_all(&dir)?;
                    let mut log = std::fs::OpenOptions::new().create(true).append(true)
                        .open(dir.join("receiver.log"))?;
                    let seconds = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
                    writeln!(log, "{seconds} {path} {warning}")
                })();
                if let Err(e) = logged {
                    eprintln!("{warning} (ログ書き込み失敗: {e})");
                }
                errors.insert(path.into(), warning);
            }
        }
    }
}

fn notification_flags(bytes: &[u8]) -> Result<[u8; 3]> {
    bytes.get(..3).and_then(|r| r.try_into().ok())
        .ok_or_else(|| Error::Other("通知フラグの応答が短すぎます".into()))
}

fn ensure_receiver_notifications(tr: &Transport) -> Result<()> {
    const WANTED: u8 = 0x01 | 0x08; // wireless | software present
    let read = || notification_flags(&tr.register10(0x81, 0x00, [0, 0, 0], PROBE_TIMEOUT)?);
    let mut flags = read()?;
    if flags[1] & WANTED != WANTED {
        flags[1] |= WANTED;
        tr.register10(0x80, 0x00, flags, PROBE_TIMEOUT)?;
        if read()?[1] & WANTED != WANTED {
            return Err(Error::Other("通知フラグの読み戻しが一致しません".into()));
        }
    }
    Ok(())
}

fn confirmed_default_save(requested: u16, saved: Option<u16>, live: u16) -> bool {
    saved == Some(requested) && live == requested
}

fn onboard_feature_index(snap: &MouseSnapshot) -> Result<u8> {
    snap.features.get(&feature::ONBOARD_PROFILES).map(|f| f.index)
        .ok_or(Error::Unsupported(feature::ONBOARD_PROFILES))
}

fn verify_feature_index(
    tr: &Transport, dev: u8, feature: u16, index: u8, timeout: Duration,
) -> Result<()> {
    let actual = tr.request20(dev, 0, 0, &feature.to_be_bytes(), timeout, 1)?[0];
    if actual != index || actual == 0 {
        return Err(target_changed());
    }
    Ok(())
}

fn read_root_identity(tr: &Transport, dev: u8, timeout: Duration) -> Result<(u8, String, Vec<u16>)> {
    let index = tr.request20(dev, 0, 0, &feature::DEVICE_INFO.to_be_bytes(), timeout, 1)?[0];
    if index == 0 {
        return Err(Error::Unsupported(feature::DEVICE_INFO));
    }
    let data = tr.request20(dev, index, 0, &[], timeout, 13)?;
    if !valid_model_ids(&data) || data[0] > MAX_FIRMWARE_ENTITIES {
        return Err(Error::Other("機器識別情報が不正です".into()));
    }
    Ok((index, format_unit_id(&data), parse_model_ids(&data)))
}

fn read_identity(tr: &Transport, snap: &MouseSnapshot, timeout: Duration) -> Result<(String, Vec<u16>)> {
    let (index, unit, models) = read_root_identity(tr, snap.device_index, timeout)?;
    if snap.features.get(&feature::DEVICE_INFO).is_none_or(|f| f.index != index) {
        return Err(target_changed());
    }
    Ok((unit, models))
}

fn verify_device(tr: &Transport, snap: &MouseSnapshot, target: &DeviceTarget, timeout: Duration) -> Result<()> {
    if snap.device_target().as_ref() != Some(target) {
        return Err(target_changed());
    }
    let (unit, models) = read_identity(tr, snap, timeout)?;
    if unit != target.unit_id || snap.model_ids != models
        || !supported_model(snap.device_index, snap.receiver_pid, &models)
    {
        return Err(target_changed());
    }
    Ok(())
}

fn verify_onboard_target(tr: &Transport, snap: &MouseSnapshot, target: &DeviceTarget, timeout: Duration) -> Result<()> {
    verify_device(tr, snap, target, timeout)?;
    verify_feature_index(tr, snap.device_index, feature::ONBOARD_PROFILES, onboard_feature_index(snap)?, timeout)
}

fn verify_active(tr: &Transport, snap: &MouseSnapshot, target: &WriteTarget, timeout: Duration) -> Result<()> {
    verify_onboard_target(tr, snap, &target.device, timeout)?;
    let index = onboard_feature_index(snap)?;
    if onboard::read_active_profile_with_timeout(tr, snap.device_index, index, timeout)? != target.active
    {
        return Err(target_changed());
    }
    Ok(())
}

fn writable_board(tr: &Transport, snap: &MouseSnapshot) -> Result<OnboardInfo> {
    let index = onboard_feature_index(snap)?;
    verify_feature_index(tr, snap.device_index, feature::ONBOARD_PROFILES, index, TIMEOUT)?;
    let info = onboard::read_info(tr, snap.device_index, index)?;
    info.check_write_format()?;
    if snap.onboard.as_ref().is_none_or(|ob| ob.info != info) {
        return Err(target_changed());
    }
    Ok(info)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DpiSample {
    x: u16,
    y: Option<u16>,
    lod: u8,
}

fn parse_dpi_sample(data: &[u8], extended: bool) -> Result<DpiSample> {
    let x = data.get(1..3).map(|r| be16(r[0], r[1])).unwrap_or(0);
    if data.first() != Some(&0) || x == 0 || (extended && data.len() < 10) {
        return Err(Error::Other("センサーのDPI応答が不正です".into()));
    }
    let (y, lod) = if extended { (be16(data[5], data[6]), data[9]) } else { (0, 0) };
    if extended && y == 0 && be16(data[7], data[8]) != 0 {
        return Err(Error::Other("Y軸の現在DPIを取得できませんでした".into()));
    }
    Ok(DpiSample { x, y: (y != 0).then_some(y), lod })
}

fn read_dpi_sample(
    tr: &Transport, dev_idx: u8, features: &BTreeMap<u16, FeatureEntry>, feature_id: u16, timeout: Duration,
) -> Result<DpiSample> {
    let feature = features.get(&feature_id).ok_or(Error::Unsupported(feature_id))?;
    let extended = feature_id == feature::EXTENDED_DPI;
    let function = if extended { 5 } else { 2 };
    let data = if extended {
        tr.request20_long(dev_idx, feature.index, function, &[0], timeout)?
    } else {
        tr.request20(dev_idx, feature.index, function, &[0], timeout, 3)?
    };
    parse_dpi_sample(&data, extended)
}

fn read_current_dpi(
    tr: &Transport, dev_idx: u8, features: &BTreeMap<u16, FeatureEntry>, feature_id: u16,
) -> Result<u16> {
    Ok(read_dpi_sample(tr, dev_idx, features, feature_id, TIMEOUT)?.x)
}

fn verify_dpi_sample(expected: DpiSample, actual: DpiSample) -> Result<()> {
    if expected.x == actual.x && expected.y == actual.y {
        return Ok(());
    }
    Err(Error::Other(format!(
        "DPI読み戻し不一致 (期待 X/Y: {}/{:?}, 実際 X/Y: {}/{:?})",
        expected.x, expected.y, actual.x, actual.y
    )))
}

fn write_dpi_sample(
    tr: &Transport, dev_idx: u8, features: &BTreeMap<u16, FeatureEntry>, feature_id: u16,
    expected: DpiSample, timeout: Duration,
) -> Result<DpiSample> {
    let feature = features.get(&feature_id).ok_or(Error::Unsupported(feature_id))?;
    verify_feature_index(tr, dev_idx, feature_id, feature.index, timeout)?;
    let [hi, lo] = expected.x.to_be_bytes();
    if feature_id == feature::EXTENDED_DPI {
        let [yh, yl] = expected.y.unwrap_or(0).to_be_bytes();
        tr.request20(dev_idx, feature.index, 6, &[0, hi, lo, yh, yl, expected.lod], timeout, 0)?;
    } else {
        tr.request20(dev_idx, feature.index, 3, &[0, hi, lo], timeout, 0)?;
    }
    let actual = read_dpi_sample(tr, dev_idx, features, feature_id, timeout)?;
    verify_dpi_sample(expected, actual)?;
    Ok(actual)
}

fn write_dpi_verified(
    tr: &Transport, dev_idx: u8, features: &BTreeMap<u16, FeatureEntry>, feature_id: u16, dpi: u16,
    check_target: impl FnOnce() -> Result<()>,
) -> Result<DpiSample> {
    let mut expected = if feature_id == feature::EXTENDED_DPI {
        let mut sample = read_dpi_sample(tr, dev_idx, features, feature_id, TIMEOUT)?;
        sample.y = sample.y.map(|_| dpi);
        sample
    } else {
        DpiSample { x: dpi, y: None, lod: 0 }
    };
    expected.x = dpi;
    check_target()?;
    write_dpi_sample(tr, dev_idx, features, feature_id, expected, TIMEOUT)
}

fn verify_live_rate(
    tr: &Transport, dev_idx: u8, features: &BTreeMap<u16, FeatureEntry>, feature_id: u16, hz: u32,
) -> Result<()> {
    let f = features.get(&feature_id).ok_or(Error::Unsupported(feature_id))?;
    let actual = if feature_id == feature::EXTENDED_REPORT_RATE {
        let rb = tr.request20(dev_idx, f.index, 2, &[], TIMEOUT, 1)?;
        EXTENDED_RATES.get(usize::from(rb[0])).copied().unwrap_or(0)
    } else {
        let rb = tr.request20(dev_idx, f.index, 1, &[], TIMEOUT, 1)?;
        1000u32.checked_div(u32::from(rb[0])).unwrap_or(0)
    };
    if actual != hz {
        return Err(Error::Other(format!("ポーリングレート読み戻し不一致 (期待: {hz} Hz, 実際: {actual} Hz)")));
    }
    Ok(())
}

pub fn validate_dpi(info: &DpiInfo, dpi: u16) -> Result<()> {
    if dpi < info.min || dpi > info.max {
        return Err(Error::Other(format!(
            "DPI {dpi} は対応範囲 ({}〜{}) 外です",
            info.min, info.max
        )));
    }
    if !info.supported.is_empty() && !info.supported.contains(&dpi) {
        return Err(Error::Other(format!(
            "DPI {dpi} はセンサーの対応ステップに一致しません"
        )));
    }
    Ok(())
}

pub fn report_rate_period_ms(hz: u32) -> Result<u8> {
    if hz == 0 || 1000 % hz != 0 {
        return Err(Error::Other(format!("不正なポーリングレート: {hz} Hz")));
    }
    let ms = 1000 / hz;
    u8::try_from(ms).map_err(|_| Error::Other(format!("範囲外のポーリングレート: {hz} Hz")))
}

fn receiver_probe_order(paired: &HashMap<u8, (u16, String)>) -> Vec<u8> {
    let mut slots: Vec<_> = (1..=6).collect();
    slots.sort_by_key(|idx| !paired.contains_key(idx));
    slots
}

fn read_receiver_slot_wpid(tr: &Transport, index: u8) -> Option<u16> {
    let slot = index.checked_sub(1).filter(|&slot| slot < 6)?;
    let data = tr.register10(0x83, 0xB5, [0x20 + slot, 0, 0], PROBE_TIMEOUT).ok()?;
    let wpid = be16(data[3], data[4]);
    (wpid != 0 && wpid != 0xffff).then_some(wpid)
}

/// Reads pairing hints without assuming that slot numbers are contiguous.
fn read_receiver_paired_slots(tr: &Transport) -> HashMap<u8, (u16, String)> {
    let mut out = HashMap::new();
    let count = tr.register10(0x81, 0x02, [0, 0, 0], PROBE_TIMEOUT)
        .ok().and_then(|r| r.get(1).copied()).map(|count| count.min(6));
    if count == Some(0) {
        return out;
    }
    for slot in 0..6 {
        let Some(wpid) = read_receiver_slot_wpid(tr, slot + 1) else {
            continue;
        };
        let name = match tr.register10(0x83, 0xB5, [0x40 + slot, 0, 0], PROBE_TIMEOUT) {
            Ok(r) if r.len() >= 2 => {
                let nlen = usize::from(r[1]).min(r.len() - 2);
                String::from_utf8_lossy(&r[2..2 + nlen]).trim().to_string()
            }
            _ => String::new(),
        };
        out.insert(slot + 1, (wpid, name));
        if count.is_some_and(|n| out.len() == usize::from(n)) {
            break;
        }
    }
    out
}

fn format_unit_id(data: &[u8]) -> String {
    format!("{:02x}{:02x}{:02x}{:02x}", data[1], data[2], data[3], data[4])
}

fn read_connected_device(
    tr: &Transport,
    iface: &HidInterfaceInfo,
    idx: u8,
    protocol: (u8, u8),
    paired_hint: Option<&(u16, String)>,
) -> MouseSnapshot {
    let mut snap = MouseSnapshot {
        status: ConnectionStatus::Connected,
        transport_path: iface.path.clone(),
        device_index: idx,
        receiver_vid: iface.vid,
        receiver_pid: iface.pid,
        receiver_product: iface.product.clone(),
        name: iface.product.clone(),
        protocol: Some(protocol),
        ..Default::default()
    };

    match read_features(tr, idx, &mut snap.features) {
        Ok(()) => snap.discovery_complete = true,
        Err(error) => snap.warnings.push(format!("FeatureSet の取得を中断しました: {error}")),
    }

    if let Some(f) = snap.features.get(&feature::DEVICE_NAME) {
        match read_device_name(tr, idx, f.index) {
            Ok(name) if !name.is_empty() => {
                snap.name = name.clone();
                snap.firmware_name = Some(name);
            }
            Ok(_) => {}
            Err(error) => snap.warnings.push(format!("機器名の取得を中断しました: {error}")),
        }
    }

    if let Some(f) = snap.features.get(&feature::DEVICE_INFO) {
        match tr.request20(idx, f.index, 0, &[], TIMEOUT, 13) {
            Ok(info) => {
                snap.unit_id = Some(format_unit_id(&info));
                snap.model_ids = parse_model_ids(&info);
                if !valid_model_ids(&info) || paired_hint.is_some_and(|(pid, _)| {
                    *pid != 0 && !snap.model_ids.is_empty() && !snap.model_ids.contains(pid)
                }) {
                    snap.discovery_complete = false;
                    snap.warnings.push("機器のモデル情報が一致しません".into());
                }
                match read_firmware(tr, idx, f.index, info[0]) {
                    Ok(firmware) => snap.firmware_version = firmware,
                    Err(error) => {
                        snap.discovery_complete = false;
                        snap.warnings.push(format!("ファームウェア情報の取得を中断しました: {error}"));
                    }
                }
            }
            Err(error) => snap.warnings.push(format!("機器情報の取得を中断しました: {error}")),
        }
    }

    let mut pid_candidates = snap.model_ids.clone();
    if let Some((wpid, _)) = paired_hint {
        if *wpid != 0 {
            pid_candidates.push(*wpid);
        }
    }
    if idx == DIRECT_INDEX {
        pid_candidates.push(iface.pid);
    }
    if let Some(mkt) = pid_candidates.into_iter().find_map(marketing_name) {
        snap.name = mkt.to_string();
    }

    snap
}

fn check_count(count: u8, max: u8, label: &str) -> Result<()> {
    if count > max {
        return Err(Error::Other(format!("{label} の件数が範囲外です ({count})")));
    }
    Ok(())
}

fn read_features(tr: &Transport, idx: u8, features: &mut BTreeMap<u16, FeatureEntry>) -> Result<()> {
    let fset_idx = tr.request20(idx, 0, 0, &feature::FEATURE_SET.to_be_bytes(), TIMEOUT, 1)?[0];
    if fset_idx == 0 {
        return Err(Error::Unsupported(feature::FEATURE_SET));
    }
    let count = tr.request20(idx, fset_idx, 0, &[], TIMEOUT, 1)?[0];
    check_count(count, MAX_FEATURES, "FeatureSet")?;
    features.insert(feature::ROOT, FeatureEntry { id: feature::ROOT, index: 0, flags: 0, version: 0 });
    for index in 1..=count {
        let data = tr.request20(idx, fset_idx, 1, &[index], TIMEOUT, 4)?;
        let id = be16(data[0], data[1]);
        if features.insert(id, FeatureEntry { id, index, flags: data[2], version: data[3] }).is_some() {
            return Err(Error::Other("FeatureSet の機能 ID が重複しています".into()));
        }
    }
    if features.get(&feature::FEATURE_SET).is_none_or(|f| f.index != fset_idx) {
        return Err(Error::Other("FeatureSet の索引が一致しません".into()));
    }
    Ok(())
}

fn read_device_name(tr: &Transport, idx: u8, index: u8) -> Result<String> {
    let len = usize::from(tr.request20(idx, index, 0, &[], TIMEOUT, 1)?[0]);
    check_count(len as u8, MAX_DEVICE_NAME_BYTES as u8, "機器名")?;
    let mut bytes = Vec::with_capacity(len);
    while bytes.len() < len {
        let remaining = len - bytes.len();
        let chunk = tr.request20(idx, index, 1, &[bytes.len() as u8], TIMEOUT, 1)?;
        bytes.extend_from_slice(&chunk[..remaining.min(chunk.len())]);
    }
    Ok(String::from_utf8_lossy(&bytes).trim_end_matches('\0').trim().to_string())
}

fn read_firmware(tr: &Transport, idx: u8, index: u8, count: u8) -> Result<Option<String>> {
    check_count(count, MAX_FIRMWARE_ENTITIES, "ファームウェア情報")?;
    for entity in 0..count {
        let data = tr.request20(idx, index, 1, &[entity], TIMEOUT, 1)?;
        if data[0] == 0 {
            if data.len() < 10 {
                return Err(Error::Other("ファームウェア情報の応答長が不足しています".into()));
            }
            let name = String::from_utf8_lossy(&data[1..4]);
            return Ok(Some(format!(
                "{} {:02x}.{:02x}.{:02x}{:02x} (build {:02x}{:02x})",
                name.trim_end_matches('\0'), data[4], data[5], data[6], data[7], data[8], data[9]
            )));
        }
    }
    Ok(None)
}

fn valid_model_ids(data: &[u8]) -> bool {
    // DeviceInfo has room for three populated two-byte transport identifiers.
    data.len() >= 13 && data[6] & !0x0f == 0 && data[6].count_ones() <= 3
        && parse_model_ids(data).len() == data[6].count_ones() as usize
}

fn identity_matches(snap: &MouseSnapshot, protocol: (u8, u8), index: u8, unit: &str, models: &[u16]) -> bool {
    snap.discovery_complete && snap.protocol == Some(protocol)
        && snap.unit_id.as_deref() == Some(unit) && snap.model_ids == models
        && snap.features.get(&feature::DEVICE_INFO).is_some_and(|f| f.index == index)
}

fn read_cached_identity(tr: &Transport, snap: &MouseSnapshot, protocol: (u8, u8)) -> std::result::Result<(), LiveDpiError> {
    verify_cached_identity(snap, protocol, read_root_identity(tr, snap.device_index, PROBE_TIMEOUT))
}

fn verify_cached_identity(
    snap: &MouseSnapshot, protocol: (u8, u8), identity: Result<(u8, String, Vec<u16>)>,
) -> std::result::Result<(), LiveDpiError> {
    let (index, unit, models) = identity.map_err(LiveDpiError::Unavailable)?;
    if !identity_matches(snap, protocol, index, &unit, &models) {
        return Err(LiveDpiError::Failed(target_changed()));
    }
    Ok(())
}

fn refresh_state(tr: &Transport, snap: &mut MouseSnapshot, read: ProfileRead) {
    refresh_values(tr, snap);
    let idx = snap.device_index;
    if let Some(f) = snap.features.get(&feature::ONBOARD_PROFILES) {
        match onboard::refresh_snapshot(tr, idx, f.index, snap.onboard.take(), read) {
            Ok(ob) => snap.onboard = Some(ob),
            Err(error) => snap.warnings.push(format!("オンボード情報取得エラー: {error}")),
        }
    }
}

fn refresh_values(tr: &Transport, snap: &mut MouseSnapshot) {
    let idx = snap.device_index;
    snap.dpi = read_dpi(tr, idx, &snap.features, snap.dpi.as_ref(), &mut snap.warnings);
    snap.report_rate = read_report_rate(tr, idx, &snap.features, snap.report_rate.as_ref(), &mut snap.warnings);
}

fn read_dpi(
    tr: &Transport,
    idx: u8,
    features: &BTreeMap<u16, FeatureEntry>,
    cached: Option<&DpiInfo>,
    warnings: &mut Vec<String>,
) -> Option<DpiInfo> {
    if let Some(f) = features.get(&feature::EXTENDED_DPI) {
        let current = tr.request20_long(idx, f.index, 5, &[0], TIMEOUT)
            .and_then(|data| parse_dpi_sample(&data, true).map(|sample| (sample, data)));
        match current {
            Ok((sample, data)) => {
                let supported = if let Some(cached) = cached.filter(|d|
                    d.feature_id == feature::EXTENDED_DPI && !d.supported.is_empty())
                {
                    cached.supported.clone()
                } else {
                    read_extended_dpi_list(tr, idx, f.index, 0)
                        .and_then(|mut x| {
                            if sample.y.is_some() {
                                let y = read_extended_dpi_list(tr, idx, f.index, 1)?;
                                x.retain(|dpi| y.contains(dpi));
                            }
                            Ok(x)
                        })
                        .unwrap_or_else(|error| {
                            warnings.push(format!("拡張DPI一覧取得エラー: {error}"));
                            Vec::new()
                        })
                };
                let current = sample.x;
                let default = Some(be16(data[3], data[4])).filter(|&d| d > 0);
                let min = supported.iter().copied().min().unwrap_or(current);
                let max = supported.iter().copied().max().unwrap_or(current);
                return Some(DpiInfo { feature_id: feature::EXTENDED_DPI, current, default, min, max, supported });
            }
            Err(e) => warnings.push(format!("拡張DPI取得エラー: {e}")),
        }
    }

    if let Some(f) = features.get(&feature::ADJUSTABLE_DPI) {
        let supported = if let Some(cached) = cached.filter(|d|
            d.feature_id == feature::ADJUSTABLE_DPI && !d.supported.is_empty())
        {
            cached.supported.clone()
        } else {
            match tr.request20_long(idx, f.index, 1, &[0], TIMEOUT).and_then(|list| {
                if list[0] != 0 {
                    return Err(Error::Other("DPI一覧のセンサー番号が一致しません".into()));
                }
                parse_dpi_list(&list[1..])
            }) {
                Ok(list) => list,
                Err(e) => {
                    warnings.push(format!("DPI対応範囲取得エラー: {e}"));
                    Vec::new()
                }
            }
        };
        match tr.request20(idx, f.index, 2, &[0], TIMEOUT, 3)
            .and_then(|data| parse_dpi_sample(&data, false).map(|sample| (sample, data)))
        {
            Ok((sample, p)) => {
                let current = sample.x;
                let default = p.get(3..5).map(|bytes| be16(bytes[0], bytes[1])).filter(|&dpi| dpi != 0);
                let min = supported.iter().copied().min().unwrap_or(current);
                let max = supported.iter().copied().max().unwrap_or(current);
                return Some(DpiInfo {
                    feature_id: feature::ADJUSTABLE_DPI,
                    current,
                    default,
                    min,
                    max,
                    supported,
                });
            }
            Err(e) => warnings.push(format!("現在DPI取得エラー: {e}")),
        }
    }

    None
}

fn read_extended_dpi_list(tr: &Transport, idx: u8, feature_idx: u8, axis: u8) -> Result<Vec<u16>> {
    let mut raw = Vec::new();
    for page in 0..16 {
        let params = [0, axis, page];
        let reply = tr.request20_long(idx, feature_idx, 2, &params, TIMEOUT)?;
        if reply[..3] != params {
            return Err(Error::Other("拡張DPI一覧の応答が要求したページと一致しません".into()));
        }
        raw.extend_from_slice(&reply[3..]);
        if raw.chunks_exact(2).any(|word| word == [0, 0]) {
            return parse_dpi_list(&raw);
        }
    }
    Err(Error::Other("拡張DPI一覧の終端を取得できませんでした".into()))
}

fn read_report_rate(
    tr: &Transport,
    idx: u8,
    features: &BTreeMap<u16, FeatureEntry>,
    cached: Option<&ReportRateInfo>,
    warnings: &mut Vec<String>,
) -> Option<ReportRateInfo> {
    if let Some(f) = features.get(&feature::EXTENDED_REPORT_RATE) {
        let supported_hz = if let Some(cached) = cached.filter(|rate|
            rate.feature_id == feature::EXTENDED_REPORT_RATE && !rate.supported_hz.is_empty())
        {
            cached.supported_hz.clone()
        } else {
            match tr.request20(idx, f.index, 1, &[], TIMEOUT, 2) {
                Ok(r) => {
                    let mask = be16(r[0], r[1]);
                    (0..EXTENDED_RATES.len())
                        .filter(|&i| (mask >> i) & 1 == 1)
                        .map(|i| EXTENDED_RATES[i])
                        .collect()
                }
                Err(e) => {
                    warnings.push(format!("拡張ポーリングレート一覧エラー: {e}"));
                    Vec::new()
                }
            }
        };
        match tr.request20(idx, f.index, 2, &[], TIMEOUT, 1) {
            Ok(r) => {
                let cur_idx = usize::from(r[0]);
                let current_hz = EXTENDED_RATES.get(cur_idx).copied().unwrap_or(0);
                return Some(ReportRateInfo {
                    feature_id: feature::EXTENDED_REPORT_RATE,
                    current_hz,
                    supported_hz,
                });
            }
            Err(e) => warnings.push(format!("拡張ポーリングレート取得エラー: {e}")),
        }
    }

    if let Some(f) = features.get(&feature::REPORT_RATE) {
        let supported_hz = if let Some(cached) = cached.filter(|rate|
            rate.feature_id == feature::REPORT_RATE && !rate.supported_hz.is_empty())
        {
            cached.supported_hz.clone()
        } else {
            match tr.request20(idx, f.index, 0, &[], TIMEOUT, 1) {
                Ok(r) => {
                    let mask = r[0];
                    (0..8u32)
                        .filter(|i| (mask >> i) & 1 == 1)
                        .map(|i| 1000 / (i + 1))
                        .collect()
                }
                Err(e) => {
                    warnings.push(format!("ポーリングレート一覧エラー: {e}"));
                    Vec::new()
                }
            }
        };
        match tr.request20(idx, f.index, 1, &[], TIMEOUT, 1) {
            Ok(r) => {
                let ms = u32::from(r[0]);
                let current_hz = if ms > 0 { 1000 / ms } else { 0 };
                return Some(ReportRateInfo {
                    feature_id: feature::REPORT_RATE,
                    current_hz,
                    supported_hz,
                });
            }
            Err(e) => warnings.push(format!("ポーリングレート取得エラー: {e}")),
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cached_identity_read_failure_is_unavailable() {
        let snap = MouseSnapshot::default();
        assert!(matches!(
            verify_cached_identity(&snap, (2, 0), Err(Error::Timeout)),
            Err(LiveDpiError::Unavailable(Error::Timeout)),
        ));
    }

    #[test]
    fn cached_identity_readback_detects_changes() {
        let protocol = (2, 0);
        let snap = MouseSnapshot {
            discovery_complete: true,
            protocol: Some(protocol),
            unit_id: Some("abcd1234".into()),
            model_ids: vec![0x4079, 0xc088],
            features: BTreeMap::from([(feature::DEVICE_INFO, FeatureEntry {
                id: feature::DEVICE_INFO, index: 3, flags: 0, version: 0,
            })]),
            ..Default::default()
        };
        let identity = Ok((3, "abcd1234".into(), vec![0x4079, 0xc088]));
        assert!(verify_cached_identity(&snap, protocol, identity).is_ok());
        for (index, unit, models) in [
            (3, "abcd1235", vec![0x4079, 0xc088]),
            (3, "abcd1234", vec![0x4093]),
            (4, "abcd1234", vec![0x4079, 0xc088]),
        ] {
            let result = verify_cached_identity(&snap, protocol, Ok((index, unit.into(), models)));
            assert!(matches!(result, Err(LiveDpiError::Failed(error)) if error.to_string() == target_changed().to_string()));
        }
    }

    #[test]
    fn receiver_probes_keep_sparse_pairings_and_search_unknown_slots() {
        let hints = HashMap::from([(5, (0x4079, String::new())), (2, (0x4079, String::new()))]);
        assert_eq!(receiver_probe_order(&hints), [2, 5, 1, 3, 4, 6]);
        assert_eq!(receiver_probe_order(&HashMap::new()), [1, 2, 3, 4, 5, 6]);
        assert!(notification_flags(&[0, 0x09]).is_err());
        assert_eq!(notification_flags(&[0, 0x09, 0]).unwrap(), [0, 0x09, 0]);
    }

    #[test]
    fn dpi_readback_validates_each_axis_and_rejects_missing_live_values() {
        let reply = [0, 3, 32, 3, 32, 6, 64, 6, 64, 2];
        let sample = parse_dpi_sample(&reply, true).unwrap();
        assert_eq!(sample, DpiSample { x: 800, y: Some(1600), lod: 2 });
        assert!(verify_dpi_sample(sample, DpiSample { y: Some(800), ..sample }).is_err());
        assert!(verify_dpi_sample(sample, DpiSample { x: 400, ..sample }).is_err());
        assert!(verify_dpi_sample(sample, sample).is_ok());
        assert!(parse_dpi_sample(&reply[..7], true).is_err());
        assert!(parse_dpi_sample(&[0, 0, 0, 3, 32], false).is_err());
        assert_eq!(parse_dpi_sample(&[0, 3, 32], false).unwrap().y, None);
    }

    #[test]
    fn restore_preference_requires_the_requested_saved_and_live_dpi_to_match() {
        assert!(confirmed_default_save(800, Some(800), 800));
        assert!(!confirmed_default_save(800, Some(400), 800));
        assert!(!confirmed_default_save(800, Some(800), 400));
        assert!(!confirmed_default_save(800, None, 800));
    }

    #[test]
    fn parses_dpi_discrete_and_step_ranges() {
        // 100, step 50 up to 250, then 400
        let raw = [0x00, 0x64, 0xE0, 0x32, 0x00, 0xFA, 0x01, 0x90, 0x00, 0x00];
        assert_eq!(parse_dpi_list(&raw).unwrap(), vec![100, 150, 200, 250, 400]);
        assert!(parse_dpi_list(&[0x01, 0x90, 0xE0, 0x32]).is_err());
        assert!(parse_dpi_list(&[0x01, 0x90, 0xE0, 0x00, 0x06, 0x40]).is_err());
    }

    #[test]
    fn parses_g_pro_wireless_model_ids() {
        let r = [
            0x04, 0xA0, 0x68, 0x91, 0x6D, 0x00, 0x0C, 0x40, 0x79, 0xC0, 0x88, 0x00, 0x00,
        ];
        assert_eq!(parse_model_ids(&r), vec![0x4079, 0xC088]);
    }

    #[test]
    fn checks_supported_product_ids_and_connection_generation() {
        assert!(supported_model(2, 0xc539, &[0x4079, 0xc088]));
        assert!(!supported_model(2, 0xc539, &[]));
        assert!(!supported_model(2, 0xc539, &[0x4079, 0x4093]));
        assert!(supported_model(DIRECT_INDEX, 0xc088, &[0x4079, 0xc088]));
        assert!(!supported_model(DIRECT_INDEX, 0xc094, &[0x4079]));
        assert!(check_count(MAX_FEATURES, MAX_FEATURES, "FeatureSet").is_ok());
        assert!(check_count(MAX_FEATURES + 1, MAX_FEATURES, "FeatureSet").is_err());

        let mut snap = MouseSnapshot {
            status: ConnectionStatus::Connected,
            transport_path: "receiver".into(),
            device_index: 2,
            generation: 1,
            unit_id: Some("12345678".into()),
            model_ids: vec![0x4079],
            discovery_complete: true,
            ..Default::default()
        };
        let first = snap.device_target().unwrap();
        snap.generation += 1;
        assert_ne!(snap.device_target().as_ref(), Some(&first));
        snap.unit_id = Some("00000000".into());
        assert!(snap.device_target().is_none());
    }

    #[test]
    fn pairs_short_and_long_interface_keys() {
        let short = r"\\?\hid#vid_046d&pid_c539&mi_02&col01#9&844effa&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}";
        let long = r"\\?\hid#vid_046d&pid_c539&mi_02&col02#9&844effa&0&0001#{4d1e55b2-f16f-11cf-88cb-001111000030}";
        assert_eq!(interface_key(short), interface_key(long));
    }

    #[test]
    fn validates_dpi_and_report_rate_bounds() {
        let dpi_info = DpiInfo {
            feature_id: feature::ADJUSTABLE_DPI,
            current: 800,
            default: Some(800),
            min: 100,
            max: 25600,
            supported: vec![100, 400, 800, 1600, 3200],
        };
        assert!(validate_dpi(&dpi_info, 1600).is_ok());
        assert!(validate_dpi(&dpi_info, 50).is_err());
        assert!(validate_dpi(&dpi_info, 825).is_err());

        assert_eq!(report_rate_period_ms(1000).unwrap(), 1);
        assert_eq!(report_rate_period_ms(500).unwrap(), 2);
        assert_eq!(report_rate_period_ms(250).unwrap(), 4);
        assert_eq!(report_rate_period_ms(125).unwrap(), 8);
        assert!(report_rate_period_ms(0).is_err());
        assert!(report_rate_period_ms(333).is_err());
    }
}
