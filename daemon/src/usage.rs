//! What the daemon and the machine are using, read from /proc and /sys.
//!
//! Nothing here touches the graphics card. Its sleep state comes from attributes the
//! kernel keeps cached in sysfs; `nvidia-smi`, `lspci` or reading the device's config
//! space would each wake it up.
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::Read,
    path::Path,
    time::{Instant, UNIX_EPOCH},
};

use serde::Serialize;

/// "8-23,30" -> [8, .., 23, 30]
pub fn parse_cpu_list(s: &str) -> Option<Vec<usize>> {
    let mut out = vec![];
    for part in s.trim().split(',').filter(|p| !p.is_empty()) {
        let (a, b) = part.split_once('-').unwrap_or((part, part));
        let (a, b): (usize, usize) = (a.trim().parse().ok()?, b.trim().parse().ok()?);
        if a > b || b >= 4096 {
            return None;
        }
        out.extend(a..=b);
    }
    Some(out)
}

#[derive(Serialize, Clone, Default)]
pub struct ThreadUse {
    pub name: String,
    pub count: u32,
    pub cpu_pct: f64,
}

#[derive(Serialize, Clone, Default)]
pub struct CoreGroup {
    pub name: String,
    pub cpus: String,
    pub cpu_pct: f64,
}

#[derive(Serialize, Clone, Default)]
pub struct Gpu {
    pub device: String,
    /// "suspended" is asleep; anything else is awake.
    pub state: String,
}

/// A Minecraft client started by a launcher on this machine.
#[derive(Serialize, Clone, Default)]
pub struct GameClient {
    pub pid: u32,
    pub player: String,
    /// It runs in this machine's own network namespace, not one of `tazzyronth play`'s.
    pub host_net: bool,
    pub rss_mb: f64,
    pub cpu_pct: f64,
}

#[derive(Serialize, Clone, Default)]
pub struct Usage {
    pub pid: u32,
    pub rss_mb: f64,
    /// Percent of one core.
    pub cpu_pct: f64,
    pub threads: Vec<ThreadUse>,
    pub thread_count: u32,
    pub allowed_cpus: String,
    pub system_cpu_pct: f64,
    pub core_groups: Vec<CoreGroup>,
    pub cpu_count: usize,
    pub mem_total_mb: f64,
    pub mem_used_mb: f64,
    pub load1: f64,
    pub gpus: Vec<Gpu>,
    pub clients: Vec<GameClient>,
}

/// (name, the fields after it) of a /proc/.../stat line. The name may itself hold spaces and brackets.
fn stat(text: &str) -> Option<(&str, Vec<&str>)> {
    let (head, rest) = text.rsplit_once(") ")?;
    Some((head.split_once('(')?.1, rest.split_whitespace().collect()))
}

/// user + system time in clock ticks.
fn ticks(fields: &[&str]) -> u64 {
    [11, 12].iter().filter_map(|&i| fields.get(i)?.parse::<u64>().ok()).sum()
}

fn rss_mb(pid: &str) -> f64 {
    let statm = fs::read_to_string(format!("/proc/{pid}/statm")).unwrap_or_default();
    statm.split_whitespace().nth(1).and_then(|p| p.parse::<f64>().ok()).unwrap_or(0.0) * 4096.0 / 1_048_576.0
}

fn field(text: &str, key: &str) -> Option<String> {
    text.lines().find_map(|l| l.strip_prefix(key)).map(|v| v.trim_start_matches(':').trim().to_string())
}

/// The account a running Minecraft client was started with, from the line every
/// client writes at the top of its log. Only a log written by this very process counts.
fn client_player(pid: &str, started_epoch: f64) -> Option<String> {
    let exe = fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    if exe.file_name()? != "java" {
        return None;
    }
    let log = fs::read_link(format!("/proc/{pid}/cwd")).ok()?.join("logs/latest.log");
    let written = fs::metadata(&log).ok()?.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_secs_f64();
    if written + 2.0 < started_epoch {
        return None;
    }
    // The line is near the top; a log can be huge, so only its start is read.
    let mut head = Vec::new();
    fs::File::open(&log).ok()?.take(512 * 1024).read_to_end(&mut head).ok()?;
    let text = String::from_utf8_lossy(&head);
    let name = text.lines().find_map(|l| l.split_once("Setting user: ").map(|(_, n)| n.trim()))?;
    (!name.is_empty() && name.len() <= 32).then(|| name.to_string())
}

