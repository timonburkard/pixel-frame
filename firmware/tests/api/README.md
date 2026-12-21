# Web API tests

Tests the web API of a running pixel-frame over the network. They need a flashed frame on the same network, so they are not run in CI (CI only checks that they compile and pass clippy).

The SD card must contain at least one album with at least one PNG image. The tests switch the image shown on the frame (via `PUT /api/display`) and, before the first test, set `sequential` playback with a `5` s interval (via `PUT /api/settings`). The settings are saved in `SETTINGS.TXT` and are not restored afterwards; the albums are never modified.

## Running

```shell
cd firmware/tests/api
cargo test
```

The frame is reached at `pixel-frame` by default (see the hosts file setup in the [main README](../../../README.md)). To use its IP address instead, set `PIXEL_FRAME_HOST`:

```shell
# PowerShell
$env:PIXEL_FRAME_HOST = "192.168.1.243"; cargo test

# bash
PIXEL_FRAME_HOST=192.168.1.243 cargo test
```

`PIXEL_FRAME_HOST` also accepts `host:port`.

## Notes

- The tests run one at a time even without `--test-threads=1`, because the frame serves only one connection at a time.
- This crate builds for the host, not the MCU: [.cargo/config.toml](.cargo/config.toml) overrides the firmware's build target, which needs Rust 1.91 or newer, so [rust-toolchain.toml](rust-toolchain.toml) pins a newer toolchain than the firmware.
