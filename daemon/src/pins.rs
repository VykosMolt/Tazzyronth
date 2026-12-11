//! Pinned and unpinned manual games. A pinned game (started by `tazzyronth play`) runs under pasta,
//! whose process carries `MARKER` + the player in its arguments. Killing that pasta takes the game's
//! whole network away at once while the game itself keeps running, which is how an unpin cuts a live
//! pinned game before anything of it can leave from this machine's own address.
use std::path::Path;

use anyhow::{Result, ensure};

pub const MARKER: &str = "tazzyronth-play:";

/// The pasta processes carrying `player`'s pinned games.
fn pasta_of(player: &str) -> Vec<i32> {
    let mine = format!("{MARKER}{player}").to_lowercase();
    std::fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let pid: i32 = e.file_name().to_str()?.parse().ok()?;
            // pasta re-executes itself as passt.avx2 / pasta.avx2.
            let comm = std::fs::read_to_string(e.path().join("comm")).ok()?;
            if !comm.starts_with("pas") {
                return None;
            }
            let cmdline = std::fs::read(e.path().join("cmdline")).ok()?;
            cmdline.split(|b| *b == 0).any(|arg| String::from_utf8_lossy(arg).to_lowercase() == mine).then_some(pid)
        })
        .collect()
}

fn gone(pid: i32) -> bool {
    // A killed pasta that its parent has not reaped yet is a zombie: it holds no network.
    std::fs::read_to_string(format!("/proc/{pid}/stat")).map_or(true, |s| s.rsplit(") ").next().is_some_and(|rest| rest.starts_with('Z')))
}

/// Cut every live pinned game of `player`; returns how many. Fails if one could not be cut.
pub fn cut(player: &str) -> Result<usize> {
    let pids = pasta_of(player);
    for &pid in &pids {
        let rc = unsafe { libc::kill(pid, libc::SIGKILL) };
        ensure!(rc == 0 || gone(pid), "could not cut {player}'s game (pasta pid {pid}): {}", std::io::Error::last_os_error());
    }
    for _ in 0..50 {
        if pids.iter().all(|&p| gone(p)) {
            return Ok(pids.len());
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    anyhow::bail!("{player}'s game network (pasta) did not stop within a second")
}

/// Read-only look at the state database from `tazzyronth play`, which runs without the daemon:
/// whether any of `players` is unpinned, and a route's first-use pin. A database that cannot be
/// read counts as pinned with no first-use pin, so a game is never started unrouted by mistake.
pub struct State(Option<rusqlite::Connection>);

impl State {
    pub fn open(db: &Path) -> Self {
        Self(rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).ok())
    }

    pub fn unpinned(&self, players: &[&str]) -> bool {
        let Some(c) = &self.0 else { return false };
        players.iter().any(|p| c.query_row("SELECT 1 FROM unpinned WHERE player = ?1", [p], |_| Ok(())).is_ok())
    }

    pub fn route_pin(&self, route: &str) -> Option<String> {
        self.0.as_ref()?.query_row("SELECT pinned_egress FROM routes WHERE id = ?1", [route], |r| r.get(0)).ok().flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stand-in pasta: a copy of sh named "pasta", holding a marker argument like a pinned game's.
    #[test]
    fn unpin_cuts_only_that_players_pinned_games() {
        let dir = std::env::temp_dir().join(format!("tazzy-pins-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("pasta");
        std::fs::copy("/bin/sh", &fake).unwrap();
        // `read` is a builtin, so the shell itself waits (an external command could be exec'd in its place).
        let spawn = |player: &str| {
            let marker = format!("{MARKER}{player}");
            std::process::Command::new(&fake).args(["-c", "read x", &marker]).stdin(std::process::Stdio::piped()).spawn().unwrap()
        };
        let (mut mine, mut other) = (spawn("Alt_One"), spawn("Alt_Two"));
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert_eq!(cut("alt_one").unwrap(), 1, "matched case-insensitively");
        assert!(mine.wait().is_ok());
        assert!(other.try_wait().unwrap().is_none(), "another player's game is left alone");
        assert_eq!(cut("nobody").unwrap(), 0);
        other.kill().unwrap();
        other.wait().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unreadable_state_counts_as_pinned() {
        let s = State::open(Path::new("/nonexistent/tazzyronth.db"));
        assert!(!s.unpinned(&["anyone"]));
        assert!(s.route_pin("r1").is_none());
    }
}
