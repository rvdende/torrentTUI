//! Download/upload speeds and ETAs that hold still long enough to read.
//!
//! librqbit has a speed estimator, but it keeps five samples taken 100 ms
//! apart, so it covers about half a second. Data arrives in bursts of 16 KiB
//! chunks from many peers, and over a window that short the bursts are most of
//! what it measures: the speed column changed ten times a second, and the ETA,
//! which divides by it, swung further still.
//!
//! This measures from librqbit's running byte counters instead: the speed over
//! [`SPEED_WINDOW`], the ETA over the longer [`ETA_WINDOW`], and new numbers
//! only every [`UPDATE_INTERVAL`]. A window is bytes over time, not a decaying
//! average, so a steady download reads as exactly its speed and a stopped one
//! reaches zero. The counters are plain bytes, which also leaves no unit to
//! convert (reading librqbit's `mbps` as megabits was #46).

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use librqbit::dht::Id20;

use super::torrent::compute_eta;

/// How often the numbers change. The engine pushes state every 100 ms, which
/// suits progress bars but is too fast to read a number at.
const UPDATE_INTERVAL: Duration = Duration::from_secs(1);

/// What a speed is averaged over: long enough to smooth out bursts, short
/// enough that a real change shows within a few seconds.
const SPEED_WINDOW: Duration = Duration::from_secs(5);

/// What an ETA is averaged over. Longer than the speed's, because an ETA is
/// about the rest of the download, not this moment, and because dividing by
/// the speed magnifies every wobble in it.
const ETA_WINDOW: Duration = Duration::from_secs(30);

/// The least time a speed is worked out from. A torrent that has just started
/// has no history, and its first chunk over a few milliseconds is a wild guess.
const MIN_SPAN: Duration = Duration::from_millis(500);

/// A live torrent's counters, as librqbit reports them.
#[derive(Debug, Clone, Copy)]
pub struct Counters {
    /// Bytes received since the torrent went live.
    pub fetched: u64,
    /// Bytes sent since the torrent went live.
    pub uploaded: u64,
    /// Bytes still to download.
    pub remaining: u64,
}

/// What the UI shows. Speeds are bytes per second.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Rates {
    pub download: u64,
    pub upload: u64,
    pub eta_seconds: Option<u64>,
}

#[derive(Debug, Clone, Copy)]
struct Sample {
    at: Instant,
    fetched: u64,
    uploaded: u64,
}

#[derive(Debug)]
struct Meter {
    /// Oldest first, one per update, reaching back just over [`ETA_WINDOW`].
    samples: VecDeque<Sample>,
    shown: Rates,
    last_seen: Instant,
}

impl Meter {
    /// Average `(download, upload)` over the last `window`, or over all there
    /// is when that is less. `None` until there is [`MIN_SPAN`] of it.
    fn average(&self, window: Duration) -> Option<(u64, u64)> {
        let last = self.samples.back()?;
        let first = self
            .samples
            .iter()
            .rev()
            .find(|s| last.at.duration_since(s.at) >= window)
            .or_else(|| self.samples.front())?;
        let span = last.at.duration_since(first.at);
        if span < MIN_SPAN {
            return None;
        }
        let per_second = |bytes: u64| (bytes as f64 / span.as_secs_f64()) as u64;
        Some((
            per_second(last.fetched - first.fetched),
            per_second(last.uploaded - first.uploaded),
        ))
    }

    fn update(&mut self, now: Instant, counters: Counters) {
        // The counters restart when a torrent goes live again, and what came
        // before says nothing about the new run.
        if self
            .samples
            .back()
            .is_some_and(|s| counters.fetched < s.fetched || counters.uploaded < s.uploaded)
        {
            self.samples.clear();
        }
        self.samples.push_back(Sample {
            at: now,
            fetched: counters.fetched,
            uploaded: counters.uploaded,
        });
        // Keep one sample at or past the far edge, so a full window is covered.
        while self
            .samples
            .get(1)
            .is_some_and(|s| now.duration_since(s.at) >= ETA_WINDOW)
        {
            self.samples.pop_front();
        }

        let (download, upload) = self.average(SPEED_WINDOW).unwrap_or_default();
        self.shown = Rates {
            download,
            upload,
            eta_seconds: self
                .average(ETA_WINDOW)
                .and_then(|(download, _)| compute_eta(counters.remaining, download)),
        };
    }
}

