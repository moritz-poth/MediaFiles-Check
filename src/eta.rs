//! Time left of the media scan (user 2026-11-28: the old estimate followed the last 20 s and jumped all the time).
//!
//! - Listing comes first: the number of files of each drive at its last scan is remembered too.
//! - The work is known before it starts: header reads per drive (files not in the header cache) and, as a guess for
//!   the checksums, the bytes of those files; once hashing starts, its real byte count.
//! - Every drive's speed is remembered from earlier scans (`Speeds`, a small JSON file): there is a time left from the
//!   first moment. Without a remembered speed the time left waits for a few seconds of measuring.
//! - The speed used is the remembered one blended with the average since the phase started: at first mostly the
//!   remembered one, after a minute mostly what is measured now.
//! - One time left for headers and checksums together.
//! - What is shown counts down on its own; a new estimate replaces it only when it stays more than 20 % off for 30 s.
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Remembered speeds per drive name.
#[derive(Serialize, Deserialize, Default, Debug, Clone, PartialEq)]
pub struct Speeds {
    pub drives: HashMap<String, Speed>,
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
/// The measured speed follows a change with this time constant (s): calm, but a drive that really got slower is
/// believed after a few minutes (the average since the start would hide it far longer).
const TAU: f64 = 60.0;

#[derive(Default)]
struct Work {
    name: String,
    /// work planned (files or bytes) and done
    planned: f64,
    done: f64,
    /// seconds spent on this drive
    secs: f64,
    /// smoothed speed (work per second), 0 = none yet
    ema: f64,
}

impl Work {
    /// `dt` worked on this drive, the work done going from `before` to `after`.
    fn tick(&mut self, dt: Duration, before: f64, after: f64) {
        let delta = after - before;
        let dt = dt.as_secs_f64();
        if dt <= 0.0 {
            return;
        }
        self.secs += dt;
        let now = (delta / dt).max(0.0);
        // the first minute: the plain average (one slow or fast moment would set the course), then it follows changes
        self.ema = if self.secs < TAU { (after / self.secs).max(0.0) } else { self.ema + (now - self.ema) * (1.0 - (-dt / TAU).exp()) };
    }
}

#[derive(Default, PartialEq, Clone, Copy)]
enum Phase {
    #[default]
    Listing,
    Headers,
    Hashing,
}

#[derive(Default)]
pub struct ScanEta {
    speeds: Speeds,
    phase: Phase,
    listing: Vec<Work>,
    headers: Vec<Work>,
    hashing: Vec<Work>,
    /// guess for the checksum phase per drive (bytes of the files whose header is read)
    hash_guess: Vec<(String, f64)>,
    /// cached files (done before the phase started) in the header counts
    header_base: usize,
    /// bytes to hash in all, and the bytes done before the current drive of the checksum phase
    hash_total: f64,
    hash_base: f64,
    last: Option<(Instant, f64)>,
    shown: Option<(Instant, f64)>,
    off_since: Option<Instant>,
}

impl ScanEta {
    pub fn new(speeds: Speeds) -> Self {
        Self { speeds, ..Default::default() }
    }

    /// Listing starts: the drives in the order they are listed.
    pub fn listing_planned(&mut self, drives: &[String]) {
        self.phase = Phase::Listing;
        self.listing = drives.iter().map(|n| Work { name: n.clone(), planned: self.speeds.drives.get(n).map_or(0.0, |s| s.files), ..Default::default() }).collect();
        self.last = None;
    }

    /// `files` listed so far on `drive`; seconds left to show (0 = estimating).
    pub fn listed(&mut self, now: Instant, drive: &str, files: usize) -> i32 {
        if self.phase == Phase::Listing {
            if let Some(w) = self.listing.iter_mut().find(|w| w.name == drive) {
                let files = files as f64;
                if let Some((t, _)) = self.last {
                    let dt = now.duration_since(t);
                    if dt < GAP {
                        w.tick(dt, w.done, files);
                    }
                }
                w.done = files;
            }
            self.last = Some((now, 0.0));
        }
        self.show(now)
    }

    /// Share of the listing done, when every drive's file count is known from an earlier scan.
    pub fn listing_share(&self) -> Option<f32> {
        let planned: f64 = self.listing.iter().map(|w| w.planned).sum();
        (self.listing.iter().all(|w| w.planned > 0.0)).then(|| (self.listing.iter().map(|w| w.done.min(w.planned)).sum::<f64>() / planned).min(0.99) as f32)
    }

    /// Headers to read per drive: (drive, files, their bytes), in the order they are read; `cached` files are done already.
    pub fn headers_planned(&mut self, plan: &[(String, usize, u64)], cached: usize) {
        self.phase = Phase::Headers;
        self.header_base = cached;
        self.headers = plan.iter().map(|(n, f, _)| Work { name: n.clone(), planned: *f as f64, ..Default::default() }).collect();
        self.hash_guess = plan.iter().map(|(n, _, b)| (n.clone(), *b as f64)).collect();
        self.last = None;
    }

