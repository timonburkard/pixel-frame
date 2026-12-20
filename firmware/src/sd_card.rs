use core::ops::ControlFlow;

use embassy_stm32::gpio::{Level, Output, Pull, Speed};
use embassy_stm32::mode::Blocking;
use embassy_stm32::spi::{BitOrder, Config, Mode, Phase, Polarity, Spi, mode::Master};
use embassy_stm32::time::Hertz;
use embassy_stm32::{Peri, peripherals};
use embassy_time::block_for;
use embedded_hal::delay::DelayNs;
use embedded_hal::spi::{Error as SpiErrorTrait, ErrorKind, ErrorType, Operation, SpiDevice};
use embedded_sdmmc::{
    LfnBuffer, Mode as SdMode, RawVolume, SdCard, ShortFileName, TimeSource, Timestamp, VolumeIdx, VolumeManager, sdcard::spi::AcquireOpts,
};

/// SPI clock after the card is initialized. SPI2 runs from 160 MHz with power-of-two dividers.
const SPI_FREQUENCY_HZ: u32 = 20_000_000;

/// Directory with one subdirectory per album. Like all names the frame creates, it is an upper-case 8.3 name.
pub const ALBUMS_DIRECTORY: &str = "ALBUMS";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum Error {
    Card,
    Volume,
    File,
    TooLarge,
    AlreadyExists,
}

pub struct SdPins<'d> {
    pub spi: Peri<'d, peripherals::SPI2>,
    pub sck: Peri<'d, peripherals::PB13>,
    pub mosi: Peri<'d, peripherals::PB15>,
    pub miso: Peri<'d, peripherals::PB14>,
    pub cs: Peri<'d, peripherals::PB11>,
}

