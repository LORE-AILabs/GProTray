//! Native Windows 11 system tray UI and event-driven device controller.
//!
//! Event-driven at idle, with bounded DPI checks after reconnect, resume and profile reload.

use std::collections::HashMap;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows_sys::core::GUID;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    CreateBitmap, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_ERROR, NIIF_INFO,
    NIIF_NOSOUND, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION, NIN_SELECT, NOTIFYICONDATAW,
    NOTIFYICONDATAW_0, NOTIFYICON_VERSION_4,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW,
    KillTimer, MessageBoxW, PostMessageW, PostQuitMessage, RegisterClassExW, RegisterDeviceNotificationW,
    RegisterWindowMessageW, SetForegroundWindow, SetTimer, TrackPopupMenuEx, TranslateMessage,
    UnregisterDeviceNotification, CW_USEDEFAULT, DBT_DEVICEARRIVAL, DBT_DEVICEREMOVECOMPLETE,
    DBT_DEVTYP_DEVICEINTERFACE, DEVICE_NOTIFY_WINDOW_HANDLE, DEV_BROADCAST_DEVICEINTERFACE_W,
    HDEVNOTIFY, HICON, HMENU, ICONINFO, IDYES, MB_DEFBUTTON2, MB_ICONWARNING, MB_YESNO, MF_CHECKED, MF_GRAYED, MF_POPUP, MF_SEPARATOR, MF_STRING,
    MF_UNCHECKED, MSG, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND, TPM_BOTTOMALIGN,
    TPM_LEFTALIGN, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_APP, WM_COMMAND, WM_CONTEXTMENU, WM_CREATE,
    WM_DESTROY, WM_DEVICECHANGE, WM_NULL, WM_POWERBROADCAST, WM_TIMER, WNDCLASSEXW,
    WS_OVERLAPPEDWINDOW,
};

use crate::{autostart, cli};
use crate::dpi_restore::{
    next_check, recovery_decision, should_restore, DpiScope, RecoveryDecision, ScanReason,
    EDIT_CHECKS_MS, RECOVERY_CHECKS_MS,
};
use crate::editor_ui;
use crate::hidpp::{EventSink, HidppEvent, REPORT_LONG, REPORT_SHORT};
use crate::mouse::{feature, ConnectionStatus, MouseManager, MouseSnapshot};
use crate::onboard::{DefaultDpiChange, LedEffect, OnboardProfile, ProfileEdit, ProfileReadStatus};
use crate::win_hid::str_to_utf16_z;

const WM_TRAY_CALLBACK: u32 = WM_APP + 1;
const WM_STATE_UPDATED: u32 = WM_APP + 2;
const WM_HID_EVENT: u32 = WM_APP + 3;
const WM_OP_FEEDBACK: u32 = WM_APP + 4;

const TIMER_HID_RESCAN: usize = 1;
const TIMER_WAKE_RESCAN: usize = 2;
const TIMER_USB_RESCAN: usize = 3;

const ID_REFRESH: usize = 1001;
const ID_AUTOSTART: usize = 1002;
const ID_QUIT: usize = 1003;
const ID_MODE_ONBOARD: usize = 1004;
const ID_OPEN_EDITOR: usize = 1005;
const ID_SAVE_DPI_ONBOARD: usize = 1006;

const ID_DPI_BASE: usize = 2000;
const ID_RATE_BASE: usize = 3000;
const ID_PROFILE_BASE: usize = 4000;
const ID_SLOT_TOGGLE_BASE: usize = 5000;
const ID_RGB_BASE: usize = 6000;

const GUID_DEVINTERFACE_HID: GUID = GUID::from_u128(0x4d1e55b2_f16f_11cf_88cb_001111000030);

const RGB_PRESETS: &[(&str, LedEffect)] = &[
    ("消灯 (Off)", LedEffect::Off),
    (
        "カラーサイクル",
        LedEffect::Cycle {
            period_ms: 8000,
            brightness: 100,
        },
    ),
    (
        "固定色: シアン",
        LedEffect::Fixed {
            r: 0x00,
            g: 0xD4,
            b: 0xFF,
        },
    ),
    (
        "固定色: ホワイト",
        LedEffect::Fixed {
            r: 0xFF,
            g: 0xFF,
            b: 0xFF,
        },
    ),
    (
        "固定色: レッド",
        LedEffect::Fixed {
            r: 0xFF,
            g: 0x20,
            b: 0x20,
        },
    ),
    (
        "固定色: グリーン",
        LedEffect::Fixed {
            r: 0x20,
            g: 0xFF,
            b: 0x60,
        },
    ),
    (
        "固定色: ブルー",
        LedEffect::Fixed {
            r: 0x20,
            g: 0x80,
            b: 0xFF,
        },
    ),
    (
        "固定色: パープル",
        LedEffect::Fixed {
            r: 0xB0,
            g: 0x40,
            b: 0xFF,
        },
    ),
    (
        "ブリージング: シアン",
        LedEffect::Breathing {
            r: 0x00,
            g: 0xD4,
            b: 0xFF,
            period_ms: 8000,
            brightness: 100,
        },
    ),
    (
        "ブリージング: レッド",
        LedEffect::Breathing {
            r: 0xFF,
            g: 0x20,
            b: 0x20,
            period_ms: 8000,
            brightness: 100,
        },
    ),
];

enum WorkerCmd {
    Rescan(ScanReason, Instant),
    Cli(cli::Setting, u32),
    SetDpi(u16),
    SaveDpiOnboard { scope: DpiScope, dpi: u16, change: DefaultDpiChange },
    SetReportRate(u32),
    SetProfile(u16),
    SetOnboardMode(bool),
    SetSlotEnabled(u8, bool),
    SaveProfile(ProfileEdit),
    SetRgb(LedEffect),
    Shutdown,
}

#[derive(Default)]
struct MenuSelections {
    dpis: Vec<u16>,
    rates: Vec<u32>,
    sectors: Vec<u16>,
    slot_toggles: Vec<(u8, bool)>,
}

struct OpFeedback {
    ok: bool,
    message: String,
}

struct AppContext {
    _hwnd: HWND,
    hicon: HICON,
    hdev_notify: HDEVNOTIFY,
    taskbar_created_msg: u32,
    cli_setting_msg: u32,
    usb_event: Option<Instant>,
    wake_event: Option<Instant>,
    snapshot: Arc<Mutex<MouseSnapshot>>,
    selections: MenuSelections,
    pending_feedback: Arc<Mutex<Vec<OpFeedback>>>,
    busy: Arc<AtomicBool>,
    restore_status: Arc<Mutex<RestoreStatus>>,
    cmd_tx: Sender<WorkerCmd>,
    worker: Option<JoinHandle<()>>,
}

unsafe impl Send for AppContext {}

static CTX: OnceLock<Mutex<Option<AppContext>>> = OnceLock::new();

fn with_ctx<R>(f: impl FnOnce(&mut AppContext) -> R) -> Option<R> {
    let lock = CTX.get()?;
    let mut guard = lock.lock().ok()?;
    guard.as_mut().map(f)
}

