# breakwater
breakwater is a very fast [Pixelflut](https://wiki.cccgoe.de/wiki/Pixelflut) server written in Rust. It is heavily inspired by [Shoreline](https://github.com/TobleMiner/shoreline).

It claims to be the fastest Pixelflut server in existence - at least at the time of writing 02/2022.
![breakwater logo](docs/images/breakwater.png)

# Features
1. Accepts Pixelflut commands
2. Many possible outputs:
  - Serve a Web UI, so that everybody can watch in their browser (including live statistics and a chat)
  - Start a native display window in your graphical environment (using either winit or egui)
  - Start a VNC server so that everybody can watch
  - Stream to an RTMP sink, so that you can e.g. directly live-stream into Twitch or YouTube
  - Provide an [NDI](https://ndi.video) source
  - … all of these can be used at the same time
5. Exposes Prometheus metrics
6. IPv6 and legacy IP support

# Available Pixelflut commands
Commands must be sent newline-separated, for more details see [Pixelflut](https://wiki.cccgoe.de/wiki/Pixelflut)
* `HELP`: Prints a help text with the available commands.
* `PX x y rrggbb`: PX x y rrggbb: Color the pixel (x,y) with the given hexadecimal color rrggbb, e.g. `PX 10 10 ff0000`
* `PX x y rrggbbaa`: Color the pixel (x,y) with the given hexadecimal color rrggbb (alpha channel is ignored for now), e.g. `PX 10 10 ff0000ff`
* `PX x y gg`: Color the pixel (x,y) with the hexadecimal color gggggg. Basically this is the same as the other commands, but is a more efficient way of filling white, black or gray areas, e.g. `PX 10 10 00` to paint black
* `PX x y`: Get the color value of the pixel (x,y), e.g. `PX 10 10`
* `PBxxyyrgba`: Binary version of the `PX` command. `x` and `y` are little-endian 16 bit coordinates, `r`, `g`, `b` and `a` are a byte each. There is **no** newline after the command.
Tipp: For most use-cases this is the most efficient format with 10 bytes per pixel ;)
* `PXMULTI<startX:16><startY:16><len:32><rgba 1 of (startX, startY)><rgba 2 of (startX + 1, startY)><rgba 3 of (startX + 1, startY)>...<rgba len>`: EXPERIMENTAL binary syncing of whole pixel areas. Please note that for performance reasons this will be copied 1:1 to the servers framebuffer. The server will just take the following <len> bytes and memcpy it into the framebuffer, so the alpha channel doesn't matter and you might mess up the screen. This is intended for export-use, especially when syncing or combining multiple Pixelflut screens across multiple servers.
Note: This command needs to be enabled using the `binary-sync-pixels` feature
* `SIZE`: Get the size of the drawing surface, e.g. `SIZE 1920 1080`
* `OFFSET x y`: Apply offset (x,y) to all further pixel draws on this connection. This can e.g. be used to pre-calculate an image/animation and simply use the OFFSET command to move it around the screen without the need to re-calculate it, e.g. `OFFSET 100 100`

# Usage

The easiest way is to continue with the provided [Ready to use Docker setup](#run-in-docker-container) below.

If you prefer the manual way you need to have [Rust installed](https://www.rust-lang.org/tools/install).
The performance should be the same as with the Docker image or the release binaries, as breakwater detects the SIMD instructions your CPU supports at runtime.

## Running on desktop

In case you have an graphical system, you can directly view the canvas using the `egui` (or `winit` sink):

```bash
cargo run --release -- --enable-sink egui
```

## Running on server

As servers mostly don't have a graphical system, the easiest way to let people watch is the web sink.
It serves a Web UI showing the canvas, live statistics and a chat, so spectators only need a browser.
The web feature is enabled by default and doesn't need any additional system libraries.

```bash
cargo run --release -- --enable-sink web
```

The Web UI is then available at `http://<your-server>:8080`.
Use `--web-listen-address` to bind somewhere else, the argument can be repeated in case you need to
bind to multiple addresses explicitly.

Alternatively you can start a VNC server and connect any VNC client to it.
You may need to install some additional packages with `sudo apt install clang pkg-config libvncserver-dev`
Then you can directly run the server with

```bash
cargo run --release --features vnc -- --enable-sink vnc
```
The default settings should provide you with a ready-to-use server.

| Port | Description                 |
|------|-----------------------------|
| 1234 | Pixelflut server            |
| 5900 | VNC server                  |
| 8080 | Web UI                      |
| 9100 | Prometheus metrics exporter |

The get a list of options try

```bash
cargo run --release -- --help
```

<details>
  <summary>Output</summary>

```bash
cargo run --release --features vnc,ndi -- -h
    Finished release [optimized] target(s) in 0.04s
     Running `target/release/breakwater --help`
Pixelflut server

Usage: breakwater [OPTIONS]

Options:
      --width <WIDTH>
          Width of the drawing surface [default: 1280]
      --height <HEIGHT>
          Height of the drawing surface [default: 720]
  -f, --fps <FPS>
          Frames per second the server should aim for [default: 30]
  -p, --prometheus-listen-address <PROMETHEUS_LISTEN_ADDRESS>
          Listen address the Prometheus exporter should listen on [default: [::]:9100]
      --shared-memory-name <SHARED_MEMORY_NAME>
          Create (or use an existing) shared memory region for the framebuffer. This enables other applications to read and write Pixel values to the framebuffer or can be used to persist the canvas across restarts
      --parser <PARSER>
          The used parser implementation [default: original] [possible values: original, refactored, simd]
  -h, --help
          Print help (see more with '--help')
  -V, --version
          Print version

Network listener options:
  -l, --listener-address <LISTEN_ADDRESSES>
          Listen address to bind to (multiple can be specified). The default value will listen on all interfaces for IPv4 and IPv6 packets [default: [::]:1234]
      --advertised-endpoint <HOST:PORT>
          Specify one or more pixelflut endpoints to display to spectators
      --network-buffer-size <NETWORK_BUFFER_SIZE>
          The size in bytes of the network buffer used for each open TCP connection. Use at least 64 KB (64_000 bytes) [default: 262144]
  -c, --connections-per-ip <CONNECTIONS_PER_IP>
          Allow only a certain number of connections per ip address

Statistics save file options:
      --disable-statistics-save-file
          Disable periodical saving of statistics into save file
      --statistics-save-file <STATISTICS_SAVE_FILE>
          Save file where statistics are periodically saved. The save file will be read during startup and statistics are restored. To reset the statistics simply remove the file [default: statistics.json]
      --statistics-save-interval <STATISTICS_SAVE_INTERVAL>
          Interval in which the statistics save file should be updated [default: 10s]

Sink options:
  -s, --enable-sink <ENABLED_SINKS>  Enable an arbitrary number of sinks (argument can be repeated). The availability of sinks depends on the enabled features [possible values: ffmpeg, egui, winit, ndi, vnc, web]

ffmpeg sink options:
      --ffmpeg-rtmp-address <RTMP_ADDRESS>
          Enable rtmp streaming to configured address, e.g. `rtmp://127.0.0.1:1935/live/test`
      --ffmpeg-video-save-folder <VIDEO_SAVE_FOLDER>
          Enable dump of video stream into file. File location will be `<VIDEO_SAVE_FOLDER>/pixelflut_dump_{timestamp}.mp4`

egui sink options:
      --egui-viewport <VIEWPORTS>  Specify a view port to display the canvas or a certain part of it. Format: `<offset_x>x<offset_y>,<width>x<height>`. Might be specified multiple times for more than one viewport. Useful for multi-projector setups. Defaults to display the entire canvas
      --egui-ui <UI>               Provide a path to a dylib containing a custom egui overlay

NDI sink options:
      --ndi-source-name <SOURCE_NAME>  Readable NDI source name [default: "Pixelflut server (breakwater)"]

VNC sink options:
      --vnc-listen-address <VNC_LISTEN_ADDRESSES>
          VNC server listen address to bind to (multiple can be specified). Only one address of each IP version can be specified. The default values listen on all interfaces for IPv4 and IPv6 packets [default: 0.0.0.0:5900 [::]:5900]
      --vnc-text <TEXT>
          Text to display on the screen [default: "Pixelflut server (breakwater)"]
      --vnc-font <FONT>
          The font used to render the text on the screen. Should be a ttf file. If you use the default value a copy that ships with breakwater will be used - no need to download and provide the font [default: Arial.ttf]

web sink options:
      --web-listen-address <WEB_LISTEN_ADDRESSES>
          Web server listen address to bind to (multiple can be specified). The default value will listen on all interfaces for IPv4 and IPv6 packets [default: [::]:8080]
      --web-frame-compression-level <FRAME_COMPRESSION_LEVEL>
          The compression level to use to compress frames before sending them to the connected clients [default: 1]
      --web-frame-compression-chunks <FRAME_COMPRESSION_CHUNKS>
          The number of independently-compressed chunks a frame is split into before compression [default: 16]
      --web-chat-messages-per-minute <CHAT_MESSAGES_PER_MINUTE>
          Maximum number of chat messages a single IP address may send per minute in the WebUI [default: 10]
```
</details>

You can also build the binary with `cargo build --release`. The binary will be placed at `target/release/breakwater`.

## Compile time features

Breakwater also has some compile-time features for dependency or performance reasons.
You can get the list of available features by looking at the [Cargo.toml](Cargo.toml).
As of writing the following features are supported:

* `prometheus` (enabled by default): Enables the Prometheus metrics exporter. Can be disabled to support compilation on 32-bit targets.
* `egui` (enabled by default): Enables an advanced customizable graphical frontend on your local system. Please note that this requires a graphical environment.
* `winit` (enabled by default): Enables a minimalist graphical window on your local system. Please note that this requires a graphical environment.
* `web` (enabled by default): Starts a web server serving a Web UI, which shows the canvas, live statistics and a chat.
* `web-libdeflate` (disabled by default): Compresses the `web` sink's frames with libdeflate instead of the default zlib-rs. Offers a better compression/CPU usage ratio, but needs a C compiler to build (the library itself is vendored, there is nothing to install). See [the web sink's README](breakwater/src/sinks/web/README.md).
* `ndi` (disabled by default): Enables NDI video streaming. This requires the proprietary NDI SDK to be installed, see below.
* `srt` (disabled by default, Linux): Streams [named crops over encrypted SRT](#srt) using a headless egui renderer and hardware video encoders.
* `vnc` (disabled by default): Starts a VNC server, where users can connect to. Needs `libvncserver-dev` to be installed. Please note that the VNC server offers basically no latency, but consumes quite some CPU.
* `alpha` (disabled by default): Respect alpha values during `PX` commands. Disabled by default as this can cause performance degradation.
* `binary-set-pixel` (disabled by default): Allows use of the `PB` command.
* `binary-sync-pixels`(disabled by default): Allows use of the `PXMULTI` command.
* `time-tracking` (disabled by default, `breakwater-parser` only): Tracks the write timestamp of every pixel by packing it into the same `u64` as the color. Intended for distributed pixelflut installations.

Some features are mutually exclusive and will fail to compile when combined (with an explanatory error). In particular, `time-tracking` cannot be combined with `alpha` (a distributed setup can't guarantee correct alpha) or with `binary-sync-pixels` (the time-tracking framebuffer has a different memory layout than `PXMULTI` expects). For this reason `--all-features` does not compile; enable explicit, compatible feature sets instead.

To e.g. turn the local display windows off, build with

```bash
cargo run --release --no-default-features
```

Enable (any number of) desired features with

```bash
cargo run --release --features vnc,alpha
```

## NDI

[NDI](https://ndi.video) is a network video streaming protocol. Its major advantages for Pixelflut are the low latency, efficiency, high quality (almost lossless), automatic discovery via mDNS, and support in lots of software (e.g. OBS and GStreamer) and professional hardware. You should be familiar with the architecture and operating principle of NDI if you want to use it.

In order to use NDI, you need to install the *proprietary* NDI SDK from Vizrt/NewTek, which works on x86_64 only and requires SSE4.2. DistroAV, the OBS plugin for NDI support, has [excellent installation documentation](https://github.com/DistroAV/DistroAV/wiki/1.-Installation#required-components---ndi-runtime). If your Linux distribution offers a package (e.g. nonfree Fedora, Arch User Repository), use that instead. If you are still running into issues, your install location is probably unusual and/or you are missing Clang/LLVM. Refer to the [rust-ndi-sdk](https://github.com/kleinesfilmroellchen/rust-ndi-sdk) usage instructions in this case. NDI is untested on Windows, but should work as long as you install the Windows SDK and follow rust-ndi-sdk’s instructions. As of writing (2026-06), rust-ndi-sdk does not support macOS.

Tested versions of the NDI SDK include version 6.3.2.0; any NDI 6 release should work.

Breakwater’s use of NDI is conventional. The framerate and resolution of the NDI stream are set according to the command-line parameters (`--width`, `--height`, and `--fps`). Pixel format is `RGBX` (aka. 32-bit aligned RGB without alpha). No audio stream is added. The source is advertised via mDNS and does not use any custom groups.

Disclaimer: This project is not in any way affiliated with NDI® or NewTek/Vizrt. NDI is a registered trademark of NDI Vizrt AB.

## SRT

The `srt` sink renders the full canvas once, then encodes each named rectangle as a separate video-only MPEG-TS stream. It runs without a display server. The built-in overlay starts 20 pixels from the top left of each crop and shows the addresses selected by `--advertised-endpoint`. Use `--srt-ui path/to/overlay.so` for a [custom overlay](docs/custom-overlay.md); it sees the whole canvas as viewport 0 at one pixel per point. The `srt` and native `egui` sinks both need the main thread and cannot run together.

Build on Linux with a C compiler, `pkg-config`, Vulkan headers and loader, libsrt 1.5 with encryption, and FFmpeg 9.1 development libraries (`libavutil`, `libavfilter`, `libavcodec`, `libavformat`). The default Docker image does not include this feature. Use a Vulkan 1.3 GPU and driver with at least one of these paths:

* **NVENC**: FFmpeg with Vulkan/CUDA interop, `scale_cuda` and `h264_nvenc` or `hevc_nvenc`. Install an NVIDIA driver compatible with your FFmpeg build. The composite transfers once per frame to CUDA on the same GPU. FFmpeg crops and converts it to NV12 for each encoder.
* **Vulkan Video**: FFmpeg with `scale_vulkan` and `h264_vulkan` or `hevc_vulkan`. Requires a video encode queue, video maintenance 1 and NV12 images usable for both shader writes and encoding. The conversion writes directly to the encoder surfaces.

`--srt-encoder auto` tries the whole group on NVENC, then Vulkan Video at startup. Force `nvenc` or `vulkan` to test one path. Neither path reads raw frames back to the CPU. Check that the selected GPU supports enough concurrent sessions for all outputs.

For six vertically stacked 1080p50 displays, set `PIXELSTREAM_PASSPHRASE` in the service environment (10–79 bytes, shared with the receivers) and run:

```bash
cargo run --release -p breakwater --no-default-features --features srt -- \
  --enable-sink srt --width 1920 --height 6480 --fps 50 \
  --srt-output node01=0x0,1920x1080 \
  --srt-output node02=0x1080,1920x1080 \
  --srt-output node03=0x2160,1920x1080 \
  --srt-output node04=0x3240,1920x1080 \
  --srt-output node05=0x4320,1920x1080 \
  --srt-output node06=0x5400,1920x1080
```

Each `NAME=XxY,WxH` uses a unique, case-sensitive SRT stream ID and top-left pixel coordinates. Rectangles can overlap. Width and height must be positive, even, and supported by the encoder. The largest canvas coordinate in this example is 6479.

Receivers connect in **caller** mode to the same UDP port (`--srt-listen-address [::]:5600` by default), with their `streamid`, the shared passphrase and `pbkeylen=16`. For example, configure the first receiver with `srt://server:5600?mode=caller&streamid=node01&pbkeylen=16` and supply the passphrase through its secret settings. `--srt-latency-ms` defaults to 50; the peer can negotiate a longer delay. Unknown or absent IDs are rejected. Anyone with the passphrase can request any configured ID; a new authenticated caller replaces the previous caller for that ID.

`--srt-codec h264` (default) or `h265` applies to every node. The streams use 8-bit 4:2:0, no B-frames and a keyframe every `--fps` encoded frames. `--srt-bitrate 30000` and `--srt-max-bitrate 60000` set the target and maximum in kbit/s **per stream**. Rate control depends on the encoder and driver. All encoders run even when disconnected. Callers join on a keyframe. The streams share sender-relative timestamps (1,800 ticks per frame at 50 fps); missed ticks leave identical gaps across the group. Receivers handle wall-clock synchronization. A slow or disconnected caller can reconnect independently. A fatal sink failure stops Breakwater.

On a host with a GPU capable of six 1080p50 encodes and `ffprobe` built with SRT, run `cargo test -p breakwater --features srt --test srt -- --ignored` to check frame cadence, matching timestamps on two encrypted streams and a reconnect.

## Custom overlay for the egui native display

See this [guide](docs/custom-overlay.md).

## Usage of SIMD

The SIMD code uses [fearless_simd](https://github.com/linebender/fearless_simd), which detects the best instruction set of the CPU (e.g. SSE4.2, AVX2 or AVX-512) at runtime.
So the release binaries and the Docker image, which are built for baseline x86-64, still make use of the CPU breakwater runs on.

### SIMD paper

[kleines Filmröllchen](https://github.com/kleinesfilmroellchen) wrote an awesome paper on [std::simd in Rust and C++ — A Practical Comparative Analysis](https://filmroellchen.eu/projects/academic/std%20simd%20paper%20kleines%20Filmr%C3%B6llchen.pdf).
It touches on SIMD usage for Pixelflut.

# Run in docker container
This command will start the Pixelflut server in a docker container

```bash
docker run --rm --init -t -p 1234:1234 -p 8080:8080 -p 9100:9100 sbernauer/breakwater --enable-sink web
```

You can then watch the canvas at http://localhost:8080.
The image also contains the VNC sink, use `-p 5900:5900 ... --enable-sink vnc` if you prefer a VNC client (both sinks can be enabled at the same time).

If you want to permanently save statistics (to keep them between restarts) you can use the following command:

```bash
mkdir -p pixelflut && docker run --rm -u 1000:1000 --init -t -p 1234:1234 -p 8080:8080 -p 9100:9100 -v "$(pwd)/pixelflut:/pixelflut" sbernauer/breakwater --enable-sink web --statistics-save-file /pixelflut/statistics.json
```

# Ready to use Docker compose setup
The ready to use Docker compose setup contains the Pixelflut server, a Prometheus server and a Grafana for monitoring.
Use the following command to start the whole setup

```bash
cd docker && docker-compose up
```

You should now have access to the following services

| Port | Description                 |
|------|-----------------------------|
| 1234 | Pixelflut server            |
| 5900 | VNC server                  |
| 8080 | Web UI                      |
| 9100 | Prometheus metrics exporter |
| 9090 | Prometheus server           |
| 3000 | Grafana                     |

If you visit the Grafana server (user=admin, password=admin) you will have access to dashboards like the dashboard below.

![Grafana screenshot](docs/images/Screenshot_20220210_215752.png)

## Live streaming via Webinterface (owncast)

The docker-compose setup also contains an owncast server, which breakwater pushes an RTMP stream into.
owncast than exposes a Web UI where people can watch the game in a web-browser.
Please note that the stream has a much higer delay compared to VNC and the fmmpeg command used internally consumes much CPU.
Because of this the components are commented out by default, you need to comment them in!

If you only want people to watch in their browser, use the web sink instead - it has a lower delay and doesn't need ffmpeg.
owncast is still useful if you want an actual video stream, e.g. to embed it somewhere else or to archive it.

## Live streaming to internet services (e.g. Youtube, Twich)

This should work the same way as streaming to owncast.
Simply uncomment the `breakwater` command and adopt `--ffmpeg-rtmp-address` accordingly.
I never used this for a longer time period, so happy about feedback!

# Known issues

# Performance

## Laptop

:warning: The figures for breakwater below are outdated. The performance of breakwater has increased significant in the meantime, but I don't have access to the Laptop any more.
See the [Server section](#server) below for up-to-date performance numbers.

My Laptop has a `Intel(R) Core(TM) i7-8850H CPU @ 2.60GHz` (6 Cores/12 Threads) and 2 DDR4 RAM modules with 16 GB each and 2667 MT/s.
The Pixelflut-server and Pixelflut-client [Sturmflut](https://github.com/TobleMiner/sturmflut) both run on my Laptop using 24 connections.
These are the results of different Pixelflut servers:

| Server                                                                  | Language | Traffic during first 30s | When thermal throttling |
|-------------------------------------------------------------------------|----------|--------------------------|-------------------------|
| [Pixelnuke](https://github.com/defnull/pixelflut/tree/master/pixelnuke) | C        | 1.1 Gbit/s               | 1 Gbit/s                |
| [Pixelwar](https://github.com/defnull/pixelflut/tree/master/pixelwar)   | Java     | 2.1 Gbit/s               | 1.6 Gbit/s              |
| [pixelpwnr-server](https://github.com/timvisee/pixelpwnr-server)        | Rust     | 6.3 Gbit/s               | 4.6 Gbit/s             |
| [Shoreline](https://github.com/TobleMiner/shoreline)                    | C        | 15 Gbit/s                | 12 Gbit/s               |
| [Breakwater](https://github.com/sbernauer/breakwater)                   | Rust     | 30 Gbit/s                | 22 Gbit/s               |

## Server

As I don't have access to a dedicated server any more I did run the following benchmark on a Hetzner sever.

Server type: [`CCX62`](https://www.hetzner.com/cloud) with `48` dedicated AMD EPYC cores and `192` GB RAM.
[Sturmflut](https://github.com/TobleMiner/sturmflut) was used as a client using the loopback interface.
The whole test setup did cost less than 1€ for one hour, so please feel free to submit performance numbers for other pixelflut servers or validate the results!

| Server                                                                                         | Language | Sustainable traffic |
|------------------------------------------------------------------------------------------------|----------|---------------------|
| [Shoreline](https://github.com/TobleMiner/shoreline)@05a2bbfb4559090727c51673e1fb47d20eac5672  | C        | 55 Gbit/s           |
| [Breakwater](https://github.com/sbernauer/breakwater)@4cc8e2a4c7fd03886ede3061d6359c8063665755 | Rust     | 110 Gbit/s          |

<details>
  <summary>lscpu command output</summary>

```
Architecture:            x86_64
  CPU op-mode(s):        32-bit, 64-bit
  Address sizes:         40 bits physical, 48 bits virtual
  Byte Order:            Little Endian
CPU(s):                  48
  On-line CPU(s) list:   0-47
Vendor ID:               AuthenticAMD
  Model name:            AMD EPYC Processor
    CPU family:          25
    Model:               1
    Thread(s) per core:  2
    Core(s) per socket:  24
    Socket(s):           1
    Stepping:            1
    BogoMIPS:            4792.80
    Flags:               fpu vme de pse tsc msr pae mce cx8 apic sep mtrr pge mca cmov pat pse36 clflush mmx fxsr sse sse2 ht syscall nx mmxext fxsr_opt pdpe1gb rdts
                         cp lm rep_good nopl cpuid extd_apicid tsc_known_freq pni pclmulqdq ssse3 fma cx16 pcid sse4_1 sse4_2 x2apic movbe popcnt aes xsave avx f16c
                         rdrand hypervisor lahf_lm cmp_legacy cr8_legacy abm sse4a misalignsse 3dnowprefetch osvw topoext perfctr_core invpcid_single ssbd ibrs ibpb
                         stibp vmmcall fsgsbase bmi1 avx2 smep bmi2 erms invpcid rdseed adx smap clflushopt clwb sha_ni xsaveopt xsavec xgetbv1 xsaves clzero xsaveer
                         ptr wbnoinvd arat umip pku ospke rdpid fsrm
Virtualization features:
  Hypervisor vendor:     KVM
  Virtualization type:   full
Caches (sum of all):
  L1d:                   768 KiB (24 instances)
  L1i:                   768 KiB (24 instances)
  L2:                    12 MiB (24 instances)
  L3:                    32 MiB (1 instance)
NUMA:
  NUMA node(s):          1
  NUMA node0 CPU(s):     0-47
Vulnerabilities:
  Itlb multihit:         Not affected
  L1tf:                  Not affected
  Mds:                   Not affected
  Meltdown:              Not affected
  Mmio stale data:       Not affected
  Retbleed:              Not affected
  Spec store bypass:     Mitigation; Speculative Store Bypass disabled via prctl and seccomp
  Spectre v1:            Mitigation; usercopy/swapgs barriers and __user pointer sanitization
  Spectre v2:            Mitigation; Retpolines, IBPB conditional, IBRS_FW, STIBP conditional, RSB filling, PBRSB-eIBRS Not affected
  Srbds:                 Not affected
  Tsx async abort:       Not affected
```

</details>

## 80 core ARM server

As I got access to an server with a single Ampere(R) Altra(R) Processor with 80 cores, here are the results:

[Sturmflut](https://github.com/TobleMiner/sturmflut) was used as a client using the loopback interface.

| Server                                                                                         | Language | Sustainable traffic |
|------------------------------------------------------------------------------------------------|----------|---------------------|
| [Shoreline](https://github.com/TobleMiner/shoreline)@05a2bbfb4559090727c51673e1fb47d20eac5672  | C        | 185 Gbit/s          |
| [Breakwater](https://github.com/sbernauer/breakwater)@135d2b795858a896a73470fd152407c22b0a0d26 | Rust     | 420 Gbit/s          |

<details>
  <summary>lscpu command output</summary>

```
Architecture:           aarch64
  CPU op-mode(s):       32-bit, 64-bit
  Byte Order:           Little Endian
CPU(s):                 80
  On-line CPU(s) list:  0-79
Vendor ID:              ARM
  Model name:           Neoverse-N1
    Model:              1
    Thread(s) per core: 1
    Core(s) per socket: 80
    Socket(s):          1
    Stepping:           r3p1
    Frequency boost:    disabled
    CPU max MHz:        3000.0000
    CPU min MHz:        1000.0000
    BogoMIPS:           50.00
    Flags:              fp asimd evtstrm aes pmull sha1 sha2 crc32 atomics fphp asimdhp cpuid asimdrdm lrcpc dcpop asimddp ssbs
Caches (sum of all):
  L1d:                  5 MiB (80 instances)
  L1i:                  5 MiB (80 instances)
  L2:                   80 MiB (80 instances)
NUMA:
  NUMA node(s):         1
  NUMA node0 CPU(s):    0-79
Vulnerabilities:
  Gather data sampling: Not affected
  Itlb multihit:        Not affected
  L1tf:                 Not affected
  Mds:                  Not affected
  Meltdown:             Not affected
  Mmio stale data:      Not affected
  Retbleed:             Not affected
  Spec rstack overflow: Not affected
  Spec store bypass:    Mitigation; Speculative Store Bypass disabled via prctl
  Spectre v1:           Mitigation; __user pointer sanitization
  Spectre v2:           Mitigation; CSV2, BHB
  Srbds:                Not affected
  Tsx async abort:      Not affected
```

</details>
