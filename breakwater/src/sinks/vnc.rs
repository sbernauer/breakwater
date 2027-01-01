use core::slice;
use std::{
    ffi::{CString, c_int},
    fmt::Display,
    net::{SocketAddr, SocketAddrV4, SocketAddrV6},
    str::FromStr,
    sync::Arc,
    time::Duration,
};

use async_trait::async_trait;
use breakwater_parser::{FB_BYTES_PER_PIXEL, FrameBuffer, PixelColorBytes};
use color_eyre::eyre::{self, Context, ContextCompat, ensure};
use number_prefix::NumberPrefix;
use rusttype::{Font, Scale, point};
use tokio::{
    sync::{broadcast, mpsc},
    time,
};
use tracing::instrument;
use vncserver::{
    RfbScreenInfoPtr, rfb_framebuffer_malloc, rfb_get_screen, rfb_init_server,
    rfb_mark_rect_as_modified, rfb_run_event_loop,
};

use crate::{
    sinks::{DisplaySink, DisplaySinkType, Sink},
    statistics::{STATISTICS_SEND_ERR, StatisticsEvent, StatisticsInformationEvent},
};

const STATS_HEIGHT: usize = 35;

/// What libvncserver uses for sockets that aren't open
const INVALID_SOCKET: c_int = -1;

#[derive(Clone, Debug, clap::Args)]
#[command(next_help_heading = "VNC sink options")]
pub struct VncSinkCliArgs {
    /// VNC server listen address to bind to (multiple can be specified).
    /// Only one address of each IP version can be specified.
    /// The default values listen on all interfaces for IPv4 and IPv6 packets.
    //
    // Unlike e.g. the web sink we need both defaults: libvncserver binds a dedicated socket per IP
    // version, so an IPv6 address alone would not serve legacy IP clients.
    //
    // We can't call it listen_addresses because of
    // Command breakwater: Argument names must be unique, but 'listen_addresses' is in use by more than one argument or group
    #[clap(
        long = "vnc-listen-address",
        default_values = ["0.0.0.0:5900", "[::]:5900"],
    )]
    pub vnc_listen_addresses: Vec<SocketAddr>,

    /// Text to display on the screen.
    #[clap(long = "vnc-text", default_value = "Pixelflut server (breakwater)")]
    pub text: String,

    /// The font used to render the text on the screen.
    /// Should be a ttf file.
    /// If you use the default value a copy that ships with breakwater will be used - no need to download and provide the font.
    #[clap(long = "vnc-font", default_value = "Arial.ttf")]
    pub font: String,
}

// Sorry! Help needed :)
unsafe impl<FB: FrameBuffer + PixelColorBytes> Send for VncSink<'_, FB> {}

pub struct VncSink<'a, FB: FrameBuffer + PixelColorBytes> {
    fb: Arc<FB>,
    statistics_tx: mpsc::Sender<StatisticsEvent>,
    statistics_information_rx: broadcast::Receiver<StatisticsInformationEvent>,
    terminate_signal_rx: broadcast::Receiver<()>,

    screen: RfbScreenInfoPtr,
    fps: u32,
    text: String,
    font: Font<'a>,
}