fn create_tray_icon() -> HICON {
    const W: i32 = 32;
    const H: i32 = 32;
    let mut pixels = vec![0u32; (W * H) as usize];

    for y in 0..H {
        for x in 0..W {
            let dx = (x as f32) - 15.5;
            let dy = (y as f32) - 15.5;
            let r = (dx * dx + dy * dy).sqrt();
            if r <= 14.5 {
                let mut color = if r >= 13.0 {
                    0xFF_00_B4_D8u32
                } else {
                    0xFF_1E_22_2Au32
                };

                let in_body = (dx / 6.2).powi(2) + ((dy - 0.8) / 9.2).powi(2) <= 1.0;
                if in_body {
                    if dy < -1.0 && dx.abs() < 1.1 {
                        color = if dy > -5.8 {
                            0xFF_00_D4_FF
                        } else {
                            0xFF_1E_22_2A
                        };
                    } else if (dy + 1.0).abs() < 0.75 {
                        color = 0xFF_1E_22_2A;
                    } else {
                        color = 0xFF_F0_F4_F8;
                    }
                }
                pixels[(y * W + x) as usize] = color;
            }
        }
    }

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: W,
            biHeight: -H,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            biSizeImage: 0,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        },
        bmiColors: [unsafe { std::mem::zeroed() }],
    };

    unsafe {
        let hdc = CreateCompatibleDC(null_mut());
        let mut bits: *mut core::ffi::c_void = null_mut();
        let hbm_color: HBITMAP =
            CreateDIBSection(hdc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        if !hbm_color.is_null() && !bits.is_null() {
            std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits as *mut u32, pixels.len());
        }
        let mask_bytes = vec![0u8; ((W * H) / 8) as usize];
        let hbm_mask: HBITMAP = CreateBitmap(W, H, 1, 1, mask_bytes.as_ptr() as *const _);
        let ii = ICONINFO {
            fIcon: 1,
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: hbm_mask,
            hbmColor: hbm_color,
        };
        let icon = CreateIconIndirect(&ii);
        if !hbm_color.is_null() {
            DeleteObject(hbm_color);
        }
        if !hbm_mask.is_null() {
            DeleteObject(hbm_mask);
        }
        DeleteDC(hdc);
        icon
    }
}

fn copy_utf16_fixed(dst: &mut [u16], text: &str) {
    dst.fill(0);
    let mut i = 0;
    for unit in text.encode_utf16() {
        if i + 1 >= dst.len() {
            break;
        }
        dst[i] = unit;
        i += 1;
    }
}

fn make_nid(hwnd: HWND, hicon: HICON, tooltip: &str) -> NOTIFYICONDATAW {
    let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = 1;
    nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    nid.uCallbackMessage = WM_TRAY_CALLBACK;
    nid.hIcon = hicon;
    nid.Anonymous = NOTIFYICONDATAW_0 {
        uVersion: NOTIFYICON_VERSION_4,
    };
    copy_utf16_fixed(&mut nid.szTip, tooltip);
    nid
}

fn format_tooltip(snap: &MouseSnapshot) -> String {
    match snap.status {
        ConnectionStatus::Connected => {
            let dpi = snap
                .dpi
                .as_ref()
                .map(|d| format!("{} DPI", d.current))
                .unwrap_or_else(|| "DPI不明".into());
            let hz = snap
                .report_rate
                .as_ref()
                .map(|r| format!("{} Hz", r.current_hz))
                .unwrap_or_else(|| "レート不明".into());
            format!("GProTray - {}\n{} / {}", snap.name, dpi, hz)
        }
        ConnectionStatus::Sleeping => {
            format!("GProTray - {}\nスリープ中・未応答", snap.name)
        }
        ConnectionStatus::Disconnected => "GProTray - マウス未接続".into(),
    }
}

fn add_or_update_tray(hwnd: HWND, hicon: HICON, add: bool, snap: &MouseSnapshot) {
    let tip = format_tooltip(snap);
    let mut nid = make_nid(hwnd, hicon, &tip);
    unsafe {
        if add {
            Shell_NotifyIconW(NIM_ADD, &mut nid);
            Shell_NotifyIconW(NIM_SETVERSION, &mut nid);
        } else {
            Shell_NotifyIconW(NIM_MODIFY, &mut nid);
        }
    }
}

fn show_balloon(hwnd: HWND, hicon: HICON, title: &str, body: &str, is_error: bool) {
    let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = 1;
    nid.uFlags = NIF_INFO;
    nid.hIcon = hicon;
    nid.dwInfoFlags = if is_error {
        NIIF_ERROR
    } else {
        NIIF_INFO | NIIF_NOSOUND
    };
    copy_utf16_fixed(&mut nid.szInfoTitle, title);
    copy_utf16_fixed(&mut nid.szInfo, body);
    unsafe { Shell_NotifyIconW(NIM_MODIFY, &mut nid) };
}

fn append_text(menu: HMENU, flags: u32, id: usize, label: &str) {
    let w = str_to_utf16_z(label);
    unsafe { AppendMenuW(menu, flags, id, w.as_ptr()) };
}

fn append_sep(menu: HMENU) {
    unsafe { AppendMenuW(menu, MF_SEPARATOR, 0, null()) };
}

fn build_dpi_choices(snap: &MouseSnapshot) -> Vec<u16> {
    let Some(dpi) = &snap.dpi else {
        return Vec::new();
    };
    let mut choices: Vec<u16> = vec![400, 800, 1000, 1200, 1600, 2400, 3200, 6400];
    if let Some(ob) = &snap.onboard {
        if let Some(p) = ob.profiles.iter().find(|p| p.sector == ob.active_sector) {
            choices.extend(p.dpi_levels.iter().flatten().copied());
        }
    }
    choices.push(dpi.current);
    choices.retain(|&v| {
        v >= dpi.min && v <= dpi.max && (dpi.supported.is_empty() || dpi.supported.contains(&v))
    });
    choices.sort_unstable();
    choices.dedup();
    choices
}

fn active_user_profile(snap: &MouseSnapshot) -> Option<&OnboardProfile> {
    let ob = snap.onboard.as_ref()?;
    if ob.is_host_mode() {
        return None;
    }
    ob.profiles.iter().find(|p| p.sector == ob.active_sector && !p.rom && p.read_status == ProfileReadStatus::Ready)
}

fn onboard_default_dpi(snap: &MouseSnapshot) -> Option<u16> {
    let ob = snap.onboard.as_ref()?;
    let profile = ob.profiles.iter().find(|p| p.sector == ob.active_sector && p.read_status == ProfileReadStatus::Ready)?;
    profile.default_dpi()
}

fn format_dpi_stages(stages: &[Option<u16>; 5]) -> String {
    stages.iter().map(|dpi| dpi.map_or_else(|| "空欄".into(), |dpi| dpi.to_string()))
        .collect::<Vec<_>>().join(" / ")
}

fn confirm_default_dpi_change(hwnd: HWND, dpi: u16, change: &DefaultDpiChange) -> bool {
    let previous = usize::from(change.previous_default);
    let next = usize::from(change.default);
    let overwrite = if change.before != change.after {
        format!(
            "ステージ {} の {} を {dpi} DPI に置き換えます。\n",
            next + 1,
            change.before[next].map_or_else(|| "空欄".into(), |dpi| format!("{dpi} DPI"))
        )
    } else {
        String::new()
    };
    let body = str_to_utf16_z(&format!(
        "{overwrite}変更前（初期ステージ {}）\n{}\n変更後（初期ステージ {}）\n{}\n\n保存しますか？",
        previous + 1,
        format_dpi_stages(&change.before),
        next + 1,
        format_dpi_stages(&change.after)
    ));
    let title = str_to_utf16_z("オンボード初期DPIの保存");
    unsafe {
        MessageBoxW(
            hwnd, body.as_ptr(), title.as_ptr(), MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
        ) == IDYES
    }
}

#[derive(Default)]
enum RestoreStatus {
    #[default]
    Idle,
    Checking,
    Failed,
}

fn restore_label(snap: &MouseSnapshot, status: &RestoreStatus) -> String {
    let preference = DpiScope::from_snapshot(snap).map(|scope| scope.load());
    let target = match preference {
        Some(Ok(Some(dpi))) => format!("{dpi}"),
        Some(Ok(None)) => "未設定".into(),
        Some(Err(_)) => "保存値の読み取り失敗".into(),
        None => "機器・プロファイル情報を取得できません".into(),
    };
    let state = match status {
        RestoreStatus::Checking => "（確認中）",
        RestoreStatus::Failed => "（自動復元失敗）",
        RestoreStatus::Idle => "",
    };
    format!("復元予定DPI：{target}{state}")
}

