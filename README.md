# pixel-frame 🖼️

A retro digital photo frame with 128x128 px.

![](docs/attachments/photo.jpg)

## Local web server

The frame exposes a small HTTP server on port `80`. Open its control page in a phone or laptop browser on the same Wi-Fi network:

```text
http://<frame-ip>/
```

![](docs/attachments/web.png)

New albums and images can be added on the upload page, `http://<frame-ip>/upload`. The browser crops each image to a square in the middle and scales it to 128 x 128 pixels before uploading it.

![](docs/attachments/web_upload.png)

### IP address

The frame's IP address is reported by the firmware at startup; one example is `192.168.1.243`. It may change because the address is assigned by DHCP.

To keep the address fixed, create a DHCP reservation (often called "static lease" or "fixed IP") for the frame in your router. The frame registers itself with the hostname `pixel-frame`, so it is easy to find in the router's device list.

If the name does not resolve, map it manually in the hosts file of your computer (`C:\Windows\System32\drivers\etc\hosts` on Windows, `/etc/hosts` on Linux and macOS; editing requires administrator rights):

```text
192.168.1.243  pixel-frame
```

Then open `http://pixel-frame/`. This only works on that computer, and requires the fixed IP from the DHCP reservation.

## SD card

The SD card is structured like this:

```text
SETTINGS.TXT
ALBUMS/
    <ALBUM_01>/
        <IMG_0001>.PNG
        <IMG_0002>.PNG
        ...
    <ALBUM_02>/
        <IMG_0001>.PNG
        <IMG_0002>.PNG
        ...
    ...
```

### File names

The SD card library can only create short file names (format 8.3), which are stored in upper case. All names on the SD card use this form, and the API lists them as stored. 8.3 names are matched case-insensitively; names with a long file name (e.g. created on a PC) are matched exactly.

## API endpoints

| Method | Endpoint                      | Description                                        |
| ------ | ----------------------------- | -------------------------------------------------- |
| `GET`  | `/api/albums`                 | Lists album directories                            |
| `POST` | `/api/albums`                 | Creates an album: `{"name": "HOLIDAY"}`            |
| `GET`  | `/api/albums/<ALBUM>`         | Lists PNG images in an album                       |
| `POST` | `/api/albums/<ALBUM>`         | Uploads a PNG image into an album                  |
| `GET`  | `/api/albums/<ALBUM>/<IMAGE>` | Returns a PNG image file                           |
| `GET`  | `/api/display`                | Returns the currently displayed album/image        |
| `PUT`  | `/api/display`                | Displays an album, starting at an (optional) image |
| `GET`  | `/api/settings`               | Returns the playback settings                      |
| `PUT`  | `/api/settings`               | Changes and saves the playback settings            |

### Albums and uploads

Because only 8.3 names can be created (see [File names](#file-names)):

- **Albums** (`POST /api/albums`): names have 1 to 8 characters (`A-Z`, `0-9`, `_`, `-`). It returns `201`, `409` if the album exists, or `400` for invalid names.
- **Images** (`POST /api/albums/<ALBUM>`, body: the PNG file): the image must be a 128 x 128 PNG of at most 64 KB. The frame names it `IMG_NNNN.PNG`, continuing after the highest number at the end of any image name in the album, and returns `201` with `{"status":"ok","image":"IMG_0001.PNG"}`. It returns `400` for invalid images, `404` if the album does not exist, and `413` for files that are too large.

### Image lists

`GET /api/albums/<ALBUM>` returns `{"album":"ALBUM_01","images":[...],"count":N}`. With `?limit=N` (1 to 8), `images` holds only the first `N` images in playback order, while `count` is still the total; the web pages use this for their galleries. Without `limit`, the full list is returned in directory order; if it does not fit into the frame's 2 KB response buffer (about 130 names), the request fails with `500` and `{"status":"too_many_images"}`.

### Display

Example display request (`PUT /api/display`, same shape as the `GET` response):

```json
{
  "album": "ALBUM_01",
  "image": "IMG_0001.PNG"
}
```

`image` is optional; without it, the album's first image is shown (a random one in `random` playback). Images are ordered by name, case-insensitively and with numbers compared by value (`IMG_2.PNG` before `IMG_10.PNG`).

To play images from every album, use `{"album":"*"}`. The wildcard cannot be combined with `image`, and it advances across all albums using the configured playback mode.

### Settings

Example settings request (`PUT /api/settings`, same shape as the `GET` response):

```json
{
  "playback": "sequential",
  "interval": 5
}
```

| Setting    | Values                                                                                                                                         |
| ---------- | ---------------------------------------------------------------------------------------------------------------------------------------------- |
| `playback` | `off`: keep the current image; `sequential`: next image by name, starting over after the last one; `random`: a random other image of the album |
| `interval` | Seconds per image, `3` to `86400`                                                                                                              |

Both members are optional in a request; omitted ones keep their value. Changes apply immediately, and each display request restarts the interval. Images that fail to load are skipped.

The settings are saved in `SETTINGS.TXT` in the SD card's root directory (same JSON format) and loaded at startup. If the file is missing or invalid, `sequential` with `5` seconds is used.

## Tests

The API can be tested against a running frame with the tests in [firmware/tests/api](firmware/tests/api/README.md).

## Documentation

- [Datasheets](docs/datasheets.md)
- [Pinouts](docs/pinouts.md)
- [Schemas](docs/schemas.md)
