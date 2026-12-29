# Choosing the frame compressor

The web sink sends every frame to every viewer as zlib-compressed data, because
[`DecompressionStream`] is the only decompressor a browser gives us for free - and it only speaks
`gzip`, `deflate` and `deflate-raw`. Brotli and zstd exist in browsers, but only as HTTP
content-encodings, not as an API we can call. So the *format* is fixed at deflate.

The *encoder* is not. This page records what the candidates actually cost, because compressing
frames is by far the most expensive thing this sink does - roughly 90% of its CPU. (The other 10%
is copying the framebuffer and pushing the bytes into the websockets. Compression happens once for
all viewers, only the sending scales with the number of viewers.)

## Results

Each cell is **server CPU usage** followed by **network traffic per viewer**. Higher compression
levels move traffic down and CPU up; the interesting question is which encoder gives the best
traffic for the CPU spent.

| Implementation | level 1 | level 2 | level 3 | level 4 | level 6 | level 8 | level 9 | level 12 |
|---|---|---|---|---|---|---|---|---|
| flate2 / miniz_oxide | 202% / 794 Mbit/s | – | 394% / 639 Mbit/s | – | 546% / 629 Mbit/s | – | 603% / 626 Mbit/s | – |
| flate2 / zlib-rs | **132% / 889 Mbit/s** | 233% / 690 Mbit/s | 267% / 650 Mbit/s | – | 328% / 635 Mbit/s | – | 514% / 626 Mbit/s | – |
| flate2 / zlib-ng | 142% / 889 Mbit/s | – | 275% / 650 Mbit/s | – | 338% / 635 Mbit/s | – | 611% / 626 Mbit/s | – |
| libdeflate | **169% / 663 Mbit/s** | 243% / 652 Mbit/s | – | 266% / 645 Mbit/s | – | 448% / 634 Mbit/s | – | 1011%, see below |

`–` means that level was not measured for that implementation. Note that the level scales are not
the same: flate2 (i.e. zlib) goes up to 9, libdeflate up to 12, and equal numbers do *not* mean
equal compression. libdeflate level 1 already compresses better than zlib level 2.

Every cell above sustained the full 30 fps, except libdeflate level 12, which managed only **7 of
30 fps at 1011% CPU**. Do not use the top levels - across the whole range from level 1 to level 12
you buy about 6% less traffic for six times the CPU.

### Level 0 (no compression)

Level 0 is a special case and is listed separately, because at 8.30 MB per frame not even a
loopback connection kept up with 30 fps, so these numbers are not comparable to the table above:

| Implementation | CPU | achieved |
|---|---|---|
| libdeflate | 24% | 23 fps |
| flate2 / zlib-ng | 29% | 22 fps |
| flate2 / zlib-rs | 32% | 26 fps |
| flate2 / miniz_oxide | **212%** | 19 fps |

This is worth knowing for a different reason: it shows what everything *except* compressing costs.
Copying the framebuffer and pushing ~250 MB/s into the websocket is nearly free. It also shows that
miniz_oxide has no real "store" fast path - it still runs the whole deflate machinery and burns
212% CPU to not compress anything, while libdeflate just copies the bytes.

### sirocco

sirocco was measured on 2026-12-29 with different canvases and newer versions, so these numbers are
not comparable to the tables above. *Collage* mixes a photo, a dashboard screenshot and random
pixels, *photo* is a single photo filling the canvas:

