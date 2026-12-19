# pixel-frame 🖼️

A retro digital photo frame with 128x128 px.

WIP:

![](docs/photo.jpg)

## Local web API

The frame exposes a small HTTP server on port `80`. Open its control page in a phone or laptop browser on the same Wi-Fi network:

```text
http://<frame-ip>/
```

The frame's IP address is reported by the firmware at startup; one example is `192.168.1.243`. It may change because the address is assigned by DHCP.

Images are read from the SD card using this structure:

```text
/albums/<album>/<image>.png
```

Available API endpoints:

| Method | Endpoint              | Description                                 |
| ------ | --------------------- | ------------------------------------------- |
| `GET`  | `/api/albums`         | Lists album directories                     |
| `GET`  | `/api/albums/<album>` | Lists PNG images in an album (URL-encoded)  |
| `GET`  | `/api/display`        | Returns the currently displayed album/image |
| `PUT`  | `/api/display`        | Displays one selected PNG statically        |

Example display request (`PUT /api/display`, same shape as the `GET` response):

```json
{
  "album": "album-01",
  "image": "image_0001.png"
}
```

## Documentation

- [Datasheets](docs/datasheets.md)
- [Pinouts](docs/pinouts.md)
- [Schemas](docs/schemas.md)
