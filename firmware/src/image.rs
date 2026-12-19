use embassy_stm32::{Peri, peripherals};

use super::{hub75, sd_card};
use hub75::{HEIGHT, Panel, Rgb, WIDTH};

const DISPLAY_HEIGHT: usize = HEIGHT * 2;
const ALBUMS_DIRECTORY: &str = "albums";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum Error {
    SdCard(sd_card::Error),
    InvalidPng,
    WrongDimensions,
}

fn album_path<'a>(album: &str, file: &str, buffer: &'a mut [u8]) -> Result<&'a str, Error> {
    let required = ALBUMS_DIRECTORY.len() + 1 + album.len() + 1 + file.len();
    if required > buffer.len() {
        return Err(Error::SdCard(sd_card::Error::TooLarge));
    }

    let mut used = 0;
    buffer[used..used + ALBUMS_DIRECTORY.len()].copy_from_slice(ALBUMS_DIRECTORY.as_bytes());
    used += ALBUMS_DIRECTORY.len();
    buffer[used] = b'/';
    used += 1;
    buffer[used..used + album.len()].copy_from_slice(album.as_bytes());
    used += album.len();
    buffer[used] = b'/';
    used += 1;
    buffer[used..used + file.len()].copy_from_slice(file.as_bytes());
    used += file.len();

    core::str::from_utf8(&buffer[..used]).map_err(|_| Error::SdCard(sd_card::Error::File))
}

pub fn load(
    spi: Peri<'_, peripherals::SPI2>,
    sck: Peri<'_, peripherals::PB13>,
    mosi: Peri<'_, peripherals::PB15>,
    miso: Peri<'_, peripherals::PB14>,
    cs: Peri<'_, peripherals::PB11>,
    album: &str,
    file: &str,
    panel_top: &mut Panel,
    panel_bottom: &mut Panel,
) -> Result<usize, Error> {
    let mut png_bytes = [0; 64 * 1024];
    let mut path = [0u8; 128];
    let path = album_path(album, file, &mut path)?;

    let png_len = sd_card::read_file(spi, sck, mosi, miso, cs, path, &mut png_bytes).map_err(Error::SdCard)?;

    let header = minipng::decode_png_header(&png_bytes[..png_len]).map_err(|_| Error::InvalidPng)?;
    if header.width() as usize != WIDTH || header.height() as usize != DISPLAY_HEIGHT {
        return Err(Error::WrongDimensions);
    }

    let mut decoded = [0; WIDTH * DISPLAY_HEIGHT * 4 + DISPLAY_HEIGHT]; // incl. filter bytes
    let mut image = minipng::decode_png(&png_bytes[..png_len], &mut decoded).map_err(|_| Error::InvalidPng)?;
    image.convert_to_rgba8bpc().map_err(|_| Error::InvalidPng)?;

    let pixels = image.pixels();
    for y in 0..DISPLAY_HEIGHT {
        for x in 0..WIDTH {
            let offset = (y * WIDTH + x) * 4;
            let alpha = pixels[offset + 3] as u16;
            let color = Rgb {
                r: (pixels[offset] as u16 * alpha / 255) as u8,
                g: (pixels[offset + 1] as u16 * alpha / 255) as u8,
                b: (pixels[offset + 2] as u16 * alpha / 255) as u8,
            };
            if y < HEIGHT {
                panel_top.set_pixel(x, y, color);
            } else {
                panel_bottom.set_pixel(x, y - HEIGHT, color);
            }
        }
    }

    Ok(png_len)
}