impl<FB: FrameBuffer + PixelColorBytes + Sync + Send> VncSink<'_, FB> {
    pub fn new(
        fb: Arc<FB>,
        VncSinkCliArgs {
            vnc_listen_addresses: listen_addresses,
            text,
            font,
        }: &VncSinkCliArgs,
        fps: u32,
        statistics_tx: mpsc::Sender<StatisticsEvent>,
        statistics_information_rx: broadcast::Receiver<StatisticsInformationEvent>,
        terminate_signal_rx: broadcast::Receiver<()>,
    ) -> eyre::Result<Self> {
        ensure!(
            fb.get_height() > STATS_HEIGHT,
            "the VNC sink needs a canvas height of at least {} pixels, \
            as the statistics cover the lowest {STATS_HEIGHT}",
            STATS_HEIGHT + 1
        );

        // We ship our own copy of Arial.ttf, so that users don't need to download and provide it
        let font = if font.as_str() == "Arial.ttf" {
            let font_bytes = include_bytes!("../../../Arial.ttf");
            Font::try_from_bytes(font_bytes).context("failed to load default font")?
        } else {
            let font_bytes = std::fs::read(font)
                .with_context(|| format!("failed to read font from file {font}"))?;
            Font::try_from_vec(font_bytes)
                .with_context(|| format!("failed to construct font from file {font}"))?
        };

        let screen = rfb_get_screen(fb.get_width() as i32, fb.get_height() as i32, 8, 3, 4);
        unsafe {
            // We need to set bitsPerPixel and depth to the correct values,
            // otherwise some VNC clients (like gstreamer) won't work
            (*screen).bitsPerPixel = 32;
            (*screen).depth = 24;
            (*screen).serverFormat.depth = 24;
            (*screen).autoPort = 0;
            (*screen).port = -1;
            (*screen).ipv6port = -1;
        }

        let (v4, v6) = vnc_listen_addresses_v4_v6(listen_addresses)?;

        if let Some(v4) = v4 {
            unsafe {
                (*screen).listenInterface = v4.ip().to_bits().to_be();
                (*screen).port = i32::from(v4.port());
            }
        }

        if let Some(v6) = v6 {
            let c_ipv6_str = CString::from_str(v6.ip().to_string().as_str())?;
            unsafe {
                (*screen).listen6Interface = c_ipv6_str.into_raw();
                (*screen).ipv6port = i32::from(v6.port());
            }
        }

        let fb_bytes = fb.get_size() * FB_BYTES_PER_PIXEL;
        rfb_framebuffer_malloc(screen, fb_bytes as u64);
        // The memory is uninitialized, and clients can connect before we draw the first frame
        unsafe { (*screen).frameBuffer.write_bytes(0, fb_bytes) };
        rfb_init_server(screen);
        // libvncserver only logs if it can't listen on an address. It tries IPv4 first and stops at the
        // first error.
        if let Some(v4) = v4 {
            ensure_listening(unsafe { (*screen).listenSock }, v4)?;
        }
        if let Some(v6) = v6 {
            ensure_listening(unsafe { (*screen).listen6Sock }, v6)?;
        }
        rfb_run_event_loop(screen, 1, 1);

        unsafe {
            // Drop out allocated string
            if !(*screen).listen6Interface.is_null() {
                let _ = CString::from_raw((*screen).listen6Interface);
            }
        }

        Ok(Self {
            fb,
            statistics_tx,
            statistics_information_rx,
            terminate_signal_rx,
            screen,
            fps,
            text: text.to_owned(),
            font,
        })
    }
}

impl<FB: FrameBuffer + PixelColorBytes + Sync + Send> DisplaySinkType<FB> for VncSink<'_, FB> {
    fn sink_type() -> Sink {
        Sink::Vnc
    }
}

#[async_trait]
impl<FB: FrameBuffer + PixelColorBytes + Sync + Send> DisplaySink<FB> for VncSink<'_, FB> {
    #[instrument(skip(self), err)]
    async fn run(&mut self) -> eyre::Result<()> {
        let vnc_fb_slice: &mut [u8] = unsafe {
            slice::from_raw_parts_mut(
                (*self.screen).frameBuffer as *mut u8,
                self.fb.get_size() * FB_BYTES_PER_PIXEL,
            )
        };

        // The rows below belong to the stats and get refreshed by them
        let height_up_to_stats_text = self.fb.get_height() - STATS_HEIGHT;
        let fb_size_up_to_stats_text = self.fb.get_width() * height_up_to_stats_text;

        let mut interval = time::interval(Duration::from_micros(1_000_000 / u64::from(self.fps)));
        loop {
            if self.terminate_signal_rx.try_recv().is_ok() {
                return Ok(());
            }

            // I don't think we need to use spawn_blocking or something like that, as this operation should hopefully be
            // a quick memcpy. But I'm no expert on this.
            vnc_fb_slice[0..fb_size_up_to_stats_text * FB_BYTES_PER_PIXEL].copy_from_slice(
                &self.fb.pixel_color_bytes()[0..fb_size_up_to_stats_text * FB_BYTES_PER_PIXEL],
            );

            // Only refresh the drawing surface, not the stats surface
            rfb_mark_rect_as_modified(
                self.screen,
                0,
                0,
                self.fb.get_width() as i32,
                height_up_to_stats_text as i32,
            );
            self.statistics_tx
                .send(StatisticsEvent::VncFrameRendered)
                .await
                .context(STATISTICS_SEND_ERR)?;

            // This also ignores the error if we fell behind on statistics events, as we continue with the
            // next one in the next frame.
            if let Ok(statistics_information_event) = self.statistics_information_rx.try_recv() {
                self.display_stats(&statistics_information_event);
            }

            interval.tick().await;
        }
    }
}

