use core::ops::ControlFlow;

use embassy_stm32::gpio::{Level, Output, Pull, Speed};
use embassy_stm32::mode::Blocking;
use embassy_stm32::spi::{BitOrder, Config, Mode, Phase, Polarity, Spi, mode::Master};
use embassy_stm32::time::Hertz;
use embassy_stm32::{Peri, peripherals};
use embassy_time::block_for;
use embedded_hal::delay::DelayNs;
use embedded_hal::spi::{
    Error as SpiErrorTrait, ErrorKind, ErrorType, Operation, SpiDevice,
};
use embedded_sdmmc::{
    LfnBuffer, Mode as SdMode, SdCard, ShortFileName, TimeSource, Timestamp, VolumeIdx,
    VolumeManager,
    sdcard::spi::AcquireOpts,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum Error {
    Card,
    Volume,
    File,
    TooLarge,
}

#[derive(Clone, Copy, Debug)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum VolumeError {
    Format,
    NoVolume,
    AlreadyOpen,
    Device,
    Other,
}

#[derive(Debug)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
enum SdSpiError {
    Spi(embassy_stm32::spi::Error),
}

impl SpiErrorTrait for SdSpiError {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::Spi(_) => ErrorKind::Other,
        }
    }
}

impl ErrorType for SdSpiDevice<'_> {
    type Error = SdSpiError;
}

struct SdSpiDevice<'d> {
    spi: Spi<'d, Blocking, Master>,
    cs: Output<'d>,
}

impl SpiDevice<u8> for SdSpiDevice<'_> {
    fn transaction(
        &mut self,
        operations: &mut [Operation<'_, u8>],
    ) -> Result<(), Self::Error> {
        self.cs.set_low();

        let result = operations.iter_mut().try_for_each(|operation| match operation {
            Operation::Read(words) => self.spi.blocking_read(words).map_err(SdSpiError::Spi),
            Operation::Write(words) => self.spi.blocking_write(words).map_err(SdSpiError::Spi),
            Operation::Transfer(read, write) => self
                .spi
                .blocking_transfer(read, write)
                .map_err(SdSpiError::Spi),
            Operation::TransferInPlace(words) => self
                .spi
                .blocking_transfer_in_place(words)
                .map_err(SdSpiError::Spi),
            Operation::DelayNs(ns) => {
                block_for(embassy_time::Duration::from_nanos(*ns as u64));
                Ok(())
            }
        });

        self.cs.set_high();
        result?;
        Ok(())
    }
}

struct BlockingDelay;

impl DelayNs for BlockingDelay {
    fn delay_ns(&mut self, ns: u32) {
        block_for(embassy_time::Duration::from_nanos(ns as u64));
    }
}

struct FixedClock;

impl TimeSource for FixedClock {
    fn get_timestamp(&self) -> Timestamp {
        Timestamp::from_calendar(2026, 1, 1, 0, 0, 0).unwrap()
    }
}

