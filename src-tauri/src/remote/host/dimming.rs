//! Lowering the backlight of the computer's monitors during the privacy
//! screen, on top of the cover that already hides the picture. Nothing here
//! is permanent: the old values are written to a journal before anything
//! changes, so a crash or a kill is put right at the next start.
//!
//! All of it runs on a thread of its own: monitors take 40 to 200 ms for a
//! call, and some never answer. The session never waits for it for long.

// Only Windows has monitors to dim here; the rest is for the tests.
#![cfg_attr(not(windows), allow(dead_code))]

use serde::{Deserialize, Serialize};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Duration;

/// The user's choice, kept here so the host side needs no settings plumbing.
static ENABLED: AtomicBool = AtomicBool::new(false);

pub fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::Release);
}

pub fn enabled() -> bool {
    ENABLED.load(Ordering::Acquire)
}

/// How long ending a session waits for the old brightness to come back. What
/// is not back by then stays in the journal.
const RESTORE_WAIT: Duration = Duration::from_millis(2500);
/// A monitor that stayed away this long is not touched when it returns: the
/// user may have set it since.
const MAX_AGE_S: u64 = 7 * 24 * 3600;
/// The brightness of a dark monitor.
const DARK: u32 = 0;

/// The monitors whose brightness can be read and set.
pub trait Panels: Send {
    /// Stable names of the monitors found now.
    fn list(&mut self) -> Vec<String>;
    /// None when it cannot be read, e.g. a monitor without DDC/CI.
    fn brightness(&mut self, id: &str) -> Option<u32>;
    fn set_brightness(&mut self, id: &str, value: u32) -> Result<(), String>;
}

/// One monitor's brightness before it was lowered.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Saved {
    pub id: String,
    pub brightness: u32,
    /// Unix seconds when it was saved.
    #[serde(default)]
    pub at: u64,
}

/// Where the old values are kept until they are back.
pub trait Journal: Send {
    fn load(&self) -> Vec<Saved>;
    fn store(&self, saved: &[Saved]);
}

/// Put back what the journal holds. Harmless to repeat. A monitor that is
/// not there keeps its entry for a while; one that refuses keeps it too.
pub fn restore_all(panels: &mut dyn Panels, journal: &dyn Journal, now: u64) {
    let saved = journal.load();
    if saved.is_empty() {
        return;
    }
    let present = panels.list();
    let mut left = Vec::new();
    for entry in saved {
        let fresh = now.saturating_sub(entry.at) < MAX_AGE_S;
        if !present.contains(&entry.id) {
            if fresh {
                left.push(entry);
            }
            continue;
        }
        // A second try, as a dark monitor is the worst outcome.
        let back = panels.set_brightness(&entry.id, entry.brightness).is_ok()
            || panels.set_brightness(&entry.id, entry.brightness).is_ok();
        if !back && fresh {
            left.push(entry);
        }
    }
    journal.store(&left);
}

/// Write the journal, then lower every monitor that can be read. Monitors
/// that refuse are put back at once; none of this fails the session.
pub fn dim(panels: &mut dyn Panels, journal: &dyn Journal, now: u64) {
    // What an earlier crash left comes first.
    restore_all(panels, journal, now);
    let mut saved = journal.load();
    let mut lower = Vec::new();
    for id in panels.list() {
        let Some(current) = panels.brightness(&id) else {
            continue;
        };
        // Still in the journal means the reading is already a dimmed one.
        if saved.iter().any(|s| s.id == id) {
            lower.push((id, false));
        } else if current != DARK {
            saved.push(Saved {
                id: id.clone(),
                brightness: current,
                at: now,
            });
            lower.push((id, true));
        }
    }
    if lower.is_empty() {
        return;
    }
    // Before the first change, or a crash would lose the values.
    journal.store(&saved);
    let mut kept = saved.clone();
    for (id, new) in lower {
        if panels.set_brightness(&id, DARK).is_err() {
            // It may have half-changed: put it back, and forget it.
            if let Some(entry) = saved.iter().find(|s| s.id == id) {
                let _ = panels.set_brightness(&id, entry.brightness);
            }
            // An old entry stays: that monitor may still be dark.
            if new {
                kept.retain(|s| s.id != id);
            }
        }
    }
    if kept.len() != saved.len() {
        journal.store(&kept);
    }
}

