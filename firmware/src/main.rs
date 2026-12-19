#![no_std]
#![no_main]

mod clock;
mod hub75;
mod image;
mod sd_card;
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
use embassy_stm32::timer::low_level::Timer;
use embassy_stm32::dma;

#[embassy_executor::main]
async fn main(_spawner: Spawner) {
    let peripherals = clock::init_stm32();

    let mut refresh_timer = Timer::new(peripherals.TIM6);
    hub75::start_refresh_timer(&mut refresh_timer);

    let mut panel_top = hub75::Panel::new();
    let mut panel_bottom = hub75::Panel::new();

    match image::load(
        peripherals.SPI2,
        peripherals.PB13,
        peripherals.PB15,
        peripherals.PB14,
        peripherals.PB11,
        "album-01",
        "image_0002.png",
        &mut panel_top,
        &mut panel_bottom,
    ) {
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

    let mut hub75_top = hub75::Hub75::new(
        dma::Channel::new(peripherals.GPDMA1_CH0, hub75::Irqs),
        0,
        hub75::GpioPort::G,
    );
    let mut hub75_bottom = hub75::Hub75::new(
        dma::Channel::new(peripherals.GPDMA1_CH1, hub75::Irqs),
        1,
        hub75::GpioPort::F,
    );

    let memory_top = hub75::scan_memory_top();
    hub75_top.refresh_memory(&panel_top, memory_top);
    hub75_top.start_dma(memory_top);

    let memory_bottom = hub75::scan_memory_bottom();
    hub75_bottom.refresh_memory(&panel_bottom, memory_bottom);
    hub75_bottom.start_dma(memory_bottom);

    loop {
        cortex_m::asm::wfi();
    }
}
