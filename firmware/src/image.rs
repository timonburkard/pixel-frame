use super::{hub75, sd_card};
use hub75::{HEIGHT, Panel, Rgb, WIDTH};

const DISPLAY_HEIGHT: usize = HEIGHT * 2;
const ALBUMS_DIRECTORY: &str = "albums";
const PNG_BUFFER_SIZE: usize = 64 * 1024;
/// Largest PNG file that can be displayed or uploaded.
pub const MAX_PNG_SIZE: usize = PNG_BUFFER_SIZE;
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

/// Reads an album's PNG file into the PNG buffer and returns its length; see [`png_buffer`].
pub fn read_png(sd_ctx: &mut sd_card::SdContext<'_>, album: &str, file: &str) -> Result<usize, Error> {
    // SAFETY: only called from the main task, and no slice from `png_buffer` is alive while it runs.
    let png_bytes = unsafe { &mut *core::ptr::addr_of_mut!(PNG_BUFFER) };
    let mut path = [0u8; 128];
    let path = album_path(album, file, &mut path)?;
    sd_card::read_file(sd_ctx, path, png_bytes).map_err(Error::SdCard)
}

/// The first `len` bytes of the PNG buffer, as filled by the last [`read_png`] or [`load`].
///
/// The slice must be dropped before the next call to either, which overwrite the buffer.
pub fn png_buffer(len: usize) -> &'static [u8] {
    // SAFETY: see above; the buffer is only written by `read_png`, `load` and through `png_buffer_mut`.
    let png_bytes = unsafe { &*core::ptr::addr_of!(PNG_BUFFER) };
    &png_bytes[..len.min(PNG_BUFFER_SIZE)]
}

/// The whole PNG buffer for receiving an uploaded image. Must not be held across other calls of this module.
pub fn png_buffer_mut() -> &'static mut [u8] {
    // SAFETY: only used from the main task while no other slice of the buffer is alive.
    unsafe { &mut *core::ptr::addr_of_mut!(PNG_BUFFER) }
}

/// Checks that the first `len` bytes of the PNG buffer are a PNG that can be displayed, without displaying it.
pub fn validate_png_buffer(len: usize) -> Result<(), Error> {
    let png_bytes = png_buffer(len);
    // SAFETY: synchronous and only called from the main task, so this buffer is never aliased.
    let decoded = unsafe { &mut *core::ptr::addr_of_mut!(DECODE_BUFFER) };
    let header = minipng::decode_png_header(png_bytes).map_err(|_| Error::InvalidPng)?;
    if header.width() as usize != WIDTH || header.height() as usize != DISPLAY_HEIGHT {
        return Err(Error::WrongDimensions);
    }
    let mut image = minipng::decode_png(png_bytes, decoded).map_err(|_| Error::InvalidPng)?;
    image.convert_to_rgba8bpc().map_err(|_| Error::InvalidPng)?;
    Ok(())
}

pub fn load(
    sd_ctx: &mut sd_card::SdContext<'_>,
    album: &str,
    file: &str,
    panel_top: &mut Panel,
    panel_bottom: &mut Panel,
) -> Result<usize, Error> {
    let png_len = read_png(sd_ctx, album, file)?;
    let png_bytes = png_buffer(png_len);
    // SAFETY: `load` is synchronous and only called from the main task, so this buffer is never aliased.
    let decoded = unsafe { &mut *core::ptr::addr_of_mut!(DECODE_BUFFER) };

    let header = minipng::decode_png_header(png_bytes).map_err(|_| Error::InvalidPng)?;
    if header.width() as usize != WIDTH || header.height() as usize != DISPLAY_HEIGHT {
        return Err(Error::WrongDimensions);
    }

    let mut image = minipng::decode_png(png_bytes, decoded).map_err(|_| Error::InvalidPng)?;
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
