//! Time left of the central scan (user 2026-11-28): ONE time until I can work again – not one per phase – and calm
//! instead of following the last seconds.
//!
//! - Phases: listing → headers → bins, then the scan is there for every tab; the checksums (only with "Checksums for
//!   Exchange") follow in the background with a time of their own (user 2026-11-29: work while they run).
//! - The listing already tells the later work: for every file whether its header and its checksum are cached. For the
//!   part of a drive not listed yet, the drive's file count from the last scan and the share found so far stand in.
//! - Every drive's speeds (listing, headers, hashing) and the time of the bins are remembered from earlier scans
//!   (`Speeds`, a small JSON file): there is a time left from the first moment. Without one the time left waits until
//!   something was measured for 20 s.
//! - The speed used is the remembered one blended with the measured one: at first mostly the remembered one; the
//!   measured one is the plain average for a minute, then a moving average (a drive that really got slower is
//!   believed after a few minutes).
//! - What is shown counts down on its own; a new estimate replaces it only when it stays more than 20 % off for 30 s.
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Remembered speeds per drive name, and how long the bins took.
#[derive(Serialize, Deserialize, Default, Debug, Clone, PartialEq)]
pub struct Speeds {
    pub drives: HashMap<String, Speed>,
    /// seconds the bins took at the last scan with projects
    #[serde(default)]
    pub bins: f64,
}

#[derive(Serialize, Deserialize, Default, Debug, Clone, Copy, PartialEq)]
pub struct Speed {
    /// headers read per second (0 = not known yet)
    pub headers: f64,
    /// bytes hashed per second (0 = not known yet)
    pub bytes: f64,
    /// MXF files on the drive at the last scan, and files listed per second (0 = not known yet)
    #[serde(default)]
    pub files: f64,
    #[serde(default)]
    pub listing: f64,
}

/// Seconds of remembered speed weighed against the measured one.
const TRUST: f64 = 60.0;
/// A new estimate is shown when it is this far off ...
const OFF: f64 = 0.2;
/// ... for this long.
const HOLD: Duration = Duration::from_secs(30);
/// Measured speed counts once a drive was worked on this long (the start is slow: the first folder opens; a live
/// test showed 17 days after 5 s).
const MEASURED: f64 = 20.0;
/// A gap without any progress this long is a pause (or a stalled drive): it is not counted as working time.
const GAP: Duration = Duration::from_secs(10);
/// The measured speed follows a change with this time constant (s).
const TAU: f64 = 60.0;
/// Starting values for work that comes later and was never measured here (the first scan): headers per second
/// and bytes hashed per second over a network drive – replaced as soon as something is measured.
const FIRST_HEADERS: f64 = 20.0;
const FIRST_BYTES: f64 = 100e6;

/// Work of one kind on one drive: done so far, seconds spent, smoothed speed.
#[derive(Default, Clone, Copy)]
struct Meter {
    done: f64,
    secs: f64,
    ema: f64,
}

impl Meter {
    fn tick(&mut self, dt: Duration, after: f64) {
        let dt = dt.as_secs_f64();
        let delta = after - self.done;
        self.done = after;
        if dt <= 0.0 {
            return;
        }
        self.secs += dt;
        let now = (delta / dt).max(0.0);
        // the first minute: the plain average (one slow or fast moment would set the course), then it follows changes
        self.ema = if self.secs < TAU { (after / self.secs).max(0.0) } else { self.ema + (now - self.ema) * (1.0 - (-dt / TAU).exp()) };
    }

    fn measured(&self) -> Option<(f64, f64)> {
        (self.secs >= MEASURED && self.ema > 0.0).then_some((self.ema, self.secs))
    }
}

#[derive(Default)]
struct Drive {
    name: String,
    /// files at the last scan (0 = unknown)
    expected: f64,
    listed: f64,
    listing_done: bool,
    /// headers to read and bytes to hash, found so far by the listing
    headers: f64,
    bytes: f64,
    list: Meter,
    head: Meter,
    hash: Meter,
}

#[derive(Default, PartialEq, PartialOrd, Clone, Copy, Debug)]
enum Phase {
    #[default]
    Listing,
    Headers,
    Bins,
    Hashing,
}

#[derive(Default)]
pub struct ScanEta {
    speeds: Speeds,
    checksums: bool,
    projects: bool,
    phase: Phase,
    drives: Vec<Drive>,
    /// bins done / in all, seconds spent on them
    bins: (f64, f64, f64),
    last: Option<Instant>,
    shown: Option<(Instant, f64)>,
    off_since: Option<Instant>,
}

