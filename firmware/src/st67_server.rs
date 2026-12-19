use core::ops::ControlFlow;

use embassy_time::{Duration, Instant, Timer};

use super::{
    hub75, image, playback, sd_card,
    st67_spi::{self, St67Spi},
};

const BUFFER_SIZE: usize = 2048;
const SOCKET_CHUNK_SIZE: usize = 1200;
const NAME_SIZE: usize = 128;
// Sent in DHCP requests; at most 32 characters.
const SET_HOSTNAME_COMMAND: &[u8] = b"AT+CWHOSTNAME=\"pixel-frame\"\r\n";

const INDEX_HTML: &[u8] = br#"<!doctype html><html><head><meta charset="utf-8"><meta name="viewport" content="width=device-width"><title>Pixel Frame</title><style>body{font-family:sans-serif;margin:2rem}select,button{font-size:1.1rem;padding:.5rem;margin:.25rem}pre{color:#555}</style></head><body><h1>Pixel Frame</h1><label>Album <select id="album"></select></label><label>Image <select id="image"></select></label><button id="display">Display</button><pre id="result"></pre><script>
const byName=(a,b)=>a.localeCompare(b,undefined,{numeric:true,sensitivity:'base'});
async function loadAlbums(){const d=await(await fetch('/api/albums')).json();const current=await(await fetch('/api/display')).json();album.innerHTML=d.albums.sort(byName).map(x=>`<option>${x}</option>`).join('');album.value=current.album;if(album.selectedIndex<0)album.selectedIndex=0;await loadImages()}
async function loadImages(){const d=await(await fetch('/api/albums/'+encodeURIComponent(album.value))).json();image.innerHTML='<option value=""></option>'+d.images.sort(byName).map(x=>`<option>${x}</option>`).join('')}
display.onclick=async()=>{const b={album:album.value};if(image.value)b.image=image.value;const r=await fetch('/api/display',{method:'PUT',headers:{'Content-Type':'application/json'},body:JSON.stringify(b)});result.textContent=await r.text()}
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

struct Display<'a> {
    panel_top: &'a mut hub75::Panel,
    panel_bottom: &'a mut hub75::Panel,
    hub75_top: &'a mut hub75::Hub75,
    hub75_bottom: &'a mut hub75::Hub75,
}

impl Display<'_> {
    fn refresh(&mut self) {
        let memory_top = hub75::scan_memory_top();
        self.hub75_top.refresh_memory(self.panel_top, memory_top);
        self.hub75_top.start_dma(memory_top);
        let memory_bottom = hub75::scan_memory_bottom();
        self.hub75_bottom.refresh_memory(self.panel_bottom, memory_bottom);
        self.hub75_bottom.start_dma(memory_bottom);
    }
}

/// The album and image currently shown on the display.
struct Selection {
    album: [u8; NAME_SIZE],
    album_len: usize,
    image: [u8; NAME_SIZE],
    image_len: usize,
    /// When the playback interval for the current image started.
    shown_at: Instant,
}

impl Selection {
    fn new(album: &[u8], image: &[u8]) -> Self {
        let mut selection = Self {
            album: [0; NAME_SIZE],
            album_len: 0,
            image: [0; NAME_SIZE],
            image_len: 0,
            shown_at: Instant::now(),
        };
        selection.set(album, image);
        selection
    }

    fn set(&mut self, album: &[u8], image: &[u8]) {
        self.album_len = copy_bytes(&mut self.album, album);
        self.image_len = copy_bytes(&mut self.image, image);
        self.shown_at = Instant::now();
    }

    fn album(&self) -> &[u8] {
        &self.album[..self.album_len]
    }

    fn image(&self) -> &[u8] {
        &self.image[..self.image_len]
    }
}

