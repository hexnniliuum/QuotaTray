use std::ffi::c_void;
use std::ptr::{null, null_mut};

use crate::wide;

type HInternet = *mut c_void;

const WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY: u32 = 4;
const WINHTTP_FLAG_SECURE: u32 = 0x0080_0000;
const WINHTTP_ADDREQ_FLAG_ADD: u32 = 0x2000_0000;
const WINHTTP_ADDREQ_FLAG_REPLACE: u32 = 0x8000_0000;
const WINHTTP_QUERY_STATUS_CODE: u32 = 19;
const WINHTTP_QUERY_FLAG_NUMBER: u32 = 0x2000_0000;

#[link(name = "winhttp")]
unsafe extern "system" {
    fn WinHttpOpen(
        user_agent: *const u16,
        access_type: u32,
        proxy_name: *const u16,
        proxy_bypass: *const u16,
        flags: u32,
    ) -> HInternet;
    fn WinHttpConnect(
        session: HInternet,
        server_name: *const u16,
        server_port: u16,
        reserved: u32,
    ) -> HInternet;
    fn WinHttpOpenRequest(
        connect: HInternet,
        verb: *const u16,
        object_name: *const u16,
        version: *const u16,
        referer: *const u16,
        accept_types: *const *const u16,
        flags: u32,
    ) -> HInternet;
    fn WinHttpSetTimeouts(
        internet: HInternet,
        resolve_timeout: i32,
        connect_timeout: i32,
        send_timeout: i32,
        receive_timeout: i32,
    ) -> i32;
    fn WinHttpAddRequestHeaders(
        request: HInternet,
        headers: *const u16,
        headers_length: u32,
        modifiers: u32,
    ) -> i32;
    fn WinHttpSendRequest(
        request: HInternet,
        headers: *const u16,
        headers_length: u32,
        optional: *mut c_void,
        optional_length: u32,
        total_length: u32,
        context: usize,
    ) -> i32;
    fn WinHttpReceiveResponse(request: HInternet, reserved: *mut c_void) -> i32;
    fn WinHttpQueryHeaders(
        request: HInternet,
        info_level: u32,
        name: *const u16,
        buffer: *mut c_void,
        buffer_length: *mut u32,
        index: *mut u32,
    ) -> i32;
    fn WinHttpQueryDataAvailable(request: HInternet, available: *mut u32) -> i32;
    fn WinHttpReadData(
        request: HInternet,
        buffer: *mut c_void,
        bytes_to_read: u32,
        bytes_read: *mut u32,
    ) -> i32;
    fn WinHttpCloseHandle(internet: HInternet) -> i32;
}

struct InternetHandle(HInternet);

impl InternetHandle {
    fn checked(handle: HInternet, operation: &str) -> Result<Self, String> {
        if handle.is_null() {
            Err(last_error(operation))
        } else {
            Ok(Self(handle))
        }
    }
}

impl Drop for InternetHandle {
    fn drop(&mut self) {
        unsafe {
            WinHttpCloseHandle(self.0);
        }
    }
}

pub fn get(host: &str, path: &str, headers: &[(&str, &str)]) -> Result<(u32, Vec<u8>), String> {
    request("GET", host, path, headers, &[], 10_000, 1024 * 1024)
}

/// Downloads a file of up to 32 MB, following HTTPS redirects.
pub fn download(host: &str, path: &str) -> Result<(u32, Vec<u8>), String> {
    request("GET", host, path, &[], &[], 30_000, 32 * 1024 * 1024)
}

