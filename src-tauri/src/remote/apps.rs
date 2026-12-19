//! Programs installed on the host, which the controller may start.
//!
//! The host hands out an id per program and starts only what it handed out:
//! the controller never sends a path or a command line. The id is a hash of
//! where the program was found, so it stays the same between sessions and a
//! favourite keeps working.

use ring::digest;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// More than this is no list anybody scrolls.
const MAX_APPS: usize = 2000;
const MAX_NAME: usize = 80;
/// Folders and files looked at in one scan, so a huge or broken tree ends.
const MAX_VISITED: usize = 20_000;
const SCAN_TIME: Duration = Duration::from_secs(3);
/// One desktop file is a few lines; anything larger is not one.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const MAX_FILE: u64 = 64 * 1024;
const MAX_ARGS: usize = 64;
const MAX_ARG_LEN: usize = 4096;

pub const APPS_DISABLED: &str = "apps_disabled";
pub const APPS_LOCKED: &str = "apps_locked";
pub const APP_UNKNOWN: &str = "app_unknown";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct App {
    pub id: String,
    pub name: String,
}

/// How to start one program.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Launch {
    /// A shortcut or bundle, which the system opens the way a click would.
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    Open(PathBuf),
    /// A program and its arguments, run without any shell.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Run(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Found {
    app: App,
    launch: Launch,
}

fn id_of(path: &Path) -> String {
    let mut context = digest::Context::new(&digest::SHA256);
    context.update(b"gwshell app v1");
    context.update(path.to_string_lossy().as_bytes());
    context.finish().as_ref()[..12]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// A name as shown: no control characters, and not too long.
fn clean_name(name: &str) -> Option<String> {
    let name: String = name.chars().filter(|c| !c.is_control()).collect();
    let name: String = name.trim().chars().take(MAX_NAME).collect();
    (!name.trim().is_empty()).then_some(name)
}

/// What a scan visits: where to look, and how deep.
struct Walk {
    deadline: Instant,
    visited: usize,
}

impl Walk {
    fn new(time: Duration) -> Self {
        Self {
            deadline: Instant::now() + time,
            visited: 0,
        }
    }

    fn spent(&self) -> bool {
        self.visited >= MAX_VISITED || Instant::now() > self.deadline
    }
}

/// Visit the files below `root`, `depth` folders deep. Links to folders are
/// never entered, so no loop can keep it busy. A folder for which `leaf`
/// says so is visited as a thing of its own and not entered.
fn walk(
    root: &Path,
    depth: usize,
    state: &mut Walk,
    leaf: &dyn Fn(&Path) -> bool,
    visit: &mut dyn FnMut(&Path, &Path),
) {
    let mut queue = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, level)) = queue.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if state.spent() {
                return;
            }
            state.visited += 1;
            let path = entry.path();
            if entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let relative = path.strip_prefix(root).unwrap_or(&path);
            if kind.is_dir() && !leaf(&path) {
                if level < depth {
                    queue.push((path, level + 1));
                }
            } else if kind.is_dir() || kind.is_file() || kind.is_symlink() {
                visit(&path, relative);
            }
        }
    }
}

/// The programs of this computer, in the order they were found.
fn scan() -> Vec<Found> {
    let mut state = Walk::new(SCAN_TIME);
    let mut found = Vec::new();
    platform::scan(&mut state, &mut found);
    tidy(found)
}

/// Each name once, the first one found winning, sorted for showing.
fn tidy(found: Vec<Found>) -> Vec<Found> {
    let mut names = HashSet::new();
    let mut ids = HashSet::new();
    let mut found: Vec<Found> = found
        .into_iter()
        .filter(|f| ids.insert(f.app.id.clone()) && names.insert(f.app.name.to_lowercase()))
        .collect();
    found.sort_by_cached_key(|f| (f.app.name.to_lowercase(), f.app.id.clone()));
    found.truncate(MAX_APPS);
    found
}

/// What there is to start. May take a while: not for async code.
pub fn list() -> Vec<App> {
    scan().into_iter().map(|f| f.app).collect()
}

/// Start the program with this id. May block.
pub fn start(id: &str) -> Result<(), String> {
    start_with(&scan(), id, platform::launch)
}

