//! Linux/KDE desktop integration: file URIs, `FileManager1` D-Bus reveal,
//! properties dialogs, portal/KDE accent color, and terminal launching.

pub mod open_with;

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use egui::Color32;

use crate::helper::DetachedSpawn as _;

const FALLBACK_TERMINALS: &[&str] = &[
    "kwi-here",
    "konsole",
    "kitty",
    "alacritty",
    "ghostty",
    "wezterm",
    "foot",
    "kwi",
    "strata",
    "xdg-terminal-exec",
    "xterm",
];

/// Encodes `path` as an RFC 3986 `file://` URI using its raw Unix bytes.
#[must_use]
pub fn file_uri(path: &Path) -> String {
    let path = crate::helper::on_disk(path);
    let bytes = path.as_os_str().as_bytes();
    let mut out = String::with_capacity(7 + bytes.len() + 8);
    out.push_str("file://");
    for &byte in bytes {
        if matches!(
            byte,
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/'
        ) {
            out.push(char::from(byte));
        } else {
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            out.push('%');
            out.push(char::from(HEX[usize::from(byte >> 4)]));
            out.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
    out
}

/// Decodes a `file://` (or `file://localhost/`) URI into a local path.
#[must_use]
pub fn decode_file_uri(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let encoded = rest
        .strip_prefix("localhost")
        .filter(|tail| tail.starts_with('/'))
        .unwrap_or(rest);
    if !encoded.starts_with('/') {
        return None;
    }
    let raw = encoded.as_bytes();
    let mut decoded = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'%'
            && let (Some(&hi), Some(&lo)) = (raw.get(i + 1), raw.get(i + 2))
            && let (Some(h), Some(l)) = (hex_value(hi), hex_value(lo))
        {
            decoded.push((h << 4) | l);
            i += 3;
        } else {
            decoded.push(raw[i]);
            i += 1;
        }
    }
    Some(PathBuf::from(OsString::from_vec(decoded)))
}

/// The local files in a `text/uri-list`.
#[must_use]
pub fn parse_uri_list(text: &str) -> Vec<PathBuf> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(decode_file_uri)
        .collect()
}

const fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Whether a file with an unknown name starts out as text.
fn looks_like_text(path: &Path) -> bool {
    use std::io::Read as _;
    let mut start = [0; 512];
    // Opening a pipe would wait for someone to write to it.
    path.is_file()
        && std::fs::File::open(path)
            .and_then(|mut file| file.read(&mut start))
            .is_ok_and(|read| !start[..read].contains(&0))
}

fn absolute_path(path: &Path) -> PathBuf {
    let path = crate::helper::on_disk(path);
    std::fs::canonicalize(&path).unwrap_or_else(|_| crate::helper::canonical_form(&path))
}

/// Reveals `path` in the system file manager (`FileManager1`, Dolphin, or parent).
pub fn display_in_explorer(path: impl AsRef<OsStr>) -> anyhow::Result<()> {
    let abs = absolute_path(Path::new(path.as_ref()));
    let uri = file_uri(&abs);
    if busctl_file_manager("ShowItems", &uri) {
        return Ok(());
    }
    if Command::new("dolphin")
        .arg("--select")
        .arg(&abs)
        .spawn_detached()
        .is_ok()
    {
        return Ok(());
    }
    let parent = abs.parent().unwrap_or(&abs);
    open::that_detached(parent)
        .map_err(|err| anyhow::anyhow!("Could not reveal {}: {err}", abs.display()))
}

/// Opens the desktop's properties dialog for `path`.
pub fn open_properties(path: impl AsRef<OsStr>) {
    let abs = absolute_path(Path::new(path.as_ref()));
    if Command::new("kioclient")
        .arg("openProperties")
        .arg(&abs)
        .spawn_detached()
        .is_ok()
    {
        return;
    }
    let uri = file_uri(&abs);
    let _ = busctl_file_manager("ShowItemProperties", &uri);
}

