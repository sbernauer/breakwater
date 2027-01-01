# Changelog

All notable changes to this project will be documented in this file.

## [Unreleased]

### Changed

- BREAKING: `Parser::parse` (and the C bindings) return the number of parsed bytes instead of the last parsed byte ([#134]).

### Fixed

- Keep running when the statistics can't be saved, e.g. because the disk is full ([#123]).
  Previously, a single failed save made breakwater drop all connections until it was restarted.
- Release the connection when a client disconnects without reading our response ([#124]).
  Previously, it counted towards `--connections-per-ip` and the connections in the statistics until breakwater was restarted.
- Wait 100 ms after failing to accept a connection, e.g. because all file descriptors are in use ([#125]).
  Previously, breakwater retried in a busy loop, which used a whole CPU core and flooded the logs.
- Keep updating the Prometheus metrics after the exporter fell behind, e.g. because the system was overloaded ([#127]).
  Previously, they kept their last values until breakwater was restarted.
- Keep running if the VNC sink fell behind on the statistics, e.g. because the system was overloaded ([#128]).
  Previously, the whole server stopped.
- Record and stream videos at the right speed when using the ffmpeg sink, and respect `--fps` ([#129]).
  Previously, they were about 17% too slow, and ffmpeg always got 30 frames per second.
- Stop the server if a sink panics, as we already do if it fails ([#130]).
  Previously, breakwater kept running without that sink.
- Reject `--ffmpeg-rtmp-address` in combination with `--ffmpeg-video-save-folder`, as we don't support both at once ([#130]).
  Previously, the ffmpeg sink panicked.
- Refuse to start the VNC sink if the canvas is lower than 36 pixels ([#130]).
  Previously, the sink panicked.
- Reject invalid values for `--fps`, such as `0` ([#131]).
  Previously, e.g. the web sink panicked.
- Restore the denied connections from the statistics save file ([#132]).
  Previously, they started at zero again after every restart.
- Don't show leftover memory contents to VNC viewers, e.g. before the first frame is drawn ([#133]).
- Don't lose commands that are split across two reads from the network ([#134]).
  Previously, this happened if a read didn't contain any complete command, and right after `SIZE`, `HELP` and `PXMULTI`.
  It also happened after more than 22 bytes of invalid commands, which could draw a pixel at the wrong position as well.
  A split `PB` command drew a pixel with the wrong color or at the wrong position.
- Wait for ffmpeg to finish the video on shutdown ([#135]).
  Previously, recordings were unreadable if breakwater was stopped with `SIGTERM` (e.g. by `docker stop`), and outside of containers ffmpeg kept running forever.
  Breakwater also didn't stop if ffmpeg hung, e.g. because the RTMP server didn't answer.
  The ffmpeg sink now needs ffmpeg 6.0 or newer.
- Keep the existing statistics save file intact if saving fails midway, e.g. because the disk is full, or if breakwater gets killed while saving ([#136]).
  Previously, the file was cut off and breakwater refused to start with it.
- Count all bytes a client sent in the statistics ([#137]).
  Previously, up to 250 ms of traffic could be missing per connection, and connections shorter than that weren't counted at all.
- Execute the command after an invalid one when using the `original` parser, which is the default ([#138]).
  Previously, it was ignored if the invalid command had no y coordinate, e.g. `PX 12` or `OFFSET 12`.
- Blend with the correct color of the existing pixel when using the `alpha` feature ([#139]).
  Previously, the color channels were mixed up, e.g. half transparent blue over red resulted in pure blue.
- Limit the size of websocket messages from clients of the web sink to what a chat message needs ([#140]).
  Previously, they could be up to 64 MiB large, and the server kept them in memory until they were complete.
- Refuse to start if the VNC sink can't listen on one of its addresses, e.g. because the port is already in use ([#141]).
  Previously, breakwater kept running without the VNC server.
- Draw the last row of the canvas above the statistics when using the VNC sink ([#142]).
  Previously, it always stayed black.
- Stop breakwater when the window of the winit sink is closed, as the egui sink already does ([#143]).
  Previously, the close button did nothing.
- Don't draw wrong pixels if the header of a `PXMULTI` command is split across two reads ([#144]).

[#123]: https://github.com/sbernauer/breakwater/pull/123
[#124]: https://github.com/sbernauer/breakwater/pull/124
[#125]: https://github.com/sbernauer/breakwater/pull/125
[#127]: https://github.com/sbernauer/breakwater/pull/127
[#128]: https://github.com/sbernauer/breakwater/pull/128
[#129]: https://github.com/sbernauer/breakwater/pull/129
[#130]: https://github.com/sbernauer/breakwater/pull/130
[#131]: https://github.com/sbernauer/breakwater/pull/131
[#132]: https://github.com/sbernauer/breakwater/pull/132
[#133]: https://github.com/sbernauer/breakwater/pull/133
[#134]: https://github.com/sbernauer/breakwater/pull/134
[#135]: https://github.com/sbernauer/breakwater/pull/135
[#136]: https://github.com/sbernauer/breakwater/pull/136
[#137]: https://github.com/sbernauer/breakwater/pull/137
[#138]: https://github.com/sbernauer/breakwater/pull/138
[#139]: https://github.com/sbernauer/breakwater/pull/139
[#140]: https://github.com/sbernauer/breakwater/pull/140
[#141]: https://github.com/sbernauer/breakwater/pull/141
[#142]: https://github.com/sbernauer/breakwater/pull/142
[#143]: https://github.com/sbernauer/breakwater/pull/143
[#144]: https://github.com/sbernauer/breakwater/pull/144

## [0.24.0] - 2026-12-29

### Added

- Add the experimental `simd` parser, select it with `--parser simd` ([#108]).
  It parses shuffled commands up to 2.5x faster than `original` and needs ~20% fewer CPU cycles per byte in the server, but is slower for commands with 1-digit coordinates (as used with `OFFSET`).
  It only recognizes commands at the start of a line and may set a pixel for `PX` commands with invalid coordinates.
  It doesn't support the `binary-set-pixel` and `binary-sync-pixels` features, so breakwater refuses to start with these combinations.

### Changed

- Rewrite the canvas rendering of the `egui` sink: it now displays the canvas as an egui texture instead of using a custom renderer ([#106]).
- The `web` sink compresses its frames with [sirocco](https://crates.io/crates/sirocco) instead of zlib-rs ([#120]).
  At the default compression level it sends 16-18% less traffic per viewer and needs 16-50% less CPU, depending on the canvas.
  Builds with the `web-libdeflate` feature still use libdeflate.
- BREAKING: The Docker image compresses the frames of the `web` sink with sirocco instead of libdeflate ([#120]).
  At the default compression level it needs 35-52% less CPU, but sends 5-6% more traffic per viewer.
  `--web-frame-compression-level` only accepts levels up to 9 instead of 12, so breakwater refuses to start with a higher one.
- BREAKING: Custom egui overlays need to export `versions_v2()` instead of `versions()`, see [the docs](https://github.com/sbernauer/breakwater/blob/0.24.0/docs/custom-overlay.md) ([#121]).
  Breakwater now also checks the egui version of the overlay.
  Previously, it could crash when loading an overlay built against a different egui version.

### Fixed

- Keep accepting new connections when a client resets its connection right after connecting ([#119]).
  Previously, a single such client stopped breakwater from accepting any new connections until it was restarted.

[#106]: https://github.com/sbernauer/breakwater/pull/106
[#108]: https://github.com/sbernauer/breakwater/pull/108
[#119]: https://github.com/sbernauer/breakwater/pull/119
[#120]: https://github.com/sbernauer/breakwater/pull/120
[#121]: https://github.com/sbernauer/breakwater/pull/121

## [0.23.0] - 2026-11-02

### Added

- BREAKING: Add `TimeTrackingFrameBuffer` behind `time-tracking` features ([#84]).
  As this feature is mutually exclusive with `alpha` and `binary-pixel-sync`, `--all-features` will now fail to compile.
  Please choose the required features explicitly instead.
- Add a `web` sink, which serves a Web UI showing the canvas, live statistics and a chat ([#100], [#104]).
  Spectators only need a browser, the server needs neither a graphical environment nor any additional system libraries.
  Enable it with `--enable-sink web`, it listens on `[::]:8080` unless told otherwise.
  The new `web` feature is enabled by default.
- Support arbitrary strings as `--advertised-endpoint` ([#105]).
- Add the CLI argument `--parser` to select the parser implementation: `original` (default) or `refactored` ([#109]).
  `refactored` doesn't support the `binary-sync-pixels` feature, so breakwater refuses to start with that combination.

### Changed

- BREAKING: The CLI argument `--statistics-save-interval-s` was renamed to `--statistics-save-interval` and now accepts a human time duration.
  E.g. instead of `--statistics-save-interval-s 20` now use `--statistics-save-interval 20s` ([#96]).
- BREAKING: The CLI argument `--egui-advertised-endpoint` was renamed to `--advertised-endpoint`, because it will be used for new sinks in the future as well ([#99]).
- The CLI argument `--vnc-listen-address` now defaults to `0.0.0.0:5900` and `[::]:5900`, so that `--enable-sink vnc` alone is enough ([#101]).
  Both defaults are needed, as libvncserver binds a dedicated socket per IP version.
- Improve derivation of the advertised endpoints from the `--listener-address`es ([#105]).
- We now only allow 3 HELP calls per connection. Previously, it was 3 HELP calls per read from the socket ([#107]).
- The `original` and `refactored` parsers detect the SIMD instruction set of the CPU (SSE2, SSE4.2, AVX2 or AVX-512) at runtime ([#110]).
  This speeds up the release binaries and the Docker image, which are built without `-C target-cpu=native`.
  Also the parsing of hexadecimal colors needs fewer instructions.
- breakwater now builds on stable Rust (1.99.1), nightly is no longer needed ([#113]).
- `cargo build` no longer passes `-C target-cpu=native`, so a self-compiled binary runs on every CPU of its target ([#114]).
  Since the parsers detect the SIMD instruction set at runtime ([#110]), it made no measurable performance difference anymore.

### Fixed

- Let breakwater exit as soon as a sink reports an error ([#95]).
- Handle `SIGTERM` (as sent by e.g. `docker stop` or systemd) the same way as Ctrl+C ([#102]).
  Previously the process was killed right away, so no sink got the chance to shut down.
- Fix race condition on writing zeroed statistics file on startup ([#103]).

[#84]: https://github.com/sbernauer/breakwater/pull/84
[#95]: https://github.com/sbernauer/breakwater/pull/95
[#96]: https://github.com/sbernauer/breakwater/pull/96
[#99]: https://github.com/sbernauer/breakwater/pull/99
[#100]: https://github.com/sbernauer/breakwater/pull/100
[#101]: https://github.com/sbernauer/breakwater/pull/101
[#102]: https://github.com/sbernauer/breakwater/pull/102
[#103]: https://github.com/sbernauer/breakwater/pull/103
[#104]: https://github.com/sbernauer/breakwater/pull/104
[#105]: https://github.com/sbernauer/breakwater/pull/105
[#107]: https://github.com/sbernauer/breakwater/pull/107
[#109]: https://github.com/sbernauer/breakwater/pull/109
[#110]: https://github.com/sbernauer/breakwater/pull/110
[#113]: https://github.com/sbernauer/breakwater/pull/113
[#114]: https://github.com/sbernauer/breakwater/pull/114

## [0.22.0] - 2026-06-20

### Added

- Moved prometheus metric exposition behind the `prometheus` feature.
  This allows you to build breakwater on platforms where the `prometheus` [currently](https://github.com/tikv/rust-prometheus/issues/565) fails to compile (e.g. 32 bit targets).

### Changed

- BREAKING: Refactor CLI arguments ([#89]).
  - Add a single option `-s/--enable-sink <sinkname>`, which replaces all the other sink-enabling flags (like --ndi) and can be specified multiple times (once per desired sink).
    Each sink is disabled by default, but breakwater warns if none is enabled.
  - Rename all existing sink-specific-options to start with <sinkname>. This was notably not the case for ffmpeg, some vnc options, and egui.
  - Made it an error to specify options for sinks that are not enabled. In the same vein, obviously some sinks require certain options to be specified (just like now, except those options currently also usually enable the sink in the first place).
  - In `--help`, the options are now grouped by sink using a standard header.
  - Some typical usage pattern examples:
    - Instead of `--native-display` now use `--enable-sink egui`
    - Instead of `--vnc-listen-address 0.0.0.0:5900 --text foo` now use `--enable-sink vnc --vnc-listen-address 0.0.0.0:5900 --vnc-text foo`
- BREAKING: The default sink feature set has changed: By default we now only enable `winit` and `egui` ([#89]).<br>
  They require a graphical environment, but most people getting started with breakwater will likely do that on a desktop, servers admins generally know what they are doing (tm).
  Once we have a webserver we might want to re-visit that choice.
- Bump `ndi-sdk-sys` to `0.1.1` (instead of a forked version) as it now supports Linux.
  Due to this we now only depend on crates.io crates, so we can push to it again ([#91]).

[#89]: https://github.com/sbernauer/breakwater/pull/89
[#91]: https://github.com/sbernauer/breakwater/pull/91

## [0.21.0] - 2026-06-15

### Added

- Add an [NDI](https://ndi.video/) sink.
  It's a high-quality low-latency network video streaming protocol, i.e. ideal for Pixelflut ([#79]).

### Fixed

- Raise an error in case the `statistics.json` is written by an older version and can not be deserialized any more.
  Previously, we would ignore such an error, which results in all statistics being lost ([#77]).

[#77]: https://github.com/sbernauer/breakwater/pull/77
[#79]: https://github.com/sbernauer/breakwater/pull/79

## [0.20.0] - 2026-01-05

### Changed

- **BREAKING**: Removed `--vnc` & `--vnc-port` CLI arguments in favor of `--vnc-listen-address`, which can be set multiple times. 
  This improves the control over where the VNC server is listening.
  Due to a limitation on how the VNC server is constructed, only one bind address per IP version is supported.
  Use `--vnc-listen-address 0.0.0.0:5900 --vnc-listen-address '[::]:5900'` to restore the old behavior ([#74]).
- `-l` & `--listen-address` can now be set multiple times to listen on specific addresses ([#74])

[#74]: https://github.com/sbernauer/breakwater/pull/74

## [0.19.0] - 2025-12-29

### Added

- Added C bindings for the breakwater-parser.
  They are rather minimal, but should be sufficient to use the parser from C code, such as f-stack or VPP.
  Documentation is in `breakwater-parser-c-bindings/README.md` ([#64])

### Changed

- Relax shared memory size check. It now only warns when the shared memory is too big.
  This e.g. might be the case when pixelflut-v6 crates the shared memory, as it also has statistics bytes after the framebuffer ([#63])

### Fixed

- Make egui overlay movable ([#71])

[#63]: https://github.com/sbernauer/breakwater/pull/63
[#64]: https://github.com/sbernauer/breakwater/pull/64
[#71]: https://github.com/sbernauer/breakwater/pull/71

## [0.18.1] - 2025-05-02

### Fixed

- Fix wrong `PXMULTI` command handling introduced in [#55] ([#60]).

[#60]: https://github.com/sbernauer/breakwater/pull/60

## [0.18.0] - 2025-04-25

### Added

- Support using shared memory for the framebuffer.
  This enables other applications to read and write Pixel values of the framebuffer and can be used
  to persist the canvas across restarts ([#55])

### Changed

- Bump to `2024` Rust edition ([#52])
- Replace `snafu` with `eyre` and `thiserror` for error handling ([#53])
  - Use `color-eyre` for prettier error reports
- Use `tracing` for logging ([#54])

[#52]: https://github.com/sbernauer/breakwater/pull/52
[#53]: https://github.com/sbernauer/breakwater/pull/53
[#54]: https://github.com/sbernauer/breakwater/pull/54
[#55]: https://github.com/sbernauer/breakwater/pull/55

## [0.17.0] - 2025-02-14

### Added

- Add a customizable multi-window native display using egui ([#48])

### Fixed

- BREAKING: Count IPv4 and IPv6 statistics individually to avoid confusion.
  Because of this, the Prometheus metrics `breakwater_ips` and `breakwater_legacy_ips` have been removed,
  use `breakwater_ips_v4` and `breakwater_ips_v6` instead ([#50])
- Ensure statistic information updates are send periodically ([#49])

[#48]: https://github.com/sbernauer/breakwater/pull/48
[#49]: https://github.com/sbernauer/breakwater/pull/49
[#50]: https://github.com/sbernauer/breakwater/pull/50

## [0.16.3] - 2025-01-11

### Fixed

- Receive buffers for pixelflut connections that were leaked before will now be properly deallocated ([#46])
- Errors while allocating receive buffers for pixelflut connections are now handled properly ([#46])

[#46]: https://github.com/sbernauer/breakwater/pull/46

## [0.16.2] - 2024-12-30

### Fixed

- Ignore spurious zero-sized window buffers in native display sink ([#42])
- Use physical size for winit window in native display sink ([#42])

[#42]: https://github.com/sbernauer/breakwater/pull/42

## [0.16.1] - 2024-09-02

### Fixed

- Fixed problem with docker build, which resulted in 0.16.0 to be missing on Docker Hub ([#40])
- Only offer the CLI arguments `--vnc` and `--native-display` when the corresponding features are enabled ([#41])

[#40]: https://github.com/sbernauer/breakwater/pull/40
[#41]: https://github.com/sbernauer/breakwater/pull/41

## [0.16.0] - 2024-08-19

### Added

- Added support for binary sync protocol behind the `binary-sync-pixels` feature ([#34])
- Added support for native display output ([#38])

### Changed

- BREAKING: Feature `binary-commands` has been renamed to `binary-set-pixel` ([#34])
- BREAKING: Remove the `breakwater-core` crate ([#37])
- Add a `FrameBuffer` trait, rename the existing implementation one to `SimpleFrameBuffer` ([#37])
- Add a `DisplaySink`´trait, so that new sinks can be added more easily ([#38])
- BREAKING: No display sink is now started by default. To start the VNC server add the `--vnc` CLI argument ([#38])

### Fixed

- Performance improvement due to addition of missing set of `last_byte_parsed` when sending binary pixel commands ([#36])
- Minor performance improvement when parsing `HELP` and `SIZE` requests ([#36])

[#34]: https://github.com/sbernauer/breakwater/pull/34
[#36]: https://github.com/sbernauer/breakwater/pull/36
[#37]: https://github.com/sbernauer/breakwater/pull/37
[#38]: https://github.com/sbernauer/breakwater/pull/38

## [0.15.0] - 2024-06-12

### Added

- Support binary protocol ([#33])
- Try to improve performance by calling `madvise` to inform Kernel we are reading sequentially ([#24])
- Expose metric on denied connection counts ([#26])
- Print nicer error messages ([#32])

### Changed

- Ignore repeated `HELP` requests ([#25])
  - Only the first 2 requests of any `parse` patch are answered
  - Answers `Stop spamming HELP!` on the third request
  - Doesn't respond to any further requests

[#24]: https://github.com/sbernauer/breakwater/pull/24
[#25]: https://github.com/sbernauer/breakwater/pull/25
[#26]: https://github.com/sbernauer/breakwater/pull/26
[#32]: https://github.com/sbernauer/breakwater/pull/32
[#33]: https://github.com/sbernauer/breakwater/pull/33

## [0.14.0] - 2024-05-30 at GPN 22 :)

### Added

- Command line option `--connections-per-ip` that allows limiting the number of connections per ip address. Default is unlimited ([#22])

### Fixed

- Raise `ffmpeg` errors as early as possible, e.g. when the `ffmpeg` command is not found

[#22]: https://github.com/sbernauer/breakwater/pull/22

## [0.13.0] - 2024-05-15

### Added

- Also release binary for `aarch64-apple-darwin`

### Changed

- Second rewrite with the following improvements: ([#21])
  * Put `Parser` behind a trait, so that we can have multiple implementations in parallel
  * Use cargo workspaces
  * Better error handling using snafu
- BREAKING: Build release binaries without support for VNC, as this
  * Has a dependecy on a dynamically linked library on the host executing the binary
  * Needs a cross-compilation (which didn't work), as the macOS GitHub runners all run on arm and we try to build an x86 binary

[#21]: https://github.com/sbernauer/breakwater/pull/21