/// Shows the first image of `album` that follows `after` (or the album's first image) and loads successfully.
///
/// Each image is tried at most once. Stops without changing the display when it would come back
/// to `after` or to the first image it tried. Writes the shown image's name into `shown` and returns its length.
fn show_next_image(
    sd_ctx: &mut sd_card::SdContext<'_>,
    display: &mut Display<'_>,
    album: &str,
    after: Option<&[u8]>,
    shown: &mut [u8; NAME_SIZE],
) -> Option<usize> {
    let mut position = [0u8; NAME_SIZE];
    let mut position_len = after.map(|after| copy_bytes(&mut position, after));
    let mut first_tried = [0u8; NAME_SIZE];
    let mut first_tried_len = None;
    loop {
        let candidate_len = playback::next_image(sd_ctx, album, position_len.map(|len| &position[..len]), shown)?;
        let candidate = &shown[..candidate_len];
        if after == Some(candidate) || first_tried_len.is_some_and(|len| &first_tried[..len] == candidate) {
            return None;
        }
        if first_tried_len.is_none() {
            first_tried_len = Some(copy_bytes(&mut first_tried, candidate));
        }
        let name = core::str::from_utf8(candidate).ok()?;
        if image::load(sd_ctx, album, name, display.panel_top, display.panel_bottom).is_ok() {
            display.refresh();
            return Some(candidate_len);
        }
        #[cfg(feature = "defmt")]
        defmt::warn!("Skipping image that failed to load: {}/{}", album, name);
        position_len = Some(copy_bytes(&mut position, candidate));
    }
}

