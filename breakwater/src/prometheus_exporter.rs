use color_eyre::eyre;
use prometheus_exporter::{
    self,
    prometheus::{IntGauge, IntGaugeVec, register_int_gauge, register_int_gauge_vec},
};
use tokio::sync::broadcast;

use crate::statistics::StatisticsInformationEvent;

pub struct PrometheusExporter {
    statistics_information_rx: broadcast::Receiver<StatisticsInformationEvent>,

    // Prometheus metrics
    metric_ips_v6: IntGauge,
    metric_ips_v4: IntGauge,
    metric_frame: IntGauge,
    metric_statistic_events: IntGauge,

    metric_connections_for_ip: IntGaugeVec,
    metric_denied_connections_for_ip: IntGaugeVec,
    metric_bytes_for_ip: IntGaugeVec,
}

impl PrometheusExporter {
    pub fn new(
        listen_addr: &str,
        statistics_information_rx: broadcast::Receiver<StatisticsInformationEvent>,
    ) -> eyre::Result<Self> {
        let listen_addr = listen_addr.parse()?;
        prometheus_exporter::start(listen_addr)?;

        Ok(PrometheusExporter {
            statistics_information_rx,
            metric_ips_v6: register_int_gauge!(
                "breakwater_ips_v6",
                "Total number of connected IPv6 addresses",
            )?,
            metric_ips_v4: register_int_gauge!(
                "breakwater_ips_v4",
                "Total number of connected IPv4 addresses",
            )?,
            metric_frame: register_int_gauge!(
                "breakwater_frame",
                "Frame number of the VNC server"
            )?,
            metric_statistic_events: register_int_gauge!(
                "breakwater_statistic_events",
                "Number of statistics events send internally",
            )?,
            metric_connections_for_ip: register_int_gauge_vec!(
                "breakwater_connections",
                "Number of client connections per IP address",
                &["ip"],
            )?,
            metric_denied_connections_for_ip: register_int_gauge_vec!(
                "breakwater_denied_connections",
                "Number of denied connections per IP address because it tried to open too many connections",
                &["ip"],
            )?,
            metric_bytes_for_ip: register_int_gauge_vec!(
                "breakwater_bytes",
                "Number of bytes received per IP address",
                &["ip"],
            )?,
        })
    }

    pub async fn run(&mut self) {
        loop {
            let event = match self.statistics_information_rx.recv().await {
                Ok(event) => event,
                // We fell behind on statistics events; just continue with the next one.
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                // The statistics thread shut down, so will we.
                Err(broadcast::error::RecvError::Closed) => return,
            };

            self.metric_ips_v6.set(i64::from(event.ips_v6));
            self.metric_ips_v4.set(i64::from(event.ips_v4));
            self.metric_frame.set(event.frame as i64);
            self.metric_statistic_events
                .set(event.statistic_events as i64);

            // When clients drop a connection the item will be missing in `event.connections_for_ip,
            // but would stay forever in the Prometheus metric
            self.metric_connections_for_ip.reset();
            event
                .connections_for_ip
                .iter()
                .for_each(|(ip, connections)| {
                    self.metric_connections_for_ip
                        .with_label_values(&[&ip.to_string()])
                        .set(i64::from(*connections));
                });
            self.metric_denied_connections_for_ip.reset();
            event
                .denied_connections_for_ip
                .iter()
                .for_each(|(ip, denied)| {
                    self.metric_denied_connections_for_ip
                        .with_label_values(&[&ip.to_string()])
                        .set(i64::from(*denied));
                });
            self.metric_bytes_for_ip.reset();
            event.bytes_for_ip.iter().for_each(|(ip, bytes)| {
                self.metric_bytes_for_ip
                    .with_label_values(&[&ip.to_string()])
                    .set(*bytes as i64);
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn keeps_running_if_lagged() {
        let (statistics_information_tx, statistics_information_rx) = broadcast::channel(1);
        let mut exporter = PrometheusExporter::new("127.0.0.1:0", statistics_information_rx)
            .expect("the exporter should start on a free port");

        // The channel only has space for a single event, so the exporter misses the first one
        for frame in [1, 2] {
            statistics_information_tx
                .send(StatisticsInformationEvent {
                    frame,
                    ..Default::default()
                })
                .expect("the exporter still has the receiver");
        }
        // `run` returns once the channel is closed and it processed all events
        drop(statistics_information_tx);
        exporter.run().await;

        assert_eq!(exporter.metric_frame.get(), 2);
    }
}
