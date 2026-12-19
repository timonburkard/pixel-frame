use core::ops::ControlFlow;

use embassy_time::{Duration, Timer};

use super::{
    hub75, image, sd_card,
    st67_spi::{self, St67Spi},
};

const BUFFER_SIZE: usize = 2048;
const SOCKET_CHUNK_SIZE: usize = 1200;

const INDEX_HTML: &[u8] = br#"<!doctype html><html><head><meta charset="utf-8"><meta name="viewport" content="width=device-width"><title>Pixel Frame</title><style>body{font-family:sans-serif;margin:2rem}select,button{font-size:1.1rem;padding:.5rem;margin:.25rem}pre{color:#555}</style></head><body><h1>Pixel Frame</h1><label>Album <select id="album"></select></label><label>Image <select id="image"></select></label><button id="show">Show</button><pre id="status"></pre><script>
async function loadAlbums(){const r=await fetch('/api/albums');const d=await r.json();album.innerHTML=d.albums.map(x=>`<option>${x}</option>`).join('');await loadImages()}
async function loadImages(){const r=await fetch('/api/albums/'+encodeURIComponent(album.value));const d=await r.json();image.innerHTML=d.images.map(x=>`<option>${x}</option>`).join('')}
show.onclick=async()=>{const r=await fetch('/api/display',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({album:album.value,image:image.value})});status.textContent=await r.text()}
album.onchange=loadImages;loadAlbums();
</script></body></html>"#;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum Error {
    Transport,
    Command,
    Timeout,
    InvalidResponse,
}

pub async fn serve(
    module: &mut St67Spi<'_>,
    sd_ctx: &mut sd_card::SdContext<'_>,
    panel_top: &mut hub75::Panel,
    panel_bottom: &mut hub75::Panel,
    hub75_top: &mut hub75::Hub75,
    hub75_bottom: &mut hub75::Hub75,
) {
    if let Err(error) = configure_server(module).await {
        #[cfg(feature = "defmt")]
        defmt::error!("ST67 HTTP server setup failed: {:?}", error);
        return;
    }

    let mut request = [0u8; BUFFER_SIZE];
    let mut request_len = 0;
    let mut response = [0u8; BUFFER_SIZE];
    let mut scratch = [0u8; BUFFER_SIZE];
    let mut current_album = [0u8; 64];
    let mut current_album_len = copy_bytes(&mut current_album, b"album-01");
    let mut current_image = [0u8; 128];
    let mut current_image_len = copy_bytes(&mut current_image, b"image_0001.png");

    loop {
        if !module.is_ready() {
            Timer::after_millis(2).await;
            continue;
        }

        let exchange = match module.exchange(st67_spi::AT_TRAFFIC_TYPE, &[], &mut scratch).await {
            Ok(exchange) => exchange,
            Err(st67_spi::Error::NotReady) => continue,
            Err(error) => {
                #[cfg(feature = "defmt")]
                defmt::error!("ST67 server poll failed: {:?}", error);
                Timer::after_millis(10).await;
                continue;
            }
        };
        if exchange.response_type != st67_spi::AT_TRAFFIC_TYPE {
            continue;
        }
        if exchange.response_len != 0 {
            #[cfg(feature = "defmt")]
            defmt::info!(
                "ST67 server event ({} bytes): {}",
                exchange.response_len,
                core::str::from_utf8(&scratch[..exchange.response_len]).unwrap_or("?")
            );
        }

        if let Some((link_id, length)) = parse_ipd(&scratch[..exchange.response_len]) {
            match receive_data(module, link_id, length.min(SOCKET_CHUNK_SIZE), &mut scratch).await {
                Ok(received_len) => {
                    if request_len + received_len <= request.len() {
                        request[request_len..request_len + received_len].copy_from_slice(&scratch[..received_len]);
                        request_len += received_len;
                    } else {
                        request_len = 0;
                    }
                }
                Err(error) => {
                    #[cfg(feature = "defmt")]
                    defmt::error!("ST67 socket receive failed: {:?}", error);
                }
            }

            if let Some(request_end) = complete_request(&request[..request_len]) {
                let response_len = handle_request(
                    &request[..request_end],
                    &mut response,
                    sd_ctx,
                    panel_top,
                    panel_bottom,
                    hub75_top,
                    hub75_bottom,
                    &mut current_album,
                    &mut current_album_len,
                    &mut current_image,
                    &mut current_image_len,
                );
                if let Err(error) = send_http_response(module, link_id, &response[..response_len]).await {
                    #[cfg(feature = "defmt")]
                    defmt::error!("ST67 HTTP response failed: {:?}", error);
                }
                request_len = 0;
            }
        }
        Timer::after_millis(2).await;
    }
}

