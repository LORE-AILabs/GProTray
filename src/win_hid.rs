//! Windows native HID device enumeration and overlapped I/O using `windows-sys`.
//! Opens devices with `FILE_SHARE_READ | FILE_SHARE_WRITE` so tools like
//! WirelessBattery can share the same HID interfaces without exclusive lock conflicts.

use std::io;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW,
    SetupDiGetDeviceInterfaceDetailW, DIGCF_DEVICEINTERFACE, DIGCF_PRESENT,
    SP_DEVICE_INTERFACE_DATA, SP_DEVICE_INTERFACE_DETAIL_DATA_W,
};
use windows_sys::Win32::Devices::HumanInterfaceDevice::{
    HidD_FlushQueue, HidD_FreePreparsedData, HidD_GetAttributes, HidD_GetHidGuid,
    HidD_GetPreparsedData, HidD_GetProductString, HidD_SetOutputReport, HidP_GetCaps,
    HIDD_ATTRIBUTES, HIDP_CAPS,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_INVALID_FUNCTION, ERROR_IO_PENDING, ERROR_NOT_SUPPORTED,
    ERROR_OPERATION_ABORTED, GENERIC_READ, GENERIC_WRITE, HANDLE,
    INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE,
    OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Threading::{
    CreateEventW, ResetEvent, WaitForMultipleObjects, WaitForSingleObject, INFINITE,
};

pub const LOGITECH_VID: u16 = 0x046D;

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct HidInterfaceInfo {
    pub path_utf16: Vec<u16>,
    pub path: String,
    pub vid: u16,
    pub pid: u16,
    pub version: u16,
    pub usage_page: u16,
    pub usage: u16,
    pub in_len: u16,
    pub out_len: u16,
    pub feat_len: u16,
    pub product: String,
}

fn utf16_z_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

pub fn str_to_utf16_z(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Enumerates all present Logitech (`VID 0x046D`) HID interfaces.
pub fn enumerate_logitech_hid(keep_scanning: impl Fn() -> bool) -> Vec<HidInterfaceInfo> {
    if !keep_scanning() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut hid_guid = unsafe { std::mem::zeroed() };
    unsafe { HidD_GetHidGuid(&mut hid_guid) };

    let dev_info = unsafe {
        SetupDiGetClassDevsW(
            &hid_guid,
            null(),
            null_mut(),
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        )
    };
    if dev_info == INVALID_HANDLE_VALUE as isize || dev_info == 0 {
        return out;
    }

    let mut if_data: SP_DEVICE_INTERFACE_DATA = unsafe { std::mem::zeroed() };
    if_data.cbSize = std::mem::size_of::<SP_DEVICE_INTERFACE_DATA>() as u32;

    let mut index = 0u32;
    while keep_scanning() {
        let ok = unsafe {
            SetupDiEnumDeviceInterfaces(dev_info, null(), &hid_guid, index, &mut if_data)
        };
        if ok == 0 {
            break;
        }
        index += 1;

        let mut required = 0u32;
        unsafe {
            SetupDiGetDeviceInterfaceDetailW(
                dev_info,
                &if_data,
                null_mut(),
                0,
                &mut required,
                null_mut(),
            )
        };
        if required < 8 {
            continue;
        }

        let Some(path_utf16) = interface_path(dev_info, &if_data, required) else {
            continue;
        };
        let path = utf16_z_to_string(&path_utf16);

        if !path.to_ascii_lowercase().contains("vid_046d") {
            continue;
        }

        let h = unsafe {
            CreateFileW(
                path_utf16.as_ptr(),
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                null(),
                OPEN_EXISTING,
                0,
                null_mut(),
            )
        };
        if h == INVALID_HANDLE_VALUE || h.is_null() {
            continue;
        }

        let mut attr: HIDD_ATTRIBUTES = unsafe { std::mem::zeroed() };
        attr.Size = std::mem::size_of::<HIDD_ATTRIBUTES>() as u32;
        let got_attr = unsafe { HidD_GetAttributes(h, &mut attr) } != 0;

        let mut caps: HIDP_CAPS = unsafe { std::mem::zeroed() };
        let mut preparsed: isize = 0;
        if unsafe { HidD_GetPreparsedData(h, &mut preparsed) } != 0 {
            unsafe {
                HidP_GetCaps(preparsed, &mut caps);
                HidD_FreePreparsedData(preparsed);
            }
        }

        let mut prod_buf = [0u16; 128];
        let got_prod = unsafe {
            HidD_GetProductString(
                h,
                prod_buf.as_mut_ptr() as *mut _,
                (prod_buf.len() * 2) as u32,
            )
        } != 0;

        unsafe { CloseHandle(h) };

        if !got_attr || attr.VendorID != LOGITECH_VID {
            continue;
        }

        let product = if got_prod {
            utf16_z_to_string(&prod_buf).trim().to_string()
        } else {
            String::new()
        };

        out.push(HidInterfaceInfo {
            path_utf16,
            path,
            vid: attr.VendorID,
            pid: attr.ProductID,
            version: attr.VersionNumber,
            usage_page: caps.UsagePage,
            usage: caps.Usage,
            in_len: caps.InputReportByteLength,
            out_len: caps.OutputReportByteLength,
            feat_len: caps.FeatureReportByteLength,
            product,
        });
    }

    unsafe { SetupDiDestroyDeviceInfoList(dev_info) };
    out
}

fn interface_path(dev_info: isize, interface: &SP_DEVICE_INTERFACE_DATA, required: u32) -> Option<Vec<u16>> {
    const PATH_OFFSET: usize = std::mem::offset_of!(SP_DEVICE_INTERFACE_DETAIL_DATA_W, DevicePath);
    const _: () = assert!(std::mem::align_of::<u32>() >= std::mem::align_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>());
    const _: () = assert!(PATH_OFFSET % std::mem::align_of::<u16>() == 0);

    // The flexible array follows cbSize. The Windows ABI uses 8 on 64-bit and 6 on 32-bit.
    let mut storage = vec![0u32; (required as usize).div_ceil(size_of::<u32>())];
    let detail = storage.as_mut_ptr().cast::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
    storage[0] = if cfg!(target_pointer_width = "64") { 8 } else { 6 };
    let ok = unsafe {
        SetupDiGetDeviceInterfaceDetailW(dev_info, interface, detail, required, null_mut(), null_mut())
    };
    if ok == 0 {
        return None;
    }
    // The FFI writes UTF-16 within the aligned allocation and within required bytes.
    let path = unsafe {
        let start = storage.as_ptr().cast::<u8>().add(PATH_OFFSET).cast::<u16>();
        std::slice::from_raw_parts(start, (required as usize - PATH_OFFSET) / size_of::<u16>())
    };
    let end = path.iter().position(|&unit| unit == 0)?;
    Some(path[..=end].to_vec())
}

fn check_write_length(written: u32, expected: usize) -> io::Result<()> {
    if written as usize == expected {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::WriteZero,
            format!("HID report transfer length: {written}/{expected}"),
        ))
    }
}

