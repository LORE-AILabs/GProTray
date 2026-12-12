#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod autostart;
mod cli;
mod dpi_restore;
mod editor_ui;
mod hidpp;
mod icon_data;
mod mouse;
mod onboard;
mod tray;
mod win_hid;

use std::sync::Arc;

use windows_sys::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
use windows_sys::Win32::System::ProcessStatus::{
    GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

use mouse::{ConnectionStatus, MouseManager};
use cli::{HidOwner, Setting};

fn print_memory_stats() {
    unsafe {
        let mut pmc: PROCESS_MEMORY_COUNTERS_EX = std::mem::zeroed();
        pmc.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        if GetProcessMemoryInfo(
            GetCurrentProcess(),
            &mut pmc as *mut _ as *mut _,
            pmc.cb,
        ) != 0
        {
            let ws_mb = pmc.WorkingSetSize as f64 / (1024.0 * 1024.0);
            let priv_mb = pmc.PrivateUsage as f64 / (1024.0 * 1024.0);
            println!(
                "Memory: WorkingSet={:.2} MB ({} bytes), PrivateBytes={:.2} MB ({} bytes)",
                ws_mb, pmc.WorkingSetSize, priv_mb, pmc.PrivateUsage
            );
        }
    }
}

fn run_probe() -> i32 {
    unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
    let mut mgr = MouseManager::new(Arc::new(|_| {}));
    let snap = mgr.scan(onboard::ProfileRead::Full);

    println!("=== GProTray Read-Only Probe ===");
    println!("Status: {:?}", snap.status);
    println!("Device Name: {}", snap.name);
    if let Some(fw_name) = &snap.firmware_name {
        println!("Firmware Name (0x0005): {fw_name}");
    }
    if snap.receiver_vid != 0 {
        println!(
            "Receiver/USB: VID={:04X} PID={:04X} ({}) dev_idx={:#04x}",
            snap.receiver_vid, snap.receiver_pid, snap.receiver_product, snap.device_index
        );
    }
    if let Some(uid) = &snap.unit_id {
        println!("Unit ID: {uid}");
    }
    if !snap.model_ids.is_empty() {
        let hexes: Vec<String> = snap.model_ids.iter().map(|id| format!("0x{id:04X}")).collect();
        println!("Model IDs: {}", hexes.join(", "));
    }
    if let Some(fw) = &snap.firmware_version {
        println!("Firmware: {fw}");
    }
    if let Some((maj, min)) = snap.protocol {
        println!("HID++ Protocol: {maj}.{min}");
    }
    println!("Features discovered: {}", snap.features.len());
    for f in snap.features.values() {
        println!(
            "  0x{:04X} (idx={:2}, flags=0x{:02X}, ver={})",
            f.id, f.index, f.flags, f.version
        );
    }
    if let Some(dpi) = &snap.dpi {
        println!(
            "DPI (0x{:04X}): current={}, default={:?}, range={}..={} ({} steps)",
            dpi.feature_id,
            dpi.current,
            dpi.default,
            dpi.min,
            dpi.max,
            dpi.supported.len()
        );
    }
    if let Some(rate) = &snap.report_rate {
        println!(
            "Report Rate (0x{:04X}): current={} Hz, supported={:?}",
            rate.feature_id, rate.current_hz, rate.supported_hz
        );
    }
    if let Some(ob) = &snap.onboard {
        println!(
            "Onboard Profiles (0x8100): mode={} ({}), active_sector=0x{:04X}, active_dpi_idx={:?}, directory_status={:?}",
            ob.mode,
            if ob.is_host_mode() { "Host" } else { "Onboard" },
            ob.active_sector,
            ob.active_dpi_index,
            ob.directory_status
        );
        println!(
            "  Info: fmt={}, profiles={}, rom={}, buttons={}, sectors={}, sector_size={}",
            ob.info.profile_format,
            ob.info.profile_count,
            ob.info.rom_profile_count,
            ob.info.button_count,
            ob.info.sector_count,
            ob.info.sector_size
        );
        for p in &ob.profiles {
            println!(
                "  {} slot={} sector=0x{:04X} enabled={} read_status={:?} name={:?} rate={:?}Hz default_dpi_idx={} dpis={:?}",
                if p.rom { "ROM " } else { "USER" },
                p.slot,
                p.sector,
                p.enabled,
                p.read_status,
                p.name,
                p.report_rate_hz,
                p.default_dpi_index,
                p.dpi_levels
            );
        }
    }
    println!("Autostart enabled: {:?}", autostart::is_enabled());
    for w in snap.warnings.iter().chain(&snap.receiver_notification_warning) {
        println!("Warning: {w}");
    }
    print_memory_stats();

    if snap.status == ConnectionStatus::Disconnected {
        1
    } else {
        0
    }
}

fn checked_readback(requested: u32, actual: Option<u32>) -> Result<u32, String> {
    match actual {
        Some(value) if value == requested => Ok(value),
        Some(value) => Err(format!("読み戻し値が一致しません (期待: {requested}, 実際: {value})")),
        None => Err(format!("変更後の値を取得できませんでした (期待: {requested})")),
    }
}

fn run_cli_setting(setting: Setting) -> i32 {
    let requested = match setting {
        Setting::Dpi { dpi, .. } => u32::from(dpi),
        Setting::Rate(hz) => hz,
    };
    let result = match HidOwner::acquire() {
        Ok(Some(_owner)) => {
            let mut mgr = MouseManager::new(Arc::new(|_| {}));
            mgr.scan_and_read();
            let actual = match setting {
                Setting::Dpi { dpi, persistent } => mgr.set_user_dpi(dpi, persistent, None)
                    .map(|snap| snap.dpi.map(|d| u32::from(d.current))),
                Setting::Rate(hz) => mgr.set_report_rate(hz, None)
                    .map(|snap| snap.report_rate.map(|rate| rate.current_hz)),
            };
            actual.map_err(|error| error.to_string())
                .and_then(|actual| checked_readback(requested, actual)).map(Some)
        }
        // The tray acknowledges a forwarded command after verifying the device.
        Ok(None) => cli::forward(setting).map(|ok| ok.then_some(requested)).map_err(str::to_string),
        Err(error) => Err(error.to_string()),
    };
    match result {
        Ok(Some(actual)) => {
            match setting {
                Setting::Dpi { dpi, persistent } => {
                    println!("DPI set & verified: target={dpi}, readback=Some({actual})");
                    if persistent {
                        println!("DPI saved for the current mouse and profile.");
                    }
                }
                Setting::Rate(hz) => println!("Report rate set & verified: target={hz} Hz, readback=Some({actual}) Hz"),
            }
            0
        }
        Ok(None) => {
            eprintln!("常駐アプリで設定変更に失敗しました。トレイ通知を確認してください。");
            1
        }
        Err(error) => {
            eprintln!("設定変更に失敗しました: {error}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::checked_readback;

    #[test]
    fn cli_success_requires_a_matching_final_snapshot() {
        assert_eq!(checked_readback(800, Some(800)), Ok(800));
        assert!(checked_readback(800, Some(400)).is_err());
        assert!(checked_readback(800, None).is_err());
    }
}

fn run() -> i32 {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--probe") {
        return match HidOwner::acquire() {
            Ok(Some(_owner)) => run_probe(),
            Ok(None) => {
                unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
                eprintln!("--probe を実行するには常駐アプリを終了してください。");
                1
            }
            Err(error) => {
                unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
                eprintln!("{error}");
                1
            }
        };
    }
    if let Some(pos) = args.iter().position(|a| a == "--set-dpi" || a == "--set-dpi-persistent") {
        unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
        let value = args.get(pos + 1).and_then(|s| s.parse::<u16>().ok()).filter(|&dpi| dpi != 0);
        return match value {
            Some(dpi) => run_cli_setting(Setting::Dpi { dpi, persistent: args[pos] == "--set-dpi-persistent" }),
            None => {
                eprintln!("Usage: gpro-tray [--set-dpi | --set-dpi-persistent] <DPI>");
                2
            }
        };
    }
    if let Some(pos) = args.iter().position(|a| a == "--set-rate") {
        unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
        return match args.get(pos + 1).and_then(|s| s.parse::<u32>().ok()) {
            Some(hz) => run_cli_setting(Setting::Rate(hz)),
            None => {
                eprintln!("Usage: gpro-tray --set-rate <HZ>");
                2
            }
        };
    }
    match HidOwner::acquire() {
        Ok(Some(_owner)) => tray::run(),
        Ok(None) => 0,
        Err(_) => 1,
    }
}

fn main() {
    std::process::exit(run());
}
