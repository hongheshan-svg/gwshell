//! Darkening a display through its colour ramps. The output goes dark while
//! the picture a capture reads stays as it is. Nothing here is permanent:
//! the ramps are put back when this is dropped.

/// One colour ramp of a display.
#[derive(Clone, Debug, PartialEq)]
pub struct Ramp {
    pub red: Vec<u16>,
    pub green: Vec<u16>,
    pub blue: Vec<u16>,
}

impl Ramp {
    fn black(&self) -> Self {
        Self {
            red: vec![0; self.red.len()],
            green: vec![0; self.green.len()],
            blue: vec![0; self.blue.len()],
        }
    }

    /// What to put back later. All black is what a crash may have left, and
    /// nothing anyone wants to see again.
    fn worth_restoring(self) -> Self {
        if self != self.black() {
            return self;
        }
        let plain = |len: usize| -> Vec<u16> {
            let last = len.saturating_sub(1).max(1);
            (0..len).map(|i| (i * 65_535 / last) as u16).collect()
        };
        Self {
            red: plain(self.red.len()),
            green: plain(self.green.len()),
            blue: plain(self.blue.len()),
        }
    }
}

/// The displays that have ramps to set.
pub trait Ramps: Send {
    fn displays(&mut self) -> Vec<u32>;
    /// None when the display has no ramp, which some drivers and virtual
    /// displays do not.
    fn get(&mut self, display: u32) -> Option<Ramp>;
    fn set(&mut self, display: u32, ramp: &Ramp) -> Result<(), String>;
}

/// Black ramps on every display that takes them, until dropped.
pub struct Darkened<R: Ramps> {
    ramps: R,
    saved: Vec<(u32, Ramp)>,
}

impl<R: Ramps> Darkened<R> {
    /// Fails, and leaves nothing changed, unless every display went dark:
    /// one that can still be read is no privacy.
    pub fn start(mut ramps: R) -> Result<Self, String> {
        let mut saved = Vec::new();
        for display in ramps.displays() {
            let ramp = ramps.get(display).ok_or("no_privacy_screen")?;
            saved.push((display, ramp.worth_restoring()));
        }
        if saved.is_empty() {
            return Err("no_privacy_screen".into());
        }
        let mut this = Self { ramps, saved };
        for (display, ramp) in this.saved.clone() {
            // Dropping `this` on the way out puts back what went dark.
            this.ramps.set(display, &ramp.black())?;
        }
        Ok(this)
    }
}

impl<R: Ramps> Drop for Darkened<R> {
    fn drop(&mut self) {
        for (display, ramp) in &self.saved {
            // A second try, as a dark screen is the worst outcome.
            if self.ramps.set(*display, ramp).is_err() {
                let _ = self.ramps.set(*display, ramp);
            }
        }
    }
}

#[cfg(target_os = "linux")]
pub use x11::open;

