//! Scoped DPI preferences and the bounded recovery policy.

use std::io;
use std::path::PathBuf;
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

    fn path(&self) -> PathBuf {
        let base = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| ".".into());
        base.join("GProTray")
            .join("preferred_dpi")
            .join(format!("{}-{:04x}.txt", self.unit_id, self.sector))
    }

    pub fn load(&self) -> io::Result<Option<u16>> {
        match std::fs::read_to_string(self.path()) {
            Ok(value) => value
                .trim()
                .parse::<u16>()
                .ok()
                .filter(|&dpi| dpi != 0)
                .map(Some)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "保存 DPI が不正です")),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    pub fn save(&self, dpi: u16) -> io::Result<()> {
        let path = self.path();
        std::fs::create_dir_all(path.parent().expect("preference directory"))?;
        let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
        std::fs::write(&temporary, dpi.to_string())?;
        std::fs::rename(temporary, path)
    }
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
