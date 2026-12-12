//! HID++ 0x8100 (OnboardProfiles) sector decoding, editing, and CRC-16/CCITT-FALSE verification.
//!
//! Reference / adapted under MIT License from:
//! - `omm-rust` (Copyright (c) 2026 Morten Nissen, MIT License)
//! - `Moreno.LogiPro` (MIT License)
//! - `libratbag` (Copyright (c) 2015-2017 Red Hat, Inc., David Herrmann, MIT License)

use std::collections::HashSet;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::hidpp::{Error, Result, Transport};

const TIMEOUT: Duration = Duration::from_millis(1500);
const COMMIT_TIMEOUT: Duration = Duration::from_secs(5);
const SETTLE_DELAY: Duration = Duration::from_millis(50);
const DIRECTORY_SECTOR: u16 = 0x0000;
const ROM_SECTOR_START: u16 = 0x0100;

const BUTTON_TABLE_OFFSET: usize = 0x20;
const NAME_OFFSET: usize = 0xA0;
const NAME_LEN: usize = 0x30;
const LED_TABLE_OFFSET: usize = 0xD0; // 208
const LED_RECORD_SIZE: usize = 11;
const MAX_BUTTONS: usize = 16;
const MAX_SECTOR_SIZE: u16 = 512;
const MAX_USER_PROFILES: u8 = 16;
const MAX_ROM_PROFILES: u8 = 8;
static BACKUP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

pub type DpiStages = [Option<u16>; 5];

pub mod func {
    pub const GET_INFO: u8 = 0;
    pub const SET_MODE: u8 = 1;
    pub const GET_MODE: u8 = 2;
    pub const SET_ACTIVE_PROFILE: u8 = 3;
    pub const GET_ACTIVE_PROFILE: u8 = 4;
    pub const READ: u8 = 5;
    pub const WRITE_START: u8 = 6;
    pub const WRITE_DATA: u8 = 7;
    pub const WRITE_END: u8 = 8;
    pub const GET_ACTIVE_DPI_INDEX: u8 = 0x0B;
}

/// CRC-16/CCITT-FALSE (poly 0x1021, seed 0xFFFF).
pub fn crc16_ccitt(data: &[u8]) -> u16 {
    let mut crc: u16 = 0xFFFF;
    for &b in data {
        crc ^= (b as u16) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x1021
            } else {
                crc << 1
            };
        }
    }
    crc
}

