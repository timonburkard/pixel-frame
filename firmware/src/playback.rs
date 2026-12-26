use core::{cmp::Ordering, fmt::Write, ops::ControlFlow};

use embassy_time::{Duration, Instant};

use super::{json, sd_card};

/// Settings file in the SD card's root directory. Only 8.3 names can be created.
const SETTINGS_FILE: &str = "SETTINGS.TXT";
// Loading an image takes about a second.
const MIN_INTERVAL_SECS: u64 = 3;
const MAX_INTERVAL_SECS: u64 = 24 * 60 * 60;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum Playback {
    /// Keep showing the current image.
    Off,
    /// Show the album's images one after another in name order, starting over after the last one.
    Sequential,
    /// Show a random image of the album, never the current one twice in a row.
    Random,
}

impl Playback {
    fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Sequential => "sequential",
            Self::Random => "random",
        }
    }

    fn from_name(name: &[u8]) -> Option<Self> {
        match name {
            b"off" => Some(Self::Off),
            b"sequential" => Some(Self::Sequential),
            b"random" => Some(Self::Random),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Settings {
    pub playback: Playback,
    pub interval: Duration,
}

impl Settings {
    /// Used when the settings file is missing or invalid.
    pub const DEFAULT: Self = Self {
        playback: Playback::Sequential,
        interval: Duration::from_secs(5),
    };

    /// Applies the members of a JSON object like `{"playback":"random","interval":10}`; all members are optional
    /// and unknown ones are ignored. Returns `None` and leaves the settings unchanged if anything is invalid.
    pub fn update_from_json(&mut self, body: &[u8]) -> Option<()> {
        let mut updated = *self;
        json::Reader::new(body).object(|key, reader| {
            match key {
                b"playback" => {
                    let mut name = [0u8; 16];
                    let len = reader.string(&mut name)?;
                    updated.playback = Playback::from_name(name.get(..len)?)?;
                }
                b"interval" => {
                    let seconds = reader.unsigned()?;
                    if !(MIN_INTERVAL_SECS..=MAX_INTERVAL_SECS).contains(&seconds) {
                        return None;
                    }
                    updated.interval = Duration::from_secs(seconds);
                }
                _ => reader.skip_value()?,
            }
            Some(())
        })?;
        *self = updated;
        Some(())
    }

    /// Writes the settings as JSON and returns its length; `pretty` adds line breaks and indentation.
    pub fn write_json(&self, output: &mut [u8], pretty: bool) -> Option<usize> {
        let mut writer = SliceWriter { output, len: 0 };
        let (open, separator, close, space) = if pretty {
            ("{\r\n    ", ",\r\n    ", "\r\n}\r\n", " ")
        } else {
            ("{", ",", "}", "")
        };
        write!(
            writer,
            "{open}\"playback\":{space}\"{}\"{separator}\"interval\":{space}{}{close}",
            self.playback.name(),
            self.interval.as_secs()
        )
        .ok()?;
        Some(writer.len)
    }

    /// Loads the settings file, falling back to [`Settings::DEFAULT`] if it is missing or invalid.
    pub fn load(sd_ctx: &mut sd_card::SdContext<'_>) -> Self {
        let mut contents = [0u8; 256];
        let mut settings = Self::DEFAULT;
        match sd_card::read_root_file(sd_ctx, SETTINGS_FILE, &mut contents) {
            Ok(len) => {
                if settings.update_from_json(&contents[..len]).is_none() {
                    #[cfg(feature = "defmt")]
                    defmt::warn!("{} is invalid; using default settings", SETTINGS_FILE);
                }
            }
            Err(_error) => {
                #[cfg(feature = "defmt")]
                defmt::warn!("{} could not be read ({}); using default settings", SETTINGS_FILE, _error);
            }
        }
        #[cfg(feature = "defmt")]
        defmt::info!("Playback {}, interval {} s", settings.playback, settings.interval.as_secs());
        settings
    }

    pub fn save(&self, sd_ctx: &mut sd_card::SdContext<'_>) -> Result<(), sd_card::Error> {
        let mut contents = [0u8; 128];
        let len = self.write_json(&mut contents, true).ok_or(sd_card::Error::TooLarge)?;
        sd_card::write_root_file(sd_ctx, SETTINGS_FILE, &contents[..len])
    }
}

struct SliceWriter<'a> {
    output: &'a mut [u8],
    len: usize,
}

impl Write for SliceWriter<'_> {
    fn write_str(&mut self, text: &str) -> core::fmt::Result {
        let end = self.len + text.len();
        self.output
            .get_mut(self.len..end)
            .ok_or(core::fmt::Error)?
            .copy_from_slice(text.as_bytes());
        self.len = end;
        Ok(())
    }
}

