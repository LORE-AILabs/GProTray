//! Scoped DPI preferences and the bounded recovery policy.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::mouse::{ConnectionStatus, MouseSnapshot};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DpiScope {
    unit_id: String,
    sector: u16,
}

impl DpiScope {
    pub fn from_snapshot(snap: &MouseSnapshot) -> Option<Self> {
        let onboard = snap.onboard.as_ref()?;
        Self::new(
            snap.unit_id.as_deref()?,
            onboard.mode,
            onboard.active_sector,
        )
    }

    pub fn new(unit_id: &str, mode: u8, sector: u16) -> Option<Self> {
        if unit_id.len() != 8
            || !unit_id.bytes().all(|b| b.is_ascii_hexdigit())
            || unit_id == "00000000"
            || unit_id.eq_ignore_ascii_case("ffffffff")
        {
            return None;
        }
        let sector = match mode {
            1 if sector != 0 && sector != u16::MAX => sector,
            2 => 0,
            _ => return None,
        };
        Some(Self {
            unit_id: unit_id.to_ascii_lowercase(),
            sector,
        })
    }

    fn path(&self) -> io::Result<PathBuf> {
        Ok(settings_directory()?.join("preferred_dpi")
            .join(format!("{}-{:04x}.txt", self.unit_id, self.sector)))
    }

    pub fn load(&self) -> io::Result<Option<u16>> {
        load_preference(&self.path()?)
    }

    pub fn save(&self, dpi: u16) -> io::Result<()> {
        save_preference(&self.path()?, dpi)
    }
}

pub fn settings_directory() -> io::Result<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .map(|p| p.join("GProTray"))
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "LOCALAPPDATA の絶対パスを取得できません"))
}

const MAX_PREFERENCE_BYTES: u64 = 64;
static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

