use embassy_stm32::{Peri, peripherals};

use super::{HEIGHT, Panel, Rgb, WIDTH, sd_card};

const DISPLAY_HEIGHT: usize = HEIGHT * 2;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum Error {
    SdCard(sd_card::Error),
    InvalidPng,
    WrongDimensions,
}

pub fn load(
    spi: Peri<'_, peripherals::SPI2>,
    sck: Peri<'_, peripherals::PB13>,
    mosi: Peri<'_, peripherals::PB15>,
    miso: Peri<'_, peripherals::PB14>,
    cs: Peri<'_, peripherals::PB11>,
    panel_top: &mut Panel,
    panel_bottom: &mut Panel,
) -> Result<usize, Error> {
    let mut png_bytes = [0; 64 * 1024];
    let png_len = sd_card::read_file(
        spi,
        sck,
        mosi,
        miso,
        cs,
        "image_0001.png",
        &mut png_bytes,
    )
    .map_err(Error::SdCard)?;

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
