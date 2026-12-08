//! Nearby-player tracking: thresholds, hysteresis, closing speed, one alert per change.
use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant},
};

use crate::config::Watch;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Clear,
    Warning,
    Critical,
}

impl Level {
    pub fn name(self) -> &'static str {
        match self {
            Level::Clear => "CLEAR",
            Level::Warning => "WARNING",
            Level::Critical => "CRITICAL",
        }
    }
}

pub fn next_level(cur: Level, d: f64, w: &Watch) -> Level {
    let (warn, crit, hyst) = (w.warning_blocks, w.critical_blocks, w.hysteresis_blocks);
    match cur {
        Level::Clear if d <= crit => Level::Critical,
        Level::Clear if d <= warn => Level::Warning,
        Level::Warning if d <= crit => Level::Critical,
        Level::Warning if d > warn + hyst => Level::Clear,
        Level::Critical if d > warn + hyst => Level::Clear,
        Level::Critical if d > crit + hyst => Level::Warning,
        same => same,
    }
}

/// One player as one worker currently sees them.
#[derive(Clone, Debug)]
pub struct Seen {
    pub uuid: String,
    pub name: Option<String>,
    /// True distance, height included.
    pub d3: f64,
    /// Distance across, ignoring height.
    pub dh: f64,
    /// Height difference: positive when the player is above the worker.
    pub dy: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AlertKind {
    Warning,
    Critical,
    Recovered,
}

#[derive(Clone, Debug)]
pub struct Alert {
    pub kind: AlertKind,
    pub uuid: String,
    pub name: Option<String>,
    pub d3: f64,
    pub dh: f64,
    pub dy: f64,
    /// Blocks per second towards the worker; None when samples are too sparse.
    pub closing: Option<f64>,
    /// Raised for speed of approach while still outside the warning range.
    pub approaching: bool,
    /// Nearest the player came during this incident.
    pub closest: f64,
    /// How long the incident has been open.
    pub duration: Duration,
}

struct Track {
    name: Option<String>,
    level: Level,
    /// An incident is open: a warning or critical alert went out and no recovery yet.
    open: bool,
    opened: Instant,
    notified: Level,
    last_critical: Option<Instant>,
    clear_since: Option<Instant>,
    d3: f64,
    dh: f64,
    dy: f64,
    closest: f64,
    prev: Option<Instant>,
    closing: Option<f64>,
    speed_samples: u32,
}

impl Track {
    fn new(now: Instant) -> Self {
        Self {
            name: None,
            level: Level::Clear,
            open: false,
            opened: now,
            notified: Level::Clear,
            last_critical: None,
            clear_since: None,
            d3: f64::NAN,
            dh: f64::NAN,
            dy: 0.0,
            closest: f64::INFINITY,
            prev: None,
            closing: None,
            speed_samples: 0,
        }
    }
}

/// What `status` and the observation log show for one tracked player.
pub struct View {
    pub uuid: String,
    pub name: Option<String>,
    pub d3: f64,
    pub dh: f64,
    pub dy: f64,
    pub closing: Option<f64>,
    pub level: Level,
}

#[derive(Default)]
pub struct Tracker {
    tracks: HashMap<(String, String), Track>,
}

/// Samples further apart than this say nothing about speed.
const SPARSE: Duration = Duration::from_secs(3);

impl Tracker {
    /// Restore an incident that was open before a restart, so it is not announced twice.
    pub fn preload(&mut self, worker: &str, uuid: &str, level: Level, now: Instant) {
        let mut tr = Track::new(now);
        (tr.level, tr.open, tr.notified) = (level, true, level);
        tr.last_critical = (level == Level::Critical).then_some(now);
        self.tracks.insert((worker.into(), uuid.into()), tr);
    }

