//! Minimal std-only HTTP client for testing the web API of a running pixel-frame.
//!
//! The frame is addressed via the `PIXEL_FRAME_HOST` environment variable (`host` or `host:port`),
//! defaulting to `pixel-frame`.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Mutex, MutexGuard, Once};
use std::time::Duration;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
// Loading and decoding an image from the SD card takes about a second.
const IO_TIMEOUT: Duration = Duration::from_secs(20);

/// Playback interval that [`device`] sets on the frame.
pub const PLAYBACK_INTERVAL: Duration = Duration::from_secs(5);

static DEVICE: Mutex<()> = Mutex::new(());
static SETTINGS: Once = Once::new();

/// Gives the calling test exclusive access to the frame.
///
/// The frame serves only one connection at a time, and tests that check the displayed
/// image must not interleave with tests that change it. The first call sets sequential
/// playback with [`PLAYBACK_INTERVAL`], which is saved on the SD card.
pub fn device() -> MutexGuard<'static, ()> {
    let guard = DEVICE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    SETTINGS.call_once(|| {
        let body = format!(r#"{{"playback":"sequential","interval":{}}}"#, PLAYBACK_INTERVAL.as_secs());
        let response = put("/api/settings", &body);
        assert_eq!(response.status, 200, "setting playback failed: {}", response.body);
    });
    guard
}

pub fn host() -> String {
    std::env::var("PIXEL_FRAME_HOST").unwrap_or_else(|_| "pixel-frame".to_string())
}

#[derive(Debug)]
pub struct Response {
    pub status: u16,
    pub content_type: String,
    pub body: String,
}

pub fn get(path: &str) -> Response {
    request("GET", path, None)
}

pub fn put(path: &str, body: &str) -> Response {
    request("PUT", path, Some(body))
}

pub fn request(method: &str, path: &str, body: Option<&str>) -> Response {
    let host = host();
    let address = if host.contains(':') { host.clone() } else { format!("{host}:80") };
    let socket_address = address
        .to_socket_addrs()
        .unwrap_or_else(|error| panic!("cannot resolve {address}: {error} (set PIXEL_FRAME_HOST to the frame's IP)"))
        .next()
        .unwrap_or_else(|| panic!("no address found for {address}"));
    let mut stream =
        TcpStream::connect_timeout(&socket_address, CONNECT_TIMEOUT).unwrap_or_else(|error| panic!("cannot connect to {address}: {error}"));
    stream.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
    stream.set_write_timeout(Some(IO_TIMEOUT)).unwrap();

    let mut request = format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n");
    if let Some(body) = body {
        request += &format!("Content-Type: application/json\r\nContent-Length: {}\r\n", body.len());
    }
    request += "\r\n";
    request += body.unwrap_or_default();
    stream.write_all(request.as_bytes()).unwrap();

    read_response(&mut stream).unwrap_or_else(|error| panic!("{method} {path}: {error}"))
}

/// Reads one response. The frame keeps the connection open, so the body ends after `Content-Length` bytes.
fn read_response(stream: &mut TcpStream) -> Result<Response, String> {
    let mut data = Vec::new();
    let mut chunk = [0u8; 1024];
    let header_end = loop {
        if let Some(position) = data.windows(4).position(|window| window == b"\r\n\r\n") {
            break position;
        }
        let read = stream.read(&mut chunk).map_err(|error| format!("reading header: {error}"))?;
        if read == 0 {
            return Err("connection closed before end of header".to_string());
        }
        data.extend_from_slice(&chunk[..read]);
    };

    let header = String::from_utf8_lossy(&data[..header_end]).into_owned();
    let mut lines = header.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let status = status_line
        .split(' ')
        .nth(1)
        .and_then(|status| status.parse().ok())
        .ok_or_else(|| format!("invalid status line {status_line:?}"))?;
    let mut content_type = String::new();
    let mut content_length = None;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            match name.trim().to_ascii_lowercase().as_str() {
                "content-type" => content_type = value.trim().to_string(),
                "content-length" => content_length = value.trim().parse::<usize>().ok(),
                _ => {}
            }
        }
    }
    let content_length = content_length.ok_or("missing Content-Length")?;

    let body_start = header_end + 4;
    while data.len() < body_start + content_length {
        let read = stream.read(&mut chunk).map_err(|error| format!("reading body: {error}"))?;
        if read == 0 {
            return Err("connection closed before end of body".to_string());
        }
        data.extend_from_slice(&chunk[..read]);
    }
    let body = String::from_utf8(data[body_start..body_start + content_length].to_vec()).map_err(|error| error.to_string())?;
    Ok(Response {
        status,
        content_type,
        body,
    })
}

/// Same order as `playback::compare_names` in the firmware: case-insensitive, digit runs compared by value,
/// ties broken by the raw bytes.
pub fn compare_names(left: &str, right: &str) -> std::cmp::Ordering {
    let (left, right) = (left.as_bytes(), right.as_bytes());
    let (mut left_index, mut right_index) = (0, 0);
    while left_index < left.len() && right_index < right.len() {
        let ordering = if left[left_index].is_ascii_digit() && right[right_index].is_ascii_digit() {
            let left_digits = digit_run(left, &mut left_index);
            let right_digits = digit_run(right, &mut right_index);
            left_digits
                .len()
                .cmp(&right_digits.len())
                .then_with(|| left_digits.cmp(right_digits))
        } else {
            let ordering = left[left_index].to_ascii_lowercase().cmp(&right[right_index].to_ascii_lowercase());
            left_index += 1;
            right_index += 1;
            ordering
        };
        if ordering.is_ne() {
            return ordering;
        }
    }
    (left.len() - left_index)
        .cmp(&(right.len() - right_index))
        .then_with(|| left.cmp(right))
}

fn digit_run<'a>(bytes: &'a [u8], index: &mut usize) -> &'a [u8] {
    let start = *index;
    while *index < bytes.len() && bytes[*index].is_ascii_digit() {
        *index += 1;
    }
    let digits = &bytes[start..*index];
    &digits[digits.iter().position(|digit| *digit != b'0').unwrap_or(digits.len())..]
}

/// Percent-encodes every byte except RFC 3986 unreserved characters.
pub fn encode_path_segment(segment: &str) -> String {
    segment
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => (byte as char).to_string(),
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

/// Returns the value of `"key":"value"` in a flat JSON object. Escape sequences are not decoded.
pub fn json_string(body: &str, key: &str) -> Option<String> {
    let rest = value_after_key(body, key)?.strip_prefix('"')?;
    Some(rest[..rest.find('"')?].to_string())
}

/// Returns the value of `"key":123` in a flat JSON object.
pub fn json_number(body: &str, key: &str) -> Option<usize> {
    let rest = value_after_key(body, key)?;
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    rest[..digits].parse().ok()
}

/// Returns the values of `"key":["a","b"]` in a flat JSON object. Escape sequences are not decoded.
pub fn json_string_array(body: &str, key: &str) -> Option<Vec<String>> {
    let rest = value_after_key(body, key)?.strip_prefix('[')?;
    let items = &rest[..rest.find(']')?];
    Some(
        items
            .split(',')
            .map(|item| item.trim().trim_matches('"').to_string())
            .filter(|item| !item.is_empty())
            .collect(),
    )
}

fn value_after_key<'a>(body: &'a str, key: &str) -> Option<&'a str> {
    let rest = &body[body.find(&format!("\"{key}\""))? + key.len() + 2..];
    Some(rest.trim_start().strip_prefix(':')?.trim_start())
}
