//! Texts the system shows for the app, in its language.

/// Whether the app speaks English, for texts shown by the system.
pub fn english(db: &crate::database::Database) -> bool {
    db.load_app_settings()
        .ok()
        .flatten()
        .and_then(|json| serde_json::from_str::<serde_json::Value>(&json).ok())
        .and_then(|settings| Some(settings.get("language")?.as_str()?.starts_with(['e', 'E'])))
        .unwrap_or(false)
}