pub fn init(
    spi: Peri<'_, peripherals::SPI2>,
    sck: Peri<'_, peripherals::PB13>,
    mosi: Peri<'_, peripherals::PB15>,
    miso: Peri<'_, peripherals::PB14>,
    cs: Peri<'_, peripherals::PB11>,
) -> Result<(), Error> {
    let mut config = Config::default();
    config.mode = Mode {
        polarity: Polarity::IdleLow,
        phase: Phase::CaptureOnFirstTransition,
    };
    config.bit_order = BitOrder::MsbFirst;
    config.frequency = Hertz(400_000);
    config.miso_pull = Pull::Up;

    let spi = Spi::new_blocking(spi, sck, mosi, miso, config);
    let mut cs = Output::new(cs, Level::High, Speed::VeryHigh);
    cs.set_high();

    let device = SdSpiDevice { spi, cs };
    let mut acquire_options = AcquireOpts::default();
    acquire_options.use_crc = false;
    let card = SdCard::new_with_options(device, BlockingDelay, acquire_options);

    let capacity = card.num_bytes().map_err(|_| Error::Card)?;
    #[cfg(feature = "defmt")]
    defmt::info!("SD card capacity: {} bytes", capacity);

    let volume_mgr = VolumeManager::new(card, FixedClock);
    let volume = match volume_mgr.open_volume(VolumeIdx(0)) {
        Ok(volume) => volume,
        Err(error) => {
            let volume_error = match error {
                embedded_sdmmc::Error::FormatError(message) => {
                    #[cfg(feature = "defmt")]
                    defmt::error!("SD format error: {}", message);
                    VolumeError::Format
                }
                embedded_sdmmc::Error::NoSuchVolume => VolumeError::NoVolume,
                embedded_sdmmc::Error::VolumeAlreadyOpen => VolumeError::AlreadyOpen,
                embedded_sdmmc::Error::DeviceError(_) => VolumeError::Device,
                _ => VolumeError::Other,
            };
            #[cfg(feature = "defmt")]
            defmt::error!("SD volume error: {:?}", volume_error);
            return Err(Error::Volume);
        }
    };
    let root = volume.open_root_dir().map_err(|_| Error::Volume)?;

    root.iterate_dir(|entry| {
        #[cfg(feature = "defmt")]
        defmt::info!("SD card entry: {}", entry.name);
        ControlFlow::<()>::Continue(())
    })
    .map_err(|_| Error::Volume)?;

    Ok(())
}

pub fn read_file(
    spi: Peri<'_, peripherals::SPI2>,
    sck: Peri<'_, peripherals::PB13>,
    mosi: Peri<'_, peripherals::PB15>,
    miso: Peri<'_, peripherals::PB14>,
    cs: Peri<'_, peripherals::PB11>,
    path: &str,
    output: &mut [u8],
) -> Result<usize, Error> {
    let mut config = Config::default();
    config.mode = Mode {
        polarity: Polarity::IdleLow,
        phase: Phase::CaptureOnFirstTransition,
    };
    config.bit_order = BitOrder::MsbFirst;
    config.frequency = Hertz(400_000);
    config.miso_pull = Pull::Up;

    let spi = Spi::new_blocking(spi, sck, mosi, miso, config);
    let mut cs = Output::new(cs, Level::High, Speed::VeryHigh);
    cs.set_high();

    let device = SdSpiDevice { spi, cs };
    let mut acquire_options = AcquireOpts::default();
    acquire_options.use_crc = false;
    let card = SdCard::new_with_options(device, BlockingDelay, acquire_options);

    card.num_bytes().map_err(|_| Error::Card)?;

    let volume_mgr = VolumeManager::new(card, FixedClock);
    let volume = volume_mgr.open_volume(VolumeIdx(0)).map_err(|_| Error::Volume)?;
    let root = volume.open_root_dir().map_err(|_| Error::Volume)?;
    let mut current = root;

    let mut components = path.split('/');
    let Some(filename) = components.next_back() else {
        return Err(Error::File);
    };
    for directory_name in components {
        if !directory_name.is_empty() {
            current = current
                .open_dir(directory_name)
                .map_err(|_| Error::File)?;
        }
    }

    if filename.is_empty() {
        return Err(Error::File);
    }

    let mut lfn_storage = [0u8; 256];
    let mut lfn = LfnBuffer::new(&mut lfn_storage);
    let mut matched_name: Option<ShortFileName> = None;

    current.iterate_dir_lfn(&mut lfn, |entry, long_name| {
        if long_name == Some(filename) {
            matched_name = Some(entry.name);
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    })
    .map_err(|_| Error::File)?;

    let matched_name = matched_name.ok_or(Error::File)?;
    let file = current
        .open_file_in_dir(matched_name, SdMode::ReadOnly)
        .map_err(|_| Error::File)?;

    let mut total = 0;
    let mut chunk = [0; 512];
    loop {
        let read = file.read(&mut chunk).map_err(|_| Error::File)?;
        if read == 0 {
            break;
        }
        if total + read > output.len() {
            return Err(Error::TooLarge);
        }
        output[total..total + read].copy_from_slice(&chunk[..read]);
        total += read;
    }

    Ok(total)
}
