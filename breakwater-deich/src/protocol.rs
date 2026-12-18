//! Worker ↔ collector sync protocol.
//!
//! A worker connects to the collector and announces itself with a handshake (magic) plus a
//! [`WorkerMessage::Hello`] carrying its persistent UUID. The collector replies with a
//! [`CollectorMessage::Config`] — it owns canvas geometry, frame rate and the timestamp epoch — and
//! the worker then streams bands of its framebuffer (and periodic statistics) until the connection
//! drops.
//!
//! Control messages are serialized with [`postcard`] and length-delimited (a little-endian `u32`
//! length prefix), so the message set can grow into richer enums over time. A band's pixels (8
//! bytes per pixel, so 16.6 MB for a whole 1920×1080 canvas) are deliberately *not* serialized: a
//! [`WorkerMessage::Band`] marker is immediately followed on the wire by the band's raw pixels.
//! [`Connection`] owns that "marker then raw pixels" contract, so no caller has to remember it.

use std::{
    io,
    net::SocketAddr,
    ops::Range,
    time::{Duration, Instant},
};

use breakwater::statistics::StatisticsInformationEvent;
use breakwater_parser::{TimeTrackingPixel, get_current_ns_since_unix_epoch, pixels_as_bytes_mut};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
    time::timeout,
};
use uuid::Uuid;

/// Identifies the deich sync protocol on the wire ("deic" in ASCII). The collector and workers are
/// always deployed together, so a single magic to reject obviously-wrong connections is enough; we
/// don't bother with version negotiation.
const MAGIC: u32 = 0x6465_6963;

/// Upper bound on a (length-delimited) control message, to reject garbage before allocating.
/// Most control messages are tiny; the big framebuffer blob is sent raw, outside this path.
///
/// The largest control message is a worker's statistics snapshot, sent every second. Its per-IP
/// maps `bytes_for_ip` and `denied_connections_for_ip` are never pruned, so they grow with every
/// client IP the worker sees until its session restarts. `connections_for_ip` only holds IPs with
/// open connections, and `bytes_per_s_for_ip` only IPs with traffic in the last few seconds.
///
/// In postcard, a map entry is the IP (5 bytes for IPv4, 17 for IPv6) plus its value as a varint
/// (3 bytes below 2 MiB, 4 below 256 MiB, 5 below 32 GiB, 6 below 4 TiB). So 1 MiB holds:
/// - in `bytes_for_ip` alone: about 45,000-52,000 IPv6 or 95,000-130,000 IPv4 clients (20-23 or
///   8-11 bytes each),
/// - in all four maps: about 13,000 IPv6 or 34,000 IPv4 clients (79 or 31 bytes each).
///
/// Workers don't check this cap. A bigger snapshot fails the collector's read, which drops the
/// connection: the worker restarts its session, so its clients are disconnected and its statistics
/// start over.
const MAX_MESSAGE_SIZE: usize = 1024 * 1024;

/// The longest the collector waits for a worker message to arrive in full. Workers send a frame at
/// least once a second and statistics about once a second, so a longer silence means the connection
/// is dead (e.g. the worker's host lost power, so no FIN or RST ever arrives). It also bounds the
/// handshake, so a connection that never says hello is closed instead of holding a socket forever.
pub const WORKER_TIMEOUT: Duration = Duration::from_secs(10);

/// The longest a worker waits for the collector's [`CollectorMessage::Config`]. The collector
/// replies to the hello at once, so a longer wait means the collector or the path to it is dead
/// (e.g. its host lost power after accepting the connection, so no FIN or RST ever arrives). The
/// worker then reconnects instead of waiting forever.
pub const CONFIG_TIMEOUT: Duration = Duration::from_secs(10);

/// Messages the collector sends to a worker.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum CollectorMessage {
    /// Reply to the worker's [`WorkerMessage::Hello`]; tells the worker how to configure itself.
    Config(WorkerConfig),
}

/// Messages a worker sends to the collector.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum WorkerMessage {
    /// First message after the handshake: identifies which worker this connection belongs to.
    Hello { worker_id: Uuid },

    /// Marker that the pixels of `rows` follow on the wire, 8 raw bytes each (not part of this
    /// serialized message). The per-pixel write timestamps live in the pixels themselves (absolute,
    /// relative to the shared epoch), so nothing else needs to travel with them.
    ///
    /// `sent_at_ns` is the worker's wall-clock send-start time (ns since the UNIX epoch), used by the
    /// collector to measure end-to-end latency. It relies on the same worker/collector clock sync the
    /// per-pixel timestamps already assume.
    Band { sent_at_ns: u64, rows: Rows },

    /// A periodic statistics snapshot, already aggregated per IP by the worker (~once per second)
    /// and cumulative within this connection's session. Self-contained — no raw bytes follow.
    Statistics(Box<StatisticsInformationEvent>),
}

