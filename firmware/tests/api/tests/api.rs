//! Sends real requests to a running pixel-frame; see README.md in this directory.
//!
//! The SD card must contain at least one album with at least one PNG image. The tests switch the
//! image shown on the frame via `PUT /api/display` and set sequential playback with a 5 s interval
//! via `PUT /api/settings`, which is saved in `SETTINGS.TXT`; they don't modify the albums.

use std::thread::sleep;
use std::time::Duration;

use pixel_frame_api_test::{
    PLAYBACK_INTERVAL, Response, compare_names, device, encode_path_segment, get, json_number, json_string, json_string_array, put, request,
};

// Loading an image takes about a second.
const PLAYBACK_MARGIN: Duration = Duration::from_millis(2500);

fn assert_status(response: &Response, status: u16) {
    assert_eq!(response.status, status, "unexpected status, body: {}", response.body);
}

fn albums() -> Vec<String> {
    let response = get("/api/albums");
    assert_status(&response, 200);
    json_string_array(&response.body, "albums").unwrap_or_else(|| panic!("no albums array in {}", response.body))
}

fn images(album: &str) -> (Vec<String>, usize) {
    let response = get(&format!("/api/albums/{}?limit=5", encode_path_segment(album)));
    assert_status(&response, 200);

    (
        json_string_array(&response.body, "images").unwrap_or_else(|| panic!("no images array in {}", response.body)),
        json_number(&response.body, "count").unwrap_or_else(|| panic!("no count in {}", response.body)),
    )
}

fn album_with_images() -> (String, Vec<String>) {
    albums()
        .into_iter()
        .map(|album| {
            let (images, count) = images(&album);
            (album, images, count)
        })
        .find(|(_, images, count)| !images.is_empty() && *count <= 5)
        .map(|(album, images, _)| (album, images))
        .expect("the SD card needs at least one album with a PNG image and max five images")
}

fn displayed() -> (String, String) {
    let response = get("/api/display");
    assert_status(&response, 200);
    assert_eq!(response.content_type, "application/json");
    let album = json_string(&response.body, "album").expect("album in display response");
    let image = json_string(&response.body, "image").expect("image in display response");
    (album, image)
}