#[cfg(target_os = "linux")]
mod x11 {
    use super::{Darkened, Ramp, Ramps};
    use crate::remote::host::linux::connect;
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command, Stdio};
    use x11rb::protocol::randr::ConnectionExt as _;
    use x11rb::rust_connection::RustConnection;

    struct Crtcs {
        connection: RustConnection,
        root: u32,
        /// Closing its input makes it set plain ramps again: for a crash.
        guard: Child,
    }

    impl Ramps for Crtcs {
        fn displays(&mut self) -> Vec<u32> {
            let resources = self
                .connection
                .randr_get_screen_resources_current(self.root);
            let Some(resources) = resources.ok().and_then(|c| c.reply().ok()) else {
                return vec![];
            };
            let time = resources.config_timestamp;
            resources
                .crtcs
                .into_iter()
                .filter(|crtc| {
                    // Only the ones that show something.
                    let info = self.connection.randr_get_crtc_info(*crtc, time);
                    info.ok()
                        .and_then(|c| c.reply().ok())
                        .is_some_and(|info| info.mode != 0 && !info.outputs.is_empty())
                })
                .collect()
        }

        fn get(&mut self, crtc: u32) -> Option<Ramp> {
            let size = self.connection.randr_get_crtc_gamma_size(crtc).ok()?;
            // Xvfb and some drivers answer 0: nothing to set.
            if size.reply().ok()?.size == 0 {
                return None;
            }
            let ramp = self.connection.randr_get_crtc_gamma(crtc).ok()?;
            let ramp = ramp.reply().ok()?;
            Some(Ramp {
                red: ramp.red,
                green: ramp.green,
                blue: ramp.blue,
            })
        }

        fn set(&mut self, crtc: u32, ramp: &Ramp) -> Result<(), String> {
            self.connection
                .randr_set_crtc_gamma(crtc, &ramp.red, &ramp.green, &ramp.blue)
                .map_err(|e| e.to_string())?
                .check()
                .map_err(|e| e.to_string())
        }
    }

    impl Drop for Crtcs {
        fn drop(&mut self) {
            // The ramps are back by now; the guard has nothing left to do.
            let _ = self.guard.kill();
            let _ = self.guard.wait();
        }
    }

    /// X keeps ramps after their client is gone, so a crash would leave the
    /// screen dark. This helper sets them plain as soon as its input closes.
    /// Nothing goes dark without it.
    fn guard(connection: &RustConnection, root: u32) -> Option<Child> {
        let resources = connection.randr_get_screen_resources_current(root);
        let resources = resources.ok()?.reply().ok()?;
        let found = Command::new("xrandr").arg("--version").output().ok()?;
        if !found.status.success() {
            return None;
        }
        let mut args = vec![String::from("sh")];
        for output in &resources.outputs {
            let info = connection.randr_get_output_info(*output, resources.config_timestamp);
            let info = info.ok()?.reply().ok()?;
            if info.crtc != 0 {
                args.push(String::from_utf8_lossy(&info.name).into_owned());
            }
        }
        Command::new("sh")
            .args([
                "-c",
                "read _; for o; do xrandr --output \"$o\" --gamma 1:1:1; done",
            ])
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            // Not stopped along with the app.
            .process_group(0)
            .spawn()
            .ok()
    }

    /// Blacks out every display that has a ramp.
    pub fn open() -> Result<Darkened<impl Ramps>, String> {
        let (connection, root) = connect().map_err(|_| "no_privacy_screen".to_string())?;
        let guard = guard(&connection, root).ok_or("no_privacy_screen")?;
        Darkened::start(Crtcs {
            connection,
            root,
            guard,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    type Log = Arc<Mutex<Vec<(u32, bool)>>>;

    /// `fail` refuses to set that display.
    struct Fake {
        log: Log,
        fail: Option<u32>,
        blocked_once: bool,
    }

    fn ramp() -> Ramp {
        Ramp {
            red: vec![1, 2, 3],
            green: vec![4, 5, 6],
            blue: vec![7, 8, 9],
        }
    }

    impl Ramps for Fake {
        fn displays(&mut self) -> Vec<u32> {
            vec![1, 2]
        }
        fn get(&mut self, _: u32) -> Option<Ramp> {
            Some(ramp())
        }
        fn set(&mut self, display: u32, set: &Ramp) -> Result<(), String> {
            let black = set.red.iter().all(|v| *v == 0);
            if self.fail == Some(display) && black {
                return Err("refused".into());
            }
            if self.blocked_once && !black {
                self.blocked_once = false;
                return Err("busy".into());
            }
            self.log.lock().unwrap().push((display, black));
            Ok(())
        }
    }

    fn fake(log: &Log, fail: Option<u32>, blocked_once: bool) -> Fake {
        Fake {
            log: log.clone(),
            fail,
            blocked_once,
        }
    }

    #[test]
    fn goes_dark_and_comes_back() {
        let log = Log::default();
        let dark = Darkened::start(fake(&log, None, false)).unwrap();
        assert_eq!(*log.lock().unwrap(), [(1, true), (2, true)]);
        drop(dark);
        assert_eq!(
            *log.lock().unwrap(),
            [(1, true), (2, true), (1, false), (2, false)]
        );
    }

    #[test]
    fn a_failure_puts_back_what_went_dark() {
        let log = Log::default();
        assert!(Darkened::start(fake(&log, Some(2), false)).is_err());
        assert_eq!(*log.lock().unwrap(), [(1, true), (1, false), (2, false)]);
    }

    #[test]
    fn black_is_never_put_back() {
        assert_eq!(ramp().worth_restoring(), ramp());
        let plain = ramp().black().worth_restoring();
        assert_eq!(plain.red, [0, 32_767, 65_535]);
    }

    #[test]
    fn putting_back_is_tried_twice() {
        let log = Log::default();
        let dark = Darkened::start(fake(&log, None, false)).unwrap();
        // The next set that is not black fails once.
        let mut dark = dark;
        dark.ramps.blocked_once = true;
        drop(dark);
        let log = log.lock().unwrap();
        assert_eq!(log.iter().filter(|(_, black)| !black).count(), 2);
    }

    #[test]
    fn a_display_that_stays_readable_is_an_error() {
        struct Empty;
        impl Ramps for Empty {
            fn displays(&mut self) -> Vec<u32> {
                vec![1, 2]
            }
            fn get(&mut self, display: u32) -> Option<Ramp> {
                (display == 1).then(ramp)
            }
            fn set(&mut self, _: u32, _: &Ramp) -> Result<(), String> {
                panic!("nothing may go dark")
            }
        }
        assert_eq!(
            Darkened::start(Empty).err().as_deref(),
            Some("no_privacy_screen")
        );
    }
}