/// Configuration the collector hands to each worker. The collector is the single source of truth for
/// canvas geometry, frame rate and the timestamp epoch; workers configure themselves from it. Extend
/// this when workers need more, e.g. their offset within a larger canvas.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct WorkerConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,

    /// The collector's startup time (ns since the UNIX epoch). Workers use it as the zero point for
    /// their per-pixel timestamps, so every worker's timestamps are mutually comparable at the
    /// collector. A 40-bit µs offset from here lasts ~12.7 days of collector uptime.
    pub epoch_ns_since_unix_epoch: u64,
}

impl WorkerConfig {
    /// Number of pixels in one framebuffer.
    pub fn pixel_count(&self) -> usize {
        self.width as usize * self.height as usize
    }

    /// Number of bytes in one framebuffer blob.
    pub fn frame_size_bytes(&self) -> usize {
        self.pixel_count() * size_of::<TimeTrackingPixel>()
    }

    /// Every row of the canvas, as one band.
    pub fn all_rows(&self) -> Rows {
        Rows {
            first: 0,
            count: self.height,
        }
    }

    /// The pixel indices of `rows` in the canvas, or `None` if they reach past its last row.
    pub fn band_pixels(&self, rows: Rows) -> Option<Range<usize>> {
        let end = rows.first.checked_add(rows.count)?;
        (end <= self.height).then(|| rows.pixels(self.width))
    }
}

/// A band of whole canvas rows: `count` rows starting at row `first`. The framebuffer is row-major,
/// so a band is one contiguous run of pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rows {
    pub first: u32,
    pub count: u32,
}

impl Rows {
    /// The band's pixel indices in a canvas `width` pixels wide.
    pub fn pixels(self, width: u32) -> Range<usize> {
        let width = width as usize;
        let start = self.first as usize * width;
        start..start + self.count as usize * width
    }
}

/// The interval between framebuffer pushes (worker side) and renders (collector side) for a given
/// frame rate. Each node just runs a local timer at this cadence — there is no shared wall-clock
/// schedule and no cross-node clock coupling; ordering is resolved entirely by the per-pixel
/// timestamps in the framebuffer.
pub fn frame_period(fps: u32) -> Duration {
    Duration::from_nanos(1_000_000_000 / u64::from(fps.max(1)))
}

/// What a worker sent us: either a band (already read off the wire into the caller's buffer) or a
/// statistics snapshot. The one-shot [`WorkerMessage::Hello`] is consumed at [`accept`] time.
pub enum WorkerData {
    Band {
        /// Where the band's pixels go in the canvas. They were read into the start of the caller's
        /// buffer, so they are `buffer[..pixels.len()]`.
        pixels: Range<usize>,
        /// Time spent reading the pixels off the wire — the transfer itself, not the idle wait for
        /// the next band that precedes it.
        recv_duration: Duration,
        /// Worker send-start to collector recv-done latency. Saturates to zero under clock skew (a
        /// worker clock ahead of the collector's).
        latency: Duration,
    },
    Statistics(Box<StatisticsInformationEvent>),
}