async fn configure_server(module: &mut St67Spi<'_>) -> Result<(), Error> {
    let mut ip_response = [0u8; BUFFER_SIZE];
    if let Ok(ip_len) = send_command(module, b"AT+CIPSTA?\r\n", b"OK\r\n", &mut ip_response, Duration::from_secs(3)).await {
        #[cfg(feature = "defmt")]
        defmt::info!(
            "ST67 station address: {}",
            core::str::from_utf8(&ip_response[..ip_len]).unwrap_or("?")
        );
    }

    for command in [
        &b"AT+CIPMUX=1\r\n"[..],
        &b"AT+CIPRECVMODE=1\r\n"[..],
        &b"AT+CIPDINFO=1\r\n"[..],
        &b"AT+CIPRECVBUF=0,4096\r\n"[..],
        &b"AT+CIPSERVERMAXCONN=1\r\n"[..],
        &b"AT+CIPSERVER=1,80,\"TCP\",0,0\r\n"[..],
    ] {
        let mut response = [0u8; BUFFER_SIZE];
        send_command(module, command, b"OK\r\n", &mut response, Duration::from_secs(3)).await?;
    }
    #[cfg(feature = "defmt")]
    defmt::info!("ST67 HTTP server listening on port 80");
    Ok(())
}

async fn send_command(
    module: &mut St67Spi<'_>,
    command: &[u8],
    expected: &[u8],
    response: &mut [u8],
    timeout: Duration,
) -> Result<usize, Error> {
    let mut poll_buffer = [0u8; BUFFER_SIZE];
    let exchange = module
        .exchange(st67_spi::AT_TRAFFIC_TYPE, command, response)
        .await
        .map_err(|_| Error::Transport)?;
    if exchange.response_type != st67_spi::AT_TRAFFIC_TYPE || !exchange.tx_accepted {
        return Err(Error::Command);
    }

    let mut len = exchange.response_len;
    let deadline = embassy_time::Instant::now() + timeout;
    loop {
        if contains(&response[..len], b"ERROR\r\n") {
            return Err(Error::Command);
        }
        if contains(&response[..len], expected) {
            return Ok(len);
        }
        if embassy_time::Instant::now() >= deadline {
            return Err(Error::Timeout);
        }
        if !module.is_ready() {
            Timer::after_millis(2).await;
            continue;
        }
        let exchange = match module.exchange(st67_spi::AT_TRAFFIC_TYPE, &[], &mut poll_buffer).await {
            Ok(exchange) => exchange,
            Err(st67_spi::Error::NotReady) => continue,
            Err(_) => return Err(Error::Transport),
        };
        if len + exchange.response_len > response.len() {
            return Err(Error::InvalidResponse);
        }
        response[len..len + exchange.response_len].copy_from_slice(&poll_buffer[..exchange.response_len]);
        len += exchange.response_len;
    }
}

fn parse_ipd(event: &[u8]) -> Option<(usize, usize)> {
    let prefix = find(event, b"+IPD:")?;
    let rest = &event[prefix + 5..];
    let comma = find(rest, b",")?;
    let link_id = parse_decimal(&rest[..comma])?;
    let length_rest = &rest[comma + 1..];
    let length_end = length_rest
        .iter()
        .position(|byte| *byte == b',' || *byte == b'\r' || *byte == b'\n')
        .unwrap_or(length_rest.len());
    let length = parse_decimal(&length_rest[..length_end])?;
    Some((link_id, length))
}