fn show_context_menu(hwnd: HWND, snap: &MouseSnapshot, is_busy: bool, restore: &str) -> (MenuSelections, usize) {
    let mut sel = MenuSelections::default();
    let menu = unsafe { CreatePopupMenu() };
    if menu.is_null() {
        return (sel, 0);
    }

    let connected = snap.status == ConnectionStatus::Connected && !is_busy;

    let header = if is_busy {
        "GProTray (反映中...)"
    } else {
        "GProTray"
    };
    append_text(menu, MF_STRING | MF_GRAYED, 0, header);
    append_sep(menu);

    let status_line = match snap.status {
        ConnectionStatus::Connected => format!("{}：接続中", snap.name),
        ConnectionStatus::Sleeping => format!("{}：スリープ中・未応答", snap.name),
        ConnectionStatus::Disconnected => "マウス未接続".into(),
    };
    append_text(menu, MF_STRING | MF_GRAYED, 0, &status_line);

    if snap.status == ConnectionStatus::Connected {
        let current = snap.dpi.as_ref().map(|dpi| dpi.current.to_string()).unwrap_or_else(|| "不明".into());
        let onboard = onboard_default_dpi(snap).map(|dpi| dpi.to_string()).unwrap_or_else(|| "なし／不明".into());
        append_text(menu, MF_STRING | MF_GRAYED, 0, &format!("現在のDPI：{current}"));
        append_text(menu, MF_STRING | MF_GRAYED, 0, &format!("オンボード初期DPI：{onboard}"));
        if let Some(rate) = &snap.report_rate {
            append_text(
                menu,
                MF_STRING | MF_GRAYED,
                0,
                &format!("ポーリングレート：{} Hz", rate.current_hz),
            );
        }
        if let Some(ob) = &snap.onboard {
            let mode_text = if ob.is_host_mode() {
                "モード：ホスト制御 (ソフトウェア)".to_string()
            } else {
                let slot_label = ob
                    .profiles
                    .iter()
                    .find(|p| p.sector == ob.active_sector)
                    .map(|p| {
                        p.name
                            .clone()
                            .unwrap_or_else(|| format!("プロファイル {}", p.slot))
                    })
                    .unwrap_or_else(|| format!("0x{:04X}", ob.active_sector));
                format!("モード：オンボード ({slot_label})")
            };
            append_text(menu, MF_STRING | MF_GRAYED, 0, &mode_text);
        }
    }

    append_text(menu, MF_STRING | MF_GRAYED, 0, restore);
    if let Some(warning) = &snap.receiver_notification_warning {
        append_text(menu, MF_STRING | MF_GRAYED, 0, warning);
    }
    append_sep(menu);

    // DPI submenu
    if connected {
        if let Some(dpi) = &snap.dpi {
            sel.dpis = build_dpi_choices(snap);
            let sub = unsafe { CreatePopupMenu() };
            for (i, &val) in sel.dpis.iter().enumerate() {
                let checked = if val == dpi.current {
                    MF_CHECKED
                } else {
                    MF_UNCHECKED
                };
                append_text(sub, MF_STRING | checked, ID_DPI_BASE + i, &format!("{val} DPI"));
            }
            if active_user_profile(snap).is_some() && DpiScope::from_snapshot(snap).is_some()
                && dpi.supported.contains(&dpi.current) && onboard_default_dpi(snap) != Some(dpi.current)
            {
                append_sep(sub);
                append_text(
                    sub,
                    MF_STRING,
                    ID_SAVE_DPI_ONBOARD,
                    &format!("現在のDPI ({}) をオンボード初期値に保存", dpi.current),
                );
            }
            let title = str_to_utf16_z("DPI変更");
            unsafe { AppendMenuW(menu, MF_POPUP, sub as usize, title.as_ptr()) };
        } else {
            append_text(menu, MF_STRING | MF_GRAYED, 0, "DPI変更");
        }
    } else {
        append_text(menu, MF_STRING | MF_GRAYED, 0, "DPI変更");
    }

    // Polling rate submenu
    if connected {
        if let Some(rate) = &snap.report_rate {
            sel.rates = rate.supported_hz.clone();
            let sub = unsafe { CreatePopupMenu() };
            for (i, &hz) in sel.rates.iter().enumerate() {
                let checked = if hz == rate.current_hz {
                    MF_CHECKED
                } else {
                    MF_UNCHECKED
                };
                append_text(sub, MF_STRING | checked, ID_RATE_BASE + i, &format!("{hz} Hz"));
            }
            let title = str_to_utf16_z("ポーリングレート変更");
            unsafe { AppendMenuW(menu, MF_POPUP, sub as usize, title.as_ptr()) };
        } else {
            append_text(menu, MF_STRING | MF_GRAYED, 0, "ポーリングレート変更");
        }
    } else {
        append_text(menu, MF_STRING | MF_GRAYED, 0, "ポーリングレート変更");
    }

    // Profile switch submenu
    if connected {
        if let Some(ob) = &snap.onboard {
            let sub = unsafe { CreatePopupMenu() };
            if ob.is_host_mode() {
                append_text(sub, MF_STRING, ID_MODE_ONBOARD, "オンボードモードへ切替");
                append_sep(sub);
            }
            if let Some(issue) = ob.directory_status.issue() {
                append_text(sub, MF_STRING | MF_GRAYED, 0, &format!("スロット一覧 ({issue})"));
            }
            if let Err(error) = &ob.active_dpi_index {
                append_text(sub, MF_STRING | MF_GRAYED, 0, &format!("使用中のDPIステージを取得できません: {error}"));
            }
            for p in &ob.profiles {
                let kind = if p.rom {
                    "ROM".to_string()
                } else {
                    format!("スロット {}", p.slot)
                };
                let name = p
                    .name
                    .as_deref()
                    .map(|n| format!(" ({n})"))
                    .unwrap_or_default();
                let issue = p.read_status.issue();
                let dpis = if issue.is_none() {
                    format!(" [{}]", format_dpi_stages(&p.dpi_levels))
                } else {
                    String::new()
                };
                let active = !ob.is_host_mode() && ob.active_sector == p.sector;
                let checked = if active { MF_CHECKED } else { MF_UNCHECKED };
                let clickable = !p.rom && p.enabled && issue.is_none();
                if clickable {
                    let idx = sel.sectors.len();
                    sel.sectors.push(p.sector);
                    append_text(
                        sub,
                        MF_STRING | checked,
                        ID_PROFILE_BASE + idx,
                        &format!("{kind}{name}{dpis}"),
                    );
                } else {
                    let suffix = issue.as_deref().unwrap_or(if p.rom { "工場出荷ROM" } else { "無効" });
                    append_text(
                        sub,
                        MF_STRING | MF_GRAYED | checked,
                        0,
                        &format!("{kind}{name}{dpis} ({suffix})"),
                    );
                }
            }
            let title = str_to_utf16_z("プロファイル切替");
            unsafe { AppendMenuW(menu, MF_POPUP, sub as usize, title.as_ptr()) };
        } else {
            append_text(menu, MF_STRING | MF_GRAYED, 0, "プロファイル切替");
        }
    } else {
        append_text(menu, MF_STRING | MF_GRAYED, 0, "プロファイル切替");
    }

    // Button / Onboard Profile Editor (P2)
    let has_onboard = connected && snap.onboard.is_some();
    if has_onboard {
        append_text(menu, MF_STRING, ID_OPEN_EDITOR, "ボタン・プロファイル設定...");
    } else {
        append_text(menu, MF_STRING | MF_GRAYED, 0, "ボタン・プロファイル設定...");
    }

    // Onboard slot management submenu (P2)
    if has_onboard {
        if let Some(ob) = &snap.onboard {
            let sub = unsafe { CreatePopupMenu() };
            append_text(sub, MF_STRING, ID_OPEN_EDITOR, "プロファイル編集を開く...");
            append_sep(sub);
            for p in ob.profiles.iter().filter(|p| !p.rom) {
                let is_active = p.sector == ob.active_sector;
                let nm = p
                    .name
                    .as_deref()
                    .map(|n| format!(" ({n})"))
                    .unwrap_or_default();
                if let Some(issue) = p.read_status.issue() {
                    append_text(sub, MF_STRING | MF_GRAYED, 0, &format!("スロット {} ({issue})", p.slot));
                } else if is_active {
                    append_text(
                        sub,
                        MF_STRING | MF_CHECKED | MF_GRAYED,
                        0,
                        &format!("スロット {}{nm} (使用中)", p.slot),
                    );
                } else {
                    let idx = sel.slot_toggles.len();
                    sel.slot_toggles.push((p.slot, !p.enabled));
                    let checked = if p.enabled { MF_CHECKED } else { MF_UNCHECKED };
                    append_text(
                        sub,
                        MF_STRING | checked,
                        ID_SLOT_TOGGLE_BASE + idx,
                        &format!("スロット {}{nm} 有効", p.slot),
                    );
                }
            }
            let title = str_to_utf16_z("オンボードメモリ管理");
            unsafe { AppendMenuW(menu, MF_POPUP, sub as usize, title.as_ptr()) };
        }
    } else {
        append_text(menu, MF_STRING | MF_GRAYED, 0, "オンボードメモリ管理");
    }

    // Simple RGB submenu (P2)
    if let Some(profile) = active_user_profile(snap) {
        let cur_led = profile.leds.first().copied();
        let sub = unsafe { CreatePopupMenu() };
        for (i, (label, eff)) in RGB_PRESETS.iter().enumerate() {
            let checked = if cur_led == Some(*eff) { MF_CHECKED } else { MF_UNCHECKED };
            append_text(sub, MF_STRING | checked, ID_RGB_BASE + i, label);
        }
        let title = str_to_utf16_z("簡易RGB設定");
        unsafe { AppendMenuW(menu, MF_POPUP, sub as usize, title.as_ptr()) };
    } else {
        append_text(menu, MF_STRING | MF_GRAYED, 0, "簡易RGB設定");
    }

    append_text(menu, MF_STRING, ID_REFRESH, "状態を再読み込み");
    append_sep(menu);

    let auto_on = autostart::is_enabled().unwrap_or(false);
    append_text(
        menu,
        MF_STRING | if auto_on { MF_CHECKED } else { MF_UNCHECKED },
        ID_AUTOSTART,
        "Windows起動時に実行",
    );
    append_text(menu, MF_STRING, ID_QUIT, "終了");

    let mut pt = POINT { x: 0, y: 0 };
    let cmd = unsafe {
        GetCursorPos(&mut pt);
        SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenuEx(
            menu,
            TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON | TPM_RETURNCMD,
            pt.x,
            pt.y,
            hwnd,
            null(),
        );
        PostMessageW(hwnd, WM_NULL, 0, 0);
        DestroyMenu(menu);
        cmd
    };
    (sel, cmd.max(0) as usize)
}