/// A length-delimited, postcard-framed connection over some byte stream. It owns the deich wire
/// format — the magic handshake, control-message framing, and the raw framebuffer-blob contract — so
/// the worker and collector only ever deal in typed messages.
pub struct Connection<S> {
    stream: S,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Connection<S> {
    pub fn new(stream: S) -> Self {
        Self { stream }
    }

    /// Collector side: send the worker its config in reply to the hello.
    pub async fn send_config(&mut self, config: WorkerConfig) -> io::Result<()> {
        self.send_message(&CollectorMessage::Config(config)).await
    }

    /// Worker side: push a band — the marker (stamped with `sent_at_ns`) immediately followed by the
    /// band's raw pixels, flushed together so a statistics message can never slip between the two.
    ///
    /// `bytes` must be exactly the pixels of `rows` in a canvas `width` pixels wide. Otherwise this
    /// fails with [`io::ErrorKind::InvalidInput`] before sending anything, as the receiver would
    /// read past or short of the band and lose its place in the stream.
    pub async fn send_band(
        &mut self,
        sent_at_ns: u64,
        rows: Rows,
        width: u32,
        bytes: &[u8],
    ) -> io::Result<()> {
        let expected = rows.pixels(width).len() * size_of::<TimeTrackingPixel>();
        if bytes.len() != expected {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "band {rows:?} is {expected} bytes wide in a {width} pixel wide canvas, but got {} bytes",
                    bytes.len()
                ),
            ));
        }

        self.write_message(&WorkerMessage::Band { sent_at_ns, rows })
            .await?;
        self.stream.write_all(bytes).await?;
        self.stream.flush().await
    }

    /// Worker side: send a statistics snapshot.
    pub async fn send_statistics(&mut self, event: StatisticsInformationEvent) -> io::Result<()> {
        self.send_message(&WorkerMessage::Statistics(Box::new(event)))
            .await
    }

    /// Collector side: read the next band or statistics message. A band's pixels are read here
    /// straight into the start of `buffer`, so callers never touch the "raw pixels follow the
    /// marker" contract. `buffer` only grows when a band doesn't fit, so it can be a reused buffer;
    /// past the band its contents are left as they were. A band outside the canvas of `config`, or a
    /// second [`WorkerMessage::Hello`] mid-stream, is a protocol error.
    ///
    /// Fails with [`io::ErrorKind::TimedOut`] if the message doesn't arrive in full within
    /// [`WORKER_TIMEOUT`]. The connection is unusable after that, as a message may be half read.
    pub async fn recv_worker_data(
        &mut self,
        config: WorkerConfig,
        buffer: &mut Vec<TimeTrackingPixel>,
    ) -> io::Result<WorkerData> {
        with_worker_timeout(self.recv_worker_data_untimed(config, buffer)).await
    }

    async fn recv_worker_data_untimed(
        &mut self,
        config: WorkerConfig,
        buffer: &mut Vec<TimeTrackingPixel>,
    ) -> io::Result<WorkerData> {
        match self.recv_message::<WorkerMessage>().await? {
            WorkerMessage::Band { sent_at_ns, rows } => {
                let pixels = config.band_pixels(rows).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "band {rows:?} reaches past the {} rows of the canvas",
                            config.height
                        ),
                    )
                })?;
                if buffer.len() < pixels.len() {
                    buffer.resize(pixels.len(), TimeTrackingPixel::default());
                }

                // Time only the pixel read (the transfer), not the idle wait that `recv_message`
                // above spent blocking for the next band.
                let started = Instant::now();
                self.stream
                    .read_exact(pixels_as_bytes_mut(&mut buffer[..pixels.len()]))
                    .await?;
                let recv_duration = started.elapsed();
                let latency = Duration::from_nanos(
                    get_current_ns_since_unix_epoch().saturating_sub(sent_at_ns),
                );
                Ok(WorkerData::Band {
                    pixels,
                    recv_duration,
                    latency,
                })
            }
            WorkerMessage::Statistics(event) => Ok(WorkerData::Statistics(event)),
            WorkerMessage::Hello { worker_id } => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unexpected second hello (worker id {worker_id}) mid-stream"),
            )),
        }
    }

    /// Writes a length-delimited, postcard-encoded control message and flushes it.
    async fn send_message<M: Serialize>(&mut self, message: &M) -> io::Result<()> {
        self.write_message(message).await?;
        self.stream.flush().await
    }

    /// Writes a length-delimited, postcard-encoded control message *without* flushing (so a
    /// framebuffer blob can be appended and the pair flushed as one).
    async fn write_message<M: Serialize>(&mut self, message: &M) -> io::Result<()> {
        let bytes = postcard::to_allocvec(message)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        let len = u32::try_from(bytes.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "control message too large"))?;

        self.stream.write_u32_le(len).await?;
        self.stream.write_all(&bytes).await
    }

    /// Reads a length-delimited, postcard-encoded control message.
    async fn recv_message<M: DeserializeOwned>(&mut self) -> io::Result<M> {
        let len = self.stream.read_u32_le().await? as usize;
        if len > MAX_MESSAGE_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("control message of {len} bytes exceeds the {MAX_MESSAGE_SIZE} byte cap"),
            ));
        }

        let mut bytes = vec![0; len];
        self.stream.read_exact(&mut bytes).await?;
        postcard::from_bytes(&bytes)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    }

    async fn send_magic(&mut self) -> io::Result<()> {
        self.stream.write_u32_le(MAGIC).await?;
        self.stream.flush().await
    }

    async fn expect_magic(&mut self) -> io::Result<()> {
        let magic = self.stream.read_u32_le().await?;
        if magic != MAGIC {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unexpected protocol magic {magic:#010x}, expected {MAGIC:#010x}"),
            ));
        }

        Ok(())
    }

    /// Collector side: validate the handshake magic and read the worker's
    /// [`WorkerMessage::Hello`], returning its UUID.
    async fn recv_hello(&mut self) -> io::Result<Uuid> {
        self.expect_magic().await?;

        match self.recv_message::<WorkerMessage>().await? {
            WorkerMessage::Hello { worker_id } => Ok(worker_id),
            WorkerMessage::Band { .. } => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "expected a hello message but got a band",
            )),
            WorkerMessage::Statistics(_) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "expected a hello message but got statistics",
            )),
        }
    }
}