fn display_body(album: &str, image: &str) -> String {
    format!(r#"{{"album":"{album}","image":"{image}"}}"#)
}

/// Shows `image`, which also restarts the playback interval.
fn show(album: &str, image: &str) {
    assert_status(&put("/api/display", &display_body(album, image)), 200);
}

/// The album's images in playback order.
fn sorted(mut images: Vec<String>) -> Vec<String> {
    images.sort_by(|left, right| compare_names(left, right));
    images
}

#[test]
fn index_page_is_served() {
    let _device = device();
    let response = get("/");
    assert_status(&response, 200);
    assert_eq!(response.content_type, "text/html; charset=utf-8");
    assert!(response.body.contains("<title>Pixel Frame</title>"));
}

#[test]
fn albums_are_listed() {
    let _device = device();
    let response = get("/api/albums");
    assert_status(&response, 200);
    assert_eq!(response.content_type, "application/json");
    assert!(!albums().is_empty(), "the SD card has no albums");
}

#[test]
fn only_png_images_are_listed() {
    let _device = device();
    let (_, images) = album_with_images();
    for image in images {
        assert!(image.to_ascii_lowercase().ends_with(".png"), "{image} is not a PNG");
    }
}

#[test]
fn percent_encoded_album_name_is_decoded() {
    let _device = device();
    let (album, images) = album_with_images();
    let fully_encoded: String = album.bytes().map(|byte| format!("%{byte:02X}")).collect();
    let response = get(&format!("/api/albums/{fully_encoded}?limit=5"));
    assert_status(&response, 200);
    assert_eq!(json_string(&response.body, "album").as_deref(), Some(album.as_str()));
    assert_eq!(json_string_array(&response.body, "images"), Some(images));
}

#[test]
fn invalid_album_names_are_rejected() {
    let _device = device();
    for album in ["bad%zz", "bad%2", "..", "%2E%2E", "a%2Fb", "%FF"] {
        assert_status(&get(&format!("/api/albums/{album}?limit=5")), 400);
    }
}

#[test]
fn display_can_be_changed() {
    let _device = device();
    let (album, images) = album_with_images();
    // Show the last image first so that showing the first one is a change even with a single image.
    for image in [images.last().unwrap(), images.first().unwrap()] {
        let response = put("/api/display", &display_body(&album, image));
        assert_status(&response, 200);
        assert_eq!(response.body, r#"{"status":"ok"}"#);
        assert_eq!(displayed(), (album.clone(), image.clone()));
    }
}

#[test]
fn display_request_accepts_whitespace_escapes_and_unknown_fields() {
    let _device = device();
    let (album, images) = album_with_images();
    let image = &images[0];
    let escaped_album: String = album.chars().map(|character| format!("\\u{:04x}", character as u32)).collect();
    let body = format!("\r\n {{ \"note\" : 1, \"image\" : \"{image}\",\n\t\"album\" : \"{escaped_album}\", \"flag\": true }} \r\n");
    assert_status(&put("/api/display", &body), 200);
    assert_eq!(displayed(), (album, image.clone()));
}

#[test]
fn missing_image_is_not_found_and_keeps_display() {
    let _device = device();
    let (album, images) = album_with_images();
    show(&album, &images[0]);
    let before = displayed();
    let response = put("/api/display", &display_body(&album, "does-not-exist.png"));
    assert_status(&response, 404);
    assert_eq!(response.body, r#"{"status":"not_found"}"#);
    assert_eq!(displayed(), before);
}

#[test]
fn album_without_image_shows_its_first_image() {
    let _device = device();
    let (album, images) = album_with_images();
    let images = sorted(images);
    show(&album, images.last().unwrap());
    let response = put("/api/display", &format!(r#"{{"album":"{album}"}}"#));
    assert_status(&response, 200);
    assert_eq!(displayed(), (album, images[0].clone()));
}

#[test]
fn wildcard_album_plays_across_all_albums() {
    let _device = device();
    let response = put("/api/display", r#"{"album":"*"}"#);
    assert_status(&response, 200);
    assert_eq!(response.body, r#"{"status":"ok"}"#);
    let (album, image) = displayed();
    assert_eq!(album, "*");
    assert!(albums().iter().any(|album| images(album).0.contains(&image)));
}

#[test]
fn wildcard_album_rejects_an_image() {
    let _device = device();
    let (album, image) = displayed();
    let before = (album, image);
    let response = put("/api/display", r#"{"album":"*","image":"IMG_0001.PNG"}"#);
    assert_status(&response, 400);
    assert_eq!(displayed(), before);
}

#[test]
fn missing_album_is_not_found_and_keeps_display() {
    let _device = device();
    let (album, images) = album_with_images();
    show(&album, &images[0]);
    let before = displayed();
    let response = put("/api/display", r#"{"album":"does-not-exist"}"#);
    assert_status(&response, 404);
    assert_eq!(response.body, r#"{"status":"not_found"}"#);
    assert_eq!(displayed(), before);
}

#[test]
fn playback_shows_images_in_order_and_starts_over() {
    let _device = device();
    let (album, images) = albums()
        .into_iter()
        .map(|album| {
            let (images, count) = images(&album);
            (album, sorted(images), count)
        })
        .find(|(_, images, count)| images.len() >= 2 && *count <= 5)
        .map(|(album, images, _)| (album, images))
        .expect("the SD card needs an album with at least two and max five PNG images");
    let last = images.len() - 1;
    for (from, to) in [(0, 1), (last, 0)] {
        show(&album, &images[from]);
        sleep(PLAYBACK_INTERVAL - Duration::from_secs(1));
        assert_eq!(displayed(), (album.clone(), images[from].clone()), "switched too early");
        sleep(Duration::from_secs(1) + PLAYBACK_MARGIN);
        assert_eq!(
            displayed(),
            (album.clone(), images[to].clone()),
            "did not switch after the interval"
        );
    }
}

#[test]
fn malformed_display_requests_are_rejected_and_keep_display() {
    let _device = device();
    let (album, images) = album_with_images();
    let image = &images[0];
    show(&album, image);
    let before = displayed();
    for body in [
        String::new(),
        "{}".to_string(),
        format!(r#"{{"image":"{image}"}}"#),
        format!(r#"{{album:{album},image:{image}}}"#),
        format!(r#"{{"album":"{album}","image":"{image}"}} trailing"#),
        format!(r#"{{"album":"{album}","image":"{image}",}}"#),
        format!(r#"{{"album":"{album}","image":"{image}","nested":{{"a":1}}}}"#),
        format!(r#"{{"album":1,"image":"{image}"}}"#),
        format!(r#"{{"album":"{album}","image":1}}"#),
        format!(r#"{{"album":"..","image":"{image}"}}"#),
        format!(r#"{{"album":"{album}/..","image":"{image}"}}"#),
        format!(r#"{{"album":"{album}","image":".."}}"#),
        r#"{"album":".."}"#.to_string(),
        format!("album={album}&image={image}"),
    ] {
        let response = put("/api/display", &body);
        assert_eq!(response.status, 400, "body {body:?} was not rejected: {}", response.body);
        assert_eq!(response.body, r#"{"status":"bad_request"}"#);
    }
    assert_eq!(displayed(), before);
}

#[test]
fn other_methods_on_display_are_not_allowed() {
    let _device = device();
    let (album, images) = album_with_images();
    let body = display_body(&album, &images[0]);
    for method in ["POST", "DELETE", "PATCH"] {
        assert_status(&request(method, "/api/display", Some(&body)), 405);
    }
}

#[test]
fn unknown_path_is_not_found() {
    let _device = device();
    assert_status(&get("/api/does-not-exist"), 404);
}