fn operation_error(operation: &str, error: &crate::hidpp::Error) -> String {
    if matches!(error, crate::hidpp::Error::Partial { .. }) {
        error.to_string()
    } else {
        format!("{operation}に失敗しました: {error}")
    }
}

fn post_feedback(
    hwnd_raw: usize,
    pending_feedback: &Arc<Mutex<Vec<OpFeedback>>>,
    ok: bool,
    message: String,
) {
    if let Ok(mut guard) = pending_feedback.lock() {
        guard.push(OpFeedback { ok, message });
    }
    unsafe { PostMessageW(hwnd_raw as HWND, WM_OP_FEEDBACK, 0, 0) };
}

#[derive(Debug, PartialEq, Eq, Hash)]
enum HidNotice {
    TransportGone(String),
    Receiver { path: String, index: u8, link_up: bool },
    Feature { path: String, index: u8, feature: u8 },
}

fn hid_notice(event: HidppEvent) -> Option<HidNotice> {
    match event {
        HidppEvent::TransportGone { path } => Some(HidNotice::TransportGone(path)),
        HidppEvent::Notification { path, report } => match report.as_slice() {
            [REPORT_SHORT, index @ 1..=6, 0x40, ..] => {
                Some(HidNotice::Receiver { path, index: *index, link_up: false })
            }
            // HID++ 1.0 connection notification: bit 6 means link not established.
            [REPORT_SHORT, index @ 1..=6, 0x41, _, flags, ..] => {
                Some(HidNotice::Receiver { path, index: *index, link_up: flags & 0x40 == 0 })
            }
            [REPORT_LONG, index, feature, ..] => {
                Some(HidNotice::Feature { path, index: *index, feature: *feature })
            }
            _ => None,
        },
    }
}

impl HidNotice {
    fn concerns_connection(&self, snap: &MouseSnapshot) -> bool {
        let connected = snap.status == ConnectionStatus::Connected;
        match self {
            Self::TransportGone(path) => !connected || *path == snap.transport_path,
            Self::Receiver { path, index, .. } => {
                !connected || (*path == snap.transport_path && *index == snap.device_index)
            }
            Self::Feature { .. } => false,
        }
    }

    fn is_reconnect(&self, before: &MouseSnapshot, after: &MouseSnapshot) -> bool {
        match self {
            Self::Receiver { path, index, link_up: true } => {
                *path == after.transport_path && *index == after.device_index
            }
            Self::TransportGone(path) => *path == before.transport_path && *path == after.transport_path,
            _ => false,
        }
    }

    fn is_feature(&self, snap: &MouseSnapshot, ids: &[u16]) -> bool {
        match self {
            Self::Feature { path, index, feature } => {
                *path == snap.transport_path && *index == snap.device_index
                    && ids.iter().any(|id| snap.features.get(id).is_some_and(|f| f.index == *feature))
            }
            _ => false,
        }
    }
}

struct Recovery {
    started: Instant,
    attempt: usize,
    scope: Option<DpiScope>,
    edit_target: Option<u16>,
    previous_match: bool,
    refresh_profiles: bool,
}

impl Recovery {
    fn new(started: Instant, scope: Option<DpiScope>, edit_target: Option<u16>) -> Self {
        Self { started, attempt: 0, scope, edit_target, previous_match: false, refresh_profiles: false }
    }

    fn delays(&self) -> &'static [u64] {
        if self.edit_target.is_some() { EDIT_CHECKS_MS } else { RECOVERY_CHECKS_MS }
    }

    fn remaining(&self) -> Duration {
        Duration::from_millis(self.delays()[self.attempt]).saturating_sub(self.started.elapsed())
    }
}

fn publish_snapshot(hwnd: usize, shared: &Mutex<MouseSnapshot>, snap: MouseSnapshot) {
    if let Ok(mut state) = shared.lock() {
        *state = snap;
    }
    unsafe { PostMessageW(hwnd as HWND, WM_STATE_UPDATED, 0, 0) };
}

fn set_restore_status(shared: &Mutex<RestoreStatus>, status: RestoreStatus) {
    if let Ok(mut state) = shared.lock() {
        *state = status;
    }
}

fn check_recovery(
    mgr: &mut MouseManager,
    state: &mut Recovery,
    hwnd: usize,
    snapshot: &Mutex<MouseSnapshot>,
) -> Result<bool, String> {
    let final_check = state.attempt + 1 == state.delays().len();
    let mut sample = mgr.read_live_dpi();
    if !final_check && (sample.is_err() || sample.as_ref().is_ok_and(|(_, scope)| scope.is_none())) {
        publish_snapshot(hwnd, snapshot, mgr.scan_and_read());
        sample = mgr.read_live_dpi();
    }
    let (snap, scope) = sample.map_err(|e| e.to_string())?;
    let current = snap.dpi.as_ref().map(|dpi| dpi.current).ok_or("現在の DPI を取得できません")?;
    let initial = onboard_default_dpi(&snap);
    publish_snapshot(hwnd, snapshot, snap);
    let scope = scope.ok_or("マウスまたはプロファイルを識別できません")?;
    if state.scope.as_ref().is_some_and(|previous| *previous != scope) {
        return Ok(true);
    }
    state.scope = Some(scope.clone());
    let target = match state.edit_target {
        Some(dpi) => dpi,
        None => match scope.load().map_err(|e| format!("保存 DPI の読み取りに失敗しました: {e}"))? {
            Some(dpi) => dpi,
            None => return Ok(true),
        },
    };

    let deadline = Duration::from_millis(*state.delays().last().expect("recovery checks"));
    let final_check = final_check || state.started.elapsed() >= deadline;
    match recovery_decision(current, target, state.previous_match, final_check, initial) {
        RecoveryDecision::Wait => {
            state.previous_match = true;
            Ok(false)
        }
        RecoveryDecision::Finish => Ok(true),
        RecoveryDecision::Unstable => {
            Err(format!("DPI の安定を確認できませんでした (期待: {target}, 実際: {current})"))
        }
        RecoveryDecision::Apply => {
            let updated = match mgr.set_scoped_dpi(target, Some(&scope)) {
                Ok(snap) => snap,
                Err(e) => {
                    publish_snapshot(hwnd, snapshot, mgr.scan_and_read());
                    return Err(e.to_string());
                }
            };
            state.previous_match = true;
            publish_snapshot(hwnd, snapshot, updated);
            Ok(false)
        }
    }
}

