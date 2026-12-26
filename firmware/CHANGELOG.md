# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [v0.6.0] -- 2026-12-26

### Added

- [api]   `display`: added album wildcard (`{"album":"*"}`)
- [tests] added web api tests

## [v0.5.0] -- 2026-12-20

### Added

- [api] added `?limit` to `albums/<ALBUM>`

### Changed

- [sd] changed frequency from 400 kHz to 20 MHz
- [ui] ensured orientation of image previews is the same as on the frame

## [v0.4.0] -- 2026-12-20

### Added

- [api] added GET/PUT `settings` endpoint: `"playback"` mode, "interval" [s]
- [api] added GET `albums/<ALBUM>/<IMAGE>` endpoint to retrieve PNGs
- [api] added POST `albums` endpoint to create new albums
- [api] added POST `albums/<ALBUM>` endpoint to upload new images
- [ui]  added new endpoints
- [gen] harmonized files to short filenames (8.3) and UPPER CASE due to `embedded-sdmmc` library

## [v0.3.0] -- 2026-12-19

### Added

- [sd]  integrated SD card to host the albums with the images
- [web] added simple webserver with APIs `albums`, `albums/<album>` and `display`

## [v0.2.0] -- 2026-11-09

### Added

- [ci]    added github action for cargo build, clippy, fmt
- [wifi]  integrated ST67W61
- [panel] can fetch and display image from https://placehold.co/128x128/330000/0000FF.png

## [v0.1.0] -- 2026-11-08

### Added

- [panel] both panels (128x128 px) work with hard-coded RGB images
