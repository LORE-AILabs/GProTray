//! HID++ 1.0 / 2.0 transport over Windows HID collections (`0xFF00`).
//!
//! Uses a distinct software ID (`SW_ID = 0x0E`) so replies to WirelessBattery (`0x0D`)
//! or other tools are ignored without interference, and unsolicited notifications
//! (`SW_ID = 0` or HID++ 1.0 sub-ID < `0x80`) are forwarded to the event loop.

use std::cell::RefCell;
use std::collections::HashSet;
use std::fmt;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::win_hid::{HidHandle, HidInterfaceInfo, ReportWriter, WinEvent};

pub const HIDPP_USAGE_PAGE: u16 = 0xFF00;
pub const HIDPP_SHORT_USAGE: u16 = 0x0001;
pub const HIDPP_LONG_USAGE: u16 = 0x0002;

pub const DIRECT_INDEX: u8 = 0xFF;

pub const REPORT_SHORT: u8 = 0x10;
pub const REPORT_LONG: u8 = 0x11;
pub const SHORT_LEN: usize = 7;
pub const LONG_LEN: usize = 20;
pub const PAYLOAD_LEN: usize = LONG_LEN - 4;

/// Distinct from WirelessBattery (0x0D), G-Hubick (0x0B), omm-rust (0x0A), LogiPro (0x01).
pub const SW_ID: u8 = 0x0E;
static PING_TOKEN: AtomicU8 = AtomicU8::new(0xA5);

#[derive(Debug)]
#[allow(dead_code)]
pub enum Error {
    Io(io::Error),
    Timeout,
    Disconnected,
    ReadInterrupted,
    Hidpp20(u8, &'static str),
    Hidpp10(u8),
    Unsupported(u16),
    Other(String),
    Partial { completed: String, error: Box<Error> },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "HID I/Oエラー: {e}"),
            Error::Timeout => write!(f, "デバイスからの応答がタイムアウトしました"),
            Error::ReadInterrupted => write!(f, "読取を中断しました (終了要求または読取上限)"),
            Error::Disconnected => write!(f, "デバイスが切断されました"),
            Error::Hidpp20(code, name) => write!(f, "HID++ 2.0エラー: {name} ({code:#04x})"),
            Error::Hidpp10(code) => write!(f, "HID++ 1.0エラー ({code:#04x})"),
            Error::Unsupported(feat) => write!(f, "未対応の機能 (Feature {feat:#06x})"),
            Error::Other(msg) => write!(f, "{msg}"),
            Error::Partial { completed, error } => write!(f, "{completed}。{error}"),
        }
    }
}

