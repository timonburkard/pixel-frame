use core::{cmp::Ordering, ops::ControlFlow};

use embassy_time::Duration;

use super::sd_card;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[allow(dead_code, reason = "selectable once settings are configurable")]
pub enum Playback {
    /// Keep showing the current image.
    Off,
    /// Show the album's images one after another in name order, starting over after the last one.
    Sequential,
}

pub struct Settings {
    pub playback: Playback,
    pub interval: Duration,
}

pub const SETTINGS: Settings = Settings {
    playback: Playback::Sequential,
    interval: Duration::from_secs(5),
};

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

/// Natural order like the web page's sorting: case-insensitive, with digit runs compared by value,
/// so `image_2.png` comes before `image_10.png`. Ties are broken by the raw bytes to get a total order.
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
