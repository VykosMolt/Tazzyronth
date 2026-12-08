//! ExploitPreventer and OpSec for a headless client, after Horizon Guard
//! (~/Games/Horizon/horizon-guard, the same two mods ported to Horizon).
//!
//! A worker has no resource-pack loader, no sign screen and no mods, so most of what
//! those mods block cannot happen here: a pushed pack is acknowledged and never
//! fetched, a transfer is ignored, a sign editor gets no answer. What is left is to
//! report a server that tries, with Guard's own rules for what counts.
use std::{
    collections::{HashMap, HashSet, VecDeque},
    net::IpAddr,
    time::Instant,
};

use azalea::{
    app::{App, Plugin, Update},
    ecs::prelude::{MessageReader, Query},
    packet::{
        config::ReceiveConfigPacketEvent,
        game::{ReceiveGamePacketEvent, ResourcePackEvent},
    },
    protocol::packets::{config::ClientboundConfigPacket, game::ClientboundGamePacket},
};

use crate::fleet::{self, State};

/// Java's `isAnyLocalAddress || isLoopbackAddress || isSiteLocalAddress ||
/// isLinkLocalAddress`, as both mods use it. An IPv4-mapped IPv6 address counts as
/// its IPv4 address.
pub fn is_local_ip(ip: IpAddr) -> bool {
    let ip = match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        v4 => v4,
    };
    match ip {
        IpAddr::V4(a) => a.is_unspecified() || a.is_loopback() || a.is_private() || a.is_link_local(),
        IpAddr::V6(a) => {
            let top = a.segments()[0] & 0xffc0;
            a.is_unspecified() || a.is_loopback() || top == 0xfe80 || top == 0xfec0
        }
    }
}

/// The host part of a URL, without brackets around an IPv6 address.
pub fn url_host(url: &str) -> Option<&str> {
    let rest = url.split_once("://")?.1;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = match host.strip_prefix('[') {
        Some(v6) => v6.split(']').next()?,
        None => host.split(':').next()?,
    };
    (!host.is_empty()).then_some(host)
}

/// Whether a host names this machine or its network. Names are judged as written:
/// looking one up would itself tell the server's DNS that someone asked.
pub fn is_local_host(host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    match host.parse::<IpAddr>() {
        Ok(ip) => is_local_ip(ip),
        Err(_) => host == "localhost" || [".localhost", ".local", ".lan", ".internal", ".home.arpa"].iter().any(|s| host.ends_with(s)),
    }
}

/// OpSec's TrackPack detector: many hashes behind few URLs within five seconds.
#[derive(Default)]
pub struct TrackPack {
    recent: VecDeque<u64>,
    hashes: HashSet<String>,
    urls: HashSet<String>,
    notified: bool,
}

const DETECTION_WINDOW_MS: u64 = 5000;
const FINGERPRINT_THRESHOLD: usize = 10;
const UNIQUE_HASH_THRESHOLD: usize = 3;
const HASHES_PER_URL_THRESHOLD: f64 = 3.0;
const MAX_RECENT_REQUESTS: usize = 100;
const MAX_UNIQUE_HASHES: usize = 50;

impl TrackPack {
    /// True the first time the pattern is seen on this connection.
    pub fn record(&mut self, url: &str, hash: &str, now_ms: u64) -> bool {
        while self.recent.front().is_some_and(|&at| now_ms.saturating_sub(at) > DETECTION_WINDOW_MS || self.recent.len() >= MAX_RECENT_REQUESTS) {
            self.recent.pop_front();
        }
        if self.recent.is_empty() {
            self.hashes.clear();
            self.urls.clear();
        }
        for (set, value) in [(&mut self.hashes, hash), (&mut self.urls, url)] {
            if !value.is_empty() {
                if set.len() >= MAX_UNIQUE_HASHES {
                    set.clear();
                }
                set.insert(value.to_owned());
            }
        }
        self.recent.push_back(now_ms);
        let count = self.recent.iter().filter(|&&at| now_ms.saturating_sub(at) < DETECTION_WINDOW_MS).count();
        let (hashes, urls) = (self.hashes.len(), self.urls.len().max(1));
        let fingerprinting = count >= FINGERPRINT_THRESHOLD && hashes >= UNIQUE_HASH_THRESHOLD && hashes as f64 / urls as f64 >= HASHES_PER_URL_THRESHOLD;
        fingerprinting && !std::mem::replace(&mut self.notified, true)
    }
}

/// What a server did to one worker, counted and reported by `fleet::guard_event`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    /// A resource pack was pushed. Acknowledged, never fetched.
    Pack,
    /// A pushed pack's address points at this machine or its network.
    LocalUrl,
    /// The pack pushes match the TrackPack fingerprinting pattern.
    TrackPack,
    /// The server asked the client to connect somewhere else. Ignored.
    Transfer,
    /// The server opened a sign editor, the way key-resolution probes start. Not answered.
    SignEditor,
    /// The server stored or asked for a cookie. Kept in memory for the connection only.
    Cookie,
}

impl Kind {
    pub const ALL: [Kind; 6] = [Kind::Pack, Kind::LocalUrl, Kind::TrackPack, Kind::Transfer, Kind::SignEditor, Kind::Cookie];

