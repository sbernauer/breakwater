//! Band bookkeeping: which worker merges which rows, and the bands received but not merged yet.

use std::{
    collections::{BTreeMap, HashMap},
    hash::Hash,
    net::SocketAddr,
    ops::Range,
    sync::Mutex,
};

use breakwater_parser::TimeTrackingPixel;
use uuid::Uuid;

use crate::protocol::{BandAssignment, BandMap, BandOwner, Rows};

/// A connected worker, as far as the band map cares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Member {
    /// The worker's share of the rows to merge, relative to the others'. `0` means none.
    pub merge_weight: u32,
    /// Where the other workers send it its band.
    pub band_address: SocketAddr,
}

/// Splits the `height` rows of the canvas into one contiguous band per member with a merge weight
/// above 0, in worker id order, each sized in proportion to its weight. A member whose share rounds
/// down to no rows gets no band. If no member has a weight, the collector merges every row itself.
///
/// The result only depends on the members, so the same members always give the same map.
pub fn assign_bands(height: u32, members: &BTreeMap<Uuid, Member>) -> BandMap {
    let total_weight: u128 = members
        .values()
        .map(|member| u128::from(member.merge_weight))
        .sum();
    if total_weight == 0 {
        return BandMap {
            bands: vec![BandAssignment {
                rows: Rows {
                    first: 0,
                    count: height,
                },
                owner: BandOwner::Collector,
            }],
        };
    }

    // Cut the rows at the cumulative weights, so the rounding never leaves a row out or hands one
    // out twice: the last cut is exactly at `height`.
    let cut = |cumulative_weight: u128| -> u32 {
        (u128::from(height) * cumulative_weight / total_weight)
            .try_into()
            .expect("a cut lies at or before the last row")
    };
    let mut cumulative_weight = 0;
    let mut bands = Vec::new();
    for (&worker_id, member) in members {
        if member.merge_weight == 0 {
            continue;
        }

        let first = cut(cumulative_weight);
        cumulative_weight += u128::from(member.merge_weight);
        let end = cut(cumulative_weight);
        if end > first {
            bands.push(BandAssignment {
                rows: Rows {
                    first,
                    count: end - first,
                },
                owner: BandOwner::Worker {
                    worker_id,
                    address: member.band_address,
                },
            });
        }
    }

    BandMap { bands }
}

/// The members merging rows whose band address is a loopback address, while other members connect
/// from other hosts, which can't reach that address. A band address uses the IP the member
/// connected to the collector from, so such a member runs on the collector's host and connected to
/// it at localhost.
pub fn unreachable_bands(members: &BTreeMap<Uuid, Member>) -> Vec<Uuid> {
    let is_loopback = |member: &Member| member.band_address.ip().is_loopback();
    if members.values().all(is_loopback) {
        return Vec::new();
    }
    members
        .iter()
        .filter(|(_, member)| member.merge_weight > 0 && is_loopback(member))
        .map(|(&worker_id, _)| worker_id)
        .collect()
}

/// A band a sender sent, received into the start of a pooled buffer.
pub struct ReceivedBand {
    /// Where the band's pixels go in the canvas.
    pub pixels: Range<usize>,
    /// Holds the band's pixels in `buffer[..pixels.len()]`. Anything past them is left over from an
    /// earlier band.
    pub buffer: Vec<TimeTrackingPixel>,
}

impl ReceivedBand {
    pub fn pixels(&self) -> &[TimeTrackingPixel] {
        &self.buffer[..self.pixels.len()]
    }
}

/// The newest band of every connected sender that hasn't been merged yet, plus a pool of buffers to
/// receive bands into. Senders are keyed by `K`: the collector keys its workers by their UUID,
/// a band owner keys its band connections by their peer address.
///
/// A sender sends the same rows in every band until the band map changes, so a newer band supersedes
/// its earlier ones and only the newest one per sender is kept. After a map change, the rows a
/// dropped band held go to their new owner, which sends them on its next tick.
///
/// Read by a merge loop every tick and written by the sender connections on (dis)connect and per
/// band. The locks are `std` (sync) ones, because every critical section is a short map op that
/// never crosses an `.await`.
pub struct BandInbox<K> {
    /// A duplicate key is refused at connect time, so each entry maps to exactly one live
    /// connection.
    senders: Mutex<HashMap<K, Option<ReceivedBand>>>,
    /// Buffers of merged bands, so a band costs no allocation. A buffer is only allocated while the
    /// pool is empty, so the pool never holds more buffers than were in use at the peak: about three
    /// per sender (one being received, one waiting to be merged and one being merged).
    pool: Mutex<Vec<Vec<TimeTrackingPixel>>>,
}