impl Error {
    pub fn after(self, completed: impl Into<String>) -> Self {
        Self::Partial { completed: completed.into(), error: Box::new(self) }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

fn hidpp20_error_name(code: u8) -> &'static str {
    match code {
        0x01 => "unknown error",
        0x02 => "invalid argument",
        0x03 => "value out of range",
        0x04 => "hardware error",
        0x05 => "internal error",
        0x06 => "invalid feature index",
        0x07 => "invalid function",
        0x08 => "device busy",
        0x09 => "unsupported",
        _ => "unrecognized error",
    }
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub enum HidppEvent {
    Notification { path: String, report: Vec<u8> },
    TransportGone { path: String },
}

pub type EventSink = Arc<dyn Fn(HidppEvent) + Send + Sync>;

#[derive(Clone, Copy)]
enum ReplyPayload {
    Hidpp20(usize),
    Long,
    Register,
}

#[derive(Clone, Copy)]
struct ExpectedReply {
    key: [u8; 3],
    payload: ReplyPayload,
    // Some read-only requests can distinguish late successes using an echoed byte.
    echo: Option<(usize, u8)>,
}

#[derive(Default)]
struct ReplySlot {
    expected: Option<ExpectedReply>,
    reply: Option<Result<Vec<u8>>>,
    timed_out: HashSet<[u8; 3]>,
    timed_out_registers: HashSet<([u8; 3], u8)>,
    probe_timeouts: u8,
    reopen_after: Option<Instant>,
}

impl ReplySlot {
    fn start(&mut self, expected: ExpectedReply) -> Result<()> {
        if self.timed_out.contains(&expected.key)
            || expected.echo.is_some_and(|(_, value)| self.timed_out_registers.contains(&(expected.key, value)))
        {
            return Err(Error::Timeout);
        }
        self.expected = Some(expected);
        self.reply = None;
        Ok(())
    }

    fn expire(&mut self, expected: ExpectedReply, timeout: Duration) {
        self.expected = None;
        self.defer_reopen(timeout);
        if expected.echo.is_none() {
            self.timed_out.insert(expected.key);
        } else {
            if let (ReplyPayload::Long, Some((_, value))) = (expected.payload, expected.echo) {
                self.timed_out_registers.insert((expected.key, value));
            }
            self.probe_timeouts = self.probe_timeouts.saturating_add(1);
        }
    }

    fn defer_reopen(&mut self, timeout: Duration) {
        // Let pending reports drain on the old reader before opening a new HID queue.
        let until = Instant::now() + timeout.min(Duration::from_millis(350));
        self.reopen_after = Some(self.reopen_after.map_or(until, |old| old.max(until)));
    }
}

struct SharedState {
    slot: Mutex<ReplySlot>,
    cv: Condvar,
    alive: AtomicBool,
}

impl SharedState {
    fn deliver(&self, r: &[u8]) -> bool {
        let Ok(mut slot) = self.slot.lock() else {
            return false;
        };
        let Some(ExpectedReply { key: [dev, b2, b3], payload, echo }) = slot.expected else {
            return false;
        };
        let Some(data) = report_payload(r) else { return false };
        if r[1] != dev {
            return false;
        }
        let outcome = if r[2] == b2 && r[3] == b3 {
            if echo.is_some_and(|(offset, value)| data.get(offset) != Some(&value))
                || matches!(payload, ReplyPayload::Long) && echo.is_some() && r[0] != REPORT_LONG
            {
                return false;
            }
            let min_len = match payload {
                ReplyPayload::Hidpp20(n) => n,
                ReplyPayload::Long => PAYLOAD_LEN,
                ReplyPayload::Register => 3,
            };
            if data.len() < min_len {
                Err(Error::Other(format!("HID応答長が不足しています ({}/{min_len})", data.len())))
            } else {
                Ok(data.to_vec())
            }
        } else if data.len() >= 2 && r[2] == 0xFF && r[3] == b2 && r[4] == b3 {
            Err(Error::Hidpp20(r[5], hidpp20_error_name(r[5])))
        } else if data.len() >= 2 && r[2] == 0x8F && r[3] == b2 && r[4] == b3 {
            Err(Error::Hidpp10(r[5]))
        } else {
            return false;
        };
        slot.expected = None;
        slot.probe_timeouts = 0;
        slot.reply = Some(outcome);
        self.cv.notify_all();
        true
    }

    fn mark_dead(&self) {
        self.alive.store(false, Ordering::SeqCst);
        if let Ok(mut slot) = self.slot.lock() {
            if slot.expected.take().is_some() {
                slot.reply = Some(Err(Error::Disconnected));
            }
        }
        self.cv.notify_all();
    }
}

fn report_payload(report: &[u8]) -> Option<&[u8]> {
    let len = match report.first()? {
        &REPORT_SHORT => SHORT_LEN,
        &REPORT_LONG => LONG_LEN,
        _ => return None,
    };
    // Windows may pad a short report to the collection's input buffer size.
    report.get(4..len)
}

/// Unsolicited notifications: HID++ 1.0 sub-ID < 0x80 (short), or HID++ 2.0 event (`sw_id == 0`, long).
pub fn is_unsolicited_notification(r: &[u8]) -> bool {
    if report_payload(r).is_none() || r[2] >= 0x80 {
        return false;
    }
    match r[0] {
        REPORT_SHORT => true,
        REPORT_LONG => (r[3] & 0x0F) == 0,
        _ => false,
    }
}

fn spawn_reader(
    reader: HidHandle,
    in_len: usize,
    transport_path: String,
    shared: Arc<SharedState>,
    stop_event: Arc<WinEvent>,
    events: EventSink,
) -> io::Result<JoinHandle<()>> {
    let io_event = WinEvent::new_manual_reset()?;
    std::thread::Builder::new()
        .name("gpro-hid-rx".into())
        .spawn(move || {
            let mut buffer = vec![0; in_len];
            while shared.alive.load(Ordering::SeqCst) {
                match reader.read_report_cancellable(&mut buffer, io_event.raw(), stop_event.raw()) {
                    Ok(Some(report)) => {
                        if !shared.deliver(report) && is_unsolicited_notification(report) {
                            events(HidppEvent::Notification {
                                path: transport_path.clone(),
                                report: report.to_vec(),
                            });
                        }
                    }
                    Ok(None) => break, // Stop requested
                    Err(_) => {
                        if shared.alive.swap(false, Ordering::SeqCst) {
                            shared.mark_dead();
                            events(HidppEvent::TransportGone {
                                path: transport_path,
                            });
                        }
                        break;
                    }
                }
            }
        })
}

#[derive(Debug, PartialEq, Eq)]
pub struct CollectionLayout {
    long: (String, u16, u16),
    short: Option<(String, u16, u16)>,
}

impl CollectionLayout {
    pub fn new(long: &HidInterfaceInfo, short: Option<&HidInterfaceInfo>) -> Self {
        let describe = |info: &HidInterfaceInfo| (info.path.clone(), info.in_len, info.out_len);
        Self { long: describe(long), short: short.map(describe) }
    }
}

const MAX_READ_REQUESTS: usize = 1024;

pub struct ReadBudget {
    deadline: Instant,
    stop: Arc<AtomicBool>,
    requests: AtomicUsize,
}

impl ReadBudget {
    pub fn new(duration: Duration, stop: &Arc<AtomicBool>) -> Arc<Self> {
        Arc::new(Self {
            deadline: Instant::now() + duration,
            stop: stop.clone(),
            requests: AtomicUsize::new(0),
        })
    }

    pub fn time_left(&self) -> Result<Duration> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if self.stop.load(Ordering::Acquire) || left.is_zero() {
            return Err(Error::ReadInterrupted);
        }
        Ok(left)
    }

    fn start_request(&self) -> Result<()> {
        self.time_left()?;
        if self.requests.fetch_add(1, Ordering::Relaxed) >= MAX_READ_REQUESTS {
            return Err(Error::ReadInterrupted);
        }
        Ok(())
    }
}

pub struct Transport {
    long_tx: HidHandle,
    collections: CollectionLayout,
    long_out_len: usize,
    short_tx: Option<HidHandle>,
    short_out_len: usize,
    writer: Mutex<ReportWriter>,
    read_budget: RefCell<Option<Arc<ReadBudget>>>,
    shared: Arc<SharedState>,
    stop_event: Arc<WinEvent>,
    threads: Vec<JoinHandle<()>>,
}

impl Transport {
    pub fn open(
        long_info: &HidInterfaceInfo,
        short_info: Option<&HidInterfaceInfo>,
        events: EventSink,
    ) -> Result<Self> {
        let stop_event = Arc::new(WinEvent::new_manual_reset()?);
        let shared = Arc::new(SharedState {
            slot: Mutex::new(ReplySlot::default()),
            cv: Condvar::new(),
            alive: AtomicBool::new(true),
        });

        let long_tx = HidHandle::open_overlapped(&long_info.path_utf16)?;
        let long_rx = HidHandle::open_overlapped(&long_info.path_utf16)?;
        let writer = ReportWriter::new((long_info.out_len as usize).max(
            short_info.map_or(LONG_LEN, |info| info.out_len as usize).max(LONG_LEN),
        ))?;
        let mut threads = Vec::new();
        threads.push(spawn_reader(
            long_rx,
            (long_info.in_len as usize).max(LONG_LEN),
            long_info.path.clone(),
            shared.clone(),
            stop_event.clone(),
            events.clone(),
        )?);

        let (short_tx, short_out_len) = match short_info {
            Some(si) => match (
                HidHandle::open_overlapped(&si.path_utf16),
                HidHandle::open_overlapped(&si.path_utf16),
            ) {
                (Ok(tx), Ok(rx)) => {
                    if let Ok(jh) = spawn_reader(
                        rx,
                        (si.in_len as usize).max(SHORT_LEN),
                        long_info.path.clone(),
                        shared.clone(),
                        stop_event.clone(),
                        events,
                    ) {
                        threads.push(jh);
                        (Some(tx), (si.out_len as usize).max(SHORT_LEN))
                    } else {
                        (None, SHORT_LEN)
                    }
                }
                _ => (None, SHORT_LEN),
            },
            None => (None, SHORT_LEN),
        };

        Ok(Self {
            long_tx,
            collections: CollectionLayout::new(long_info, short_info.filter(|_| short_tx.is_some())),
            long_out_len: (long_info.out_len as usize).max(LONG_LEN),
            short_tx,
            short_out_len,
            writer: Mutex::new(writer),
            read_budget: RefCell::new(None),
            shared,
            stop_event,
            threads,
        })
    }

