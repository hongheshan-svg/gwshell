//! The opt-in "also dim the monitors during the privacy screen", Windows
//! only. Kept apart from the other host settings: it grants nothing and the
//! unattended service does not read it.

use crate::database::Database;
use serde::Serialize;

const KEY: &str = "remote_dim_monitors";

#[derive(Debug, Clone, Copy, Serialize)]
pub struct DimStatus {
    /// Only Windows can do it.
    pub supported: bool,
    pub enabled: bool,
}

pub fn status(db: &Database) -> Result<DimStatus, String> {
    let enabled = db.load_app_setting_key(KEY)?.as_deref() == Some("true");
    Ok(DimStatus {
        supported: cfg!(windows),
        enabled: enabled && cfg!(windows),
    })
}

pub fn save(db: &Database, on: bool) -> Result<(), String> {
    if on && !cfg!(windows) {
        return Err("not_supported".into());
    }
    db.save_app_setting_key(KEY, if on { "true" } else { "false" })?;
    apply(on);
    Ok(())
}

/// At the start of hosting: take the setting, and put right what a crash of
/// an earlier run left dim.
pub fn on_start(db: &Database) {
    if let Ok(status) = status(db) {
        apply(status.enabled);
    }
    #[cfg(windows)]
    super::host::recover_dimming();
}

fn apply(_on: bool) {
    #[cfg(windows)]
    super::host::dimming::set_enabled(_on);
}