    pub fn name(self) -> &'static str {
        match self {
            Kind::Pack => "packs pushed",
            Kind::LocalUrl => "local pack addresses",
            Kind::TrackPack => "pack fingerprinting",
            Kind::Transfer => "transfer requests",
            Kind::SignEditor => "sign editor probes",
            Kind::Cookie => "cookie requests",
        }
    }

    /// The alert for it; None for what is only counted.
    pub fn alert(self) -> Option<&'static str> {
        match self {
            Kind::LocalUrl => Some("the server pushed a resource pack from a local address (not fetched)"),
            Kind::TrackPack => Some("resource pack fingerprinting pattern from the server (nothing was fetched)"),
            Kind::Transfer => Some("the server asked the client to connect elsewhere (ignored)"),
            // SmartSpawner opens one on every join; counted, not alerted (user, 2026-11-27).
            Kind::SignEditor | Kind::Pack | Kind::Cookie => None,
        }
    }
}

/// Per-worker counters and detector state.
#[derive(Default)]
pub struct GuardRt {
    pub counts: HashMap<Kind, u32>,
    pub track: TrackPack,
    pub alerted: HashMap<Kind, Instant>,
}

pub struct GuardPlugin;
impl Plugin for GuardPlugin {
    fn build(&self, app: &mut App) {
        app.add_systems(Update, watch_server);
    }
}

fn watch_server(
    mut packs: MessageReader<ResourcePackEvent>,
    mut game: MessageReader<ReceiveGamePacketEvent>,
    mut config: MessageReader<ReceiveConfigPacketEvent>,
    workers: Query<&State>,
) {
    let worker = |entity| workers.get(entity).ok().map(|s| s.worker.as_str());
    for p in packs.read() {
        if let Some(w) = worker(p.entity) {
            fleet::pack_pushed(w, &p.url, &p.hash);
        }
    }
    for e in game.read() {
        let Some(w) = worker(e.entity) else { continue };
        match e.packet.as_ref() {
            ClientboundGamePacket::Transfer(t) => fleet::guard_event(w, Kind::Transfer, &format!("{}:{}", t.host, t.port)),
            ClientboundGamePacket::OpenSignEditor(_) => fleet::guard_event(w, Kind::SignEditor, ""),
            ClientboundGamePacket::StoreCookie(_) | ClientboundGamePacket::CookieRequest(_) => fleet::guard_event(w, Kind::Cookie, ""),
            _ => {}
        }
    }
    for e in config.read() {
        let Some(w) = worker(e.entity) else { continue };
        match e.packet.as_ref() {
            ClientboundConfigPacket::Transfer(t) => fleet::guard_event(w, Kind::Transfer, &format!("{}:{}", t.host, t.port)),
            ClientboundConfigPacket::StoreCookie(_) | ClientboundConfigPacket::CookieRequest(_) => fleet::guard_event(w, Kind::Cookie, ""),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_addresses_as_java_classifies_them() {
        for local in ["127.0.0.1", "0.0.0.0", "10.1.2.3", "172.16.0.1", "172.31.255.255", "192.168.1.1", "169.254.10.10", "::1", "::", "fe80::1", "fec0::1", "::ffff:192.168.0.5"] {
            assert!(is_local_ip(local.parse().unwrap()), "{local}");
        }
        for public in ["8.8.8.8", "172.32.0.1", "198.51.100.7", "2a02:6ea0::1", "::ffff:8.8.8.8", "100.64.0.1"] {
            assert!(!is_local_ip(public.parse().unwrap()), "{public}");
        }
    }

    #[test]
    fn hosts_from_urls() {
        assert_eq!(url_host("http://192.168.1.1:8080/pack.zip"), Some("192.168.1.1"));
        assert_eq!(url_host("https://user:pw@cdn.example.com/p?x=1"), Some("cdn.example.com"));
        assert_eq!(url_host("http://[fe80::1]:80/"), Some("fe80::1"));
        assert_eq!(url_host("http://localhost"), Some("localhost"));
        assert_eq!(url_host("not a url"), None);
        assert!(is_local_host("localhost") && is_local_host("router.lan") && is_local_host("NAS.local.") && is_local_host("192.168.0.1") && is_local_host("fe80::1"));
        assert!(!is_local_host("cdn.example.com") && !is_local_host("8.8.8.8") && !is_local_host("localhost.example.com"));
    }

    #[test]
    fn trackpack_needs_many_hashes_behind_few_urls_in_five_seconds() {
        // ten pushes, one URL, a new hash each time: the pattern
        let mut t = TrackPack::default();
        let hits: Vec<bool> = (0..12).map(|i| t.record("http://x/p", &format!("h{i}"), 1000 + i * 100)).collect();
        assert_eq!(hits.iter().filter(|h| **h).count(), 1, "reported once");
        assert!(hits[9], "on the tenth push");
        // the same ten pushes with one hash: an ordinary pack
        let mut t = TrackPack::default();
        assert!(!(0..12).any(|i| t.record("http://x/p", "same", 1000 + i * 100)));
        // many hashes but each behind its own URL: not the pattern
        let mut t = TrackPack::default();
        assert!(!(0..12).any(|i| t.record(&format!("http://x/{i}"), &format!("h{i}"), 1000 + i * 100)));
        // spread over a minute: not the pattern
        let mut t = TrackPack::default();
        assert!(!(0..12).any(|i| t.record("http://x/p", &format!("h{i}"), i * 6000)));
    }
}