fn start_with(
    found: &[Found],
    id: &str,
    run: impl FnOnce(&Launch) -> Result<(), String>,
) -> Result<(), String> {
    let found = found.iter().find(|f| f.app.id == id).ok_or(APP_UNKNOWN)?;
    run(&found.launch)
}

/// A desktop file of the freedesktop.org kind.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod desktop {
    /// What the file says, if it is something to show and to run.
    #[derive(Debug, PartialEq, Eq)]
    pub struct Entry {
        pub name: String,
        pub argv: Vec<String>,
    }

    /// Whether the program exists; a parameter so tests need no installation.
    pub type Exists<'a> = &'a dyn Fn(&str) -> bool;

    pub fn parse(text: &str, exists: Exists) -> Option<Entry> {
        let mut in_entry = false;
        let (mut name, mut exec, mut try_exec) = (None, None, None);
        let (mut kind, mut hidden, mut terminal) = (None, false, false);
        for line in text.lines() {
            let line = line.trim();
            if line.starts_with('#') || line.is_empty() {
                continue;
            }
            if line.starts_with('[') {
                // Other groups are actions, whose keys are none of ours.
                in_entry = line == "[Desktop Entry]";
                continue;
            }
            let Some((key, value)) = line.split_once('=').filter(|_| in_entry) else {
                continue;
            };
            let (key, value) = (key.trim(), value.trim());
            // The first of a key counts; keys with a language are not ours.
            match key {
                "Name" => name = name.or(Some(value)),
                "Exec" => exec = exec.or(Some(value)),
                "TryExec" => try_exec = try_exec.or(Some(value)),
                "Type" => kind = kind.or(Some(value)),
                "NoDisplay" | "Hidden" => hidden |= value == "true",
                "Terminal" => terminal |= value == "true",
                _ => {}
            }
        }
        if kind != Some("Application") || hidden || terminal {
            return None;
        }
        if try_exec.is_some_and(|program| !program.is_empty() && !exists(program)) {
            return None;
        }
        let argv = split_exec(&unescape(exec?))?;
        if !exists(&argv[0]) {
            return None;
        }
        Some(Entry {
            name: super::clean_name(&unescape(name?))?,
            argv,
        })
    }

    /// The escapes any value of a desktop file may have.
    fn unescape(value: &str) -> String {
        let mut out = String::with_capacity(value.len());
        let mut chars = value.chars();
        while let Some(c) = chars.next() {
            if c != '\\' {
                out.push(c);
                continue;
            }
            match chars.next() {
                Some('s') => out.push(' '),
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some('\\') => out.push('\\'),
                // Not an escape: keep it as written.
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        }
        out
    }

    /// Split an `Exec` value into arguments, as its quoting says, and drop
    /// the field codes (`%f`, `%U`, ...) that stand for files to open. Nothing
    /// here is passed to a shell, so no quoting is left to get wrong.
    pub fn split_exec(value: &str) -> Option<Vec<String>> {
        let mut tokens: Vec<String> = Vec::new();
        let mut current = String::new();
        let mut present = false;
        let mut quoted = false;
        let mut chars = value.chars();
        while let Some(c) = chars.next() {
            if quoted {
                match c {
                    '"' => quoted = false,
                    '\\' => match chars.next() {
                        Some(e @ ('"' | '`' | '$' | '\\')) => current.push(e),
                        Some(other) => {
                            current.push('\\');
                            current.push(other);
                        }
                        None => return None,
                    },
                    _ => current.push(c),
                }
            } else if c == '"' {
                quoted = true;
                present = true;
            } else if c == ' ' || c == '\t' || c == '\n' {
                if present {
                    tokens.push(std::mem::take(&mut current));
                    present = false;
                }
            } else {
                current.push(c);
                present = true;
            }
        }
        if quoted {
            return None;
        }
        if present {
            tokens.push(current);
        }
        let mut argv = Vec::new();
        for token in tokens {
            let (token, had_code) = strip_codes(&token);
            // An argument that was nothing but a code is no argument.
            if had_code && token.is_empty() {
                continue;
            }
            if token.len() > super::MAX_ARG_LEN || token.contains('\0') {
                return None;
            }
            argv.push(token);
        }
        (!argv.is_empty() && !argv[0].is_empty() && argv.len() <= super::MAX_ARGS).then_some(argv)
    }

    fn strip_codes(token: &str) -> (String, bool) {
        let mut out = String::with_capacity(token.len());
        let mut had = false;
        let mut chars = token.chars();
        while let Some(c) = chars.next() {
            if c != '%' {
                out.push(c);
                continue;
            }
            match chars.next() {
                Some('%') => out.push('%'),
                // Known and unknown codes alike: there is nothing to open.
                _ => had = true,
            }
        }
        (out, had)
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::*;

    fn exists(program: &str) -> bool {
        let runnable = |path: &Path| {
            use std::os::unix::fs::PermissionsExt;
            std::fs::metadata(path)
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        };
        if program.contains('/') {
            return runnable(Path::new(program));
        }
        std::env::var_os("PATH").is_some_and(|paths| {
            std::env::split_paths(&paths).any(|dir| runnable(&dir.join(program)))
        })
    }

    fn roots() -> Vec<PathBuf> {
        let home = dirs::home_dir();
        let mut data = Vec::new();
        data.extend(
            std::env::var_os("XDG_DATA_HOME")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .or_else(|| home.as_ref().map(|h| h.join(".local/share"))),
        );
        let dirs = std::env::var_os("XDG_DATA_DIRS")
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
        data.extend(std::env::split_paths(&dirs).filter(|p| p.is_absolute()));
        data.push("/var/lib/flatpak/exports/share".into());
        data.extend(home.map(|h| h.join(".local/share/flatpak/exports/share")));
        data.push("/var/lib/snapd/desktop".into());
        data.into_iter().map(|d| d.join("applications")).collect()
    }

    pub fn scan(state: &mut Walk, found: &mut Vec<Found>) {
        // Whoever comes first overrides a later file of the same desktop id.
        let mut seen = HashSet::new();
        for root in roots() {
            walk(&root, 3, state, &|_| false, &mut |path, relative| {
                if path.extension().and_then(|e| e.to_str()) != Some("desktop") {
                    return;
                }
                let desktop_id = relative.to_string_lossy().replace('/', "-");
                if seen.contains(&desktop_id) {
                    return;
                }
                let Ok(file) = std::fs::File::open(path) else {
                    return;
                };
                use std::io::Read;
                let mut text = String::new();
                let mut bytes = Vec::new();
                if file.take(MAX_FILE).read_to_end(&mut bytes).is_err() {
                    return;
                }
                text.push_str(&String::from_utf8_lossy(&bytes));
                // Even a file that is hidden hides the later ones of its id.
                seen.insert(desktop_id);
                if let Some(entry) = desktop::parse(&text, &exists) {
                    found.push(Found {
                        app: App {
                            id: id_of(path),
                            name: entry.name,
                        },
                        launch: Launch::Run(entry.argv),
                    });
                }
            });
        }
    }

    pub fn launch(how: &Launch) -> Result<(), String> {
        use std::os::unix::process::CommandExt;
        let Launch::Run(argv) = how else {
            return Err(APP_UNKNOWN.into());
        };
        let mut command = std::process::Command::new(&argv[0]);
        command
            .args(&argv[1..])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            // Not ours to stop when the app is closed.
            .process_group(0);
        if let Some(home) = dirs::home_dir() {
            command.current_dir(home);
        }
        let mut child = command.spawn().map_err(|e| e.to_string())?;
        // Waits for it, so it leaves no zombie behind.
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(())
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;

    pub fn scan(state: &mut Walk, found: &mut Vec<Found>) {
        let mut roots: Vec<PathBuf> = ["/Applications", "/System/Applications"]
            .into_iter()
            .map(PathBuf::from)
            .collect();
        roots.extend(dirs::home_dir().map(|h| h.join("Applications")));
        for root in roots {
            walk(&root, 2, state, &|path| is_bundle(path), &mut |path, _| {
                if !is_bundle(path) {
                    return;
                }
                let Some(name) = path.file_stem().and_then(|s| s.to_str()) else {
                    return;
                };
                if let Some(name) = clean_name(name) {
                    found.push(Found {
                        app: App {
                            id: id_of(path),
                            name,
                        },
                        launch: Launch::Open(path.to_path_buf()),
                    });
                }
            });
        }
    }

    fn is_bundle(path: &Path) -> bool {
        path.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("app"))
    }

    pub fn launch(how: &Launch) -> Result<(), String> {
        let Launch::Open(path) = how else {
            return Err(APP_UNKNOWN.into());
        };
        let status = std::process::Command::new("/usr/bin/open")
            .arg(path)
            .stdin(std::process::Stdio::null())
            .status()
            .map_err(|e| e.to_string())?;
        status
            .success()
            .then_some(())
            .ok_or_else(|| format!("open failed: {status}"))
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::os::windows::ffi::OsStrExt;
    use windows::core::{w, PCWSTR};
    use windows::Win32::System::Com::{
        CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
    };
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    fn roots() -> Vec<PathBuf> {
        let menu = Path::new("Microsoft/Windows/Start Menu/Programs");
        ["APPDATA", "ProgramData"]
            .into_iter()
            .filter_map(std::env::var_os)
            .map(|base| PathBuf::from(base).join(menu))
            .collect()
    }

    pub fn scan(state: &mut Walk, found: &mut Vec<Found>) {
        for root in roots() {
            walk(&root, 4, state, &|_| false, &mut |path, _| {
                let is_link = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("lnk"));
                let name = path.file_stem().and_then(|s| s.to_str());
                let Some(name) = name.filter(|_| is_link).and_then(clean_name) else {
                    return;
                };
                // Removing a program is not what a list of programs is for.
                if name.to_lowercase().contains("uninstall") {
                    return;
                }
                found.push(Found {
                    app: App {
                        id: id_of(path),
                        name,
                    },
                    launch: Launch::Open(path.to_path_buf()),
                });
            });
        }
    }

    pub fn launch(how: &Launch) -> Result<(), String> {
        let Launch::Open(path) = how else {
            return Err(APP_UNKNOWN.into());
        };
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        // ShellExecute wants a thread of its own that has set COM up.
        std::thread::Builder::new()
            .name("remote-app".into())
            .spawn(move || {
                // SAFETY: `wide` is a null-terminated string that outlives the call.
                unsafe {
                    let com =
                        CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
                    let result = ShellExecuteW(
                        None,
                        w!("open"),
                        PCWSTR(wide.as_ptr()),
                        PCWSTR::null(),
                        PCWSTR::null(),
                        SW_SHOWNORMAL,
                    );
                    if com.is_ok() {
                        CoUninitialize();
                    }
                    // Up to 32 are error codes.
                    if result.0 as isize > 32 {
                        Ok(())
                    } else {
                        Err(format!("could not start it (code {})", result.0 as isize))
                    }
                }
            })
            .map_err(|e| e.to_string())?
            .join()
            .map_err(|_| "could not start it".to_string())?
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod platform {
    use super::*;

    pub fn scan(_: &mut Walk, _: &mut Vec<Found>) {}

    pub fn launch(_: &Launch) -> Result<(), String> {
        Err(APPS_DISABLED.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const YES: &dyn Fn(&str) -> bool = &|_| true;

    fn entry(lines: &str) -> String {
        format!("[Desktop Entry]\nType=Application\n{lines}\n")
    }

    fn argv(exec: &str) -> Option<Vec<String>> {
        desktop::split_exec(exec)
    }

    fn strings(parts: &[&str]) -> Option<Vec<String>> {
        Some(parts.iter().map(ToString::to_string).collect())
    }

    #[test]
    fn a_plain_desktop_file_gives_a_name_and_a_command() {
        let text = entry("Name=Editor\nName[de]=Bearbeiter\nExec=editor --new %F\nIcon=editor");
        let parsed = desktop::parse(&text, YES).unwrap();
        assert_eq!(parsed.name, "Editor");
        assert_eq!(parsed.argv, ["editor", "--new"]);
    }

    #[test]
    fn what_is_hidden_or_not_a_program_is_left_out() {
        for extra in ["NoDisplay=true", "Hidden=true", "Terminal=true"] {
            let text = entry(&format!("Name=X\nExec=x\n{extra}"));
            assert!(desktop::parse(&text, YES).is_none(), "{extra}");
        }
        let link = "[Desktop Entry]\nType=Link\nName=X\nExec=x\n";
        assert!(desktop::parse(link, YES).is_none());
        // A missing TryExec program hides the entry.
        let text = entry("Name=X\nExec=x\nTryExec=missing");
        assert!(desktop::parse(&text, &|p| p != "missing").is_none());
        assert!(desktop::parse(&text, YES).is_some());
        // So does a command that is not there.
        let text = entry("Name=X\nExec=gone");
        assert!(desktop::parse(&text, &|p| p != "gone").is_none());
    }

    #[test]
    fn only_the_main_group_counts() {
        let text = "[Desktop Entry]\nType=Application\nName=Main\nExec=main\n\n\
                    [Desktop Action new]\nName=Other\nExec=other --evil\n";
        let parsed = desktop::parse(text, YES).unwrap();
        assert_eq!(
            (parsed.name.as_str(), parsed.argv),
            ("Main", vec!["main".to_string()])
        );
        // Keys before the group are not in it.
        assert!(desktop::parse("Type=Application\nName=X\nExec=x\n", YES).is_none());
    }

    #[test]
    fn exec_lines_split_by_the_specification_and_not_by_a_shell() {
        assert_eq!(argv("prog a b"), strings(&["prog", "a", "b"]));
        assert_eq!(
            argv("prog   \"two words\"  c"),
            strings(&["prog", "two words", "c"])
        );
        assert_eq!(
            argv("prog \"a\\\"b\" \"\\$HOME\""),
            strings(&["prog", "a\"b", "$HOME"])
        );
        assert_eq!(argv("prog \"\" x"), strings(&["prog", "", "x"]));
        // Shell syntax is plain text here.
        assert_eq!(argv("sh -c ls;rm"), strings(&["sh", "-c", "ls;rm"]),);
        assert_eq!(argv("prog $(id) `id`"), strings(&["prog", "$(id)", "`id`"]));
    }

    #[test]
    fn field_codes_vanish_and_a_double_percent_stays() {
        assert_eq!(argv("prog %U"), strings(&["prog"]));
        assert_eq!(argv("prog %f %F %u %i %c %k x"), strings(&["prog", "x"]));
        assert_eq!(argv("prog --file=%f"), strings(&["prog", "--file="]));
        assert_eq!(argv("prog 100%% %z"), strings(&["prog", "100%"]));
        assert_eq!(argv("prog 50%"), strings(&["prog", "50"]));
    }

    #[test]
    fn broken_or_hostile_exec_lines_are_refused() {
        assert_eq!(argv(""), None);
        assert_eq!(argv("%U"), None);
        assert_eq!(argv("\"unclosed arg"), None);
        assert_eq!(argv("prog \"trailing\\"), None);
        assert_eq!(argv("prog a\0b"), None);
        assert_eq!(argv(&format!("prog {}", "a".repeat(5000))), None);
        assert_eq!(argv(&format!("prog {}", "a ".repeat(100))), None);
        assert_eq!(argv("\"\" x"), None);
    }

    #[test]
    fn escapes_of_the_file_format_apply_before_the_quoting() {
        let text = entry("Name=Two\\sWords\\n\nExec=prog\\sone \"a\\\\\\\\b\"");
        let parsed = desktop::parse(&text, YES).unwrap();
        assert_eq!(parsed.name, "Two Words");
        assert_eq!(parsed.argv, ["prog", "one", "a\\b"]);
    }

    #[test]
    fn names_are_cleaned_and_limited() {
        assert_eq!(
            clean_name("  Bad\u{7}\u{1b}[31mName \n"),
            Some("Bad[31mName".into())
        );
        assert_eq!(clean_name("\u{7}  "), None);
        assert_eq!(
            clean_name(&"é".repeat(500)).unwrap().chars().count(),
            MAX_NAME
        );
        let huge = format!(
            "[Desktop Entry]\nType=Application\nName={}\nExec=x\n",
            "n".repeat(100_000)
        );
        assert_eq!(desktop::parse(&huge, YES).unwrap().name.len(), MAX_NAME);
    }

    #[test]
    fn ids_depend_on_the_place_alone() {
        let a = id_of(Path::new("/usr/share/applications/editor.desktop"));
        assert_eq!(
            a,
            id_of(Path::new("/usr/share/applications/editor.desktop"))
        );
        assert_ne!(a, id_of(Path::new("/usr/share/applications/other.desktop")));
        assert_eq!(a.len(), 24);
        assert!(a.bytes().all(|b| b.is_ascii_hexdigit()));
    }

    fn found(name: &str, path: &str) -> Found {
        Found {
            app: App {
                id: id_of(Path::new(path)),
                name: name.into(),
            },
            launch: Launch::Open(path.into()),
        }
    }

    #[test]
    fn the_list_has_each_name_once_and_is_sorted() {
        let list = tidy(vec![
            found("beta", "/a/beta"),
            found("Alpha", "/a/alpha"),
            found("ALPHA", "/b/alpha"),
            found("beta", "/a/beta"),
        ]);
        let names: Vec<&str> = list.iter().map(|f| f.app.name.as_str()).collect();
        assert_eq!(names, ["Alpha", "beta"]);
        // The first one found stays: the user's own comes before the system's.
        assert_eq!(list[0].launch, Launch::Open("/a/alpha".into()));
        let many: Vec<Found> = (0..MAX_APPS + 50)
            .map(|n| found(&format!("app {n}"), &format!("/x/{n}")))
            .collect();
        assert_eq!(tidy(many).len(), MAX_APPS);
    }

    #[test]
    fn only_a_listed_id_is_started() {
        let list = tidy(vec![found("Alpha", "/a/alpha")]);
        let mut started = Vec::new();
        let id = list[0].app.id.clone();
        start_with(&list, &id, |how| {
            started.push(how.clone());
            Ok(())
        })
        .unwrap();
        assert_eq!(started, [Launch::Open("/a/alpha".into())]);
        for wrong in [
            "",
            "nonsense",
            "/a/alpha",
            "../../bin/sh",
            &id.to_uppercase(),
        ] {
            let result = start_with(&list, wrong, |_| panic!("started {wrong}"));
            assert_eq!(result, Err(APP_UNKNOWN.to_string()), "{wrong}");
        }
    }

    #[test]
    fn a_walk_stays_in_depth_and_does_not_enter_links() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("a/b/c")).unwrap();
        for file in [
            "top.x",
            "a/one.x",
            "a/b/two.x",
            "a/b/c/three.x",
            ".hidden.x",
        ] {
            std::fs::write(root.join(file), "").unwrap();
        }
        std::fs::create_dir(root.join("bundle.app")).unwrap();
        std::fs::write(root.join("bundle.app/inside.x"), "").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(root, root.join("a/loop")).unwrap();
        let mut seen = Vec::new();
        let mut state = Walk::new(Duration::from_secs(5));
        let is_app = |p: &Path| p.extension().is_some_and(|e| e == "app");
        walk(root, 2, &mut state, &is_app, &mut |_, relative| {
            seen.push(relative.to_string_lossy().replace('\\', "/"));
        });
        seen.sort();
        let mut want = vec!["a/b/two.x", "a/one.x", "bundle.app", "top.x"];
        #[cfg(unix)]
        want.push("a/loop");
        want.sort_unstable();
        assert_eq!(seen, want);
        // A tree that outlasts its time is left unfinished, not waited for.
        let mut spent = Walk::new(Duration::ZERO);
        std::thread::sleep(Duration::from_millis(5));
        let mut count = 0;
        walk(root, 5, &mut spent, &|_| false, &mut |_, _| count += 1);
        assert_eq!(count, 0);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_applications_folder_of_this_computer_can_be_listed() {
        let list = list();
        assert!(list.iter().all(|a| !a.id.is_empty() && !a.name.is_empty()));
        assert!(list
            .windows(2)
            .all(|w| w[0].name.to_lowercase() <= w[1].name.to_lowercase()));
    }

    #[cfg(unix)]
    #[test]
    fn a_program_is_run_without_a_shell() {
        // Only where launching is by command: a harmless `true`.
        #[cfg(target_os = "linux")]
        {
            let one = Launch::Run(vec!["true".into(), "; touch /nonexistent/x".into()]);
            platform::launch(&one).unwrap();
            let gone = Launch::Run(vec!["/nonexistent/program".into()]);
            assert!(platform::launch(&gone).is_err());
        }
    }
}
