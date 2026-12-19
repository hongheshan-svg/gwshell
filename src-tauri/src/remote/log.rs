//! Who has been connected to this computer, for its user to look up later.

use crate::database::Database;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::time::{SystemTime, UNIX_EPOCH};

const KEY: &str = "remote_log";
const KEPT: usize = 100;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Visit {
    pub id: String,
    pub name: String,
    /// Only looked.
    pub watch: bool,
    /// Came in with a one-time password.
    pub temporary: bool,
    /// Seconds since 1970.
    pub from: u64,
    /// Unset while it lasts, or if the app ended first.
    pub to: Option<u64>,
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Reading, changing and writing must not mix.
static CHANGE: Mutex<()> = Mutex::new(());

/// Latest first.
pub fn load(db: &Database) -> Result<Vec<Visit>, String> {
    Ok(db
        .load_app_setting_key(KEY)?
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default())
}

/// Add a visit, or replace it when it is known already.
pub fn record(db: &Database, visit: Visit) -> Result<(), String> {
    let _change = CHANGE.lock();
    let mut visits = load(db)?;
    match visits.iter_mut().find(|v| v.id == visit.id) {
        Some(known) => *known = visit,
        // Cleared in the meantime: the user wants it gone.
        None if visit.to.is_some() => return Ok(()),
        None => visits.insert(0, visit),
    }
    visits.truncate(KEPT);
    save(db, &visits)
}

pub fn clear(db: &Database) -> Result<(), String> {
    let _change = CHANGE.lock();
    save(db, &[])
}

fn save(db: &Database, visits: &[Visit]) -> Result<(), String> {
    let json = serde_json::to_string(visits).map_err(|e| e.to_string())?;
    db.save_app_setting_key(KEY, &json)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visits_are_kept_latest_first_and_not_forever() {
        let db = Database::new_in_memory_for_tests().unwrap();
        let visit = |n: usize, to| Visit {
            id: n.to_string(),
            name: "Ann".into(),
            watch: false,
            temporary: false,
            from: n as u64,
            to,
        };
        for n in 0..KEPT + 5 {
            record(&db, visit(n, None)).unwrap();
        }
        record(&db, visit(KEPT, Some(9))).unwrap();
        let visits = load(&db).unwrap();
        assert_eq!(visits.len(), KEPT);
        assert_eq!(visits[0], visit(KEPT + 4, None));
        assert_eq!(visits[4], visit(KEPT, Some(9)));
        clear(&db).unwrap();
        record(&db, visit(KEPT + 4, Some(9))).unwrap();
        assert_eq!(load(&db).unwrap(), []);
    }
}
