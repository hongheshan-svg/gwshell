//! The resolutions a display can take, and changing to one of them for a while.

use super::Size;

/// Holds one display. Dropping it puts the display back as it was found.
pub trait Resizer: Send {
    fn set(&mut self, size: Size) -> Result<(), String>;
}

/// The largest first, each once, and none too small to work with.
fn tidy(mut sizes: Vec<Size>) -> Vec<Size> {
    sizes.retain(|[w, h]| *w.max(h) >= 800 && *w.min(h) >= 600);
    sizes.sort_unstable_by_key(|[w, h]| std::cmp::Reverse((u64::from(*w) * u64::from(*h), *w)));
    sizes.dedup();
    sizes
}

#[cfg(target_os = "macos")]
pub use mac::{open, sizes};
#[cfg(windows)]
pub use win::{open, sizes};
#[cfg(target_os = "linux")]
pub use x11::{open, sizes};

#[cfg(target_os = "macos")]
mod mac {
    use super::{tidy, Resizer, Size};
    use objc2_core_foundation::{kCFBooleanTrue, CFDictionary, CFRetained, CFString, CFType};
    use objc2_core_graphics::{
        kCGDisplayShowDuplicateLowResolutionModes, CGDisplayCopyAllDisplayModes,
        CGDisplayCopyDisplayMode, CGDisplayMode, CGDisplaySetDisplayMode, CGError,
    };

    fn size(mode: &CGDisplayMode) -> Size {
        [
            CGDisplayMode::pixel_width(Some(mode)) as u32,
            CGDisplayMode::pixel_height(Some(mode)) as u32,
        ]
    }

    fn modes(display: u32) -> Vec<CFRetained<CGDisplayMode>> {
        // SAFETY: constants of the system, a dictionary of the documented
        // kind, and an array that is documented to hold display modes.
        let modes = unsafe {
            let Some(yes) = kCFBooleanTrue else {
                return vec![];
            };
            // Without it the sharp (Retina) modes are left out.
            let all = CFDictionary::<CFString, CFType>::from_slices(
                &[kCGDisplayShowDuplicateLowResolutionModes],
                &[yes.as_ref()],
            );
            let Some(modes) = CGDisplayCopyAllDisplayModes(display, Some(all.as_opaque())) else {
                return vec![];
            };
            modes.cast_unchecked::<CGDisplayMode>().to_vec()
        };
        modes
            .into_iter()
            .filter(|m| CGDisplayMode::is_usable_for_desktop_gui(Some(m)))
            .collect()
    }

    pub fn sizes(display: u32) -> Vec<Size> {
        tidy(modes(display).iter().map(|m| size(m)).collect())
    }

    struct Screen {
        display: u32,
        original: CFRetained<CGDisplayMode>,
        changed: bool,
    }

    // SAFETY: a display mode is an immutable description.
    unsafe impl Send for Screen {}

    fn set(display: u32, mode: &CGDisplayMode) -> Result<(), String> {
        // Lasts no longer than this app, should it crash.
        // SAFETY: a live display mode, and no options.
        match unsafe { CGDisplaySetDisplayMode(display, Some(mode), None) } {
            CGError::Success => Ok(()),
            error => Err(format!("resolution_failed: {}", error.0)),
        }
    }

    impl Resizer for Screen {
        fn set(&mut self, wanted: Size) -> Result<(), String> {
            let mode = modes(self.display)
                .into_iter()
                .filter(|m| size(m) == wanted)
                // Of the same pixels the one with the larger, sharper text,
                // then the fastest.
                .min_by(|a, b| {
                    let key = |m: &CGDisplayMode| {
                        let refresh = CGDisplayMode::refresh_rate(Some(m)) as i64;
                        (CGDisplayMode::width(Some(m)), -refresh)
                    };
                    key(a).cmp(&key(b))
                })
                .ok_or("resolution_failed")?;
            self.changed = true;
            set(self.display, &mode)
        }
    }

    impl Drop for Screen {
        fn drop(&mut self) {
            if self.changed {
                let _ = set(self.display, &self.original);
            }
        }
    }

    pub fn open(display: u32) -> Result<Box<dyn Resizer>, String> {
        Ok(Box::new(Screen {
            display,
            original: CGDisplayCopyDisplayMode(display).ok_or("resolution_failed")?,
            changed: false,
        }))
    }
}

