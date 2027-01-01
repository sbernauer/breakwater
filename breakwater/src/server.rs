use std::{
    cmp::max,
    collections::{HashMap, hash_map::Entry},
    fmt::{Debug, Display},
    io,
    net::IpAddr,
    sync::Arc,
    time::Duration,
};

use breakwater_parser::{
    FrameBuffer, OriginalParser, OriginalParserFrameBuffer, Parser, ParserImplementation,
    RefactoredParser, SimdParser,
};
use color_eyre::eyre::{self, Context};
use futures::{StreamExt, stream::SelectAll};
use memadvise::Advice;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, ToSocketAddrs},
    sync::mpsc,
    task::JoinSet,
    time::Instant,
};
use tokio_stream::wrappers::TcpListenerStream;
use tracing::instrument;

use crate::{
    connection_buffer::ConnectionBuffer,
    statistics::{STATISTICS_SEND_ERR, StatisticsEvent},
};

const CONNECTION_DENIED_TEXT: &[u8] = b"Connection denied as connection limit is reached";

// Every client connection spawns a new thread, so we need to limit the number of stat events we send
const STATISTICS_REPORT_INTERVAL: Duration = Duration::from_millis(250);

/// How long to wait after a new connection could not be accepted.
///
/// If e.g. all file descriptors are in use, the connection stays in the queue and accepting it fails
/// again immediately. Without waiting this would use a whole CPU core and flood the logs.
const ACCEPT_ERROR_DELAY: Duration = Duration::from_millis(100);

pub struct Server<FB: FrameBuffer> {
    incoming_connections: SelectAll<TcpListenerStream>,
    fb: Arc<FB>,
    statistics_tx: mpsc::Sender<StatisticsEvent>,
    network_buffer_size: usize,
    connections_per_ip: HashMap<IpAddr, u64>,
    max_connections_per_ip: Option<u64>,
    parser: ParserImplementation,
    /// The client connection tasks. Dropping the server aborts them.
    connections: JoinSet<()>,
}