pub struct Sampler {
    at: Instant,
    hz: f64,
    boot_epoch: f64,
    threads: HashMap<String, u64>,
    cpus: HashMap<usize, (u64, u64)>,
    procs: HashMap<String, u64>,
    /// Game clients already identified: pid -> (start time, player). A log is read until its
    /// account line shows up, then not again.
    players: HashMap<String, (f64, String)>,
    groups: Vec<(String, String, Vec<usize>)>,
    gpus: Vec<String>,
}

impl Sampler {
    pub fn new() -> Self {
        let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;
        let boot_epoch = fs::read_to_string("/proc/stat").ok().and_then(|s| field(&s, "btime")?.parse().ok()).unwrap_or(0.0);
        // Hybrid Intel CPUs list their two kinds of core here.
        let groups = [("P-cores", "/sys/devices/cpu_core/cpus"), ("E-cores", "/sys/devices/cpu_atom/cpus")]
            .iter()
            .filter_map(|(name, path)| {
                let list = fs::read_to_string(path).ok()?.trim().to_string();
                Some((name.to_string(), list.clone(), parse_cpu_list(&list)?))
            })
            .collect();
        // Display controllers from NVIDIA, found by vendor and class alone.
        let gpus = fs::read_dir("/sys/bus/pci/devices")
            .into_iter()
            .flatten()
            .flatten()
            .filter(|d| {
                let read = |f: &str| fs::read_to_string(d.path().join(f)).unwrap_or_default();
                read("vendor").trim() == "0x10de" && read("class").trim().starts_with("0x03")
            })
            .map(|d| d.file_name().to_string_lossy().into_owned())
            .collect();
        let mut s = Self { at: Instant::now(), hz, boot_epoch, threads: HashMap::new(), cpus: HashMap::new(), procs: HashMap::new(), players: HashMap::new(), groups, gpus };
        s.sample();
        s
    }