pub struct SdContext<'d> {
    volume_mgr: VolumeManager<SdCard<SdSpiDevice<'d>, BlockingDelay>, FixedClock, 4, 4, 1>,
    volume: RawVolume,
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
    fn transaction(&mut self, operations: &mut [Operation<'_, u8>]) -> Result<(), Self::Error> {
        self.cs.set_low();

        let result = operations.iter_mut().try_for_each(|operation| match operation {
            Operation::Read(words) => self.spi.blocking_read(words).map_err(SdSpiError::Spi),
            Operation::Write(words) => self.spi.blocking_write(words).map_err(SdSpiError::Spi),
            Operation::Transfer(read, write) => self.spi.blocking_transfer(read, write).map_err(SdSpiError::Spi),
            Operation::TransferInPlace(words) => self.spi.blocking_transfer_in_place(words).map_err(SdSpiError::Spi),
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

pub fn mount(pins: SdPins<'_>) -> Result<SdContext<'_>, Error> {
    let mut config = Config::default();
    config.mode = Mode {
        polarity: Polarity::IdleLow,
        phase: Phase::CaptureOnFirstTransition,
    };
    config.bit_order = BitOrder::MsbFirst;
    config.frequency = Hertz(400_000);
    config.miso_pull = Pull::Up;
    let spi = Spi::new_blocking(pins.spi, pins.sck, pins.mosi, pins.miso, config);
    let mut cs = Output::new(pins.cs, Level::High, Speed::VeryHigh);
    cs.set_high();
    let device = SdSpiDevice { spi, cs };
    let acquire_options = AcquireOpts {
        use_crc: false,
        ..Default::default()
    };
    let card = SdCard::new_with_options(device, BlockingDelay, acquire_options);
    card.num_bytes().map_err(|_| Error::Card)?;
    // Initialization must run at 400 kHz or less; afterwards SPI mode allows up to 25 MHz.
    config.frequency = Hertz(SPI_FREQUENCY_HZ);
    card.spi(|device| device.spi.set_config(&config)).map_err(|_| Error::Card)?;
    let volume_mgr = VolumeManager::new(card, FixedClock);
    let volume = volume_mgr.open_volume(VolumeIdx(0)).map_err(|_| Error::Volume)?;
    let raw_volume = volume.to_raw_volume();
    Ok(SdContext {
        volume_mgr,
        volume: raw_volume,
    })
}

pub fn read_file(ctx: &mut SdContext<'_>, path: &str, output: &mut [u8]) -> Result<usize, Error> {
    let root = ctx
        .volume_mgr
        .open_root_dir(ctx.volume)
        .map_err(|_| Error::Volume)?
        .to_directory(&ctx.volume_mgr);
    let mut current = root;

    let mut components = path.split('/');
    let Some(filename) = components.next_back() else {
        return Err(Error::File);
    };
    for directory_name in components {
        if !directory_name.is_empty() {
            current = current.open_dir(directory_name).map_err(|_| Error::File)?;
        }
    }

    if filename.is_empty() {
        return Err(Error::File);
    }

    let mut lfn_storage = [0u8; 256];
    let mut lfn = LfnBuffer::new(&mut lfn_storage);
    let mut matched_name: Option<ShortFileName> = None;

    current
        .iterate_dir_lfn(&mut lfn, |entry, long_name| {
            let mut short_name = [0u8; 12];
            if long_name == Some(filename)
                || format_short_name(&entry.name, &mut short_name).is_some_and(|name| name.eq_ignore_ascii_case(filename))
            {
                matched_name = Some(entry.name);
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })
        .map_err(|_| Error::File)?;

    let matched_name = matched_name.ok_or(Error::File)?;
    let file = current.open_file_in_dir(matched_name, SdMode::ReadOnly).map_err(|_| Error::File)?;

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

    drop(file);
    drop(current);
    Ok(total)
}

/// Reads a file in the root directory by its 8.3 short name, e.g. `SETTINGS.TXT`.
pub fn read_root_file(ctx: &mut SdContext<'_>, short_name: &str, output: &mut [u8]) -> Result<usize, Error> {
    let root = ctx
        .volume_mgr
        .open_root_dir(ctx.volume)
        .map_err(|_| Error::Volume)?
        .to_directory(&ctx.volume_mgr);
    let file = root.open_file_in_dir(short_name, SdMode::ReadOnly).map_err(|_| Error::File)?;
    let mut total = 0;
    loop {
        let read = file.read(&mut output[total..]).map_err(|_| Error::File)?;
        if read == 0 {
            break;
        }
        total += read;
        if total == output.len() && !file.is_eof() {
            return Err(Error::TooLarge);
        }
    }
    Ok(total)
}

/// Creates or replaces a file in the root directory, named by its 8.3 short name.
pub fn write_root_file(ctx: &mut SdContext<'_>, short_name: &str, data: &[u8]) -> Result<(), Error> {
    let root = ctx
        .volume_mgr
        .open_root_dir(ctx.volume)
        .map_err(|_| Error::Volume)?
        .to_directory(&ctx.volume_mgr);
    let file = root
        .open_file_in_dir(short_name, SdMode::ReadWriteCreateOrTruncate)
        .map_err(|_| Error::File)?;
    file.write(data).map_err(|_| Error::File)?;
    // Closing updates the directory entry with the new size; dropping would ignore errors.
    file.close().map_err(|_| Error::File)
}

pub fn list_albums<F>(ctx: &mut SdContext<'_>, mut callback: F) -> Result<(), Error>
where
    F: FnMut(&str) -> ControlFlow<()>,
{
    let root = ctx
        .volume_mgr
        .open_root_dir(ctx.volume)
        .map_err(|_| Error::Volume)?
        .to_directory(&ctx.volume_mgr);
    let albums = root.open_dir(ALBUMS_DIRECTORY).map_err(|_| Error::File)?;
    let mut lfn_storage = [0u8; 256];
    let mut lfn = LfnBuffer::new(&mut lfn_storage);

    albums
        .iterate_dir_lfn(&mut lfn, |entry, long_name| {
            if entry.attributes.is_directory() {
                if let Some(name) = long_name {
                    if name != "." && name != ".." {
                        return callback(name);
                    }
                } else {
                    let base = entry.name.base_name();
                    let mut short_name = [0u8; 13];
                    if base.len() <= short_name.len() {
                        short_name[..base.len()].copy_from_slice(base);
                        if let Ok(name) = core::str::from_utf8(&short_name[..base.len()])
                            && name != "."
                            && name != ".."
                        {
                            return callback(name);
                        }
                    }
                }
            }
            ControlFlow::Continue(())
        })
        .map_err(|_| Error::File)
}

pub fn list_images<F>(ctx: &mut SdContext<'_>, album: &str, mut callback: F) -> Result<(), Error>
where
    F: FnMut(&str) -> ControlFlow<()>,
{
    let root = ctx
        .volume_mgr
        .open_root_dir(ctx.volume)
        .map_err(|_| Error::Volume)?
        .to_directory(&ctx.volume_mgr);
    let albums = root.open_dir(ALBUMS_DIRECTORY).map_err(|_| Error::File)?;
    let album_dir = albums.open_dir(album).map_err(|_| Error::File)?;
    let mut lfn_storage = [0u8; 256];
    let mut lfn = LfnBuffer::new(&mut lfn_storage);

    album_dir
        .iterate_dir_lfn(&mut lfn, |entry, long_name| {
            let mut short_name = [0u8; 12];
            // Files created by the frame only have an 8.3 name.
            if !entry.attributes.is_directory()
                && let Some(name) = long_name.or_else(|| format_short_name(&entry.name, &mut short_name))
            {
                let bytes = name.as_bytes();
                if bytes.len() >= 4 {
                    let suffix = &bytes[bytes.len() - 4..];
                    let suffix_matches = suffix
                        .iter()
                        .zip(b".png".iter())
                        .all(|(left, right)| left.eq_ignore_ascii_case(right));
                    if suffix_matches {
                        return callback(name);
                    }
                }
            }
            ControlFlow::Continue(())
        })
        .map_err(|_| Error::File)
}

/// Formats an 8.3 name as stored (upper case), e.g. `IMG_0001.PNG`, as listed for entries without a long name.
fn format_short_name<'a>(name: &ShortFileName, output: &'a mut [u8; 12]) -> Option<&'a str> {
    let (base, extension) = (name.base_name(), name.extension());
    let mut len = base.len();
    output[..len].copy_from_slice(base);
    if !extension.is_empty() {
        output[len] = b'.';
        output[len + 1..len + 1 + extension.len()].copy_from_slice(extension);
        len += 1 + extension.len();
    }
    core::str::from_utf8(&output[..len]).ok()
}

/// Creates the album directory `ALBUMS/<name>`. `name` must be a valid 8.3 name.
pub fn create_album(ctx: &mut SdContext<'_>, name: &str) -> Result<(), Error> {
    let root = ctx
        .volume_mgr
        .open_root_dir(ctx.volume)
        .map_err(|_| Error::Volume)?
        .to_directory(&ctx.volume_mgr);
    let albums = root.open_dir(ALBUMS_DIRECTORY).map_err(|_| Error::File)?;
    albums.make_dir_in_dir(name).map_err(|error| match error {
        embedded_sdmmc::Error::DirAlreadyExists | embedded_sdmmc::Error::FileAlreadyExists => Error::AlreadyExists,
        _ => Error::File,
    })
}

/// Creates the file `ALBUMS/<album>/<name>` with `data`; fails if it exists. `name` must be a valid 8.3 name.
pub fn create_album_file(ctx: &mut SdContext<'_>, album: &str, name: &str, data: &[u8]) -> Result<(), Error> {
    let root = ctx
        .volume_mgr
        .open_root_dir(ctx.volume)
        .map_err(|_| Error::Volume)?
        .to_directory(&ctx.volume_mgr);
    let albums = root.open_dir(ALBUMS_DIRECTORY).map_err(|_| Error::File)?;
    let album_dir = albums.open_dir(album).map_err(|_| Error::File)?;
    let file = album_dir
        .open_file_in_dir(name, SdMode::ReadWriteCreate)
        .map_err(|error| match error {
            embedded_sdmmc::Error::FileAlreadyExists => Error::AlreadyExists,
            _ => Error::File,
        })?;
    file.write(data).map_err(|_| Error::File)?;
    // Closing updates the directory entry with the new size; dropping would ignore errors.
    file.close().map_err(|_| Error::File)
}