impl<FB: FrameBuffer + PixelColorBytes> VncSink<'_, FB> {
    fn display_stats(&mut self, stats: &StatisticsInformationEvent) {
        self.draw_rect(
            0,
            self.fb.get_height() - STATS_HEIGHT,
            self.fb.get_width(),
            self.fb.get_height(),
            0,
        );
        self.draw_text(
            20,
            self.fb.get_height() - STATS_HEIGHT + 2,
            27_f32,
            0x00ff_ffff,
            format!(
                "{}. {} Bit/s ({}B total) by {} connections from {} IPv6 and {} IPv4.",
                self.text,
                format_per_s(stats.bytes_per_s as f64 * 8.0),
                format(stats.bytes as f64),
                stats.connections,
                stats.ips_v6,
                stats.ips_v4,
            )
            .as_str(),
        );

        // Only refresh the stats surface, not the drawing surface
        rfb_mark_rect_as_modified(
            self.screen,
            0,
            (self.fb.get_height() - STATS_HEIGHT) as i32,
            self.fb.get_width() as i32,
            self.fb.get_height() as i32,
        );
    }

    fn draw_text(&mut self, x: usize, y: usize, scale: f32, text_rgba: u32, text: &str) {
        let scale = Scale::uniform(scale);

        let v_metrics = self.font.v_metrics(scale);

        let glyphs: Vec<_> = self
            .font
            .layout(text, scale, point(x as f32, y as f32 + v_metrics.ascent))
            .collect();

        for glyph in glyphs {
            if let Some(bounding_box) = glyph.pixel_bounding_box() {
                glyph.draw(|x, y, v| {
                    if v > 0.5 {
                        self.set_pixel_checked(
                            x as usize + bounding_box.min.x as usize,
                            y as usize + bounding_box.min.y as usize,
                            text_rgba,
                        );
                    }
                });
            }
        }
    }

    fn draw_rect(&mut self, start_x: usize, start_y: usize, end_x: usize, end_y: usize, rgba: u32) {
        for x in start_x..end_x {
            for y in start_y..end_y {
                self.set_pixel_checked(x, y, rgba);
            }
        }
    }

    /// Check for bounds. If out of bound do nothing.
    fn set_pixel_checked(&mut self, x: usize, y: usize, rgba: u32) {
        if x < self.fb.get_width() && y < self.fb.get_height() {
            unsafe {
                let addr = (*self.screen).frameBuffer as *mut u32;
                let slice: &mut [u32] = slice::from_raw_parts_mut(addr, self.fb.get_size());
                slice[x + self.fb.get_width() * y] = rgba;
            }
        }
    }
}

fn ensure_listening(socket: c_int, address: impl Display) -> eyre::Result<()> {
    ensure!(
        socket != INVALID_SOCKET,
        "failed to listen on {address}, please see the logs of libvncserver for the reason. \
        You can change the addresses using --vnc-listen-address, e.g. if you don't have IPv6"
    );
    Ok(())
}

fn format_per_s(value: f64) -> String {
    match NumberPrefix::decimal(value) {
        NumberPrefix::Prefixed(prefix, n) => format!("{n:.1}{prefix}"),
        NumberPrefix::Standalone(n) => format!("{n}"),
    }
}

fn format(value: f64) -> String {
    match NumberPrefix::decimal(value) {
        NumberPrefix::Prefixed(prefix, n) => format!("{n:.1}{prefix}"),
        NumberPrefix::Standalone(n) => format!("{n}"),
    }
}