impl<FB: OriginalParserFrameBuffer + Send + Sync + 'static> Server<FB> {
    #[instrument(skip(fb, statistics_tx), err)]
    pub async fn new(
        listen_addresses: &[impl ToSocketAddrs + Debug + Display],
        fb: Arc<FB>,
        statistics_tx: mpsc::Sender<StatisticsEvent>,
        network_buffer_size: usize,
        max_connections_per_ip: Option<u64>,
        parser: ParserImplementation,
    ) -> eyre::Result<Self> {
        parser.check_supported()?;

        let mut listener_streams = Vec::with_capacity(listen_addresses.len());
        for addr in listen_addresses {
            let listener = TcpListener::bind(addr)
                .await
                .with_context(|| format!("failed to bind to {addr}"))?;
            let listener_stream = TcpListenerStream::new(listener);
            listener_streams.push(listener_stream);
        }

        let incoming_connections = futures::stream::select_all(listener_streams);

        tracing::info!("started Pixelflut server");

        Ok(Self {
            incoming_connections,
            fb,
            statistics_tx,
            network_buffer_size,
            connections_per_ip: HashMap::new(),
            max_connections_per_ip,
            parser,
            connections: JoinSet::new(),
        })
    }

    /// The addresses the server listens on, e.g. to find out which port the OS picked for port 0.
    #[cfg(test)]
    pub(crate) fn local_addrs(&self) -> io::Result<Vec<std::net::SocketAddr>> {
        self.incoming_connections
            .iter()
            .map(|listener| listener.as_ref().local_addr())
            .collect()
    }

    pub async fn start(&mut self) -> eyre::Result<()> {
        let (connection_dropped_tx, mut connection_dropped_rx) =
            mpsc::unbounded_channel::<IpAddr>();
        let connection_dropped_tx = self.max_connections_per_ip.map(|_| connection_dropped_tx);

        while let Some(connection) = self.incoming_connections.next().await {
            let mut stream = match connection {
                Ok(connection) => connection,
                // Only this connection failed (e.g. the client reset it before we accepted it), so
                // the next one can be accepted right away. Only log at debug level, as clients can
                // trigger this at will.
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::ConnectionAborted
                            | io::ErrorKind::ConnectionReset
                            | io::ErrorKind::ConnectionRefused
                    ) =>
                {
                    tracing::debug!(?err, "failed to accept new client connection");
                    continue;
                }
                Err(err) => {
                    tracing::error!(?err, "failed to accept new client connection");
                    tokio::time::sleep(ACCEPT_ERROR_DELAY).await;
                    continue;
                }
            };

            // If connections are unlimited, will execute one try_recv per new connection
            while let Ok(ip) = connection_dropped_rx.try_recv() {
                if let Entry::Occupied(mut o) = self.connections_per_ip.entry(ip) {
                    let connections = o.get_mut();
                    *connections -= 1;
                    if *connections == 0 {
                        o.remove_entry();
                    }
                }
            }

            // The JoinSet keeps finished tasks until they are joined, so reap them here
            while self.connections.try_join_next().is_some() {}

            let ip = match stream.peer_addr() {
                // If you connect via IPv4 you often show up as embedded inside an IPv6 address
                // Extracting the embedded information here, so we get the real (TM) address
                Ok(addr) => addr.ip().to_canonical(),
                // E.g. the client already reset the connection. There is nothing left to shut down, and
                // dropping `stream` closes the socket. Only log at debug level, as clients can trigger
                // this at will.
                Err(err) => {
                    tracing::debug!(
                        ?err,
                        "failed to get peer ip of new client connection, dropping it"
                    );
                    continue;
                }
            };

            if let Some(limit) = self.max_connections_per_ip {
                let current_connections = self.connections_per_ip.entry(ip).or_default();
                if *current_connections < limit {
                    *current_connections += 1;
                } else {
                    self.statistics_tx
                        .send(StatisticsEvent::ConnectionDenied { ip })
                        .await
                        .context(STATISTICS_SEND_ERR)?;

                    // Only best effort, it's ok if this message get's missed
                    let _ = stream.write_all(CONNECTION_DENIED_TEXT).await;
                    // This can error if a connection is dropped prematurely, which is totally fine
                    let _ = stream.shutdown().await;
                    continue;
                }
            }

            let fb = Arc::clone(&self.fb);
            let statistics_tx = self.statistics_tx.clone();
            let network_buffer_size = self.network_buffer_size;
            let connection_dropped_tx = connection_dropped_tx.clone();
            // Every parser gets its own task type, so its connection loop is compiled on its own,
            // exactly as if the parser was hardcoded. No dynamic dispatch and no code of the other
            // parser in the same function.
            match self.parser {
                ParserImplementation::Original => spawn_connection(
                    &mut self.connections,
                    stream,
                    ip,
                    OriginalParser::new(fb),
                    statistics_tx,
                    network_buffer_size,
                    connection_dropped_tx,
                ),
                ParserImplementation::Refactored => spawn_connection(
                    &mut self.connections,
                    stream,
                    ip,
                    RefactoredParser::new(fb),
                    statistics_tx,
                    network_buffer_size,
                    connection_dropped_tx,
                ),
                ParserImplementation::Simd => spawn_connection(
                    &mut self.connections,
                    stream,
                    ip,
                    SimdParser::new(fb),
                    statistics_tx,
                    network_buffer_size,
                    connection_dropped_tx,
                ),
            }
        }

        Ok(())
    }
}

fn spawn_connection(
    connections: &mut JoinSet<()>,
    stream: TcpStream,
    ip: IpAddr,
    parser: impl Parser + Send + 'static,
    statistics_tx: mpsc::Sender<StatisticsEvent>,
    network_buffer_size: usize,
    connection_dropped_tx: Option<mpsc::UnboundedSender<IpAddr>>,
) {
    connections.spawn(async move {
        if let Err(error) = handle_connection(
            stream,
            ip,
            parser,
            statistics_tx,
            network_buffer_size,
            connection_dropped_tx,
        )
        .await
        {
            tracing::error!(?error, %ip, "failed to handle connection");
        }
    });
}