| Canvas | Implementation | level 1 | level 2 | level 3 | level 6 | level 8 | level 9 |
|---|---|---|---|---|---|---|---|
| collage | sirocco | **83% / 533 Mbit/s** | 102% / 517 Mbit/s | 120% / 514 Mbit/s | 174% / 501 Mbit/s | – | 181% / 499 Mbit/s |
| collage | flate2 / zlib-rs | 99% / 633 Mbit/s | 168% / 514 Mbit/s | 184% / 505 Mbit/s | – | – | – |
| collage | libdeflate | 128% / 503 Mbit/s | – | – | 225% / 500 Mbit/s | 262% / 497 Mbit/s | – |
| photo | sirocco | **129% / 1361 Mbit/s** | 198% / 1321 Mbit/s | 250% / 1315 Mbit/s | 392% / 1302 Mbit/s | – | 427% / 1301 Mbit/s |
| photo | flate2 / zlib-rs | 257% / 1652 Mbit/s | 470% / 1308 Mbit/s | 528% / 1298 Mbit/s | – | – | – |
| photo | libdeflate | 271% / 1299 Mbit/s | – | – | 485% / 1285 Mbit/s | 533% / 1284 Mbit/s | – |

Every cell sustained the full 30 fps.

## Which one do I want?

**sirocco is the default.** At level 1 it needs less CPU *and* sends 16-18% less traffic than
zlib-rs. It is pure Rust, which matters because the `web` feature is enabled by default: breakwater
stays buildable anywhere a Rust toolchain runs, with nothing to install.

**Build with `--features web-libdeflate` if traffic matters more to you than CPU.** At level 1
libdeflate sends about 5% less than sirocco, but needs 1.5x to 2x the CPU. Try sirocco at level 2
first: it gets within 3% of libdeflate's traffic and is still cheaper. libdeflate also needs a C
compiler at build time - the library is vendored and built from source, so there is no system
library to install.

Careful when comparing: **the level scales are not comparable.** sirocco and flate2 go up to 9,
libdeflate up to 12, and the same level means a different trade-off for each of them. If you want to
compare fairly, compare at equal traffic.

The ones we did *not* pick:

**flate2 / zlib-rs** is also pure Rust, but it sends the most traffic at level 1. To get down to
about 514 Mbit/s on the collage it needs 168% CPU (level 2), sirocco 120% (level 3).

**flate2 / zlib-ng** buys nothing over zlib-rs (it is the C library zlib-rs was ported from) while
needing both a C compiler *and* cmake.

**flate2 / miniz_oxide** is flate2's default backend. It is slower than zlib-rs at every level.

**flate2 / sirocco** performs the same as using sirocco directly, but does not work in our default
build: flate2 prefers miniz_oxide as soon as any crate in the dependency tree enables it, and egui
does.

## How this was measured

- A static 1920x1080 image (a Minecraft screenshot) flooded onto the canvas via Pixelflut, then
  left alone, so the canvas content is identical for every run:
  `sturmflut ::1 Screenshot_20260712_145807.png -t 1`
- `breakwater --width 1920 --height 1080 --fps 30 --enable-sink web`, release build,
  16 compression chunks (the default).
- Exactly one viewer: a real Chrome watching `http://localhost:8080/`.
- CPU is the sum over all of breakwater's threads across a 12 second window, so 100% means one
  fully busy core. Only the Pixelflut server is measured, not the browser.
- Traffic is the payload actually received over the websocket, measured over a 5 second window
  *after* the CPU window so it cannot disturb it.
- Versions: libdeflater 1.25.2, flate2 1.1.9, miniz_oxide 0.8.9, zlib-rs 0.6.7, libz-ng-sys 1.1.29.
- Hardware: AMD Ryzen AI 9 HX 370 laptop (24 threads).

The sirocco table was measured the same way, except for:

- The *photo* canvas is `docs/images/breakwater.png`, scaled to 1920x1080. The *collage* has the same
  photo and `docs/images/Screenshot_20220210_215752.png` in their original size, plus 400x300 random
  pixels.
- The viewer was a script that reads the websocket and discards the frames. It also decompressed
  some frames of every run and compared them with the canvas.
- Each cell is the median of two runs, with a CPU window of 1 second (photo) or 2 seconds (collage).
  The traffic is the size of a frame times 30 fps.
- Versions: sirocco 0.4.3, flate2 1.2.0, zlib-rs 0.6.10, libdeflater 1.27.1.

[`DecompressionStream`]: https://developer.mozilla.org/en-US/docs/Web/API/DecompressionStream
