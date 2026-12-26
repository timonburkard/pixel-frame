use core::ops::ControlFlow;

use embassy_time::{Duration, Instant, Timer};

use super::{
    hub75, image, json, playback, sd_card,
    st67_spi::{self, St67Spi},
};

const BUFFER_SIZE: usize = 2048;
const SOCKET_CHUNK_SIZE: usize = 1200;
const NAME_SIZE: usize = 128;
// Images rarely change; lets the browser reuse gallery thumbnails instead of reloading them over the slow link.
const IMAGE_CACHE_HEADER: &[u8] = b"Cache-Control: max-age=600\r\n";
// Bounds the work per request or playback step when images fail to load (random mode may repeat candidates).
const MAX_LOAD_ATTEMPTS: usize = 16;
// Largest `?limit=` for image lists; each kept name needs NAME_SIZE bytes of stack.
const MAX_LIST_LIMIT: usize = 8;
// A request whose data stops arriving is answered with 408 and dropped after this time.
const INCOMPLETE_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
// Sent in DHCP requests; at most 32 characters.
const SET_HOSTNAME_COMMAND: &[u8] = b"AT+CWHOSTNAME=\"pixel-frame\"\r\n";

const INDEX_HTML: &[u8] = include_bytes!("../web/index.html");
const UPLOAD_HTML: &[u8] = include_bytes!("../web/upload.html");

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
    actual_album: [u8; NAME_SIZE],
    actual_album_len: usize,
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
            actual_album: [0; NAME_SIZE],
            actual_album_len: 0,
            image: [0; NAME_SIZE],
            image_len: 0,
            shown_at: Instant::now(),
        };
        selection.set(album, image);
        selection
    }

    fn set(&mut self, album: &[u8], image: &[u8]) {
        self.album_len = copy_bytes(&mut self.album, album);
        self.actual_album_len = copy_bytes(&mut self.actual_album, album);
        self.image_len = copy_bytes(&mut self.image, image);
        self.shown_at = Instant::now();
    }

    fn set_all(&mut self, actual_album: &[u8], image: &[u8]) {
        self.album_len = copy_bytes(&mut self.album, b"*");
        self.actual_album_len = copy_bytes(&mut self.actual_album, actual_album);
        self.image_len = copy_bytes(&mut self.image, image);
        self.shown_at = Instant::now();
    }

    fn album(&self) -> &[u8] {
        &self.album[..self.album_len]
    }

    fn image(&self) -> &[u8] {
        &self.image[..self.image_len]
    }

    fn actual_album(&self) -> &[u8] {
        &self.actual_album[..self.actual_album_len]
    }
}