    /// Header progress as the scan reports it (cached files included); seconds left to show (0 = estimating).
    pub fn headers_done(&mut self, now: Instant, done: usize) -> i32 {
        let done = done.saturating_sub(self.header_base) as f64;
        if self.phase == Phase::Headers {
            Self::advance(&mut self.headers, &mut self.last, now, done);
        }
        self.show(now)
    }

    /// Hashing starts: its real byte count replaces the guess.
    pub fn hashing_planned(&mut self, total: u64) {
        self.phase = Phase::Hashing;
        self.hash_guess.clear();
        self.hashing.clear();
        self.last = None;
        self.hash_total = total as f64;
    }

    /// Bytes hashed so far of the whole phase, `drive` = the drive being read.
    pub fn hashed(&mut self, now: Instant, drive: &str, done: u64) -> i32 {
        if self.phase == Phase::Hashing {
            let done = done as f64;
            // the drives come one after the other: a new name starts its own entry
            if self.hashing.last().is_none_or(|w| w.name != drive) {
                self.hash_base = done;
                self.hashing.push(Work { name: drive.to_string(), ..Default::default() });
            }
            let w = self.hashing.last_mut().expect("pushed above");
            let here = done - self.hash_base;
            if let Some((t, _)) = self.last {
                let dt = now.duration_since(t);
                if dt < GAP {
                    w.tick(dt, w.done, here);
                }
            }
            w.done = here;
            self.last = Some((now, done));
        }
        self.show(now)
    }

    /// The speeds to remember after the scan: measured ones blended into the old ones.
    pub fn speeds(&self) -> Speeds {
        let mut s = self.speeds.clone();
        for (works, kind) in [(&self.listing, 0), (&self.headers, 1), (&self.hashing, 2)] {
            for w in works.iter().filter(|w| w.secs >= MEASURED && w.done > 0.0) {
                let e = s.drives.entry(w.name.clone()).or_default();
                let field = match kind {
                    0 => &mut e.listing,
                    1 => &mut e.headers,
                    _ => &mut e.bytes,
                };
                let new = w.done / w.secs;
                *field = if *field > 0.0 { (*field + new) / 2.0 } else { new };
            }
        }
        // a listing that went through: the drive's file count for the next scan
        if self.phase != Phase::Listing {
            for w in &self.listing {
                s.drives.entry(w.name.clone()).or_default().files = w.done;
            }
        }
        s
    }

    /// `done` counts across the drives in their order: the time since the last report goes to the drive being read.
    fn advance(works: &mut [Work], last: &mut Option<(Instant, f64)>, now: Instant, done: f64) {
        let mut cum = 0.0;
        let current = works.iter().position(|w| {
            cum += w.planned;
            done < cum
        });
        let i = current.unwrap_or(works.len().saturating_sub(1));
        let before: Vec<f64> = works.iter().map(|w| w.done).collect();
        let mut left = done;
        for w in works.iter_mut() {
            w.done = left.min(w.planned);
            left -= w.done;
        }
        if let (Some((t, _)), Some(w)) = (*last, works.get_mut(i)) {
            let dt = now.duration_since(t);
            if dt < GAP {
                w.tick(dt, before[i], w.done);
            }
        }
        *last = Some((now, done));
    }

    /// Speed for a drive: remembered and measured blended; for a drive not measured yet, the speed measured on the
    /// others of this phase.
    fn speed(&self, works: &[Work], name: &str, remembered: f64) -> Option<f64> {
        // (smoothed speed, seconds measured)
        let measured = |w: &Work| (w.secs >= MEASURED && w.ema > 0.0).then_some((w.ema, w.secs));
        let own = works.iter().find(|w| w.name == name).and_then(measured);
        let others = {
            let (r, s) = works.iter().filter_map(measured).fold((0.0, 0.0), |a, b| (a.0 + b.0 * b.1, a.1 + b.1));
            (s > 0.0).then(|| (r / s, s))
        };
        match (own.or(others), remembered > 0.0) {
            (Some((r, s)), true) => Some((remembered * TRUST + r * s) / (TRUST + s)),
            (Some((r, _)), false) => Some(r),
            (None, true) => Some(remembered),
            (None, false) => None,
        }
    }