/// Splits VNC listen addresses into at most one IPv4 and one IPv6 address (libvncserver listens on
/// one of each). Errors if more than one of either version is given.
pub fn vnc_listen_addresses_v4_v6(
    addresses: &[SocketAddr],
) -> eyre::Result<(Option<&SocketAddrV4>, Option<&SocketAddrV6>)> {
    addresses
        .iter()
        .try_fold((None, None), |(v4, v6), addr| match addr {
            SocketAddr::V4(addr) => {
                ensure!(
                    v4.is_none(),
                    "You can only specify one IPv4 VNC listen address"
                );
                Ok((Some(addr), v6))
            }
            SocketAddr::V6(addr) => {
                ensure!(
                    v6.is_none(),
                    "You can only specify one IPv6 VNC listen address"
                );
                Ok((v4, Some(addr)))
            }
        })
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;

    use breakwater_parser::SimpleFrameBuffer;
    use rstest::rstest;

    use super::*;

    fn cli_args() -> VncSinkCliArgs {
        VncSinkCliArgs {
            // The tests don't need a client, so don't listen on any port
            vnc_listen_addresses: vec![],
            text: String::new(),
            font: "Arial.ttf".to_owned(),
        }
    }

    #[rstest]
    #[case(STATS_HEIGHT, false)]
    #[case(STATS_HEIGHT + 1, true)]
    fn needs_space_for_the_canvas(#[case] height: usize, #[case] valid: bool) {
        let (statistics_tx, _statistics_rx) = mpsc::channel(1);
        let (_statistics_information_tx, statistics_information_rx) = broadcast::channel(1);
        let (_terminate_signal_tx, terminate_signal_rx) = broadcast::channel(1);

        let result = VncSink::new(
            Arc::new(SimpleFrameBuffer::new(64, height)),
            &cli_args(),
            30,
            statistics_tx,
            statistics_information_rx,
            terminate_signal_rx,
        );

        assert_eq!(result.is_ok(), valid);
    }

    #[rstest]
    #[case::ipv4("127.0.0.1:0")]
    #[case::ipv6("[::1]:0")]
    fn fails_if_address_is_in_use(#[case] address: &str) {
        let (statistics_tx, _statistics_rx) = mpsc::channel(1);
        let (_statistics_information_tx, statistics_information_rx) = broadcast::channel(1);
        let (_terminate_signal_tx, terminate_signal_rx) = broadcast::channel(1);
        let listener = TcpListener::bind(address).expect("a free port should be available");
        let address = listener.local_addr().expect("the listener is bound");

        let result = VncSink::new(
            Arc::new(SimpleFrameBuffer::new(64, 64)),
            &VncSinkCliArgs {
                vnc_listen_addresses: vec![address],
                ..cli_args()
            },
            30,
            statistics_tx,
            statistics_information_rx,
            terminate_signal_rx,
        );

        let err = result.err().expect("the address is already in use");
        assert!(err.to_string().contains(&address.to_string()), "{err}");
    }

    #[test]
    fn framebuffer_starts_black() {
        let (statistics_tx, _statistics_rx) = mpsc::channel(1);
        let (_statistics_information_tx, statistics_information_rx) = broadcast::channel(1);
        let (_terminate_signal_tx, terminate_signal_rx) = broadcast::channel(1);
        let fb = Arc::new(SimpleFrameBuffer::new(64, 64));

        let sink = VncSink::new(
            fb.clone(),
            &cli_args(),
            30,
            statistics_tx,
            statistics_information_rx,
            terminate_signal_rx,
        )
        .expect("the VNC sink should start");

        let vnc_fb = unsafe {
            slice::from_raw_parts(
                (*sink.screen).frameBuffer as *const u8,
                fb.get_size() * FB_BYTES_PER_PIXEL,
            )
        };
        assert!(vnc_fb.iter().all(|byte| *byte == 0));
    }

    #[tokio::test]
    async fn draws_all_rows_above_stats() {
        let (statistics_tx, mut statistics_rx) = mpsc::channel(1);
        let (_statistics_information_tx, statistics_information_rx) = broadcast::channel(1);
        let (terminate_signal_tx, terminate_signal_rx) = broadcast::channel(1);
        let (width, height) = (64, 64);
        let fb = Arc::new(SimpleFrameBuffer::new(width, height));
        for y in 0..height {
            for x in 0..width {
                fb.set(x, y, 0xffff_ffff, ());
            }
        }
        let mut sink = VncSink::new(
            fb,
            &cli_args(),
            30,
            statistics_tx,
            statistics_information_rx,
            terminate_signal_rx,
        )
        .expect("the VNC sink should start");

        // The sink reports every rendered frame, stop it after the first one
        let (result, ()) = tokio::join!(sink.run(), async {
            statistics_rx.recv().await;
            // Fails if the sink already stopped, `result` contains the reason
            let _ = terminate_signal_tx.send(());
        });
        result.expect("the sink should run until it is terminated");

        let vnc_fb = unsafe {
            slice::from_raw_parts((*sink.screen).frameBuffer as *const u32, width * height)
        };
        let drawn_rows = vnc_fb
            .chunks(width)
            .take_while(|row| row.iter().all(|pixel| *pixel == 0xffff_ffff))
            .count();
        assert_eq!(drawn_rows, height - STATS_HEIGHT);
    }

    #[tokio::test]
    async fn keeps_running_if_lagged() {
        let (statistics_tx, mut statistics_rx) = mpsc::channel(1);
        let (statistics_information_tx, statistics_information_rx) = broadcast::channel(1);
        let (terminate_signal_tx, terminate_signal_rx) = broadcast::channel(1);
        let mut sink = VncSink::new(
            Arc::new(SimpleFrameBuffer::new(64, 64)),
            &cli_args(),
            30,
            statistics_tx,
            statistics_information_rx,
            terminate_signal_rx,
        )
        .expect("the VNC sink should start");

        // The channel only has space for a single event, so the sink misses the first one
        for _ in 0..2 {
            statistics_information_tx
                .send(StatisticsInformationEvent::default())
                .expect("the sink still has the receiver");
        }

        // The sink reports every rendered frame. Stop it after the second one, so that it had the
        // chance to read the statistics twice.
        let (result, ()) = tokio::join!(async move { sink.run().await }, async {
            for _ in 0..2 {
                statistics_rx.recv().await;
            }
            // Fails if the sink already stopped, `result` contains the reason
            let _ = terminate_signal_tx.send(());
        });

        result.expect("the sink should run until it is terminated");
    }
}