/// The speeds of every live torrent. All of them update on one clock, so that
/// the totals in the header, which add them up, change once a second too.
#[derive(Debug, Default)]
pub struct RateBook {
    meters: HashMap<Id20, Meter>,
    last_update: Option<Instant>,
}

impl RateBook {
    /// Start going through the torrents, which may be as often as you like.
    /// Call `observe` on the result for each live one.
    pub fn pass(&mut self, now: Instant) -> Pass<'_> {
        let due = self
            .last_update
            .is_none_or(|t| now.duration_since(t) >= UPDATE_INTERVAL);
        if due {
            self.last_update = Some(now);
        }
        Pass {
            book: self,
            now,
            due,
        }
    }
}

/// One trip through the torrents. A torrent it did not observe — deleted,
/// paused, failed — is forgotten when it ends, and starts afresh if it returns.
pub struct Pass<'a> {
    book: &'a mut RateBook,
    now: Instant,
    due: bool,
}

impl Pass<'_> {
    pub fn observe(&mut self, hash: Id20, counters: Counters) -> Rates {
        let now = self.now;
        let mut due = self.due;
        let meter = self.book.meters.entry(hash).or_insert_with(|| {
            // Count from the moment it appears, not from the next update.
            due = true;
            Meter {
                samples: VecDeque::new(),
                shown: Rates::default(),
                last_seen: now,
            }
        });
        meter.last_seen = now;
        if due {
            meter.update(now, counters);
        }
        if counters.remaining == 0 {
            // Nothing is being downloaded any more; the window just remembers
            // when something was.
            return Rates {
                download: 0,
                eta_seconds: None,
                ..meter.shown
            };
        }
        meter.shown
    }
}