async fn receive_data(module: &mut St67Spi<'_>, link_id: usize, length: usize, output: &mut [u8]) -> Result<usize, Error> {
    let mut command = [0u8; 32];
    let mut command_len = append_text(&mut command, 0, b"AT+CIPRECVDATA=");
    command_len = append_decimal(&mut command, command_len, link_id);
    command_len = append_byte(&mut command, command_len, b',');
    command_len = append_decimal(&mut command, command_len, length);
    command_len = append_text(&mut command, command_len, b"\r\n");

    let mut response = [0u8; BUFFER_SIZE];
    let response_len = send_command(
        module,
        &command[..command_len],
        b"\r\nOK\r\n",
        &mut response,
        Duration::from_secs(3),
    )
    .await?;
    let response = &response[..response_len];
    let prefix = find(response, b"+CIPRECVDATA:").ok_or(Error::InvalidResponse)?;
    let rest = &response[prefix + 13..];
    let comma = find(rest, b",").ok_or(Error::InvalidResponse)?;
    let actual_len = parse_decimal(&rest[..comma]).ok_or(Error::InvalidResponse)?;
    if actual_len > length || actual_len > output.len() {
        return Err(Error::InvalidResponse);
    }
    let data = &rest[comma + 1..comma + 1 + actual_len];
    output[..actual_len].copy_from_slice(data);
    Ok(actual_len)
}

fn complete_request(request: &[u8]) -> Option<usize> {
    let header_end = find(request, b"\r\n\r\n")?;
    let header = &request[..header_end];
    if let Some(content_length) = header_content_length(header) {
        let body_start = header_end + 4;
        return (request.len() >= body_start + content_length).then_some(body_start + content_length);
    }
    Some(header_end + 4)
}

fn header_content_length(header: &[u8]) -> Option<usize> {
    let lower = b"content-length:";
    let mut index = 0;
    while index + lower.len() <= header.len() {
        if ascii_case_equal(&header[index..index + lower.len()], lower) {
            let mut start = index + lower.len();
            while start < header.len() && (header[start] == b' ' || header[start] == b'\t') {
                start += 1;
            }
            let end = header[start..]
                .iter()
                .position(|byte| *byte == b'\r')
                .unwrap_or(header.len() - start);
            return parse_decimal(trim_ascii(&header[start..start + end]));
        }
        index += 1;
    }
    None
}

