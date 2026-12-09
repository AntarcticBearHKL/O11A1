# Third-party notices

- **FFmpeg** (`runtime/ffmpeg/bin/ffmpeg.exe`, `ffprobe.exe`) — the bundled build is
  distributed under its own license (LGPL/GPL depending on the build). See the
  FFmpeg project for the exact terms and source offer. The app invokes it as a
  separate process for decoding/probing and downloading (`-c copy`).
- **Alibaba PuHuiTi 3.0** — free commercial-use font published by Alibaba
  Design; the bundled files live in `public/fonts/`, `assets/fonts/`,
  `native/assets/fonts/` and the runtime font folder. Upstream:
  <https://fonts.alibabagroup.com/>. The official 85 Bold file keeps the legacy
  family name `Alibaba PuHuiTi 3.0 55 Regular`; the native player selects its
  Bold face by weight. Confirm the current license before redistributing the
  app.
- **Electron**, **React**, **Vite**, **qrcode** — MIT / ISC / Apache-2.0 as
  applicable; their license files are in `node_modules`.
- **Bilibili APIs** — this is an unofficial client; no Bilibili code or media is
  redistributed. Users are responsible for their own account and content.