pub struct HidHandle {
    handle: HANDLE,
}

unsafe impl Send for HidHandle {}

impl HidHandle {
    pub fn open_overlapped(path_utf16: &[u16]) -> io::Result<Self> {
        let h = unsafe {
            CreateFileW(
                path_utf16.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                null_mut(),
            )
        };
        if h == INVALID_HANDLE_VALUE || h.is_null() {
            return Err(io::Error::last_os_error());
        }
        unsafe { HidD_FlushQueue(h) };
        Ok(Self { handle: h })
    }

    /// Reads one HID input report, cancelling immediately if `stop_event` is signaled.
    /// Returns `Ok(None)` when `stop_event` was signaled.
    pub fn read_report_cancellable<'a>(
        &self,
        buf: &'a mut [u8],
        io_event: HANDLE,
        stop_event: HANDLE,
    ) -> io::Result<Option<&'a [u8]>> {
        if unsafe { ResetEvent(io_event) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
        ov.hEvent = io_event;

        let mut got = 0u32;
        let ok = unsafe {
            ReadFile(
                self.handle,
                buf.as_mut_ptr(),
                buf.len() as u32,
                &mut got,
                &mut ov,
            )
        };

        if ok != 0 {
            return Ok(Some(&buf[..got as usize]));
        }

        let err = unsafe { GetLastError() };
        if err != ERROR_IO_PENDING {
            return Err(io::Error::from_raw_os_error(err as i32));
        }

        let handles = [io_event, stop_event];
        let wait = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
        if wait == WAIT_OBJECT_0 {
            let done = unsafe { GetOverlappedResult(self.handle, &ov, &mut got, 0) };
            if done == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Some(&buf[..got as usize]))
        } else {
            let error = (wait != WAIT_OBJECT_0 + 1).then(io::Error::last_os_error);
            unsafe {
                CancelIoEx(self.handle, &ov);
                GetOverlappedResult(self.handle, &ov, &mut got, 1);
            }
            error.map_or(Ok(None), Err)
        }
    }
}