fn handle_request(
    request: &[u8],
    response: &mut [u8],
    sd_ctx: &mut sd_card::SdContext<'_>,
    panel_top: &mut hub75::Panel,
    panel_bottom: &mut hub75::Panel,
    hub75_top: &mut hub75::Hub75,
    hub75_bottom: &mut hub75::Hub75,
    current_album: &mut [u8; 64],
    current_album_len: &mut usize,
    current_image: &mut [u8; 128],
    current_image_len: &mut usize,
) -> usize {
    let line_end = find(request, b"\r\n").unwrap_or(request.len());
    let mut parts = request[..line_end].split(|byte| *byte == b' ');
    let method = parts.next().unwrap_or(&[]);
    let path = parts.next().unwrap_or(&[]);
    #[cfg(feature = "defmt")]
    defmt::info!(
        "ST67 HTTP request: {} {}",
        core::str::from_utf8(method).unwrap_or("?"),
        core::str::from_utf8(path).unwrap_or("?")
    );

    if method == b"GET" && (path == b"/" || path == b"/index.html") {
        return http_response(response, b"200 OK", b"text/html", INDEX_HTML);
    }
    if method == b"GET" && path == b"/api/albums" {
        let mut body = [0u8; BUFFER_SIZE];
        let mut body_len = append_text(&mut body, 0, b"{\"albums\":[");
        let mut first = true;
        let _ = sd_card::list_albums(sd_ctx, |album| {
            if !first {
                body_len = append_byte(&mut body, body_len, b',');
            }
            body_len = append_byte(&mut body, body_len, b'"');
            body_len = append_text(&mut body, body_len, album.as_bytes());
            body_len = append_byte(&mut body, body_len, b'"');
            first = false;
            ControlFlow::<()>::Continue(())
        });
        body_len = append_text(&mut body, body_len, b"]}");
        return http_response(response, b"200 OK", b"application/json", &body[..body_len]);
    }
    if method == b"GET" && path.starts_with(b"/api/albums/") {
        let album_bytes = &path[b"/api/albums/".len()..];
        let album = match core::str::from_utf8(album_bytes) {
            Ok(album) => album,
            Err(_) => return http_response(response, b"400 Bad Request", b"text/plain", b"invalid album"),
        };
        let mut body = [0u8; BUFFER_SIZE];
        let mut body_len = append_text(&mut body, 0, b"{\"album\":\"");
        body_len = append_text(&mut body, body_len, album.as_bytes());
        body_len = append_text(&mut body, body_len, b"\",\"images\":[");
        let mut first = true;
        let _ = sd_card::list_images(sd_ctx, album, |name| {
            if !first {
                body_len = append_byte(&mut body, body_len, b',');
            }
            body_len = append_byte(&mut body, body_len, b'"');
            body_len = append_text(&mut body, body_len, name.as_bytes());
            body_len = append_byte(&mut body, body_len, b'"');
            first = false;
            ControlFlow::<()>::Continue(())
        });
        body_len = append_text(&mut body, body_len, b"]}");
        return http_response(response, b"200 OK", b"application/json", &body[..body_len]);
    }
    if method == b"POST" && path == b"/api/display" {
        let body_start = find(request, b"\r\n\r\n").map(|index| index + 4).unwrap_or(request.len());
        let body = &request[body_start..];
        #[cfg(feature = "defmt")]
        defmt::info!("ST67 display body: {}", core::str::from_utf8(body).unwrap_or("?"));
        if let (Some(album), Some(image_name)) = (json_string(body, b"album"), json_string(body, b"image")) {
            let album = match core::str::from_utf8(album) {
                Ok(album) => album,
                Err(_) => return http_response(response, b"400 Bad Request", b"text/plain", b"invalid album"),
            };
            let image_name = match core::str::from_utf8(image_name) {
                Ok(image_name) => image_name,
                Err(_) => return http_response(response, b"400 Bad Request", b"text/plain", b"invalid image"),
            };
            match image::load(sd_ctx, album, image_name, panel_top, panel_bottom) {
                Ok(_) => {
                    refresh_panels(panel_top, panel_bottom, hub75_top, hub75_bottom);
                    *current_album_len = copy_bytes(current_album, album.as_bytes());
                    *current_image_len = copy_bytes(current_image, image_name.as_bytes());
                    return http_response(response, b"200 OK", b"application/json", br#"{"status":"ok"}"#);
                }
                Err(_) => return http_response(response, b"404 Not Found", b"application/json", br#"{"status":"not_found"}"#),
            }
        }
        return http_response(response, b"400 Bad Request", b"application/json", br#"{"status":"bad_request"}"#);
    }
    http_response(response, b"404 Not Found", b"text/plain", b"not found")
}

fn refresh_panels(
    panel_top: &mut hub75::Panel,
    panel_bottom: &mut hub75::Panel,
    hub75_top: &mut hub75::Hub75,
    hub75_bottom: &mut hub75::Hub75,
) {
    let memory_top = hub75::scan_memory_top();
    hub75_top.refresh_memory(panel_top, memory_top);
    hub75_top.start_dma(memory_top);
    let memory_bottom = hub75::scan_memory_bottom();
    hub75_bottom.refresh_memory(panel_bottom, memory_bottom);
    hub75_bottom.start_dma(memory_bottom);
}

fn json_string<'a>(body: &'a [u8], key: &[u8]) -> Option<&'a [u8]> {
    let key_index = find(body, key)?;
    let mut cursor = key_index + key.len();
    while cursor < body.len() && body[cursor] != b':' {
        cursor += 1;
    }
    cursor += 1;
    while cursor < body.len() && (body[cursor] == b' ' || body[cursor] == b'\t') {
        cursor += 1;
    }
    if cursor < body.len() && body[cursor] == b'"' {
        cursor += 1;
        let end = body[cursor..].iter().position(|byte| *byte == b'"')?;
        return Some(&body[cursor..cursor + end]);
    }
    let end = body[cursor..]
        .iter()
        .position(|byte| *byte == b',' || *byte == b'}' || *byte == b'\r' || *byte == b'\n')
        .unwrap_or(body.len() - cursor);
    Some(&body[cursor..cursor + end])
}

fn http_response(response: &mut [u8], status: &[u8], content_type: &[u8], body: &[u8]) -> usize {
    let mut len = append_text(response, 0, b"HTTP/1.1 ");
    len = append_text(response, len, status);
    len = append_text(response, len, b"\r\nContent-Type: ");
    len = append_text(response, len, content_type);
    len = append_text(response, len, b"\r\nContent-Length: ");
    len = append_decimal(response, len, body.len());
    len = append_text(response, len, b"\r\nConnection: close\r\n\r\n");
    if len + body.len() <= response.len() {
        response[len..len + body.len()].copy_from_slice(body);
        len += body.len();
    }
    len
}

async fn send_http_response(module: &mut St67Spi<'_>, link_id: usize, response: &[u8]) -> Result<(), Error> {
    let mut offset = 0;
    while offset < response.len() {
        let chunk_len = (response.len() - offset).min(SOCKET_CHUNK_SIZE);
        let mut command = [0u8; 32];
        let mut command_len = append_text(&mut command, 0, b"AT+CIPSEND=");
        command_len = append_decimal(&mut command, command_len, link_id);
        command_len = append_byte(&mut command, command_len, b',');
        command_len = append_decimal(&mut command, command_len, chunk_len);
        command_len = append_text(&mut command, command_len, b"\r\n");

        let mut scratch = [0u8; BUFFER_SIZE];
        send_command(module, &command[..command_len], b">", &mut scratch, Duration::from_secs(3)).await?;
        let exchange = module
            .exchange(st67_spi::AT_TRAFFIC_TYPE, &response[offset..offset + chunk_len], &mut scratch)
            .await
            .map_err(|_| Error::Transport)?;
        if !exchange.tx_accepted {
            return Err(Error::Command);
        }
        let mut sent_len = exchange.response_len;
        let deadline = embassy_time::Instant::now() + Duration::from_secs(3);
        loop {
            if contains(&scratch[..sent_len], b"SEND OK") {
                break;
            }
            if contains(&scratch[..sent_len], b"ERROR\r\n") {
                return Err(Error::Command);
            }
            if embassy_time::Instant::now() >= deadline {
                return Err(Error::Timeout);
            }
            if !module.is_ready() {
                Timer::after_millis(2).await;
                continue;
            }
            let mut poll = [0u8; BUFFER_SIZE];
            let exchange = match module.exchange(st67_spi::AT_TRAFFIC_TYPE, &[], &mut poll).await {
                Ok(exchange) => exchange,
                Err(st67_spi::Error::NotReady) => continue,
                Err(_) => return Err(Error::Transport),
            };
            if sent_len + exchange.response_len > scratch.len() {
                return Err(Error::InvalidResponse);
            }
            scratch[sent_len..sent_len + exchange.response_len].copy_from_slice(&poll[..exchange.response_len]);
            sent_len += exchange.response_len;
        }
        offset += chunk_len;
    }
    Ok(())
}

fn ascii_case_equal(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len() && left.iter().zip(right).all(|(left, right)| left.eq_ignore_ascii_case(right))
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    find(haystack, needle).is_some()
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|window| window == needle)
}

