//! SQLite. Only keyed hashes of people, hashes of secrets, endpoint ids and
//! device names are kept.

use crate::util::{now, same, sha256_hex};
use parking_lot::Mutex;
use rusqlite::{params, Connection, OptionalExtension};
use std::path::Path;

pub const MAX_DEVICES: i64 = 64;
const MAX_LOGINS: i64 = 5000;
const MAX_CHALLENGES: i64 = 20000;
const CHALLENGE_LIFE: u64 = 120;

pub struct Store {
    db: Mutex<Connection>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Poll {
    /// Not scanned or not confirmed yet.
    Wait,
    Denied,
    /// Signed in: a token, shown only once.
    Ready {
        account: String,
    },
}

#[derive(Debug, Clone)]
pub struct Session {
    pub account: String,
    pub endpoint: String,
}

pub struct Login {
    pub id: String,
    pub endpoint: String,
    pub name: String,
}

pub struct DeviceRow {
    pub endpoint: String,
    pub name: String,
    pub seen_at: u64,
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS logins (
  id TEXT PRIMARY KEY, state_hash TEXT NOT NULL UNIQUE, poll_hash TEXT NOT NULL,
  endpoint TEXT NOT NULL, name TEXT NOT NULL, status TEXT NOT NULL,
  account TEXT, confirm_hash TEXT, expires_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS challenges (c TEXT PRIMARY KEY, expires_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS tokens (
  hash TEXT PRIMARY KEY, account TEXT NOT NULL, endpoint TEXT NOT NULL,
  expires_at INTEGER NOT NULL, revoked INTEGER NOT NULL DEFAULT 0);
CREATE TABLE IF NOT EXISTS devices (
  endpoint TEXT PRIMARY KEY, account TEXT NOT NULL, name TEXT NOT NULL, seen_at INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS devices_account ON devices(account);
CREATE INDEX IF NOT EXISTS tokens_account ON tokens(account);
";

impl Store {
    pub fn open(dir: Option<&Path>) -> Result<Self, String> {
        let db = match dir {
            Some(dir) => {
                std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
                Connection::open(dir.join("login.db"))
            }
            None => Connection::open_in_memory(),
        }
        .map_err(|e| e.to_string())?;
        db.busy_timeout(std::time::Duration::from_secs(5))
            .map_err(|e| e.to_string())?;
        db.execute_batch(SCHEMA).map_err(|e| e.to_string())?;
        Ok(Self { db: Mutex::new(db) })
    }

    /// Forget everything that ran out.
    pub fn sweep(&self) {
        let db = self.db.lock();
        let t = now();
        for sql in [
            "DELETE FROM logins WHERE expires_at < ?1",
            "DELETE FROM challenges WHERE expires_at < ?1",
            "DELETE FROM tokens WHERE expires_at < ?1 OR revoked = 1",
        ] {
            let _ = db.execute(sql, params![t as i64]);
        }
    }

    pub fn new_challenge(&self, c: &str) -> Result<(), String> {
        let db = self.db.lock();
        let n: i64 = db
            .query_row("SELECT COUNT(*) FROM challenges", [], |r| r.get(0))
            .map_err(e)?;
        if n >= MAX_CHALLENGES {
            return Err("busy".into());
        }
        db.execute(
            "INSERT INTO challenges VALUES (?1, ?2)",
            params![c, (now() + CHALLENGE_LIFE) as i64],
        )
        .map_err(e)?;
        Ok(())
    }

    /// A challenge works once.
    pub fn take_challenge(&self, c: &str) -> bool {
        let db = self.db.lock();
        let changed = db.execute(
            "DELETE FROM challenges WHERE c = ?1 AND expires_at >= ?2",
            params![c, now() as i64],
        );
        matches!(changed, Ok(1))
    }

    pub fn start_login(
        &self,
        l: &Login,
        state_hash: &str,
        poll_hash: &str,
        ttl: u64,
    ) -> Result<(), String> {
        let db = self.db.lock();
        let total: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM logins WHERE expires_at >= ?1",
                params![now() as i64],
                |r| r.get(0),
            )
            .map_err(e)?;
        let own: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM logins WHERE endpoint = ?1 AND expires_at >= ?2",
                params![l.endpoint, now() as i64],
                |r| r.get(0),
            )
            .map_err(e)?;
        if total >= MAX_LOGINS || own >= 5 {
            return Err("busy".into());
        }
        db.execute(
            "INSERT INTO logins (id,state_hash,poll_hash,endpoint,name,status,expires_at) VALUES (?1,?2,?3,?4,?5,'pending',?6)",
            params![l.id, state_hash, poll_hash, l.endpoint, l.name, (now() + ttl) as i64],
        )
        .map_err(e)?;
        Ok(())
    }

    /// The callback of WeChat: the state is spent here, once. Gives the login
    /// that waited for it.
    pub fn take_state(&self, state_hash: &str) -> Option<Login> {
        let db = self.db.lock();
        let changed = db
            .execute(
                "UPDATE logins SET status='exchanging' WHERE state_hash=?1 AND status='pending' AND expires_at >= ?2",
                params![state_hash, now() as i64],
            )
            .ok()?;
        if changed != 1 {
            return None;
        }
        db.query_row(
            "SELECT id,endpoint,name FROM logins WHERE state_hash=?1",
            params![state_hash],
            |r| {
                Ok(Login {
                    id: r.get(0)?,
                    endpoint: r.get(1)?,
                    name: r.get(2)?,
                })
            },
        )
        .ok()
    }

    pub fn fail_login(&self, id: &str) {
        let _ = self
            .db
            .lock()
            .execute("DELETE FROM logins WHERE id=?1", params![id]);
    }

    /// WeChat said who it is: now the person at the browser has to confirm.
    pub fn await_confirm(&self, id: &str, account: &str, confirm_hash: &str) -> bool {
        let r = self.db.lock().execute(
            "UPDATE logins SET status='confirm', account=?2, confirm_hash=?3 WHERE id=?1 AND status='exchanging'",
            params![id, account, confirm_hash],
        );
        matches!(r, Ok(1))
    }

    /// The confirmation page: yes or no, with the secret of that page.
    pub fn decide(&self, id: &str, confirm_token: &str, yes: bool) -> bool {
        let db = self.db.lock();
        let row: Option<(String, u64)> = db
            .query_row(
                "SELECT confirm_hash, expires_at FROM logins WHERE id=?1 AND status='confirm'",
                params![id],
                |r| Ok((r.get(0)?, r.get::<_, i64>(1)? as u64)),
            )
            .optional()
            .ok()
            .flatten();
        let Some((hash, expires)) = row else {
            return false;
        };
        if expires < now() || !same(&hash, &sha256_hex(confirm_token)) {
            return false;
        }
        let status = if yes { "confirmed" } else { "denied" };
        matches!(
            db.execute(
                "UPDATE logins SET status=?2, confirm_hash=NULL WHERE id=?1 AND status='confirm'",
                params![id, status]
            ),
            Ok(1)
        )
    }

    /// What the page shows while it waits for the confirmation.
    pub fn pending_view(&self, id: &str) -> Option<(String, String)> {
        self.db
            .lock()
            .query_row(
                "SELECT endpoint,name FROM logins WHERE id=?1 AND status='confirm'",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok()
    }

    /// The device asks. Only with the secret of its own login and the key it
    /// started with (checked by the caller against `endpoint_of`).
    pub fn endpoint_of(&self, id: &str, poll_hash: &str) -> Option<String> {
        let db = self.db.lock();
        let (endpoint, stored): (String, String) = db
            .query_row(
                "SELECT endpoint, poll_hash FROM logins WHERE id=?1 AND expires_at >= ?2",
                params![id, now() as i64],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok()?;
        same(&stored, poll_hash).then_some(endpoint)
    }

    /// The result is handed over once; then the login is gone.
    pub fn poll(&self, id: &str) -> Poll {
        let db = self.db.lock();
        let row: Option<(String, Option<String>)> = db
            .query_row(
                "SELECT status, account FROM logins WHERE id=?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .ok()
            .flatten();
        match row {
            Some((status, Some(account))) if status == "confirmed" => {
                let gone = db.execute(
                    "DELETE FROM logins WHERE id=?1 AND status='confirmed'",
                    params![id],
                );
                if matches!(gone, Ok(1)) {
                    Poll::Ready { account }
                } else {
                    Poll::Wait
                }
            }
            Some((status, _)) if status == "denied" => {
                let _ = db.execute("DELETE FROM logins WHERE id=?1", params![id]);
                Poll::Denied
            }
            _ => Poll::Wait,
        }
    }

    pub fn add_token(
        &self,
        hash: &str,
        account: &str,
        endpoint: &str,
        ttl: u64,
    ) -> Result<(), String> {
        self.db
            .lock()
            .execute(
                "INSERT INTO tokens (hash,account,endpoint,expires_at) VALUES (?1,?2,?3,?4)",
                params![hash, account, endpoint, (now() + ttl) as i64],
            )
            .map_err(e)?;
        Ok(())
    }

    pub fn session(&self, hash: &str) -> Option<Session> {
        self.db
            .lock()
            .query_row(
                "SELECT account, endpoint FROM tokens WHERE hash=?1 AND revoked=0 AND expires_at >= ?2",
                params![hash, now() as i64],
                |r| Ok(Session { account: r.get(0)?, endpoint: r.get(1)? }),
            )
            .ok()
    }

    pub fn revoke(&self, hash: &str) {
        let _ = self
            .db
            .lock()
            .execute("UPDATE tokens SET revoked=1 WHERE hash=?1", params![hash]);
    }

    /// A device proved its key: it belongs to this account now.
    pub fn register(&self, account: &str, endpoint: &str, name: &str) -> Result<(), String> {
        let db = self.db.lock();
        let n: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM devices WHERE account=?1 AND endpoint<>?2",
                params![account, endpoint],
                |r| r.get(0),
            )
            .map_err(e)?;
        if n >= MAX_DEVICES {
            return Err("too_many".into());
        }
        db.execute(
            "INSERT INTO devices (endpoint,account,name,seen_at) VALUES (?1,?2,?3,?4)
             ON CONFLICT(endpoint) DO UPDATE SET account=?2, name=?3, seen_at=?4",
            params![endpoint, account, name, now() as i64],
        )
        .map_err(e)?;
        Ok(())
    }

    pub fn devices(&self, account: &str) -> Vec<DeviceRow> {
        let db = self.db.lock();
        let Ok(mut q) = db.prepare(
            "SELECT endpoint,name,seen_at FROM devices WHERE account=?1 ORDER BY name,endpoint",
        ) else {
            return Vec::new();
        };
        q.query_map(params![account], |r| {
            Ok(DeviceRow {
                endpoint: r.get(0)?,
                name: r.get(1)?,
                seen_at: r.get::<_, i64>(2)? as u64,
            })
        })
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default()
    }

    /// Only a device of this very account can be removed.
    pub fn remove_device(&self, account: &str, endpoint: &str) -> bool {
        matches!(
            self.db.lock().execute(
                "DELETE FROM devices WHERE endpoint=?1 AND account=?2",
                params![endpoint, account]
            ),
            Ok(1)
        )
    }

    /// Everything about one account: devices and tokens.
    pub fn delete_account(&self, account: &str) {
        let db = self.db.lock();
        for sql in [
            "DELETE FROM devices WHERE account=?1",
            "DELETE FROM tokens WHERE account=?1",
            "DELETE FROM logins WHERE account=?1",
        ] {
            let _ = db.execute(sql, params![account]);
        }
    }

    /// For tests: how many rows a table holds.
    pub fn count(&self, table: &str) -> i64 {
        self.db
            .lock()
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap_or(-1)
    }
}

fn e(err: rusqlite::Error) -> String {
    err.to_string()
}