/// Picks the images to show according to the settings.
pub struct Player {
    pub settings: Settings,
    random_state: u32,
}

impl Player {
    pub fn new(settings: Settings) -> Self {
        Self {
            settings,
            random_state: 0x9e37_79b9,
        }
    }

    /// Writes the name of the image to show after `current` into `output` and returns its length.
    ///
    /// In random mode this is a random image other than `current`; otherwise the next image in name order
    /// (see [`next_image`]), which is the album's first image without `current`.
    pub fn pick(&mut self, sd_ctx: &mut sd_card::SdContext<'_>, album: &str, current: Option<&[u8]>, output: &mut [u8]) -> Option<usize> {
        match self.settings.playback {
            Playback::Random => {
                let random = self.next_random();
                random_image(sd_ctx, album, current, random, output)
            }
            Playback::Off | Playback::Sequential => next_image(sd_ctx, album, current, output),
        }
    }

    /// Writes the album and image to show next across every album.
    pub fn pick_all(
        &mut self,
        sd_ctx: &mut sd_card::SdContext<'_>,
        current_album: Option<&[u8]>,
        current_image: Option<&[u8]>,
        album_output: &mut [u8],
        image_output: &mut [u8],
    ) -> Option<(usize, usize)> {
        match self.settings.playback {
            Playback::Random => {
                let random = self.next_random();
                random_all_image(sd_ctx, current_album, current_image, random, album_output, image_output)
            }
            Playback::Off | Playback::Sequential => next_all_image(sd_ctx, current_album, current_image, album_output, image_output),
        }
    }

    /// xorshift32, mixed with the current time so that the sequence differs between boots.
    fn next_random(&mut self) -> u32 {
        let mut state = self.random_state ^ Instant::now().as_ticks() as u32;
        if state == 0 {
            state = 0x9e37_79b9;
        }
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        self.random_state = state;
        state
    }
}

/// Writes the name of the image that follows `after` in `album` into `output` and returns its length.
///
/// Images are ordered by [`compare_names`]. Without `after`, or after the last image, this is the first image.
/// Names that do not fit into `output` are skipped. Returns `None` if the album has no (fitting) images.
pub fn next_image(sd_ctx: &mut sd_card::SdContext<'_>, album: &str, after: Option<&[u8]>, output: &mut [u8]) -> Option<usize> {
    let mut first = [0u8; 128];
    let mut first_len = None;
    let mut next_len = None;
    sd_card::list_images(sd_ctx, album, |name| {
        let name = name.as_bytes();
        if name.len() > output.len() || name.len() > first.len() {
            return ControlFlow::<()>::Continue(());
        }
        if first_len.is_none_or(|len| compare_names(name, &first[..len]).is_lt()) {
            first[..name.len()].copy_from_slice(name);
            first_len = Some(name.len());
        }
        if after.is_some_and(|after| compare_names(name, after).is_gt())
            && next_len.is_none_or(|len| compare_names(name, &output[..len]).is_lt())
        {
            output[..name.len()].copy_from_slice(name);
            next_len = Some(name.len());
        }
        ControlFlow::Continue(())
    })
    .ok()?;
    next_len.or_else(|| {
        let len = first_len?;
        output[..len].copy_from_slice(&first[..len]);
        Some(len)
    })
}