    pub fn is_alive(&self) -> bool {
        self.shared.alive.load(Ordering::SeqCst)
    }

    pub fn matches_collections(&self, layout: &CollectionLayout) -> bool {
        &self.collections == layout
    }

    pub fn needs_reopen(&self) -> bool {
        !self.is_alive() || self.shared.slot.lock().is_ok_and(|slot| {
            !slot.timed_out.is_empty() || slot.probe_timeouts >= 2
        })
    }

    pub fn wait_for_retired_replies(&self) {
        let reopen_after = self.shared.slot.lock().ok().and_then(|slot| slot.reopen_after);
        if let Some(until) = reopen_after {
            std::thread::sleep(until.saturating_duration_since(Instant::now()));
        }
    }

    fn exchange(
        &self,
        writer: &HidHandle,
        out_len: usize,
        expected: ExpectedReply,
        packet: &[u8],
        timeout: Duration,
    ) -> Result<Vec<u8>> {
        let mut io = self
            .writer
            .lock()
            .map_err(|_| Error::Other("HID送信ロックエラー".into()))?;
        if let Some(budget) = self.read_budget.borrow().as_ref() {
            budget.start_request()?;
        }
        let write_wait = self.read_time_left()?.map_or(500, |remaining| remaining.as_millis().min(500) as u32);
        if !self.is_alive() {
            return Err(Error::Disconnected);
        }
        {
            let mut slot = self
                .shared
                .slot
                .lock()
                .map_err(|_| Error::Other("HID受信ロックエラー".into()))?;
            if !self.is_alive() {
                return Err(Error::Disconnected);
            }
            slot.start(expected)?;
        }
        if let Err(e) = io.write_report(writer, packet, out_len, write_wait) {
            if let Ok(mut slot) = self.shared.slot.lock() {
                slot.expire(expected, timeout);
            }
            self.shared.mark_dead();
            self.stop_event.signal();
            return Err(e.into());
        }

        let deadline = Instant::now() + timeout;
        let mut slot = self
            .shared
            .slot
            .lock()
            .map_err(|_| Error::Other("HID受信ロックエラー".into()))?;
        loop {
            if let Some(reply) = slot.reply.take() {
                return reply;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                slot.expire(expected, timeout);
                return Err(Error::Timeout);
            }
            let wait = match self.read_time_left() {
                Ok(Some(budget)) => left.min(budget).min(Duration::from_millis(50)),
                Ok(None) => left,
                Err(error) => {
                    slot.expire(expected, timeout);
                    return Err(error);
                }
            };
            let (next, _) = self
                .shared
                .cv
                .wait_timeout(slot, wait)
                .map_err(|_| Error::Other("HID受信待機エラー".into()))?;
            slot = next;
        }
    }

