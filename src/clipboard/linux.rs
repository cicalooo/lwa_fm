//! Wayland/KDE file clipboard using `wl-copy` / `wl-paste` with an in-process
//! fallback when Wayland or `wl-clipboard` is unavailable.

use super::Mode;
use std::io::Write as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

static FILES: Mutex<Option<(Vec<PathBuf>, Mode)>> = Mutex::new(None);
static SEQUENCE: AtomicU64 = AtomicU64::new(0);

pub fn write_files(paths: &[PathBuf], mode: Mode) -> Result<(), String> {
    if paths.is_empty() {
        return Err("Nothing to copy".to_owned());
    }
    let mut files = FILES.lock().unwrap_or_else(PoisonError::into_inner);
    *files = Some((paths.to_vec(), mode));
    drop(files);
    SEQUENCE.fetch_add(1, Ordering::Relaxed);

    let uris: Vec<String> = paths
        .iter()
        .map(|path| crate::linux_tools::file_uri(path))
        .collect();
    if has_wayland() && crate::linux_tools::command_exists("wl-copy") {
        let (mime, payload) = match mode {
            Mode::Copy => ("text/uri-list", format!("{}\r\n", uris.join("\r\n"))),
            Mode::Cut => (
                "x-special/gnome-copied-files",
                format!("cut\n{}", uris.join("\n")),
            ),
        };
        std::thread::spawn(move || {
            let Ok(mut child) = Command::new("wl-copy")
                .args(["--type", mime])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            else {
                return;
            };
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(payload.as_bytes());
            }
            let _ = child.wait();
        });
    } else if let Ok(mut clipboard) = arboard::Clipboard::new() {
        // Best effort: other applications can at least paste the paths.
        let _ = clipboard.set_text(uris.join("\r\n"));
    }
    Ok(())
}

pub fn read_files() -> Option<(Vec<PathBuf>, Mode)> {
    if has_wayland()
        && crate::linux_tools::command_exists("wl-paste")
        && let Some(found) = read_wayland_files()
    {
        return Some(found);
    }
    FILES.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

pub fn sequence_number() -> u64 {
    SEQUENCE.load(Ordering::Relaxed)
}

fn has_wayland() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some()
}

fn wl_paste(args: &[&str]) -> Option<String> {
    let output = Command::new("wl-paste")
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then_some(output.stdout)
        .and_then(|bytes| String::from_utf8(bytes).ok())
}

fn read_wayland_files() -> Option<(Vec<PathBuf>, Mode)> {
    let types = wl_paste(&["--list-types"])?;
    let has_type = |needle: &str| types.lines().any(|line| line.trim() == needle);
    if has_type("x-special/gnome-copied-files")
        && let Some(text) = wl_paste(&["--no-newline", "--type", "x-special/gnome-copied-files"])
        && let Some(parsed) = parse_gnome_copied_files(&text)
    {
        return Some(parsed);
    }
    if has_type("text/uri-list")
        && let Some(text) = wl_paste(&["--no-newline", "--type", "text/uri-list"])
    {
        let paths = parse_uri_list(&text);
        if !paths.is_empty() {
            let mode = if has_type("application/x-kde-cutselection") {
                wl_paste(&["--no-newline", "--type", "application/x-kde-cutselection"])
                    .map_or(Mode::Copy, |flag| mode_from_kde_flag(&flag))
            } else {
                Mode::Copy
            };
            return Some((paths, mode));
        }
    }
    None
}

fn mode_from_kde_flag(flag: &str) -> Mode {
    if flag.trim().starts_with('1') {
        Mode::Cut
    } else {
        Mode::Copy
    }
}

fn parse_uri_list(text: &str) -> Vec<PathBuf> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(crate::linux_tools::decode_file_uri)
        .collect()
}

fn parse_gnome_copied_files(text: &str) -> Option<(Vec<PathBuf>, Mode)> {
    let mut lines = text.lines();
    let mode = match lines.next()?.trim() {
        "cut" => Mode::Cut,
        "copy" => Mode::Copy,
        _ => return None,
    };
    let paths: Vec<PathBuf> = lines
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .filter_map(crate::linux_tools::decode_file_uri)
        .collect();
    (!paths.is_empty()).then_some((paths, mode))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_uri_list_with_comments_spaces_and_unicode() {
        let raw = "# comment\r\n\r\nfile:///tmp/my%20file.txt\r\nfile:///home/u/za%C5%BC%C3%B3%C5%82%C4%87.mp4\r\n";
        assert_eq!(
            parse_uri_list(raw),
            vec![
                PathBuf::from("/tmp/my file.txt"),
                PathBuf::from("/home/u/zażółć.mp4"),
            ]
        );
    }

    #[test]
    fn parses_gnome_copied_files_and_kde_cut_flag() {
        let cut = "cut\nfile:///tmp/a%20b.txt\nfile:///tmp/c.txt\n";
        assert_eq!(
            parse_gnome_copied_files(cut),
            Some((
                vec![PathBuf::from("/tmp/a b.txt"), PathBuf::from("/tmp/c.txt")],
                Mode::Cut
            ))
        );
        let copy = "copy\nfile:///tmp/a.txt\n";
        assert_eq!(
            parse_gnome_copied_files(copy),
            Some((vec![PathBuf::from("/tmp/a.txt")], Mode::Copy))
        );
        assert_eq!(parse_gnome_copied_files("invalid\nfile:///tmp/a.txt"), None);
        assert_eq!(mode_from_kde_flag("1"), Mode::Cut);
        assert_eq!(mode_from_kde_flag("0"), Mode::Copy);
        assert_eq!(mode_from_kde_flag(""), Mode::Copy);
    }
}