    /// Feed everything `worker` sees right now. Only call with fresh data: a player
    /// missing from `seen` counts as gone.
    pub fn sample(&mut self, worker: &str, seen: &[Seen], now: Instant, w: &Watch) -> Vec<Alert> {
        let dedupe = Duration::from_secs_f64(w.dedupe_secs);
        let mut out = vec![];
        for s in seen {
            let tr = self.tracks.entry((worker.into(), s.uuid.clone())).or_insert_with(|| Track::new(now));
            match tr.prev.map(|t| now.duration_since(t)) {
                Some(dt) if dt <= SPARSE && !dt.is_zero() && tr.d3.is_finite() => {
                    let v = (tr.d3 - s.d3) / dt.as_secs_f64();
                    tr.closing = Some(tr.closing.map_or(v, |c| 0.5 * c + 0.5 * v));
                    tr.speed_samples += 1;
                }
                _ => (tr.closing, tr.speed_samples) = (None, 0),
            }
            (tr.d3, tr.dh, tr.dy, tr.prev) = (s.d3, s.dh, s.dy, Some(now));
            tr.closest = tr.closest.min(s.d3);
            if s.name.is_some() {
                tr.name = s.name.clone();
            }
            let was = tr.level;
            tr.level = next_level(was, s.d3, w);
            // Outside the range but coming in fast: warn early.
            let approaching = tr.level == Level::Clear
                && w.approach_speed > 0.0
                && tr.speed_samples >= 2
                && tr.closing.is_some_and(|c| c >= w.approach_speed);
            if approaching {
                tr.level = Level::Warning;
            }
            if tr.level == Level::Clear {
                if tr.open {
                    tr.clear_since.get_or_insert(now);
                }
                continue;
            }
            tr.clear_since = None;
            let kind = match tr.level {
                Level::Critical => AlertKind::Critical,
                _ => AlertKind::Warning,
            };
            let escalated = tr.level == Level::Critical
                && was != Level::Critical
                && (tr.notified < Level::Critical || tr.last_critical.is_none_or(|t| now.duration_since(t) >= dedupe));
            if !tr.open || escalated {
                if !tr.open {
                    (tr.open, tr.opened, tr.closest) = (true, now, s.d3);
                }
                tr.notified = tr.notified.max(tr.level);
                if tr.level == Level::Critical {
                    tr.last_critical = Some(now);
                }
                out.push(Alert {
                    kind,
                    uuid: s.uuid.clone(),
                    name: tr.name.clone(),
                    d3: s.d3,
                    dh: s.dh,
                    dy: s.dy,
                    closing: tr.closing,
                    approaching,
                    closest: tr.closest,
                    duration: now.duration_since(tr.opened),
                });
            }
        }

        let present: HashSet<&str> = seen.iter().map(|s| s.uuid.as_str()).collect();
        self.tracks.retain(|(wk, uuid), tr| {
            if wk != worker {
                return true;
            }
            let here = present.contains(uuid.as_str());
            if !here {
                (tr.level, tr.prev, tr.closing, tr.speed_samples) = (Level::Clear, None, None, 0);
                if tr.open {
                    tr.clear_since.get_or_insert(now);
                }
            }
            if !tr.open {
                return here;
            }
            // Recovery needs the player clear for the whole dedupe window, so flapping stays one incident.
            if tr.clear_since.is_some_and(|t| now.duration_since(t) >= dedupe) {
                out.push(Alert {
                    kind: AlertKind::Recovered,
                    uuid: uuid.clone(),
                    name: tr.name.clone(),
                    d3: tr.d3,
                    dh: tr.dh,
                    dy: tr.dy,
                    closing: None,
                    approaching: false,
                    closest: tr.closest,
                    duration: now.duration_since(tr.opened),
                });
                return false;
            }
            true
        });
        out
    }

    /// Drop everything known about this worker's surroundings: whoever it sees next is new.
    pub fn forget(&mut self, worker: &str) {
        self.tracks.retain(|(w, _), _| w != worker);
    }

