use super::{hub75, sd_card};
use hub75::{HEIGHT, Panel, Rgb, WIDTH};

const DISPLAY_HEIGHT: usize = HEIGHT * 2;
const ALBUMS_DIRECTORY: &str = "albums";
const PNG_BUFFER_SIZE: usize = 64 * 1024;
const DECODE_BUFFER_SIZE: usize = WIDTH * DISPLAY_HEIGHT * 4 + DISPLAY_HEIGHT;

// Kept in static RAM: ~130 KB on the stack overflows it and corrupts .bss.
static mut PNG_BUFFER: [u8; PNG_BUFFER_SIZE] = [0; PNG_BUFFER_SIZE];
static mut DECODE_BUFFER: [u8; DECODE_BUFFER_SIZE] = [0; DECODE_BUFFER_SIZE];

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
    sd_ctx: &mut sd_card::SdContext<'_>,
    album: &str,
    file: &str,
    panel_top: &mut Panel,
    panel_bottom: &mut Panel,
) -> Result<usize, Error> {
    // SAFETY: `load` is synchronous and only called from the main task, so these buffers are never aliased.
    let png_bytes = unsafe { &mut *core::ptr::addr_of_mut!(PNG_BUFFER) };
    let decoded = unsafe { &mut *core::ptr::addr_of_mut!(DECODE_BUFFER) };
    let mut path = [0u8; 128];
    let path = album_path(album, file, &mut path)?;

    let png_len = sd_card::read_file(sd_ctx, path, png_bytes).map_err(Error::SdCard)?;

    let header = minipng::decode_png_header(&png_bytes[..png_len]).map_err(|_| Error::InvalidPng)?;
    if header.width() as usize != WIDTH || header.height() as usize != DISPLAY_HEIGHT {
        return Err(Error::WrongDimensions);
    }

    let mut image = minipng::decode_png(&png_bytes[..png_len], decoded).map_err(|_| Error::InvalidPng)?;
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
