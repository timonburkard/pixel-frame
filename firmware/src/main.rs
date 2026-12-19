#![no_std]
#![no_main]

mod clock;
mod hub75;
mod image;
mod json;
mod playback;
mod sd_card;
mod st67_server;
pub mod st67_spi;
#[allow(dead_code)]
mod st67_wifi;
#[cfg(feature = "defmt")]
mod test_image;

#[cfg(not(feature = "defmt"))]
use panic_halt as _;
#[cfg(feature = "defmt")]
use {defmt_rtt as _, panic_probe as _};

use embassy_executor::Spawner;
use embassy_stm32::dma;
use embassy_stm32::timer::low_level::Timer;

#[embassy_executor::main]
async fn main(_spawner: Spawner) {
    let peripherals = clock::init_stm32();

    let mut refresh_timer = Timer::new(peripherals.TIM6);
    hub75::start_refresh_timer(&mut refresh_timer);

    let mut st67_spi = st67_spi::St67Spi::new(
        peripherals.SPI1,
        peripherals.PA5,
        peripherals.PA7,
        peripherals.PA6,
        peripherals.PD14,
        peripherals.PE13,
        peripherals.PE11,
    );
    st67_spi.power_on().await;
    let mut got_ip = st67_wifi::drain_ready_messages(&mut st67_spi).await;
    match st67_server::set_hostname(&mut st67_spi).await {
        Ok(got_ip_meanwhile) => got_ip |= got_ip_meanwhile,
        Err(_error) => {
            #[cfg(feature = "defmt")]
            defmt::error!("ST67 hostname setup failed: {:?}", _error);
        }
    }
    if !got_ip && let Err(error) = st67_wifi::wait_for_wifi_ip(&mut st67_spi).await {
        #[cfg(feature = "defmt")]
        defmt::error!("ST67 Wi-Fi IP timeout: {:?}", error);
    }

    let mut panel_top = hub75::Panel::new();
    let mut panel_bottom = hub75::Panel::new();

    let mut sd_ctx = match sd_card::mount(sd_card::SdPins {
        spi: peripherals.SPI2,
        sck: peripherals.PB13,
        mosi: peripherals.PB15,
        miso: peripherals.PB14,
        cs: peripherals.PB11,
    }) {
        Ok(ctx) => ctx,
        Err(error) => {
            #[cfg(feature = "defmt")]
            defmt::error!("SD card mount failed: {:?}", error);
            loop {
                cortex_m::asm::wfi();
            }
        }
    };

    match image::load(&mut sd_ctx, "album_01", "image_0001.png", &mut panel_top, &mut panel_bottom) {
        Ok(png_len) => {
            #[cfg(feature = "defmt")]
            defmt::info!("Loaded and decoded {}-byte PNG from SD card", png_len);
        }
        Err(error) => {
            #[cfg(feature = "defmt")]
            defmt::error!("SD card image load failed: {:?}; using built-in test image", error);
            #[cfg(feature = "defmt")]
            test_image::load(&mut panel_top, &mut panel_bottom);
        }
    }

    #[cfg(feature = "defmt")]
    defmt::flush();

    let mut hub75_top = hub75::Hub75::new(dma::Channel::new(peripherals.GPDMA1_CH0, hub75::Irqs), 0, hub75::GpioPort::G);
    let mut hub75_bottom = hub75::Hub75::new(dma::Channel::new(peripherals.GPDMA1_CH1, hub75::Irqs), 1, hub75::GpioPort::F);

    let memory_top = hub75::scan_memory_top();
    hub75_top.refresh_memory(&panel_top, memory_top);
    hub75_top.start_dma(core::ptr::addr_of!(*memory_top));

    let memory_bottom = hub75::scan_memory_bottom();
    hub75_bottom.refresh_memory(&panel_bottom, memory_bottom);
    hub75_bottom.start_dma(core::ptr::addr_of!(*memory_bottom));

    st67_server::serve(
        &mut st67_spi,
        &mut sd_ctx,
        &mut panel_top,
        &mut panel_bottom,
        &mut hub75_top,
        &mut hub75_bottom,
    )
    .await;
}