/// Fails with [`io::ErrorKind::TimedOut`] if `future` takes longer than [`WORKER_TIMEOUT`].
async fn with_worker_timeout<T>(future: impl Future<Output = io::Result<T>>) -> io::Result<T> {
    timeout(WORKER_TIMEOUT, future).await.map_err(|_| {
        io::Error::new(
            io::ErrorKind::TimedOut,
            format!("worker sent no complete message within {WORKER_TIMEOUT:?}"),
        )
    })?
}

/// Worker side: connect to the collector, announce ourselves with `worker_id`, and read the config
/// the collector replies with. Fails with [`io::ErrorKind::TimedOut`] if the config doesn't arrive
/// within [`CONFIG_TIMEOUT`].
pub async fn connect(
    collector_address: SocketAddr,
    worker_id: Uuid,
) -> io::Result<(Connection<TcpStream>, WorkerConfig)> {
    handshake(TcpStream::connect(collector_address).await?, worker_id).await
}

/// Worker side of the handshake, the counterpart of [`accept`].
async fn handshake<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    worker_id: Uuid,
) -> io::Result<(Connection<S>, WorkerConfig)> {
    let mut connection = Connection::new(stream);
    let handshake = async {
        connection.send_magic().await?;
        connection
            .send_message(&WorkerMessage::Hello { worker_id })
            .await?;

        let CollectorMessage::Config(config) = connection.recv_message().await?;
        Ok::<_, io::Error>(config)
    };
    let config = timeout(CONFIG_TIMEOUT, handshake).await.map_err(|_| {
        io::Error::new(
            io::ErrorKind::TimedOut,
            format!("collector sent no config within {CONFIG_TIMEOUT:?}"),
        )
    })??;

    Ok((connection, config))
}

/// Collector side: validate the handshake and read the worker's [`WorkerMessage::Hello`], returning
/// the connection and the worker's UUID so it can be attributed. Fails with
/// [`io::ErrorKind::TimedOut`] if the handshake doesn't complete within [`WORKER_TIMEOUT`].
pub async fn accept<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
) -> io::Result<(Connection<S>, Uuid)> {
    let mut connection = Connection::new(stream);
    let worker_id = with_worker_timeout(connection.recv_hello()).await?;

    Ok((connection, worker_id))
}

#[cfg(test)]
mod tests {
    use breakwater_parser::{FrameBuffer, TimeTrackingFrameBuffer};

    use super::*;

    /// A 2x3 canvas, so a band can sit in the middle of it.
    const CONFIG: WorkerConfig = WorkerConfig {
        width: 2,
        height: 3,
        fps: 30,
        epoch_ns_since_unix_epoch: 0,
    };

    /// A band push and a statistics snapshot survive the wire round-trip, and the collector reads
    /// each back as the right [`WorkerData`] variant (with the pixel contract handled for it).
    #[tokio::test]
    async fn band_and_statistics_round_trip() {
        let (client, server) = tokio::io::duplex(1 << 16);
        let mut worker = Connection::new(client);
        let mut collector = Connection::new(server);

        // The middle row has one pixel set, so we have real pixels to compare.
        let fb = TimeTrackingFrameBuffer::new(2, 3, 0);
        fb.set(0, 1, 0x00_00ff, 42);
        let rows = Rows { first: 1, count: 1 };

        let sent_at_ns = get_current_ns_since_unix_epoch();
        worker
            .send_band(sent_at_ns, rows, CONFIG.width, &fb.as_raw_bytes()[16..32])
            .await
            .unwrap();
        worker
            .send_statistics(StatisticsInformationEvent {
                bytes: 1234,
                ..Default::default()
            })
            .await
            .unwrap();

        // The band goes to the start of the reused buffer, and only its pixels are overwritten.
        let mut buffer = vec![TimeTrackingPixel::new(0xff_ffff, 7); 3];
        match collector
            .recv_worker_data(CONFIG, &mut buffer)
            .await
            .unwrap()
        {
            WorkerData::Band { pixels, .. } => {
                assert_eq!(pixels, 2..4);
                assert_eq!(buffer[0].rgb(), 0x00_00ff);
                assert_eq!(buffer[0].timestamp(), 42);
                assert_eq!(buffer[1].rgb(), 0);
                assert_eq!(buffer[1].timestamp(), 0);
                assert_eq!(buffer[2].timestamp(), 7);
            }
            WorkerData::Statistics(_) => panic!("expected a band first"),
        }

        match collector
            .recv_worker_data(CONFIG, &mut buffer)
            .await
            .unwrap()
        {
            WorkerData::Statistics(event) => assert_eq!(event.bytes, 1234),
            WorkerData::Band { .. } => panic!("expected statistics second"),
        }
    }

