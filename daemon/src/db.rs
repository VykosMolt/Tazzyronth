use std::{
    collections::HashSet,
    fmt,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    path::Path,
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

use crate::{config::{Config, Farm}, menu::Fingerprint};

pub fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

pub fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// The typed records kept in the audit log. Heartbeat and ReportState are answered live.
#[derive(Serialize, Debug, Clone)]
#[serde(tag = "type")]
pub enum Msg<'a> {
    // controller -> worker
    Start,
    Pause,
    Disconnect { reason: &'a str },
    OpenSpawner { farm: &'a str },
    InspectMenu { farm: &'a str, learn: bool },
    ExecuteMenuAction { farm: &'a str, action: &'a str, step: usize, slot: usize },
    // worker -> controller
    ConnectionChanged { connected: bool, reason: &'a str },
    EntityObserved { player: &'a str, uuid: &'a str, level: &'a str, distance: f64, closing: Option<f64> },
    MenuSnapshot { farm: &'a str, step: usize, kind: &'a str, title: &'a str, items: usize },
    ActionResult {
        farm: &'a str,
        action: &'a str,
        outcome: &'a str,
        gauge_before: Option<f64>,
        gauge_after: Option<f64>,
        proceeds: Option<f64>,
        amount_basis: Option<&'a str>,
    },
    GameCommand { line: &'a str },
    MoneyReceipt { kind: &'a str, text: &'a str, amount: Option<f64>, tax: Option<f64> },
    BalanceChanged { before: &'a str, after: &'a str },
    Error { detail: &'a str },
    // operator and system
    Started { version: &'a str },
    Command { line: &'a str },
    Alert { level: &'a str, title: &'a str },
    RouteChecked { route: &'a str, ok: bool, detail: &'a str },
    GuardEvent { kind: &'a str, detail: &'a str },
    TokenRefresh { ok: bool },
    Stopped,
    Takeover { seconds: f64, launched: &'a str },
    Release { forced: bool },
    Task { task: &'a str, event: &'a str, detail: &'a str },
}

// Append only; user_version counts how many have run.
const MIGRATIONS: &[&str] = &["
    CREATE TABLE accounts(
        id TEXT PRIMARY KEY,
        controller TEXT NOT NULL DEFAULT 'worker' CHECK(controller IN ('worker','manual')),
        updated_at INTEGER NOT NULL);
    CREATE TABLE routes(
        id TEXT PRIMARY KEY,
        pinned_egress TEXT,
        seen_egress TEXT,
        ok INTEGER,
        checked_at INTEGER);
    CREATE TABLE workers(
        id TEXT PRIMARY KEY,
        account_id TEXT NOT NULL REFERENCES accounts(id),
        route_id TEXT NOT NULL REFERENCES routes(id),
        mode TEXT NOT NULL DEFAULT 'active' CHECK(mode IN ('active','paused')),
        updated_at INTEGER NOT NULL);
    CREATE UNIQUE INDEX one_worker_per_account ON workers(account_id);
    CREATE TABLE farms(
        id TEXT PRIMARY KEY,
        worker_id TEXT NOT NULL REFERENCES workers(id),
        state TEXT NOT NULL DEFAULT 'WAITING',
        next_due_at INTEGER NOT NULL,
        last_confirmed_at INTEGER,
        retry_at INTEGER NOT NULL DEFAULT 0,
        retries INTEGER NOT NULL DEFAULT 0,
        reason TEXT);
    CREATE TABLE fingerprints(
        farm_id TEXT NOT NULL,
        step INTEGER NOT NULL,
        fingerprint TEXT NOT NULL,
        fixtures INTEGER NOT NULL,
        updated_at INTEGER NOT NULL,
        PRIMARY KEY(farm_id, step));
    CREATE TABLE collection_attempts(
        id INTEGER PRIMARY KEY,
        farm_id TEXT NOT NULL,
        correlation_id TEXT NOT NULL,
        started_at INTEGER NOT NULL,
        finished_at INTEGER,
        state TEXT NOT NULL,
        gauge_before REAL NOT NULL,
        gauge_after REAL,
        detail TEXT);
    CREATE UNIQUE INDEX one_open_attempt ON collection_attempts(farm_id) WHERE finished_at IS NULL;
    CREATE TABLE player_observations(
        id INTEGER PRIMARY KEY,
        at INTEGER NOT NULL,
        worker_id TEXT NOT NULL,
        player_uuid TEXT NOT NULL,
        player_name TEXT,
        dimension TEXT,
        distance REAL NOT NULL,
        horizontal REAL NOT NULL,
        closing REAL,
        level TEXT NOT NULL);
    CREATE INDEX player_observations_at ON player_observations(at);
    CREATE TABLE incidents(
        id INTEGER PRIMARY KEY,
        key TEXT NOT NULL,
        level TEXT NOT NULL,
        opened_at INTEGER NOT NULL,
        closed_at INTEGER,
        detail TEXT NOT NULL);
    CREATE UNIQUE INDEX one_open_incident ON incidents(key) WHERE closed_at IS NULL;
    CREATE TABLE takeovers(
        id INTEGER PRIMARY KEY,
        worker_id TEXT NOT NULL,
        account_id TEXT NOT NULL,
        started_at INTEGER NOT NULL,
        released_at INTEGER,
        forced INTEGER);
    CREATE TABLE audit_events(
        id INTEGER PRIMARY KEY,
        uuid TEXT NOT NULL UNIQUE,
        at INTEGER NOT NULL,
        worker_id TEXT,
        correlation_id TEXT,
        type TEXT NOT NULL,
        body TEXT NOT NULL);
", "
    CREATE TABLE egress_history(
        egress TEXT PRIMARY KEY,
        account_id TEXT NOT NULL,
        first_seen INTEGER NOT NULL,
        last_seen INTEGER NOT NULL);
", "
    ALTER TABLE player_observations ADD COLUMN vertical REAL;
", "
    ALTER TABLE accounts ADD COLUMN balance REAL;
    ALTER TABLE accounts ADD COLUMN balance_text TEXT;
    ALTER TABLE accounts ADD COLUMN balance_at INTEGER;
", "
    ALTER TABLE takeovers ADD COLUMN route_id TEXT;
    ALTER TABLE takeovers ADD COLUMN egress TEXT;
", "
    ALTER TABLE collection_attempts ADD COLUMN quoted_proceeds REAL;
    ALTER TABLE collection_attempts ADD COLUMN reported_proceeds REAL;
    ALTER TABLE collection_attempts ADD COLUMN final_click INTEGER;
    CREATE INDEX activity_by_id ON audit_events(id)
        WHERE type IN ('Command','GameCommand','MoneyReceipt','BalanceChanged','ActionResult');
", "
    CREATE TABLE managed_routes(
        id TEXT PRIMARY KEY,
        label TEXT NOT NULL DEFAULT '',
        proxy_enc BLOB,
        proxy_redacted TEXT NOT NULL DEFAULT 'host route',
        check_cmd_json TEXT NOT NULL DEFAULT '[]',
        check_urls_json TEXT NOT NULL DEFAULT '[]',
        auto_check INTEGER NOT NULL DEFAULT 1,
        expect TEXT,
        expect_fallback TEXT,
        allow_any_client_ip INTEGER NOT NULL DEFAULT 0,
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL);
    CREATE TABLE vault_accounts(
        id TEXT PRIMARY KEY,
        kind TEXT NOT NULL CHECK(kind IN ('microsoft','prism','session','cracked','generated','altening')),
        username TEXT NOT NULL,
        player_uuid TEXT NOT NULL,
        label TEXT NOT NULL DEFAULT '',
        secret_enc BLOB,
        route_id TEXT,
        pin_mode TEXT NOT NULL DEFAULT 'off' CHECK(pin_mode IN ('off','proxy','strict_pin')),
        pinned_egress TEXT,
        last_checked_at INTEGER,
        last_status TEXT NOT NULL DEFAULT 'unchecked',
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL);
    CREATE INDEX vault_accounts_username ON vault_accounts(username);
", "
    CREATE TABLE multi_profiles(
        id TEXT PRIMARY KEY,
        name TEXT NOT NULL,
        server TEXT NOT NULL DEFAULT '',
        account_ids_json TEXT NOT NULL DEFAULT '[]',
        proxy_mode TEXT NOT NULL DEFAULT 'account_pin',
        manual_route_id TEXT,
        pacing_preset TEXT NOT NULL DEFAULT 'balanced',
        connect_delay_ms INTEGER NOT NULL DEFAULT 3000,
        max_concurrent INTEGER NOT NULL DEFAULT 2,
        auto_reconnect INTEGER NOT NULL DEFAULT 1,
        auto_login_enabled INTEGER NOT NULL DEFAULT 0,
        auto_login_password_enc BLOB,
        auto_accept_json TEXT NOT NULL DEFAULT '{}',
        packet_policy_json TEXT NOT NULL DEFAULT '{}',
        quick_actions_json TEXT NOT NULL DEFAULT '[]',
        captcha_enabled INTEGER NOT NULL DEFAULT 0,
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL);
", "
    CREATE TABLE managed_tasks(
        id TEXT PRIMARY KEY,
        commands_json TEXT NOT NULL DEFAULT '[]',
        order_mode TEXT NOT NULL DEFAULT 'in-turn' CHECK(order_mode IN ('in-turn','random')),
        round_secs REAL NOT NULL DEFAULT 20.0,
        settle_secs REAL NOT NULL DEFAULT 6.0,
        until_entities_json TEXT NOT NULL DEFAULT '[]',
        until_chat_json TEXT NOT NULL DEFAULT '[]',
        max_rounds INTEGER NOT NULL DEFAULT 0,
        player_alerts INTEGER NOT NULL DEFAULT 0,
        updated_at INTEGER NOT NULL);
", "
    ALTER TABLE vault_accounts ADD COLUMN balance REAL;
    ALTER TABLE vault_accounts ADD COLUMN balance_text TEXT;
", "
    ALTER TABLE accounts ADD COLUMN player_uuid TEXT;
", "
    CREATE TABLE vault_accounts_new(
        id TEXT PRIMARY KEY,
        kind TEXT NOT NULL CHECK(kind IN ('microsoft','prism','modrinth','session','cracked','generated','altening')),
        username TEXT NOT NULL,
        player_uuid TEXT NOT NULL,
        label TEXT NOT NULL DEFAULT '',
        secret_enc BLOB,
        route_id TEXT,
        pin_mode TEXT NOT NULL DEFAULT 'off' CHECK(pin_mode IN ('off','proxy','strict_pin')),
        pinned_egress TEXT,
        last_checked_at INTEGER,
        last_status TEXT NOT NULL DEFAULT 'unchecked',
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL,
        balance REAL,
        balance_text TEXT);
    INSERT INTO vault_accounts_new(id, kind, username, player_uuid, label, secret_enc, route_id, pin_mode,
                                   pinned_egress, last_checked_at, last_status, created_at, updated_at, balance, balance_text)
    SELECT id, kind, username, player_uuid, label, secret_enc, route_id, pin_mode,
           pinned_egress, last_checked_at, last_status, created_at, updated_at, balance, balance_text
    FROM vault_accounts;
    DROP TABLE vault_accounts;
    ALTER TABLE vault_accounts_new RENAME TO vault_accounts;
    CREATE INDEX vault_accounts_username ON vault_accounts(username);
"];

pub struct Db(Mutex<Connection>);

pub struct ActivityRow {
    pub id: i64,
    pub at_ms: i64,
    pub worker: Option<String>,
    pub kind: String,
    pub body: String,
}

#[derive(Debug, Clone)]
pub struct FarmRow {
    pub state: String,
    pub next_due_at: i64,
    pub last_confirmed_at: Option<i64>,
    pub retry_at: i64,
    pub retries: u32,
    pub reason: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ManagedRouteRow {
    pub id: String,
    pub label: String,
    pub proxy_enc: Option<Vec<u8>>,
    pub proxy_redacted: String,
    pub check_cmd: Vec<String>,
    pub check_urls: Vec<String>,
    pub auto_check: bool,
    pub expect: Option<String>,
    pub expect_fallback: Option<String>,
    pub allow_any_client_ip: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone)]
pub struct VaultAccountRow {
    pub id: String,
    pub kind: String,
    pub username: String,
    pub player_uuid: String,
    pub label: String,
    pub secret_enc: Option<Vec<u8>>,
    pub route_id: Option<String>,
    pub pin_mode: String,
    pub pinned_egress: Option<String>,
    pub last_checked_at: Option<i64>,
    pub last_status: String,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone)]
pub struct MultiProfileRow {
    pub id: String,
    pub name: String,
    pub server: String,
    pub account_ids: Vec<String>,
    pub proxy_mode: String,
    pub manual_route_id: Option<String>,
    pub pacing_preset: String,
    pub connect_delay_ms: i64,
    pub max_concurrent: i64,
    pub auto_reconnect: bool,
    pub auto_login_enabled: bool,
    pub auto_login_password_enc: Option<Vec<u8>>,
    pub auto_accept_json: String,
    pub packet_policy_json: String,
    pub quick_actions_json: String,
    pub captcha_enabled: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone)]
pub struct ManagedTaskRow {
    pub id: String,
    pub commands: Vec<String>,
    pub order_mode: String,
    pub round_secs: f64,
    pub settle_secs: f64,
    pub until_entities: Vec<String>,
    pub until_chat: Vec<String>,
    pub max_rounds: u64,
    pub player_alerts: bool,
    #[allow(dead_code)]
    pub updated_at: i64,
}

/// One row for player_observations.
pub struct Observation<'a> {
    pub worker: &'a str,
    pub uuid: &'a str,
    pub name: Option<&'a str>,
    pub dimension: &'a str,
    pub distance: f64,
    pub horizontal: f64,
    /// Positive when the player is above the worker.
    pub vertical: f64,
    pub closing: Option<f64>,
    pub level: &'a str,
}

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(meta) = std::fs::metadata(path)
                && meta.permissions().mode() & 0o077 != 0
            {
                let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
            }
        }
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let done = conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))? as usize;
        for (i, sql) in MIGRATIONS.iter().enumerate().skip(done) {
            conn.execute_batch(&format!("BEGIN; {sql}; PRAGMA user_version = {}; COMMIT;", i + 1))?;
        }
        let db = Self(Mutex::new(conn));
        db.migrate_legacy_egress_owners();
        Ok(db)
    }

    fn with<T>(&self, f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> T {
        // A failed write to the state database is not recoverable; stop rather than run blind.
        f(&self.0.lock().unwrap()).expect("database error")
    }

    /// Mirror the config. New workers start active; new farms are due immediately.
    /// Worker rows are rebuilt, keeping each one's mode, so a renamed worker or accounts
    /// swapped between workers cannot collide with what was there before.
    pub fn sync(&self, cfg: &Config) {
        let now = now_ms();
        self.with(|c| {
            let tx = write_tx(c)?;
            tx.pragma_update(None, "defer_foreign_keys", "ON")?;
            let modes: std::collections::HashMap<String, String> =
                tx.prepare("SELECT id, mode FROM workers")?.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
            tx.execute("DELETE FROM workers", [])?;
            for r in &cfg.routes {
                tx.execute("INSERT OR IGNORE INTO routes(id) VALUES(?1)", [&r.id])?;
            }
            for w in &cfg.workers {
                tx.execute("INSERT OR IGNORE INTO accounts(id, updated_at) VALUES(?1, ?2)", params![w.account, now])?;
                let mode = modes.get(&w.id).map_or("active", String::as_str);
                tx.execute("INSERT INTO workers(id, account_id, route_id, mode, updated_at) VALUES(?1, ?2, ?3, ?4, ?5)", params![w.id, w.account, w.route, mode, now])?;
            }
            let known: Vec<String> = tx.prepare("SELECT id FROM farms")?.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
            for gone in known.iter().filter(|id| !cfg.farms.iter().any(|f| &f.id == *id)) {
                tx.execute("DELETE FROM farms WHERE id = ?1", [gone])?;
            }
            for f in &cfg.farms {
                tx.execute(
                    "INSERT INTO farms(id, worker_id, next_due_at) VALUES(?1, ?2, ?3)
                     ON CONFLICT(id) DO UPDATE SET worker_id = ?2",
                    params![f.id, f.worker, now],
                )?;
            }
            tx.commit()
        })
    }

    /// "manual" while the account is reserved for the human, else the worker's own mode.
    pub fn worker_mode(&self, id: &str) -> String {
        self.with(|c| {
            c.query_row(
                "SELECT CASE WHEN a.controller = 'manual' THEN 'manual' ELSE w.mode END
                 FROM workers w JOIN accounts a ON a.id = w.account_id WHERE w.id = ?1",
                [id],
                |r| r.get(0),
            )
        })
    }

    /// One statement moves the account lease, so the account never has two controllers.
    pub fn set_worker_mode(&self, id: &str, mode: &str) {
        let now = now_ms();
        self.with(|c| {
            let controller = if mode == "manual" { "manual" } else { "worker" };
            c.execute(
                "UPDATE accounts SET controller = ?2, updated_at = ?3 WHERE id = (SELECT account_id FROM workers WHERE id = ?1)",
                params![id, controller, now],
            )?;
            if mode != "manual" {
                c.execute("UPDATE workers SET mode = ?2, updated_at = ?3 WHERE id = ?1", params![id, mode, now])?;
            }
            Ok(())
        })
    }

    /// End a manual reservation. Returns the mode the worker had before it ("active" or "paused").
    pub fn release_account(&self, id: &str) -> String {
        self.with(|c| {
            c.execute(
                "UPDATE accounts SET controller = 'worker', updated_at = ?2 WHERE id = (SELECT account_id FROM workers WHERE id = ?1)",
                params![id, now_ms()],
            )?;
            c.query_row("SELECT mode FROM workers WHERE id = ?1", [id], |r| r.get(0))
        })
    }

    /// Persisted Mojang player UUID (compact lowercase 32-hex) for static `accounts` rows,
    /// so restarts / failed token refreshes keep the canonical `uuid:<32-hex>` egress owner key.
    pub fn account_uuid(&self, account_id: &str) -> Option<String> {
        self.with(|c| {
            c.query_row("SELECT player_uuid FROM accounts WHERE id = ?1", [account_id], |r| {
                r.get::<_, Option<String>>(0)
            })
            .optional()
        })
        .flatten()
        .filter(|s| !s.is_empty())
    }

    pub fn set_account_uuid(&self, account_id: &str, player_uuid: &str) {
        let compact: String = player_uuid.chars().filter(|c| *c != '-').collect::<String>().to_ascii_lowercase();
        if compact.len() != 32 || !compact.bytes().all(|b| b.is_ascii_hexdigit()) {
            return;
        }
        let now = now_ms();
        self.with(|c| {
            c.execute(
                "INSERT INTO accounts(id, player_uuid, updated_at) VALUES(?1, ?2, ?3)
                 ON CONFLICT(id) DO UPDATE SET player_uuid = ?2, updated_at = ?3",
                params![account_id, compact, now],
            )
        });
    }

    /// Last-seen balance for a worker's account, persisted across restarts/offline periods.
    pub fn account_balance(&self, worker_id: &str) -> Option<(f64, String)> {
        self.with(|c| {
            c.query_row(
                "SELECT a.balance, a.balance_text FROM workers w JOIN accounts a ON a.id = w.account_id WHERE w.id = ?1",
                [worker_id],
                |r| Ok((r.get::<_, Option<f64>>(0)?, r.get::<_, Option<String>>(1)?)),
            )
            .optional()
        })
        .and_then(|(v, t)| Some((v?, t?)))
    }

    pub fn set_account_balance(&self, worker_id: &str, value: f64, text: &str) {
        if !value.is_finite() {
            return;
        }
        self.with(|c| {
            let tx = write_tx(c)?;
            let before = tx.query_row(
                "SELECT a.balance, a.balance_text FROM workers w JOIN accounts a ON a.id = w.account_id WHERE w.id = ?1",
                [worker_id],
                |r| Ok((r.get::<_, Option<f64>>(0)?, r.get::<_, Option<String>>(1)?)),
            ).optional()?;
            let now = now_ms();
            tx.execute(
                "UPDATE accounts SET balance = ?2, balance_text = ?3, balance_at = ?4 WHERE id = (SELECT account_id FROM workers WHERE id = ?1)",
                params![worker_id, value, text, now],
            )?;
            if let Some((Some(old), Some(before))) = before
                && old != value
            {
                insert_audit(&tx, now, Some(worker_id), None, &Msg::BalanceChanged { before: &before, after: text })?;
            }
            tx.commit()
        });
    }

    /// "Started" if the daemon's last run never logged its stop.
    pub fn last_lifecycle(&self) -> Option<String> {
        self.with(|c| c.query_row("SELECT type FROM audit_events WHERE type IN ('Started', 'Stopped') ORDER BY id DESC LIMIT 1", [], |r| r.get(0)).optional())
    }

    pub fn farm(&self, id: &str) -> FarmRow {
        self.with(|c| {
            c.query_row(
                "SELECT state, next_due_at, last_confirmed_at, retry_at, retries, reason FROM farms WHERE id = ?1",
                [id],
                |r| {
                    Ok(FarmRow {
                        state: r.get(0)?,
                        next_due_at: r.get(1)?,
                        last_confirmed_at: r.get(2)?,
                        retry_at: r.get(3)?,
                        retries: r.get(4)?,
                        reason: r.get(5)?,
                    })
                },
            )
        })
    }

    pub fn set_farm_state(&self, id: &str, state: &str) {
        self.with(|c| c.execute("UPDATE farms SET state = ?2 WHERE id = ?1", params![id, state]));
    }

    /// Nothing was there to sell: check again an interval from now, without recording a sale.
    pub fn farm_skipped(&self, id: &str, interval_ms: i64) {
        self.with(|c| {
            c.execute(
                "UPDATE farms SET state = 'WAITING', next_due_at = ?2, retries = 0, retry_at = 0, reason = 'nothing to sell' WHERE id = ?1",
                params![id, now_ms() + interval_ms],
            )
        });
    }

    /// Returns the new retry count. Leaves next_due_at alone.
    pub fn farm_failed(&self, id: &str, state: &str, reason: &str, retry_at: i64, count: bool) -> u32 {
        self.with(|c| {
            c.execute(
                "UPDATE farms SET state = ?2, reason = ?3, retry_at = ?4, retries = retries + ?5 WHERE id = ?1",
                params![id, state, reason, retry_at, count as u32],
            )?;
            c.query_row("SELECT retries FROM farms WHERE id = ?1", [id], |r| r.get(0))
        })
    }

    /// Operator cleared the problem: back on the normal schedule.
    pub fn farm_reset(&self, id: &str, due_now: bool) {
        self.with(|c| {
            c.execute(
                "UPDATE farms SET state = 'WAITING', retries = 0, retry_at = 0, reason = NULL,
                 next_due_at = CASE WHEN ?2 THEN ?3 ELSE next_due_at END WHERE id = ?1",
                params![id, due_now, now_ms()],
            )
        });
    }

    /// Schedule a farm to run at `due_at` (epoch ms), clearing any prior failure/operator stop.
    pub fn farm_schedule(&self, id: &str, due_at: i64) {
        self.with(|c| {
            c.execute(
                "UPDATE farms SET state = 'WAITING', retries = 0, retry_at = 0, reason = NULL, next_due_at = ?2 WHERE id = ?1",
                params![id, due_at],
            )
        });
    }

    pub fn fingerprint(&self, farm: &str, step: usize) -> Option<(Fingerprint, u32)> {
        self.with(|c| {
            c.query_row("SELECT fingerprint, fixtures FROM fingerprints WHERE farm_id = ?1 AND step = ?2", params![farm, step as i64], |r| {
                Ok((r.get::<_, String>(0)?, r.get(1)?))
            })
            .optional()
        })
        .map(|(json, n)| (serde_json::from_str(&json).expect("stored fingerprint"), n))
    }

    pub fn set_fingerprint(&self, farm: &str, step: usize, fp: &Fingerprint, fixtures: u32) {
        let json = serde_json::to_string(fp).expect("fingerprint json");
        self.with(|c| {
            c.execute(
                "INSERT OR REPLACE INTO fingerprints(farm_id, step, fingerprint, fixtures, updated_at) VALUES(?1, ?2, ?3, ?4, ?5)",
                params![farm, step as i64, json, fixtures, now_ms()],
            )
        });
    }

    /// (id, gauge before, started at) of the attempt whose outcome is not known yet.
    /// Old attempts have no final-click marker and keep the original reconciliation behavior.
    pub fn open_attempt(&self, farm: &str) -> Option<(i64, f64, bool)> {
        self.with(|c| {
            c.query_row("SELECT id, gauge_before, final_click IS NOT 0 FROM collection_attempts WHERE farm_id = ?1 AND finished_at IS NULL", [farm], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .optional()
        })
    }

    pub fn begin_attempt(&self, farm: &str, corr: &str, gauge_before: f64) -> i64 {
        self.with(|c| {
            c.execute(
                "INSERT INTO collection_attempts(farm_id, correlation_id, started_at, state, gauge_before, final_click) VALUES(?1, ?2, ?3, 'RUNNING', ?4, 0)",
                params![farm, corr, now_ms(), gauge_before],
            )?;
            Ok(c.last_insert_rowid())
        })
    }

    pub fn finish_attempt(&self, id: i64, state: &str, gauge_after: Option<f64>, detail: &str) {
        self.with(|c| {
            c.execute(
                "UPDATE collection_attempts SET finished_at = ?2, state = ?3, gauge_after = ?4, detail = ?5 WHERE id = ?1",
                params![id, now_ms(), state, gauge_after, detail],
            )
        });
    }

    pub fn record_final_click(&self, attempt: i64, quote: Option<f64>) {
        self.with(|c| c.execute(
            "UPDATE collection_attempts SET final_click = 1, quoted_proceeds = COALESCE(?2, quoted_proceeds) WHERE id = ?1 AND finished_at IS NULL",
            params![attempt, quote],
        ));
    }

    pub fn report_sale(&self, attempt: i64, amount: f64) {
        self.with(|c| c.execute(
            "UPDATE collection_attempts SET reported_proceeds = ?2 WHERE id = ?1 AND finished_at IS NULL AND reported_proceeds IS NULL",
            params![attempt, amount],
        ));
    }

    /// Keep a verified sale with its original attempt, including after an interruption.
    pub fn finish_sale(&self, id: i64, farm: &Farm, before: f64, after: f64, reconciled: bool) {
        self.with(|c| {
            let tx = write_tx(c)?;
            let now = now_ms();
            let detail = if reconciled { "reconciled: the action had gone through" } else { "" };
            let updated = tx.execute(
                "UPDATE collection_attempts SET finished_at = ?2, state = 'SUCCEEDED', gauge_after = ?3, detail = ?4
                 WHERE id = ?1 AND finished_at IS NULL",
                params![id, now, after, detail],
            )?;
            if updated != 0 {
                let (corr, began, quote, receipt): (String, i64, Option<f64>, Option<f64>) = tx.query_row(
                    "SELECT correlation_id, started_at, quoted_proceeds, reported_proceeds FROM collection_attempts WHERE id = ?1",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )?;
                let (proceeds, amount_basis) = match (receipt, quote) {
                    (Some(amount), _) => (Some(amount), Some("reported")),
                    (None, Some(amount)) => (Some(amount), Some("quoted")),
                    (None, None) => (None, None),
                };
                let outcome = if reconciled { "RECONCILED" } else { "SUCCEEDED" };
                let sold_at = if reconciled { began } else { now };
                tx.execute(
                    "UPDATE farms SET state = 'WAITING', last_confirmed_at = ?2, next_due_at = ?3, retries = 0, retry_at = 0, reason = NULL WHERE id = ?1",
                    params![farm.id, sold_at, sold_at + farm.interval_ms()],
                )?;
                insert_audit(&tx, sold_at, Some(&farm.worker), Some(&corr), &Msg::ActionResult {
                    farm: &farm.id, action: &farm.action, outcome, gauge_before: Some(before), gauge_after: Some(after), proceeds, amount_basis,
                })?;
            }
            tx.commit()
        });
    }

    /// True if this opened a new incident (false: one was already open).
    pub fn open_incident(&self, key: &str, level: &str, detail: &str) -> bool {
        self.with(|c| {
            let n = c.execute(
                "INSERT OR IGNORE INTO incidents(key, level, opened_at, detail) VALUES(?1, ?2, ?3, ?4)",
                params![key, level, now_ms(), detail],
            )?;
            if n == 0 {
                c.execute("UPDATE incidents SET level = ?2, detail = ?3 WHERE key = ?1 AND closed_at IS NULL", params![key, level, detail])?;
            }
            Ok(n == 1)
        })
    }

    /// True if an open incident was closed.
    pub fn close_incident(&self, key: &str) -> bool {
        self.with(|c| c.execute("UPDATE incidents SET closed_at = ?2 WHERE key = ?1 AND closed_at IS NULL", params![key, now_ms()])) == 1
    }

    /// (key, level, opened_at, detail)
    pub fn open_incidents(&self) -> Vec<(String, String, i64, String)> {
        self.with(|c| {
            c.prepare("SELECT key, level, opened_at, detail FROM incidents WHERE closed_at IS NULL ORDER BY opened_at")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                .collect()
        })
    }

    /// The egress this route is expected to keep, once one has been seen.
    pub fn pinned_egress(&self, route: &str) -> Option<String> {
        self.with(|c| c.query_row("SELECT pinned_egress FROM routes WHERE id = ?1", [route], |r| r.get::<_, Option<String>>(0)).optional())
            .flatten()
    }

    pub fn pin_egress(&self, route: &str, egress: Option<&str>) {
        self.with(|c| c.execute("UPDATE routes SET pinned_egress = ?2 WHERE id = ?1", params![route, egress]));
    }

    /// The account an egress address belongs to: the first that ever used it.
    #[cfg(test)]
    pub fn egress_owner(&self, egress: &str) -> Option<String> {
        self.with(|c| c.query_row("SELECT account_id FROM egress_history WHERE egress = ?1", [egress], |r| r.get(0)).optional())
    }

    /// Record that `account` leaves through `egress`. Never moves an address to another account.
    #[cfg(test)]
    pub fn claim_egress(&self, egress: &str, account: &str) {
        let now = now_ms();
        self.with(|c| {
            c.execute(
                "INSERT INTO egress_history(egress, account_id, first_seen, last_seen) VALUES(?1, ?2, ?3, ?3)
                 ON CONFLICT(egress) DO UPDATE SET last_seen = ?3 WHERE account_id = ?2",
                params![egress, account, now],
            )
        });
    }

    /// Read-only check whether `egress` (or its IPv4/IPv6 network prefix) conflicts with another account.
    pub fn check_egress_conflict(&self, egress: &str, account: &str, v4_prefix: u8, v6_prefix: u8) -> std::result::Result<(), EgressConflict> {
        self.with(|c| {
            let mut stmt = c.prepare("SELECT egress, account_id FROM egress_history")?;
            let rows: Vec<(String, String)> = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            if let Some(conflict) = check_egress_conflict_rows(&rows, egress, account, v4_prefix, v6_prefix) {
                return Ok(Err(conflict));
            }
            Ok(Ok(()))
        })
    }

    /// Atomically verify that neither `egress` nor any of its IPv4/IPv6 network prefixes
    /// belong to another account, and record ownership for `account` if free.
    pub fn claim_egress_checked(&self, egress: &str, account: &str, v4_prefix: u8, v6_prefix: u8) -> std::result::Result<(), EgressConflict> {
        let now = now_ms();
        self.with(|c| {
            let tx = write_tx(c)?;
            let rows: Vec<(String, String)> = tx
                .prepare("SELECT egress, account_id FROM egress_history")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            if let Some(conflict) = check_egress_conflict_rows(&rows, egress, account, v4_prefix, v6_prefix) {
                return Ok(Err(conflict));
            }
            tx.execute(
                "INSERT INTO egress_history(egress, account_id, first_seen, last_seen) VALUES(?1, ?2, ?3, ?3)
                 ON CONFLICT(egress) DO UPDATE SET last_seen = ?3 WHERE account_id = ?2",
                params![egress, account, now],
            )?;
            tx.commit()?;
            Ok(Ok(()))
        })
    }

    /// Atomically re-attribute `egress_history` rows from `old_owner` to `new_owner`
    /// (e.g. when canonicalizing legacy `prism:<uuid>`, `offline:<name>`, or unloaded `microsoft:<email>` keys).
    pub fn migrate_egress_owner(&self, old_owner: &str, new_owner: &str) -> usize {
        if old_owner.is_empty() || new_owner.is_empty() || old_owner == new_owner {
            return 0;
        }
        self.with(|c| {
            let tx = write_tx(c)?;
            let changed = tx.execute(
                "UPDATE egress_history SET account_id = ?2 WHERE account_id = ?1",
                params![old_owner, new_owner],
            )?;
            tx.commit()?;
            Ok(changed)
        })
    }

    /// Upgrade any legacy `prism:<32-hex>` and `offline:<name>` rows in `egress_history`
    /// to canonical `uuid:<32-hex>` owners so upgraded databases never self-collide.
    pub fn migrate_legacy_egress_owners(&self) -> usize {
        self.with(|c| {
            let tx = write_tx(c)?;
            let owners: Vec<String> = tx
                .prepare("SELECT DISTINCT account_id FROM egress_history WHERE account_id LIKE 'prism:%' OR account_id LIKE 'offline:%'")?
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            let mut total = 0usize;
            for old in owners {
                let canonical = if let Some(p) = old.strip_prefix("prism:").or_else(|| old.strip_prefix("modrinth:")) {
                    let compact: String = p.chars().filter(|ch| *ch != '-').collect::<String>().to_ascii_lowercase();
                    (compact.len() == 32 && compact.bytes().all(|b| b.is_ascii_hexdigit()))
                        .then(|| format!("uuid:{compact}"))
                } else if let Some(name) = old.strip_prefix("offline:") {
                    let compact: String = crate::accounts::offline_uuid(name)
                        .chars()
                        .filter(|ch| *ch != '-')
                        .collect::<String>()
                        .to_ascii_lowercase();
                    (compact.len() == 32 && compact.bytes().all(|b| b.is_ascii_hexdigit()))
                        .then(|| format!("uuid:{compact}"))
                } else {
                    None
                };
                if let Some(new_owner) = canonical
                    && new_owner != old
                {
                    total += tx.execute(
                        "UPDATE egress_history SET account_id = ?2 WHERE account_id = ?1",
                        params![old, new_owner],
                    )?;
                }
            }
            // Also finish any partial migration for `accounts` rows with a persisted 32-hex `player_uuid`
            // (e.g. if a crash occurred between `set_account_uuid` and `migrate_egress_owner`).
            let known_uuids: Vec<(String, String)> = tx
                .prepare("SELECT id, player_uuid FROM accounts WHERE player_uuid IS NOT NULL AND length(player_uuid) = 32")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            for (acc_id, hex_uuid) in known_uuids {
                let compact = hex_uuid.to_ascii_lowercase();
                if compact.bytes().all(|b| b.is_ascii_hexdigit()) {
                    let new_owner = format!("uuid:{compact}");
                    if new_owner != acc_id {
                        total += tx.execute(
                            "UPDATE egress_history SET account_id = ?2 WHERE account_id = ?1",
                            params![acc_id, new_owner],
                        )?;
                    }
                }
            }
            tx.commit()?;
            Ok(total)
        })
    }

    /// Operator override: make an address available again. Matches either the full recorded
    /// egress string (with whitespace normalized) or any individual address within a dual-stack entry.
    pub fn forget_egress(&self, query: &str) -> bool {
        let q_norm = query.split_whitespace().collect::<Vec<_>>().join(" ");
        if q_norm.is_empty() {
            return false;
        }
        self.with(|c| {
            let direct = c.execute("DELETE FROM egress_history WHERE egress = ?1", [&q_norm])?;
            if direct > 0 {
                return Ok(true);
            }
            let q_ip = normalize_ip(&q_norm);
            let rows: Vec<String> = c.prepare("SELECT egress FROM egress_history")?.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
            let mut deleted = 0usize;
            for row in rows {
                let row_norm = row.split_whitespace().collect::<Vec<_>>().join(" ");
                let token_hit = row.split_whitespace().any(|tok| tok == q_norm || (q_ip.is_some() && normalize_ip(tok) == q_ip));
                if row_norm == q_norm || token_hit {
                    deleted += c.execute("DELETE FROM egress_history WHERE egress = ?1", [&row])?;
                }
            }
            Ok(deleted > 0)
        })
    }

    /// (egress, account, first_seen, last_seen)
    pub fn egress_history(&self) -> Vec<(String, String, i64, i64)> {
        self.with(|c| {
            c.prepare("SELECT egress, account_id, first_seen, last_seen FROM egress_history ORDER BY first_seen")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                .collect()
        })
    }

    pub fn route_checked(&self, route: &str, ok: bool, seen: &str) {
        self.with(|c| c.execute("UPDATE routes SET ok = ?2, seen_egress = ?3, checked_at = ?4 WHERE id = ?1", params![route, ok, seen, now_ms()]));
    }

    pub fn observe(&self, rows: &[Observation]) {
        // A position that is not a number cannot be stored, and says nothing anyway.
        let rows: Vec<&Observation> = rows.iter().filter(|o| o.distance.is_finite() && o.horizontal.is_finite() && o.vertical.is_finite()).collect();
        if rows.is_empty() {
            return;
        }
        let now = now_ms();
        self.with(|c| {
            let tx = write_tx(c)?;
            for o in rows {
                tx.execute(
                    "INSERT INTO player_observations(at, worker_id, player_uuid, player_name, dimension, distance, horizontal, vertical, closing, level)
                     VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                    params![now, o.worker, o.uuid, o.name, o.dimension, o.distance, o.horizontal, o.vertical, o.closing, o.level],
                )?;
            }
            tx.commit()
        })
    }

    pub fn prune_observations(&self, older_than_ms: i64) {
        self.with(|c| c.execute("DELETE FROM player_observations WHERE at < ?1", [now_ms() - older_than_ms]));
    }

    /// `route` and `egress` are where the human's game leaves from: the route it is bound to and
    /// the exit address that route showed at the moment the takeover began.
    pub fn takeover_begin(&self, worker: &str, route: &str, egress: &str) {
        self.with(|c| {
            c.execute(
                "INSERT INTO takeovers(worker_id, account_id, started_at, route_id, egress) SELECT id, account_id, ?2, ?3, ?4 FROM workers WHERE id = ?1",
                params![worker, now_ms(), route, egress],
            )
        });
    }

    /// (route, egress, started_at) of the worker's open takeover.
    pub fn takeover_open(&self, worker: &str) -> Option<(String, String, i64)> {
        self.with(|c| {
            c.query_row(
                "SELECT COALESCE(route_id, ''), COALESCE(egress, ''), started_at FROM takeovers WHERE worker_id = ?1 AND released_at IS NULL ORDER BY id DESC LIMIT 1",
                [worker],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
        })
    }

    pub fn takeover_end(&self, worker: &str, forced: bool) {
        self.with(|c| {
            c.execute(
                "UPDATE takeovers SET released_at = ?2, forced = ?3 WHERE worker_id = ?1 AND released_at IS NULL",
                params![worker, now_ms(), forced],
            )
        });
    }

    pub fn log(&self, worker: Option<&str>, corr: Option<&str>, msg: &Msg) {
        self.with(|c| insert_audit(c, now_ms(), worker, corr, msg));
    }

    /// (at, worker, type, body) of the newest events worth a human's attention, newest first.
    pub fn recent_events(&self, limit: usize) -> Vec<(i64, Option<String>, String, String)> {
        self.with(|c| {
            c.prepare(
                "SELECT at, worker_id, type, body FROM audit_events
                 WHERE type IN ('Alert','ConnectionChanged','ActionResult','Error','Takeover','Release','RouteChecked','Command','GameCommand','MoneyReceipt','Started','GuardEvent')
                 ORDER BY id DESC LIMIT ?1",
            )?
            .query_map([limit as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect()
        })
    }

    pub fn activity(&self, category: &str, worker: Option<&str>, before: Option<i64>, search: Option<&str>, limit: usize) -> Vec<ActivityRow> {
        self.with(|c| {
            c.prepare(
                "SELECT id, at, worker_id, type, body FROM audit_events
                 WHERE type IN ('Command','GameCommand','MoneyReceipt','BalanceChanged','ActionResult')
                   AND id < ?1 AND (?2 IS NULL OR worker_id = ?2)
                   AND (?3 IS NULL OR instr(lower(body), lower(?3)) > 0 OR instr(lower(worker_id), lower(?3)) > 0)
                   AND CASE ?4
                       WHEN 'commands' THEN type IN ('Command','GameCommand')
                       WHEN 'money' THEN type IN ('MoneyReceipt','BalanceChanged','ActionResult')
                       WHEN 'payments' THEN CASE WHEN type = 'MoneyReceipt'
                           THEN json_extract(body, '$.kind') IN ('payment_in','payment_out') ELSE 0 END
                       WHEN 'spawners' THEN type = 'ActionResult'
                       ELSE 1
                   END
                 ORDER BY id DESC LIMIT ?5",
            )?
            .query_map(params![before.unwrap_or(i64::MAX), worker, search, category, limit as i64], |r| Ok(ActivityRow {
                id: r.get(0)?, at_ms: r.get(1)?, worker: r.get(2)?, kind: r.get(3)?, body: r.get(4)?,
            }))?
            .collect()
        })
    }

    pub fn backup(&self, path: &str) -> Result<()> {
        self.0.lock().unwrap().execute("VACUUM INTO ?1", [path])?;
        Ok(())
    }

    // ---- dynamic routes & vault accounts (Phase 2) ----

    pub fn list_managed_routes(&self) -> Vec<ManagedRouteRow> {
        self.with(|c| {
            c.prepare(
                "SELECT id, label, proxy_enc, proxy_redacted, check_cmd_json, check_urls_json, auto_check,
                        expect, expect_fallback, allow_any_client_ip, created_at, updated_at
                 FROM managed_routes ORDER BY id",
            )?
            .query_map([], map_managed_route)?
            .collect()
        })
    }

    pub fn get_managed_route(&self, id: &str) -> Option<ManagedRouteRow> {
        self.with(|c| {
            c.query_row(
                "SELECT id, label, proxy_enc, proxy_redacted, check_cmd_json, check_urls_json, auto_check,
                        expect, expect_fallback, allow_any_client_ip, created_at, updated_at
                 FROM managed_routes WHERE id=?1",
                [id],
                map_managed_route,
            )
            .optional()
        })
    }

    pub fn upsert_managed_route(&self, r: &ManagedRouteRow) {
        let now = now_ms();
        let cmd_json = serde_json::to_string(&r.check_cmd).unwrap_or_else(|_| "[]".into());
        let urls_json = serde_json::to_string(&r.check_urls).unwrap_or_else(|_| "[]".into());
        self.with(|c| {
            let tx = write_tx(c)?;
            tx.execute(
                "INSERT INTO managed_routes(id, label, proxy_enc, proxy_redacted, check_cmd_json, check_urls_json,
                                            auto_check, expect, expect_fallback, allow_any_client_ip, created_at, updated_at)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                 ON CONFLICT(id) DO UPDATE SET
                    label=excluded.label, proxy_enc=excluded.proxy_enc, proxy_redacted=excluded.proxy_redacted,
                    check_cmd_json=excluded.check_cmd_json, check_urls_json=excluded.check_urls_json,
                    auto_check=excluded.auto_check, expect=excluded.expect, expect_fallback=excluded.expect_fallback,
                    allow_any_client_ip=excluded.allow_any_client_ip, updated_at=excluded.updated_at",
                params![
                    r.id,
                    r.label,
                    r.proxy_enc,
                    r.proxy_redacted,
                    cmd_json,
                    urls_json,
                    i32::from(r.auto_check),
                    r.expect,
                    r.expect_fallback,
                    i32::from(r.allow_any_client_ip),
                    if r.created_at > 0 { r.created_at } else { now },
                    now
                ],
            )?;
            // Ensure corresponding status row in `routes` exists for pinning/health tracking.
            tx.execute(
                "INSERT INTO routes(id, pinned_egress) VALUES(?1, ?2)
                 ON CONFLICT(id) DO UPDATE SET pinned_egress=COALESCE(excluded.pinned_egress, routes.pinned_egress)",
                params![r.id, r.expect],
            )?;
            tx.commit()
        });
    }

    pub fn delete_managed_route(&self, id: &str) -> bool {
        self.with(|c| {
            let tx = write_tx(c)?;
            // Fail closed: keep both `strict_pin` and `proxy` intact when their route is removed
            // (only clear `route_id`) so neither mode can silently fall back to direct host connections.
            tx.execute(
                "UPDATE vault_accounts SET route_id=NULL WHERE route_id=?1",
                [id],
            )?;
            let _ = tx.execute("DELETE FROM routes WHERE id=?1", [id]);
            let n = tx.execute("DELETE FROM managed_routes WHERE id=?1", [id])?;
            tx.commit()?;
            Ok(n > 0)
        })
    }

    pub fn list_vault_accounts(&self) -> Vec<VaultAccountRow> {
        self.with(|c| {
            c.prepare(
                "SELECT id, kind, username, player_uuid, label, secret_enc, route_id, pin_mode,
                        pinned_egress, last_checked_at, last_status, created_at, updated_at
                 FROM vault_accounts ORDER BY created_at ASC, username ASC",
            )?
            .query_map([], map_vault_account)?
            .collect()
        })
    }

    pub fn get_vault_account(&self, id: &str) -> Option<VaultAccountRow> {
        self.with(|c| {
            c.query_row(
                "SELECT id, kind, username, player_uuid, label, secret_enc, route_id, pin_mode,
                        pinned_egress, last_checked_at, last_status, created_at, updated_at
                 FROM vault_accounts WHERE id=?1",
                [id],
                map_vault_account,
            )
            .optional()
        })
    }

    pub fn upsert_vault_accounts_batch(&self, rows: &[VaultAccountRow]) {
        if rows.is_empty() {
            return;
        }
        let now = now_ms();
        self.with(|c| {
            let tx = write_tx(c)?;
            {
                let mut stmt = tx.prepare(
                    "INSERT INTO vault_accounts(id, kind, username, player_uuid, label, secret_enc, route_id, pin_mode,
                                                pinned_egress, last_checked_at, last_status, created_at, updated_at)
                     VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
                     ON CONFLICT(id) DO UPDATE SET
                        kind=excluded.kind, username=excluded.username, player_uuid=excluded.player_uuid,
                        label=excluded.label, secret_enc=excluded.secret_enc, route_id=excluded.route_id,
                        pin_mode=excluded.pin_mode, pinned_egress=excluded.pinned_egress,
                        last_checked_at=excluded.last_checked_at, last_status=excluded.last_status,
                        updated_at=excluded.updated_at",
                )?;
                for a in rows {
                    stmt.execute(params![
                        a.id,
                        a.kind,
                        a.username,
                        a.player_uuid,
                        a.label,
                        a.secret_enc,
                        a.route_id,
                        a.pin_mode,
                        a.pinned_egress,
                        a.last_checked_at,
                        a.last_status,
                        if a.created_at > 0 { a.created_at } else { now },
                        now
                    ])?;
                }
            }
            tx.commit()
        });
    }

    pub fn vault_account_balance(&self, account_id: &str) -> Option<(f64, String)> {
        self.with(|c| {
            c.query_row(
                "SELECT balance, balance_text FROM vault_accounts WHERE id = ?1",
                [account_id],
                |r| Ok((r.get::<_, Option<f64>>(0)?, r.get::<_, Option<String>>(1)?)),
            )
            .optional()
        })
        .and_then(|(v, t)| Some((v?, t?)))
    }

    pub fn set_vault_account_balance(&self, worker_id: &str, account_id: &str, value: f64, text: &str) {
        if !value.is_finite() {
            return;
        }
        self.with(|c| {
            let tx = write_tx(c)?;
            let before = tx
                .query_row(
                    "SELECT balance, balance_text FROM vault_accounts WHERE id = ?1",
                    [account_id],
                    |r| Ok((r.get::<_, Option<f64>>(0)?, r.get::<_, Option<String>>(1)?)),
                )
                .optional()?;
            tx.execute(
                "UPDATE vault_accounts SET balance = ?2, balance_text = ?3, updated_at = ?4 WHERE id = ?1",
                params![account_id, value, text, now_ms()],
            )?;
            if let Some((Some(old), Some(before_txt))) = before
                && old != value
            {
                insert_audit(&tx, now_ms(), Some(worker_id), None, &Msg::BalanceChanged { before: &before_txt, after: text })?;
            }
            tx.commit()
        });
    }

    #[allow(dead_code)]
    pub fn find_vault_account_by_name_or_uuid(&self, name: &str, uuid: Option<&str>) -> Option<VaultAccountRow> {
        let compact_uuid = uuid.map(|u| u.chars().filter(|c| *c != '-').collect::<String>().to_lowercase());
        self.list_vault_accounts().into_iter().find(|a| {
            if let Some(ref cu) = compact_uuid {
                let au: String = a.player_uuid.chars().filter(|c| *c != '-').collect::<String>().to_lowercase();
                if !cu.is_empty() && au == *cu {
                    return true;
                }
            }
            a.username.eq_ignore_ascii_case(name)
        })
    }

    pub fn upsert_vault_account(&self, a: &VaultAccountRow) {
        let now = now_ms();
        self.with(|c| {
            let tx = write_tx(c)?;
            tx.execute(
                "INSERT INTO vault_accounts(id, kind, username, player_uuid, label, secret_enc, route_id, pin_mode,
                                            pinned_egress, last_checked_at, last_status, created_at, updated_at)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
                 ON CONFLICT(id) DO UPDATE SET
                    kind=excluded.kind, username=excluded.username, player_uuid=excluded.player_uuid,
                    label=excluded.label, secret_enc=excluded.secret_enc, route_id=excluded.route_id,
                    pin_mode=excluded.pin_mode, pinned_egress=excluded.pinned_egress,
                    last_checked_at=excluded.last_checked_at, last_status=excluded.last_status,
                    updated_at=excluded.updated_at",
                params![
                    a.id,
                    a.kind,
                    a.username,
                    a.player_uuid,
                    a.label,
                    a.secret_enc,
                    a.route_id,
                    a.pin_mode,
                    a.pinned_egress,
                    a.last_checked_at,
                    a.last_status,
                    if a.created_at > 0 { a.created_at } else { now },
                    now
                ],
            )?;
            tx.commit()
        });
    }

    pub fn delete_vault_account(&self, id: &str) -> bool {
        self.with(|c| {
            let tx = write_tx(c)?;
            let n = tx.execute("DELETE FROM vault_accounts WHERE id=?1", [id])?;
            tx.commit()?;
            Ok(n > 0)
        })
    }

    pub fn update_vault_account_pin(&self, id: &str, route_id: Option<&str>, pin_mode: &str, pinned_egress: Option<&str>) -> bool {
        let now = now_ms();
        self.with(|c| {
            let tx = write_tx(c)?;
            let n = tx.execute(
                "UPDATE vault_accounts SET route_id=?2, pin_mode=?3, pinned_egress=?4, updated_at=?5 WHERE id=?1",
                params![id, route_id, pin_mode, pinned_egress, now],
            )?;
            tx.commit()?;
            Ok(n > 0)
        })
    }

    /// Targeted UPDATE for refreshed token/profile fields (`A-R7-H1`): never `INSERT`s (cannot resurrect
    /// a deleted account) and never touches `route_id`, `pin_mode`, `pinned_egress`, or `label`.
    pub fn update_vault_account_auth(
        &self,
        id: &str,
        username: &str,
        player_uuid: &str,
        secret_enc: Option<&[u8]>,
        last_status: &str,
        last_checked_at: i64,
    ) -> bool {
        let now = now_ms();
        self.with(|c| {
            let tx = write_tx(c)?;
            let n = if let Some(enc) = secret_enc {
                tx.execute(
                    "UPDATE vault_accounts
                     SET username=?2, player_uuid=?3, secret_enc=?4, last_status=?5, last_checked_at=?6, updated_at=?7
                     WHERE id=?1",
                    params![id, username, player_uuid, enc, last_status, last_checked_at, now],
                )?
            } else {
                tx.execute(
                    "UPDATE vault_accounts
                     SET username=?2, player_uuid=?3, last_status=?4, last_checked_at=?5, updated_at=?6
                     WHERE id=?1",
                    params![id, username, player_uuid, last_status, last_checked_at, now],
                )?
            };
            tx.commit()?;
            Ok(n > 0)
        })
    }

    /// Targeted UPDATE for `secret_enc` only (e.g., rotated refresh token or saved AuthMe password).
    pub fn update_vault_account_secret(&self, id: &str, secret_enc: &[u8]) -> bool {
        let now = now_ms();
        self.with(|c| {
            let tx = write_tx(c)?;
            let n = tx.execute(
                "UPDATE vault_accounts SET secret_enc=?2, updated_at=?3 WHERE id=?1",
                params![id, secret_enc, now],
            )?;
            tx.commit()?;
            Ok(n > 0)
        })
    }

    /// Targeted UPDATE for rename/label edits without touching pin columns or secrets.
    pub fn update_vault_account_identity(&self, id: &str, username: &str, player_uuid: &str, label: &str) -> bool {
        let now = now_ms();
        self.with(|c| {
            let tx = write_tx(c)?;
            let n = tx.execute(
                "UPDATE vault_accounts SET username=?2, player_uuid=?3, label=?4, updated_at=?5 WHERE id=?1",
                params![id, username, player_uuid, label, now],
            )?;
            tx.commit()?;
            Ok(n > 0)
        })
    }

    /// Insert a newly authenticated vault account inside a single `write_tx`, verifying that any
    /// requested `route_id` still exists (`is_static_route` or `managed_routes`). If the route was
    /// deleted while async HTTP auth ran, stores `route_id = NULL` while preserving `pin_mode` fail-closed (`A-R8-M2`).
    pub fn insert_vault_account_checked_route(&self, a: &VaultAccountRow, is_static_route: bool) -> VaultAccountRow {
        let now = now_ms();
        let mut stored = a.clone();
        self.with(|c| {
            let tx = write_tx(c)?;
            let eff_route: Option<String> = match a.route_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(rid) if is_static_route => Some(rid.to_string()),
                Some(rid) => {
                    let exists: bool = tx
                        .query_row("SELECT 1 FROM managed_routes WHERE id=?1", [rid], |_| Ok(()))
                        .optional()?
                        .is_some();
                    exists.then(|| rid.to_string())
                }
                None => None,
            };
            stored.route_id = eff_route.clone();
            stored.created_at = if a.created_at > 0 { a.created_at } else { now };
            stored.updated_at = now;
            tx.execute(
                "INSERT INTO vault_accounts(id, kind, username, player_uuid, label, secret_enc, route_id, pin_mode,
                                            pinned_egress, last_checked_at, last_status, created_at, updated_at)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                params![
                    stored.id,
                    stored.kind,
                    stored.username,
                    stored.player_uuid,
                    stored.label,
                    stored.secret_enc,
                    eff_route,
                    stored.pin_mode,
                    stored.pinned_egress,
                    stored.last_checked_at,
                    stored.last_status,
                    stored.created_at,
                    stored.updated_at
                ],
            )?;
            tx.commit()?;
            Ok(())
        });
        stored
    }

    /// Atomic single-transaction lookup + targeted auth update (or checked insert) for OAuth2 / Prism
    /// sign-ins running on worker threads (`A-R8-M2`). On existing `(kind, player_uuid)` match, NEVER
    /// touches `route_id`, `pin_mode`, `pinned_egress`, or `label`, and lets `merge_secret` preserve
    /// any concurrently saved `authme_password`.
    #[allow(clippy::too_many_arguments)]
    pub fn upsert_oauth_account_atomic<F>(
        &self,
        kind: &str,
        username: &str,
        player_uuid: &str,
        default_label: &str,
        requested_route_id: Option<&str>,
        is_static_route: bool,
        merge_secret: F,
    ) -> anyhow::Result<VaultAccountRow>
    where
        F: FnOnce(Option<&[u8]>) -> anyhow::Result<Vec<u8>>,
    {
        let now = now_ms();
        let conn = self.0.lock().unwrap();
        let tx = write_tx(&conn)?;
        let existing: Option<(String, Option<Vec<u8>>)> = tx
            .query_row(
                "SELECT id, secret_enc FROM vault_accounts WHERE kind=?1 AND lower(replace(player_uuid,'-',''))=lower(replace(?2,'-','')) LIMIT 1",
                params![kind, player_uuid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let row_id = if let Some((id, prev_secret)) = existing {
            let enc = merge_secret(prev_secret.as_deref())?;
            tx.execute(
                "UPDATE vault_accounts
                 SET username=?2, player_uuid=?3, secret_enc=?4, last_checked_at=?5, last_status='valid', updated_at=?5
                 WHERE id=?1",
                params![id, username, player_uuid, enc, now],
            )?;
            id
        } else {
            let enc = merge_secret(None)?;
            let id = uuid::Uuid::new_v4().to_string();
            let norm_req = requested_route_id.map(str::trim).filter(|s| !s.is_empty());
            let pin_mode = if norm_req.is_some() { "proxy" } else { "off" };
            let eff_route: Option<String> = match norm_req {
                Some(rid) if is_static_route => Some(rid.to_string()),
                Some(rid) => {
                    let exists: bool = tx
                        .query_row("SELECT 1 FROM managed_routes WHERE id=?1", [rid], |_| Ok(()))
                        .optional()?
                        .is_some();
                    exists.then(|| rid.to_string())
                }
                None => None,
            };
            tx.execute(
                "INSERT INTO vault_accounts(id, kind, username, player_uuid, label, secret_enc, route_id, pin_mode,
                                            pinned_egress, last_checked_at, last_status, created_at, updated_at)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL, ?9, 'valid', ?9, ?9)",
                params![id, kind, username, player_uuid, default_label, enc, eff_route, pin_mode, now],
            )?;
            id
        };
        let stored = tx.query_row(
            "SELECT id, kind, username, player_uuid, label, secret_enc, route_id, pin_mode,
                    pinned_egress, last_checked_at, last_status, created_at, updated_at
             FROM vault_accounts WHERE id=?1",
            [&row_id],
            map_vault_account,
        )?;
        tx.commit()?;
        Ok(stored)
    }

    pub fn update_vault_account_status(&self, id: &str, status: &str) {
        let now = now_ms();
        self.with(|c| {
            let tx = write_tx(c)?;
            tx.execute(
                "UPDATE vault_accounts SET last_checked_at=?2, last_status=?3, updated_at=?2 WHERE id=?1",
                params![id, now, status],
            )?;
            tx.commit()
        });
    }

    pub fn clear_expired_vault_accounts(&self, exclude_active_id: Option<&str>) -> usize {
        self.with(|c| {
            let tx = write_tx(c)?;
            let n = match exclude_active_id {
                Some(active) => tx.execute(
                    "DELETE FROM vault_accounts WHERE (last_status = 'expired' OR last_status = 'invalid') AND id != ?1",
                    [active],
                )?,
                None => tx.execute(
                    "DELETE FROM vault_accounts WHERE last_status = 'expired' OR last_status = 'invalid'",
                    [],
                )?,
            };
            tx.commit()?;
            Ok(n)
        })
    }

    // ---- Multi Profiles ----

    pub fn list_multi_profiles(&self) -> Vec<MultiProfileRow> {
        self.with(|c| {
            c.prepare(
                "SELECT id, name, server, account_ids_json, proxy_mode, manual_route_id, pacing_preset, \
                        connect_delay_ms, max_concurrent, auto_reconnect, auto_login_enabled, \
                        auto_login_password_enc, auto_accept_json, packet_policy_json, quick_actions_json, \
                        captcha_enabled, created_at, updated_at \
                 FROM multi_profiles ORDER BY updated_at DESC, name ASC",
            )?
            .query_map([], map_multi_profile)?
            .collect()
        })
    }

    pub fn get_multi_profile(&self, id: &str) -> Option<MultiProfileRow> {
        self.with(|c| {
            c.query_row(
                "SELECT id, name, server, account_ids_json, proxy_mode, manual_route_id, pacing_preset, \
                        connect_delay_ms, max_concurrent, auto_reconnect, auto_login_enabled, \
                        auto_login_password_enc, auto_accept_json, packet_policy_json, quick_actions_json, \
                        captcha_enabled, created_at, updated_at \
                 FROM multi_profiles WHERE id = ?1",
                [id],
                map_multi_profile,
            )
            .optional()
        })
    }

    pub fn upsert_multi_profile(&self, p: &MultiProfileRow) {
        let now = now_ms();
        let ids_json = serde_json::to_string(&p.account_ids).unwrap_or_else(|_| "[]".into());
        self.with(|c| {
            let tx = write_tx(c)?;
            tx.execute(
                "INSERT INTO multi_profiles(\
                    id, name, server, account_ids_json, proxy_mode, manual_route_id, pacing_preset, \
                    connect_delay_ms, max_concurrent, auto_reconnect, auto_login_enabled, \
                    auto_login_password_enc, auto_accept_json, packet_policy_json, quick_actions_json, \
                    captcha_enabled, created_at, updated_at\
                 ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18) \
                 ON CONFLICT(id) DO UPDATE SET \
                    name=excluded.name, server=excluded.server, account_ids_json=excluded.account_ids_json, \
                    proxy_mode=excluded.proxy_mode, manual_route_id=excluded.manual_route_id, \
                    pacing_preset=excluded.pacing_preset, connect_delay_ms=excluded.connect_delay_ms, \
                    max_concurrent=excluded.max_concurrent, auto_reconnect=excluded.auto_reconnect, \
                    auto_login_enabled=excluded.auto_login_enabled, \
                    auto_login_password_enc=COALESCE(excluded.auto_login_password_enc, multi_profiles.auto_login_password_enc), \
                    auto_accept_json=excluded.auto_accept_json, packet_policy_json=excluded.packet_policy_json, \
                    quick_actions_json=excluded.quick_actions_json, captcha_enabled=excluded.captcha_enabled, \
                    updated_at=excluded.updated_at",
                params![
                    p.id,
                    p.name,
                    p.server,
                    ids_json,
                    p.proxy_mode,
                    p.manual_route_id,
                    p.pacing_preset,
                    p.connect_delay_ms,
                    p.max_concurrent,
                    i32::from(p.auto_reconnect),
                    i32::from(p.auto_login_enabled),
                    p.auto_login_password_enc,
                    p.auto_accept_json,
                    p.packet_policy_json,
                    p.quick_actions_json,
                    i32::from(p.captcha_enabled),
                    if p.created_at > 0 { p.created_at } else { now },
                    now
                ],
            )?;
            tx.commit()
        });
    }

    pub fn delete_multi_profile(&self, id: &str) -> bool {
        self.with(|c| {
            let tx = write_tx(c)?;
            let n = tx.execute("DELETE FROM multi_profiles WHERE id = ?1", [id])?;
            tx.commit()?;
            Ok(n > 0)
        })
    }

    pub fn list_managed_tasks(&self) -> Vec<ManagedTaskRow> {
        self.with(|c| {
            c.prepare(
                "SELECT id, commands_json, order_mode, round_secs, settle_secs, \
                        until_entities_json, until_chat_json, max_rounds, player_alerts, updated_at \
                 FROM managed_tasks ORDER BY id ASC",
            )?
            .query_map([], map_managed_task)?
            .collect()
        })
    }

    pub fn get_managed_task(&self, id: &str) -> Option<ManagedTaskRow> {
        self.with(|c| {
            c.query_row(
                "SELECT id, commands_json, order_mode, round_secs, settle_secs, \
                        until_entities_json, until_chat_json, max_rounds, player_alerts, updated_at \
                 FROM managed_tasks WHERE id = ?1",
                [id],
                map_managed_task,
            )
            .optional()
        })
    }

    pub fn upsert_managed_task(&self, t: &ManagedTaskRow) {
        let now = now_ms();
        let cmds = serde_json::to_string(&t.commands).unwrap_or_else(|_| "[]".into());
        let ents = serde_json::to_string(&t.until_entities).unwrap_or_else(|_| "[]".into());
        let chats = serde_json::to_string(&t.until_chat).unwrap_or_else(|_| "[]".into());
        self.with(|c| {
            let tx = write_tx(c)?;
            tx.execute(
                "INSERT INTO managed_tasks(\
                    id, commands_json, order_mode, round_secs, settle_secs, \
                    until_entities_json, until_chat_json, max_rounds, player_alerts, updated_at\
                 ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10) \
                 ON CONFLICT(id) DO UPDATE SET \
                    commands_json=excluded.commands_json, order_mode=excluded.order_mode, \
                    round_secs=excluded.round_secs, settle_secs=excluded.settle_secs, \
                    until_entities_json=excluded.until_entities_json, until_chat_json=excluded.until_chat_json, \
                    max_rounds=excluded.max_rounds, player_alerts=excluded.player_alerts, \
                    updated_at=excluded.updated_at",
                params![
                    t.id,
                    cmds,
                    t.order_mode,
                    t.round_secs,
                    t.settle_secs,
                    ents,
                    chats,
                    t.max_rounds as i64,
                    i32::from(t.player_alerts),
                    now
                ],
            )?;
            tx.commit()
        });
    }

    pub fn delete_managed_task(&self, id: &str) -> bool {
        self.with(|c| {
            let tx = write_tx(c)?;
            let n = tx.execute("DELETE FROM managed_tasks WHERE id = ?1", [id])?;
            tx.commit()?;
            Ok(n > 0)
        })
    }
}

fn map_managed_task(r: &rusqlite::Row<'_>) -> rusqlite::Result<ManagedTaskRow> {
    let cmds: String = r.get(1)?;
    let ents: String = r.get(5)?;
    let chats: String = r.get(6)?;
    Ok(ManagedTaskRow {
        id: r.get(0)?,
        commands: serde_json::from_str(&cmds).unwrap_or_default(),
        order_mode: r.get(2)?,
        round_secs: r.get(3)?,
        settle_secs: r.get(4)?,
        until_entities: serde_json::from_str(&ents).unwrap_or_default(),
        until_chat: serde_json::from_str(&chats).unwrap_or_default(),
        max_rounds: r.get::<_, i64>(7)?.max(0) as u64,
        player_alerts: r.get::<_, i32>(8)? != 0,
        updated_at: r.get(9)?,
    })
}

fn map_multi_profile(r: &rusqlite::Row<'_>) -> rusqlite::Result<MultiProfileRow> {
    let ids_json: String = r.get(3)?;
    Ok(MultiProfileRow {
        id: r.get(0)?,
        name: r.get(1)?,
        server: r.get(2)?,
        account_ids: serde_json::from_str(&ids_json).unwrap_or_default(),
        proxy_mode: r.get(4)?,
        manual_route_id: r.get(5)?,
        pacing_preset: r.get(6)?,
        connect_delay_ms: r.get(7)?,
        max_concurrent: r.get(8)?,
        auto_reconnect: r.get::<_, i32>(9)? != 0,
        auto_login_enabled: r.get::<_, i32>(10)? != 0,
        auto_login_password_enc: r.get(11)?,
        auto_accept_json: r.get(12)?,
        packet_policy_json: r.get(13)?,
        quick_actions_json: r.get(14)?,
        captcha_enabled: r.get::<_, i32>(15)? != 0,
        created_at: r.get(16)?,
        updated_at: r.get(17)?,
    })
}

fn map_managed_route(r: &rusqlite::Row<'_>) -> rusqlite::Result<ManagedRouteRow> {
    let cmd_json: String = r.get(4)?;
    let urls_json: String = r.get(5)?;
    Ok(ManagedRouteRow {
        id: r.get(0)?,
        label: r.get(1)?,
        proxy_enc: r.get(2)?,
        proxy_redacted: r.get(3)?,
        check_cmd: serde_json::from_str(&cmd_json).unwrap_or_default(),
        check_urls: serde_json::from_str(&urls_json).unwrap_or_default(),
        auto_check: r.get::<_, i32>(6)? != 0,
        expect: r.get(7)?,
        expect_fallback: r.get(8)?,
        allow_any_client_ip: r.get::<_, i32>(9)? != 0,
        created_at: r.get(10)?,
        updated_at: r.get(11)?,
    })
}

fn map_vault_account(r: &rusqlite::Row<'_>) -> rusqlite::Result<VaultAccountRow> {
    Ok(VaultAccountRow {
        id: r.get(0)?,
        kind: r.get(1)?,
        username: r.get(2)?,
        player_uuid: r.get(3)?,
        label: r.get(4)?,
        secret_enc: r.get(5)?,
        route_id: r.get(6)?,
        pin_mode: r.get(7)?,
        pinned_egress: r.get(8)?,
        last_checked_at: r.get(9)?,
        last_status: r.get(10)?,
        created_at: r.get(11)?,
        updated_at: r.get(12)?,
    })
}

fn insert_audit(c: &Connection, at: i64, worker: Option<&str>, corr: Option<&str>, msg: &Msg) -> rusqlite::Result<usize> {
    let body = serde_json::to_value(msg).expect("message json");
    let kind = body["type"].as_str().expect("message type");
    c.execute(
        "INSERT INTO audit_events(uuid, at, worker_id, correlation_id, type, body) VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
        params![new_id(), at, worker, corr, kind, body.to_string()],
    )
}

/// A transaction that takes the write lock at its start, waiting for another writer if need
/// be. One that starts by reading cannot wait when it comes to write: it fails on the spot.
fn write_tx(c: &Connection) -> rusqlite::Result<rusqlite::Transaction<'_>> {
    rusqlite::Transaction::new_unchecked(c, rusqlite::TransactionBehavior::Immediate)
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum EgressKey {
    V4(u32, u8),
    V6(u128, u8),
    Raw(String),
}

impl fmt::Display for EgressKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EgressKey::V4(net, p) => write!(f, "{}/{p}", Ipv4Addr::from(*net)),
            EgressKey::V6(net, p) => write!(f, "{}/{p}", Ipv6Addr::from(*net)),
            EgressKey::Raw(s) => f.write_str(s),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EgressConflict {
    ExactAddress,
    Prefix { v4: bool, v6: bool, v4_prefix: u8, v6_prefix: u8 },
}

impl EgressConflict {
    /// Human-readable reason, safe for alerts (never includes the IP address itself).
    pub fn reason(&self) -> String {
        match *self {
            EgressConflict::ExactAddress => "its egress address belongs to another account".into(),
            EgressConflict::Prefix { v4: true, v6: true, v4_prefix, v6_prefix } => {
                format!("its egress prefix (IPv4 /{v4_prefix}, IPv6 /{v6_prefix}) belongs to another account")
            }
            EgressConflict::Prefix { v4: true, v6: false, v4_prefix, .. } => {
                format!("its IPv4 /{v4_prefix} prefix belongs to another account")
            }
            EgressConflict::Prefix { v4: false, v6: true, v6_prefix, .. } => {
                format!("its IPv6 /{v6_prefix} prefix belongs to another account")
            }
            EgressConflict::Prefix { v4: false, v6: false, .. } => "its egress belongs to another account".into(),
        }
    }
}

/// Parse an IP token, collapsing IPv4-mapped IPv6 (`::ffff:a.b.c.d`) into IPv4.
fn normalize_ip(token: &str) -> Option<IpAddr> {
    match token.parse::<IpAddr>().ok()? {
        IpAddr::V4(v4) => Some(IpAddr::V4(v4)),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => Some(IpAddr::V4(v4)),
            None => Some(IpAddr::V6(v6)),
        },
    }
}

/// True if `egress` contains at least one native (non-IPv4-mapped) IPv6 address.
pub fn has_ipv6(egress: &str) -> bool {
    egress.split_whitespace().any(|tok| matches!(normalize_ip(tok), Some(IpAddr::V6(_))))
}

fn mask_v4(v4: Ipv4Addr, prefix: u8) -> u32 {
    let p = prefix.min(32);
    let mask = if p == 0 { 0 } else { !0u32 << (32 - p) };
    u32::from(v4) & mask
}

fn mask_v6(v6: Ipv6Addr, prefix: u8) -> u128 {
    let p = prefix.min(128);
    let mask = if p == 0 { 0 } else { !0u128 << (128 - p) };
    u128::from(v6) & mask
}

/// Network-prefix keys (for IP tokens) or raw tokens (for opaque test names) in `egress`.
pub fn egress_keys(egress: &str, v4_prefix: u8, v6_prefix: u8) -> Vec<EgressKey> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for tok in egress.split_whitespace() {
        let key = match normalize_ip(tok) {
            Some(IpAddr::V4(v4)) => EgressKey::V4(mask_v4(v4, v4_prefix), v4_prefix),
            Some(IpAddr::V6(v6)) => EgressKey::V6(mask_v6(v6, v6_prefix), v6_prefix),
            None => EgressKey::Raw(tok.to_string()),
        };
        if seen.insert(key.clone()) {
            out.push(key);
        }
    }
    out
}

/// Comma-separated CIDR prefixes parsed from `egress` (empty for non-IP strings).
pub fn egress_prefix_summary(egress: &str, v4_prefix: u8, v6_prefix: u8) -> String {
    egress_keys(egress, v4_prefix, v6_prefix)
        .into_iter()
        .filter(|k| !matches!(k, EgressKey::Raw(_)))
        .map(|k| k.to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

#[derive(PartialEq, Eq, Hash)]
enum ExactToken {
    Ip(IpAddr),
    Raw(String),
}

fn exact_tokens(egress: &str) -> HashSet<ExactToken> {
    egress
        .split_whitespace()
        .map(|tok| match normalize_ip(tok) {
            Some(ip) => ExactToken::Ip(ip),
            None => ExactToken::Raw(tok.to_string()),
        })
        .collect()
}

fn check_egress_conflict_rows(rows: &[(String, String)], egress: &str, account: &str, v4_prefix: u8, v6_prefix: u8) -> Option<EgressConflict> {
    let want_exact = exact_tokens(egress);
    let want_keys: HashSet<EgressKey> = egress_keys(egress, v4_prefix, v6_prefix).into_iter().collect();
    let (mut exact, mut v4_hit, mut v6_hit) = (false, false, false);
    for (existing, owner) in rows {
        if owner == account {
            continue;
        }
        if existing == egress || exact_tokens(existing).iter().any(|t| want_exact.contains(t)) {
            exact = true;
            break;
        }
        for key in egress_keys(existing, v4_prefix, v6_prefix) {
            if want_keys.contains(&key) {
                match key {
                    EgressKey::V4(_, _) => v4_hit = true,
                    EgressKey::V6(_, _) => v6_hit = true,
                    EgressKey::Raw(_) => exact = true,
                }
            }
        }
    }
    if exact {
        Some(EgressConflict::ExactAddress)
    } else if v4_hit || v6_hit {
        Some(EgressConflict::Prefix { v4: v4_hit, v6: v6_hit, v4_prefix, v6_prefix })
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Db {
        let db = Db::open(Path::new(":memory:")).unwrap();
        db.with(|c| {
            c.execute_batch(
                "INSERT INTO accounts(id, updated_at) VALUES('offline:a', 0);
                 INSERT INTO routes(id) VALUES('r');
                 INSERT INTO workers(id, account_id, route_id, updated_at) VALUES('w', 'offline:a', 'r', 0);
                 INSERT INTO farms(id, worker_id, next_due_at) VALUES('f', 'w', 1000);",
            )
        });
        db
    }

    #[test]
    fn failure_never_advances_the_schedule() {
        let db = db();
        assert_eq!(db.farm_failed("f", "RETRY_PENDING", "x", 5, true), 1);
        assert_eq!(db.farm("f").next_due_at, 1000);
        db.farm_reset("f", false);
        assert_eq!(db.farm("f").next_due_at, 1000);
        // an empty farm is looked at again later, but that is not a confirmed sale
        db.farm_skipped("f", 60_000);
        assert!(db.farm("f").next_due_at > 1000 && db.farm("f").last_confirmed_at.is_none());
        let farm: Farm = toml::from_str(
            "id = 'f'\nworker = 'w'\nblock = [0, 0, 0]\ninterval_hours = 0.016666666666666666\nadapter = 'a'\naction = 'sell_all'",
        ).unwrap();
        let attempt = db.begin_attempt("f", "sale", 7.0);
        db.with(|c| c.execute("UPDATE collection_attempts SET started_at = 5000 WHERE id = ?1", [attempt]));
        assert_eq!(db.open_attempt("f"), Some((attempt, 7.0, false)));
        db.record_final_click(attempt, Some(200.0));
        assert_eq!(db.open_attempt("f"), Some((attempt, 7.0, true)));
        db.report_sale(attempt, 180.0);
        db.finish_sale(attempt, &farm, 7.0, 0.0, true);
        db.finish_sale(attempt, &farm, 7.0, 0.0, true);
        let row = db.farm("f");
        assert!(row.retries == 0 && row.state == "WAITING");
        assert_eq!((row.last_confirmed_at, row.next_due_at), (Some(5_000), 65_000));
        let sales = db.activity("spawners", Some("w"), None, None, 10);
        assert_eq!(sales.len(), 1);
        let row: serde_json::Value = serde_json::from_str(&sales[0].body).unwrap();
        assert_eq!(row["outcome"], "RECONCILED");
        assert_eq!(row["amount_basis"], "reported");
        assert_eq!(row["proceeds"], 180.0);
    }

    #[test]
    fn one_open_attempt_and_incident() {
        let db = db();
        let a = db.begin_attempt("f", "c", 7.0);
        assert_eq!(db.open_attempt("f").map(|(id, gauge, _)| (id, gauge)), Some((a, 7.0)));
        let second = "INSERT INTO collection_attempts(farm_id, correlation_id, started_at, state, gauge_before) VALUES('f', 'c', 0, 'RUNNING', 1)";
        assert!(db.0.lock().unwrap().execute(second, []).is_err());
        db.finish_attempt(a, "SUCCEEDED", Some(0.0), "");
        assert_eq!(db.open_attempt("f"), None);

        assert!(db.open_incident("k", "WARNING", "d"));
        assert!(!db.open_incident("k", "CRITICAL", "d"));
        assert_eq!(db.open_incidents()[0].1, "CRITICAL");
        assert!(db.close_incident("k"));
        assert!(!db.close_incident("k"));
        assert!(db.open_incident("k", "WARNING", "d"));
    }

    #[test]
    fn account_has_one_controller() {
        let db = db();
        assert_eq!(db.worker_mode("w"), "active");
        db.set_worker_mode("w", "paused");
        db.set_worker_mode("w", "manual");
        assert_eq!(db.worker_mode("w"), "manual");
        // releasing gives the account back in the mode the worker had before
        assert_eq!(db.release_account("w"), "paused");
        assert_eq!(db.worker_mode("w"), "paused");
        db.set_worker_mode("w", "active");
        assert_eq!(db.worker_mode("w"), "active");
        // a second worker cannot claim the same account
        let dup = "INSERT INTO workers(id, account_id, route_id, updated_at) VALUES('w2', 'offline:a', 'r', 0)";
        assert!(db.0.lock().unwrap().execute(dup, []).is_err());
    }

    #[test]
    fn an_egress_address_belongs_to_one_account_for_good() {
        let db = db();
        assert_eq!(db.egress_owner("198.51.100.7"), None);
        db.claim_egress("198.51.100.7", "offline:a");
        db.claim_egress("198.51.100.7", "offline:b");
        assert_eq!(db.egress_owner("198.51.100.7").as_deref(), Some("offline:a"));
        db.claim_egress("198.51.100.8", "offline:b");
        assert_eq!(db.egress_history().len(), 2);
        assert!(db.forget_egress("198.51.100.7") && !db.forget_egress("198.51.100.7"));
        db.claim_egress("198.51.100.7", "offline:b");
        assert_eq!(db.egress_owner("198.51.100.7").as_deref(), Some("offline:b"));
    }

    #[test]
    fn egress_prefixes_belong_to_one_account() {
        let db = db();
        let a_addr = "198.51.100.68 2001:db8:0:f011::a01f";
        assert_eq!(db.claim_egress_checked(a_addr, "offline:a", 24, 48), Ok(()));
        // same account may move to another address inside its own prefixes
        assert_eq!(db.claim_egress_checked("198.51.100.69 2001:db8:0:f012::b02e", "offline:a", 24, 48), Ok(()));

        // another account is refused on exact address (even non-canonical IPv6 form or single-stack)
        assert_eq!(db.claim_egress_checked("203.0.113.10 2001:0DB8:0000:F011::A01F", "offline:b", 24, 48), Err(EgressConflict::ExactAddress));
        assert_eq!(db.claim_egress_checked("198.51.100.68", "offline:b", 24, 48), Err(EgressConflict::ExactAddress));

        // another account is refused on shared IPv6 /48 even with different IPv4 and different IPv6 /64
        let v6_err = db.claim_egress_checked("203.0.113.10 2001:db8:0:abcd::99", "offline:b", 24, 48).unwrap_err();
        assert_eq!(v6_err, EgressConflict::Prefix { v4: false, v6: true, v4_prefix: 24, v6_prefix: 48 });
        assert!(v6_err.reason().contains("IPv6 /48 prefix belongs to another account") && !v6_err.reason().contains("2001:db8"));

        // another account is refused on shared IPv4 /24 even with different IPv6 /48
        let v4_err = db.claim_egress_checked("198.51.100.99 2001:db9:aaaa:1::1", "offline:b", 24, 48).unwrap_err();
        assert_eq!(v4_err, EgressConflict::Prefix { v4: true, v6: false, v4_prefix: 24, v6_prefix: 48 });
        assert!(v4_err.reason().contains("IPv4 /24 prefix belongs to another account"));

        // both prefixes colliding reports both without leaking any IP
        let both_err = db.claim_egress_checked("198.51.100.99 2001:db8:0:abcd::99", "offline:b", 24, 48).unwrap_err();
        assert_eq!(both_err, EgressConflict::Prefix { v4: true, v6: true, v4_prefix: 24, v6_prefix: 48 });
        assert!(both_err.reason().contains("IPv4 /24, IPv6 /48"));

        // IPv4-mapped IPv6 does not bypass IPv4 checks and does not count as native IPv6
        assert!(!has_ipv6("198.51.100.7"));
        assert!(!has_ipv6("::ffff:198.51.100.99"));
        assert!(has_ipv6("198.51.100.68 2001:db8:0:f011::a01f"));
        assert_eq!(
            db.claim_egress_checked("::ffff:198.51.100.99", "offline:b", 24, 48),
            Err(EgressConflict::Prefix { v4: true, v6: false, v4_prefix: 24, v6_prefix: 48 })
        );

        // different /48 inside the same /32: refused at /32, allowed at /48
        assert_eq!(
            db.claim_egress_checked("203.0.113.10 2001:db8:5:f011::1", "offline:b", 24, 32),
            Err(EgressConflict::Prefix { v4: false, v6: true, v4_prefix: 24, v6_prefix: 32 })
        );
        assert_eq!(db.claim_egress_checked("203.0.113.10 2001:db8:5:f011::1", "offline:b", 24, 48), Ok(()));
        assert_eq!(egress_prefix_summary(a_addr, 24, 48), "198.51.100.0/24, 2001:db8::/48");
        assert_eq!(egress_prefix_summary("exit-a", 24, 48), "");

        // forget_egress matches either a full dual-stack string or one IP inside it
        assert!(db.forget_egress("2001:db8:5:f011::1"));
        assert!(!db.forget_egress("2001:db8:5:f011::1"));
        assert!(db.forget_egress("198.51.100.68   2001:db8:0:f011::a01f"));
    }

    #[test]
    fn claiming_an_egress_waits_for_another_writer() {
        // A second connection (the tests' own, or someone with the sqlite3 shell) holds the write lock for a moment.
        let path = std::env::temp_dir().join(format!("tazzy-busy-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Db::open(&path).unwrap();
        let other = Connection::open(&path).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            other.execute_batch("COMMIT").unwrap();
        });
        assert_eq!(db.claim_egress_checked("198.51.100.7 2001:db8:1::7", "offline:a", 24, 48), Ok(()));
        release.join().unwrap();
        drop(db);
        for end in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{end}", path.display()));
        }
    }

    #[test]
    fn config_changes_between_starts_do_not_collide() {
        use crate::config::Config;
        let cfg = |workers: &str| -> Config {
            toml::from_str(&format!(
                "server = \"s\"\nunique_egress = false\n[[route]]\nid = \"r\"\n{workers}\n[[farm]]\nid = \"f\"\nworker = \"{}\"\nblock = [0, 0, 0]\nadapter = \"a\"\naction = \"x\"\n\
                 [adapter.a]\ngauge = {{ item = {{ name = \"n\" }}, lore = \"l\" }}\n[[adapter.a.action.x]]\nclick = {{ item = \"i\" }}\n",
                workers.split('"').nth(1).unwrap()
            ))
            .unwrap()
        };
        let worker = |id: &str, account: &str| format!("[[worker]]\nid = \"{id}\"\naccount = \"offline:{account}\"\nroute = \"r\"\n");
        let db = Db::open(Path::new(":memory:")).unwrap();
        db.sync(&cfg(&(worker("a", "one") + &worker("b", "two"))));
        db.set_worker_mode("b", "paused");
        let due = db.farm("f").next_due_at;
        // accounts swapped between the two workers
        db.sync(&cfg(&(worker("a", "two") + &worker("b", "one"))));
        assert_eq!(db.worker_mode("b"), "paused");
        // a worker renamed, keeping its account; the other removed and its account given away
        db.sync(&cfg(&(worker("c", "two") + &worker("a", "one"))));
        assert_eq!(db.worker_mode("c"), "active");
        assert_eq!(db.farm("f").next_due_at, due, "a farm that stays keeps its schedule");
        let n: i64 = db.with(|c| c.query_row("SELECT count(*) FROM workers", [], |r| r.get(0)));
        assert_eq!(n, 2);
    }

    #[test]
    fn positions_that_are_not_numbers_are_not_stored() {
        let db = db();
        let row = |d: f64| Observation { worker: "w", uuid: "u", name: None, dimension: "d", distance: d, horizontal: 1.0, vertical: 0.0, closing: None, level: "CLEAR" };
        db.observe(&[row(f64::NAN), row(5.0), row(f64::INFINITY)]);
        let n: i64 = db.with(|c| c.query_row("SELECT count(*) FROM player_observations", [], |r| r.get(0)));
        assert_eq!(n, 1);
        assert_eq!(db.last_lifecycle(), None);
        db.log(None, None, &Msg::Started { version: "t" });
        assert_eq!(db.last_lifecycle().as_deref(), Some("Started"));
        db.log(None, None, &Msg::Stopped);
        assert_eq!(db.last_lifecycle().as_deref(), Some("Stopped"));
    }

    #[test]
    fn audit_rows_are_typed_and_unique() {
        let db = db();
        db.log(Some("w"), Some("corr"), &Msg::ConnectionChanged { connected: true, reason: "" });
        db.log(None, None, &Msg::Started { version: "t" });
        let rows: Vec<(String, String, Option<String>)> = db.with(|c| {
            c.prepare("SELECT type, body, correlation_id FROM audit_events ORDER BY id")?.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect()
        });
        assert_eq!(rows[0].0, "ConnectionChanged");
        assert!(rows[0].1.contains("\"connected\":true"));
        assert_eq!(rows[0].2.as_deref(), Some("corr"));
        assert_eq!(rows[1].0, "Started");
    }

    #[test]
    fn migrations_run_once_and_state_survives_reopen() {
        let path = std::env::temp_dir().join(format!("tazzy-test-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        Db::open(&path).unwrap().log(None, None, &Msg::Start);
        Db::open(&path).unwrap().log(None, None, &Msg::Pause);
        let n: i64 = Db::open(&path).unwrap().with(|c| c.query_row("SELECT count(*) FROM audit_events", [], |r| r.get(0)));
        assert_eq!(n, 2);
        for ext in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{ext}", path.display()));
        }
    }

    #[test]
    fn balance_and_delayed_schedule_persist() {
        let db = db();
        assert_eq!(db.account_balance("w"), None);
        db.set_account_balance("w", 463_000.0, "$463K");
        assert_eq!(db.account_balance("w"), Some((463_000.0, "$463K".into())));
        db.set_account_balance("w", f64::NAN, "$NaN");
        assert_eq!(db.account_balance("w"), Some((463_000.0, "$463K".into())));
        db.farm_failed("f", "NEEDS_OPERATOR", "boom", 123, true);
        let target = now_ms() + 300_000;
        db.farm_schedule("f", target);
        let row = db.farm("f");
        assert_eq!((row.state.as_str(), row.next_due_at, row.retries, row.reason), ("WAITING", target, 0, None));
    }

    #[test]
    fn multi_profiles_persist_and_delete() {
        let db = db();
        let row = MultiProfileRow {
            id: "prof-1".into(),
            name: "Main Fleet".into(),
            server: "play.example.com:25565".into(),
            account_ids: vec!["acc-1".into(), "acc-2".into()],
            proxy_mode: "account_pin".into(),
            manual_route_id: None,
            pacing_preset: "balanced".into(),
            connect_delay_ms: 3000,
            max_concurrent: 2,
            auto_reconnect: true,
            auto_login_enabled: true,
            auto_login_password_enc: Some(vec![1, 2, 3]),
            auto_accept_json: "{}".into(),
            packet_policy_json: "{}".into(),
            quick_actions_json: "[]".into(),
            captcha_enabled: false,
            created_at: 100,
            updated_at: 200,
        };
        db.upsert_multi_profile(&row);
        let got = db.get_multi_profile("prof-1").unwrap();
        assert_eq!(got.name, "Main Fleet");
        assert_eq!(got.account_ids, vec!["acc-1".to_string(), "acc-2".to_string()]);
        assert_eq!(got.auto_login_password_enc, Some(vec![1, 2, 3]));
        assert_eq!(db.list_multi_profiles().len(), 1);
        assert!(db.delete_multi_profile("prof-1"));
        assert!(db.get_multi_profile("prof-1").is_none());
    }

    #[test]
    fn egress_owner_migrations_prevent_self_collision() {
        let db = db();
        let prism_hex = "0123456789abcdef0123456789abcdef";
        db.claim_egress("203.0.113.10", &format!("prism:{prism_hex}"));
        db.claim_egress("198.51.100.20", "offline:Steve");
        db.claim_egress("192.0.2.30", "microsoft:alice@example.com");

        let moved = db.migrate_legacy_egress_owners();
        assert_eq!(moved, 2);
        assert_eq!(db.egress_owner("203.0.113.10").as_deref(), Some("uuid:0123456789abcdef0123456789abcdef"));
        let expected_steve = format!(
            "uuid:{}",
            crate::accounts::offline_uuid("Steve").replace('-', "").to_ascii_lowercase()
        );
        assert_eq!(db.egress_owner("198.51.100.20"), Some(expected_steve.clone()));
        assert!(db.claim_egress_checked("198.51.100.20", &expected_steve, 24, 48).is_ok());

        // Microsoft account migrates once UUID loads and persists player_uuid across restarts.
        let alice_hex = "fedcba9876543210fedcba9876543210";
        let alice_uuid = format!("uuid:{alice_hex}");
        assert_eq!(db.account_uuid("microsoft:alice@example.com"), None);
        db.set_account_uuid("microsoft:alice@example.com", "FEDCBA98-7654-3210-FEDC-BA9876543210");
        assert_eq!(db.account_uuid("microsoft:alice@example.com").as_deref(), Some(alice_hex));
        assert_eq!(db.migrate_egress_owner("microsoft:alice@example.com", &alice_uuid), 1);
        assert_eq!(db.egress_owner("192.0.2.30").as_deref(), Some(alice_uuid.as_str()));
        assert!(db.claim_egress_checked("192.0.2.30", &alice_uuid, 24, 48).is_ok());

        // Partial migration recovery: `migrate_legacy_egress_owners` uses persisted `accounts.player_uuid`.
        let bob_hex = "00112233445566778899aabbccddeeff";
        let bob_uuid = format!("uuid:{bob_hex}");
        db.claim_egress("198.18.0.40", "microsoft:bob@example.com");
        db.set_account_uuid("microsoft:bob@example.com", "00112233-4455-6677-8899-AABBCCDDEEFF");
        assert_eq!(db.migrate_legacy_egress_owners(), 1);
        assert_eq!(db.egress_owner("198.18.0.40").as_deref(), Some(bob_uuid.as_str()));
        assert!(db.claim_egress_checked("198.18.0.40", &bob_uuid, 24, 48).is_ok());
    }

    #[test]
    fn route_delete_retains_proxy_and_clear_expired_keeps_active() {
        let db = db();
        let route = ManagedRouteRow {
            id: "r-del".into(),
            label: "Del".into(),
            proxy_enc: None,
            proxy_redacted: "host route".into(),
            check_cmd: Vec::new(),
            check_urls: Vec::new(),
            auto_check: false,
            expect: None,
            expect_fallback: None,
            allow_any_client_ip: false,
            created_at: 1,
            updated_at: 1,
        };
        db.upsert_managed_route(&route);
        let mk_acc = |id: &str, pin_mode: &str, status: &str| VaultAccountRow {
            id: id.into(),
            kind: "session".into(),
            username: format!("User_{id}"),
            player_uuid: "0123456789abcdef0123456789abcdef".into(),
            label: String::new(),
            secret_enc: None,
            route_id: Some("r-del".into()),
            pin_mode: pin_mode.into(),
            pinned_egress: None,
            last_status: status.into(),
            last_checked_at: None,
            created_at: 1,
            updated_at: 1,
        };
        db.upsert_vault_account(&mk_acc("a-strict", "strict_pin", "expired"));
        db.upsert_vault_account(&mk_acc("a-proxy", "proxy", "expired"));

        assert!(db.delete_managed_route("r-del"));
        let strict = db.get_vault_account("a-strict").unwrap();
        let proxy = db.get_vault_account("a-proxy").unwrap();
        assert_eq!(strict.pin_mode, "strict_pin");
        assert_eq!(strict.route_id, None);
        assert_eq!(proxy.pin_mode, "proxy");
        assert_eq!(proxy.route_id, None);

        // Clearing expired accounts must preserve the currently active account even if expired.
        let removed = db.clear_expired_vault_accounts(Some("a-proxy"));
        assert_eq!(removed, 1);
        assert!(db.get_vault_account("a-strict").is_none());
        assert!(db.get_vault_account("a-proxy").is_some());

        // Targeted auth/secret/identity updates preserve pin columns and never resurrect deleted rows (A-R7-H1).
        assert!(db.update_vault_account_pin("a-proxy", Some("r-new"), "strict_pin", Some("203.0.113.9")));
        assert!(db.update_vault_account_auth("a-proxy", "NewName", "fedcba9876543210fedcba9876543210", Some(&[9, 8]), "valid", 42));
        let after = db.get_vault_account("a-proxy").unwrap();
        assert_eq!(after.username, "NewName");
        assert_eq!(after.pin_mode, "strict_pin");
        assert_eq!(after.route_id.as_deref(), Some("r-new"));
        assert_eq!(after.pinned_egress.as_deref(), Some("203.0.113.9"));
        assert_eq!(after.secret_enc.as_deref(), Some(&[9u8, 8][..]));
        assert!(db.update_vault_account_secret("a-proxy", &[7, 6]));
        assert_eq!(db.get_vault_account("a-proxy").unwrap().pin_mode, "strict_pin");
        assert!(db.update_vault_account_identity("a-proxy", "Renamed", "fedcba9876543210fedcba9876543210", "lbl"));
        let renamed = db.get_vault_account("a-proxy").unwrap();
        assert_eq!(renamed.label, "lbl");
        assert_eq!(renamed.pin_mode, "strict_pin");
        assert!(!db.update_vault_account_auth("a-strict", "Ghost", "00000000000000000000000000000000", Some(&[1]), "valid", 99));
        assert!(db.get_vault_account("a-strict").is_none(), "UPDATE must never resurrect deleted account");

        // Checked route insert drops deleted managed route to NULL while keeping pin_mode fail-closed (A-R8-M2).
        let ghost_route_acc = VaultAccountRow {
            id: "a-sess".into(),
            kind: "session".into(),
            username: "SessUser".into(),
            player_uuid: "11111111222233334444555566667777".into(),
            label: "Session".into(),
            secret_enc: Some(vec![1, 2]),
            route_id: Some("r-deleted".into()),
            pin_mode: "proxy".into(),
            pinned_egress: None,
            last_status: "valid".into(),
            last_checked_at: Some(10),
            created_at: 10,
            updated_at: 10,
        };
        let inserted = db.insert_vault_account_checked_route(&ghost_route_acc, false);
        assert_eq!(inserted.pin_mode, "proxy");
        assert_eq!(inserted.route_id, None, "deleted route_id must not be persisted");

        // Atomic OAuth upsert preserves existing pin_mode, route_id, label, and merged secret bytes.
        let oa_first = db
            .upsert_oauth_account_atomic("microsoft", "MsUser", "aaaa1111-bbbb-2222-cccc-3333dddd4444", "Microsoft", Some("r-deleted"), false, |_| Ok(vec![42]))
            .unwrap();
        assert_eq!(oa_first.pin_mode, "proxy");
        assert_eq!(oa_first.route_id, None);
        assert!(db.update_vault_account_pin(&oa_first.id, None, "strict_pin", Some("198.51.100.5")));
        assert!(db.update_vault_account_identity(&oa_first.id, "MsUser", &oa_first.player_uuid, "CustomLabel"));
        let oa_reauth = db
            .upsert_oauth_account_atomic("microsoft", "MsUserNew", "aaaa1111bbbb2222cccc3333dddd4444", "Microsoft", Some("r-new"), true, |prev| {
                assert_eq!(prev, Some(&[42u8][..]));
                Ok(vec![42, 99])
            })
            .unwrap();
        assert_eq!(oa_reauth.id, oa_first.id);
        assert_eq!(oa_reauth.username, "MsUserNew");
        assert_eq!(oa_reauth.label, "CustomLabel");
        assert_eq!(oa_reauth.pin_mode, "strict_pin");
        assert_eq!(oa_reauth.route_id, None, "re-auth must not auto-attach route onto orphaned strict_pin account");
        assert_eq!(oa_reauth.secret_enc.as_deref(), Some(&[42u8, 99][..]));

        // Modrinth account kind is accepted by vault_accounts schema migration and deduplicates on UUID.
        let mr_first = db
            .upsert_oauth_account_atomic("modrinth", "ModrinthAlt", "bbbb1111-2222-3333-4444-555566667777", "Modrinth App", None, false, |_| Ok(vec![7]))
            .unwrap();
        assert_eq!(mr_first.kind, "modrinth");
        assert_eq!(mr_first.label, "Modrinth App");
        let mr_again = db
            .upsert_oauth_account_atomic("modrinth", "ModrinthAlt2", "bbbb1111222233334444555566667777", "Modrinth App", None, false, |prev| {
                assert_eq!(prev, Some(&[7u8][..]));
                Ok(vec![7, 8])
            })
            .unwrap();
        assert_eq!(mr_again.id, mr_first.id);
        assert_eq!(mr_again.username, "ModrinthAlt2");
    }
}
