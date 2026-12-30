# Custom egui overlays for Breakwater

The native `egui` and headless `srt` sinks call the same `draw_ui` function once per
egui pass on the main thread. Each call receives a borrowed `OverlayFrame` with
the targets to draw, advertised endpoints, and the latest traffic statistics.
egui may repeat a layout pass. Use `ctx.input(|i| i.time)` for animation timing.

**Breaking change:** Update old `draw_ui` functions to the signature below and
rebuild the plugin and server together. The loader checks only the Rust compiler
and Breakwater versions. An older plugin with matching version strings can still
have an incompatible callback and crash the process. Use the same source revision,
egui dependencies, and build profile for both.

## Coordinates and targets

Each `OverlayTarget` describes one configured rectangle:

| Field | Meaning |
|---|---|
| `index` | Zero-based position in command-line order, stable across passes. Use it for widget and layer IDs. |
| `source` | Rectangle in original canvas pixels. `source.min` is the Pixelflut `OFFSET`. |
| `destination` | Rectangle to paint into, in egui points. Clip to this rectangle. |

Each native window gets **one target**. Its destination is the displayed canvas
region, excluding any letterboxing. The first entry in the slice can therefore
have a nonzero index. Use `target.index == 0` for first-window-only content.

SRT gets **all targets together** on one offscreen canvas. Each destination
equals its source at one pixel per point. Encoding crops the canvas after the
overlay is drawn, so overlapping outputs share any pixels in their intersection.

## Create a new project that compiles to a dynamic library

From the directory containing your `breakwater` checkout:

```bash
cargo init --lib my-awesome-overlay
cd my-awesome-overlay
```

`Cargo.toml`
```toml
[package]
name = "my-awesome-overlay"
version = "0.1.0"
edition = "2024"

[dependencies]
breakwater-egui-overlay = { path = "../breakwater/breakwater-egui-overlay" }

[lib]
crate-type = ["cdylib"]

[profile.release]
lto = "fat"
codegen-units = 1
```

## Implement the plugin in `src/lib.rs`

```rust
use breakwater_egui_overlay::{DEFAULT_OVERLAY, DynamicOverlay, OverlayFrame, VERSIONS, Versions, egui};

#[unsafe(no_mangle)]
pub extern "C" fn versions() -> Versions {
    VERSIONS
}

#[unsafe(no_mangle)]
pub extern "C" fn new() -> DynamicOverlay {
    DynamicOverlay { draw_ui, ..DEFAULT_OVERLAY }
}

extern "C" fn draw_ui(
    _: *mut std::ffi::c_void,
    ctx: &egui::Context,
    frame: &OverlayFrame<'_>,
) {
    let address = frame.advertised_endpoints.join("\n");
    for target in frame.targets {
        let layer = egui::LayerId::new(
            egui::Order::Foreground,
            egui::Id::unique(("address", target.index)),
        );
        let painter = egui::Painter::new(ctx.clone(), layer, target.destination);
        painter.text(
            target.destination.left_top() + egui::vec2(20.0, 20.0),
            egui::Align2::LEFT_TOP,
            format!("{address}\n{} connections", frame.connections),
            egui::FontId::monospace(24.0),
            egui::Color32::WHITE,
        );
    }
}
```

The other statistics are `frame.ips_v6`, `frame.ips_v4` (distinct connected
addresses), and `frame.bytes_per_s` (incoming bytes per second).

### Optional setup and teardown

`DynamicOverlay::data` is passed to every callback. For a stateful overlay, set
`new` and `drop` to pointers to static function pointers in the returned
`DynamicOverlay`. Breakwater calls them once on load and before unloading the
library, respectively. Leave unused hooks null as in `DEFAULT_OVERLAY`.

```rust
static SETUP: breakwater_egui_overlay::New = setup;
static TEARDOWN: breakwater_egui_overlay::Drop = teardown;

extern "C" fn setup(data: *mut std::ffi::c_void) { /* initialize state */ }
extern "C" fn teardown(data: *mut std::ffi::c_void) { /* release state */ }

// In new(): DynamicOverlay { data, new: &raw const SETUP, drop: &raw const TEARDOWN, draw_ui }
```

## Compile and use

For a release build on Linux:

```bash
cargo build --release
../breakwater/target/release/breakwater --enable-sink egui --egui-ui ./target/release/libmy_awesome_overlay.so
```

For the [headless SRT sink](../README.md#srt), add
`--srt-ui ./target/release/libmy_awesome_overlay.so` to your SRT command.

## 40C3 Blinkenheart

![Sample projector at offset 0 2160 with a half-full heart at 20 Gbit/s](images/40c3-blinkenheart.png)

From the workspace root, build the [40C3 plugin](../breakwater-egui-overlay/examples/40c3/overlay.rs)
together with Breakwater. On Linux:

```sh
cargo build --release -p breakwater --bin breakwater -p breakwater-egui-overlay --example overlay_40c3
target/release/breakwater --enable-sink egui --width 1920 --height 1080 \
  --egui-ui ./target/release/examples/liboverlay_40c3.so \
  --listener-address '[::]:1337' --advertised-endpoint flood.c3pixelflut.de:1337
```

Replace the example address with your public endpoint. For [SRT](../README.md#srt),
add `--features breakwater/srt` to the build and pass
`--srt-ui ./target/release/examples/liboverlay_40c3.so` to the server.

Each projector shows its `OFFSET x y` at top left, the advertised address at top
center, and the traffic card at bottom right. The heart fills up to 40 Gbit/s;
the numeric rate continues above that. The counters show distinct connected IPv6
addresses and total active connections. Both sinks subdivide a target into
1920×1080 projectors when its source is an exact grid of those tiles. Other
source sizes get a single readout fitted to the destination.

Set `FLAG_POLICY` in the server environment and restart to display the
[national flags notice](images/40c3-flag-policy.png) on the top-left projector
of target 0, at (20, 100) in the HD layout. Any value enables it. Unset the
variable and restart to hide it.

The heart is from the [40C3 design package](https://events.ccc.de/congress/2026/infos/styleguide/)
(CC0). Jersey 10 and Hack Bold are bundled with their licenses; egui provides Hack Regular.

## Other examples

- [38c3 overlay](https://github.com/bits0rcerer/breakwater-38c3-overlay)
  - you can use this as a template and customize it to your needs

You can find implementation details [here](../breakwater-egui-overlay/src/lib.rs)