    /// A band bigger than the reused buffer grows it instead of failing.
    #[tokio::test]
    async fn band_grows_a_small_buffer() {
        let (client, server) = tokio::io::duplex(1 << 16);
        let mut worker = Connection::new(client);
        let mut collector = Connection::new(server);

        let fb = TimeTrackingFrameBuffer::new(2, 3, 0);
        fb.set(1, 2, 0x00_00ff, 42);
        worker
            .send_band(0, CONFIG.all_rows(), CONFIG.width, fb.as_raw_bytes())
            .await
            .unwrap();

        let mut buffer = Vec::new();
        let WorkerData::Band { pixels, .. } = collector
            .recv_worker_data(CONFIG, &mut buffer)
            .await
            .unwrap()
        else {
            panic!("expected a band");
        };
        assert_eq!(pixels, 0..6);
        assert_eq!(buffer.len(), 6);
        assert_eq!(buffer[5].rgb(), 0x00_00ff);
    }

    /// A band reaching past the canvas is rejected instead of being written out of bounds.
    #[tokio::test]
    async fn band_outside_the_canvas_is_rejected() {
        let (client, server) = tokio::io::duplex(1 << 16);
        let mut worker = Connection::new(client);
        let mut collector = Connection::new(server);

        // Valid for a taller canvas, so the sender's own size check passes.
        let rows = Rows { first: 2, count: 2 };
        worker
            .send_band(0, rows, CONFIG.width, &[0; 32])
            .await
            .unwrap();

        let Err(error) = collector.recv_worker_data(CONFIG, &mut Vec::new()).await else {
            panic!("expected the band to be rejected");
        };
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    /// Sending bytes that don't match the band is refused.
    #[tokio::test]
    async fn band_with_wrong_size_is_refused() {
        let (client, _server) = tokio::io::duplex(1 << 16);
        let mut worker = Connection::new(client);

        let Err(error) = worker
            .send_band(0, Rows { first: 0, count: 1 }, CONFIG.width, &[0; 8])
            .await
        else {
            panic!("expected the size mismatch to be refused");
        };
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    /// A worker that goes silent without closing its connection is given up on after
    /// [`WORKER_TIMEOUT`], so the collector can free its id.
    #[tokio::test(start_paused = true)]
    async fn recv_worker_data_times_out_on_a_silent_worker() {
        // Keep the worker end alive: dropping it would close the connection and cause an EOF.
        let (_worker, server) = tokio::io::duplex(1 << 16);
        let mut collector = Connection::new(server);

        let Err(error) = collector.recv_worker_data(CONFIG, &mut Vec::new()).await else {
            panic!("expected a timeout, but received data");
        };
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }

    /// A connection that never completes the handshake is closed after [`WORKER_TIMEOUT`] instead
    /// of holding its socket forever.
    #[tokio::test(start_paused = true)]
    async fn accept_times_out_without_handshake() {
        // Keep the client end alive: dropping it would close the connection and cause an EOF.
        let (_client, server) = tokio::io::duplex(1 << 16);

        let Err(error) = accept(server).await else {
            panic!("expected a timeout, but the handshake succeeded");
        };
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }

    /// A worker whose collector never sends its config gives up after [`CONFIG_TIMEOUT`], so it can
    /// reconnect instead of waiting forever.
    #[tokio::test(start_paused = true)]
    async fn handshake_times_out_without_config() {
        // Keep the collector end alive: dropping it would close the connection and cause an EOF.
        let (client, _collector) = tokio::io::duplex(1 << 16);

        let Err(error) = handshake(client, Uuid::new_v4()).await else {
            panic!("expected a timeout, but received a config");
        };
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }
}