    /// Seconds left for the whole scan; None while a part has no speed yet.
    fn estimate(&self) -> Option<f64> {
        let remembered = |n: &str| self.speeds.drives.get(n).copied().unwrap_or_default();
        let mut secs = 0.0;
        if self.phase == Phase::Listing {
            for w in &self.listing {
                // a drive never scanned here: its size is unknown, no time left yet
                if w.planned <= 0.0 {
                    return None;
                }
                let left = (w.planned - w.done).max(0.0);
                if left > 0.0 {
                    secs += left / self.speed(&self.listing, &w.name, remembered(&w.name).listing)?;
                }
            }
        }
        if self.phase == Phase::Headers {
            for w in &self.headers {
                let left = w.planned - w.done;
                if left > 0.0 {
                    secs += left / self.speed(&self.headers, &w.name, remembered(&w.name).headers)?;
                }
            }
            for (n, b) in &self.hash_guess {
                if *b > 0.0 {
                    // checksums of a drive never hashed here: no guess possible yet, leave them out
                    let r = remembered(n).bytes;
                    if r > 0.0 {
                        secs += b / r;
                    }
                }
            }
        }
        if self.phase == Phase::Hashing {
            let done: f64 = self.hashing.iter().map(|w| w.done).sum();
            let left = (self.hash_total - done).max(0.0);
            if left > 0.0 {
                let name = self.hashing.last().map_or("", |w| w.name.as_str());
                secs += left / self.speed(&self.hashing, name, remembered(name).bytes)?;
            }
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
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(t: Instant, secs: u64) -> Instant {
        t + Duration::from_secs(secs)
    }

    #[test]
    fn remembered_speed_gives_a_time_left_at_once() {
        let t = Instant::now();
        let mut speeds = Speeds::default();
        speeds.drives.insert("A".into(), Speed { headers: 100.0, bytes: 1e8, ..Default::default() });
        let mut e = ScanEta::new(speeds);
        // 1000 headers (10 s) and 2 GB to hash later (20 s) on A; 500 files cached
        e.headers_planned(&[("A".into(), 1000, 2_000_000_000)], 500);
        assert_eq!(e.headers_done(t, 500), 30);
    }

    #[test]
    fn without_memory_it_waits_then_measures() {
        let t = Instant::now();
        let mut e = ScanEta::new(Speeds::default());
        e.headers_planned(&[("A".into(), 1000, 0)], 0);
        assert_eq!(e.headers_done(t, 0), 0, "estimating");
        assert_eq!(e.headers_done(at(t, 5), 50), 0, "still estimating");
        assert_eq!(e.headers_done(at(t, 10), 100), 0, "still estimating");
        e.headers_done(at(t, 15), 150);
        // 10 a second for 20 s: 800 left
        assert_eq!(e.headers_done(at(t, 20), 200), 80);
    }

    #[test]
    fn the_shown_time_counts_down_and_ignores_short_swings() {
        let t = Instant::now();
        let mut speeds = Speeds::default();
        speeds.drives.insert("A".into(), Speed { headers: 10.0, ..Default::default() });
        let mut e = ScanEta::new(speeds);
        e.headers_planned(&[("A".into(), 6000, 0)], 0);
        assert_eq!(e.headers_done(t, 0), 600);
        // a burst (cache-like speed) for 10 s: the estimate drops, the shown time only counts down
        assert_eq!(e.headers_done(at(t, 10), 1000), 590);
        // the drive really is slower all along: after 30 s off by more than 20 % the new estimate is shown
        let mut shown = 0;
        for s in 11..=400 {
            shown = e.headers_done(at(t, s), 1000 + (s as usize - 10));
        }
        assert!(shown > 1500, "slow speed adopted after a few minutes, got {shown}");
    }

    #[test]
    fn listing_uses_the_file_count_of_the_last_scan() {
        let t = Instant::now();
        let mut e = ScanEta::new(Speeds::default());
        e.listing_planned(&["A".into()]);
        assert_eq!(e.listed(t, "A", 0), 0, "unknown drive: estimating");
        for s in 1..=20 {
            e.listed(at(t, s), "A", s as usize * 100);
        }
        e.headers_planned(&[], 2000);
        let speeds = e.speeds();
        assert_eq!(speeds.drives["A"].files, 2000.0);
        // the next scan knows: 2000 files at 100 a second
        let mut e = ScanEta::new(speeds);
        e.listing_planned(&["A".into()]);
        assert_eq!(e.listed(t, "A", 0), 20);
        assert_eq!(e.listing_share(), Some(0.0));
    }

    #[test]
    fn a_pause_is_no_working_time_and_speeds_are_remembered() {
        let t = Instant::now();
        let mut e = ScanEta::new(Speeds::default());
        e.headers_planned(&[("A".into(), 200, 0)], 0);
        for s in 0..=20 {
            e.headers_done(at(t, s), s as usize * 5);
        }
        e.headers_done(at(t, 300), 105); // paused in between
        e.hashing_planned(2_000);
        for s in 300..=320 {
            e.hashed(at(t, s), "A", (s - 300) * 50);
        }
        let s = e.speeds().drives["A"];
        assert!((s.headers - 5.0).abs() < 0.6, "{s:?}");
        assert!((s.bytes - 50.0).abs() < 1.0, "{s:?}");
    }
}