/// Advances to the next image of the current album once the playback interval has passed.
fn advance_playback(sd_ctx: &mut sd_card::SdContext<'_>, display: &mut Display<'_>, selection: &mut Selection) {
    if playback::SETTINGS.playback != playback::Playback::Sequential || selection.shown_at.elapsed() < playback::SETTINGS.interval {
        return;
    }
    let mut album = [0u8; NAME_SIZE];
    let album_len = copy_bytes(&mut album, selection.album());
    let Ok(album) = core::str::from_utf8(&album[..album_len]) else {
        return;
    };
    let mut image = [0u8; NAME_SIZE];
    match show_next_image(sd_ctx, display, album, Some(selection.image()), &mut image) {
        Some(image_len) => selection.set(album.as_bytes(), &image[..image_len]),
        // Nothing else to show; try again after the next interval.
        None => selection.shown_at = Instant::now(),
    }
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
    let mut display = Display {
        panel_top,
        panel_bottom,
        hub75_top,
        hub75_bottom,
    };
    let mut selection = Selection::new(b"album_01", b"image_0001.png");

    loop {
        advance_playback(sd_ctx, &mut display, &mut selection);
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
                let response_len = handle_request(&request[..request_end], &mut response, sd_ctx, &mut display, &mut selection);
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

/// Sets the hostname the module reports via DHCP, so it must run before the IP is assigned.
/// Returns whether `+CW:GOTIP` arrived while waiting for the reply.
pub async fn set_hostname(module: &mut St67Spi<'_>) -> Result<bool, Error> {
    let mut response = [0u8; BUFFER_SIZE];
    let response_len = send_command(module, SET_HOSTNAME_COMMAND, b"OK\r\n", &mut response, Duration::from_secs(3)).await?;
    Ok(contains(&response[..response_len], b"+CW:GOTIP"))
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
    display: &mut Display<'_>,
    selection: &mut Selection,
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
            body_len = append_json_string(&mut body, body_len, album.as_bytes());
            first = false;
            ControlFlow::<()>::Continue(())
        });
        body_len = append_text(&mut body, body_len, b"]}");
        return http_response(response, b"200 OK", b"application/json", &body[..body_len]);
    }
    if method == b"GET" && path.starts_with(b"/api/albums/") {
        let mut album_buffer = [0u8; NAME_SIZE];
        let album = match percent_decode(&path[b"/api/albums/".len()..], &mut album_buffer) {
            Some(album) if is_valid_name(album) => album,
            _ => return http_response(response, b"400 Bad Request", b"text/plain", b"invalid album"),
        };
        let mut body = [0u8; BUFFER_SIZE];
        let mut body_len = append_text(&mut body, 0, b"{\"album\":");
        body_len = append_json_string(&mut body, body_len, album.as_bytes());
        body_len = append_text(&mut body, body_len, b",\"images\":[");
        let mut first = true;
        let _ = sd_card::list_images(sd_ctx, album, |name| {
            if !first {
                body_len = append_byte(&mut body, body_len, b',');
            }
            body_len = append_json_string(&mut body, body_len, name.as_bytes());
            first = false;
            ControlFlow::<()>::Continue(())
        });
        body_len = append_text(&mut body, body_len, b"]}");
        return http_response(response, b"200 OK", b"application/json", &body[..body_len]);
    }
    if path == b"/api/display" {
        if method == b"GET" {
            let mut body = [0u8; BUFFER_SIZE];
            let mut body_len = append_text(&mut body, 0, b"{\"album\":");
            body_len = append_json_string(&mut body, body_len, selection.album());
            body_len = append_text(&mut body, body_len, b",\"image\":");
            body_len = append_json_string(&mut body, body_len, selection.image());
            body_len = append_byte(&mut body, body_len, b'}');
            return http_response(response, b"200 OK", b"application/json", &body[..body_len]);
        }
        if method != b"PUT" {
            return http_response(response, b"405 Method Not Allowed", b"text/plain", b"method not allowed");
        }
        let body_start = find(request, b"\r\n\r\n").map(|index| index + 4).unwrap_or(request.len());
        let body = &request[body_start..];
        #[cfg(feature = "defmt")]
        defmt::info!("ST67 display body: {}", core::str::from_utf8(body).unwrap_or("?"));
        let mut album_buffer = [0u8; NAME_SIZE];
        let mut image_buffer = [0u8; NAME_SIZE];
        let (album, image_name) = match parse_display_request(body, &mut album_buffer, &mut image_buffer) {
            Some((album, image_name)) if is_valid_name(album) && image_name.is_none_or(is_valid_name) => (album, image_name),
            _ => return http_response(response, b"400 Bad Request", b"application/json", br#"{"status":"bad_request"}"#),
        };
        let mut first_image = [0u8; NAME_SIZE];
        let shown = match image_name {
            Some(image_name) => image::load(sd_ctx, album, image_name, display.panel_top, display.panel_bottom)
                .is_ok()
                .then(|| {
                    display.refresh();
                    image_name.as_bytes()
                }),
            None => show_next_image(sd_ctx, display, album, None, &mut first_image).map(|len| &first_image[..len]),
        };
        return match shown {
            Some(image_name) => {
                selection.set(album.as_bytes(), image_name);
                http_response(response, b"200 OK", b"application/json", br#"{"status":"ok"}"#)
            }
            None => http_response(response, b"404 Not Found", b"application/json", br#"{"status":"not_found"}"#),
        };
    }
    http_response(response, b"404 Not Found", b"text/plain", b"not found")
}

fn is_valid_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\'])
}

fn percent_decode<'a>(input: &[u8], output: &'a mut [u8]) -> Option<&'a str> {
    let mut len = 0;
    let mut index = 0;
    while index < input.len() {
        let byte = if input[index] == b'%' {
            let high = hex_value(*input.get(index + 1)?)?;
            let low = hex_value(*input.get(index + 2)?)?;
            index += 3;
            high << 4 | low
        } else {
            index += 1;
            input[index - 1]
        };
        *output.get_mut(len)? = byte;
        len += 1;
    }
    core::str::from_utf8(&output[..len]).ok()
}

fn hex_value(byte: u8) -> Option<u8> {
    (byte as char).to_digit(16).map(|digit| digit as u8)
}