    pub fn sample(&mut self) -> Usage {
        let secs = self.at.elapsed().as_secs_f64().max(0.001);
        self.at = Instant::now();
        let pct = |delta: u64| delta as f64 / self.hz / secs * 100.0;
        let mut u = Usage { pid: std::process::id(), rss_mb: rss_mb("self"), ..Default::default() };

        // our own threads, grouped by name
        let mut by_name: HashMap<String, (u32, u64)> = HashMap::new();
        let mut now_threads = HashMap::new();
        for t in fs::read_dir("/proc/self/task").into_iter().flatten().flatten() {
            let tid = t.file_name().to_string_lossy().into_owned();
            let Some(text) = fs::read_to_string(t.path().join("stat")).ok() else { continue };
            let Some((name, fields)) = stat(&text) else { continue };
            let used = ticks(&fields);
            let delta = used.saturating_sub(*self.threads.get(&tid).unwrap_or(&used));
            now_threads.insert(tid, used);
            // "IO Task Pool (3)" and "IO Task Pool (0)" are one kind of thread
            let kind = name.split(" (").next().unwrap_or(name).to_string();
            let entry = by_name.entry(kind).or_default();
            (entry.0, entry.1) = (entry.0 + 1, entry.1 + delta);
        }
        self.threads = now_threads;
        u.thread_count = by_name.values().map(|v| v.0).sum();
        u.threads = by_name.into_iter().map(|(name, (count, delta))| ThreadUse { name, count, cpu_pct: pct(delta) }).collect();
        u.threads.sort_by(|a, b| b.cpu_pct.total_cmp(&a.cpu_pct).then(a.name.cmp(&b.name)));
        u.cpu_pct = u.threads.iter().map(|t| t.cpu_pct).sum();
        let status = fs::read_to_string("/proc/self/status").unwrap_or_default();
        u.allowed_cpus = field(&status, "Cpus_allowed_list").unwrap_or_default();

        // the machine's cores
        let mut busy_all = (0u64, 0u64);
        let mut per_cpu = HashMap::new();
        for line in fs::read_to_string("/proc/stat").unwrap_or_default().lines() {
            let mut parts = line.split_whitespace();
            let Some(n) = parts.next().and_then(|c| c.strip_prefix("cpu")).and_then(|n| n.parse::<usize>().ok()) else { continue };
            let v: Vec<u64> = parts.filter_map(|x| x.parse().ok()).collect();
            if v.len() < 5 {
                continue;
            }
            let (total, idle) = (v.iter().take(8).sum::<u64>(), v[3] + v[4]);
            let (pt, pi) = *self.cpus.get(&n).unwrap_or(&(total, idle));
            let (dt, di) = (total.saturating_sub(pt), idle.saturating_sub(pi));
            self.cpus.insert(n, (total, idle));
            per_cpu.insert(n, if dt == 0 { 0.0 } else { (dt - di.min(dt)) as f64 / dt as f64 * 100.0 });
            busy_all = (busy_all.0 + dt - di.min(dt), busy_all.1 + dt);
        }
        u.cpu_count = per_cpu.len();
        u.system_cpu_pct = if busy_all.1 == 0 { 0.0 } else { busy_all.0 as f64 / busy_all.1 as f64 * 100.0 };
        u.core_groups = self
            .groups
            .iter()
            .map(|(name, list, cpus)| {
                let seen: Vec<f64> = cpus.iter().filter_map(|c| per_cpu.get(c).copied()).collect();
                CoreGroup { name: name.clone(), cpus: list.clone(), cpu_pct: seen.iter().sum::<f64>() / seen.len().max(1) as f64 }
            })
            .collect();

        let mem = fs::read_to_string("/proc/meminfo").unwrap_or_default();
        let kb = |key: &str| field(&mem, key).and_then(|v| v.split_whitespace().next()?.parse::<f64>().ok()).unwrap_or(0.0);
        u.mem_total_mb = kb("MemTotal") / 1024.0;
        u.mem_used_mb = (kb("MemTotal") - kb("MemAvailable")) / 1024.0;
        u.load1 = fs::read_to_string("/proc/loadavg").ok().and_then(|s| s.split_whitespace().next()?.parse().ok()).unwrap_or(0.0);

        u.gpus = self
            .gpus
            .iter()
            .map(|dev| {
                let state = fs::read_to_string(Path::new("/sys/bus/pci/devices").join(dev).join("power/runtime_status")).unwrap_or_default();
                Gpu { device: dev.clone(), state: state.trim().to_string() }
            })
            .collect();

        // game clients started on this machine
        let mut now_procs = HashMap::new();
        let mut alive = HashSet::new();
        for p in fs::read_dir("/proc").into_iter().flatten().flatten() {
            let pid = p.file_name().to_string_lossy().into_owned();
            if !pid.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            alive.insert(pid.clone());
            let Some(text) = fs::read_to_string(p.path().join("stat")).ok() else { continue };
            let Some((_, fields)) = stat(&text) else { continue };
            let started = self.boot_epoch + fields.get(19).and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0) / self.hz;
            let player = match self.players.get(&pid) {
                Some((since, name)) if *since == started => name.clone(),
                _ => {
                    let Some(name) = client_player(&pid, started) else { continue };
                    self.players.insert(pid.clone(), (started, name.clone()));
                    name
                }
            };
            let used = ticks(&fields);
            let delta = used.saturating_sub(*self.procs.get(&pid).unwrap_or(&used));
            now_procs.insert(pid.clone(), used);
            let host_net = fs::read_link(p.path().join("ns/net")).ok() == fs::read_link("/proc/self/ns/net").ok();
            u.clients.push(GameClient { pid: pid.parse().unwrap_or(0), player, host_net, rss_mb: rss_mb(&pid), cpu_pct: pct(delta) });
        }
        self.procs = now_procs;
        self.players.retain(|pid, _| alive.contains(pid));
        u
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_lists() {
        assert_eq!(parse_cpu_list("8-11,30\n"), Some(vec![8, 9, 10, 11, 30]));
        assert_eq!(parse_cpu_list("0"), Some(vec![0]));
        assert_eq!(parse_cpu_list("x-3"), None);
        assert_eq!(parse_cpu_list("9-2"), None);
    }

    #[test]
    fn stat_line_with_awkward_name() {
        let line = "4242 (IO Task Pool (3)) S 1 2 3 4 5 6 7 8 9 10 150 50 0 0 20 0 7 0 99999 1 2";
        let (name, fields) = stat(line).unwrap();
        assert_eq!(name, "IO Task Pool (3)");
        assert_eq!(ticks(&fields), 200);
        assert_eq!(fields[19], "99999");
    }

    #[test]
    fn sampling_this_process() {
        let mut s = Sampler::new();
        // burn a little CPU so there is something to see
        let mut x = 0u64;
        let until = Instant::now() + std::time::Duration::from_millis(120);
        while Instant::now() < until {
            x = x.wrapping_mul(31).wrapping_add(7);
        }
        std::hint::black_box(x);
        let u = s.sample();
        assert!(u.rss_mb > 1.0 && u.thread_count >= 1 && u.cpu_count >= 1 && u.mem_total_mb > u.mem_used_mb);
        assert!(u.cpu_pct > 5.0, "saw {}% for a busy loop", u.cpu_pct);
        assert!(!u.allowed_cpus.is_empty());
        // no game client is started by this test
        assert!(u.clients.iter().all(|c| c.pid != std::process::id()));
    }
}
