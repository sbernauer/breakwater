//! What the web sink sends: how the frames compress and what each viewer receives, for the web UI's
//! network map.
//!
//! A viewer is one open web UI. The page makes up an id and sends it on both of its websockets, so
//! that its frames and its JSON messages count together. Viewers are only ever published by this
//! id and the families of their browser and operating system (see [`Agent`]), never by IP address:
//! unlike the Pixelflut clients, viewers only watch.
//!
//! All counters are cumulative, the web UI computes the rates. They are read without a lock, so a
//! snapshot can be off by the frame that is just being recorded, which doesn't matter over the
//! seconds the web UI averages over.

use std::{
    collections::HashMap,
    ops::Deref,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::Duration,
};

use breakwater_parser::get_current_ns_since_unix_epoch;
use serde::Serialize;

/// Longest viewer id we accept. The ids end up in the statistics that every viewer receives, so
/// this also bounds their size.
const MAX_VIEWER_ID_LEN: usize = 32;

#[derive(Default)]
pub struct WebStats {
    compression: CompressionCounters,
    viewers: Mutex<HashMap<String, ViewerEntry>>,
    /// Numbers the connections that didn't bring a valid viewer id.
    connections_without_id: AtomicU64,
}

#[derive(Default)]
struct CompressionCounters {
    frames: AtomicU64,
    raw_bytes: AtomicU64,
    compressed_bytes: AtomicU64,
    compress_ns: AtomicU64,
}

struct ViewerEntry {
    /// Open websockets of this viewer. The entry is removed when the last one closes.
    connections: u32,
    counters: Arc<ViewerCounters>,
}

/// The browser and operating system of a viewer, as coarse families from its `User-Agent` header.
/// Only these names are published, never the header itself, which tells a lot more about a viewer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Agent {
    pub browser: &'static str,
    pub os: &'static str,
}

impl Agent {
    pub fn from_user_agent(user_agent: Option<&str>) -> Self {
        let user_agent = user_agent.unwrap_or_default();
        let has = |needle: &str| user_agent.contains(needle);
        // The order matters, as browsers also name the ones they are compatible with: Edge and Opera
        // claim to be Chrome, Chrome claims to be Safari, Android claims to be Linux and iOS to be
        // like macOS.
        let browser = if has("Edg/") || has("EdgA/") || has("EdgiOS/") {
            "Edge"
        } else if has("OPR/") || has("Opera") {
            "Opera"
        } else if has("Firefox/") || has("FxiOS/") {
            "Firefox"
        } else if has("Chrome/") || has("CriOS/") {
            "Chrome"
        } else if has("Safari/") {
            "Safari"
        } else {
            "Other"
        };
        let os = if has("Android") {
            "Android"
        } else if has("iPhone") || has("iPad") || has("iPod") {
            "iOS"
        } else if has("CrOS") {
            "ChromeOS"
        } else if has("Windows") {
            "Windows"
        } else if has("Macintosh") || has("Mac OS X") {
            "macOS"
        } else if has("Linux") || has("X11") {
            "Linux"
        } else {
            "Other"
        };
        Self { browser, os }
    }
}

/// What one viewer received since it connected.
#[derive(Debug)]
pub struct ViewerCounters {
    connected_since_ns: u64,
    agent: Agent,
    frames: AtomicU64,
    frame_bytes: AtomicU64,
    skipped_frames: AtomicU64,
    json_bytes: AtomicU64,
}

impl ViewerCounters {
    fn new(agent: Agent) -> Self {
        Self {
            connected_since_ns: get_current_ns_since_unix_epoch(),
            agent,
            frames: AtomicU64::new(0),
            frame_bytes: AtomicU64::new(0),
            skipped_frames: AtomicU64::new(0),
            json_bytes: AtomicU64::new(0),
        }
    }

    pub fn record_frame(&self, bytes: usize) {
        self.frames.fetch_add(1, Relaxed);
        self.frame_bytes.fetch_add(bytes as u64, Relaxed);
    }

    /// Frames the viewer missed because it couldn't keep up.
    pub fn record_skipped_frames(&self, skipped: u64) {
        self.skipped_frames.fetch_add(skipped, Relaxed);
    }

    pub fn record_json(&self, bytes: usize) {
        self.json_bytes.fetch_add(bytes as u64, Relaxed);
    }
}

/// Keeps a viewer registered while one of its websockets is open, see [`WebStats::join`].
pub struct ViewerGuard {
    stats: Arc<WebStats>,
    id: String,
    counters: Arc<ViewerCounters>,
}

impl Deref for ViewerGuard {
    type Target = ViewerCounters;

    fn deref(&self) -> &ViewerCounters {
        &self.counters
    }
}