/// Dim monitors until dropped.
pub struct Dimming {
    stop: mpsc::Sender<()>,
    done: mpsc::Receiver<()>,
}

impl Dimming {
    /// Returns at once. `open` runs on the new thread, as listing monitors
    /// is slow as well.
    pub fn start<P: Panels + 'static>(
        open: impl FnOnce() -> P + Send + 'static,
        journal: impl Journal + 'static,
    ) -> Option<Self> {
        let (stop, stopped) = mpsc::channel::<()>();
        let (finished, done) = mpsc::channel();
        std::thread::Builder::new()
            .name("remote-dim".into())
            .spawn(move || {
                let mut panels = open();
                let now = unix_now();
                // A panic must not leave the monitors dark either.
                let _ = catch_unwind(AssertUnwindSafe(|| {
                    dim(&mut panels, &journal, now);
                    let _ = stopped.recv();
                }));
                let _ = catch_unwind(AssertUnwindSafe(|| {
                    restore_all(&mut panels, &journal, unix_now());
                }));
                let _ = finished.send(());
            })
            .ok()?;
        Some(Self { stop, done })
    }

    #[cfg(test)]
    fn wait_for(&self, limit: Duration) -> bool {
        self.done.recv_timeout(limit).is_ok()
    }
}

impl Drop for Dimming {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        let _ = self.done.recv_timeout(RESTORE_WAIT);
    }
}

pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The journal as a file in the app's data folder.
pub struct FileJournal {
    path: PathBuf,
}

impl FileJournal {
    pub fn new() -> Option<Self> {
        let path = dirs::data_local_dir()?
            .join("gwshell")
            .join("dim-journal.json");
        Some(Self { path })
    }
}