    // Bound discovery and display reads. Flash transactions use their own timeouts
    // and may run through verification or rollback after shutdown is requested.
    pub fn with_read_budget<T>(&self, budget: &Arc<ReadBudget>, read: impl FnOnce() -> T) -> T {
        let previous = self.read_budget.replace(Some(budget.clone()));
        let result = read();
        self.read_budget.replace(previous);
        result
    }

    fn read_time_left(&self) -> Result<Option<Duration>> {
        self.read_budget.borrow().as_ref().map(|budget| budget.time_left()).transpose()
    }

    pub fn wait_for_retired_reads(&self, budget: &ReadBudget) -> Result<()> {
        let reopen_after = self.shared.slot.lock().ok().and_then(|slot| slot.reopen_after);
        if let Some(until) = reopen_after {
            loop {
                let wait = until.saturating_duration_since(Instant::now());
                if wait.is_zero() {
                    break;
                }
                std::thread::sleep(wait.min(budget.time_left()?).min(Duration::from_millis(25)));
            }
        }
        budget.time_left()?;
        Ok(())
    }

    /// Check the entire sector-write sequence before opening a device write session.
    pub fn check_functions(&self, dev: u8, feature: u8, functions: &[u8]) -> Result<()> {
        if !self.is_alive() {
            return Err(Error::Disconnected);
        }
        let slot = self.shared.slot.lock()
            .map_err(|_| Error::Other("HID受信ロックエラー".into()))?;
        if functions.iter().any(|&function| {
            slot.timed_out.contains(&[dev, feature, function_and_sw_id(function)])
        }) {
            return Err(Error::Timeout);
        }
        Ok(())
    }