impl<K> Default for BandInbox<K> {
    fn default() -> Self {
        Self {
            senders: Mutex::default(),
            pool: Mutex::default(),
        }
    }
}

impl<K: Hash + Eq> BandInbox<K> {
    /// Registers a sender (with no band yet). Returns `false` (without registering) if its key is
    /// already connected.
    pub fn register(&self, sender_id: K) -> bool {
        let mut senders = self.senders.lock().expect("band inbox lock poisoned");
        if senders.contains_key(&sender_id) {
            return false;
        }
        senders.insert(sender_id, None);
        true
    }

    /// Deregisters a sender, dropping its unmerged band. Only the sender's own connection may call
    /// this, as duplicates are refused at registration.
    pub fn deregister(&self, sender_id: &K) {
        self.senders
            .lock()
            .expect("band inbox lock poisoned")
            .remove(sender_id);
    }

    /// The number of registered senders.
    pub fn sender_count(&self) -> usize {
        self.senders.lock().expect("band inbox lock poisoned").len()
    }

    /// Takes a buffer from the pool, or a new empty one if the pool is empty. Receiving a band grows
    /// the buffer as needed.
    pub fn take_buffer(&self) -> Vec<TimeTrackingPixel> {
        let pooled = self.pool.lock().expect("buffer pool lock poisoned").pop();
        pooled.unwrap_or_default()
    }

    /// Keeps `band` as the sender's newest band, and returns a buffer to receive the next one into:
    /// the superseded band's, if the merge loop hasn't taken it yet.
    pub fn put(&self, sender_id: &K, band: ReceivedBand) -> Vec<TimeTrackingPixel> {
        let superseded = match self
            .senders
            .lock()
            .expect("band inbox lock poisoned")
            .get_mut(sender_id)
        {
            Some(slot) => slot.replace(band),
            // Not registered, so nobody would ever merge it: just reuse its buffer.
            None => Some(band),
        };
        superseded.map_or_else(|| self.take_buffer(), |band| band.buffer)
    }

    /// Takes every unmerged band out, to merge them without holding the lock.
    pub fn take_all(&self) -> Vec<ReceivedBand> {
        self.senders
            .lock()
            .expect("band inbox lock poisoned")
            .values_mut()
            .filter_map(Option::take)
            .collect()
    }

