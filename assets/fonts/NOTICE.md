# Bundled UI fonts

The app ships **Alibaba PuHuiTi 3.0 (阿里巴巴普惠体 3.0)** as the single UI
typeface, including the native player and danmaku overlay. Four weights are
bundled so the renderer and the native player share the same design.

## Alibaba PuHuiTi 3.0

- Upstream: Alibaba Design — <https://fonts.alibabagroup.com/>
- Files:
  - `AlibabaPuHuiTi-3-55-Regular.ttf` (400)
  - `AlibabaPuHuiTi-3-65-Medium.ttf` (500)
  - `AlibabaPuHuiTi-3-75-SemiBold.ttf` (600)
  - `AlibabaPuHuiTi-3-85-Bold.ttf` (700)
- Typographic family: `Alibaba PuHuiTi 3.0` (name ID 16)
- GDI families: `Alibaba PuHuiTi 3.0 55 Regular`, `… 65 Medium`,
  `… 75 SemiBold`. The official 85 Bold file keeps the legacy family name
  `Alibaba PuHuiTi 3.0 55 Regular` with a Bold style, so the native player
  requests that family at weight 700 to reach the real Bold face.
- License: Alibaba PuHuiTi 3.0 is published by Alibaba Design as a free
  commercial-use font; the exact terms are on the official download page.
  The font files are bundled unmodified. If you redistribute the app, confirm
  the current license still permits embedding/redistribution.
- Coverage: 29,296 glyphs; the common simplified set including 巽 is covered.

The files are unmodified official releases. Browser and DirectWrite resolve
the family by its Latin name; the CSS family and the native player use the same
string so the two renderers cannot drift apart.

## Where the files live

- `public/fonts/` — source for the renderer; Vite copies it to `dist/fonts/`.
- `assets/fonts/` — local development copy and licenses; its `.ttf` files are
  excluded from the packaged asar (`!assets/fonts/*.ttf`) so the fonts are not
  shipped three times.
- `native/assets/fonts/` — local copy used by the native player when it runs
  from the Cargo target directory.
- `runtime/assets/fonts/` — copied from `public/fonts/` by
  `scripts/build-engine.ps1`; the native player loads them privately with
  `AddFontResourceExW` and never installs them system-wide.