/// Sends `body` as-is; callers set Content-Type. The long timeout covers
/// slow server-side actions such as redeeming a reset.
pub fn post(
    host: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> Result<(u32, Vec<u8>), String> {
    request("POST", host, path, headers, body, 25_000, 1024 * 1024)
}

fn request(
    method: &str,
    host: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
    timeout_ms: i32,
    max_bytes: usize,
) -> Result<(u32, Vec<u8>), String> {
    let agent = wide(concat!("QuotaTray/", env!("CARGO_PKG_VERSION")));
    let host = wide(host);
    let path = wide(path);
    let method = wide(method);
    let body_length =
        u32::try_from(body.len()).map_err(|_| "Request body is too large.".to_string())?;

    let session = InternetHandle::checked(
        unsafe {
            WinHttpOpen(
                agent.as_ptr(),
                WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                null(),
                null(),
                0,
            )
        },
        "opening HTTP session",
    )?;
    checked_bool(
        unsafe { WinHttpSetTimeouts(session.0, timeout_ms, timeout_ms, timeout_ms, timeout_ms) },
        "setting HTTP timeouts",
    )?;

    let connect = InternetHandle::checked(
        unsafe { WinHttpConnect(session.0, host.as_ptr(), 443, 0) },
        "connecting to the service",
    )?;
    let request = InternetHandle::checked(
        unsafe {
            WinHttpOpenRequest(
                connect.0,
                method.as_ptr(),
                path.as_ptr(),
                null(),
                null(),
                null(),
                WINHTTP_FLAG_SECURE,
            )
        },
        "opening request",
    )?;

    if !headers.is_empty() {
        let joined = headers
            .iter()
            .map(|(name, value)| format!("{name}: {value}\r\n"))
            .collect::<String>();
        let joined = wide(&joined);
        checked_bool(
            unsafe {
                WinHttpAddRequestHeaders(
                    request.0,
                    joined.as_ptr(),
                    u32::MAX,
                    WINHTTP_ADDREQ_FLAG_ADD | WINHTTP_ADDREQ_FLAG_REPLACE,
                )
            },
            "adding request headers",
        )?;
    }

    checked_bool(
        unsafe {
            WinHttpSendRequest(
                request.0,
                null(),
                0,
                if body.is_empty() {
                    null_mut()
                } else {
                    body.as_ptr().cast_mut().cast()
                },
                body_length,
                body_length,
                0,
            )
        },
        "sending request",
    )?;
    checked_bool(
        unsafe { WinHttpReceiveResponse(request.0, null_mut()) },
        "receiving response",
    )?;

    let mut status = 0u32;
    let mut status_size = std::mem::size_of::<u32>() as u32;
    checked_bool(
        unsafe {
            WinHttpQueryHeaders(
                request.0,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                null(),
                (&mut status as *mut u32).cast(),
                &mut status_size,
                null_mut(),
            )
        },
        "reading response status",
    )?;

    let mut body = Vec::new();
    loop {
        let mut available = 0u32;
        checked_bool(
            unsafe { WinHttpQueryDataAvailable(request.0, &mut available) },
            "reading response size",
        )?;
        if available == 0 {
            break;
        }
        if body.len().saturating_add(available as usize) > max_bytes {
            return Err(format!(
                "Response exceeded the {} MB safety limit.",
                max_bytes / (1024 * 1024)
            ));
        }
        let start = body.len();
        body.resize(start + available as usize, 0);
        let mut read = 0u32;
        checked_bool(
            unsafe {
                WinHttpReadData(
                    request.0,
                    body[start..].as_mut_ptr().cast(),
                    available,
                    &mut read,
                )
            },
            "reading response",
        )?;
        body.truncate(start + read as usize);
    }

    Ok((status, body))
}

fn checked_bool(result: i32, operation: &str) -> Result<(), String> {
    if result == 0 {
        Err(last_error(operation))
    } else {
        Ok(())
    }
}

// The system message table lacks WinHTTP codes, so common ones get short names.
fn last_error(operation: &str) -> String {
    let error = std::io::Error::last_os_error();
    match error.raw_os_error() {
        Some(12002) => "Request timed out".to_string(),
        Some(12007) => "Server not found (offline?)".to_string(),
        Some(12029 | 12030) => "Connection failed".to_string(),
        Some(code @ 12000..=12999) => format!("Network error {code} while {operation}"),
        _ => format!("Failed while {operation}: {error}"),
    }
}