impl ScanEta {
    /// `checksums`: the scan hashes for Exchange; `projects`: it reads bins.
    pub fn new(speeds: Speeds, checksums: bool, projects: bool) -> Self {
        Self { speeds, checksums, projects, ..Default::default() }
    }

    fn remembered(&self, name: &str) -> Speed {
        self.speeds.drives.get(name).copied().unwrap_or_default()
    }

    /// Time since the last report, None after a long gap (a pause is no working time).
    fn worked(&mut self, now: Instant) -> Option<Duration> {
        let dt = self.last.map(|t| now.duration_since(t)).filter(|dt| *dt < GAP);
        self.last = Some(now);
        dt
    }

    /// A drive's listing starts (drives come one after the other).
    pub fn drive(&mut self, name: &str) {
        self.drives.iter_mut().for_each(|d| d.listing_done = true);
        let expected = self.remembered(name).files;
        self.drives.push(Drive { name: name.to_string(), expected, ..Default::default() });
    }

    /// A file was listed on the current drive: its header and its checksum are cached or not.
    pub fn file(&mut self, now: Instant, size: u64, header_cached: bool, hash_cached: bool) -> i32 {
        let dt = self.worked(now);
        let checksums = self.checksums;
        if let Some(d) = self.drives.last_mut() {
            d.listed += 1.0;
            if !header_cached {
                d.headers += 1.0;
            }
            if checksums && !hash_cached {
                d.bytes += size as f64;
            }
            let listed = d.listed;
            match dt {
                Some(dt) => d.list.tick(dt, listed),
                None => d.list.done = listed,
            }
        }
        self.show(now)
    }

    /// Listing done: headers are read next.
    pub fn listed(&mut self) {
        self.drives.iter_mut().for_each(|d| d.listing_done = true);
        self.phase = Phase::Headers;
        self.last = None;
    }

    /// Headers read so far (only the ones not cached, across the drives in listing order).
    pub fn headers_done(&mut self, now: Instant, done: usize) -> i32 {
        if self.phase == Phase::Headers {
            let dt = self.worked(now);
            // headers are read in path order (drives by name), not in listing order: split `done` that way; the time
            // goes to the drive being read
            let mut order: Vec<usize> = (0..self.drives.len()).collect();
            order.sort_by(|&x, &y| self.drives[x].name.cmp(&self.drives[y].name));
            let mut left = done as f64;
            let mut current = None;
            for &i in &order {
                let here = left.min(self.drives[i].headers);
                if here < self.drives[i].headers && current.is_none() {
                    current = Some(i);
                }
                left -= here;
            }
            let current = current.or(order.last().copied());
            let mut left = done as f64;
            for &j in &order {
                let d = &mut self.drives[j];
                let here = left.min(d.headers);
                left -= here;
                match dt {
                    Some(dt) if Some(j) == current => d.head.tick(dt, here),
                    _ => d.head.done = here,
                }
            }
        }
        self.show(now)
    }

    /// Hashing starts (the scan is there now): from here on the time left is the checksums' own.
    pub fn hashing(&mut self) {
        self.phase = Phase::Hashing;
        self.last = None;
        self.shown = None;
        self.off_since = None;
    }

    /// Bytes hashed so far on `drive`.
    pub fn hashed(&mut self, now: Instant, drive: &str, done_on_drive: u64) -> i32 {
        if self.phase == Phase::Hashing {
            let dt = self.worked(now);
            if let Some(d) = self.drives.iter_mut().find(|d| d.name == drive) {
                match dt {
                    Some(dt) => d.hash.tick(dt, done_on_drive as f64),
                    None => d.hash.done = done_on_drive as f64,
                }
            }
        }
        self.show(now)
    }

    /// Bins read so far of all.
    pub fn bins(&mut self, now: Instant, done: usize, total: usize) -> i32 {
        if self.phase != Phase::Bins {
            self.phase = Phase::Bins;
            self.last = None;
        }
        if let Some(dt) = self.worked(now) {
            self.bins.2 += dt.as_secs_f64();
        }
        self.bins.0 = done as f64;
        self.bins.1 = total as f64;
        self.show(now)
    }

    /// The speeds to remember after the scan: measured ones blended into the old ones.
    pub fn speeds(&self) -> Speeds {
        let mut s = self.speeds.clone();
        let blend = |old: f64, new: f64| if old > 0.0 { (old + new) / 2.0 } else { new };
        for d in &self.drives {
            let e = s.drives.entry(d.name.clone()).or_default();
            for (m, field) in [(&d.list, &mut e.listing), (&d.head, &mut e.headers), (&d.hash, &mut e.bytes)] {
                if m.secs >= MEASURED && m.done > 0.0 {
                    *field = blend(*field, m.done / m.secs);
                }
            }
            if d.listing_done && self.phase > Phase::Listing {
                e.files = d.listed;
            }
        }
        if self.bins.1 > 0.0 && self.bins.0 >= self.bins.1 {
            s.bins = blend(s.bins, self.bins.2);
        }
        s
    }

