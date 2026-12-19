//! Screenshots and recordings of remote screens, written piece by piece. The
//! window only gets to fill files made here, not to name a path of its own.

use super::bulk::numbered;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::File;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Png,
    Mp4,
    Webm,
}

#[derive(Debug, Serialize)]
pub struct Saving {
    pub id: String,
    pub path: PathBuf,
}

static OPEN: LazyLock<Mutex<HashMap<String, Arc<Mutex<File>>>>> = LazyLock::new(Mutex::default);

impl Kind {
    fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Mp4 => "mp4",
            Self::Webm => "webm",
        }
    }

    fn folder(self) -> Option<PathBuf> {
        let own = match self {
            Self::Png => dirs::picture_dir(),
            _ => dirs::video_dir(),
        };
        Some(own.or_else(dirs::download_dir)?.join("GWShell"))
    }
}

/// The other computer picks its name, which is part of the title.
fn file_stem(title: &str) -> String {
    let clean = |c: char| {
        if c.is_control() || r#"<>:"/\|?*"#.contains(c) {
            '_'
        } else {
            c
        }
    };
    let stem: String = title.chars().map(clean).take(80).collect();
    // A leading dot would hide the file.
    format!("GWShell {}", stem.trim())
}

pub fn begin(kind: Kind, title: &str) -> Result<Saving, String> {
    begin_in(&kind.folder().ok_or("no folder to save to")?, kind, title)
}

fn begin_in(folder: &Path, kind: Kind, title: &str) -> Result<Saving, String> {
    std::fs::create_dir_all(folder).map_err(|e| e.to_string())?;
    let name = format!("{}.{}", file_stem(title), kind.extension());
    for attempt in 0..1000 {
        let path = numbered(folder, &name, attempt);
        match File::create_new(&path) {
            Ok(file) => {
                let id = uuid::Uuid::new_v4().to_string();
                OPEN.lock().insert(id.clone(), Arc::new(Mutex::new(file)));
                return Ok(Saving { id, path });
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    Err("too many files with that name".into())
}

pub fn append(id: &str, data: &[u8]) -> Result<(), String> {
    let file = OPEN.lock().get(id).cloned().ok_or("nothing to write to")?;
    let result = file.lock().write_all(data);
    result.map_err(|e| e.to_string())
}

pub fn finish(id: &str) {
    OPEN.lock().remove(id);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pieces_end_up_in_one_new_file() {
        let folder = tempfile::tempdir().unwrap();
        let title = "../a:b\n 12.30";
        let first = begin_in(folder.path(), Kind::Mp4, title).unwrap();
        let second = begin_in(folder.path(), Kind::Mp4, title).unwrap();
        assert_eq!(first.path.parent(), Some(folder.path()));
        assert_eq!(
            first.path.file_name().unwrap().to_str(),
            Some("GWShell .._a_b_ 12.30.mp4")
        );
        assert_ne!(first.path, second.path);
        append(&first.id, b"one").unwrap();
        append(&first.id, b"two").unwrap();
        finish(&first.id);
        assert!(append(&first.id, b"late").is_err());
        assert_eq!(std::fs::read(&first.path).unwrap(), b"onetwo");
        finish(&second.id);
    }
}