#[cfg(windows)]
mod win {
    use super::super::windows_desktop::follow;
    use super::{tidy, Resizer, Size};
    use windows::core::{HSTRING, PCWSTR};
    use windows::Win32::Graphics::Gdi::{
        ChangeDisplaySettingsExW, EnumDisplaySettingsW, CDS_FULLSCREEN, CDS_TYPE, DEVMODEW,
        DISP_CHANGE_SUCCESSFUL, DM_DISPLAYFREQUENCY, DM_PELSHEIGHT, DM_PELSWIDTH,
        ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_MODE,
    };
    use windows_capture::monitor::Monitor;

    fn name(display: u32) -> Result<HSTRING, String> {
        let monitor = Monitor::from_index(display as usize).map_err(|e| e.to_string())?;
        let name = monitor.device_name().map_err(|e| e.to_string())?;
        Ok(HSTRING::from(name))
    }

    fn mode(name: &HSTRING, which: ENUM_DISPLAY_SETTINGS_MODE) -> Option<DEVMODEW> {
        let mut mode = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        // SAFETY: the name is NUL-terminated and `mode` states its size.
        let found = unsafe { EnumDisplaySettingsW(PCWSTR(name.as_ptr()), which, &mut mode) };
        found.as_bool().then_some(mode)
    }

    fn modes(name: &HSTRING) -> impl Iterator<Item = DEVMODEW> + '_ {
        (0..)
            .map_while(|index| mode(name, ENUM_DISPLAY_SETTINGS_MODE(index)))
            .filter(|m| m.dmBitsPerPel == 32)
    }

    fn size(mode: &DEVMODEW) -> Size {
        [mode.dmPelsWidth, mode.dmPelsHeight]
    }

    pub fn sizes(display: u32) -> Vec<Size> {
        match name(display) {
            Ok(name) => tidy(modes(&name).map(|m| size(&m)).collect()),
            Err(_) => vec![],
        }
    }

    struct Screen {
        name: HSTRING,
        original: DEVMODEW,
        changed: bool,
    }

    impl Screen {
        fn apply(&self, mode: &DEVMODEW, how: CDS_TYPE) -> Result<(), String> {
            follow();
            let mut mode = *mode;
            mode.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY;
            // SAFETY: the name is NUL-terminated and `mode` states its size.
            let result = unsafe {
                ChangeDisplaySettingsExW(PCWSTR(self.name.as_ptr()), Some(&mode), None, how, None)
            };
            if result == DISP_CHANGE_SUCCESSFUL {
                Ok(())
            } else {
                Err(format!("resolution_failed: {}", result.0))
            }
        }
    }

    impl Resizer for Screen {
        fn set(&mut self, wanted: Size) -> Result<(), String> {
            let mode = modes(&self.name)
                .filter(|m| size(m) == wanted)
                .max_by_key(|m| m.dmDisplayFrequency)
                .ok_or("resolution_failed")?;
            self.changed = true;
            // Never saved, so signing in again undoes it at the latest.
            self.apply(&mode, CDS_FULLSCREEN)
        }
    }

    impl Drop for Screen {
        fn drop(&mut self) {
            if self.changed {
                let _ = self.apply(&self.original, CDS_TYPE(0));
            }
        }
    }

    pub fn open(display: u32) -> Result<Box<dyn Resizer>, String> {
        let name = name(display)?;
        let original = mode(&name, ENUM_CURRENT_SETTINGS).ok_or("resolution_failed")?;
        Ok(Box::new(Screen {
            name,
            original,
            changed: false,
        }))
    }
}