impl Drop for ViewerGuard {
    fn drop(&mut self) {
        let mut viewers = self.stats.viewers.lock().expect("viewers mutex poisoned");
        if let Some(entry) = viewers.get_mut(&self.id) {
            entry.connections -= 1;
            if entry.connections == 0 {
                viewers.remove(&self.id);
            }
        }
    }
}

impl WebStats {
    /// Registers a websocket of a viewer, until the returned guard is dropped.
    ///
    /// `id` comes from the client. If it isn't a valid viewer id (see [`is_valid_viewer_id`]), the
    /// connection counts as a viewer of its own. The viewer keeps the `agent` of its first websocket.
    pub fn join(self: &Arc<Self>, id: Option<&str>, agent: Agent) -> ViewerGuard {
        let id = match id.filter(|id| is_valid_viewer_id(id)) {
            Some(id) => id.to_owned(),
            // Can't collide with a valid id, which only has hex digits.
            None => format!("conn-{}", self.connections_without_id.fetch_add(1, Relaxed)),
        };
        let mut viewers = self.viewers.lock().expect("viewers mutex poisoned");
        let entry = viewers.entry(id.clone()).or_insert_with(|| ViewerEntry {
            connections: 0,
            counters: Arc::new(ViewerCounters::new(agent)),
        });
        entry.connections += 1;
        ViewerGuard {
            stats: Arc::clone(self),
            id,
            counters: Arc::clone(&entry.counters),
        }
    }

    /// Records one compressed frame, which is sent to all viewers.
    pub fn record_compression(&self, raw_bytes: usize, compressed_bytes: usize, time: Duration) {
        let compression = &self.compression;
        compression.frames.fetch_add(1, Relaxed);
        compression.raw_bytes.fetch_add(raw_bytes as u64, Relaxed);
        compression
            .compressed_bytes
            .fetch_add(compressed_bytes as u64, Relaxed);
        compression
            .compress_ns
            .fetch_add(time.as_nanos() as u64, Relaxed);
    }

    pub fn snapshot(&self) -> WebStatsSnapshot {
        let compression = &self.compression;
        let viewers = self
            .viewers
            .lock()
            .expect("viewers mutex poisoned")
            .iter()
            .map(|(id, entry)| {
                let counters = &entry.counters;
                ViewerSnapshot {
                    id: id.clone(),
                    connected_since_ns: counters.connected_since_ns,
                    browser: counters.agent.browser,
                    os: counters.agent.os,
                    frames: counters.frames.load(Relaxed),
                    frame_bytes: counters.frame_bytes.load(Relaxed),
                    skipped_frames: counters.skipped_frames.load(Relaxed),
                    json_bytes: counters.json_bytes.load(Relaxed),
                }
            })
            .collect();

        WebStatsSnapshot {
            timestamp_ns: get_current_ns_since_unix_epoch(),
            compression: CompressionSnapshot {
                frames: compression.frames.load(Relaxed),
                raw_bytes: compression.raw_bytes.load(Relaxed),
                compressed_bytes: compression.compressed_bytes.load(Relaxed),
                compress_ns: compression.compress_ns.load(Relaxed),
            },
            viewers,
        }
    }
}

/// A viewer id is up to [`MAX_VIEWER_ID_LEN`] lowercase hex digits.
fn is_valid_viewer_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_VIEWER_ID_LEN
        && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[derive(Debug, Serialize)]
pub struct WebStatsSnapshot {
    /// When the snapshot was taken (ns since the UNIX epoch). The web UI computes the rates over the
    /// time between two snapshots.
    pub timestamp_ns: u64,
    pub compression: CompressionSnapshot,
    pub viewers: Vec<ViewerSnapshot>,
}

#[derive(Debug, Serialize)]
pub struct CompressionSnapshot {
    pub frames: u64,
    pub raw_bytes: u64,
    pub compressed_bytes: u64,
    pub compress_ns: u64,
}

#[derive(Debug, Serialize)]
pub struct ViewerSnapshot {
    pub id: String,
    /// Changes when the viewer reconnects, which also resets its counters.
    pub connected_since_ns: u64,
    pub browser: &'static str,
    pub os: &'static str,
    pub frames: u64,
    pub frame_bytes: u64,
    pub skipped_frames: u64,
    pub json_bytes: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    const AGENT: Agent = Agent {
        browser: "Firefox",
        os: "Linux",
    };