fn busctl_file_manager(method: &str, uri: &str) -> bool {
    Command::new("busctl")
        .args([
            "--user",
            "call",
            "org.freedesktop.FileManager1",
            "/org/freedesktop/FileManager1",
            "org.freedesktop.FileManager1",
            method,
            "ass",
            "1",
            uri,
            "",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// Reads the user's accent color from xdg-desktop-portal or `kdeglobals`.
#[must_use]
pub fn system_accent() -> Option<Color32> {
    let output = Command::new("gdbus")
        .args([
            "call",
            "--session",
            "--dest",
            "org.freedesktop.portal.Desktop",
            "--object-path",
            "/org/freedesktop/portal/desktop",
            "--method",
            "org.freedesktop.portal.Settings.Read",
            "org.freedesktop.appearance",
            "accent-color",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok();
    if let Some(output) = output
        && output.status.success()
        && let Ok(text) = std::str::from_utf8(&output.stdout)
        && let Some(color) = parse_portal_accent(text)
    {
        return Some(color);
    }
    read_kdeglobals().and_then(|content| parse_kdeglobals_accent(&content))
}

fn parse_portal_accent(output: &str) -> Option<Color32> {
    let inner = output.split_once("<<(")?.1.split_once(")>>")?.0;
    let mut parts = inner.split(',').map(|part| part.trim().parse::<f64>().ok());
    let channel = |value: Option<f64>| -> Option<u8> {
        let v = value?;
        if !v.is_finite() {
            return None;
        }
        Some((v.clamp(0.0, 1.0) * 255.0).round() as u8)
    };
    let r = channel(parts.next()?)?;
    let g = channel(parts.next()?)?;
    let b = channel(parts.next()?)?;
    Some(Color32::from_rgb(r, g, b))
}

fn read_kdeglobals() -> Option<String> {
    let path = directories::BaseDirs::new()?
        .config_dir()
        .join("kdeglobals");
    std::fs::read_to_string(path).ok()
}

fn parse_kdeglobals_value<'a>(content: &'a str, section: &str, key: &str) -> Option<&'a str> {
    let mut in_section = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if let Some(header) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            in_section = header.trim() == section;
            continue;
        }
        if !in_section || trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once('=')
            && k.trim() == key
        {
            return Some(v.trim());
        }
    }
    None
}

fn parse_kdeglobals_accent(content: &str) -> Option<Color32> {
    let value = parse_kdeglobals_value(content, "General", "AccentColor")?;
    let mut parts = value.split(',').map(|part| part.trim().parse::<u8>().ok());
    Some(Color32::from_rgb(
        parts.next()??,
        parts.next()??,
        parts.next()??,
    ))
}

fn parse_kdeglobals_terminal(content: &str) -> Option<String> {
    let value = parse_kdeglobals_value(content, "General", "TerminalApplication")?;
    let trimmed = value.trim().trim_matches('"');
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Picks the best default terminal from `$TERMINAL`, KDE settings, or `PATH`.
#[must_use]
pub fn default_terminal() -> String {
    if let Some(term) = std::env::var_os("TERMINAL")
        .and_then(|value| value.into_string().ok())
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty() && command_exists(value))
    {
        return term;
    }
    if let Some(term) = read_kdeglobals()
        .and_then(|content| parse_kdeglobals_terminal(&content))
        .filter(|value| command_exists(value))
    {
        return term;
    }
    for candidate in FALLBACK_TERMINALS {
        if command_exists(candidate) {
            return (*candidate).to_owned();
        }
    }
    "konsole".to_owned()
}

/// Returns whether `program` exists as a path or on `PATH`.
#[must_use]
pub fn command_exists(program: &str) -> bool {
    if program.is_empty() {
        return false;
    }
    let path = Path::new(program);
    if program.contains('/') {
        return path.is_file();
    }
    std::env::var_os("PATH")
        .is_some_and(|paths| std::env::split_paths(&paths).any(|dir| dir.join(path).is_file()))
}

/// Spawns `program` opened in `directory`, passing the working-directory flag
/// needed by single-instance terminals.
pub fn spawn_terminal(program: &str, directory: &Path) -> std::io::Result<()> {
    let mut command = Command::new(program);
    command.current_dir(directory);
    let name = Path::new(program)
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or(program);
    match name {
        "konsole" | "kwi" => {
            command.arg("--workdir").arg(directory);
        }
        "alacritty" | "foot" | "gnome-terminal" | "xfce4-terminal" => {
            command.arg("--working-directory").arg(directory);
        }
        "kitty" => {
            command.arg("--directory").arg(directory);
        }
        "ghostty" => {
            let mut flag = OsString::from("--working-directory=");
            flag.push(directory.as_os_str());
            command.arg(flag);
        }
        _ => {}
    }
    command.spawn_detached()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_uri_round_trips_special_and_unicode_paths() {
        let paths = [
            "/home/user/plain.txt",
            "/home/user/my file#1?v=100%.txt",
            "/home/user/zażółć gęślą/clip.mp4",
        ];
        for raw in paths {
            let path = Path::new(raw);
            let uri = file_uri(path);
            assert!(uri.starts_with("file:///"), "{uri}");
            assert!(!uri.contains(' '), "{uri}");
            assert!(!uri.contains('#'), "{uri}");
            assert!(!uri.contains('?'), "{uri}");
            assert_eq!(decode_file_uri(&uri).as_deref(), Some(path));
        }
        assert_eq!(
            decode_file_uri("file://localhost/tmp/a%20b.txt").as_deref(),
            Some(Path::new("/tmp/a b.txt"))
        );
        assert_eq!(decode_file_uri("https://example.com/a"), None);
    }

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
    fn started_programs_leave_no_dead_process_behind() {
        let marker = std::env::temp_dir().join(format!("lwa_detached_{}", std::process::id()));
        let _ = std::fs::remove_file(&marker);
        Command::new("sh")
            .args(["-c", "echo $$ > \"$0\""])
            .arg(&marker)
            .spawn_detached()
            .expect("sh runs");
        let gone = (0..200).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(10));
            std::fs::read_to_string(&marker)
                .ok()
                .and_then(|pid| pid.trim().parse::<u32>().ok())
                .is_some_and(|pid| !Path::new(&format!("/proc/{pid}")).exists())
        });
        let _ = std::fs::remove_file(&marker);
        assert!(gone);
    }

    #[test]
    fn parses_portal_and_kdeglobals_accent() {
        let portal = "(<<(0.23921568691730499, 0.68235296010971069, 0.91372549533843994)>>,)\n";
        assert_eq!(
            parse_portal_accent(portal),
            Some(Color32::from_rgb(61, 174, 233))
        );
        assert_eq!(parse_portal_accent("(<<()>>,)"), None);

        let kde = "[ColorEffects:Disabled]\nAccentColor=1,2,3\n\n[General]\nAccentColor=61,174,233\nTerminalApplication=kitty\n";
        assert_eq!(
            parse_kdeglobals_accent(kde),
            Some(Color32::from_rgb(61, 174, 233))
        );
        assert_eq!(parse_kdeglobals_terminal(kde).as_deref(), Some("kitty"));
    }
}