    /// Sends a HID++ 2.0 request with the minimum payload length required by the function.
    pub fn request20(
        &self, dev: u8, feature: u8, function: u8, params: &[u8], timeout: Duration, min_len: usize,
    ) -> Result<Vec<u8>> {
        self.request20_with_payload(dev, feature, function, params, timeout, ReplyPayload::Hidpp20(min_len))
    }

    pub fn request20_long(
        &self, dev: u8, feature: u8, function: u8, params: &[u8], timeout: Duration,
    ) -> Result<Vec<u8>> {
        self.request20_with_payload(dev, feature, function, params, timeout, ReplyPayload::Long)
    }

    fn request20_with_payload(
        &self, device_index: u8, feature_index: u8, function: u8, params: &[u8], timeout: Duration,
        payload: ReplyPayload,
    ) -> Result<Vec<u8>> {
        let mut pkt = [0u8; LONG_LEN];
        let fn_sw = function_and_sw_id(function);
        pkt[0] = REPORT_LONG;
        pkt[1] = device_index;
        pkt[2] = feature_index;
        pkt[3] = fn_sw;
        let n = params.len().min(PAYLOAD_LEN);
        pkt[4..4 + n].copy_from_slice(&params[..n]);
        let expected = ExpectedReply { key: [device_index, feature_index, fn_sw], payload, echo: None };
        let exchange = || self.exchange(&self.long_tx, self.long_out_len, expected, &pkt, timeout);
        match exchange() {
            // The device explicitly rejected the first request as busy.
            Err(Error::Hidpp20(0x08, _)) => {
                std::thread::sleep(Duration::from_millis(100));
                exchange()
            }
            other => other,
        }
    }

    pub fn ping(&self, device_index: u8, timeout: Duration) -> Result<Vec<u8>> {
        let token = PING_TOKEN.fetch_add(1, Ordering::Relaxed);
        let fn_sw = function_and_sw_id(1);
        let mut packet = [0; LONG_LEN];
        packet[..7].copy_from_slice(&[REPORT_LONG, device_index, 0, fn_sw, 0, 0, token]);
        self.exchange(
            &self.long_tx,
            self.long_out_len,
            ExpectedReply { key: [device_index, 0, fn_sw], payload: ReplyPayload::Hidpp20(3), echo: Some((2, token)) },
            &packet,
            timeout,
        )
    }