/// Parses `{"album": "...", "image": "..."}` where `image` is optional. Other members with string or scalar values are ignored.
fn parse_display_request<'a>(body: &[u8], album_output: &'a mut [u8], image_output: &'a mut [u8]) -> Option<(&'a str, Option<&'a str>)> {
    let mut reader = JsonReader { bytes: body, position: 0 };
    let mut album_len = None;
    let mut image_len = None;
    reader.expect(b'{')?;
    if reader.peek()? == b'}' {
        reader.position += 1;
    } else {
        loop {
            let mut key = [0u8; 8];
            let key_len = reader.string(&mut key)?;
            let key = key.get(..key_len).unwrap_or(&[]);
            reader.expect(b':')?;
            match key {
                b"album" => album_len = Some(reader.string(album_output)?),
                b"image" => image_len = Some(reader.string(image_output)?),
                _ => reader.skip_value()?,
            }
            match reader.next()? {
                b',' => continue,
                b'}' => break,
                _ => return None,
            }
        }
    }
    reader.skip_whitespace();
    if reader.position != body.len() {
        return None;
    }
    let album = core::str::from_utf8(album_output.get(..album_len?)?).ok()?;
    let image = match image_len {
        Some(image_len) => Some(core::str::from_utf8(image_output.get(..image_len)?).ok()?),
        None => None,
    };
    Some((album, image))
}

struct JsonReader<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl JsonReader<'_> {
    fn skip_whitespace(&mut self) {
        while self
            .bytes
            .get(self.position)
            .is_some_and(|byte| matches!(byte, b' ' | b'\t' | b'\r' | b'\n'))
        {
            self.position += 1;
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_whitespace();
        self.bytes.get(self.position).copied()
    }

    fn next(&mut self) -> Option<u8> {
        let byte = self.peek()?;
        self.position += 1;
        Some(byte)
    }

    fn expect(&mut self, expected: u8) -> Option<()> {
        (self.next()? == expected).then_some(())
    }

    /// Decodes a JSON string into `output` and returns its full decoded length,
    /// which exceeds `output.len()` if the string did not fit.
    fn string(&mut self, output: &mut [u8]) -> Option<usize> {
        self.expect(b'"')?;
        let mut len = 0;
        loop {
            let byte = *self.bytes.get(self.position)?;
            self.position += 1;
            let mut utf8 = [0u8; 4];
            let utf8_len = match byte {
                b'"' => return Some(len),
                b'\\' => {
                    let escape = *self.bytes.get(self.position)?;
                    self.position += 1;
                    let character = match escape {
                        b'"' | b'\\' | b'/' => escape as char,
                        b'b' => '\u{8}',
                        b'f' => '\u{c}',
                        b'n' => '\n',
                        b'r' => '\r',
                        b't' => '\t',
                        b'u' => {
                            let digits = self.bytes.get(self.position..self.position + 4)?;
                            self.position += 4;
                            let code = digits
                                .iter()
                                .try_fold(0u32, |code, digit| Some(code << 4 | hex_value(*digit)? as u32))?;
                            // Surrogate pairs are rejected; file names outside the BMP are not supported.
                            char::from_u32(code)?
                        }
                        _ => return None,
                    };
                    character.encode_utf8(&mut utf8).len()
                }
                0x00..=0x1f => return None,
                _ => {
                    utf8[0] = byte;
                    1
                }
            };
            for byte in &utf8[..utf8_len] {
                if let Some(slot) = output.get_mut(len) {
                    *slot = *byte;
                }
                len += 1;
            }
        }
    }

    fn skip_value(&mut self) -> Option<()> {
        if self.peek()? == b'"' {
            self.string(&mut [])?;
            return Some(());
        }
        let start = self.position;
        while self
            .bytes
            .get(self.position)
            .is_some_and(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'+' | b'.'))
        {
            self.position += 1;
        }
        (self.position != start).then_some(())
    }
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

fn append_json_string(destination: &mut [u8], mut used: usize, text: &[u8]) -> usize {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    used = append_byte(destination, used, b'"');
    for &byte in text {
        used = match byte {
            b'"' | b'\\' => append_text(destination, used, &[b'\\', byte]),
            0x00..=0x1f => append_text(
                destination,
                used,
                &[b'\\', b'u', b'0', b'0', HEX[(byte >> 4) as usize], HEX[(byte & 0x0f) as usize]],
            ),
            _ => append_byte(destination, used, byte),
        };
    }
    append_byte(destination, used, b'"')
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