fn spawn_worker(
    hwnd: HWND,
    snapshot: Arc<Mutex<MouseSnapshot>>,
    pending_feedback: Arc<Mutex<Vec<OpFeedback>>>,
    busy: Arc<AtomicBool>,
    restore_status: Arc<Mutex<RestoreStatus>>,
    rx: Receiver<WorkerCmd>,
    tx: Sender<WorkerCmd>,
) -> JoinHandle<()> {
    let hwnd_raw = hwnd as usize;
    let notices = Arc::new(Mutex::new(HashMap::new()));
    let sink_notices = notices.clone();
    let sink: EventSink = Arc::new(move |event| {
        if let Some(event) = hid_notice(event) {
            if let Ok(mut pending) = sink_notices.lock() {
                let schedule = pending.is_empty();
                pending.insert(event, Instant::now());
                if schedule && unsafe { PostMessageW(hwnd_raw as HWND, WM_HID_EVENT, 0, 0) } == 0 {
                    let _ = tx.send(WorkerCmd::Rescan(ScanReason::Hid, Instant::now()));
                }
            }
        }
    });

    std::thread::Builder::new()
        .name("gpro-worker".into())
        .spawn(move || {
            let mut mgr = MouseManager::new_with_notifications(sink);
            let mut recovery: Option<Recovery> = None;
            let mut startup = Some(WorkerCmd::Rescan(ScanReason::Startup, Instant::now()));
            let mut last_user_dpi_change = None;
            loop {
                let cmd = if let Some(cmd) = startup.take() {
                    Some(cmd)
                } else if let Some(state) = recovery.as_ref() {
                    let remaining = state.remaining();
                    if remaining.is_zero() {
                        None
                    } else {
                        match rx.recv_timeout(remaining) {
                            Ok(cmd) => Some(cmd),
                            Err(RecvTimeoutError::Timeout) => None,
                            Err(RecvTimeoutError::Disconnected) => break,
                        }
                    }
                } else {
                    match rx.recv() {
                        Ok(cmd) => Some(cmd),
                        Err(_) => break,
                    }
                };

                busy.store(true, Ordering::SeqCst);
                let Some(cmd) = cmd else {
                    let state = recovery.as_mut().expect("recovery timer");
                    let result = check_recovery(&mut mgr, state, hwnd_raw, &snapshot);
                    if result.is_err() {
                        state.previous_match = false;
                    }
                    let refresh_profiles = state.refresh_profiles;
                    let next = next_check(state.delays(), state.attempt, state.started.elapsed());
                    match (result, next) {
                        (Ok(true), _) => {
                            recovery = None;
                            set_restore_status(&restore_status, RestoreStatus::Idle);
                            if refresh_profiles {
                                publish_snapshot(hwnd_raw, &snapshot, mgr.scan_and_read());
                            }
                        }
                        (_, Some(attempt)) => state.attempt = attempt,
                        (result, None) => {
                            recovery = None;
                            set_restore_status(&restore_status, RestoreStatus::Failed);
                            let reason = result.err().unwrap_or_else(|| "制限時間内に DPI が安定しませんでした".into());
                            post_feedback(hwnd_raw, &pending_feedback, false, format!("DPI 自動復元失敗: {reason}"));
                        }
                    }
                    busy.store(false, Ordering::SeqCst);
                    continue;
                };
                if matches!(cmd, WorkerCmd::Shutdown) {
                    mgr.clear_transports();
                    break;
                }
                if matches!(cmd, WorkerCmd::SetDpi(_) | WorkerCmd::SaveDpiOnboard { .. } | WorkerCmd::SetProfile(_)
                    | WorkerCmd::SetOnboardMode(_)
                    | WorkerCmd::Cli(cli::Setting::Dpi { .. }, _))
                {
                    recovery = None;
                    set_restore_status(&restore_status, RestoreStatus::Idle);
                }
                match cmd {
                    WorkerCmd::Rescan(mut reason, mut occurred) => {
                        if matches!(reason, ScanReason::Resume | ScanReason::Usb) {
                            mgr.recheck_receiver_notifications();
                        }
                        let before = snapshot.lock().map(|s| s.clone()).unwrap_or_default();
                        if reason == ScanReason::Resume
                            && last_user_dpi_change.is_none_or(|change| occurred > change)
                            && before.status != ConnectionStatus::Disconnected
                        {
                            // Try the cached target first. The receiver and profile reads can
                            // become ready at different times after Windows resumes.
                            let mut state = Recovery::new(occurred, None, None);
                            state.refresh_profiles = true;
                            recovery = Some(state);
                            set_restore_status(&restore_status, RestoreStatus::Checking);
                            busy.store(false, Ordering::SeqCst);
                            continue;
                        }
                        let batch = if reason == ScanReason::Hid {
                            notices.lock().map(|mut pending| std::mem::take(&mut *pending)).unwrap_or_default()
                        } else {
                            HashMap::new()
                        };
                        if let Some(latest) = batch.iter()
                            .filter(|(notice, _)| notice.concerns_connection(&before))
                            .map(|(_, time)| *time)
                            .max()
                        {
                            reason = ScanReason::Receiver;
                            occurred = latest;
                        }
                        let full_scan = reason != ScanReason::Hid
                            || (before.status != ConnectionStatus::Connected && !batch.is_empty())
                            || batch.keys().any(|notice| {
                                notice.is_feature(&before, &[feature::ONBOARD_PROFILES, feature::REPORT_RATE, feature::EXTENDED_REPORT_RATE])
                            });
                        let snap = if full_scan {
                            Some(mgr.scan_and_read())
                        } else if batch.keys().any(|notice| {
                            notice.is_feature(&before, &[feature::ADJUSTABLE_DPI, feature::EXTENDED_DPI])
                        }) {
                            mgr.read_live_dpi().ok().map(|(snap, _)| snap)
                        } else {
                            None
                        };
                        if let Some(snap) = snap {
                            let reconnected = batch.iter().any(|(notice, time)| {
                                last_user_dpi_change.is_none_or(|change| *time > change)
                                    && notice.is_reconnect(&before, &snap)
                            });
                            let scope = DpiScope::from_snapshot(&snap);
                            if recovery.is_none() && DpiScope::from_snapshot(&before) != scope {
                                set_restore_status(&restore_status, RestoreStatus::Idle);
                            }
                            let new_target = scope.as_ref().is_some_and(|scope| {
                                recovery.as_ref().and_then(|state| state.scope.as_ref())
                                    .is_some_and(|old| old != scope)
                            });
                            if last_user_dpi_change.is_none_or(|change| occurred > change)
                                && (snap.status != ConnectionStatus::Disconnected || before.status == ConnectionStatus::Connected)
                                && should_restore(reason, &before, &snap, reconnected)
                                && (recovery.is_none() || reason == ScanReason::Resume || new_target)
                            {
                                recovery = Some(Recovery::new(Instant::now(), scope, None));
                                set_restore_status(&restore_status, RestoreStatus::Checking);
                            }
                            publish_snapshot(hwnd_raw, &snapshot, snap);
                        }
                    }
                    WorkerCmd::Cli(setting, reply) => {
                        publish_snapshot(hwnd_raw, &snapshot, mgr.scan_and_read());
                        let result = match setting {
                            cli::Setting::Dpi { dpi, persistent } => mgr.set_user_dpi(dpi, persistent),
                            cli::Setting::Rate(hz) => mgr.set_report_rate(hz),
                        };
                        let ok = result.is_ok();
                        if ok && matches!(setting, cli::Setting::Dpi { .. }) {
                            last_user_dpi_change = Some(Instant::now());
                        }
                        match result {
                            Ok(snap) => publish_snapshot(hwnd_raw, &snapshot, snap),
                            Err(error) => {
                                publish_snapshot(hwnd_raw, &snapshot, mgr.scan_and_read());
                                post_feedback(hwnd_raw, &pending_feedback, false, operation_error("CLI 設定変更", &error));
                            }
                        }
                        cli::reply(reply, ok);
                    }
                    WorkerCmd::SaveDpiOnboard { scope, dpi, change } => {
                        let res = mgr.save_current_dpi_to_onboard(&scope, dpi, &change);
                        match res {
                            Ok(snap) => {
                                last_user_dpi_change = Some(Instant::now());
                                let saved = scope.save(dpi);
                                publish_snapshot(hwnd_raw, &snapshot, snap);
                                let (ok, message) = match saved {
                                    Err(error) => (
                                        false,
                                        format!("オンボード初期値は {dpi} DPI に変更されましたが、復元 DPI の保存に失敗しました: {error}"),
                                    ),
                                    Ok(()) => (true, format!("現在のDPI ({dpi}) をオンボード初期値に保存しました。")),
                                };
                                post_feedback(hwnd_raw, &pending_feedback, ok, message);
                            }
                            Err(e) => {
                                if matches!(e, crate::hidpp::Error::Partial { .. }) {
                                    last_user_dpi_change = Some(Instant::now());
                                }
                                publish_snapshot(hwnd_raw, &snapshot, mgr.scan_and_read());
                                post_feedback(hwnd_raw, &pending_feedback, false, operation_error("オンボード初期DPIの保存", &e));
                            }
                        }
                    }
                    WorkerCmd::SetDpi(dpi) => {
                        let res = mgr.set_user_dpi(dpi, true);
                        match res {
                            Ok(snap) => {
                                last_user_dpi_change = Some(Instant::now());
                                publish_snapshot(hwnd_raw, &snapshot, snap);
                                post_feedback(
                                    hwnd_raw,
                                    &pending_feedback,
                                    true,
                                    format!("DPIを {dpi} に変更しました（確認済）。"),
                                );
                            }
                            Err(e) => {
                                let snap = mgr.scan_and_read();
                                publish_snapshot(hwnd_raw, &snapshot, snap);
                                post_feedback(
                                    hwnd_raw,
                                    &pending_feedback,
                                    false,
                                    format!("DPI変更に失敗しました: {e}"),
                                );
                            }
                        }
                    }
                    WorkerCmd::SetReportRate(hz) => {
                        let res = mgr.set_report_rate(hz);
                        match res {
                            Ok(snap) => {
                                publish_snapshot(hwnd_raw, &snapshot, snap);
                                post_feedback(
                                    hwnd_raw,
                                    &pending_feedback,
                                    true,
                                    format!("ポーリングレートを {hz} Hz に変更しました（確認済）。"),
                                );
                            }
                            Err(e) => {
                                let snap = mgr.scan_and_read();
                                publish_snapshot(hwnd_raw, &snapshot, snap);
                                post_feedback(
                                    hwnd_raw,
                                    &pending_feedback,
                                    false,
                                    operation_error("ポーリングレート変更", &e),
                                );
                            }
                        }
                    }
                    WorkerCmd::SetProfile(sector) => {
                        let res = mgr.set_active_profile(sector);
                        match res {
                            Ok(snap) => {
                                last_user_dpi_change = Some(Instant::now());
                                let label = snap
                                    .onboard
                                    .as_ref()
                                    .and_then(|o| o.profiles.iter().find(|p| p.sector == sector))
                                    .map(|p| format!("スロット {}", p.slot))
                                    .unwrap_or_else(|| format!("0x{sector:04X}"));
                                publish_snapshot(hwnd_raw, &snapshot, snap);
                                post_feedback(
                                    hwnd_raw,
                                    &pending_feedback,
                                    true,
                                    format!("プロファイルを {label} に切り替えました（確認済）。"),
                                );
                            }
                            Err(e) => {
                                let snap = mgr.scan_and_read();
                                publish_snapshot(hwnd_raw, &snapshot, snap);
                                post_feedback(
                                    hwnd_raw,
                                    &pending_feedback,
                                    false,
                                    format!("プロファイル切替に失敗しました: {e}"),
                                );
                            }
                        }
                    }
                    WorkerCmd::SetOnboardMode(host_mode) => {
                        let res = mgr.set_onboard_mode(host_mode);
                        match res {
                            Ok(snap) => {
                                last_user_dpi_change = Some(Instant::now());
                                publish_snapshot(hwnd_raw, &snapshot, snap);
                                post_feedback(
                                    hwnd_raw,
                                    &pending_feedback,
                                    true,
                                    "オンボードメモリモードに切り替えました（確認済）。".into(),
                                );
                            }
                            Err(e) => {
                                let snap = mgr.scan_and_read();
                                publish_snapshot(hwnd_raw, &snapshot, snap);
                                post_feedback(
                                    hwnd_raw,
                                    &pending_feedback,
                                    false,
                                    format!("モード切替に失敗しました: {e}"),
                                );
                            }
                        }
                    }
                    WorkerCmd::SetSlotEnabled(slot, enabled) => {
                        let res = mgr.set_slot_enabled(slot, enabled);
                        match res {
                            Ok(snap) => {
                                publish_snapshot(hwnd_raw, &snapshot, snap);
                                let st = if enabled { "有効化" } else { "無効化" };
                                post_feedback(
                                    hwnd_raw,
                                    &pending_feedback,
                                    true,
                                    format!("スロット {slot} を{st}しました（確認済）。"),
                                );
                            }
                            Err(e) => {
                                let snap = mgr.scan_and_read();
                                publish_snapshot(hwnd_raw, &snapshot, snap);
                                post_feedback(
                                    hwnd_raw,
                                    &pending_feedback,
                                    false,
                                    operation_error("スロット状態変更", &e),
                                );
                            }
                        }
                    }
                    WorkerCmd::SaveProfile(edit) => {
                        let slot = edit.slot;
                        match mgr.save_profile_edit(edit) {
                            Ok((snap, outcome, preserve)) => {
                                if outcome.reload_attempted {
                                    last_user_dpi_change = Some(Instant::now());
                                    recovery = None;
                                    set_restore_status(&restore_status, RestoreStatus::Idle);
                                }
                                let preference = snap.unit_id.as_deref()
                                    .and_then(|id| DpiScope::new(id, 1, outcome.sector))
                                    .zip(outcome.changed_default_dpi)
                                    .map(|(scope, dpi)| scope.save(dpi))
                                    .transpose();
                                if let Some((scope, dpi)) = DpiScope::from_snapshot(&snap).zip(preserve) {
                                    let mut state = Recovery::new(Instant::now(), Some(scope), Some(dpi));
                                    state.previous_match = snap.dpi.as_ref().is_some_and(|d| d.current == dpi);
                                    recovery = Some(state);
                                    set_restore_status(&restore_status, RestoreStatus::Checking);
                                }
                                publish_snapshot(hwnd_raw, &snapshot, snap);
                                let mut errors = Vec::new();
                                if let Some(error) = outcome.incomplete {
                                    errors.push(error.to_string());
                                }
                                if let Err(error) = preference {
                                    errors.push(format!("保存した初期DPIを復元設定へ記録できませんでした: {error}"));
                                }
                                if errors.is_empty() {
                                    post_feedback(hwnd_raw, &pending_feedback, true, format!("スロット {slot} の設定を保存・検証しました。"));
                                } else {
                                    post_feedback(hwnd_raw, &pending_feedback, false, errors.join("。"));
                                }
                            }
                            Err(e) => {
                                publish_snapshot(hwnd_raw, &snapshot, mgr.scan_and_read());
                                post_feedback(hwnd_raw, &pending_feedback, false, operation_error("プロファイル保存", &e));
                            }
                        }
                    }
                    WorkerCmd::SetRgb(effect) => {
                        let label = effect.label();
                        let res = mgr.set_simple_rgb(effect);
                        match res {
                            Ok(snap) => {
                                publish_snapshot(hwnd_raw, &snapshot, snap);
                                post_feedback(
                                    hwnd_raw,
                                    &pending_feedback,
                                    true,
                                    format!("RGB設定を「{label}」に変更しました。"),
                                );
                            }
                            Err(e) => {
                                let snap = mgr.scan_and_read();
                                publish_snapshot(hwnd_raw, &snapshot, snap);
                                post_feedback(
                                    hwnd_raw,
                                    &pending_feedback,
                                    false,
                                    operation_error("RGB設定の変更", &e),
                                );
                            }
                        }
                    }
                    WorkerCmd::Shutdown => unreachable!(),
                }
                busy.store(false, Ordering::SeqCst);
            }
        })
        .expect("worker thread spawn failed")
}