    /// Players this worker currently sees, nearest first.
    pub fn view(&self, worker: &str) -> Vec<View> {
        let mut v: Vec<View> = self
            .tracks
            .iter()
            .filter(|((w, _), t)| w == worker && t.prev.is_some())
            .map(|((_, uuid), t)| View { uuid: uuid.clone(), name: t.name.clone(), d3: t.d3, dh: t.dh, dy: t.dy, closing: t.closing, level: t.level })
            .collect();
        v.sort_by(|a, b| a.d3.total_cmp(&b.d3));
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seen(d: f64) -> Vec<Seen> {
        vec![Seen { uuid: "u".into(), name: Some("Steve".into()), d3: d, dh: d, dy: 0.0 }]
    }

    /// A player `across` blocks away horizontally and `up` blocks above.
    fn at(across: f64, up: f64) -> Vec<Seen> {
        vec![Seen { uuid: "u".into(), name: Some("Steve".into()), d3: (across * across + up * up).sqrt(), dh: across, dy: up }]
    }

    fn kinds(a: &[Alert]) -> Vec<AlertKind> {
        a.iter().map(|x| x.kind).collect()
    }

    fn slow() -> Watch {
        // approach warning off, to test distance thresholds alone
        Watch { approach_speed: 0.0, ..Watch::default() }
    }

    #[test]
    fn someone_standing_on_top_of_the_worker_is_critical_at_once() {
        // a bedrock pocket: the player is a few blocks straight up, nothing across
        let w = Watch::default();
        let mut t = Tracker::default();
        let a = t.sample("a", &at(0.0, 4.0), Instant::now(), &w);
        assert_eq!(kinds(&a), [AlertKind::Critical]);
        assert_eq!((a[0].d3, a[0].dh, a[0].dy), (4.0, 0.0, 4.0));
    }

    #[test]
    fn height_counts_like_any_other_direction() {
        let w = slow();
        let t0 = Instant::now();
        // 30 across but 100 up is 104 blocks away: out of range
        let mut t = Tracker::default();
        assert!(t.sample("a", &at(30.0, 100.0), t0, &w).is_empty());
        // 20 across and 20 down is 28 away: critical, and the alert says which way
        let a = t.sample("a", &at(20.0, -20.0), t0 + Duration::from_secs(1), &w);
        assert_eq!(kinds(&a), [AlertKind::Critical]);
        assert_eq!((a[0].dh, a[0].dy), (20.0, -20.0));
        assert!((a[0].d3 - 28.28).abs() < 0.01);
        assert_eq!(t.view("a")[0].dy, -20.0);
    }

    #[test]
    fn levels_use_hysteresis() {
        let w = Watch::default();
        assert_eq!(next_level(Level::Clear, 81.0, &w), Level::Clear);
        assert_eq!(next_level(Level::Clear, 80.0, &w), Level::Warning);
        assert_eq!(next_level(Level::Warning, 91.0, &w), Level::Warning);
        assert_eq!(next_level(Level::Warning, 92.1, &w), Level::Clear);
        assert_eq!(next_level(Level::Clear, 10.0, &w), Level::Critical);
        assert_eq!(next_level(Level::Critical, 44.0, &w), Level::Critical);
        assert_eq!(next_level(Level::Critical, 44.1, &w), Level::Warning);
        assert_eq!(next_level(Level::Critical, 100.0, &w), Level::Clear);
    }

    #[test]
    fn walk_in_and_out_gives_one_alert_per_change() {
        let w = slow();
        let mut t = Tracker::default();
        let t0 = Instant::now();
        let at = |s: f64| t0 + Duration::from_secs_f64(s);
        assert!(t.sample("a", &seen(100.0), at(0.0), &w).is_empty());
        assert_eq!(kinds(&t.sample("a", &seen(78.0), at(1.0), &w)), [AlertKind::Warning]);
        // flapping around the threshold stays quiet
        for (i, d) in [83.0, 79.0, 85.0, 78.0].into_iter().enumerate() {
            assert!(t.sample("a", &seen(d), at(2.0 + i as f64), &w).is_empty());
        }
        let a = t.sample("a", &seen(30.0), at(7.0), &w);
        assert_eq!(kinds(&a), [AlertKind::Critical]);
        assert!(a[0].closing.unwrap() > 0.0, "approaching reads as positive closing speed");
        assert!(t.sample("a", &seen(20.0), at(8.0), &w).is_empty());
        // backing off to warning range is not announced
        assert!(t.sample("a", &seen(60.0), at(9.0), &w).is_empty());
        // leaving: recovery only after the dedupe window
        assert!(t.sample("a", &seen(120.0), at(10.0), &w).is_empty());
        assert!(t.sample("a", &seen(120.0), at(30.0), &w).is_empty());
        let r = t.sample("a", &seen(120.0), at(41.0), &w);
        assert_eq!(kinds(&r), [AlertKind::Recovered]);
        assert_eq!(r[0].closest, 20.0);
        assert_eq!(r[0].duration, Duration::from_secs(40));
        // a fresh approach is a new incident
        assert_eq!(kinds(&t.sample("a", &seen(70.0), at(50.0), &w)), [AlertKind::Warning]);
    }

    #[test]
    fn fast_approach_warns_before_the_range() {
        let w = Watch::default();
        let mut t = Tracker::default();
        let t0 = Instant::now();
        let at = |s: f64| t0 + Duration::from_secs_f64(s);
        // 5 blocks/s towards the worker, still 100+ blocks out
        assert!(t.sample("a", &seen(120.0), at(0.0), &w).is_empty());
        assert!(t.sample("a", &seen(115.0), at(1.0), &w).is_empty());
        let a = t.sample("a", &seen(110.0), at(2.0), &w);
        assert_eq!(kinds(&a), [AlertKind::Warning]);
        assert!(a[0].approaching);
        // crossing into the range later is the same incident
        assert!(t.sample("a", &seen(79.0), at(3.0), &w).is_empty());
        // someone strolling past at a distance does not warn
        let mut t = Tracker::default();
        for i in 0..10 {
            assert!(t.sample("a", &seen(120.0 - i as f64), at(i as f64), &w).is_empty());
        }
    }

    #[test]
    fn vanishing_player_recovers_after_window_not_at_once() {
        let w = slow();
        let mut t = Tracker::default();
        let t0 = Instant::now();
        assert_eq!(kinds(&t.sample("a", &seen(20.0), t0, &w)), [AlertKind::Critical]);
        assert!(t.sample("a", &[], t0 + Duration::from_secs(5), &w).is_empty());
        // reappears inside the window: same incident, no repeat
        assert!(t.sample("a", &seen(20.0), t0 + Duration::from_secs(10), &w).is_empty());
        assert!(t.sample("a", &[], t0 + Duration::from_secs(11), &w).is_empty());
        assert_eq!(kinds(&t.sample("a", &[], t0 + Duration::from_secs(42), &w)), [AlertKind::Recovered]);
        assert!(t.view("a").is_empty());
    }

    #[test]
    fn sparse_samples_have_unknown_speed() {
        let w = slow();
        let mut t = Tracker::default();
        let t0 = Instant::now();
        t.sample("a", &seen(200.0), t0, &w);
        let a = t.sample("a", &seen(50.0), t0 + Duration::from_secs(10), &w);
        assert_eq!(a[0].closing, None);
    }

    #[test]
    fn preloaded_incident_is_not_announced_again() {
        let w = slow();
        let mut t = Tracker::default();
        let t0 = Instant::now();
        t.preload("a", "u", Level::Warning, t0);
        assert!(t.sample("a", &seen(70.0), t0, &w).is_empty());
        assert_eq!(kinds(&t.sample("a", &seen(10.0), t0 + Duration::from_secs(1), &w)), [AlertKind::Critical]);
        // and one that is gone after the restart still gets its recovery
        t.preload("b", "u", Level::Critical, t0);
        assert!(t.sample("b", &[], t0, &w).is_empty());
        assert_eq!(kinds(&t.sample("b", &[], t0 + Duration::from_secs(31), &w)), [AlertKind::Recovered]);
    }

    #[test]
    fn workers_are_tracked_separately() {
        let w = slow();
        let mut t = Tracker::default();
        let t0 = Instant::now();
        assert_eq!(t.sample("a", &seen(50.0), t0, &w).len(), 1);
        assert_eq!(t.sample("b", &seen(50.0), t0, &w).len(), 1);
        assert!(t.sample("b", &[], t0 + Duration::from_secs(1), &w).is_empty());
        assert_eq!(t.view("a").len(), 1);
    }
}