    /// Sends a HID++ 1.0 receiver register request (e.g. `0x81` get short, `0x83` get long).
    /// Replies arrive on either the short or long collection depending on the register.
    pub fn register10(
        &self,
        sub_id: u8,
        address: u8,
        params: [u8; 3],
        timeout: Duration,
    ) -> Result<Vec<u8>> {
        let short = self
            .short_tx
            .as_ref()
            .ok_or_else(|| Error::Other("Short HID++コレクションが見つかりません".into()))?;
        let pkt = [
            REPORT_SHORT,
            DIRECT_INDEX,
            sub_id,
            address,
            params[0],
            params[1],
            params[2],
        ];
        self.exchange(
            short,
            self.short_out_len,
            ExpectedReply {
                key: [DIRECT_INDEX, sub_id, address],
                payload: if sub_id == 0x83 { ReplyPayload::Long } else { ReplyPayload::Register },
                echo: (sub_id == 0x83 && address == 0xB5).then_some((0, params[0])),
            },
            &pkt,
            timeout,
        )
    }
}

fn function_and_sw_id(function: u8) -> u8 {
    ((function & 0x0F) << 4) | SW_ID
}

impl Drop for Transport {
    fn drop(&mut self) {
        self.shared.alive.store(false, Ordering::SeqCst);
        self.stop_event.signal();
        for jh in self.threads.drain(..) {
            let _ = jh.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn long_report(prefix: &[u8]) -> [u8; LONG_LEN] {
        let mut bytes = [0; LONG_LEN];
        bytes[..prefix.len()].copy_from_slice(prefix);
        bytes
    }

    fn waiting_shared(key: [u8; 3]) -> SharedState {
        let s = SharedState {
            slot: Mutex::new(ReplySlot::default()),
            cv: Condvar::new(),
            alive: AtomicBool::new(true),
        };
        s.slot.lock().unwrap().start(ExpectedReply { key, payload: ReplyPayload::Hidpp20(3), echo: None }).unwrap();
        s
    }

    #[test]
    fn matches_expected_reply_and_ignores_other_sw_id() {
        let s = waiting_shared([0x01, 0x0C, 0x2E]);
        // WirelessBattery reply (SW_ID = 0x0D) must not match SW_ID = 0x0E
        assert!(!s.deliver(&long_report(&[0x11, 0x01, 0x0C, 0x2D, 0, 0, 0])));
        assert!(s.deliver(&long_report(&[0x11, 0x01, 0x0C, 0x2E, 0x06, 0x40, 0x00])));
        let reply = s.slot.lock().unwrap().reply.take().unwrap().unwrap();
        assert_eq!(&reply[..3], &[0x06, 0x40, 0x00]);
    }

    #[test]
    fn matches_hidpp10_and_hidpp20_errors() {
        let s = waiting_shared([0x02, 0x00, 0x1E]);
        assert!(s.deliver(&[0x10, 0x02, 0x8F, 0x00, 0x1E, 0x08, 0x00]));
        assert!(matches!(
            s.slot.lock().unwrap().reply.take(),
            Some(Err(Error::Hidpp10(0x08)))
        ));

        let s2 = waiting_shared([0x01, 0x09, 0x0E]);
        assert!(s2.deliver(&long_report(&[0x11, 0x01, 0xFF, 0x09, 0x0E, 0x07, 0x00])));
        assert!(matches!(
            s2.slot.lock().unwrap().reply.take(),
            Some(Err(Error::Hidpp20(0x07, _)))
        ));
    }

    #[test]
    fn timed_out_reply_cannot_satisfy_the_next_request() {
        let key = [1, 9, 0x5E];
        let shared = waiting_shared(key);
        let expected = ExpectedReply { key, payload: ReplyPayload::Hidpp20(3), echo: None };
        {
            let mut slot = shared.slot.lock().unwrap();
            slot.expire(expected, Duration::ZERO);
            assert!(matches!(slot.start(expected), Err(Error::Timeout)));
            slot.start(ExpectedReply { key: [1, 9, 0x4E], payload: ReplyPayload::Hidpp20(3), echo: None }).unwrap();
        }
        assert!(!shared.deliver(&long_report(&[0x11, 1, 9, 0x5E, 2, 0])));
        assert!(shared.deliver(&long_report(&[0x11, 1, 9, 0x4E, 0, 1])));
    }

    #[test]
    fn ping_rejects_the_previous_token() {
        let shared = waiting_shared([1, 0, 0x1E]);
        shared.slot.lock().unwrap().start(ExpectedReply {
            key: [1, 0, 0x1E],
            payload: ReplyPayload::Hidpp20(3),
            echo: Some((2, 0x42)),
        }).unwrap();
        assert!(!shared.deliver(&long_report(&[0x11, 1, 0, 0x1E, 2, 0, 0x41])));
        assert!(shared.deliver(&long_report(&[0x11, 1, 0, 0x1E, 2, 0, 0x42])));
    }

    #[test]
    fn pairing_rejects_late_subregister_replies_and_short_payloads() {
        let key = [DIRECT_INDEX, 0x83, 0xB5];
        let shared = waiting_shared(key);
        let expected = ExpectedReply { key, payload: ReplyPayload::Long, echo: Some((0, 0x24)) };
        {
            let mut slot = shared.slot.lock().unwrap();
            let earlier = ExpectedReply { echo: Some((0, 0x21)), ..expected };
            slot.expire(earlier, Duration::ZERO);
            assert!(slot.start(earlier).is_err());
            slot.start(expected).unwrap();
        }
        let mut report = [0; LONG_LEN];
        report[..5].copy_from_slice(&[REPORT_LONG, DIRECT_INDEX, 0x83, 0xB5, 0x21]);
        assert!(!shared.deliver(&report));
        report[4] = 0x24;
        assert!(!shared.deliver(&report[..SHORT_LEN]));
        assert!(shared.deliver(&report));
    }

    #[test]
    fn validates_report_length_without_padding_short_payloads() {
        let key = [1, 9, 0x2e];
        let shared = waiting_shared(key);
        let short = [REPORT_SHORT, 1, 9, 0x2e, 1, 2, 3];
        let padded_short = long_report(&short);
        assert!(!shared.deliver(&short[..6]));
        assert!(!shared.deliver(&[REPORT_LONG, 1, 9, 0x2e, 1, 2, 3]));
        assert!(shared.deliver(&padded_short));
        assert_eq!(shared.slot.lock().unwrap().reply.take().unwrap().unwrap(), [1, 2, 3]);

        shared.slot.lock().unwrap().start(ExpectedReply {
            key, payload: ReplyPayload::Hidpp20(4), echo: None,
        }).unwrap();
        assert!(shared.deliver(&padded_short));
        assert!(matches!(shared.slot.lock().unwrap().reply.take(), Some(Err(Error::Other(_)))));
    }

    #[test]
    fn read_budget_checks_shutdown_deadline_and_request_limit() {
        let stop = Arc::new(AtomicBool::new(false));
        assert!(matches!(ReadBudget::new(Duration::ZERO, &stop).start_request(), Err(Error::ReadInterrupted)));
        let budget = ReadBudget::new(Duration::from_secs(30), &stop);
        budget.requests.store(MAX_READ_REQUESTS - 1, Ordering::Relaxed);
        assert!(budget.start_request().is_ok());
        assert!(matches!(budget.start_request(), Err(Error::ReadInterrupted)));
        stop.store(true, Ordering::Release);
        assert!(matches!(budget.time_left(), Err(Error::ReadInterrupted)));
    }

    #[test]
    fn same_long_path_with_a_restored_or_changed_short_path_has_a_new_layout() {
        fn interface(path: &str, in_len: u16) -> HidInterfaceInfo {
            HidInterfaceInfo {
                path: path.into(),
                path_utf16: Vec::new(),
                vid: 0x046D,
                pid: 0xC539,
                version: 0,
                usage_page: HIDPP_USAGE_PAGE,
                usage: 0,
                in_len,
                out_len: in_len,
                feat_len: 0,
                product: String::new(),
            }
        }
        let long = interface("long", 20);
        let short = interface("short", 7);
        let complete = CollectionLayout::new(&long, Some(&short));
        assert_eq!(complete, CollectionLayout::new(&long, Some(&short)));
        assert_ne!(complete, CollectionLayout::new(&long, None));
        assert_ne!(complete, CollectionLayout::new(&long, Some(&interface("short2", 7))));
        assert_ne!(complete, CollectionLayout::new(&interface("long", 21), Some(&short)));
    }

    #[test]
    fn classifies_unsolicited_notifications() {
        assert!(is_unsolicited_notification(&[0x10, 0x01, 0x41, 0x04, 0, 0, 0]));
        assert!(is_unsolicited_notification(&long_report(&[0x11, 0x01, 0x0C, 0x00, 0x03, 0x20])));
        assert!(!is_unsolicited_notification(&long_report(&[0x11, 0x01, 0x06, 0x0D, 0, 0])));
        assert!(!is_unsolicited_notification(&[0x10, 0xFF, 0x81, 0x02, 0, 1, 0]));
    }
}