fn handle_command(hwnd: HWND, cmd_id: usize) {
    match cmd_id {
        ID_REFRESH => {
            with_ctx(|ctx| {
                let _ = ctx
                    .cmd_tx
                    .send(WorkerCmd::Rescan(ScanReason::Manual, Instant::now()));
            });
        }
        ID_SAVE_DPI_ONBOARD => {
            let request = with_ctx(|ctx| {
                let snap = ctx.snapshot.lock().ok()?;
                let profile = active_user_profile(&snap)?;
                let dpi = snap.dpi.as_ref()?.current;
                let scope = DpiScope::from_snapshot(&snap)?;
                let change = DefaultDpiChange::new(profile.dpi_levels, profile.default_dpi_index, dpi).ok()?;
                Some((ctx.cmd_tx.clone(), scope, dpi, change))
            }).flatten();
            if let Some((tx, scope, dpi, change)) = request {
                if confirm_default_dpi_change(hwnd, dpi, &change) {
                    let _ = tx.send(WorkerCmd::SaveDpiOnboard { scope, dpi, change });
                }
            }
        }
        ID_MODE_ONBOARD => {
            with_ctx(|ctx| {
                let _ = ctx.cmd_tx.send(WorkerCmd::SetOnboardMode(false));
            });
        }
        ID_OPEN_EDITOR => {
            let params = with_ctx(|ctx| {
                let snap = ctx.snapshot.lock().map(|s| s.clone()).unwrap_or_default();
                let ob = snap.onboard?;
                let supported = snap.dpi.map(|d| d.supported).unwrap_or_default();
                Some((ob, supported, ctx.cmd_tx.clone()))
            }).flatten();
            if let Some((ob, supported, tx)) = params {
                editor_ui::open_editor(&ob, supported, None, Box::new(move |edit| {
                    let _ = tx.send(WorkerCmd::SaveProfile(edit));
                }));
            }
        }
        ID_AUTOSTART => {
            let current = autostart::is_enabled().unwrap_or(false);
            let target = !current;
            let hicon = with_ctx(|ctx| ctx.hicon);
            if let Some(hicon) = hicon {
                match autostart::set_enabled(target) {
                    Ok(()) => {
                        let msg = if target {
                            "Windows起動時の自動実行を有効にしました。"
                        } else {
                            "Windows起動時の自動実行を無効にしました。"
                        };
                        show_balloon(hwnd, hicon, "GProTray", msg, false);
                    }
                    Err(e) => {
                        show_balloon(hwnd, hicon, "GProTray エラー", &e, true);
                    }
                }
            }
        }
        ID_QUIT => {
            unsafe { DestroyWindow(hwnd) };
        }
        id if (ID_DPI_BASE..ID_RATE_BASE).contains(&id) => {
            let idx = id - ID_DPI_BASE;
            with_ctx(|ctx| {
                if let Some(&dpi) = ctx.selections.dpis.get(idx) {
                    let _ = ctx.cmd_tx.send(WorkerCmd::SetDpi(dpi));
                }
            });
        }
        id if (ID_RATE_BASE..ID_PROFILE_BASE).contains(&id) => {
            let idx = id - ID_RATE_BASE;
            with_ctx(|ctx| {
                if let Some(&hz) = ctx.selections.rates.get(idx) {
                    let _ = ctx.cmd_tx.send(WorkerCmd::SetReportRate(hz));
                }
            });
        }
        id if (ID_PROFILE_BASE..ID_SLOT_TOGGLE_BASE).contains(&id) => {
            let idx = id - ID_PROFILE_BASE;
            with_ctx(|ctx| {
                if let Some(&sector) = ctx.selections.sectors.get(idx) {
                    let _ = ctx.cmd_tx.send(WorkerCmd::SetProfile(sector));
                }
            });
        }
        id if (ID_SLOT_TOGGLE_BASE..ID_RGB_BASE).contains(&id) => {
            let idx = id - ID_SLOT_TOGGLE_BASE;
            with_ctx(|ctx| {
                if let Some(&(slot, enable)) = ctx.selections.slot_toggles.get(idx) {
                    let _ = ctx.cmd_tx.send(WorkerCmd::SetSlotEnabled(slot, enable));
                }
            });
        }
        id if id >= ID_RGB_BASE => {
            let idx = id - ID_RGB_BASE;
            if let Some((_, eff)) = RGB_PRESETS.get(idx) {
                with_ctx(|ctx| {
                    let _ = ctx.cmd_tx.send(WorkerCmd::SetRgb(*eff));
                });
            }
        }
        _ => {}
    }
}

