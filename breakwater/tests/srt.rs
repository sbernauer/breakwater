#![cfg(all(feature = "srt", target_os = "linux"))]

use std::{net::UdpSocket, process::Stdio, time::Duration};

use serde_json::Value;
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
    time::timeout,
};

// Only used by the local test server and its two ffprobe subprocesses.
const SECRET: &str = "loopback-test-only";

async fn probe(port: u16, id: &str) -> Vec<i64> {
    let url = format!("srt://127.0.0.1:{port}?streamid={id}&passphrase={SECRET}&pbkeylen=16");
    let output = Command::new("ffprobe")
        .kill_on_drop(true)
        .args([
            "-v",
            "error",
            "-analyzeduration",
            "100000",
            "-probesize",
            "120000",
            "-read_intervals",
            "%+1.5",
            "-show_entries",
            "packet=pts,flags",
            "-of",
            "json",
            &url,
        ])
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let data: Value = serde_json::from_slice(&output.stdout).unwrap();
    let packets = data["packets"].as_array().unwrap();
    assert!(packets[0]["flags"].as_str().unwrap().starts_with('K'));
    packets.iter().map(|p| p["pts"].as_i64().unwrap()).collect()
}

#[tokio::test]
#[ignore = "requires six hardware 1080p50 encodes and ffprobe with SRT"]
async fn encrypted_callers_share_the_clock_across_reconnects() {
    timeout(Duration::from_secs(30), async {
        let address = UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let mut server = Command::new(env!("CARGO_BIN_EXE_breakwater"))
            .kill_on_drop(true)
            .env("PIXELSTREAM_PASSPHRASE", SECRET)
            .env("RUST_LOG", "info")
            .args([
                "--listener-address",
                "127.0.0.1:0",
                "--prometheus-listen-address",
                "127.0.0.1:0",
                "--disable-statistics-save-file",
                "-s",
                "srt",
                "--width",
                "1920",
                "--height",
                "6480",
                "--fps",
                "50",
                "--srt-listen-address",
                &address.to_string(),
                "--srt-output",
                "top=0x0,1920x1080",
                "--srt-output",
                "second=0x1080,1920x1080",
                "--srt-output",
                "third=0x2160,1920x1080",
                "--srt-output",
                "fourth=0x3240,1920x1080",
                "--srt-output",
                "fifth=0x4320,1920x1080",
                "--srt-output",
                "bottom=0x5400,1920x1080",
            ])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut log = BufReader::new(server.stdout.take().unwrap()).lines();
        while !log
            .next_line()
            .await
            .unwrap()
            .expect("server exited")
            .contains("SRT ready")
        {}

        let (top, bottom) = tokio::join!(
            probe(address.port(), "top"),
            probe(address.port(), "bottom")
        );
        // Allow a few missed deadlines in a 75-frame window, not sustained stalls.
        assert!(top.len() >= 71, "received {} frames in 1.5 s", top.len());
        let first = top[0].max(bottom[0]);
        let last = *top.last().unwrap().min(bottom.last().unwrap());
        let shared = |pts: &[i64]| {
            pts.iter()
                .copied()
                .filter(|t| (first..=last).contains(t))
                .collect::<Vec<_>>()
        };
        assert!(shared(&top).len() > 2);
        assert_eq!(shared(&top), shared(&bottom));
        assert!(
            top.windows(2)
                .all(|t| t[1] > t[0] && (t[1] - t[0]) % 1800 == 0)
        );
        assert!(probe(address.port(), "top").await[0] > last);
        server.kill().await.unwrap();
    })
    .await
    .expect("timed out waiting for encrypted video");
}