fn load_preference(path: &Path) -> io::Result<Option<u16>> {
    match File::open(path) {
        Ok(file) => {
            let mut value = String::new();
            file.take(MAX_PREFERENCE_BYTES + 1).read_to_string(&mut value)?;
            (value.len() as u64 <= MAX_PREFERENCE_BYTES)
                .then(|| value.trim().parse::<u16>().ok())
                .flatten()
                .filter(|&dpi| dpi != 0)
                .map(Some)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "保存 DPI が不正です"))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

fn save_preference(path: &Path, dpi: u16) -> io::Result<()> {
    if dpi == 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "保存 DPI が不正です"));
    }
    fs::create_dir_all(path.parent().expect("preference directory"))?;
    let (mut file, temporary) = loop {
        let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let temporary = path.with_extension(format!("{}-{sequence}.tmp", std::process::id()));
        match OpenOptions::new().write(true).create_new(true).open(&temporary) {
            Ok(file) => break (file, temporary),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
    };
    let written = file.write_all(dpi.to_string().as_bytes()).and_then(|()| file.sync_all());
    drop(file);
    let result = written.and_then(|()| fs::rename(&temporary, path));
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanReason {
    Startup,
    Resume,
    Receiver,
    Usb,
    Hid,
    Manual,
}

pub fn should_restore(
    reason: ScanReason,
    before: &MouseSnapshot,
    after: &MouseSnapshot,
    receiver_reconnected: bool,
) -> bool {
    match reason {
        ScanReason::Startup | ScanReason::Resume => true,
        ScanReason::Receiver | ScanReason::Usb => {
            after.status == ConnectionStatus::Connected
                && (receiver_reconnected
                    || before.status != ConnectionStatus::Connected
                    || before.transport_path != after.transport_path
                    || before.device_index != after.device_index
                    || matches!((&before.unit_id, &after.unit_id), (Some(a), Some(b)) if a != b))
        }
        ScanReason::Hid | ScanReason::Manual => false,
    }
}

pub const RECOVERY_CHECKS_MS: &[u64] = &[500, 1500, 3000, 5000, 10_000, 11_000];
pub const EDIT_CHECKS_MS: &[u64] = &[500, 1500, 2500];

#[derive(Debug, PartialEq, Eq)]
pub enum RecoveryDecision {
    Wait,
    Apply,
    Finish,
    Unstable,
}

pub fn recovery_decision(
    current: u16,
    target: u16,
    previous_match: bool,
    final_check: bool,
    reset_default: Option<u16>,
) -> RecoveryDecision {
    use RecoveryDecision::*;
    if current == target {
        return match (final_check, previous_match) {
            (false, _) => Wait,
            (true, true) => Finish,
            (true, false) => Unstable,
        };
    }
    // Once restored, a different non-default stage can be an intentional button change.
    if previous_match && reset_default.is_some_and(|dpi| dpi != current) {
        return Finish;
    }
    if final_check {
        Unstable
    } else {
        Apply
    }
}

pub fn next_check(delays: &[u64], attempted: usize, elapsed: Duration) -> Option<usize> {
    let remaining = delays.get(attempted + 1..)?;
    let next = remaining
        .iter()
        .position(|&ms| Duration::from_millis(ms) > elapsed);
    next.map(|index| attempted + 1 + index)
        .or_else(|| (!remaining.is_empty()).then_some(delays.len() - 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preferences_follow_the_unit_across_transports_but_separate_profiles_and_host_mode() {
        let first = DpiScope::new("abcd1234", 1, 1).unwrap();
        assert_eq!(Some(&first), DpiScope::new("ABCD1234", 1, 1).as_ref());
        assert_ne!(Some(&first), DpiScope::new("abcd1234", 1, 2).as_ref());
        assert_ne!(Some(&first), DpiScope::new("abcd1235", 1, 1).as_ref());
        assert_ne!(Some(&first), DpiScope::new("abcd1234", 2, 1).as_ref());
        assert_eq!(DpiScope::new("abcd1234", 2, 1), DpiScope::new("abcd1234", 2, 0));
        assert_eq!(DpiScope::new("00000000", 1, 1), None);
        assert_eq!(DpiScope::new("abcd1234", 1, 0), None);
    }

    #[test]
    fn preferences_replace_an_existing_value_and_reject_oversized_input() {
        let base = std::env::temp_dir().join(format!(
            "gprotray-dpi-{}-{}", std::process::id(), TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        let path = base.join("dpi.txt");
        assert_eq!(load_preference(&path).unwrap(), None);
        save_preference(&path, 800).unwrap();
        save_preference(&path, 1600).unwrap();
        assert_eq!(load_preference(&path).unwrap(), Some(1600));
        assert!(save_preference(&path, 0).is_err());
        assert_eq!(load_preference(&path).unwrap(), Some(1600));

        fs::write(&path, format!("800{}", " ".repeat(MAX_PREFERENCE_BYTES as usize))).unwrap();
        assert_eq!(load_preference(&path).unwrap_err().kind(), io::ErrorKind::InvalidData);
        let destination = base.join("directory.txt");
        fs::create_dir(&destination).unwrap();
        assert!(save_preference(&destination, 1200).is_err());
        assert_eq!(fs::read_dir(&base).unwrap().count(), 2);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn ordinary_refresh_does_not_reapply_saved_dpi() {
        let connected = MouseSnapshot {
            status: ConnectionStatus::Connected,
            transport_path: "receiver".into(),
            ..Default::default()
        };
        let offline = MouseSnapshot::default();
        assert!(should_restore(ScanReason::Startup, &offline, &offline, false));
        assert!(should_restore(ScanReason::Resume, &connected, &offline, false));
        assert!(should_restore(ScanReason::Usb, &offline, &connected, false));
        assert!(!should_restore(ScanReason::Usb, &connected, &connected, false));
        assert!(should_restore(ScanReason::Receiver, &connected, &connected, true));
        assert!(!should_restore(ScanReason::Hid, &connected, &connected, false));
        assert!(!should_restore(ScanReason::Manual, &offline, &connected, false));
    }

    #[test]
    fn retries_are_bounded_and_require_independent_readback() {
        assert_eq!(next_check(RECOVERY_CHECKS_MS, 0, Duration::from_secs(4)), Some(3));
        assert_eq!(next_check(RECOVERY_CHECKS_MS, 4, Duration::from_secs(12)), Some(5));
        assert_eq!(next_check(RECOVERY_CHECKS_MS, 5, Duration::from_secs(12)), None);
        use RecoveryDecision::*;
        assert_eq!(recovery_decision(1600, 1600, false, false, Some(800)), Wait);
        assert_eq!(recovery_decision(800, 1600, true, false, Some(800)), Apply);
        assert_eq!(recovery_decision(1600, 1600, true, true, Some(800)), Finish);
        assert_eq!(recovery_decision(1200, 1600, true, false, Some(800)), Finish);
        assert_eq!(recovery_decision(800, 1600, true, true, Some(800)), Unstable);
        assert_eq!(recovery_decision(1600, 1600, false, true, Some(800)), Unstable);
    }
}