pub fn crc_ok(sector: &[u8]) -> bool {
    if sector.len() < 2 {
        return false;
    }
    let n = sector.len();
    let stored = u16::from_be_bytes([sector[n - 2], sector[n - 1]]);
    crc16_ccitt(&sector[..n - 2]) == stored
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirEntry {
    pub sector: u16,
    pub flags: u8,
    pub extra: u8,
}

impl DirEntry {
    pub fn enabled(&self) -> bool {
        (self.flags & 1) != 0
    }
}

pub fn parse_directory(d: &[u8]) -> Vec<DirEntry> {
    d[..d.len().saturating_sub(2)]
        .chunks_exact(4)
        .map(|c| DirEntry {
            sector: u16::from_be_bytes([c[0], c[1]]),
            flags: c[2],
            extra: c[3],
        })
        .take_while(|e| e.sector != 0xFFFF && e.sector != 0x0000)
        .collect()
}

pub fn build_directory(entries: &[DirEntry], size: usize) -> Result<Vec<u8>> {
    if entries.len() * 4 + 2 > size.saturating_sub(2) {
        return Err(Error::Other("ディレクトリサイズがセクタ上限を超えています".into()));
    }
    if !entries.iter().any(DirEntry::enabled) {
        return Err(Error::Other("少なくとも1つのプロファイルを有効のままにする必要があります".into()));
    }
    let mut buf = vec![0xFFu8; size];
    for (i, e) in entries.iter().enumerate() {
        buf[i * 4..i * 4 + 2].copy_from_slice(&e.sector.to_be_bytes());
        buf[i * 4 + 2] = e.flags;
        buf[i * 4 + 3] = e.extra;
    }
    let n = entries.len() * 4;
    buf[n..n + 2].copy_from_slice(&[0xFF, 0xFF]);
    let crc = crc16_ccitt(&buf[..size - 2]);
    buf[size - 2..].copy_from_slice(&crc.to_be_bytes());
    Ok(buf)
}

pub fn with_enabled(entry: DirEntry, enabled: bool) -> DirEntry {
    match (enabled, entry.extra) {
        (true, 0xFF) => DirEntry {
            flags: entry.flags | 1,
            extra: 0x00,
            ..entry
        },
        (true, extra) => DirEntry {
            flags: entry.flags | 1,
            extra,
            ..entry
        },
        (false, 0x00) => DirEntry {
            flags: entry.flags & !1,
            extra: 0xFF,
            ..entry
        },
        (false, extra) => DirEntry {
            flags: entry.flags & !1,
            extra,
            ..entry
        },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LedEffect {
    Off,
    Fixed { r: u8, g: u8, b: u8 },
    Cycle { period_ms: u16, brightness: u8 },
    Breathing { r: u8, g: u8, b: u8, period_ms: u16, brightness: u8 },
}

impl LedEffect {
    pub fn decode(raw: &[u8]) -> Self {
        if raw.len() < LED_RECORD_SIZE {
            return LedEffect::Off;
        }
        match raw[0] {
            0x01 => LedEffect::Fixed {
                r: raw[1],
                g: raw[2],
                b: raw[3],
            },
            0x03 => LedEffect::Cycle {
                period_ms: u16::from_be_bytes([raw[6], raw[7]]),
                brightness: if raw[8] == 0 { 100 } else { raw[8] },
            },
            0x0A => LedEffect::Breathing {
                r: raw[1],
                g: raw[2],
                b: raw[3],
                period_ms: u16::from_be_bytes([raw[6], raw[7]]),
                brightness: if raw[8] == 0 { 100 } else { raw[8] },
            },
            _ => LedEffect::Off,
        }
    }

    pub fn encode(&self) -> [u8; LED_RECORD_SIZE] {
        let mut out = [0u8; LED_RECORD_SIZE];
        match *self {
            LedEffect::Off => {}
            LedEffect::Fixed { r, g, b } => {
                out[0] = 0x01;
                out[1] = r;
                out[2] = g;
                out[3] = b;
            }
            LedEffect::Cycle {
                period_ms,
                brightness,
            } => {
                out[0] = 0x03;
                let [ph, pl] = period_ms.clamp(1000, 20000).to_be_bytes();
                out[6] = ph;
                out[7] = pl;
                out[8] = if brightness >= 100 { 0 } else { brightness };
            }
            LedEffect::Breathing {
                r,
                g,
                b,
                period_ms,
                brightness,
            } => {
                out[0] = 0x0A;
                out[1] = r;
                out[2] = g;
                out[3] = b;
                let [ph, pl] = period_ms.clamp(1000, 20000).to_be_bytes();
                out[6] = ph;
                out[7] = pl;
                out[8] = if brightness >= 100 { 0 } else { brightness };
            }
        }
        out
    }

    pub fn label(&self) -> String {
        match *self {
            LedEffect::Off => "消灯 (Off)".into(),
            LedEffect::Fixed { r, g, b } => format!("固定色 #{r:02X}{g:02X}{b:02X}"),
            LedEffect::Cycle { .. } => "カラーサイクル".into(),
            LedEffect::Breathing { r, g, b, .. } => format!("ブリージング #{r:02X}{g:02X}{b:02X}"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ButtonPreset {
    pub label: String,
    pub raw: [u8; 4],
}

pub fn hid_key_name(code: u8) -> Option<String> {
    let s = match code {
        0x04..=0x1D => return Some(((b'A' + (code - 0x04)) as char).to_string()),
        0x1E..=0x26 => return Some((code - 0x1D).to_string()),
        0x27 => "0",
        0x28 => "Enter",
        0x29 => "Esc",
        0x2A => "Backspace",
        0x2B => "Tab",
        0x2C => "Space",
        0x2D => "-",
        0x2E => "=",
        0x2F => "[",
        0x30 => "]",
        0x31 => "\\",
        0x33 => ";",
        0x34 => "'",
        0x35 => "`",
        0x36 => ",",
        0x37 => ".",
        0x38 => "/",
        0x39 => "CapsLock",
        0x3A..=0x45 => return Some(format!("F{}", code - 0x39)),
        0x46 => "PrintScreen",
        0x47 => "ScrollLock",
        0x48 => "Pause",
        0x49 => "Insert",
        0x4A => "Home",
        0x4B => "Page Up",
        0x4C => "Delete",
        0x4D => "End",
        0x4E => "Page Down",
        0x4F => "→ (Right)",
        0x50 => "← (Left)",
        0x51 => "↓ (Down)",
        0x52 => "↑ (Up)",
        0x68..=0x73 => return Some(format!("F{}", code - 0x68 + 13)),
        _ => return None,
    };
    Some(s.to_string())
}

pub fn named_hid_keys() -> Vec<(u8, String)> {
    // Ordered ergonomically: Nav/Edit -> F1..F24 -> A..Z -> 0..9 -> Symbols
    let mut order = Vec::new();
    order.extend_from_slice(&[
        0x4B, 0x4E, 0x4A, 0x4D, 0x49, 0x4C, // PageUp, PageDown, Home, End, Insert, Delete
        0x29, 0x2B, 0x28, 0x2C, 0x2A, // Esc, Tab, Enter, Space, Backspace
        0x52, 0x51, 0x50, 0x4F, // Up, Down, Left, Right
        0x46, 0x47, 0x48, 0x39, // PrintScreen, ScrollLock, Pause, CapsLock
    ]);
    order.extend(0x3A..=0x45); // F1..F12
    order.extend(0x68..=0x73); // F13..F24
    order.extend(0x04..=0x1D); // A..Z
    order.extend(0x1E..=0x27); // 1..0
    order.extend_from_slice(&[0x2D, 0x2E, 0x2F, 0x30, 0x31, 0x33, 0x34, 0x35, 0x36, 0x37, 0x38]);

    order
        .into_iter()
        .filter_map(|c| hid_key_name(c).map(|n| (c, n)))
        .collect()
}

pub fn format_key_combo(mods: u8, hid_code: u8) -> String {
    let mut parts = Vec::new();
    if (mods & 0x01) != 0 {
        parts.push("Ctrl");
    }
    if (mods & 0x02) != 0 {
        parts.push("Shift");
    }
    if (mods & 0x04) != 0 {
        parts.push("Alt");
    }
    if (mods & 0x08) != 0 {
        parts.push("Win");
    }
    let key = hid_key_name(hid_code).unwrap_or_else(|| format!("0x{hid_code:02X}"));
    if parts.is_empty() {
        format!("キー: {key}")
    } else {
        format!("キー: {}+{key}", parts.join("+"))
    }
}

pub fn button_presets() -> Vec<ButtonPreset> {
    let mut out = vec![
        ButtonPreset { label: "左クリック".into(), raw: [0x80, 0x01, 0x00, 0x01] },
        ButtonPreset { label: "右クリック".into(), raw: [0x80, 0x01, 0x00, 0x02] },
        ButtonPreset { label: "中クリック".into(), raw: [0x80, 0x01, 0x00, 0x04] },
        ButtonPreset { label: "戻る (マウス4)".into(), raw: [0x80, 0x01, 0x00, 0x08] },
        ButtonPreset { label: "進む (マウス5)".into(), raw: [0x80, 0x01, 0x00, 0x10] },
        ButtonPreset { label: "DPIサイクル".into(), raw: [0x90, 0x05, 0x00, 0x00] },
        ButtonPreset { label: "DPIアップ".into(), raw: [0x90, 0x03, 0x00, 0x00] },
        ButtonPreset { label: "DPIダウン".into(), raw: [0x90, 0x04, 0x00, 0x00] },
        ButtonPreset { label: "DPIシフト".into(), raw: [0x90, 0x07, 0x00, 0x00] },
        ButtonPreset { label: "プロファイル切替".into(), raw: [0x90, 0x0A, 0x00, 0x00] },
        ButtonPreset { label: "G-Shift".into(), raw: [0x90, 0x0B, 0x00, 0x00] },
        ButtonPreset { label: "メディア: 再生/一時停止".into(), raw: [0x80, 0x03, 0x00, 0xCD] },
        ButtonPreset { label: "メディア: ミュート".into(), raw: [0x80, 0x03, 0x00, 0xE2] },
        ButtonPreset { label: "メディア: 音量+".into(), raw: [0x80, 0x03, 0x00, 0xE9] },
        ButtonPreset { label: "メディア: 音量-".into(), raw: [0x80, 0x03, 0x00, 0xEA] },
        ButtonPreset { label: "メディア: 次のトラック".into(), raw: [0x80, 0x03, 0x00, 0xB5] },
        ButtonPreset { label: "メディア: 前のトラック".into(), raw: [0x80, 0x03, 0x00, 0xB6] },
        ButtonPreset { label: "メディア: 停止".into(), raw: [0x80, 0x03, 0x00, 0xB7] },
        ButtonPreset { label: "ショートカット: Ctrl+C (コピー)".into(), raw: [0x80, 0x02, 0x01, 0x06] },
        ButtonPreset { label: "ショートカット: Ctrl+V (貼付)".into(), raw: [0x80, 0x02, 0x01, 0x19] },
        ButtonPreset { label: "ショートカット: Ctrl+X (切取)".into(), raw: [0x80, 0x02, 0x01, 0x1B] },
        ButtonPreset { label: "ショートカット: Ctrl+Z (元に戻す)".into(), raw: [0x80, 0x02, 0x01, 0x1D] },
        ButtonPreset { label: "ショートカット: Ctrl+W (タブを閉じる)".into(), raw: [0x80, 0x02, 0x01, 0x1A] },
        ButtonPreset { label: "ショートカット: Ctrl+T (新規タブ)".into(), raw: [0x80, 0x02, 0x01, 0x17] },
        ButtonPreset { label: "ショートカット: Alt+← (戻る)".into(), raw: [0x80, 0x02, 0x04, 0x50] },
        ButtonPreset { label: "ショートカット: Alt+→ (進む)".into(), raw: [0x80, 0x02, 0x04, 0x4F] },
        ButtonPreset { label: "ショートカット: Alt+Tab".into(), raw: [0x80, 0x02, 0x04, 0x2B] },
    ];

    for (code, name) in named_hid_keys() {
        out.push(ButtonPreset {
            label: format!("キー: {name}"),
            raw: [0x80, 0x02, 0x00, code],
        });
    }

    out.push(ButtonPreset {
        label: "無効 (割り当てなし)".into(),
        raw: [0x80, 0x00, 0x00, 0x00],
    });
    out
}

pub fn g_pro_button_slot_name(index: usize) -> &'static str {
    match index {
        0 => "1: 左クリック",
        1 => "2: 右クリック",
        2 => "3: 中クリック",
        3 => "4: 左側面 (戻る)",
        4 => "5: 左側面 (進む)",
        5 => "6: 底面DPIボタン",
        6 => "7: 右側面 (奥)",
        7 => "8: 右側面 (手前)",
        _ => "ボタン",
    }
}

pub fn decode_button_label(raw: [u8; 4]) -> String {
    let presets = button_presets();
    if let Some(preset) = presets.iter().find(|p| p.raw == raw) {
        return preset.label.clone();
    }
    match raw[0] {
        0x80 => match raw[1] {
            0x00 => "無効 (割り当てなし)".into(),
            0x01 => {
                let mask = u16::from_be_bytes([raw[2], raw[3]]);
                let btn = if mask == 0 { 0 } else { mask.trailing_zeros() + 1 };
                format!("マウスボタン {btn}")
            }
            0x02 => format_key_combo(raw[2], raw[3]),
            0x03 => format!("メディア 0x{:04X}", u16::from_be_bytes([raw[2], raw[3]])),
            other => format!("HID種別 0x{other:02X}"),
        },
        0x90 => match raw[1] {
            0x00 => "無効 (割り当てなし)".into(),
            other => format!("特殊機能 0x{other:02X}"),
        },
        0x00 => format!("マクロ (page {} off {})", raw[1], raw[3]),
        0xFF => "未設定/無効".into(),
        other => format!("不明 0x{other:02X}"),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub struct OnboardInfo {
    pub memory_model: u8,
    pub profile_format: u8,
    pub macro_format: u8,
    pub profile_count: u8,
    pub rom_profile_count: u8,
    pub button_count: u8,
    pub sector_count: u8,
    pub sector_size: u16,
    pub mechanical_layout: u8,
    pub various_info: u8,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct OnboardProfile {
    pub slot: u8,
    pub sector: u16,
    pub rom: bool,
    pub enabled: bool,
    pub read_status: ProfileReadStatus,
    pub crc: Option<u16>,
    pub name: Option<String>,
    pub report_rate_hz: Option<u32>,
    pub default_dpi_index: u8,
    pub shift_dpi_index: u8,
    pub dpi_levels: DpiStages,
    pub buttons: Vec<[u8; 4]>,
    pub leds: Vec<LedEffect>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfileReadStatus {
    Ready,
    NotLoaded,
    InvalidCrc,
    Communication(String),
    Unsupported,
}

impl ProfileReadStatus {
    pub fn issue(&self) -> Option<String> {
        match self {
            Self::Ready => None,
            Self::NotLoaded => Some("詳細未取得".into()),
            Self::InvalidCrc => Some("CRC不正".into()),
            Self::Communication(error) => Some(format!("読取失敗: {error}")),
            Self::Unsupported => Some("未対応".into()),
        }
    }
}

impl OnboardProfile {
    pub fn default_dpi(&self) -> Option<u16> {
        self.dpi_levels.get(usize::from(self.default_dpi_index)).copied().flatten()
    }
}

#[derive(Debug, Clone)]
pub struct OnboardSnapshot {
    pub info: OnboardInfo,
    /// 1 = Onboard memory mode, 2 = Host (software) mode.
    pub mode: u8,
    /// Active sector (0x0001..), or 0 when in Host mode.
    pub active_sector: u16,
    pub active_dpi_index: std::result::Result<Option<u8>, String>,
    pub directory_status: ProfileReadStatus,
    pub profiles: Vec<OnboardProfile>,
}

impl OnboardSnapshot {
    pub fn is_host_mode(&self) -> bool {
        self.mode == 2
    }
}

fn decode_name(raw: &[u8]) -> Option<String> {
    let units: Vec<_> = raw.chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .take_while(|&u| u != 0 && u != 0xFFFF)
        .collect();
    let text = String::from_utf16_lossy(&units);
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn normalized_name(name: Option<&str>) -> Option<&str> {
    name.map(str::trim).filter(|s| !s.is_empty())
}

fn encode_name(name: Option<&str>) -> [u8; NAME_LEN] {
    let mut out = [0xFFu8; NAME_LEN];
    let Some(text) = normalized_name(name) else {
        return out;
    };
    out.fill(0);
    let mut pos = 0usize;
    for ch in text.chars() {
        if ch == '\0' || pos + 2 * ch.len_utf16() >= NAME_LEN {
            break;
        }
        for unit in ch.encode_utf16(&mut [0; 2]) {
            out[pos..pos + 2].copy_from_slice(&unit.to_le_bytes());
            pos += 2;
        }
    }
    out
}

fn read_dpi_stages(data: &[u8]) -> DpiStages {
    std::array::from_fn(|i| {
        let bytes = data.get(3 + i * 2..5 + i * 2)?;
        let dpi = u16::from_le_bytes([bytes[0], bytes[1]]);
        (dpi != 0 && dpi != 0xFFFF).then_some(dpi)
    })
}

fn write_dpi_stages(data: &mut [u8], stages: DpiStages) {
    for (i, dpi) in stages.into_iter().enumerate() {
        let field = &mut data[3 + i * 2..5 + i * 2];
        // Preserve either representation of an empty stage already on the device.
        if dpi.is_none() && matches!(field, [0, 0] | [0xFF, 0xFF]) {
            continue;
        }
        field.copy_from_slice(&dpi.unwrap_or(0).to_le_bytes());
    }
}

pub fn parse_profile_sector(
    slot: u8,
    sector: u16,
    rom: bool,
    enabled: bool,
    data: &[u8],
    button_count: usize,
) -> OnboardProfile {
    let rate_ms = data.first().copied().unwrap_or(0);
    let report_rate_hz = (1..=8).contains(&rate_ms).then(|| 1000 / u32::from(rate_ms));
    let dpi_levels = read_dpi_stages(data);
    let count = button_count.min(MAX_BUTTONS);
    let buttons = if data.len() >= BUTTON_TABLE_OFFSET + count * 4 {
        (0..count)
            .map(|i| {
                let off = BUTTON_TABLE_OFFSET + i * 4;
                [data[off], data[off + 1], data[off + 2], data[off + 3]]
            })
            .collect()
    } else {
        Vec::new()
    };
    let name = if data.len() >= NAME_OFFSET + NAME_LEN {
        decode_name(&data[NAME_OFFSET..NAME_OFFSET + NAME_LEN])
    } else {
        None
    };
    let mut leds = Vec::new();
    if data.len() >= LED_TABLE_OFFSET + LED_RECORD_SIZE * 2 {
        for z in 0..2 {
            let off = LED_TABLE_OFFSET + z * LED_RECORD_SIZE;
            if data[off] != 0xFF {
                leds.push(LedEffect::decode(&data[off..off + LED_RECORD_SIZE]));
            }
        }
    }

    let verified_crc = (!rom && crc_ok(data))
        .then(|| u16::from_be_bytes([data[data.len() - 2], data[data.len() - 1]]));
    OnboardProfile {
        slot,
        sector,
        rom,
        enabled,
        read_status: if rom || verified_crc.is_some() { ProfileReadStatus::Ready } else { ProfileReadStatus::InvalidCrc },
        crc: verified_crc,
        name,
        report_rate_hz,
        default_dpi_index: data.get(1).copied().unwrap_or(0),
        shift_dpi_index: data.get(2).copied().unwrap_or(0),
        dpi_levels,
        buttons,
        leds,
    }
}

fn read_sector(
    t: &Transport,
    dev_idx: u8,
    feat_idx: u8,
    sector: u16,
    size: u16,
) -> Result<Vec<u8>> {
    if !(16..=MAX_SECTOR_SIZE).contains(&size) {
        return Err(Error::Other(format!("セクタサイズが範囲外です ({size} bytes)")));
    }
    let size = usize::from(size);
    let mut out = vec![0u8; size];
    let mut off = 0usize;
    while off < size {
        let at = if size - off < 16 {
            size.saturating_sub(16)
        } else {
            off
        };
        let [sh, sl] = sector.to_be_bytes();
        let [oh, ol] = (at as u16).to_be_bytes();
        let r = t.request20_long(dev_idx, feat_idx, func::READ, &[sh, sl, oh, ol], TIMEOUT)?;
        let n = 16.min(size - at);
        out[at..at + n].copy_from_slice(&r[..n]);
        off = at + 16;
    }
    Ok(out)
}

pub fn read_active_profile(t: &Transport, dev_idx: u8, feat_idx: u8) -> Result<(u8, u16)> {
    read_active_profile_with_timeout(t, dev_idx, feat_idx, TIMEOUT)
}

pub fn read_active_profile_with_timeout(
    t: &Transport, dev_idx: u8, feat_idx: u8, timeout: Duration,
) -> Result<(u8, u16)> {
    let mode = t.request20(dev_idx, feat_idx, func::GET_MODE, &[], timeout, 1)?[0];
    if mode == 2 {
        return Ok((mode, 0));
    }
    if mode != 1 {
        return Err(Error::Other(format!("不明なオンボードモードです ({mode})")));
    }
    let active = t.request20(dev_idx, feat_idx, func::GET_ACTIVE_PROFILE, &[], timeout, 2)?;
    Ok((mode, u16::from_be_bytes([active[0], active[1]])))
}

pub fn read_info(t: &Transport, dev_idx: u8, feat_idx: u8) -> Result<OnboardInfo> {
    let gi = t.request20(dev_idx, feat_idx, func::GET_INFO, &[], TIMEOUT, 11)?;
    let info = OnboardInfo {
        memory_model: gi[0],
        profile_format: gi[1],
        macro_format: gi[2],
        profile_count: gi[3],
        rom_profile_count: gi[4],
        button_count: gi[5],
        sector_count: gi[6],
        sector_size: u16::from_be_bytes([gi[7], gi[8]]),
        mechanical_layout: gi[9],
        various_info: gi[10],
    };
    info.check_read_limits()?;
    Ok(info)
}

impl OnboardInfo {
    fn check_read_limits(&self) -> Result<()> {
        if self.profile_count <= MAX_USER_PROFILES && self.rom_profile_count <= MAX_ROM_PROFILES
            && self.button_count as usize <= MAX_BUTTONS
            && (16..=MAX_SECTOR_SIZE).contains(&self.sector_size)
            && self.profile_count <= self.sector_count
        {
            return Ok(());
        }
        Err(Error::Other("オンボードメモリの件数またはサイズが範囲外です".into()))
    }

    fn supports_profiles(&self) -> bool {
        matches!(self.profile_format, 1..=5) && (0xD2..=MAX_SECTOR_SIZE).contains(&self.sector_size)
    }

    pub fn supports_writes(&self) -> bool {
        self.check_read_limits().is_ok()
            && self.memory_model == 1
            && self.profile_format == 3
            && self.sector_size == 255
            && self.button_count == 8
            && self.profile_count != 0
            && self.profile_count < self.sector_count
    }

    pub fn check_write_format(&self) -> Result<()> {
        if self.supports_writes() {
            Ok(())
        } else {
            Err(Error::Other(format!(
                "書き込み未対応のオンボード形式です (メモリ {}, 形式 {}, {} bytes, {} ボタン)",
                self.memory_model, self.profile_format, self.sector_size, self.button_count
            )))
        }
    }
}

fn read_profile(
    t: &Transport,
    dev_idx: u8,
    feat_idx: u8,
    info: &OnboardInfo,
    slot: u8,
    entry: DirEntry,
) -> OnboardProfile {
    let data = info.supports_profiles().then(|| {
        read_sector(t, dev_idx, feat_idx, entry.sector, info.sector_size)
    });
    profile_from_read(slot, entry, usize::from(info.button_count), data)
}

fn profile_from_read(
    slot: u8,
    entry: DirEntry,
    button_count: usize,
    data: Option<Result<Vec<u8>>>,
) -> OnboardProfile {
    let rom = entry.sector >= ROM_SECTOR_START;
    let status = match data {
        Some(Ok(data)) if rom || crc_ok(&data) => {
            return parse_profile_sector(slot, entry.sector, rom, entry.enabled(), &data, button_count);
        }
        Some(Ok(_)) => ProfileReadStatus::InvalidCrc,
        Some(Err(error)) => ProfileReadStatus::Communication(error.to_string()),
        None => ProfileReadStatus::Unsupported,
    };
    let mut profile = parse_profile_sector(slot, entry.sector, rom, entry.enabled(), &[], 0);
    profile.read_status = status;
    profile
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ProfileRead {
    Live,
    Directory,
    Full,
}

fn read_active_dpi_index(t: &Transport, dev: u8, feature: u8, mode: u8) -> std::result::Result<Option<u8>, String> {
    if mode == 2 {
        return Ok(None);
    }
    t.request20(dev, feature, func::GET_ACTIVE_DPI_INDEX, &[], TIMEOUT, 1)
        .and_then(|r| (r[0] < 5).then_some(Some(r[0]))
            .ok_or_else(|| Error::Other("DPIステージ番号が範囲外です".into())))
        .map_err(|e| e.to_string())
}

fn directory_entries(info: &OnboardInfo, bytes: &[u8]) -> Result<Vec<DirEntry>> {
    if bytes.len() != usize::from(info.sector_size) || !crc_ok(bytes) {
        return Err(Error::Other("ディレクトリのサイズまたは CRC が不正です".into()));
    }
    let entries = parse_directory(bytes);
    let terminator = entries.len() * 4;
    if !matches!(bytes[..bytes.len() - 2].get(terminator..terminator + 2), Some([0, 0] | [0xff, 0xff])) {
        return Err(Error::Other("ディレクトリの終端がありません".into()));
    }
    let mut sectors = HashSet::new();
    if entries.len() > usize::from(info.profile_count) || entries.iter().any(|e| {
        let valid = if e.sector < ROM_SECTOR_START {
            e.sector < u16::from(info.sector_count)
        } else {
            (1..=u16::from(info.rom_profile_count)).contains(&(e.sector - ROM_SECTOR_START))
        };
        !valid || !sectors.insert(e.sector)
    }) {
        return Err(Error::Other("ディレクトリのセクタ番号または件数が不正です".into()));
    }
    Ok(entries)
}

impl OnboardSnapshot {
    fn update_directory(&mut self, entries: Vec<DirEntry>, retain: bool) {
        let mut previous = std::mem::take(&mut self.profiles);
        let mut seen = HashSet::new();
        self.profiles = entries.into_iter().enumerate().map(|(i, e)| ((i + 1) as u8, e))
            .chain((1..=self.info.rom_profile_count).map(|slot| (slot, DirEntry {
                sector: ROM_SECTOR_START + u16::from(slot), flags: 1, extra: 0,
            })))
            .filter(|(_, entry)| seen.insert(entry.sector))
            .map(|(slot, entry)| {
                if let Some(i) = previous.iter().position(|p| retain && p.slot == slot && p.sector == entry.sector) {
                    let mut p = previous.swap_remove(i);
                    p.enabled = entry.enabled();
                    p
                } else {
                    let mut p = profile_from_read(slot, entry, 0, None);
                    if self.info.supports_profiles() {
                        p.read_status = ProfileReadStatus::NotLoaded;
                    }
                    p
                }
            }).collect();
    }

    pub fn update_verified_directory(&mut self, bytes: &[u8]) -> Result<()> {
        self.update_directory(directory_entries(&self.info, bytes)?, true);
        self.directory_status = ProfileReadStatus::Ready;
        Ok(())
    }

    pub fn replace_verified_directory(&mut self, bytes: &[u8]) -> Result<()> {
        self.update_directory(directory_entries(&self.info, bytes)?, false);
        self.directory_status = ProfileReadStatus::Ready;
        Ok(())
    }

    pub fn update_verified_profile(&mut self, sector: u16, bytes: &[u8]) {
        if let Some(p) = self.profiles.iter_mut().find(|p| p.sector == sector) {
            *p = parse_profile_sector(p.slot, sector, p.rom, p.enabled, bytes, usize::from(self.info.button_count));
        }
    }

    pub fn refresh_live(&mut self, t: &Transport, dev: u8, feature: u8) -> Result<()> {
        (self.mode, self.active_sector) = read_active_profile(t, dev, feature)?;
        self.active_dpi_index = read_active_dpi_index(t, dev, feature, self.mode);
        Ok(())
    }
}

pub fn refresh_snapshot(
    t: &Transport, dev: u8, feature: u8, previous: Option<OnboardSnapshot>, read: ProfileRead,
) -> Result<OnboardSnapshot> {
    let mut snap = match previous {
        Some(previous) if read == ProfileRead::Live => previous,
        _ => OnboardSnapshot {
            info: read_info(t, dev, feature)?, mode: 0, active_sector: 0,
            active_dpi_index: Ok(None), directory_status: ProfileReadStatus::NotLoaded, profiles: Vec::new(),
        },
    };
    let previous_active = (snap.mode, snap.active_sector);
    snap.refresh_live(t, dev, feature)?;
    // A new mode/active sector or an explicit directory refresh invalidates cached bodies.
    if previous_active != (snap.mode, snap.active_sector) || snap.directory_status != ProfileReadStatus::Ready {
        let directory = read_sector(t, dev, feature, DIRECTORY_SECTOR, snap.info.sector_size);
        let entries = match directory {
            Ok(bytes) if !crc_ok(&bytes) => Err(ProfileReadStatus::InvalidCrc),
            Ok(bytes) => directory_entries(&snap.info, &bytes)
                .map_err(|e| ProfileReadStatus::Communication(e.to_string())),
            Err(e) => Err(ProfileReadStatus::Communication(e.to_string())),
        };
        let entries = match entries {
            Ok(entries) => {
                snap.directory_status = ProfileReadStatus::Ready;
                entries
            }
            Err(status) => {
                snap.directory_status = status;
                Vec::new()
            }
        };
        snap.update_directory(entries, false);
    }
    let active = snap.profiles.iter().position(|profile| profile.sector == snap.active_sector);
    let indices = active.into_iter().chain((0..snap.profiles.len()).filter(|i| Some(*i) != active));
    let mut read_errors = 0;
    for i in indices {
        let profile = &mut snap.profiles[i];
        if read != ProfileRead::Full && (Some(i) != active || profile.read_status == ProfileReadStatus::Ready) {
            continue;
        }
        let entry = DirEntry { sector: profile.sector, flags: u8::from(profile.enabled), extra: 0 };
        *profile = read_profile(t, dev, feature, &snap.info, profile.slot, entry);
        if matches!(profile.read_status, ProfileReadStatus::Communication(_)) {
            read_errors += 1;
        } else {
            read_errors = 0;
        }
        if read_errors == 2 || t.needs_reopen() {
            break;
        }
    }
    Ok(snap)
}

/// Switches onboard/host mode (1 = Onboard, 2 = Host) and verifies via readback.
pub fn set_mode(t: &Transport, dev_idx: u8, feat_idx: u8, host_mode: bool) -> Result<u8> {
    let target = if host_mode { 2u8 } else { 1u8 };
    t.request20(dev_idx, feat_idx, func::SET_MODE, &[target], TIMEOUT, 0)?;
    std::thread::sleep(SETTLE_DELAY);
    let actual = t
        .request20(dev_idx, feat_idx, func::GET_MODE, &[], TIMEOUT, 1)?
        .first()
        .copied()
        .unwrap_or(0);
    if actual != target {
        return Err(Error::Other(format!(
            "モード切替の読み戻し不一致 (期待: {target}, 実際: {actual})"
        )));
    }
    Ok(actual)
}

/// Switches the active onboard profile to `sector` after validating directory enablement & CRC,
/// ensuring onboard mode is active, and verifying via readback.
pub fn set_active_profile(
    t: &Transport,
    dev_idx: u8,
    feat_idx: u8,
    info: &OnboardInfo,
    slot: u8,
    sector: u16,
    expected_active: (u8, u16),
    check_device: impl Fn() -> Result<()>,
) -> Result<(Vec<u8>, OnboardProfile)> {
    info.check_write_format()?;
    let directory = read_sector(t, dev_idx, feat_idx, DIRECTORY_SECTOR, info.sector_size)?;
    let entries = directory_entries(info, &directory)?;
    let entry = slot.checked_sub(1).and_then(|index| entries.get(usize::from(index))).copied()
        .filter(|entry| entry.sector == sector)
        .ok_or_else(|| Error::Other(format!("スロット {slot} の割り当てが変わりました。状態を再読み込みしてください")))?;
    if !entry.enabled() || sector >= ROM_SECTOR_START {
        return Err(Error::Other("書き込み可能な有効スロットを選択してください".into()));
    }
    let profile = read_profile(t, dev_idx, feat_idx, info, slot, entry);
    if let Some(issue) = profile.read_status.issue() {
        return Err(Error::Other(format!("スロット {} の切り替えを中止しました ({issue})", profile.slot)));
    }

    check_device()?;
    if read_active_profile(t, dev_idx, feat_idx)? != expected_active {
        return Err(Error::Other("切替前に使用中のプロファイルが変わりました".into()));
    }
    if expected_active.0 == 2 {
        set_mode(t, dev_idx, feat_idx, false)?;
        check_device()?;
    }

    t.request20(
        dev_idx,
        feat_idx,
        func::SET_ACTIVE_PROFILE,
        &sector.to_be_bytes(),
        TIMEOUT,
        0,
    )?;
    std::thread::sleep(SETTLE_DELAY);

    let actual_raw = t.request20(dev_idx, feat_idx, func::GET_ACTIVE_PROFILE, &[], TIMEOUT, 2)?;
    let actual = u16::from_be_bytes([actual_raw[0], actual_raw[1]]);
    if actual != sector {
        return Err(Error::Other(format!(
            "プロファイル切替の読み戻し不一致 (期待: 0x{sector:04X}, 実際: 0x{actual:04X})"
        )));
    }
    Ok((directory, profile))
}

pub fn patch_report_rate_sector(original: &[u8], hz: u32) -> Result<Vec<u8>> {
    if original.len() < 0x20 {
        return Err(Error::Other("プロファイルセクタのサイズが不正です".into()));
    }
    if !crc_ok(original) {
        return Err(Error::Other(
            "現在のオンボードプロファイルのCRCが不正なため書き込みを中止しました".into(),
        ));
    }
    let period_ms = match hz {
        1000 => 1u8,
        500 => 2,
        250 => 4,
        125 => 8,
        _ => {
            return Err(Error::Other(format!(
                "{hz} Hz はオンボードプロファイルに保存できません (125/250/500/1000 Hzのみ)"
            )))
        }
    };
    let mut patched = original.to_vec();
    patched[0] = period_ms;
    let n = patched.len();
    let crc = crc16_ccitt(&patched[..n - 2]);
    patched[n - 2..n].copy_from_slice(&crc.to_be_bytes());
    Ok(patched)
}

#[derive(Debug, Clone)]
pub struct ProfileEdit {
    pub slot: u8,
    pub enabled: bool,
    pub name: Option<String>,
    pub dpi_levels: DpiStages,
    pub default_dpi_index: u8,
    pub report_rate_hz: u32,
    pub buttons: Option<Vec<[u8; 4]>>,
    pub leds: Option<[LedEffect; 2]>,
}

pub fn validate_profile_dpis(stages: &DpiStages, default: u8, supported: &[u16]) -> Result<()> {
    if supported.is_empty() {
        return Err(Error::Other("マウスの対応DPI一覧を取得できませんでした".into()));
    }
    if stages.get(usize::from(default)).copied().flatten().is_none() {
        return Err(Error::Other("デフォルトDPIには入力済みのステージを選択してください".into()));
    }
    for (i, dpi) in stages.iter().enumerate() {
        if let Some(dpi) = dpi.filter(|dpi| !supported.contains(dpi)) {
            return Err(Error::Other(format!("ステージ {} の {dpi} DPI はセンサーの対応ステップに一致しません", i + 1)));
        }
    }
    Ok(())
}

pub fn patch_profile_sector_full(
    original: &[u8],
    edit: &ProfileEdit,
    supported: &[u16],
    button_count: usize,
) -> Result<Vec<u8>> {
    if original.len() < NAME_OFFSET + NAME_LEN + 2 {
        return Err(Error::Other("プロファイルセクタが短すぎます".into()));
    }
    if !crc_ok(original) {
        return Err(Error::Other(
            "対象プロファイルのCRCが不正なため書き込みを中止しました".into(),
        ));
    }
    validate_profile_dpis(&edit.dpi_levels, edit.default_dpi_index, supported)?;
    let period_ms = match edit.report_rate_hz {
        1000 => 1u8,
        500 => 2,
        250 => 4,
        125 => 8,
        other => {
            return Err(Error::Other(format!(
                "{other} Hz は保存できません (125/250/500/1000 Hz)"
            )))
        }
    };

    let mut data = original.to_vec();
    data[0] = period_ms;
    data[1] = edit.default_dpi_index;
    // Keep the shift stage at its physical number. If its DPI was removed,
    // use the selected default so the shift index always points to a populated stage.
    if edit.dpi_levels.get(usize::from(data[2])).copied().flatten().is_none() {
        data[2] = edit.default_dpi_index;
    }
    write_dpi_stages(&mut data, edit.dpi_levels);

    if let Some(btns) = &edit.buttons {
        let count = button_count.min(MAX_BUTTONS).min(btns.len());
        for (i, raw) in btns.iter().take(count).enumerate() {
            let off = BUTTON_TABLE_OFFSET + i * 4;
            data[off..off + 4].copy_from_slice(raw);
        }
    }

    let name_field = &mut data[NAME_OFFSET..NAME_OFFSET + NAME_LEN];
    if decode_name(name_field).as_deref() != normalized_name(edit.name.as_deref()) {
        name_field.copy_from_slice(&encode_name(edit.name.as_deref()));
    }

    if let Some(leds) = &edit.leds {
        if data.len() >= LED_TABLE_OFFSET + LED_RECORD_SIZE * 2 + 2 {
            for (z, eff) in leds.iter().enumerate() {
                let off = LED_TABLE_OFFSET + z * LED_RECORD_SIZE;
                data[off..off + LED_RECORD_SIZE].copy_from_slice(&eff.encode());
            }
        }
    }

    let n = data.len();
    let crc = crc16_ccitt(&data[..n - 2]);
    data[n - 2..n].copy_from_slice(&crc.to_be_bytes());
    Ok(data)
}

fn save_backup(unit_id: Option<&str>, sector: u16, data: &[u8]) -> Result<PathBuf> {
    let base = crate::dpi_restore::settings_directory()?;
    let unit = unit_id.filter(|id| id.len() == 8 && id.bytes().all(|b| b.is_ascii_hexdigit()))
        .unwrap_or("unknown");
    let dir = base.join("backups").join(unit);
    let timestamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    write_backup(&dir, sector, timestamp, data)
        .map_err(|e| Error::Other(format!("バックアップ書込失敗: {e}")))
}

fn write_backup(dir: &Path, sector: u16, timestamp: u128, data: &[u8]) -> io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    loop {
        let sequence = BACKUP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = dir.join(format!("sector_{sector:04x}_{timestamp}_{pid}_{sequence}.bin"));
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut file) => {
                if let Err(error) = file.write_all(data).and_then(|()| file.sync_all()) {
                    drop(file);
                    let _ = std::fs::remove_file(&path);
                    return Err(error);
                }
                return Ok(path);
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
}

fn write_sector_raw(
    t: &Transport,
    dev_idx: u8,
    feat_idx: u8,
    sector: u16,
    data: &[u8],
) -> Result<()> {
    if sector >= ROM_SECTOR_START {
        return Err(Error::Other("ROMセクタへの書き込みは禁止されています".into()));
    }
    t.check_functions(
        dev_idx,
        feat_idx,
        &[func::WRITE_START, func::WRITE_DATA, func::WRITE_END, func::READ],
    )?;
    let [sh, sl] = sector.to_be_bytes();
    let [lh, ll] = (data.len() as u16).to_be_bytes();
    t.request20(
        dev_idx,
        feat_idx,
        func::WRITE_START,
        &[sh, sl, 0, 0, lh, ll],
        TIMEOUT,
        0,
    )?;
    for chunk in data.chunks(16) {
        let mut buf = [0xFFu8; 16];
        buf[..chunk.len()].copy_from_slice(chunk);
        t.request20(dev_idx, feat_idx, func::WRITE_DATA, &buf, TIMEOUT, 0)?;
    }
    t.request20(dev_idx, feat_idx, func::WRITE_END, &[], COMMIT_TIMEOUT, 0)?;
    Ok(())
}

fn write_sector_verified(
    t: &Transport,
    dev_idx: u8,
    feat_idx: u8,
    sector: u16,
    new_data: &[u8],
    original: &[u8],
    check_rollback_target: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let size = new_data.len() as u16;
    if let Err(error) = write_sector_raw(t, dev_idx, feat_idx, sector, new_data) {
        let observed = match read_sector(t, dev_idx, feat_idx, sector, size) {
            Ok(bytes) if bytes == new_data => return Ok(()),
            Ok(bytes) if bytes == original => "元の内容を確認しました",
            Ok(_) => "内容が一致しません。バックアップを確認してください",
            Err(_) => "書き込み結果を確認できません。バックアップを確認してください",
        };
        return Err(Error::Other(format!("セクタ 0x{sector:04X} の書き込み中にエラー ({error})。{observed}")));
    }
    let readback = read_sector(t, dev_idx, feat_idx, sector, size).map_err(|error| {
        Error::Other(format!("セクタ 0x{sector:04X} の書き込み後に確認できませんでした ({error})。バックアップを確認してください"))
    })?;
    if readback == new_data {
        return Ok(());
    }
    let rolled_back = readback == original || check_rollback_target()
        .and_then(|()| write_sector_raw(t, dev_idx, feat_idx, sector, original))
        .and_then(|()| read_sector(t, dev_idx, feat_idx, sector, size))
        .is_ok_and(|rb| rb == original);
    let status = if rolled_back { "元の内容を確認しました" } else { "バックアップを確認してください" };
    Err(Error::Other(format!("セクタ 0x{sector:04X} の読み戻しが一致しません。{status}")))
}

fn read_user_directory(
    t: &Transport, dev_idx: u8, feat_idx: u8, info: &OnboardInfo, slot: u8,
) -> Result<(Vec<u8>, Vec<DirEntry>)> {
    info.check_write_format()?;
    if slot == 0 || slot > info.profile_count {
        return Err(Error::Other(format!("スロット {slot} は存在しません")));
    }
    let original = read_sector(t, dev_idx, feat_idx, DIRECTORY_SECTOR, info.sector_size)?;
    let entries = directory_entries(info, &original)?;
    if !entries.get(usize::from(slot - 1)).is_some_and(|e| e.sector < ROM_SECTOR_START) {
        return Err(Error::Other(format!("書き込み可能なスロット {slot} が見つかりません")));
    }
    Ok((original, entries))
}

fn patch_slot_enabled(
    original: &[u8], mut entries: Vec<DirEntry>, slot: u8, enabled: bool, active_sector: u16,
) -> Result<Vec<u8>> {
    let entry = &mut entries[usize::from(slot - 1)];
    if entry.enabled() == enabled {
        return Ok(original.to_vec());
    }
    if !enabled && entry.sector == active_sector {
        return Err(Error::Other("使用中のプロファイルは無効化できません。別のスロットに切り替えてください".into()));
    }
    *entry = with_enabled(*entry, enabled);
    build_directory(&entries, original.len())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProfileRevision {
    pub sector: u16,
    pub crc: u16,
    pub enabled: bool,
}

fn check_profile_revision(revision: ProfileRevision, entry: DirEntry, original: &[u8]) -> Result<()> {
    let crc = original.last_chunk::<2>().map(|bytes| u16::from_be_bytes(*bytes));
    if entry.sector == revision.sector && entry.enabled() == revision.enabled
        && crc == Some(revision.crc) && crc_ok(original)
    {
        return Ok(());
    }
    Err(Error::Other("編集開始後にスロットまたはプロファイル内容が変わりました。編集画面を開き直してください".into()))
}

pub fn set_slot_enabled(
    t: &Transport,
    dev_idx: u8,
    feat_idx: u8,
    unit_id: &str,
    slot: u8,
    sector: u16,
    enabled: bool,
    check_target: impl Fn() -> Result<()>,
) -> Result<Vec<u8>> {
    let info = read_info(t, dev_idx, feat_idx)?;
    let (original, entries) = read_user_directory(t, dev_idx, feat_idx, &info, slot)?;
    let entry = entries[usize::from(slot - 1)];
    if entry.sector != sector || entry.enabled() == enabled {
        return Err(Error::Other("スロットの割り当てまたは有効状態が変わりました。状態を再読み込みしてください".into()));
    }
    let (_, active) = read_active_profile(t, dev_idx, feat_idx)?;
    let patched = patch_slot_enabled(&original, entries, slot, enabled, active)?;
    save_backup(Some(unit_id), DIRECTORY_SECTOR, &original)?;
    if read_sector(t, dev_idx, feat_idx, DIRECTORY_SECTOR, info.sector_size)? != original {
        return Err(Error::Other("スロット一覧が変わりました。状態を再読み込みしてください".into()));
    }
    check_target()?;
    write_sector_verified(t, dev_idx, feat_idx, DIRECTORY_SECTOR, &patched, &original, check_target)?;
    std::thread::sleep(SETTLE_DELAY);
    Ok(patched)
}

pub struct ProfileEditOutcome {
    pub sector: u16,
    pub changed_default_dpi: Option<u16>,
    pub reload_attempted: bool,
    pub profile: Vec<u8>,
    pub directory: Option<Vec<u8>>,
    pub incomplete: Option<Error>,
}

impl ProfileEditOutcome {
    pub fn record_followup_error(&mut self, message: String) {
        self.incomplete = Some(match self.incomplete.take() {
            Some(partial) => Error::Other(format!("{partial}。{message}")),
            None => Error::Other(message).after("プロファイル設定は保存・検証済みです"),
        });
    }
}

fn changed_default_dpi(original: &[u8], patched: &[u8]) -> Option<u16> {
    let previous = read_dpi_stages(original).get(usize::from(original[1])).copied().flatten();
    let updated = read_dpi_stages(patched).get(usize::from(patched[1])).copied().flatten();
    if original[1] != patched[1] || previous != updated { updated } else { None }
}

pub fn apply_profile_edit(
    t: &Transport,
    dev_idx: u8,
    feat_idx: u8,
    unit_id: Option<&str>,
    edit: &ProfileEdit,
    supported: &[u16],
    revision: ProfileRevision,
    check_target: impl Fn() -> Result<()>,
) -> Result<ProfileEditOutcome> {
    let info = read_info(t, dev_idx, feat_idx)?;
    let (dir_original, entries) = read_user_directory(t, dev_idx, feat_idx, &info, edit.slot)?;
    let entry = entries[usize::from(edit.slot - 1)];
    let sector = entry.sector;
    let original = read_sector(t, dev_idx, feat_idx, sector, info.sector_size)?;
    check_profile_revision(revision, entry, &original)?;
    let patched = patch_profile_sector_full(&original, edit, supported, usize::from(info.button_count))?;
    let (mode, active) = read_active_profile(t, dev_idx, feat_idx)?;
    let dir_patched = patch_slot_enabled(&dir_original, entries, edit.slot, edit.enabled, active)?;
    let profile_changed = patched != original;
    let directory_changed = dir_patched != dir_original;

    // Both originals must be backed up before the first flash write.
    if profile_changed {
        save_backup(unit_id, sector, &original)?;
    }
    if directory_changed {
        save_backup(unit_id, DIRECTORY_SECTOR, &dir_original)?;
    }
    if profile_changed {
        let (directory, current_entries) = read_user_directory(t, dev_idx, feat_idx, &info, edit.slot)?;
        let current = read_sector(t, dev_idx, feat_idx, sector, info.sector_size)?;
        check_profile_revision(revision, current_entries[usize::from(edit.slot - 1)], &current)?;
        if directory != dir_original || current != original {
            return Err(Error::Other("保存前にオンボード内容が変わりました。編集画面を開き直してください".into()));
        }
        check_target()?;
        write_sector_verified(t, dev_idx, feat_idx, sector, &patched, &original, &check_target)?;
    } else {
        check_target()?;
    }

    let mut outcome = ProfileEditOutcome {
        sector,
        changed_default_dpi: changed_default_dpi(&original, &patched),
        reload_attempted: false,
        profile: patched,
        directory: Some(dir_patched.clone()),
        incomplete: None,
    };
    if directory_changed {
        let update_directory = (|| {
            if !edit.enabled && read_active_profile(t, dev_idx, feat_idx)?.1 == sector {
                return Err(Error::Other("編集中のスロットが使用中になりました".into()));
            }
            if read_sector(t, dev_idx, feat_idx, DIRECTORY_SECTOR, info.sector_size)? != dir_original {
                return Err(Error::Other("保存中にディレクトリが変更されました".into()));
            }
            check_target()?;
            write_sector_verified(t, dev_idx, feat_idx, DIRECTORY_SECTOR, &dir_patched, &dir_original, &check_target)
        })();
        if let Err(error) = update_directory {
            let error = error.after("スロットの有効状態は確認できませんでした");
            if !profile_changed {
                return Err(error);
            }
            outcome.directory = None;
            outcome.incomplete = Some(error.after("プロファイル本体は保存・検証済みです"));
        }
    }
    if profile_changed && mode == 1 && active == sector {
        outcome.reload_attempted = true;
        if let Err(error) = check_target().and_then(|()| reload_active_profile(t, dev_idx, feat_idx, sector)) {
            outcome.record_followup_error(format!("プロファイル再適用失敗: {error}"));
        }
    }
    Ok(outcome)
}

pub fn reload_active_profile(t: &Transport, dev_idx: u8, feat_idx: u8, sector: u16) -> Result<()> {
    if read_active_profile(t, dev_idx, feat_idx)? != (1, sector) {
        return Err(Error::Other("使用中のプロファイルが切り替わりました".into()));
    }
    t.request20(dev_idx, feat_idx, func::SET_ACTIVE_PROFILE, &sector.to_be_bytes(), TIMEOUT, 0)?;
    std::thread::sleep(SETTLE_DELAY);
    if read_active_profile(t, dev_idx, feat_idx)? != (1, sector) {
        return Err(Error::Other("再適用したプロファイルを確認できませんでした".into()));
    }
    Ok(())
}

/// Releases `0x8070` ColorLedEffects software control so onboard profile LEDs display immediately.
pub fn release_led_sw_control(t: &Transport, dev_idx: u8, led_feat_idx: u8) -> Result<()> {
    let ctrl = t.request20(dev_idx, led_feat_idx, 7, &[], TIMEOUT, 2)?;
    if ctrl.first().copied().unwrap_or(0) != 0 {
        let sync_events = ctrl.get(1).copied().unwrap_or(0);
        t.request20(dev_idx, led_feat_idx, 8, &[0, sync_events, 0], TIMEOUT, 0)?;
    }
    Ok(())
}

pub struct ActiveProfileSector {
    pub sector: u16,
    original: Vec<u8>,
}

impl ActiveProfileSector {
    pub fn read(t: &Transport, dev_idx: u8, feat_idx: u8, info: &OnboardInfo, active: (u8, u16)) -> Result<Self> {
        info.check_write_format()?;
        let (mode, sector) = active;
        if mode != 1 || sector == 0 || sector >= u16::from(info.sector_count) {
            return Err(Error::Other("書き込み可能なオンボードプロファイルが選択されていません".into()));
        }
        let directory = read_sector(t, dev_idx, feat_idx, DIRECTORY_SECTOR, info.sector_size)?;
        if !directory_entries(info, &directory)?.iter().any(|entry| entry.sector == sector && entry.enabled()) {
            return Err(Error::Other("使用中のプロファイルが有効なスロットにありません".into()));
        }
        let original = read_sector(t, dev_idx, feat_idx, sector, info.sector_size)?;
        if !crc_ok(&original) {
            return Err(Error::Other("プロファイルのCRCが不正なため変更を中止しました".into()));
        }
        Ok(Self { sector, original })
    }

    pub fn patch_rgb(&self, effect: LedEffect) -> Result<Vec<u8>> {
        if self.original.len() < LED_TABLE_OFFSET + LED_RECORD_SIZE * 2 + 2 {
            return Err(Error::Other("このプロファイル形式はオンボードLED変更に非対応です".into()));
        }
        let mut data = self.original.clone();
        let encoded = effect.encode();
        for z in 0..2 {
            let off = LED_TABLE_OFFSET + z * LED_RECORD_SIZE;
            data[off..off + LED_RECORD_SIZE].copy_from_slice(&encoded);
        }
        update_crc(&mut data);
        Ok(data)
    }

    pub fn patch_rate(&self, hz: u32) -> Result<Vec<u8>> {
        patch_report_rate_sector(&self.original, hz)
    }

    pub fn default_dpi_change(&self, dpi: u16) -> Result<DefaultDpiChange> {
        DefaultDpiChange::new(read_dpi_stages(&self.original), self.original[1], dpi)
    }

    pub fn save<T>(
        &self, t: &Transport, dev_idx: u8, feat_idx: u8, unit_id: Option<&str>, patched: &[u8],
        before_write: impl FnOnce() -> Result<T>,
        check_rollback_target: impl FnOnce() -> Result<()>,
    ) -> Result<(bool, T)> {
        let changed = patched != self.original;
        if changed {
            save_backup(unit_id, self.sector, &self.original)?;
        }
        if changed && read_sector(t, dev_idx, feat_idx, self.sector, patched.len() as u16)? != self.original {
            return Err(Error::Other("保存前にプロファイル内容が変わりました。状態を再読み込みしてください".into()));
        }
        if read_active_profile(t, dev_idx, feat_idx)? != (1, self.sector) {
            return Err(Error::Other("書き込み前に使用中のプロファイルが切り替わりました".into()));
        }
        let live = before_write()?;
        if changed {
            write_sector_verified(t, dev_idx, feat_idx, self.sector, patched, &self.original, check_rollback_target)?;
        }
        Ok((changed, live))
    }

    pub fn patch_default_dpi(&self, dpi: u16) -> Result<Vec<u8>> {
        patch_default_dpi_sector(&self.original, dpi)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefaultDpiChange {
    pub before: DpiStages,
    pub after: DpiStages,
    pub previous_default: u8,
    pub default: u8,
}

impl DefaultDpiChange {
    pub fn new(before: DpiStages, previous_default: u8, dpi: u16) -> Result<Self> {
        if dpi == 0 || dpi == 0xFFFF || usize::from(previous_default) >= before.len() {
            return Err(Error::Other("オンボード初期DPIまたはステージ番号が不正です".into()));
        }
        let mut after = before;
        // Keep the selected stage if it already holds the requested DPI.
        let default = if before[usize::from(previous_default)] == Some(dpi) {
            previous_default
        } else if let Some(index) = before.iter().position(|v| *v == Some(dpi)) {
            index as u8
        } else {
            after[usize::from(previous_default)] = Some(dpi);
            previous_default
        };
        Ok(Self { before, after, previous_default, default })
    }
}

fn update_crc(data: &mut [u8]) {
    let n = data.len();
    let crc = crc16_ccitt(&data[..n - 2]);
    data[n - 2..].copy_from_slice(&crc.to_be_bytes());
}

fn patch_default_dpi_sector(original: &[u8], dpi: u16) -> Result<Vec<u8>> {
    if original.len() < 0x20 || !crc_ok(original) {
        return Err(Error::Other("オンボードプロファイルのサイズまたはCRCが不正です".into()));
    }
    let change = DefaultDpiChange::new(read_dpi_stages(original), original[1], dpi)?;
    let mut patched = original.to_vec();
    patched[1] = change.default;
    write_dpi_stages(&mut patched, change.after);
    update_crc(&mut patched);
    Ok(patched)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc16_ccitt_false_standard_vector() {
        assert_eq!(crc16_ccitt(b"123456789"), 0x29B1);
    }

    fn g_pro_memory() -> OnboardInfo {
        OnboardInfo {
            memory_model: 1,
            profile_format: 3,
            macro_format: 1,
            profile_count: 5,
            rom_profile_count: 1,
            button_count: 8,
            sector_count: 8,
            sector_size: 255,
            mechanical_layout: 0,
            various_info: 0,
        }
    }

    #[test]
    fn only_supported_flash_formats_are_writable() {
        let info = g_pro_memory();
        assert!(info.supports_writes());
        for unsupported in [
            OnboardInfo { memory_model: 2, ..info.clone() },
            OnboardInfo { profile_format: 4, ..info.clone() },
            OnboardInfo { button_count: 7, ..info.clone() },
            OnboardInfo { sector_size: 256, ..info.clone() },
        ] {
            assert!(unsupported.check_read_limits().is_ok());
            assert!(!unsupported.supports_writes());
        }
        assert!(OnboardInfo { sector_size: MAX_SECTOR_SIZE + 1, ..info.clone() }.check_read_limits().is_err());
        assert!(OnboardInfo { rom_profile_count: MAX_ROM_PROFILES + 1, ..info }.check_read_limits().is_err());
    }

    #[test]
    fn edit_revision_rejects_changed_crc_sector_and_enablement() {
        let entry = DirEntry { sector: 1, flags: 1, extra: 0 };
        let mut bytes = vec![0; 255];
        update_crc(&mut bytes);
        let crc = u16::from_be_bytes(*bytes.last_chunk::<2>().unwrap());
        let revision = ProfileRevision { sector: 1, crc, enabled: true };
        assert!(check_profile_revision(revision, entry, &bytes).is_ok());
        assert!(check_profile_revision(revision, DirEntry { sector: 2, ..entry }, &bytes).is_err());
        assert!(check_profile_revision(revision, DirEntry { flags: 0, ..entry }, &bytes).is_err());
        bytes[3] = 4;
        assert!(check_profile_revision(revision, entry, &bytes).is_err());
        update_crc(&mut bytes);
        assert!(check_profile_revision(revision, entry, &bytes).is_err());
    }

    #[test]
    fn directory_refresh_invalidates_profile_details_and_rejects_duplicate_sectors() {
        let info = g_pro_memory();
        let entry = DirEntry { sector: 1, flags: 1, extra: 0 };
        let mut directory = build_directory(&[entry], usize::from(info.sector_size)).unwrap();
        let mut ob = OnboardSnapshot {
            info, mode: 1, active_sector: 1, active_dpi_index: Ok(Some(0)),
            directory_status: ProfileReadStatus::NotLoaded, profiles: Vec::new(),
        };
        ob.replace_verified_directory(&directory).unwrap();
        assert_eq!(ob.profiles[0].read_status, ProfileReadStatus::NotLoaded);
        let mut profile = vec![0; 255];
        update_crc(&mut profile);
        ob.update_verified_profile(1, &profile);
        assert_eq!(ob.profiles[0].read_status, ProfileReadStatus::Ready);

        ob.update_verified_directory(&directory).unwrap();
        assert_eq!(ob.profiles[0].read_status, ProfileReadStatus::Ready);
        ob.replace_verified_directory(&directory).unwrap();
        assert_eq!(ob.profiles[0].read_status, ProfileReadStatus::NotLoaded);

        directory = build_directory(&[entry, entry], 255).unwrap();
        assert!(ob.update_verified_directory(&directory).is_err());
        assert_eq!(ob.profiles.len(), 2); // User slot and factory ROM slot.
    }

    #[test]
    fn parses_g_pro_wireless_format3_sector() {
        let mut s = vec![0xFFu8; 255];
        s[0] = 1; // 1000 Hz
        s[1] = 1; // default DPI idx
        s[2] = 0; // shift DPI idx
        for (i, dpi) in [400u16, 800, 1600, 3200, 0].iter().enumerate() {
            s[3 + i * 2..5 + i * 2].copy_from_slice(&dpi.to_le_bytes());
        }
        s[0x20..0x24].copy_from_slice(&[0x80, 0x01, 0x00, 0x01]);
        let name_utf16: Vec<u8> = "Default\0"
            .encode_utf16()
            .flat_map(|u| u.to_le_bytes())
            .collect();
        s[0xA0..0xA0 + name_utf16.len()].copy_from_slice(&name_utf16);
        let crc = crc16_ccitt(&s[..253]);
        s[253..255].copy_from_slice(&crc.to_be_bytes());

        let parsed = parse_profile_sector(1, 0x0001, false, true, &s, 8);
        assert_eq!(parsed.read_status, ProfileReadStatus::Ready);
        assert_eq!(parsed.report_rate_hz, Some(1000));
        assert_eq!(parsed.default_dpi_index, 1);
        assert_eq!(parsed.dpi_levels, [Some(400), Some(800), Some(1600), Some(3200), None]);
        assert_eq!(parsed.name.as_deref(), Some("Default"));
        assert_eq!(parsed.buttons.len(), 8);
        assert_eq!(parsed.buttons[0], [0x80, 0x01, 0x00, 0x01]);
    }

    #[test]
    fn patches_report_rate_preserving_other_bytes_and_crc() {
        let mut s = vec![0xFFu8; 255];
        s[0] = 1; // 1000 Hz
        s[1] = 1;
        let crc = crc16_ccitt(&s[..253]);
        s[253..255].copy_from_slice(&crc.to_be_bytes());

        let patched = patch_report_rate_sector(&s, 500).unwrap();
        assert!(crc_ok(&patched));
        assert_eq!(patched[0], 2);
        assert_eq!(&patched[1..253], &s[1..253]);
        assert!(patch_report_rate_sector(&s, 8000).is_err());
    }

    #[test]
    fn directory_enable_toggle_enforces_at_least_one_enabled() {
        let entries = vec![
            DirEntry { sector: 1, flags: 1, extra: 0x00 },
            DirEntry { sector: 2, flags: 0, extra: 0xFF },
        ];
        let toggled = vec![
            with_enabled(entries[0], true),
            with_enabled(entries[1], true),
        ];
        let dir = build_directory(&toggled, 255).unwrap();
        assert!(crc_ok(&dir));
        let parsed = parse_directory(&dir);
        assert!(parsed[0].enabled());
        assert!(parsed[1].enabled());

        let all_off = vec![
            with_enabled(entries[0], false),
            with_enabled(entries[1], false),
        ];
        assert!(build_directory(&all_off, 255).is_err());
    }

    #[test]
    fn roundtrips_led_effects_and_full_profile_patch() {
        let mut s = vec![0xFFu8; 255];
        s[0] = 1;
        s[1] = 0;
        s[2] = 0;
        s[3..5].copy_from_slice(&800u16.to_le_bytes());
        s[5..13].fill(0);
        let crc = crc16_ccitt(&s[..253]);
        s[253..255].copy_from_slice(&crc.to_be_bytes());

        let edit = ProfileEdit {
            slot: 1,
            enabled: true,
            name: Some("FPS".into()),
            dpi_levels: [Some(400), Some(800), Some(1600), None, None],
            default_dpi_index: 1,
            report_rate_hz: 500,
            buttons: Some(vec![[0x80, 0x01, 0x00, 0x01]; 8]),
            leds: Some([
                LedEffect::Fixed { r: 0x00, g: 0xD4, b: 0xFF },
                LedEffect::Off,
            ]),
        };
        let patched = patch_profile_sector_full(&s, &edit, &[400, 800, 1600], 8).unwrap();
        let parsed = parse_profile_sector(1, 1, false, true, &patched, 8);
        assert_eq!(parsed.read_status, ProfileReadStatus::Ready);
        assert_eq!(parsed.name.as_deref(), Some("FPS"));
        assert_eq!(parsed.dpi_levels, [Some(400), Some(800), Some(1600), None, None]);
        assert_eq!(parsed.report_rate_hz, Some(500));
        assert_eq!(parsed.leds.len(), 2);
        assert_eq!(parsed.leds[0], LedEffect::Fixed { r: 0x00, g: 0xD4, b: 0xFF });
        assert_eq!(parsed.leds[1], LedEffect::Off);
    }

    #[test]
    fn only_the_edited_default_stage_changes_the_restore_preference() {
        let mut original = [0u8; 13];
        original[3..5].copy_from_slice(&800u16.to_le_bytes());
        original[5..7].copy_from_slice(&1600u16.to_le_bytes());

        let mut patched = original;
        assert_eq!(changed_default_dpi(&original, &patched), None);
        patched[5..7].copy_from_slice(&1200u16.to_le_bytes());
        assert_eq!(changed_default_dpi(&original, &patched), None);
        patched[1] = 1;
        assert_eq!(changed_default_dpi(&original, &patched), Some(1200));

        patched = original;
        patched[3..5].copy_from_slice(&1000u16.to_le_bytes());
        assert_eq!(changed_default_dpi(&original, &patched), Some(1000));
    }

    #[test]
    fn sparse_stages_keep_default_and_shift_slot_numbers() {
        let mut original = vec![0xFF; 255];
        original[1] = 2;
        original[2] = 3;
        let stages = [Some(400), None, Some(800), Some(1600), None];
        write_dpi_stages(&mut original, stages);
        update_crc(&mut original);
        let parsed = parse_profile_sector(1, 1, false, true, &original, 8);
        assert_eq!(parsed.dpi_levels, stages);
        assert_eq!(parsed.default_dpi(), Some(800));
        assert_eq!(parsed.shift_dpi_index, 3);

        let mut edit = ProfileEdit {
            slot: 1,
            enabled: true,
            name: None,
            dpi_levels: stages,
            default_dpi_index: 2,
            report_rate_hz: 1000,
            buttons: None,
            leds: None,
        };
        let supported = [400, 800, 1600];
        let patched = patch_profile_sector_full(&original, &edit, &supported, 8).unwrap();
        assert_eq!(patched[1], 2);
        assert_eq!(patched[2], 3);
        assert_eq!(&patched[5..7], &[0xFF, 0xFF]);
        edit.dpi_levels[3] = None;
        let patched = patch_profile_sector_full(&original, &edit, &supported, 8).unwrap();
        assert_eq!(patched[2], 2);
        edit.default_dpi_index = 1;
        assert!(patch_profile_sector_full(&original, &edit, &supported, 8).is_err());
        edit.default_dpi_index = 2;
        edit.dpi_levels[1] = Some(775);
        assert!(patch_profile_sector_full(&original, &edit, &supported, 8).is_err());
        edit.dpi_levels[1] = None;
        assert!(patch_profile_sector_full(&original, &edit, &[], 8).is_err());
    }

    #[test]
    fn unicode_profile_names_round_trip_without_splitting_surrogates() {
        for name in [
            "日本語のプロファイル".to_string(),
            "作業用🖱️".to_string(),
            format!("{}🖱", "あ".repeat(21)),
            "あ".repeat(23),
        ] {
            assert_eq!(decode_name(&encode_name(Some(&name))).as_deref(), Some(name.as_str()));
        }
        let prefix = "あ".repeat(22);
        let too_long = format!("{prefix}🖱");
        assert_eq!(decode_name(&encode_name(Some(&too_long))).as_deref(), Some(prefix.as_str()));
        assert_eq!(decode_name(&[0xFF; NAME_LEN]), None);
    }

    #[test]
    fn directory_preflight_rejects_disabling_the_active_or_last_slot() {
        let entries = vec![
            DirEntry { sector: 1, flags: 1, extra: 0 },
            DirEntry { sector: 2, flags: 1, extra: 0 },
        ];
        let original = build_directory(&entries, 255).unwrap();
        assert!(patch_slot_enabled(&original, entries.clone(), 1, false, 1).is_err());
        let patched = patch_slot_enabled(&original, entries, 2, false, 1).unwrap();
        assert!(crc_ok(&patched));
        assert!(!parse_directory(&patched)[1].enabled());
        assert!(patch_slot_enabled(&patched, parse_directory(&patched), 1, false, 0).is_err());
    }

    #[test]
    fn slot_read_errors_keep_the_slot_and_hide_unverified_values() {
        let entry = DirEntry { sector: 3, flags: 1, extra: 0 };
        let mut data = vec![0; 255];
        data[1] = 1;
        write_dpi_stages(&mut data, [None, Some(800), None, None, None]);
        update_crc(&mut data);
        let ready = profile_from_read(4, entry, 8, Some(Ok(data.clone())));
        assert_eq!(ready.read_status, ProfileReadStatus::Ready);
        assert_eq!(ready.default_dpi(), Some(800));

        data[3] ^= 1;
        let status = [
            (profile_from_read(4, entry, 8, Some(Ok(data))), ProfileReadStatus::InvalidCrc),
            (profile_from_read(4, entry, 8, Some(Err(Error::Timeout))), ProfileReadStatus::Communication(Error::Timeout.to_string())),
            (profile_from_read(4, entry, 8, None), ProfileReadStatus::Unsupported),
        ];
        for (profile, expected) in status {
            assert_eq!((profile.slot, profile.sector, profile.enabled), (4, 3, true));
            assert_eq!(profile.read_status, expected);
            assert_eq!(profile.default_dpi(), None);
        }
    }

    #[test]
    fn concurrent_backups_at_the_same_timestamp_keep_all_bytes() {
        let timestamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("gpro-tray-test-{}-{timestamp}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let pid = std::process::id();
        let sequence = BACKUP_SEQUENCE.load(Ordering::Relaxed);
        let existing = dir.join(format!("sector_0001_{timestamp}_{pid}_{sequence}.bin"));
        std::fs::write(&existing, [0xFF]).unwrap();
        let paths: Vec<_> = std::thread::scope(|scope| {
            let tasks: Vec<_> = (0..4u8).map(|byte| {
                let dir = &dir;
                scope.spawn(move || (byte, write_backup(dir, 1, timestamp, &[byte]).unwrap()))
            }).collect();
            tasks.into_iter().map(|task| task.join().unwrap()).collect()
        });
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 5);
        assert_eq!(std::fs::read(&existing).unwrap(), [0xFF]);
        std::fs::remove_file(existing).unwrap();
        for (byte, path) in paths {
            assert_eq!(std::fs::read(&path).unwrap(), [byte]);
            std::fs::remove_file(path).unwrap();
        }
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn includes_standard_keys_like_f5_and_page_up() {
        let presets = button_presets();
        assert!(presets.iter().any(|p| p.raw == [0x80, 0x02, 0x00, 0x3E] && p.label == "キー: F5"));
        assert!(presets.iter().any(|p| p.raw == [0x80, 0x02, 0x00, 0x4B] && p.label == "キー: Page Up"));
        assert_eq!(format_key_combo(0x03, 0x17), "キー: Ctrl+Shift+T");
    }

    #[test]
    fn patches_default_dpi_selecting_existing_or_replacing_default_slot() {
        let mut s = vec![0xFFu8; 255];
        s[0] = 1;
        s[1] = 1; // default = 800
        s[2] = 0;
        for (i, d) in [400u16, 800, 1600, 3200, 6400].iter().enumerate() {
            s[3 + i * 2..5 + i * 2].copy_from_slice(&d.to_le_bytes());
        }
        let crc = crc16_ccitt(&s[..253]);
        s[253..255].copy_from_slice(&crc.to_be_bytes());

        // Existing stage (1600 at index 2) -> switches default index without overwriting stages
        let p1 = patch_default_dpi_sector(&s, 1600).unwrap();
        assert!(crc_ok(&p1));
        assert_eq!(p1[1], 2);
        assert_eq!(u16::from_le_bytes([p1[5], p1[6]]), 800);

        // New custom value (1200) -> updates default slot 1 to 1200
        let p2 = patch_default_dpi_sector(&s, 1200).unwrap();
        assert!(crc_ok(&p2));
        assert_eq!(p2[1], 1);
        assert_eq!(u16::from_le_bytes([p2[5], p2[6]]), 1200);
    }
}