    /// Returns the buffers of merged bands to the pool.
    pub fn recycle(&self, bands: Vec<ReceivedBand>) {
        self.pool
            .lock()
            .expect("buffer pool lock poisoned")
            .extend(bands.into_iter().map(|band| band.buffer));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds members with the given weights. Their ids sort in the given order.
    fn members(weights: &[u32]) -> BTreeMap<Uuid, Member> {
        weights
            .iter()
            .enumerate()
            .map(|(index, &merge_weight)| {
                (
                    Uuid::from_u128(index as u128 + 1),
                    Member {
                        merge_weight,
                        band_address: SocketAddr::from(([10, 0, 0, 1], 10_000 + index as u16)),
                    },
                )
            })
            .collect()
    }

    /// The `(first, count)` of every band, and whether each is owned by the collector.
    fn rows(band_map: &BandMap) -> Vec<(u32, u32, bool)> {
        band_map
            .bands
            .iter()
            .map(|band| {
                (
                    band.rows.first,
                    band.rows.count,
                    band.owner == BandOwner::Collector,
                )
            })
            .collect()
    }

    #[test]
    fn without_weights_the_collector_merges_everything() {
        assert_eq!(rows(&assign_bands(1080, &members(&[]))), [(0, 1080, true)]);
        assert_eq!(
            rows(&assign_bands(1080, &members(&[0, 0]))),
            [(0, 1080, true)]
        );
    }

    #[test]
    fn bands_are_proportional_to_weight() {
        assert_eq!(
            rows(&assign_bands(1080, &members(&[1, 1, 1]))),
            [(0, 360, false), (360, 360, false), (720, 360, false)]
        );
        assert_eq!(
            rows(&assign_bands(1080, &members(&[2, 0, 1]))),
            [(0, 720, false), (720, 360, false)]
        );
    }

    /// Whatever the weights, the bands are contiguous and cover every row exactly once.
    #[test]
    fn bands_cover_every_row_once() {
        for weights in [
            &[1, 1, 1, 1, 1, 1, 1][..],
            &[3, 7, 1, 0, 5],
            &[u32::MAX, u32::MAX, 1],
            &[1; 2000],
        ] {
            let band_map = assign_bands(1081, &members(weights));
            let mut next_row = 0;
            for band in &band_map.bands {
                assert_eq!(band.rows.first, next_row, "weights {weights:?}");
                assert!(band.rows.count > 0, "weights {weights:?}");
                next_row += band.rows.count;
            }
            assert_eq!(next_row, 1081, "weights {weights:?}");
        }
    }

    /// More owners than rows: some get no band, but the rows are still all covered.
    #[test]
    fn tiny_shares_get_no_band() {
        let band_map = assign_bands(2, &members(&[1, 1, 1, 1]));
        assert_eq!(rows(&band_map), [(0, 1, false), (1, 1, false)]);
    }

    #[test]
    fn rows_of_finds_each_owner() {
        let members = members(&[1, 0, 1]);
        let band_map = assign_bands(10, &members);
        let ids: Vec<Uuid> = members.keys().copied().collect();

        assert_eq!(band_map.rows_of(ids[0]), Some(Rows { first: 0, count: 5 }));
        assert_eq!(band_map.rows_of(ids[1]), None);
        assert_eq!(band_map.rows_of(ids[2]), Some(Rows { first: 5, count: 5 }));
    }

    #[test]
    fn a_loopback_band_is_unreachable_only_with_workers_on_other_hosts() {
        let loopback = SocketAddr::from(([127, 0, 0, 1], 1236));
        let mut members = members(&[1, 0]);
        let first = Uuid::from_u128(1);
        let second = Uuid::from_u128(2);

        // Everything on one host, e.g. for testing: the loopback address works for everyone.
        for member in members.values_mut() {
            member.band_address = loopback;
        }
        assert_eq!(unreachable_bands(&members), Vec::<Uuid>::new());

        // The second worker is on another host, so it can't send the first one its band.
        members.get_mut(&second).unwrap().band_address = SocketAddr::from(([10, 0, 0, 2], 1236));
        assert_eq!(unreachable_bands(&members), [first]);

        // Without a merge weight, nobody sends the first worker a band.
        members.get_mut(&first).unwrap().merge_weight = 0;
        assert_eq!(unreachable_bands(&members), Vec::<Uuid>::new());
    }

    #[test]
    fn inbox_keeps_only_the_newest_band_per_sender() {
        let inbox = BandInbox::default();
        let sender = Uuid::new_v4();
        assert!(inbox.register(sender));
        assert!(!inbox.register(sender), "a duplicate id must be refused");

        let band = |start, color| ReceivedBand {
            pixels: start..start + 1,
            buffer: vec![TimeTrackingPixel::new(color, 1)],
        };
        // Nothing is waiting yet, so a fresh buffer comes back.
        assert!(inbox.put(&sender, band(0, 0xaa)).is_empty());
        // The first band is superseded, so its buffer comes back.
        assert_eq!(inbox.put(&sender, band(1, 0xbb))[0].rgb(), 0xaa);

        let bands = inbox.take_all();
        assert_eq!(bands.len(), 1);
        assert_eq!(bands[0].pixels, 1..2);
        assert_eq!(bands[0].pixels()[0].rgb(), 0xbb);
        assert!(inbox.take_all().is_empty());

        inbox.recycle(bands);
        assert_eq!(inbox.take_buffer()[0].rgb(), 0xbb);

        inbox.deregister(&sender);
        assert_eq!(inbox.sender_count(), 0);
    }
}