pub struct ReportWriter {
    event: WinEvent,
    buffer: Vec<u8>,
}

impl ReportWriter {
    pub fn new(capacity: usize) -> io::Result<Self> {
        Ok(Self { event: WinEvent::new_manual_reset()?, buffer: vec![0; capacity] })
    }

    pub fn write_report(&mut self, hid: &HidHandle, packet: &[u8], out_len: usize, timeout_ms: u32) -> io::Result<()> {
        let len = out_len.max(packet.len());
        let buf = self.buffer.get_mut(..len)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "HID output report exceeds buffer length"))?;
        buf.fill(0);
        buf[..packet.len()].copy_from_slice(packet);

        let ev = self.event.raw();
        if unsafe { ResetEvent(ev) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
        ov.hEvent = ev;
        let mut written = 0u32;
        let ok = unsafe {
            WriteFile(
                hid.handle,
                buf.as_ptr(),
                buf.len() as u32,
                &mut written,
                &mut ov,
            )
        };

        if ok != 0 {
            check_write_length(written, len)
        } else {
            let err = unsafe { GetLastError() };
            if err == ERROR_IO_PENDING {
                let wait = unsafe { WaitForSingleObject(ev, timeout_ms) };
                if wait != WAIT_OBJECT_0 {
                    unsafe { CancelIoEx(hid.handle, &ov) };
                }
                // Cancellation races completion. Keep the buffer and OVERLAPPED alive
                // until Windows reports the final result, and never send again here.
                let done = unsafe { GetOverlappedResult(hid.handle, &ov, &mut written, 1) };
                if done != 0 {
                    check_write_length(written, len)
                } else {
                    let err = unsafe { GetLastError() };
                    if wait != WAIT_OBJECT_0 && err == ERROR_OPERATION_ABORTED {
                        Err(io::Error::new(io::ErrorKind::TimedOut, "HID write cancelled"))
                    } else {
                        Err(io::Error::from_raw_os_error(err as i32))
                    }
                }
            } else if matches!(err, ERROR_INVALID_FUNCTION | ERROR_NOT_SUPPORTED) {
                // The driver rejected WriteFile before starting a transfer.
                let sent = unsafe {
                    HidD_SetOutputReport(hid.handle, buf.as_mut_ptr().cast(), len as u32)
                };
                if sent != 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
            } else {
                Err(io::Error::from_raw_os_error(err as i32))
            }
        }
    }
}

impl Drop for HidHandle {
    fn drop(&mut self) {
        if !self.handle.is_null() && self.handle != INVALID_HANDLE_VALUE {
            unsafe { CloseHandle(self.handle) };
        }
    }
}

/// Safe wrapper around a Win32 manual-reset event HANDLE.
pub struct WinEvent {
    handle: HANDLE,
}

unsafe impl Send for WinEvent {}
unsafe impl Sync for WinEvent {}

impl WinEvent {
    pub fn new_manual_reset() -> io::Result<Self> {
        let h = unsafe { CreateEventW(null(), 1, 0, null()) };
        if h.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { handle: h })
    }

    pub fn raw(&self) -> HANDLE {
        self.handle
    }

    pub fn signal(&self) {
        unsafe { windows_sys::Win32::System::Threading::SetEvent(self.handle) };
    }
}

impl Drop for WinEvent {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe { CloseHandle(self.handle) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incomplete_reports_are_errors_even_when_the_io_succeeds() {
        assert!(check_write_length(20, 20).is_ok());
        assert!(check_write_length(19, 20).is_err());
        assert!(check_write_length(0, 20).is_err());
    }
}