#[instrument(
    skip(stream, parser, statistics_tx, connection_dropped_tx),
    err(level = "debug")
)]
pub async fn handle_connection(
    mut stream: impl AsyncReadExt + AsyncWriteExt + Send + Unpin,
    ip: IpAddr,
    mut parser: impl Parser,
    statistics_tx: mpsc::Sender<StatisticsEvent>,
    network_buffer_size: usize,
    connection_dropped_tx: Option<mpsc::UnboundedSender<IpAddr>>,
) -> eyre::Result<()> {
    tracing::debug!("handling new connection");

    statistics_tx
        .send(StatisticsEvent::ConnectionCreated { ip })
        .await
        .context(STATISTICS_SEND_ERR)?;

    let mut recv_buf = ConnectionBuffer::new(network_buffer_size)
        .context("failed to allocate network connection buffer")?;
    let buffer = recv_buf.as_slice_mut();
    let mut response_buf = Vec::new();

    // Number bytes left over **on the first bytes of the buffer** from the previous loop iteration
    let mut leftover_bytes_in_buffer = 0;

    let parser_lookahead = parser.parser_lookahead();

    // If we send e.g. an StatisticsEvent::BytesRead for every time we read something from the socket the statistics thread would go crazy.
    // Instead we bulk the statistics and send them pre-aggregated.
    let mut last_statistics = Instant::now();
    let mut statistics_bytes_read: u64 = 0;

    // Fill the buffer up with new data from the socket
    // If there are any bytes left over from the previous loop iteration leave them as is and put the new data behind
    while let Ok(bytes_read) = stream
        .read(&mut buffer[leftover_bytes_in_buffer..network_buffer_size - parser_lookahead])
        .await
    {
        statistics_bytes_read += bytes_read as u64;
        if last_statistics.elapsed() > STATISTICS_REPORT_INTERVAL {
            statistics_tx
                // We use a blocking call here as we want to process the stats.
                // Otherwise the stats will lag behind resulting in weird spikes in bytes/s statistics.
                // As the statistics calculation should be trivial let's wait for it
                .send(StatisticsEvent::BytesRead {
                    ip,
                    bytes: statistics_bytes_read,
                })
                .await
                .context(STATISTICS_SEND_ERR)?;
            last_statistics = Instant::now();
            statistics_bytes_read = 0;
        }

        let data_end = leftover_bytes_in_buffer + bytes_read;
        if bytes_read == 0 {
            if leftover_bytes_in_buffer == 0 {
                // We read no data and the previous loop did consume all data
                // Nothing to do here, closing connection
                break;
            }

            // No new data from socket, read to the end and everything should be fine
            leftover_bytes_in_buffer = 0;
        } else {
            // We have read some data, process it

            // We need to zero the PARSER_LOOKAHEAD bytes, so the parser does not detect any command left over from a previous loop iteration
            for i in &mut buffer[data_end..data_end + parser_lookahead] {
                *i = 0;
            }

            let bytes_parsed =
                parser.parse(&buffer[..data_end + parser_lookahead], &mut response_buf);

            if !response_buf.is_empty() {
                // The client disconnected. Don't return here, as we still need to clean up the connection.
                if stream.write_all(&response_buf).await.is_err() {
                    break;
                }
                response_buf.clear();
            }

            // There is no need to keep more than a command can take. This prevents malicious clients from
            // sending gibberish and the buffer not getting drained. Keep the last bytes, as they can be the
            // start of a command.
            let leftover_start = max(bytes_parsed, data_end.saturating_sub(parser_lookahead));
            leftover_bytes_in_buffer = data_end.saturating_sub(leftover_start);

            // dbg!(
            //     buffer.len(),
            //     bytes_parsed,
            //     leftover_bytes_in_buffer,
            //     &buffer[..25],
            //     &buffer[bytes_parsed.saturating_sub(5)..bytes_parsed],
            //     &buffer[buffer.len().saturating_sub(5)..]
            // );

            if leftover_bytes_in_buffer > 0 {
                // We need to move the leftover bytes to the beginning of the buffer so that the next loop iteration con work on them
                buffer.copy_within(leftover_start..data_end, 0);
            }
        }
    }

    // Everything we read since the last event, which is all of it if the connection was short
    if statistics_bytes_read > 0 {
        statistics_tx
            .send(StatisticsEvent::BytesRead {
                ip,
                bytes: statistics_bytes_read,
            })
            .await
            .context(STATISTICS_SEND_ERR)?;
    }

    statistics_tx
        .send(StatisticsEvent::ConnectionClosed { ip })
        .await
        .context(STATISTICS_SEND_ERR)?;

    if let Some(tx) = connection_dropped_tx {
        // Will fail if the server thread ends before the client thread
        let _ = tx.send(ip);
    }

    let _ = memadvise::advise(buffer.as_ptr() as _, buffer.len(), Advice::DontNeed);

    Ok(())
}