/// Shows the image of `album` that the player picks after `after` (without `after`: the album's first image,
/// or a random one in random mode), skipping images that fail to load.
///
/// Stops without changing the display when it would come back to `after` or to the first image it tried,
/// or after [`MAX_LOAD_ATTEMPTS`]. Writes the shown image's name into `shown` and returns its length.
fn show_next_image(
    sd_ctx: &mut sd_card::SdContext<'_>,
    display: &mut Display<'_>,
    player: &mut playback::Player,
    album: &str,
    after: Option<&[u8]>,
    shown: &mut [u8; NAME_SIZE],
) -> Option<usize> {
    let mut position = [0u8; NAME_SIZE];
    let mut position_len = after.map(|after| copy_bytes(&mut position, after));
    let mut first_tried = [0u8; NAME_SIZE];
    let mut first_tried_len = None;
    for _ in 0..MAX_LOAD_ATTEMPTS {
        let candidate_len = player.pick(sd_ctx, album, position_len.map(|len| &position[..len]), shown)?;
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
    None
}

/// Shows the next album/image pair across every album, skipping images that fail to load.
fn show_next_all_image(
    sd_ctx: &mut sd_card::SdContext<'_>,
    display: &mut Display<'_>,
    player: &mut playback::Player,
    after_album: Option<&[u8]>,
    after_image: Option<&[u8]>,
    shown_album: &mut [u8; NAME_SIZE],
    shown_image: &mut [u8; NAME_SIZE],
) -> Option<(usize, usize)> {
    let mut position_album = [0u8; NAME_SIZE];
    let mut position_image = [0u8; NAME_SIZE];
    let mut position_album_len = after_album.map(|album| copy_bytes(&mut position_album, album));
    let mut position_image_len = after_image.map(|image| copy_bytes(&mut position_image, image));
    let mut first_tried_album = [0u8; NAME_SIZE];
    let mut first_tried_image = [0u8; NAME_SIZE];
    let mut first_tried = None;
    for _ in 0..MAX_LOAD_ATTEMPTS {
        let (album_len, image_len) = player.pick_all(
            sd_ctx,
            position_album_len.map(|len| &position_album[..len]),
            position_image_len.map(|len| &position_image[..len]),
            shown_album,
            shown_image,
        )?;
        let album = core::str::from_utf8(&shown_album[..album_len]).ok()?;
        let image = core::str::from_utf8(&shown_image[..image_len]).ok()?;
        if after_album.is_some_and(|after| after == &shown_album[..album_len])
            && after_image.is_some_and(|after| after == &shown_image[..image_len])
        {
            return None;
        }
        if first_tried.is_some_and(|(album_len, image_len): (usize, usize)| {
            &first_tried_album[..album_len] == &shown_album[..album_len] && &first_tried_image[..image_len] == &shown_image[..image_len]
        }) {
            return None;
        }
        if first_tried.is_none() {
            first_tried_album[..album_len].copy_from_slice(&shown_album[..album_len]);
            first_tried_image[..image_len].copy_from_slice(&shown_image[..image_len]);
            first_tried = Some((album_len, image_len));
        }
        if image::load(sd_ctx, album, image, display.panel_top, display.panel_bottom).is_ok() {
            display.refresh();
            return Some((album_len, image_len));
        }
        position_album_len = Some(copy_bytes(&mut position_album, &shown_album[..album_len]));
        position_image_len = Some(copy_bytes(&mut position_image, &shown_image[..image_len]));
    }
    None
}

/// Advances to the next image of the current album once the playback interval has passed.
fn advance_playback(
    sd_ctx: &mut sd_card::SdContext<'_>,
    display: &mut Display<'_>,
    player: &mut playback::Player,
    selection: &mut Selection,
) {
    if player.settings.playback == playback::Playback::Off || selection.shown_at.elapsed() < player.settings.interval {
        return;
    }
    if selection.album() == b"*" {
        let mut shown_album = [0u8; NAME_SIZE];
        let mut shown_image = [0u8; NAME_SIZE];
        match show_next_all_image(
            sd_ctx,
            display,
            player,
            Some(selection.actual_album()),
            Some(selection.image()),
            &mut shown_album,
            &mut shown_image,
        ) {
            Some((album_len, image_len)) => selection.set_all(&shown_album[..album_len], &shown_image[..image_len]),
            None => selection.shown_at = Instant::now(),
        }
        return;
    }
    let mut album = [0u8; NAME_SIZE];
    let album_len = copy_bytes(&mut album, selection.album());
    let Ok(album) = core::str::from_utf8(&album[..album_len]) else {
        return;
    };
    let mut image = [0u8; NAME_SIZE];
    match show_next_image(sd_ctx, display, player, album, Some(selection.image()), &mut image) {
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
    let mut selection = Selection::new(b"BEISPIEL", b"IMG_0001.PNG");
    let mut player = playback::Player::new(playback::Settings::load(sd_ctx));
    let mut large_body: Option<LargeBody> = None;
    // Link of the request being received, and when its data was last read.
    let mut active_link: Option<usize> = None;
    let mut last_read = Instant::now();
    let mut last_data = Instant::now();

    loop {
        // Playback loads images into the PNG buffer, which receives the upload.
        if large_body.is_none() {
            advance_playback(sd_ctx, &mut display, &mut player, &mut selection);
        }

        let mut link_to_read = None;
        if module.is_ready() {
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
            let event = &scratch[..exchange.response_len];
            if !event.is_empty() {
                #[cfg(feature = "defmt")]
                defmt::info!(
                    "ST67 server event ({} bytes): {}",
                    event.len(),
                    core::str::from_utf8(event).unwrap_or("?")
                );
            }
            match parse_ipd(event) {
                Some((link_id, _)) => link_to_read = Some(link_id),
                None if contains(event, b"DISCONNECTED") || contains(event, b",CLOSED") => {
                    // The client went away; drop any partially received request.
                    request_len = 0;
                    large_body = None;
                    active_link = None;
                }
                None => {}
            }
        } else if let Some(link_id) = active_link
            && (request_len != 0 || large_body.is_some())
            && last_data.elapsed() >= INCOMPLETE_REQUEST_TIMEOUT
        {
            #[cfg(feature = "defmt")]
            defmt::warn!(
                "Dropping incomplete request after {} s without data",
                INCOMPLETE_REQUEST_TIMEOUT.as_secs()
            );
            request_len = 0;
            large_body = None;
            active_link = None;
            let reply = http_response(&mut response, b"408 Request Timeout", b"text/plain", b"request incomplete");
            if let Err(error) = send_http_response(module, link_id, &response[..reply.len]).await {
                #[cfg(feature = "defmt")]
                defmt::error!("ST67 HTTP response failed: {:?}", error);
            }
        } else if let Some(link_id) = active_link
            && (request_len != 0 || large_body.is_some())
            && last_read.elapsed() >= Duration::from_millis(100)
        {
            // A `+IPD` notification may have been consumed while reading data; read again in case data is waiting.
            link_to_read = Some(link_id);
        }

        if let Some(link_id) = link_to_read {
            if active_link != Some(link_id) {
                last_data = Instant::now();
            }
            active_link = Some(link_id);
            last_read = Instant::now();
            // Read until the module's buffer is empty, instead of trusting the length in `+IPD`.
            loop {
                let received_len = match receive_data(module, link_id, SOCKET_CHUNK_SIZE, &mut scratch).await {
                    Ok(received_len) => received_len,
                    // The module answers ERROR when there is no data.
                    Err(Error::Command) => break,
                    Err(error) => {
                        #[cfg(feature = "defmt")]
                        defmt::error!("ST67 socket receive failed: {:?}", error);
                        break;
                    }
                };
                if received_len != 0 {
                    last_data = Instant::now();
                }
                receive_request_bytes(&scratch[..received_len], &mut request, &mut request_len, &mut large_body);
                if received_len < SOCKET_CHUNK_SIZE {
                    break;
                }
            }

            let complete = match &large_body {
                Some(body) if body.received >= body.content_length => {
                    let body = if body.content_length <= image::MAX_PNG_SIZE {
                        RequestBody::Large(body.content_length)
                    } else {
                        RequestBody::TooLarge
                    };
                    Some((request_len, request_len, body))
                }
                Some(_) => None,
                None => complete_request(&request[..request_len]).map(|request_end| {
                    let header_end = find(&request[..request_end], b"\r\n\r\n").map_or(request_end, |index| index + 4);
                    (header_end, request_end, RequestBody::Small)
                }),
            };
            if let Some((header_end, request_end, body)) = complete {
                let (head, small_body) = request[..request_end].split_at(header_end);
                let body = match body {
                    RequestBody::Small => RequestBodyRef::Small(small_body),
                    RequestBody::Large(len) => RequestBodyRef::Large(len),
                    RequestBody::TooLarge => RequestBodyRef::TooLarge,
                };
                large_body = None;
                let reply = handle_request(head, body, &mut response, sd_ctx, &mut display, &mut player, &mut selection);
                let body = match reply.body {
                    Body::None => &[],
                    Body::Static(body) => body,
                    // Nothing reads an image into the buffer until the next loop iteration.
                    Body::PngBuffer(len) => image::png_buffer(len),
                };
                let mut sent = send_http_response(module, link_id, &response[..reply.len]).await;
                if sent.is_ok() && !body.is_empty() {
                    sent = send_http_response(module, link_id, body).await;
                }
                if let Err(error) = sent {
                    #[cfg(feature = "defmt")]
                    defmt::error!("ST67 HTTP response failed: {:?}", error);
                }
                request_len = 0;
            }
        }
        Timer::after_millis(2).await;
    }
}

/// A request body that does not fit into the request buffer. It is received into the PNG buffer if it fits there,
/// otherwise it is discarded and the request is answered with 413.
struct LargeBody {
    content_length: usize,
    received: usize,
}

impl LargeBody {
    fn push(&mut self, data: &[u8]) {
        let take = data.len().min(self.content_length - self.received);
        if self.content_length <= image::MAX_PNG_SIZE {
            image::png_buffer_mut()[self.received..self.received + take].copy_from_slice(&data[..take]);
        }
        self.received += take;
    }
}

/// Where the body of a complete request is.
enum RequestBody {
    Small,
    Large(usize),
    TooLarge,
}

enum RequestBodyRef<'a> {
    /// In the request buffer, after the header.
    Small(&'a [u8]),
    /// The first bytes of the PNG buffer, see [`image::png_buffer`].
    Large(usize),
    /// Larger than the PNG buffer; discarded.
    TooLarge,
}

/// Appends received bytes to the request; once the header is complete and announces a body that does not fit
/// into the request buffer, the body goes to `large_body` instead.
fn receive_request_bytes(mut data: &[u8], request: &mut [u8], request_len: &mut usize, large_body: &mut Option<LargeBody>) {
    if let Some(body) = large_body {
        body.push(data);
        return;
    }
    let take = data.len().min(request.len() - *request_len);
    request[*request_len..*request_len + take].copy_from_slice(&data[..take]);
    *request_len += take;
    data = &data[take..];

    if let Some(header_end) = find(&request[..*request_len], b"\r\n\r\n")
        && let Some(content_length) = header_content_length(&request[..header_end])
        && header_end + 4 + content_length > request.len()
    {
        let body_start = header_end + 4;
        let mut body = LargeBody {
            content_length,
            received: 0,
        };
        body.push(&request[body_start..*request_len]);
        body.push(data);
        *request_len = body_start;
        *large_body = Some(body);
    } else if !data.is_empty() {
        // Header too long for the request buffer.
        *request_len = 0;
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
        // Same as ST's driver (W6X_NET_RECV_BUFFER_SIZE). With 4096, the module accepted up to 4608 bytes
        // and dropped the rest, losing parts of uploads.
        &b"AT+CIPRECVBUF=0,9216\r\n"[..],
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

/// Reads up to `length` bytes of received socket data into `output` and returns how many were read.
///
/// The reply is `+CIPRECVDATA:<len>,<data>` followed by `OK`. The data is binary, so it is located by its announced
/// length instead of searching for `OK` or `ERROR`, which may appear inside it.
async fn receive_data(module: &mut St67Spi<'_>, link_id: usize, length: usize, output: &mut [u8]) -> Result<usize, Error> {
    const PREFIX: &[u8] = b"+CIPRECVDATA:";
    let mut command = [0u8; 32];
    let mut command_len = append_text(&mut command, 0, b"AT+CIPRECVDATA=");
    command_len = append_decimal(&mut command, command_len, link_id);
    command_len = append_byte(&mut command, command_len, b',');
    command_len = append_decimal(&mut command, command_len, length);
    command_len = append_text(&mut command, command_len, b"\r\n");

    let mut response = [0u8; BUFFER_SIZE];
    let mut poll_buffer = [0u8; BUFFER_SIZE];
    let exchange = module
        .exchange(st67_spi::AT_TRAFFIC_TYPE, &command[..command_len], &mut response)
        .await
        .map_err(|_| Error::Transport)?;
    if exchange.response_type != st67_spi::AT_TRAFFIC_TYPE || !exchange.tx_accepted {
        #[cfg(feature = "defmt")]
        defmt::warn!(
            "AT+CIPRECVDATA not accepted (type {}, accepted {})",
            exchange.response_type,
            exchange.tx_accepted
        );
        return Err(Error::Command);
    }
    let mut len = exchange.response_len;
    let deadline = embassy_time::Instant::now() + Duration::from_secs(3);
    loop {
        let received = &response[..len];
        match find(received, PREFIX) {
            Some(prefix) => {
                let rest = &received[prefix + PREFIX.len()..];
                if let Some(comma) = find(rest, b",") {
                    let actual_len = parse_decimal(&rest[..comma]).ok_or(Error::InvalidResponse)?;
                    if actual_len > length || actual_len > output.len() {
                        return Err(Error::InvalidResponse);
                    }
                    let data = &rest[comma + 1..];
                    if data.len() >= actual_len && contains(&data[actual_len..], b"OK\r\n") {
                        output[..actual_len].copy_from_slice(&data[..actual_len]);
                        return Ok(actual_len);
                    }
                }
            }
            None if contains(received, b"ERROR\r\n") => {
                #[cfg(feature = "defmt")]
                defmt::warn!(
                    "AT+CIPRECVDATA={},{} failed: {}",
                    link_id,
                    length,
                    core::str::from_utf8(&received[..received.len().min(120)]).unwrap_or("<binary>")
                );
                return Err(Error::Command);
            }
            None => {}
        }
        if embassy_time::Instant::now() >= deadline {
            return Err(Error::Timeout);
        }
        if !module.is_ready() {
            Timer::after_millis(1).await;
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
    body: RequestBodyRef<'_>,
    response: &mut [u8],
    sd_ctx: &mut sd_card::SdContext<'_>,
    display: &mut Display<'_>,
    player: &mut playback::Player,
    selection: &mut Selection,
) -> Reply {
    let line_end = find(request, b"\r\n").unwrap_or(request.len());
    let mut parts = request[..line_end].split(|byte| *byte == b' ');
    let method = parts.next().unwrap_or(&[]);
    let target = parts.next().unwrap_or(&[]);
    let (path, query) = match target.iter().position(|byte| *byte == b'?') {
        Some(question_mark) => (&target[..question_mark], &target[question_mark + 1..]),
        None => (target, &[][..]),
    };
    #[cfg(feature = "defmt")]
    defmt::info!(
        "ST67 HTTP request: {} {}",
        core::str::from_utf8(method).unwrap_or("?"),
        core::str::from_utf8(path).unwrap_or("?")
    );

    if method == b"GET" && (path == b"/" || path == b"/index.html") {
        return http_static_response(response, b"200 OK", b"text/html; charset=utf-8", INDEX_HTML);
    }
    if method == b"GET" && path == b"/upload" {
        return http_static_response(response, b"200 OK", b"text/html; charset=utf-8", UPLOAD_HTML);
    }
    if method == b"GET" && path == b"/api/albums" {
        let mut body = [0u8; BUFFER_SIZE];
        let mut body_len = append_text(&mut body, 0, b"{\"albums\":[");
        let mut first = true;
        let mut overflow = false;
        let _ = sd_card::list_albums(sd_ctx, |album| {
            if body_len + json_list_room(album.as_bytes()) > body.len() {
                overflow = true;
                return ControlFlow::Break(());
            }
            if !first {
                body_len = append_byte(&mut body, body_len, b',');
            }
            body_len = append_json_string(&mut body, body_len, album.as_bytes());
            first = false;
            ControlFlow::Continue(())
        });
        if overflow {
            return http_response(
                response,
                b"500 Internal Server Error",
                b"application/json",
                br#"{"status":"too_many_albums"}"#,
            );
        }
        body_len = append_text(&mut body, body_len, b"]}");
        return http_response(response, b"200 OK", b"application/json", &body[..body_len]);
    }
    if method == b"POST" && path == b"/api/albums" {
        let RequestBodyRef::Small(body) = body else {
            return http_response(response, b"413 Content Too Large", b"text/plain", b"too large");
        };
        return create_album(response, sd_ctx, body);
    }
    if method == b"POST" && path.starts_with(b"/api/albums/") {
        let mut album_buffer = [0u8; NAME_SIZE];
        let album = match percent_decode(&path[b"/api/albums/".len()..], &mut album_buffer) {
            Some(album) if is_valid_name(album) => album,
            _ => return http_response(response, b"400 Bad Request", b"application/json", br#"{"status":"bad_request"}"#),
        };
        let png_len = match body {
            RequestBodyRef::Small(body) => {
                image::png_buffer_mut()[..body.len()].copy_from_slice(body);
                body.len()
            }
            RequestBodyRef::Large(len) => len,
            RequestBodyRef::TooLarge => {
                return http_response(
                    response,
                    b"413 Content Too Large",
                    b"application/json",
                    br#"{"status":"too_large"}"#,
                );
            }
        };
        return upload_image(response, sd_ctx, album, png_len);
    }
    if method == b"GET" && path.starts_with(b"/api/albums/") {
        // Split before decoding so that an encoded `%2F` cannot act as a separator.
        let rest = &path[b"/api/albums/".len()..];
        let (album_segment, image_segment) = match rest.iter().position(|byte| *byte == b'/') {
            Some(slash) => (&rest[..slash], Some(&rest[slash + 1..])),
            None => (rest, None),
        };
        let mut album_buffer = [0u8; NAME_SIZE];
        let album = match percent_decode(album_segment, &mut album_buffer) {
            Some(album) if is_valid_name(album) => album,
            _ => return http_response(response, b"400 Bad Request", b"text/plain", b"invalid album"),
        };
        if let Some(image_segment) = image_segment {
            let mut image_buffer = [0u8; NAME_SIZE];
            let image_name = match percent_decode(image_segment, &mut image_buffer) {
                Some(image_name) if is_valid_name(image_name) && is_png_name(image_name) => image_name,
                _ => return http_response(response, b"400 Bad Request", b"text/plain", b"invalid image"),
            };
            return match image::read_png(sd_ctx, album, image_name) {
                Ok(png_len) => Reply {
                    len: http_header(response, b"200 OK", b"image/png", png_len, IMAGE_CACHE_HEADER),
                    body: Body::PngBuffer(png_len),
                },
                Err(_) => http_response(response, b"404 Not Found", b"text/plain", b"not found"),
            };
        }
        return match query_limit(query) {
            None => list_all_images(response, sd_ctx, album),
            Some(Some(limit)) if (1..=MAX_LIST_LIMIT).contains(&limit) => list_first_images(response, sd_ctx, album, limit),
            Some(_) => http_response(
                response,
                b"400 Bad Request",
                b"application/json",
                br#"{"status":"bad_request","reason":"limit must be 1 to 8"}"#,
            ),
        };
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
        let RequestBodyRef::Small(body) = body else {
            return http_response(response, b"413 Content Too Large", b"text/plain", b"too large");
        };
        #[cfg(feature = "defmt")]
        defmt::info!("ST67 display body: {}", core::str::from_utf8(body).unwrap_or("?"));
        let mut album_buffer = [0u8; NAME_SIZE];
        let mut image_buffer = [0u8; NAME_SIZE];
        let (album, image_name) = match parse_display_request(body, &mut album_buffer, &mut image_buffer) {
            Some((album, image_name)) if is_valid_name(album) && image_name.is_none_or(is_valid_name) => (album, image_name),
            _ => return http_response(response, b"400 Bad Request", b"application/json", br#"{"status":"bad_request"}"#),
        };
        if album == "*" && image_name.is_some() {
            return http_response(response, b"400 Bad Request", b"application/json", br#"{"status":"bad_request"}"#);
        }
        let mut first_image = [0u8; NAME_SIZE];
        let mut all_album = [0u8; NAME_SIZE];
        let shown = if album == "*" {
            show_next_all_image(sd_ctx, display, player, None, None, &mut all_album, &mut first_image)
                .map(|(album_len, image_len)| (&all_album[..album_len], &first_image[..image_len]))
        } else {
            match image_name {
                Some(image_name) => image::load(sd_ctx, album, image_name, display.panel_top, display.panel_bottom)
                    .is_ok()
                    .then(|| {
                        display.refresh();
                        (album.as_bytes(), image_name.as_bytes())
                    }),
                None => show_next_image(sd_ctx, display, player, album, None, &mut first_image)
                    .map(|len| (album.as_bytes(), &first_image[..len])),
            }
        };
        return match shown {
            Some((shown_album, image_name)) => {
                if album == "*" {
                    selection.set_all(shown_album, image_name);
                } else {
                    selection.set(album.as_bytes(), image_name);
                }
                http_response(response, b"200 OK", b"application/json", br#"{"status":"ok"}"#)
            }
            None => http_response(response, b"404 Not Found", b"application/json", br#"{"status":"not_found"}"#),
        };
    }
    if path == b"/api/settings" {
        if method == b"GET" {
            let mut body = [0u8; 128];
            return match player.settings.write_json(&mut body, false) {
                Some(body_len) => http_response(response, b"200 OK", b"application/json", &body[..body_len]),
                None => http_response(response, b"500 Internal Server Error", b"text/plain", b"settings too long"),
            };
        }
        if method != b"PUT" {
            return http_response(response, b"405 Method Not Allowed", b"text/plain", b"method not allowed");
        }
        let RequestBodyRef::Small(body) = body else {
            return http_response(response, b"413 Content Too Large", b"text/plain", b"too large");
        };
        let mut settings = player.settings;
        if settings.update_from_json(body).is_none() {
            return http_response(response, b"400 Bad Request", b"application/json", br#"{"status":"bad_request"}"#);
        }
        player.settings = settings;
        return match settings.save(sd_ctx) {
            Ok(()) => http_response(response, b"200 OK", b"application/json", br#"{"status":"ok"}"#),
            Err(_error) => {
                #[cfg(feature = "defmt")]
                defmt::error!("Saving settings failed: {:?}", _error);
                // The new settings stay active until the next reboot.
                http_response(
                    response,
                    b"500 Internal Server Error",
                    b"application/json",
                    br#"{"status":"not_saved"}"#,
                )
            }
        };
    }
    http_response(response, b"404 Not Found", b"text/plain", b"not found")
}

/// Handles `POST /api/albums` with `{"name": "..."}`.
fn create_album(response: &mut [u8], sd_ctx: &mut sd_card::SdContext<'_>, body: &[u8]) -> Reply {
    let mut name_buffer = [0u8; 16];
    let mut name_len = None;
    let parsed = json::Reader::new(body).object(|key, reader| {
        match key {
            b"name" => name_len = Some(reader.string(&mut name_buffer)?),
            _ => reader.skip_value()?,
        }
        Some(())
    });
    let name = match (parsed, name_len) {
        (Some(()), Some(len)) if len <= name_buffer.len() && is_new_album_name(&name_buffer[..len]) => &name_buffer[..len],
        (Some(()), Some(_)) => {
            return http_response(
                response,
                b"400 Bad Request",
                b"application/json",
                br#"{"status":"bad_request","reason":"name must have 1 to 8 characters: A-Z, 0-9, _ or -"}"#,
            );
        }
        _ => {
            return http_response(
                response,
                b"400 Bad Request",
                b"application/json",
                br#"{"status":"bad_request","reason":"body must be {\"name\": \"...\"}"}"#,
            );
        }
    };
    // Only ASCII bytes pass `is_new_album_name`.
    let name = core::str::from_utf8(name).unwrap_or_default();
    match sd_card::create_album(sd_ctx, name) {
        Ok(()) => http_response(response, b"201 Created", b"application/json", br#"{"status":"ok"}"#),
        Err(sd_card::Error::AlreadyExists) => http_response(response, b"409 Conflict", b"application/json", br#"{"status":"exists"}"#),
        Err(_) => http_response(
            response,
            b"500 Internal Server Error",
            b"application/json",
            br#"{"status":"not_saved"}"#,
        ),
    }
}

/// Album names that can be created: 1 to 8 upper-case letters, digits, `_` or `-`.
/// The SD card library can only create 8.3 names, which are stored in upper case.
fn is_new_album_name(name: &[u8]) -> bool {
    (1..=8).contains(&name.len())
        && name
            .iter()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-'))
}

/// Handles `POST /api/albums/<album>` with a PNG in the first `png_len` bytes of the PNG buffer.
fn upload_image(response: &mut [u8], sd_ctx: &mut sd_card::SdContext<'_>, album: &str, png_len: usize) -> Reply {
    if image::validate_png_buffer(png_len).is_err() {
        return http_response(response, b"400 Bad Request", b"application/json", br#"{"status":"invalid_image"}"#);
    }
    let mut name_buffer = [0u8; 12];
    let Some(name) = next_upload_name(sd_ctx, album, &mut name_buffer) else {
        return http_response(response, b"404 Not Found", b"application/json", br#"{"status":"not_found"}"#);
    };
    match sd_card::create_album_file(sd_ctx, album, name, image::png_buffer(png_len)) {
        Ok(()) => {
            let mut body = [0u8; 64];
            let mut body_len = append_text(&mut body, 0, br#"{"status":"ok","image":"#);
            body_len = append_json_string(&mut body, body_len, name.as_bytes());
            body_len = append_byte(&mut body, body_len, b'}');
            http_response(response, b"201 Created", b"application/json", &body[..body_len])
        }
        Err(_) => http_response(
            response,
            b"500 Internal Server Error",
            b"application/json",
            br#"{"status":"not_saved"}"#,
        ),
    }
}

/// Picks the name for an uploaded image: `IMG_NNNN.PNG` with one more than the highest number at the end of any
/// image name in the album, starting at `IMG_0001.PNG`.
/// Only 8.3 names can be created, so the prefix is short. Returns `None` if the album does not exist or the numbers
/// are used up.
fn next_upload_name<'a>(sd_ctx: &mut sd_card::SdContext<'_>, album: &str, output: &'a mut [u8; 12]) -> Option<&'a str> {
    let mut highest = 0usize;
    sd_card::list_images(sd_ctx, album, |name| {
        // Listed images end with `.png`.
        let stem = &name.as_bytes()[..name.len() - b".png".len()];
        let digits = stem.iter().rev().take_while(|byte| byte.is_ascii_digit()).count();
        if let Some(number) = parse_decimal(&stem[stem.len() - digits..]) {
            highest = highest.max(number);
        }
        ControlFlow::<()>::Continue(())
    })
    .ok()?;
    let number = highest + 1;
    if number > 9999 {
        return None;
    }
    let mut len = append_text(output, 0, b"IMG_");
    for divisor in [1000, 100, 10, 1] {
        len = append_byte(output, len, b'0' + (number / divisor % 10) as u8);
    }
    len = append_text(output, len, b".PNG");
    core::str::from_utf8(&output[..len]).ok()
}

/// Space needed for a name in a JSON list, with quotes, a comma, the closing brackets and worst-case escapes.
fn json_list_room(name: &[u8]) -> usize {
    name.len() * 6 + 8
}

/// Returns `Some(limit)` if the query contains `limit=...` (`Some(None)` if it is not a number), else `None`.
fn query_limit(query: &[u8]) -> Option<Option<usize>> {
    query
        .split(|byte| *byte == b'&')
        .find_map(|pair| pair.strip_prefix(b"limit="))
        .map(parse_decimal)
}

/// `GET /api/albums/<album>`: all images in directory order, `{"album":...,"images":[...],"count":N}`.
/// Fails instead of truncating if the list does not fit into the response; use `?limit=` for large albums.
fn list_all_images(response: &mut [u8], sd_ctx: &mut sd_card::SdContext<'_>, album: &str) -> Reply {
    let mut body = [0u8; BUFFER_SIZE];
    let mut body_len = append_text(&mut body, 0, b"{\"album\":");
    body_len = append_json_string(&mut body, body_len, album.as_bytes());
    body_len = append_text(&mut body, body_len, b",\"images\":[");
    let mut count = 0;
    let mut overflow = false;
    let _ = sd_card::list_images(sd_ctx, album, |name| {
        // Room for the name and the closing `],"count":N}`.
        if body_len + json_list_room(name.as_bytes()) + 16 > body.len() {
            overflow = true;
            return ControlFlow::Break(());
        }
        if count != 0 {
            body_len = append_byte(&mut body, body_len, b',');
        }
        body_len = append_json_string(&mut body, body_len, name.as_bytes());
        count += 1;
        ControlFlow::Continue(())
    });
    if overflow {
        return http_response(
            response,
            b"500 Internal Server Error",
            b"application/json",
            br#"{"status":"too_many_images","reason":"use ?limit="}"#,
        );
    }
    body_len = append_text(&mut body, body_len, b"],\"count\":");
    body_len = append_decimal(&mut body, body_len, count);
    body_len = append_byte(&mut body, body_len, b'}');
    http_response(response, b"200 OK", b"application/json", &body[..body_len])
}

/// `GET /api/albums/<album>?limit=N`: the first `limit` images in playback order and the total `count`.
/// Keeps only the smallest names while scanning, so it works for albums of any size.
fn list_first_images(response: &mut [u8], sd_ctx: &mut sd_card::SdContext<'_>, album: &str, limit: usize) -> Reply {
    let mut names = [[0u8; NAME_SIZE]; MAX_LIST_LIMIT];
    let mut lens = [0usize; MAX_LIST_LIMIT];
    let mut kept = 0;
    let mut count = 0;
    let _ = sd_card::list_images(sd_ctx, album, |name| {
        count += 1;
        let name = name.as_bytes();
        if name.len() > NAME_SIZE {
            return ControlFlow::<()>::Continue(());
        }
        let position = (0..kept)
            .find(|&index| playback::compare_names(name, &names[index][..lens[index]]).is_lt())
            .unwrap_or(kept);
        if position < limit {
            // Shift the larger names up; the largest falls off once `limit` names are kept.
            let last = if kept < limit { kept } else { limit - 1 };
            for index in (position..last).rev() {
                names[index + 1] = names[index];
                lens[index + 1] = lens[index];
            }
            names[position][..name.len()].copy_from_slice(name);
            lens[position] = name.len();
            kept = (kept + 1).min(limit);
        }
        ControlFlow::Continue(())
    });
    let mut body = [0u8; BUFFER_SIZE];
    let mut body_len = append_text(&mut body, 0, b"{\"album\":");
    body_len = append_json_string(&mut body, body_len, album.as_bytes());
    body_len = append_text(&mut body, body_len, b",\"images\":[");
    for index in 0..kept {
        if index != 0 {
            body_len = append_byte(&mut body, body_len, b',');
        }
        body_len = append_json_string(&mut body, body_len, &names[index][..lens[index]]);
    }
    body_len = append_text(&mut body, body_len, b"],\"count\":");
    body_len = append_decimal(&mut body, body_len, count);
    body_len = append_byte(&mut body, body_len, b'}');
    http_response(response, b"200 OK", b"application/json", &body[..body_len])
}

fn is_png_name(name: &str) -> bool {
    name.len() > 4 && name.as_bytes()[name.len() - 4..].eq_ignore_ascii_case(b".png")
}

fn is_valid_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\'])
}

fn percent_decode<'a>(input: &[u8], output: &'a mut [u8]) -> Option<&'a str> {
    let mut len = 0;
    let mut index = 0;
    while index < input.len() {
        let byte = if input[index] == b'%' {
            let high = json::hex_value(*input.get(index + 1)?)?;
            let low = json::hex_value(*input.get(index + 2)?)?;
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

/// Parses `{"album": "...", "image": "..."}` where `image` is optional. Other members with string or scalar values are ignored.
fn parse_display_request<'a>(body: &[u8], album_output: &'a mut [u8], image_output: &'a mut [u8]) -> Option<(&'a str, Option<&'a str>)> {
    let mut album_len = None;
    let mut image_len = None;
    json::Reader::new(body).object(|key, reader| {
        match key {
            b"album" => album_len = Some(reader.string(album_output)?),
            b"image" => image_len = Some(reader.string(image_output)?),
            _ => reader.skip_value()?,
        }
        Some(())
    })?;
    let album = core::str::from_utf8(album_output.get(..album_len?)?).ok()?;
    let image = match image_len {
        Some(image_len) => Some(core::str::from_utf8(image_output.get(..image_len)?).ok()?),
        None => None,
    };
    Some((album, image))
}

/// An HTTP response: the first `len` bytes of the response buffer, followed by `body`.
struct Reply {
    len: usize,
    body: Body,
}

/// Response body that is sent without copying it into the response buffer, so it can be larger than the buffer.
enum Body {
    None,
    Static(&'static [u8]),
    /// The first bytes of the PNG buffer, see [`image::png_buffer`].
    PngBuffer(usize),
}

/// Writes a response with `body` into the response buffer.
fn http_response(response: &mut [u8], status: &[u8], content_type: &[u8], body: &[u8]) -> Reply {
    let mut len = http_header(response, status, content_type, body.len(), b"");
    if len + body.len() <= response.len() {
        response[len..len + body.len()].copy_from_slice(body);
        len += body.len();
    }
    Reply { len, body: Body::None }
}

/// Writes only the header into the response buffer; `body` is sent from flash without copying, so it can be
/// larger than the buffer.
fn http_static_response(response: &mut [u8], status: &[u8], content_type: &[u8], body: &'static [u8]) -> Reply {
    Reply {
        len: http_header(response, status, content_type, body.len(), b""),
        body: Body::Static(body),
    }
}

/// `extra_headers` are complete header lines, each ending with `\r\n`.
fn http_header(response: &mut [u8], status: &[u8], content_type: &[u8], body_len: usize, extra_headers: &[u8]) -> usize {
    let mut len = append_text(response, 0, b"HTTP/1.1 ");
    len = append_text(response, len, status);
    len = append_text(response, len, b"\r\nContent-Type: ");
    len = append_text(response, len, content_type);
    len = append_text(response, len, b"\r\nContent-Length: ");
    len = append_decimal(response, len, body_len);
    len = append_text(response, len, b"\r\n");
    len = append_text(response, len, extra_headers);
    append_text(response, len, b"Connection: close\r\n\r\n")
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