fn queue_scan(reason: ScanReason, occurred: Instant) {
    with_ctx(|ctx| {
        let _ = ctx.cmd_tx.send(WorkerCmd::Rescan(reason, occurred));
    });
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let taskbar_recreated = with_ctx(|ctx| {
        (ctx.taskbar_created_msg != 0 && msg == ctx.taskbar_created_msg)
            .then(|| (ctx.hicon, ctx.snapshot.lock().map(|s| s.clone()).unwrap_or_default()))
    })
    .flatten();
    if let Some((hicon, snap)) = taskbar_recreated {
        add_or_update_tray(hwnd, hicon, true, &snap);
        return 0;
    }

    let cli_request = with_ctx(|ctx| {
        (ctx.cli_setting_msg != 0 && msg == ctx.cli_setting_msg).then(|| {
            match (u32::try_from(wparam), cli::Setting::decode(lparam as usize)) {
                (Ok(thread_id), Some(setting)) if thread_id != 0 => {
                    ctx.cmd_tx.send(WorkerCmd::Cli(setting, thread_id)).is_ok()
                }
                _ => false,
            }
        })
    }).flatten();
    if let Some(accepted) = cli_request {
        return isize::from(accepted);
    }

    match msg {
        WM_CREATE => 0,
        WM_TRAY_CALLBACK => {
            let ev = (lparam as u32) & 0xFFFF;
            if ev == WM_CONTEXTMENU || ev == NIN_SELECT {
                let (snap, is_busy, restore) = with_ctx(|ctx| {
                    let s = ctx.snapshot.lock().map(|s| s.clone()).unwrap_or_default();
                    let b = ctx.busy.load(Ordering::SeqCst);
                    let label = ctx.restore_status.lock().map(|status| restore_label(&s, &status)).unwrap_or_default();
                    (s, b, label)
                })
                .unwrap_or_default();
                let (sel, cmd_id) = show_context_menu(hwnd, &snap, is_busy, &restore);
                with_ctx(|ctx| {
                    ctx.selections = sel;
                    if cmd_id == 0 && !is_busy && snap.status == ConnectionStatus::Sleeping {
                        let _ = ctx
                            .cmd_tx
                            .send(WorkerCmd::Rescan(ScanReason::Manual, Instant::now()));
                    }
                });
                if cmd_id > 0 {
                    handle_command(hwnd, cmd_id);
                }
            }
            0
        }
        WM_COMMAND => {
            handle_command(hwnd, wparam & 0xFFFF);
            0
        }
        WM_STATE_UPDATED => {
            let update = with_ctx(|ctx| {
                let snap = ctx.snapshot.lock().map(|s| s.clone()).unwrap_or_default();
                (ctx.hicon, snap)
            });
            if let Some((hicon, snap)) = update {
                add_or_update_tray(hwnd, hicon, false, &snap);
            }
            0
        }
        WM_OP_FEEDBACK => {
            let feedback = with_ctx(|ctx| {
                ctx.pending_feedback
                    .lock()
                    .ok()
                    .map(|mut g| (ctx.hicon, std::mem::take(&mut *g)))
            })
            .flatten();
            if let Some((hicon, feedback)) = feedback {
                for fb in feedback {
                    let title = if fb.ok { "GProTray" } else { "GProTray エラー" };
                    show_balloon(hwnd, hicon, title, &fb.message, !fb.ok);
                }
            }
            0
        }
        WM_HID_EVENT => {
            if SetTimer(hwnd, TIMER_HID_RESCAN, 450, None) == 0 {
                queue_scan(ScanReason::Hid, Instant::now());
            }
            0
        }
        WM_DEVICECHANGE => {
            let ev = wparam as u32;
            if ev == DBT_DEVICEARRIVAL || ev == DBT_DEVICEREMOVECOMPLETE {
                let occurred = Instant::now();
                let pending = with_ctx(|ctx| ctx.usb_event.replace(occurred).is_some()).unwrap_or(false);
                if !pending && SetTimer(hwnd, TIMER_USB_RESCAN, 600, None) == 0 {
                    with_ctx(|ctx| ctx.usb_event.take());
                    queue_scan(ScanReason::Usb, occurred);
                }
            }
            0
        }
        WM_POWERBROADCAST => {
            let ev = wparam as u32;
            if ev == PBT_APMRESUMEAUTOMATIC || ev == PBT_APMRESUMESUSPEND {
                let occurred = Instant::now();
                let pending = with_ctx(|ctx| ctx.wake_event.replace(occurred).is_some()).unwrap_or(false);
                if !pending && SetTimer(hwnd, TIMER_WAKE_RESCAN, 100, None) == 0 {
                    with_ctx(|ctx| ctx.wake_event.take());
                    queue_scan(ScanReason::Resume, occurred);
                }
            }
            0
        }
        WM_TIMER => {
            let (reason, occurred) = match wparam {
                TIMER_HID_RESCAN => (ScanReason::Hid, Some(Instant::now())),
                TIMER_USB_RESCAN => (ScanReason::Usb, with_ctx(|ctx| ctx.usb_event.take()).flatten()),
                TIMER_WAKE_RESCAN => (ScanReason::Resume, with_ctx(|ctx| ctx.wake_event.take()).flatten()),
                _ => return DefWindowProcW(hwnd, msg, wparam, lparam),
            };
            KillTimer(hwnd, wparam);
            if let Some(occurred) = occurred {
                queue_scan(reason, occurred);
            }
            0
        }
        WM_DESTROY => {
            KillTimer(hwnd, TIMER_HID_RESCAN);
            KillTimer(hwnd, TIMER_USB_RESCAN);
            KillTimer(hwnd, TIMER_WAKE_RESCAN);
            if let Some(lock) = CTX.get() {
                if let Ok(mut guard) = lock.lock() {
                    if let Some(mut ctx) = guard.take() {
                        let _ = ctx.cmd_tx.send(WorkerCmd::Shutdown);
                        if let Some(jh) = ctx.worker.take() {
                            let _ = jh.join();
                        }
                        if !ctx.hdev_notify.is_null() {
                            UnregisterDeviceNotification(ctx.hdev_notify);
                        }
                        let mut nid = make_nid(hwnd, ctx.hicon, "");
                        Shell_NotifyIconW(NIM_DELETE, &mut nid);
                        if !ctx.hicon.is_null() {
                            DestroyIcon(ctx.hicon);
                        }
                    }
                }
            }
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

pub fn run() -> i32 {
    let hinst = unsafe { GetModuleHandleW(null()) };
    let class_name = str_to_utf16_z(cli::WINDOW_CLASS);

    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: 0,
        lpfnWndProc: Some(wnd_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinst,
        hIcon: null_mut(),
        hCursor: null_mut(),
        hbrBackground: null_mut(),
        lpszMenuName: null(),
        lpszClassName: class_name.as_ptr(),
        hIconSm: null_mut(),
    };

    if unsafe { RegisterClassExW(&wc) } == 0 {
        return 1;
    }

    let win_title = str_to_utf16_z("GProTray");
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            win_title.as_ptr(),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            0,
            0,
            null_mut(),
            null_mut(),
            hinst,
            null(),
        )
    };
    if hwnd.is_null() {
        return 1;
    }

    let filter = DEV_BROADCAST_DEVICEINTERFACE_W {
        dbcc_size: std::mem::size_of::<DEV_BROADCAST_DEVICEINTERFACE_W>() as u32,
        dbcc_devicetype: DBT_DEVTYP_DEVICEINTERFACE,
        dbcc_reserved: 0,
        dbcc_classguid: GUID_DEVINTERFACE_HID,
        dbcc_name: [0],
    };
    let hdev_notify = unsafe {
        RegisterDeviceNotificationW(
            hwnd,
            &filter as *const _ as *const _,
            DEVICE_NOTIFY_WINDOW_HANDLE,
        )
    };

    let taskbar_msg_name = str_to_utf16_z("TaskbarCreated");
    let taskbar_created_msg = unsafe { RegisterWindowMessageW(taskbar_msg_name.as_ptr()) };

    let hicon = create_tray_icon();
    let snapshot = Arc::new(Mutex::new(MouseSnapshot::default()));
    let pending_feedback = Arc::new(Mutex::new(Vec::new()));
    let busy = Arc::new(AtomicBool::new(false));
    let restore_status = Arc::new(Mutex::new(RestoreStatus::Idle));
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let worker = spawn_worker(
        hwnd,
        snapshot.clone(),
        pending_feedback.clone(),
        busy.clone(),
        restore_status.clone(),
        cmd_rx,
        cmd_tx.clone(),
    );

    let ctx = AppContext {
        _hwnd: hwnd,
        hicon,
        hdev_notify,
        taskbar_created_msg,
        cli_setting_msg: cli::setting_message(),
        usb_event: None,
        wake_event: None,
        snapshot: snapshot.clone(),
        selections: MenuSelections::default(),
        pending_feedback,
        busy,
        restore_status,
        cmd_tx,
        worker: Some(worker),
    };
    let _ = CTX.set(Mutex::new(Some(ctx)));

    let init_snap = snapshot.lock().map(|s| s.clone()).unwrap_or_default();
    add_or_update_tray(hwnd, hicon, true, &init_snap);

    let mut msg: MSG = unsafe { std::mem::zeroed() };
    loop {
        let ret = unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) };
        if ret <= 0 {
            break;
        }
        if editor_ui::is_dialog_message(&mut msg) {
            continue;
        }
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    0
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_link_up_for_the_selected_mouse_can_signal_reconnection() {
        let selected = MouseSnapshot {
            status: ConnectionStatus::Connected,
            transport_path: "receiver".into(),
            device_index: 2,
            ..Default::default()
        };
        let notice = |slot, flags| hid_notice(HidppEvent::Notification {
            path: "receiver".into(),
            report: vec![REPORT_SHORT, slot, 0x41, 0, flags, 0, 0],
        }).unwrap();
        assert!(notice(2, 0).is_reconnect(&selected, &selected));
        assert!(!notice(2, 0x40).is_reconnect(&selected, &selected));
        assert!(!notice(1, 0).concerns_connection(&selected));
        assert!(HidNotice::TransportGone("receiver".into()).concerns_connection(&selected));
        assert!(!HidNotice::TransportGone("other".into()).concerns_connection(&selected));
    }
}