    /// Speed of one kind on a drive: remembered and measured blended; not measured there yet → the speed measured
    /// on the other drives of this scan.
    fn speed(&self, i: usize, kind: usize, remembered: f64) -> Option<f64> {
        let meter = |d: &Drive| match kind {
            0 => d.list,
            1 => d.head,
            _ => d.hash,
        };
        let own = meter(&self.drives[i]).measured();
        let others = {
            let (r, s) = self.drives.iter().filter_map(|d| meter(d).measured()).fold((0.0, 0.0), |a, b| (a.0 + b.0 * b.1, a.1 + b.1));
            (s > 0.0).then(|| (r / s, s))
        };
        match (own.or(others), remembered > 0.0) {
            (Some((r, s)), true) => Some((remembered * TRUST + r * s) / (TRUST + s)),
            (Some((r, _)), false) => Some(r),
            (None, true) => Some(remembered),
            (None, false) => None,
        }
    }

    /// Seconds left for the whole scan; None while some work has no speed yet.
    fn estimate(&self) -> Option<f64> {
        let mut secs = 0.0;
        for (i, d) in self.drives.iter().enumerate() {
            let r = self.remembered(&d.name);
            // listing: the drive's size from the last scan; the work found so far stands for the rest of it
            let (mut headers, mut bytes) = (d.headers, d.bytes);
            if !d.listing_done {
                if d.expected <= 0.0 {
                    return None;
                }
                let rest = (d.expected - d.listed).max(0.0);
                if rest > 0.0 {
                    secs += rest / self.speed(i, 0, r.listing)?;
                }
                if d.listed > 0.0 {
                    headers += d.headers / d.listed * rest;
                    bytes += d.bytes / d.listed * rest;
                }
            }
            let headers_left = (headers - d.head.done).max(0.0);
            if headers_left > 0.0 {
                secs += headers_left / self.speed(i, 1, r.headers).unwrap_or(FIRST_HEADERS);
            }
            let bytes_left = (bytes - d.hash.done).max(0.0);
            if self.checksums && self.phase == Phase::Hashing && bytes_left > 0.0 {
                secs += bytes_left / self.speed(i, 2, r.bytes).unwrap_or(FIRST_BYTES);
            }
        }
        if self.projects && self.phase != Phase::Hashing {
            let left = if self.bins.1 > 0.0 { 1.0 - self.bins.0 / self.bins.1 } else { 1.0 };
            let per_bin = (self.bins.0 >= 50.0 && self.bins.2 > 0.0).then(|| self.bins.2 / self.bins.0);
            secs += match per_bin {
                Some(p) => p * (self.bins.1 - self.bins.0).max(0.0),
                // bins never timed here: before they start they count nothing (the rest is known); while they run,
                // wait for their own pace
                None if self.speeds.bins <= 0.0 && self.phase == Phase::Bins => return None,
                None => self.speeds.bins * left,
            };
        }
        Some(secs)
    }

    /// What to show: counts down on its own, replaced only by an estimate that stays far off.
    fn show(&mut self, now: Instant) -> i32 {
        let Some(new) = self.estimate() else { return self.counted_down(now).map_or(0, |s| s.ceil().max(1.0) as i32) };
        match self.counted_down(now) {
            None => {
                self.shown = Some((now, new));
                self.off_since = None;
            }
            Some(cur) => {
                if (new - cur).abs() > OFF * cur.max(30.0) {
                    let since = *self.off_since.get_or_insert(now);
                    if now.duration_since(since) >= HOLD {
                        self.shown = Some((now, new));
                        self.off_since = None;
                    }
                } else {
                    self.off_since = None;
                }
            }
        }
        self.counted_down(now).map_or(0, |s| s.ceil().max(1.0) as i32)
    }

    fn counted_down(&self, now: Instant) -> Option<f64> {
        self.shown.map(|(t, s)| (s - now.duration_since(t).as_secs_f64()).max(1.0))
    }