fn append_text(destination: &mut [u8], mut used: usize, text: &[u8]) -> usize {
    destination[used..used + text.len()].copy_from_slice(text);
    used += text.len();
    used
}

fn append_byte(destination: &mut [u8], mut used: usize, byte: u8) -> usize {
    destination[used] = byte;
    used += 1;
    used
}

fn copy_bytes(destination: &mut [u8], source: &[u8]) -> usize {
    let length = source.len().min(destination.len());
    destination[..length].copy_from_slice(&source[..length]);
    length
}

fn append_decimal(destination: &mut [u8], mut used: usize, mut value: usize) -> usize {
    let mut digits = [0u8; 20];
    let mut count = 0;
    if value == 0 {
        digits[0] = b'0';
        count = 1;
    } else {
        while value != 0 {
            digits[count] = b'0' + (value % 10) as u8;
            count += 1;
            value /= 10;
        }
    }
    while count != 0 {
        count -= 1;
        used = append_byte(destination, used, digits[count]);
    }
    used
}

fn parse_decimal(bytes: &[u8]) -> Option<usize> {
    let mut value = 0usize;
    if bytes.is_empty() {
        return None;
    }
    for byte in bytes {
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value.checked_mul(10)?.checked_add((byte - b'0') as usize)?;
    }
    Some(value)
}

fn trim_ascii(mut bytes: &[u8]) -> &[u8] {
    while bytes.first().is_some_and(|byte| byte.is_ascii_whitespace()) {
        bytes = &bytes[1..];
    }
    while bytes.last().is_some_and(|byte| byte.is_ascii_whitespace()) {
        bytes = &bytes[..bytes.len() - 1];
    }
    bytes
}