impl Journal for FileJournal {
    fn load(&self) -> Vec<Saved> {
        std::fs::read_to_string(&self.path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    fn store(&self, saved: &[Saved]) {
        if saved.is_empty() {
            let _ = std::fs::remove_file(&self.path);
            return;
        }
        let Ok(text) = serde_json::to_string(saved) else {
            return;
        };
        // Whole or not at all: a half-written journal would lose values.
        let temp = self.path.with_extension("tmp");
        if std::fs::write(&temp, text).is_ok() {
            let _ = std::fs::rename(&temp, &self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct World {
        /// Brightness of each monitor that is plugged in.
        monitors: HashMap<String, u32>,
        /// Refuses to be set.
        broken: Vec<String>,
        /// Cannot be read (no DDC/CI).
        unreadable: Vec<String>,
        journal: Vec<Saved>,
        /// Delay of every call, for time limit tests.
        slow: Duration,
    }
    type Shared = Arc<Mutex<World>>;

    struct Fake(Shared);
    impl Panels for Fake {
        fn list(&mut self) -> Vec<String> {
            let slow = self.0.lock().unwrap().slow;
            std::thread::sleep(slow);
            let mut ids: Vec<_> = self.0.lock().unwrap().monitors.keys().cloned().collect();
            ids.sort();
            ids
        }
        fn brightness(&mut self, id: &str) -> Option<u32> {
            let world = self.0.lock().unwrap();
            if world.unreadable.iter().any(|u| u == id) {
                return None;
            }
            world.monitors.get(id).copied()
        }
        fn set_brightness(&mut self, id: &str, value: u32) -> Result<(), String> {
            let mut world = self.0.lock().unwrap();
            if world.broken.iter().any(|b| b == id) {
                return Err("refused".into());
            }
            match world.monitors.get_mut(id) {
                Some(slot) => {
                    *slot = value;
                    Ok(())
                }
                None => Err("gone".into()),
            }
        }
    }
    struct Book(Shared);
    impl Journal for Book {
        fn load(&self) -> Vec<Saved> {
            self.0.lock().unwrap().journal.clone()
        }
        fn store(&self, saved: &[Saved]) {
            self.0.lock().unwrap().journal = saved.to_vec();
        }
    }

    fn world(monitors: &[(&str, u32)]) -> Shared {
        let world = World {
            monitors: monitors.iter().map(|(n, v)| (n.to_string(), *v)).collect(),
            ..Default::default()
        };
        Arc::new(Mutex::new(world))
    }
    fn level(world: &Shared, id: &str) -> u32 {
        world.lock().unwrap().monitors[id]
    }

    #[test]
    fn dims_and_restores() {
        let w = world(&[("a", 70), ("b", 30)]);
        dim(&mut Fake(w.clone()), &Book(w.clone()), 100);
        assert_eq!((level(&w, "a"), level(&w, "b")), (0, 0));
        assert_eq!(w.lock().unwrap().journal.len(), 2);
        restore_all(&mut Fake(w.clone()), &Book(w.clone()), 101);
        assert_eq!((level(&w, "a"), level(&w, "b")), (70, 30));
        assert!(w.lock().unwrap().journal.is_empty());
    }

    #[test]
    fn restoring_twice_is_harmless() {
        let w = world(&[("a", 70)]);
        dim(&mut Fake(w.clone()), &Book(w.clone()), 100);
        restore_all(&mut Fake(w.clone()), &Book(w.clone()), 101);
        w.lock().unwrap().monitors.insert("a".into(), 55);
        restore_all(&mut Fake(w.clone()), &Book(w.clone()), 102);
        // The user's own change after the first restore stays.
        assert_eq!(level(&w, "a"), 55);
    }

    #[test]
    fn a_crash_is_put_right_at_the_next_start() {
        let w = world(&[("a", 70)]);
        dim(&mut Fake(w.clone()), &Book(w.clone()), 100);
        // The process dies here: the monitor is dark, the journal remains.
        assert_eq!(level(&w, "a"), 0);
        restore_all(&mut Fake(w.clone()), &Book(w.clone()), 200);
        assert_eq!(level(&w, "a"), 70);
    }

    #[test]
    fn a_dimmed_reading_is_never_the_original() {
        let w = world(&[("a", 70)]);
        dim(&mut Fake(w.clone()), &Book(w.clone()), 100);
        // A second dim while the first is still in force, e.g. after a
        // refused restore: the journal keeps 70.
        w.lock().unwrap().broken.push("a".into());
        dim(&mut Fake(w.clone()), &Book(w.clone()), 101);
        assert_eq!(w.lock().unwrap().journal[0].brightness, 70);
        w.lock().unwrap().broken.clear();
        restore_all(&mut Fake(w.clone()), &Book(w.clone()), 102);
        assert_eq!(level(&w, "a"), 70);
    }

    #[test]
    fn a_dark_monitor_without_a_journal_is_left_alone() {
        let w = world(&[("a", 0)]);
        dim(&mut Fake(w.clone()), &Book(w.clone()), 100);
        assert!(w.lock().unwrap().journal.is_empty());
        assert_eq!(level(&w, "a"), 0);
    }

    #[test]
    fn a_failing_monitor_does_not_hurt_the_others() {
        let w = world(&[("a", 70), ("b", 30)]);
        w.lock().unwrap().broken.push("a".into());
        dim(&mut Fake(w.clone()), &Book(w.clone()), 100);
        assert_eq!((level(&w, "a"), level(&w, "b")), (70, 0));
        restore_all(&mut Fake(w.clone()), &Book(w.clone()), 101);
        assert_eq!(level(&w, "b"), 30);
    }

    #[test]
    fn monitors_that_cannot_be_read_are_skipped() {
        let w = world(&[("a", 70)]);
        w.lock().unwrap().unreadable.push("a".into());
        dim(&mut Fake(w.clone()), &Book(w.clone()), 100);
        assert_eq!(level(&w, "a"), 70);
        assert!(w.lock().unwrap().journal.is_empty());
    }

    #[test]
    fn an_unplugged_monitor_breaks_nothing_and_comes_back_right() {
        let w = world(&[("a", 70), ("b", 30)]);
        dim(&mut Fake(w.clone()), &Book(w.clone()), 100);
        w.lock().unwrap().monitors.remove("a");
        restore_all(&mut Fake(w.clone()), &Book(w.clone()), 101);
        assert_eq!(level(&w, "b"), 30);
        // Its entry waits for it.
        assert_eq!(w.lock().unwrap().journal.len(), 1);
        w.lock().unwrap().monitors.insert("a".into(), 0);
        restore_all(&mut Fake(w.clone()), &Book(w.clone()), 102);
        assert_eq!(level(&w, "a"), 70);
    }

    #[test]
    fn an_old_entry_is_dropped_instead_of_applied() {
        let w = world(&[("a", 0)]);
        w.lock().unwrap().journal = vec![Saved {
            id: "a".into(),
            brightness: 70,
            at: 1,
        }];
        restore_all(&mut Fake(w.clone()), &Book(w.clone()), MAX_AGE_S + 10);
        assert_eq!(level(&w, "a"), 70);
        // An absent monitor with an old entry is forgotten.
        w.lock().unwrap().monitors.clear();
        w.lock().unwrap().journal = vec![Saved {
            id: "z".into(),
            brightness: 70,
            at: 1,
        }];
        restore_all(&mut Fake(w.clone()), &Book(w.clone()), MAX_AGE_S + 10);
        assert!(w.lock().unwrap().journal.is_empty());
    }

    #[test]
    fn the_thread_restores_when_dropped() {
        let w = world(&[("a", 70)]);
        let (open, book) = (Fake(w.clone()), Book(w.clone()));
        let dimming = Dimming::start(move || open, book).unwrap();
        for _ in 0..100 {
            if level(&w, "a") == 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(level(&w, "a"), 0);
        drop(dimming);
        assert_eq!(level(&w, "a"), 70);
    }

    #[test]
    fn starting_never_waits_for_a_slow_monitor() {
        let w = world(&[("a", 70)]);
        w.lock().unwrap().slow = Duration::from_millis(600);
        let (open, book) = (Fake(w.clone()), Book(w.clone()));
        let began = std::time::Instant::now();
        let dimming = Dimming::start(move || open, book).unwrap();
        assert!(began.elapsed() < Duration::from_millis(300));
        // It finishes by itself in the background and restores on drop.
        drop(dimming);
        assert!(!w.lock().unwrap().monitors.is_empty());
    }

    #[test]
    fn a_hanging_monitor_cannot_hold_up_the_end() {
        let w = world(&[("a", 70)]);
        w.lock().unwrap().slow = Duration::from_secs(6);
        let (open, book) = (Fake(w.clone()), Book(w.clone()));
        let dimming = Dimming::start(move || open, book).unwrap();
        let began = std::time::Instant::now();
        drop(dimming);
        assert!(began.elapsed() < Duration::from_secs(4));
    }

    #[test]
    fn a_panic_still_restores() {
        struct Bomb(Shared);
        impl Panels for Bomb {
            fn list(&mut self) -> Vec<String> {
                Fake(self.0.clone()).list()
            }
            fn brightness(&mut self, id: &str) -> Option<u32> {
                Fake(self.0.clone()).brightness(id)
            }
            fn set_brightness(&mut self, id: &str, value: u32) -> Result<(), String> {
                if value == 0 {
                    Fake(self.0.clone()).set_brightness(id, value).ok();
                    panic!("boom");
                }
                Fake(self.0.clone()).set_brightness(id, value)
            }
        }
        let w = world(&[("a", 70)]);
        let (shared, book) = (w.clone(), Book(w.clone()));
        let dimming = Dimming::start(move || Bomb(shared), book).unwrap();
        assert!(dimming.wait_for(Duration::from_secs(3)));
        assert_eq!(level(&w, "a"), 70);
    }

    #[test]
    fn the_file_journal_survives_a_round_trip() {
        let dir = std::env::temp_dir().join(format!("gwdim_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let book = FileJournal {
            path: dir.join("j.json"),
        };
        assert!(book.load().is_empty());
        let saved = vec![Saved {
            id: "m".into(),
            brightness: 40,
            at: 5,
        }];
        book.store(&saved);
        assert_eq!(book.load(), saved);
        book.store(&[]);
        assert!(book.load().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn it_is_off_unless_asked() {
        assert!(!enabled());
    }
}