    fn viewer<'a>(snapshot: &'a WebStatsSnapshot, id: &str) -> Option<&'a ViewerSnapshot> {
        snapshot.viewers.iter().find(|viewer| viewer.id == id)
    }

    #[test]
    fn both_websockets_of_a_viewer_count_together() {
        let stats = Arc::new(WebStats::default());
        let frames = stats.join(Some("abc123"), AGENT);
        let events = stats.join(Some("abc123"), AGENT);
        frames.record_frame(1000);
        frames.record_skipped_frames(2);
        events.record_json(50);

        let snapshot = stats.snapshot();
        assert_eq!(snapshot.viewers.len(), 1);
        let viewer = viewer(&snapshot, "abc123").unwrap();
        assert_eq!(viewer.frames, 1);
        assert_eq!(viewer.frame_bytes, 1000);
        assert_eq!(viewer.skipped_frames, 2);
        assert_eq!(viewer.json_bytes, 50);
    }

    #[test]
    fn a_viewer_leaves_with_its_last_websocket() {
        let stats = Arc::new(WebStats::default());
        let frames = stats.join(Some("abc123"), AGENT);
        let events = stats.join(Some("abc123"), AGENT);

        drop(frames);
        assert!(viewer(&stats.snapshot(), "abc123").is_some());
        drop(events);
        assert!(stats.snapshot().viewers.is_empty());
    }

    #[test]
    fn connections_without_a_valid_id_are_viewers_of_their_own() {
        let stats = Arc::new(WebStats::default());
        let too_long = "a".repeat(MAX_VIEWER_ID_LEN + 1);
        let _guards = [
            stats.join(None, AGENT),
            stats.join(Some(""), AGENT),
            stats.join(Some("ABC123"), AGENT),
            stats.join(Some("1.2.3.4"), AGENT),
            stats.join(Some(&too_long), AGENT),
            stats.join(Some(&"a".repeat(MAX_VIEWER_ID_LEN)), AGENT),
        ];

        let snapshot = stats.snapshot();
        assert_eq!(snapshot.viewers.len(), 6);
        assert!(viewer(&snapshot, &"a".repeat(MAX_VIEWER_ID_LEN)).is_some());
        assert!(viewer(&snapshot, "ABC123").is_none());
        assert!(viewer(&snapshot, &too_long).is_none());
    }

    #[test]
    fn records_compression() {
        let stats = WebStats::default();
        stats.record_compression(4000, 1000, Duration::from_millis(2));
        stats.record_compression(4000, 500, Duration::from_millis(3));

        let compression = stats.snapshot().compression;
        assert_eq!(compression.frames, 2);
        assert_eq!(compression.raw_bytes, 8000);
        assert_eq!(compression.compressed_bytes, 1500);
        assert_eq!(compression.compress_ns, 5_000_000);
    }

    #[test]
    fn a_viewer_keeps_the_agent_of_its_first_websocket() {
        let stats = Arc::new(WebStats::default());
        let _events = stats.join(Some("abc123"), AGENT);
        let _frames = stats.join(Some("abc123"), Agent::from_user_agent(None));

        let snapshot = stats.snapshot();
        let viewer = viewer(&snapshot, "abc123").unwrap();
        assert_eq!((viewer.browser, viewer.os), ("Firefox", "Linux"));
    }

    #[test]
    fn recognizes_browser_and_os_families() {
        let cases = [
            (
                "Mozilla/5.0 (X11; Linux x86_64; rv:139.0) Gecko/20100101 Firefox/139.0",
                ("Firefox", "Linux"),
            ),
            (
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/137.0.0.0 Safari/537.36",
                ("Chrome", "Windows"),
            ),
            (
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/137.0.0.0 Safari/537.36 Edg/137.0.0.0",
                ("Edge", "Windows"),
            ),
            (
                "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.5 Safari/605.1.15",
                ("Safari", "macOS"),
            ),
            (
                "Mozilla/5.0 (iPhone; CPU iPhone OS 18_5 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.5 Mobile/15E148 Safari/604.1",
                ("Safari", "iOS"),
            ),
            (
                "Mozilla/5.0 (iPhone; CPU iPhone OS 18_5 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) FxiOS/139.0 Mobile/15E148 Safari/605.1.15",
                ("Firefox", "iOS"),
            ),
            (
                "Mozilla/5.0 (Linux; Android 15; Pixel 9) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/137.0.0.0 Mobile Safari/537.36",
                ("Chrome", "Android"),
            ),
            (
                "Mozilla/5.0 (X11; CrOS x86_64 16181.61.0) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/137.0.0.0 Safari/537.36",
                ("Chrome", "ChromeOS"),
            ),
            (
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/137.0.0.0 Safari/537.36 OPR/120.0.0.0",
                ("Opera", "Windows"),
            ),
            ("curl/8.14.1", ("Other", "Other")),
        ];
        for (user_agent, (browser, os)) in cases {
            assert_eq!(
                Agent::from_user_agent(Some(user_agent)),
                Agent { browser, os },
                "{user_agent}"
            );
        }
        assert_eq!(
            Agent::from_user_agent(None),
            Agent {
                browser: "Other",
                os: "Other"
            }
        );
    }
}