const MAX_ALL_ALBUMS: usize = 32;

fn list_album_names(sd_ctx: &mut sd_card::SdContext<'_>) -> Option<([[u8; 128]; MAX_ALL_ALBUMS], [usize; MAX_ALL_ALBUMS], usize)> {
    let mut names = [[0u8; 128]; MAX_ALL_ALBUMS];
    let mut lengths = [0usize; MAX_ALL_ALBUMS];
    let mut count = 0usize;
    sd_card::list_albums(sd_ctx, |album| {
        let album = album.as_bytes();
        if count < MAX_ALL_ALBUMS && album.len() <= 128 {
            names[count][..album.len()].copy_from_slice(album);
            lengths[count] = album.len();
            count += 1;
        }
        ControlFlow::Continue(())
    })
    .ok()?;
    Some((names, lengths, count))
}

/// Writes the next album/image pair across all albums. Pair order is album name, then image name.
pub fn next_all_image(
    sd_ctx: &mut sd_card::SdContext<'_>,
    after_album: Option<&[u8]>,
    after_image: Option<&[u8]>,
    album_output: &mut [u8],
    image_output: &mut [u8],
) -> Option<(usize, usize)> {
    let (names, lengths, count) = list_album_names(sd_ctx)?;
    let mut first_album = [0u8; 128];
    let mut first_image = [0u8; 128];
    let mut first = None;
    let mut next = None;

    for index in 0..count {
        let album = &names[index][..lengths[index]];
        if album.len() > album_output.len() {
            continue;
        }
        let album = core::str::from_utf8(album).ok()?;
        let _ = sd_card::list_images(sd_ctx, album, |image| {
            let image = image.as_bytes();
            if image.len() > image_output.len() {
                return ControlFlow::Continue(());
            }
            let candidate_first = first.is_none_or(|(album_len, image_len): (usize, usize)| {
                compare_album_image(album.as_bytes(), image, &first_album[..album_len], &first_image[..image_len]).is_lt()
            });
            if candidate_first {
                first_album[..album.len()].copy_from_slice(album.as_bytes());
                first_image[..image.len()].copy_from_slice(image);
                first = Some((album.len(), image.len()));
            }
            if let (Some(after_album), Some(after_image)) = (after_album, after_image)
                && compare_album_image(album.as_bytes(), image, after_album, after_image).is_gt()
                && next.is_none_or(|(album_len, image_len): (usize, usize)| {
                    compare_album_image(album.as_bytes(), image, &album_output[..album_len], &image_output[..image_len]).is_lt()
                })
            {
                album_output[..album.len()].copy_from_slice(album.as_bytes());
                image_output[..image.len()].copy_from_slice(image);
                next = Some((album.len(), image.len()));
            }
            ControlFlow::Continue(())
        });
    }

    if let Some((album_len, image_len)) = next {
        Some((album_len, image_len))
    } else {
        let (album_len, image_len) = first?;
        album_output[..album_len].copy_from_slice(&first_album[..album_len]);
        image_output[..image_len].copy_from_slice(&first_image[..image_len]);
        Some((album_len, image_len))
    }
}

fn compare_album_image(left_album: &[u8], left_image: &[u8], right_album: &[u8], right_image: &[u8]) -> Ordering {
    compare_names(left_album, right_album).then_with(|| compare_names(left_image, right_image))
}

