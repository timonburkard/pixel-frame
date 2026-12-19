use embassy_time::{Duration, Instant, Timer as AsyncTimer};

use super::st67_spi::St67Spi;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum SsidQueryError {
    Transport,
    UnexpectedTrafficType,
    CommandNotAccepted,
    NotConnected,
    Timeout,
    WifiIpTimeout,
    ResponseTooLarge,
    InvalidResponse,
}

pub async fn drain_ready_messages(module: &mut St67Spi<'_>) -> bool {
    const IDLE_TIMEOUT: Duration = Duration::from_millis(250);
    const TOTAL_TIMEOUT: Duration = Duration::from_secs(2);
    const MAX_MESSAGES: usize = 16;

    let total_deadline = Instant::now() + TOTAL_TIMEOUT;
    let mut idle_deadline = Instant::now() + IDLE_TIMEOUT;
    let mut response = [0; 64];
    let mut messages = 0;

    while Instant::now() < total_deadline && Instant::now() < idle_deadline && messages < MAX_MESSAGES {
        if !module.is_ready() {
            AsyncTimer::after_millis(2).await;
            continue;
        }

        match module.exchange(super::st67_spi::AT_TRAFFIC_TYPE, &[], &mut response).await {
            Ok(exchange) => {
                #[cfg(feature = "defmt")]
                defmt::info!(
                    "ST67 queued message type {} len {}: {}",
                    exchange.response_type,
                    exchange.response_len,
                    core::str::from_utf8(&response[..exchange.response_len]).unwrap_or("?")
                );
                if response[..exchange.response_len]
                    .windows(b"+CW:GOTIP".len())
                    .any(|window| window == b"+CW:GOTIP")
                {
                    return true;
                }
                messages += 1;
                idle_deadline = Instant::now() + IDLE_TIMEOUT;
            }
            Err(super::st67_spi::Error::NotReady) => AsyncTimer::after_millis(2).await,
            Err(error) => {
                #[cfg(feature = "defmt")]
                defmt::error!("ST67 queued-message poll failed: {:?}", error);
                break;
            }
        }
    }
    false
}

pub async fn wait_for_wifi_ip(module: &mut St67Spi<'_>) -> Result<(), SsidQueryError> {
    const WIFI_GOT_IP: &[u8] = b"+CW:GOTIP";
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut event = [0; 64];
    let mut event_len = 0;
    let mut response = [0; 64];

    #[cfg(feature = "defmt")]
    defmt::info!("Waiting for ST67 Wi-Fi connection and IP address");

    while Instant::now() < deadline {
        if !module.is_ready() {
            AsyncTimer::after_millis(2).await;
            continue;
        }

        match module.exchange(super::st67_spi::AT_TRAFFIC_TYPE, &[], &mut response).await {
            Ok(exchange) if exchange.response_type == super::st67_spi::AT_TRAFFIC_TYPE => {
                if exchange.response_len >= event.len() {
                    event_len = 0;
                } else if event_len + exchange.response_len > event.len() {
                    let keep = event.len() - exchange.response_len;
                    event.copy_within(event_len - keep..event_len, 0);
                    event_len = keep;
                }
                event[event_len..event_len + exchange.response_len]
                    .copy_from_slice(&response[..exchange.response_len]);
                event_len += exchange.response_len;
                if event[..event_len].windows(WIFI_GOT_IP.len()).any(|window| window == WIFI_GOT_IP) {
                    return Ok(());
                }
            }
            Ok(_) => return Err(SsidQueryError::UnexpectedTrafficType),
            Err(super::st67_spi::Error::NotReady) => {}
            Err(_) => return Err(SsidQueryError::Transport),
        }
    }
    Err(SsidQueryError::WifiIpTimeout)
}