    /// Share of the whole listing done, when every drive's file count is known from an earlier scan.
    pub fn listing_share(&self) -> Option<f32> {
        let planned: f64 = self.drives.iter().map(|d| d.expected).sum();
        (planned > 0.0 && self.drives.iter().all(|d| d.expected > 0.0))
            .then(|| (self.drives.iter().map(|d| d.listed.min(d.expected)).sum::<f64>() / planned).min(0.99) as f32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(t: Instant, ms: u64) -> Instant {
        t + Duration::from_millis(ms)
    }

    fn known() -> Speeds {
        let mut s = Speeds { bins: 30.0, ..Default::default() };
        // 1000 files, listed at 100/s, headers at 10/s, hashing 1 MB/s
        s.drives.insert("A".into(), Speed { files: 1000.0, listing: 100.0, headers: 10.0, bytes: 1e6 });
        s
    }

    #[test]
    fn one_time_until_work_then_one_for_the_checksums() {
        let t = Instant::now();
        let mut e = ScanEta::new(known(), true, true);
        e.drive("A");
        // first file: new header, 10 MB to hash; the share stands for the whole drive:
        // listing 999 / 100 = 10 s, headers 1000 / 10 = 100 s, bins 30 s – the checksums come after
        let first = e.file(t, 10_000_000, false, false);
        assert!((130..=142).contains(&first), "{first}");
        for i in 1..1000 {
            e.file(at(t, i * 10), 10_000_000, false, false);
        }
        e.listed();
        e.headers_done(at(t, 10_000), 1000);
        e.bins(at(t, 10_100), 10, 10);
        // 10 GB at 1 MB/s; listing, headers and bins are done and count no more
        e.hashing();
        let left = e.hashed(at(t, 10_200), "A", 0);
        assert!((9_990..=10_010).contains(&left), "{left}");
    }

    #[test]
    fn without_checksums_and_with_cached_files_little_is_left() {
        let t = Instant::now();
        let mut e = ScanEta::new(known(), false, false);
        e.drive("A");
        // every file cached: only the listing is left (999 files at 100/s)
        assert_eq!(e.file(t, 1_000_000, true, true), 10);
    }

    #[test]
    fn unknown_drive_waits_then_measures() {
        let t = Instant::now();
        let mut e = ScanEta::new(Speeds::default(), false, false);
        e.drive("B");
        assert_eq!(e.file(t, 1, true, true), 0, "size of the drive unknown: estimating");
        for i in 1..=300 {
            e.file(at(t, i * 100), 1, true, true);
        }
        e.listed();
        assert_eq!(e.headers_done(at(t, 30_100), 0), 1, "all cached, nothing left but the minimum");
        let s = e.speeds();
        assert_eq!(s.drives["B"].files, 301.0);
        assert!((s.drives["B"].listing - 10.0).abs() < 0.5, "{s:?}");
    }

    #[test]
    fn the_shown_time_counts_down_and_ignores_short_swings() {
        let t = Instant::now();
        let mut s = Speeds::default();
        s.drives.insert("A".into(), Speed { files: 10_000.0, listing: 10.0, ..Default::default() });
        let mut e = ScanEta::new(s, false, false);
        e.drive("A");
        assert_eq!(e.file(t, 1, true, true), 1000);
        // a burst for 10 s (10 files a second extra): the estimate drops, the shown time only counts down
        let mut shown = 0;
        for i in 1..=100 {
            shown = e.file(at(t, i * 100), 1, true, true);
        }
        assert_eq!(shown, 990);
        // the drive is really 3× slower for minutes: the slower estimate is taken over
        for i in 1..=6000 {
            shown = e.file(at(t, 10_000 + i * 300), 1, true, true);
        }
        assert!(shown > 1000, "slow speed adopted, got {shown}");
    }

    #[test]
    fn a_pause_is_no_working_time() {
        let t = Instant::now();
        let mut e = ScanEta::new(Speeds::default(), false, false);
        e.drive("A");
        for i in 0..=300 {
            e.file(at(t, i * 100), 1, true, true);
        }
        e.file(at(t, 300_000), 1, true, true); // 5 minutes paused
        assert!((e.speeds().drives["A"].listing - 10.0).abs() < 0.5);
    }

    #[test]
    fn bins_use_their_remembered_time_then_their_own_pace() {
        let t = Instant::now();
        let mut e = ScanEta::new(Speeds { bins: 100.0, ..Default::default() }, false, true);
        e.listed();
        assert_eq!(e.bins(t, 0, 1000), 100);
        let mut e2 = ScanEta::new(Speeds::default(), false, true);
        e2.listed();
        assert_eq!(e2.bins(t, 0, 1000), 0, "never timed: estimating");
        e2.bins(at(t, 1_000), 100, 1000);
        // 100 bins in 1 s: 900 left = 9 s
        assert_eq!(e2.bins(at(t, 1_100), 110, 1000), 9);
    }
}
