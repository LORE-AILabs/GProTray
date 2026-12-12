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
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::dpi_restore::DpiScope;
use crate::hidpp::{
    CollectionLayout, Error, EventSink, Result, Transport, DIRECT_INDEX, HIDPP_LONG_USAGE, HIDPP_SHORT_USAGE,
    HIDPP_USAGE_PAGE,
};
use crate::onboard::{self, LedEffect, OnboardSnapshot, ProfileEdit};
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

pub fn find_hidpp_collections() -> Vec<HidCollectionPair> {
    let all = enumerate_logitech_hid();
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
        }
    }

    pub fn new_with_notifications(events: EventSink) -> Self {
        Self {
            transports: HashMap::new(),
            events,
            last_connected: None,
            enable_notifications: true,
            notification_errors: HashMap::new(),
            pending_notifications: HashSet::new(),
        }
    }

    /// Scans Logitech HID++ interfaces and reads the mouse state.
    pub fn scan_and_read(&mut self) -> MouseSnapshot {
        let snapshot = self.scan_once();
        if snapshot.status != ConnectionStatus::Connected && self.transports.values().any(Transport::needs_reopen) {
            return self.scan_once();
        }
        snapshot
    }

    fn scan_once(&mut self) -> MouseSnapshot {
        let pairs = find_hidpp_collections();
        let layouts: HashMap<_, _> = pairs.iter().map(|p| {
            (p.long.path.as_str(), CollectionLayout::new(&p.long, p.short.as_ref()))
        }).collect();
        self.transports.retain(|path, tr| {
            if !layouts.get(path.as_str()).is_some_and(|layout| tr.matches_collections(layout))
                || tr.needs_reopen()
            {
                tr.wait_for_retired_replies();
                return false;
            }
            true
        });

        let mut warnings = Vec::new();
        let mut notification_errors = std::mem::take(&mut self.notification_errors);
        notification_errors.retain(|path, _| pairs.iter().any(|p| p.long.path == *path));
        self.pending_notifications.retain(|path| layouts.contains_key(path.as_str()));
        for pair in &pairs {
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
            if let Some(t) = self.transports.get(&pair.long.path) {
                if self.pending_notifications.remove(&pair.long.path) || notification_errors.contains_key(&pair.long.path) {
                    record_notification_result(&mut notification_errors, &pair.long.path, ensure_receiver_notifications(t));
                }
            }
        }
        self.notification_errors = notification_errors;

        let mut sleeping_fallback: Option<MouseSnapshot> = None;

        for pair in &pairs {
            let Some(tr) = self.transports.get(&pair.long.path) else {
                continue;
            };
            let recv = is_receiver(pair.long.pid, &pair.long.product);
            let paired_info = if recv {
                read_receiver_paired_slots(tr)
            } else {
                HashMap::new()
            };
            let indices = if recv { receiver_probe_order(&paired_info) } else { vec![DIRECT_INDEX] };
            let notification_warning = self.notification_errors.get(&pair.long.path).cloned();

            for idx in indices {
                match tr.ping(idx, PROBE_TIMEOUT) {
                    Ok(ping) if ping.len() >= 2 && ping[0] >= 2 => {
                        let mut snap = read_connected_device(
                            tr,
                            &pair.long,
                            idx,
                            (ping[0], ping[1]),
                            paired_info.get(&idx),
                        );
                        snap.warnings.extend(warnings);
                        snap.receiver_notification_warning = notification_warning;
                        self.last_connected = Some(snap.clone());
                        return snap;
                    }
                    Ok(_) => {}
                    Err(Error::Timeout | Error::Hidpp10(_)) => {
                        if let Some((wpid, rname)) = paired_info.get(&idx) {
                            if sleeping_fallback.is_none() {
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
        for pair in find_hidpp_collections() {
            if !is_receiver(pair.long.pid, &pair.long.product) {
                continue;
            }
            if let Some(tr) = self.transports.get(&pair.long.path) {
                if !tr.matches_collections(&CollectionLayout::new(&pair.long, pair.short.as_ref())) {
                    tr.wait_for_retired_replies();
                    self.transports.remove(&pair.long.path);
                    continue;
                }
                record_notification_result(
                    &mut self.notification_errors, &pair.long.path, ensure_receiver_notifications(tr),
                );
            }
        }
        if let Some(snap) = self.last_connected.as_mut() {
            snap.receiver_notification_warning = self.notification_errors.get(&snap.transport_path).cloned();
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
            .filter(|t| t.is_alive())
            .ok_or(Error::Disconnected)?;
        Ok((tr, snap))
    }

    /// Refreshes the selected profile and live DPI using cached feature indices.
    pub fn read_live_dpi(&mut self) -> Result<(MouseSnapshot, Option<DpiScope>)> {
        let (tr, mut snap) = self.connected_target()?;
        let idx = snap.device_index;
        let dpi = snap.dpi.as_mut().ok_or(Error::Unsupported(feature::ADJUSTABLE_DPI))?;
        dpi.current = read_current_dpi(tr, idx, &snap.features, dpi.feature_id)?;
        let scope = if let Some(f) = snap.features.get(&feature::ONBOARD_PROFILES) {
            let (mode, sector) = onboard::read_active_profile(tr, idx, f.index)?;
            if let Some(ob) = snap.onboard.as_mut() {
                ob.mode = mode;
                ob.active_sector = sector;
            }
            snap.unit_id.as_deref().and_then(|id| DpiScope::new(id, mode, sector))
        } else {
            None
        };
        self.last_connected = Some(snap.clone());
        Ok((snap, scope))
    }

    pub fn set_user_dpi(&mut self, dpi: u16, persistent: bool) -> Result<MouseSnapshot> {
        if !persistent {
            return self.set_scoped_dpi(dpi, None);
        }
        let (_, scope) = self.read_live_dpi()?;
        let Some(scope) = scope else {
            self.set_scoped_dpi(dpi, None)?;
            return Err(Error::Other("DPI は変更されましたが、保存先となる機器・プロファイルを識別できません".into()));
        };
        let snap = self.set_scoped_dpi(dpi, Some(&scope))?;
        scope.save(dpi).map_err(|e| Error::Other(format!("DPI は変更されましたが保存に失敗しました: {e}")))?;
        Ok(snap)
    }

    /// Checks identity and profile from the device before any automatic write.
    pub fn set_scoped_dpi(&mut self, dpi: u16, expected: Option<&DpiScope>) -> Result<MouseSnapshot> {
        let (tr, mut snap) = self.connected_target()?;
        let idx = snap.device_index;
        if let Some(expected) = expected {
            let info = snap.features.get(&feature::DEVICE_INFO)
                .ok_or(Error::Unsupported(feature::DEVICE_INFO))?;
            let profile = snap.features.get(&feature::ONBOARD_PROFILES)
                .ok_or(Error::Unsupported(feature::ONBOARD_PROFILES))?;
            let unit = tr.request20(idx, info.index, 0, &[], TIMEOUT)?;
            let (mode, sector) = onboard::read_active_profile(tr, idx, profile.index)?;
            if DpiScope::new(&format_unit_id(&unit), mode, sector).as_ref() != Some(expected) {
                return Err(Error::Other("DPI変更前にマウスまたはプロファイルが切り替わりました".into()));
            }
        }
        let info = snap.dpi.as_mut().ok_or(Error::Unsupported(feature::ADJUSTABLE_DPI))?;
        validate_dpi(info, dpi)?;
        info.current = write_dpi_verified(tr, idx, &snap.features, info.feature_id, dpi)?.x;
        self.last_connected = Some(snap.clone());
        Ok(snap)
    }

    pub fn set_report_rate(&mut self, hz: u32) -> Result<MouseSnapshot> {
        let (tr, mut snap) = self.connected_target()?;
        let info = snap
            .report_rate
            .as_ref()
            .ok_or(Error::Unsupported(feature::REPORT_RATE))?;
        if !info.supported_hz.contains(&hz) {
            return Err(Error::Other(format!(
                "{hz} Hz はこのマウスでサポートされていません"
            )));
        }

        let dev_idx = snap.device_index;
        let onboard_feature = snap.features.get(&feature::ONBOARD_PROFILES);
        let active = onboard_feature.map(|f| onboard::read_active_profile(tr, dev_idx, f.index)).transpose()?;

        if let Some((f, (1, _))) = onboard_feature.zip(active) {
            let profile = onboard::ActiveProfileSector::read(tr, dev_idx, f.index)?;
            let patched = profile.patch_rate(hz)?;
            let dpi = snap.dpi.as_ref().ok_or(Error::Unsupported(feature::ADJUSTABLE_DPI))?;
            let (changed, previous) = profile.save(tr, dev_idx, f.index, snap.unit_id.as_deref(), &patched, || {
                read_dpi_sample(tr, dev_idx, &snap.features, dpi.feature_id, TIMEOUT)
            })?;
            if changed {
                let reload = onboard::reload_active_profile(tr, dev_idx, f.index, profile.sector);
                // Rate verification and DPI recovery are independent after a verified flash write.
                let rate = verify_live_rate(tr, dev_idx, &snap.features, info.feature_id, hz);
                let restored = self.restore_profile_dpi(&snap, profile.sector, previous);
                let mut errors = Vec::new();
                if let Err(error) = reload { errors.push(format!("再適用失敗: {error}")); }
                if let Err(error) = rate { errors.push(format!("動作中のレート検証失敗: {error}")); }
                if let Err(error) = restored { errors.push(format!("DPI 復元失敗: {error}")); }
                if !errors.is_empty() {
                    return Err(Error::Other(errors.join("。")).after(format!("{hz} Hz をオンボードに保存済みです")));
                }
            } else {
                verify_live_rate(tr, dev_idx, &snap.features, info.feature_id, hz)?;
            }
            snap.report_rate.as_mut().expect("rate feature was checked").current_hz = hz;
            return self.refresh_after_profile_change(
                snap, profile.sector, previous, &format!("{hz} Hz をオンボードに保存済みです"),
            );
        }
        let feature = snap.features.get(&info.feature_id).ok_or(Error::Unsupported(info.feature_id))?;
        if info.feature_id == feature::EXTENDED_REPORT_RATE {
            let rate_index = EXTENDED_RATES.iter().position(|&value| value == hz)
                .ok_or_else(|| Error::Other(format!("未対応のポーリングレート: {hz} Hz")))? as u8;
            tr.request20(dev_idx, feature.index, 3, &[rate_index], TIMEOUT)?;
        } else {
            let period_ms = report_rate_period_ms(hz)?;
            tr.request20(dev_idx, feature.index, 2, &[period_ms], TIMEOUT)?;
        }
        verify_live_rate(tr, dev_idx, &snap.features, info.feature_id, hz)?;

        snap.warnings.clear();
        snap.dpi = read_dpi(tr, dev_idx, &snap.features, &mut snap.warnings);
        snap.report_rate.as_mut().expect("rate feature was checked").current_hz = hz;
        self.last_connected = Some(snap.clone());
        Ok(snap)
    }

    pub fn set_active_profile(&mut self, sector: u16) -> Result<MouseSnapshot> {
        let (tr, mut snap) = self.connected_target()?;
        let dev_idx = snap.device_index;
        let feat_idx = snap
            .features
            .get(&feature::ONBOARD_PROFILES)
            .map(|f| f.index)
            .ok_or(Error::Unsupported(feature::ONBOARD_PROFILES))?;

        onboard::set_active_profile(tr, dev_idx, feat_idx, sector)?;

        snap.warnings.clear();
        snap.dpi = read_dpi(tr, dev_idx, &snap.features, &mut snap.warnings);
        snap.report_rate = read_report_rate(tr, dev_idx, &snap.features, &mut snap.warnings);
        snap.onboard = Some(onboard::read_snapshot(tr, dev_idx, feat_idx)?);
        self.last_connected = Some(snap.clone());
        Ok(snap)
    }

    pub fn set_onboard_mode(&mut self, host_mode: bool) -> Result<MouseSnapshot> {
        let (tr, mut snap) = self.connected_target()?;
        let dev_idx = snap.device_index;
        let feat_idx = snap
            .features
            .get(&feature::ONBOARD_PROFILES)
            .map(|f| f.index)
            .ok_or(Error::Unsupported(feature::ONBOARD_PROFILES))?;

        onboard::set_mode(tr, dev_idx, feat_idx, host_mode)?;

        snap.warnings.clear();
        snap.dpi = read_dpi(tr, dev_idx, &snap.features, &mut snap.warnings);
        snap.report_rate = read_report_rate(tr, dev_idx, &snap.features, &mut snap.warnings);
        snap.onboard = Some(onboard::read_snapshot(tr, dev_idx, feat_idx)?);
        self.last_connected = Some(snap.clone());
        Ok(snap)
    }

    pub fn set_slot_enabled(&mut self, slot: u8, enabled: bool) -> Result<MouseSnapshot> {
        let (tr, mut snap) = self.connected_target()?;
        let dev_idx = snap.device_index;
        let feat_idx = snap
            .features
            .get(&feature::ONBOARD_PROFILES)
            .map(|f| f.index)
            .ok_or(Error::Unsupported(feature::ONBOARD_PROFILES))?;

        onboard::set_slot_enabled(tr, dev_idx, feat_idx, snap.unit_id.as_deref(), slot, enabled)?;

        snap.onboard = Some(onboard::read_snapshot(tr, dev_idx, feat_idx)
            .map_err(|e| e.after("スロットの有効状態は保存済みです"))?);
        self.last_connected = Some(snap.clone());
        Ok(snap)
    }

    pub fn save_profile_edit(
        &mut self,
        edit: ProfileEdit,
    ) -> Result<(MouseSnapshot, onboard::ProfileEditOutcome, Option<u16>)> {
        let (tr, mut snap) = self.connected_target()?;
        let dev_idx = snap.device_index;
        let feat_idx = snap
            .features
            .get(&feature::ONBOARD_PROFILES)
            .map(|f| f.index)
            .ok_or(Error::Unsupported(feature::ONBOARD_PROFILES))?;
        let dpi = snap.dpi.as_ref().ok_or(Error::Unsupported(feature::ADJUSTABLE_DPI))?;
        let previous_dpi = read_dpi_sample(tr, dev_idx, &snap.features, dpi.feature_id, TIMEOUT)?;
        let mut outcome = onboard::apply_profile_edit(
            tr, dev_idx, feat_idx, snap.unit_id.as_deref(), &edit, &dpi.supported,
        )?;
        if edit.leds.is_some() && outcome.reload_attempted {
            if let Some(f) = snap.features.get(&feature::COLOR_LED_EFFECTS) {
                if let Err(error) = onboard::release_led_sw_control(tr, dev_idx, f.index) {
                    outcome.record_followup_error(format!("LED 制御切替失敗: {error}"));
                }
            }
        }
        let preserve = (outcome.reload_attempted && outcome.changed_default_dpi.is_none()).then_some(previous_dpi.x);
        snap.warnings.clear();
        if preserve.is_some() {
            if let Err(error) = write_dpi_sample(tr, dev_idx, &snap.features, dpi.feature_id, previous_dpi, TIMEOUT) {
                snap.warnings.push(format!("編集中の DPI を復元できませんでした: {error}"));
            }
        }
        snap.dpi = read_dpi(tr, dev_idx, &snap.features, &mut snap.warnings);
        snap.report_rate = read_report_rate(tr, dev_idx, &snap.features, &mut snap.warnings);
        match onboard::read_snapshot(tr, dev_idx, feat_idx) {
            Ok(ob) => snap.onboard = Some(ob),
            Err(error) => {
                snap.onboard = None;
                outcome.record_followup_error(format!("保存後のプロファイル一覧を更新できませんでした: {error}"));
            }
        }
        self.last_connected = Some(snap.clone());
        Ok((snap, outcome, preserve))
    }

    pub fn set_simple_rgb(&mut self, effect: LedEffect) -> Result<MouseSnapshot> {
        let (tr, snap) = self.connected_target()?;
        let dev_idx = snap.device_index;
        let feat_idx = onboard_feature_index(&snap)?;
        let profile = onboard::ActiveProfileSector::read(tr, dev_idx, feat_idx)?;
        let patched = profile.patch_rgb(effect)?;
        let dpi = snap.dpi.as_ref().ok_or(Error::Unsupported(feature::ADJUSTABLE_DPI))?;
        let (_, previous) = profile.save(tr, dev_idx, feat_idx, snap.unit_id.as_deref(), &patched, || {
            read_dpi_sample(tr, dev_idx, &snap.features, dpi.feature_id, TIMEOUT)
        })?;
        let reload = onboard::reload_active_profile(tr, dev_idx, feat_idx, profile.sector);
        let led = snap.features.get(&feature::COLOR_LED_EFFECTS)
            .map(|f| onboard::release_led_sw_control(tr, dev_idx, f.index)).transpose();
        let restored = self.restore_profile_dpi(&snap, profile.sector, previous);
        let mut errors = Vec::new();
        if let Err(error) = reload { errors.push(format!("再適用失敗: {error}")); }
        if let Err(error) = led { errors.push(format!("LED 制御切替失敗: {error}")); }
        if let Err(error) = restored { errors.push(format!("DPI 復元失敗: {error}")); }
        let completed = "RGB 設定はオンボードに保存済みです";
        if !errors.is_empty() {
            return Err(Error::Other(errors.join("。")).after(completed));
        }
        self.refresh_after_profile_change(snap, profile.sector, previous, completed)
    }

    pub fn save_current_dpi_to_onboard(
        &mut self, scope: &DpiScope, dpi: u16, preview: &onboard::DefaultDpiChange,
    ) -> Result<MouseSnapshot> {
        let (tr, snap) = self.connected_target()?;
        let dev_idx = snap.device_index;
        let feat_idx = onboard_feature_index(&snap)?;
        let info = snap.dpi.as_ref().ok_or(Error::Unsupported(feature::ADJUSTABLE_DPI))?;
        let dpi_feature_id = info.feature_id;
        onboard::validate_profile_dpis(&[Some(dpi), None, None, None, None], 0, &info.supported)?;
        let profile = onboard::ActiveProfileSector::read(tr, dev_idx, feat_idx)?;
        let unit = read_unit_id(tr, &snap, TIMEOUT)?;
        let changed_target = || Error::Other("確認画面を開いた後にマウス、プロファイル、または現在のDPIが変わりました。再度確認してください".into());
        if DpiScope::new(&unit, 1, profile.sector).as_ref() != Some(scope)
            || profile.default_dpi_change(dpi)? != *preview
        {
            return Err(changed_target());
        }

        let patched = profile.patch_default_dpi(dpi)?;
        let (_, live) = profile.save(tr, dev_idx, feat_idx, Some(&unit), &patched, || {
            if read_unit_id(tr, &snap, TIMEOUT)? != unit {
                return Err(changed_target());
            }
            let live = read_dpi_sample(tr, dev_idx, &snap.features, dpi_feature_id, TIMEOUT)?;
            if live.x != dpi {
                return Err(changed_target());
            }
            Ok(live)
        })?;
        let reload = onboard::reload_active_profile(tr, dev_idx, feat_idx, profile.sector);
        let restore = self.restore_profile_dpi(&snap, profile.sector, live);
        let completed = format!("オンボード初期値は {dpi} DPI に保存済みです");
        match (reload, restore) {
            (Ok(()), Ok(_)) => {}
            (Err(reload), Ok(_)) => return Err(reload.after(&completed)),
            (Ok(()), Err(restore)) => return Err(Error::Other(format!("DPI 復元失敗: {restore}")).after(&completed)),
            (Err(reload), Err(restore)) => return Err(Error::Other(format!("再適用失敗: {reload}。DPI 復元失敗: {restore}")).after(&completed)),
        }

        let mut snap = self.refresh_after_profile_change(snap, profile.sector, live, &completed)?;
        let saved_dpi = snap.onboard.as_ref().and_then(|ob| ob.profiles.iter().find(|p| {
            p.sector == ob.active_sector && p.read_status == onboard::ProfileReadStatus::Ready
        })).and_then(|p| p.default_dpi());
        let tr = self.transports.get(&snap.transport_path).ok_or(Error::Disconnected)?;
        let active = onboard::read_active_profile(tr, dev_idx, feat_idx).map_err(|e| e.after(&completed))?;
        let actual_unit = read_unit_id(tr, &snap, TIMEOUT).map_err(|e| e.after(&completed))?;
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
        let ob = onboard::read_snapshot(tr, dev_idx, feat_idx).map_err(|e| e.after(completed))?;
        if ob.mode != 1 || ob.active_sector != sector {
            return Err(Error::Other("プロファイルが切り替わりました".into()).after(completed));
        }
        snap.onboard = Some(ob);
        let dpi = snap.dpi.as_mut().expect("DPI feature was checked");
        let actual = read_dpi_sample(tr, dev_idx, &snap.features, dpi.feature_id, TIMEOUT)
            .and_then(|actual| verify_dpi_sample(expected, actual).map(|()| actual))
            .map_err(|e| Error::Other(format!("復元後のDPI確認失敗: {e}")).after(completed))?;
        dpi.current = actual.x;
        snap.receiver_notification_warning = self.notification_errors.get(&snap.transport_path).cloned();
        self.last_connected = Some(snap.clone());
        Ok(snap)
    }

    fn restore_profile_dpi(&mut self, snap: &MouseSnapshot, sector: u16, expected: DpiSample) -> Result<DpiSample> {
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
                    let pair = find_hidpp_collections().into_iter().find(|p| p.long.path == snap.transport_path)
                        .ok_or(Error::Disconnected)?;
                    if let Some(old) = self.transports.remove(&snap.transport_path) {
                        old.wait_for_retired_replies();
                    }
                    let t = Transport::open(&pair.long, pair.short.as_ref(), self.events.clone())?;
                    if Some(read_unit_id(&t, snap, PROBE_TIMEOUT)?).as_ref() != snap.unit_id.as_ref() {
                        return Err(Error::Disconnected);
                    }
                    self.transports.insert(pair.long.path.clone(), t);
                    if self.enable_notifications && is_receiver(pair.long.pid, &pair.long.product) {
                        self.pending_notifications.insert(pair.long.path);
                    }
                }
                let tr = self.transports.get(&snap.transport_path).ok_or(Error::Disconnected)?;
                if onboard::read_active_profile_with_timeout(tr, dev_idx, feat_idx, PROBE_TIMEOUT)? != (1, sector) {
                    return Ok(None);
                }
                let current = read_dpi_sample(tr, dev_idx, &snap.features, dpi.feature_id, PROBE_TIMEOUT)?;
                let verified = verify_dpi_sample(expected, current);
                if verified.is_err() && !final_check && start.elapsed() < deadline {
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

fn record_notification_result(errors: &mut HashMap<String, String>, path: &str, result: Result<()>) {
    match result {
        Ok(()) => { errors.remove(path); }
        Err(error) => {
            let warning = format!("レシーバー通知設定エラー: {error}");
            if errors.get(path) != Some(&warning) {
                let logged = (|| -> std::io::Result<()> {
                    let base = std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from)
                        .unwrap_or_else(|| std::path::PathBuf::from("."));
                    let dir = base.join("GProTray");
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

fn read_unit_id(tr: &Transport, snap: &MouseSnapshot, timeout: Duration) -> Result<String> {
    let f = snap.features.get(&feature::DEVICE_INFO).ok_or(Error::Unsupported(feature::DEVICE_INFO))?;
    tr.request20(snap.device_index, f.index, 0, &[], timeout).map(|r| format_unit_id(&r))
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
        tr.request20(dev_idx, feature.index, function, &[0], timeout)?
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
    let [hi, lo] = expected.x.to_be_bytes();
    if feature_id == feature::EXTENDED_DPI {
        let [yh, yl] = expected.y.unwrap_or(0).to_be_bytes();
        tr.request20(dev_idx, feature.index, 6, &[0, hi, lo, yh, yl, expected.lod], timeout)?;
    } else {
        tr.request20(dev_idx, feature.index, 3, &[0, hi, lo], timeout)?;
    }
    let actual = read_dpi_sample(tr, dev_idx, features, feature_id, timeout)?;
    verify_dpi_sample(expected, actual)?;
    Ok(actual)
}

fn write_dpi_verified(
    tr: &Transport, dev_idx: u8, features: &BTreeMap<u16, FeatureEntry>, feature_id: u16, dpi: u16,
) -> Result<DpiSample> {
    let mut expected = if feature_id == feature::EXTENDED_DPI {
        let mut sample = read_dpi_sample(tr, dev_idx, features, feature_id, TIMEOUT)?;
        sample.y = sample.y.map(|_| dpi);
        sample
    } else {
        DpiSample { x: dpi, y: None, lod: 0 }
    };
    expected.x = dpi;
    write_dpi_sample(tr, dev_idx, features, feature_id, expected, TIMEOUT)
}

fn verify_live_rate(
    tr: &Transport, dev_idx: u8, features: &BTreeMap<u16, FeatureEntry>, feature_id: u16, hz: u32,
) -> Result<()> {
    let f = features.get(&feature_id).ok_or(Error::Unsupported(feature_id))?;
    let actual = if feature_id == feature::EXTENDED_REPORT_RATE {
        let rb = tr.request20(dev_idx, f.index, 2, &[], TIMEOUT)?;
        EXTENDED_RATES.get(usize::from(rb[0])).copied().unwrap_or(0)
    } else {
        let rb = tr.request20(dev_idx, f.index, 1, &[], TIMEOUT)?;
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

/// Reads pairing hints without assuming that slot numbers are contiguous.
fn read_receiver_paired_slots(tr: &Transport) -> HashMap<u8, (u16, String)> {
    let mut out = HashMap::new();
    let count = tr.register10(0x81, 0x02, [0, 0, 0], PROBE_TIMEOUT)
        .ok().and_then(|r| r.get(1).copied()).map(|count| count.min(6));
    if count == Some(0) {
        return out;
    }
    for slot in 0..6 {
        let wpid = match tr.register10(0x83, 0xB5, [0x20 + slot, 0, 0], PROBE_TIMEOUT) {
            Ok(r) if r.len() >= 5 => be16(r[3], r[4]),
            _ => continue,
        };
        if wpid == 0 || wpid == 0xFFFF {
            continue;
        }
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

    // 0x0001 FeatureSet
    if let Ok(r) = tr.request20(idx, 0x00, 0, &feature::FEATURE_SET.to_be_bytes(), TIMEOUT) {
        let fset_idx = r[0];
        if fset_idx != 0 {
            snap.features.insert(
                feature::ROOT,
                FeatureEntry {
                    id: feature::ROOT,
                    index: 0,
                    flags: 0,
                    version: 0,
                },
            );
            if let Ok(cnt) = tr.request20(idx, fset_idx, 0, &[], TIMEOUT) {
                for i in 1..=cnt[0] {
                    match tr.request20(idx, fset_idx, 1, &[i], TIMEOUT) {
                        Ok(fr) => {
                            let fid = be16(fr[0], fr[1]);
                            snap.features.insert(
                                fid,
                                FeatureEntry {
                                    id: fid,
                                    index: i,
                                    flags: fr[2],
                                    version: fr[3],
                                },
                            );
                        }
                        Err(error @ (Error::Timeout | Error::Disconnected | Error::Io(_))) => {
                            snap.warnings.push(format!("FeatureSet の取得を中断しました: {error}"));
                            break;
                        }
                        Err(_) => {}
                    }
                }
            }
        }
    }

    // 0x0005 DeviceName
    if let Some(f) = snap.features.get(&feature::DEVICE_NAME) {
        if let Ok(r0) = tr.request20(idx, f.index, 0, &[], TIMEOUT) {
            let len = usize::from(r0[0]);
            let mut bytes = Vec::with_capacity(len);
            while bytes.len() < len {
                match tr.request20(idx, f.index, 1, &[bytes.len() as u8], TIMEOUT) {
                    Ok(chunk) => {
                        let take = (len - bytes.len()).min(chunk.len());
                        if take == 0 {
                            break;
                        }
                        bytes.extend_from_slice(&chunk[..take]);
                    }
                    Err(_) => break,
                }
            }
            let fw_name = String::from_utf8_lossy(&bytes)
                .trim_end_matches('\0')
                .trim()
                .to_string();
            if !fw_name.is_empty() {
                snap.firmware_name = Some(fw_name.clone());
                snap.name = fw_name;
            }
        }
    }

    // 0x0003 DeviceInfo
    if let Some(f) = snap.features.get(&feature::DEVICE_INFO) {
        if let Ok(r0) = tr.request20(idx, f.index, 0, &[], TIMEOUT) {
            let entity_count = r0[0];
            snap.unit_id = Some(format_unit_id(&r0));
            snap.model_ids = parse_model_ids(&r0);
            for ei in 0..entity_count {
                if let Ok(rf) = tr.request20(idx, f.index, 1, &[ei], TIMEOUT) {
                    // Type 0 = main application firmware (e.g. MPM)
                    if rf[0] == 0 {
                        let prefix = String::from_utf8_lossy(&rf[1..4])
                            .trim_end_matches('\0')
                            .to_string();
                        snap.firmware_version = Some(format!(
                            "{} {:02x}.{:02x}.{:02x}{:02x} (build {:02x}{:02x})",
                            prefix, rf[4], rf[5], rf[6], rf[7], rf[8], rf[9]
                        ));
                        break;
                    }
                }
            }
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

    // DPI: 0x2202 or 0x2201
    snap.dpi = read_dpi(tr, idx, &snap.features, &mut snap.warnings);

    // Report rate: 0x8061 or 0x8060
    snap.report_rate = read_report_rate(tr, idx, &snap.features, &mut snap.warnings);

    // Onboard profiles: 0x8100 (read-only)
    if let Some(f) = snap.features.get(&feature::ONBOARD_PROFILES) {
        match onboard::read_snapshot(tr, idx, f.index) {
            Ok(ob) => snap.onboard = Some(ob),
            Err(e) => snap.warnings.push(format!("オンボード情報取得エラー: {e}")),
        }
    }

    snap
}

fn read_dpi(
    tr: &Transport,
    idx: u8,
    features: &BTreeMap<u16, FeatureEntry>,
    warnings: &mut Vec<String>,
) -> Option<DpiInfo> {
    if let Some(f) = features.get(&feature::EXTENDED_DPI) {
        let current = tr.request20_long(idx, f.index, 5, &[0], TIMEOUT)
            .and_then(|data| parse_dpi_sample(&data, true).map(|sample| (sample, data)));
        match current {
            Ok((sample, data)) => {
                let supported = read_extended_dpi_list(tr, idx, f.index, 0)
                    .and_then(|mut x| {
                        if sample.y.is_some() {
                            let y = read_extended_dpi_list(tr, idx, f.index, 1)?;
                            x.retain(|dpi| y.contains(dpi));
                        }
                        Ok(x)
                    }).unwrap_or_else(|error| {
                        warnings.push(format!("拡張DPI一覧取得エラー: {error}"));
                        Vec::new()
                    });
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
        let supported = match tr.request20_long(idx, f.index, 1, &[0], TIMEOUT).and_then(|list| {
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
        };
        match tr.request20(idx, f.index, 2, &[0], TIMEOUT)
            .and_then(|data| parse_dpi_sample(&data, false).map(|sample| (sample, data)))
        {
            Ok((sample, p)) => {
                let current = sample.x;
                let default = Some(be16(p[3], p[4])).filter(|&d| d > 0);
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
    warnings: &mut Vec<String>,
) -> Option<ReportRateInfo> {
    if let Some(f) = features.get(&feature::EXTENDED_REPORT_RATE) {
        let supported_hz = match tr.request20(idx, f.index, 1, &[], TIMEOUT) {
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
        };
        match tr.request20(idx, f.index, 2, &[], TIMEOUT) {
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
        let supported_hz = match tr.request20(idx, f.index, 0, &[], TIMEOUT) {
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
        };
        match tr.request20(idx, f.index, 1, &[], TIMEOUT) {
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