#[cfg(target_os = "linux")]
mod x11 {
    use super::super::linux::{connect, monitors, MonitorInfo};
    use super::{tidy, Resizer, Size};
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command, Stdio};
    use x11rb::protocol::randr::ConnectionExt as _;

    /// An output, the mode it is in, and every mode with its size and speed.
    struct Output {
        name: String,
        current: u32,
        modes: Vec<(u32, Size, u32)>,
    }

    fn look(display: u32) -> Option<(Output, Vec<MonitorInfo>)> {
        let (connection, root) = connect().ok()?;
        let all = monitors(&connection, root).ok()?;
        let id = all.get(display as usize)?.output?;
        let known = connection.randr_get_screen_resources_current(root).ok()?;
        let known = known.reply().ok()?;
        let info = connection.randr_get_output_info(id, known.config_timestamp);
        let info = info.ok()?.reply().ok()?;
        let crtc = connection.randr_get_crtc_info(info.crtc, known.config_timestamp);
        let crtc = crtc.ok()?.reply().ok()?;
        // A turned screen lists its modes as if it were upright.
        let turned = crtc
            .rotation
            .contains(x11rb::protocol::randr::Rotation::ROTATE90)
            || crtc
                .rotation
                .contains(x11rb::protocol::randr::Rotation::ROTATE270);
        let listed = known.modes.iter().filter(|m| info.modes.contains(&m.id));
        let modes = listed
            .map(|m| {
                let (w, h) = (u32::from(m.width), u32::from(m.height));
                let dots = u64::from(m.htotal) * u64::from(m.vtotal);
                let speed = u64::from(m.dot_clock) * 1000 / dots.max(1);
                (m.id, if turned { [h, w] } else { [w, h] }, speed as u32)
            })
            .collect();
        let output = Output {
            name: String::from_utf8_lossy(&info.name).into_owned(),
            current: crtc.mode,
            modes,
        };
        Some((output, all))
    }

    /// Whether `own` would cover a part of `other` at that size.
    fn covers(own: &MonitorInfo, [width, height]: Size, other: &MonitorInfo) -> bool {
        let apart = |a: i16, a_len: u32, b: i16, b_len: u16| {
            i64::from(a) + i64::from(a_len) <= i64::from(b)
                || i64::from(b) + i64::from(b_len) <= i64::from(a)
        };
        !apart(own.x, width, other.x, other.width) && !apart(own.y, height, other.y, other.height)
    }

    pub fn sizes(display: u32) -> Vec<Size> {
        let Some((output, all)) = look(display) else {
            return vec![];
        };
        let own = &all[display as usize];
        let others = || all.iter().filter(|m| (m.x, m.y) != (own.x, own.y));
        let fitting = output.modes.iter().map(|(_, size, _)| *size);
        tidy(
            fitting
                .filter(|size| !others().any(|other| covers(own, *size, other)))
                .collect(),
        )
    }

    struct Screen {
        output: Output,
        guard: Option<Child>,
    }

    /// Puts the display back as soon as its input closes: when we say so, or
    /// when this app is gone, even if it crashed.
    fn guard(output: &Output) -> Result<Child, String> {
        Command::new("sh")
            .args(["-c", "read _; exec xrandr --output \"$1\" --mode \"$2\""])
            .args(["sh", &output.name, &format!("{:#x}", output.current)])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            // Not stopped along with the app.
            .process_group(0)
            .spawn()
            .map_err(|e| format!("resolution_failed: {e}"))
    }

    /// xrandr also takes care of the desktop around the display.
    fn set(output: &str, mode: u32) -> Result<(), String> {
        let done = Command::new("xrandr")
            .args(["--output", output, "--mode", &format!("{mode:#x}")])
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("resolution_failed: xrandr: {e}"))?;
        if done.status.success() {
            Ok(())
        } else {
            let reason = String::from_utf8_lossy(&done.stderr);
            Err(format!("resolution_failed: {}", reason.trim()))
        }
    }

    impl Resizer for Screen {
        fn set(&mut self, wanted: Size) -> Result<(), String> {
            let modes = self.output.modes.iter().filter(|m| m.1 == wanted);
            let (id, ..) = modes.max_by_key(|m| m.2).ok_or("resolution_failed")?;
            if self.guard.is_none() {
                self.guard = Some(guard(&self.output)?);
            }
            set(&self.output.name, *id)
        }
    }

    impl Drop for Screen {
        fn drop(&mut self) {
            if let Some(mut guard) = self.guard.take() {
                // Closes its input first.
                let _ = guard.wait();
            }
        }
    }

    pub fn open(display: u32) -> Result<Box<dyn Resizer>, String> {
        let (output, _) = look(display).ok_or("resolution_failed")?;
        Ok(Box::new(Screen {
            output,
            guard: None,
        }))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_display_may_not_grow_into_its_neighbour() {
            let at = |x, y, width, height| MonitorInfo {
                name: String::new(),
                x,
                y,
                width,
                height,
                primary: false,
                output: None,
            };
            let (left, right) = (at(0, 0, 1280, 720), at(1280, 0, 1920, 1080));
            assert!(!covers(&left, [1280, 1024], &right));
            assert!(covers(&left, [1920, 1080], &right));
            assert!(!covers(&right, [2560, 1440], &left));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_are_offered_once_and_the_largest_first() {
        let found = vec![
            [640, 480],
            [1280, 720],
            [1920, 1080],
            [1280, 720],
            [720, 1280],
        ];
        assert_eq!(tidy(found), [[1920, 1080], [1280, 720], [720, 1280]]);
    }

    /// Only looks: this may be somebody's own screen.
    #[test]
    fn the_sizes_of_this_computer_can_be_read() {
        #[cfg(target_os = "macos")]
        let display = objc2_core_graphics::CGMainDisplayID();
        #[cfg(not(target_os = "macos"))]
        let display = u32::from(cfg!(windows));
        println!("{:?}", sizes(display));
    }
}