impl Drop for Pass<'_> {
    fn drop(&mut self) {
        let now = self.now;
        self.book.meters.retain(|_, m| m.last_seen == now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TICK: Duration = Duration::from_millis(100);
    const MIB: u64 = 1024 * 1024;

    fn hash(n: u8) -> Id20 {
        Id20::new([n; 20])
    }

    /// One torrent of `size` bytes, pushed every 100 ms like the engine does.
    struct Sim {
        book: RateBook,
        now: Instant,
        fetched: u64,
        size: u64,
    }

    impl Sim {
        fn new(size: u64) -> Self {
            let mut sim = Self {
                book: RateBook::default(),
                now: Instant::now(),
                fetched: 0,
                size,
            };
            sim.observe();
            sim
        }

        fn observe(&mut self) -> Rates {
            self.book.pass(self.now).observe(
                hash(1),
                Counters {
                    fetched: self.fetched,
                    uploaded: self.fetched / 2,
                    remaining: self.size - self.fetched,
                },
            )
        }

        /// Run `ticks` pushes, the i-th bringing in `bytes(i)`.
        fn run(&mut self, ticks: u64, bytes: impl Fn(u64) -> u64) -> Vec<Rates> {
            (0..ticks)
                .map(|i| {
                    self.now += TICK;
                    self.fetched += bytes(i);
                    self.observe()
                })
                .collect()
        }
    }

    fn changes(values: impl Iterator<Item = u64>) -> usize {
        let values: Vec<u64> = values.collect();
        values.windows(2).filter(|w| w[0] != w[1]).count()
    }

    #[test]
    fn a_steady_download_reads_as_its_exact_speed_in_bytes() {
        // 1 MiB/s must come out as 1048576, for the ETA as well: 60 MiB with
        // 40 s gone leaves 20 s. Getting the unit wrong was #46.
        let mut sim = Sim::new(60 * MIB);
        sim.run(400, |i| if i % 10 == 9 { MIB } else { 0 });
        let rates = sim.observe();
        assert_eq!(rates.download, MIB);
        assert_eq!(rates.upload, MIB / 2);
        assert_eq!(rates.eta_seconds, Some(20));
    }

    #[test]
    fn numbers_change_at_most_once_a_second() {
        let mut sim = Sim::new(10_000 * MIB);
        // A different amount on every push, so every update differs.
        let shown = sim.run(200, |i| 100_000 + i * i * 7);
        assert!(changes(shown.iter().map(|r| r.download)) <= 20);
        assert!(changes(shown.iter().map(|r| r.eta_seconds.unwrap_or(0))) <= 20);
    }

    #[test]
    fn bursts_do_not_swing_the_speed_or_the_eta() {
        // Averages 1 MiB/s, but in clumps: 0.7 s of nothing, then 0.7 s at
        // twice the speed. Over half a second that reads as 0 to 2 MiB/s.
        let mut sim = Sim::new(3600 * MIB);
        let burst = |i: u64| if (i / 7) % 2 == 0 { 0 } else { MIB / 5 };
        let shown = sim.run(900, burst).split_off(300);

        for r in &shown {
            let off = r.download.abs_diff(MIB) as f64 / MIB as f64;
            assert!(off < 0.2, "speed {} is {off:.2} off", r.download);
        }
        let etas: Vec<u64> = shown.iter().map(|r| r.eta_seconds.unwrap()).collect();
        for pair in etas.windows(2) {
            let step = pair[0].abs_diff(pair[1]) as f64 / pair[0] as f64;
            assert!(step < 0.05, "ETA went from {} to {}", pair[0], pair[1]);
        }
    }

    #[test]
    fn a_change_of_speed_shows_within_seconds() {
        let mut sim = Sim::new(10_000 * MIB);
        sim.run(400, |_| MIB / 10);
        let after = sim.run(70, |_| MIB / 2);
        let expected = 5 * (MIB / 10) * 10;
        assert!(after.last().unwrap().download.abs_diff(expected) < MIB / 10);
    }

    #[test]
    fn a_stall_reaches_zero_and_then_loses_its_eta() {
        let mut sim = Sim::new(1000 * MIB);
        sim.run(400, |_| MIB / 10);

        // The ETA outlasts a pause of a few seconds, and grows with it.
        let before = sim.observe().eta_seconds.unwrap();
        let paused = *sim.run(70, |_| 0).last().unwrap();
        assert_eq!(paused.download, 0);
        assert!(paused.eta_seconds.unwrap() > before);

        assert_eq!(sim.run(300, |_| 0).last(), Some(&Rates::default()));
    }

    #[test]
    fn a_new_torrent_has_a_speed_within_two_seconds_and_no_wild_first_guess() {
        // Appears just before an update is due for the torrents already there.
        let mut book = RateBook::default();
        let start = Instant::now();
        let steady = |ms: u64| Counters {
            fetched: MIB * ms / 1000,
            uploaded: 0,
            remaining: 100 * MIB,
        };
        let mut shown = Vec::new();
        for ms in (0..3000).step_by(100) {
            let mut pass = book.pass(start + Duration::from_millis(ms));
            pass.observe(hash(1), steady(ms));
            if ms >= 900 {
                shown.push(pass.observe(hash(2), steady(ms - 900)).download);
            }
        }
        assert!(shown.iter().all(|s| *s == 0 || s.abs_diff(MIB) < MIB / 50));
        assert!(shown[11] > 0, "{shown:?}");
    }

    #[test]
    fn a_finished_torrent_stops_downloading_at_once() {
        let mut sim = Sim::new(10 * MIB);
        assert!(sim.run(99, |_| MIB / 10).last().unwrap().download > 0);
        sim.fetched = sim.size;
        sim.now += TICK;
        let rates = sim.observe();
        assert_eq!((rates.download, rates.eta_seconds), (0, None));
        assert!(rates.upload > 0);
    }

    #[test]
    fn a_resumed_torrent_starts_afresh() {
        let mut sim = Sim::new(1000 * MIB);
        sim.run(100, |_| MIB);

        // Paused: the pass goes by without it, and it is forgotten.
        sim.now += TICK;
        drop(sim.book.pass(sim.now));
        assert!(sim.book.meters.is_empty());

        // Counters that restart between two passes must not underflow.
        sim.run(20, |_| MIB);
        sim.fetched = 0;
        let slow = sim.run(60, |_| MIB / 100);
        assert!(slow.last().unwrap().download.abs_diff(MIB / 10) < MIB / 100);
    }

    #[test]
    fn samples_do_not_pile_up() {
        let mut sim = Sim::new(100_000 * MIB);
        sim.run(5000, |_| MIB / 10);
        assert!(sim.book.meters[&hash(1)].samples.len() <= 32);
    }
}