fn random_all_image(
    sd_ctx: &mut sd_card::SdContext<'_>,
    exclude_album: Option<&[u8]>,
    exclude_image: Option<&[u8]>,
    random: u32,
    album_output: &mut [u8],
    image_output: &mut [u8],
) -> Option<(usize, usize)> {
    let (names, lengths, count) = list_album_names(sd_ctx)?;
    let mut candidates = 0usize;
    for index in 0..count {
        let album = core::str::from_utf8(&names[index][..lengths[index]]).ok()?;
        let _ = sd_card::list_images(sd_ctx, album, |image| {
            let image = image.as_bytes();
            if album.len() <= album_output.len()
                && image.len() <= image_output.len()
                && !(exclude_album == Some(album.as_bytes()) && exclude_image == Some(image))
            {
                candidates += 1;
            }
            ControlFlow::Continue(())
        });
    }
    if candidates == 0 {
        return None;
    }

    let mut remaining = random as usize % candidates;
    for index in 0..count {
        let album = core::str::from_utf8(&names[index][..lengths[index]]).ok()?;
        let mut picked = None;
        let _ = sd_card::list_images(sd_ctx, album, |image| {
            let image = image.as_bytes();
            if album.len() > album_output.len()
                || image.len() > image_output.len()
                || (exclude_album == Some(album.as_bytes()) && exclude_image == Some(image))
            {
                return ControlFlow::Continue(());
            }
            if remaining == 0 {
                album_output[..album.len()].copy_from_slice(album.as_bytes());
                image_output[..image.len()].copy_from_slice(image);
                picked = Some((album.len(), image.len()));
                return ControlFlow::Break(());
            }
            remaining -= 1;
            ControlFlow::Continue(())
        });
        if let Some(pair) = picked {
            return Some(pair);
        }
    }
    None
}

/// Writes the name of a random image of `album` other than `exclude` into `output` and returns its length.
///
/// Names that do not fit into `output` are skipped. Returns `None` if there is no other (fitting) image.
fn random_image(sd_ctx: &mut sd_card::SdContext<'_>, album: &str, exclude: Option<&[u8]>, random: u32, output: &mut [u8]) -> Option<usize> {
    let capacity = output.len();
    let is_candidate = |name: &[u8]| name.len() <= capacity && exclude != Some(name);
    let mut count = 0usize;
    sd_card::list_images(sd_ctx, album, |name| {
        if is_candidate(name.as_bytes()) {
            count += 1;
        }
        ControlFlow::<()>::Continue(())
    })
    .ok()?;
    if count == 0 {
        return None;
    }
    let mut remaining = random as usize % count;
    let mut picked_len = None;
    sd_card::list_images(sd_ctx, album, |name| {
        let name = name.as_bytes();
        if !is_candidate(name) {
            return ControlFlow::Continue(());
        }
        if remaining == 0 {
            output[..name.len()].copy_from_slice(name);
            picked_len = Some(name.len());
            return ControlFlow::Break(());
        }
        remaining -= 1;
        ControlFlow::Continue(())
    })
    .ok()?;
    picked_len
}

/// Natural order like the web page's sorting: case-insensitive, with digit runs compared by value,
/// so `IMG_2.PNG` comes before `IMG_10.PNG`. Ties are broken by the raw bytes to get a total order.
pub fn compare_names(left: &[u8], right: &[u8]) -> Ordering {
    let (mut left_index, mut right_index) = (0, 0);
    while left_index < left.len() && right_index < right.len() {
        let ordering = if left[left_index].is_ascii_digit() && right[right_index].is_ascii_digit() {
            let left_digits = digit_run(left, &mut left_index);
            let right_digits = digit_run(right, &mut right_index);
            left_digits
                .len()
                .cmp(&right_digits.len())
                .then_with(|| left_digits.cmp(right_digits))
        } else {
            let ordering = left[left_index].to_ascii_lowercase().cmp(&right[right_index].to_ascii_lowercase());
            left_index += 1;
            right_index += 1;
            ordering
        };
        if ordering.is_ne() {
            return ordering;
        }
    }
    (left.len() - left_index)
        .cmp(&(right.len() - right_index))
        .then_with(|| left.cmp(right))
}

/// Advances `index` past the digit run starting there and returns it without leading zeros.
fn digit_run<'a>(bytes: &'a [u8], index: &mut usize) -> &'a [u8] {
    let start = *index;
    while *index < bytes.len() && bytes[*index].is_ascii_digit() {
        *index += 1;
    }
    let digits = &bytes[start..*index];
    let significant = digits.iter().position(|digit| *digit != b'0').unwrap_or(digits.len());
    &digits[significant..]
}
