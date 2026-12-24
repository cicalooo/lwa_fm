//! Wayland/KDE file clipboard using `wl-copy` / `wl-paste`, and the X11
//! clipboard when Wayland or `wl-clipboard` is unavailable.

use super::Mode;
use std::io::Write as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::thread::JoinHandle;
use wl_clipboard_rs::copy::{MimeSource, MimeType, Options, Source};

static FILES: Mutex<Option<(Vec<PathBuf>, Mode)>> = Mutex::new(None);
static SEQUENCE: AtomicU64 = AtomicU64::new(0);
/// The `wl-copy` started last.
static WRITER: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);

const URI_LIST: &str = "text/uri-list";
const GNOME_FILES: &str = "x-special/gnome-copied-files";
const KDE_CUT: &str = "application/x-kde-cutselection";

pub fn write_files(paths: &[PathBuf], mode: Mode) -> Result<(), String> {
    if paths.is_empty() {
        return Err("Nothing to copy".to_owned());
    }
    let mut files = FILES.lock().unwrap_or_else(PoisonError::into_inner);
    *files = Some((paths.to_vec(), mode));
    drop(files);
    let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed) + 1;

    let uris: Vec<String> = paths
        .iter()
        .map(|path| crate::linux_tools::file_uri(path))
        .collect();
    if has_wayland() {
        if mode == Mode::Cut && offer_cut(&uris, sequence) {
            return Ok(());
        }
        if crate::linux_tools::command_exists("wl-copy") {
            let (mime, payload) = match mode {
                Mode::Copy => (URI_LIST, format!("{}\r\n", uris.join("\r\n"))),
                Mode::Cut => (GNOME_FILES, format!("cut\n{}", uris.join("\n"))),
            };
            let writer = std::thread::spawn(move || run_wl_copy(mime, &payload));
            *WRITER.lock().unwrap_or_else(PoisonError::into_inner) = Some(writer);
            return Ok(());
        }
    }
    // Best effort: without a display, pasting still works inside the app.
    with_x11(|clipboard| clipboard.set().file_list(paths));
    Ok(())
}

/// Runs `f` on the X11 clipboard. X11 asks the app that copied something for
/// it when it is pasted, so the connection stays open.
fn with_x11<T>(
    f: impl FnOnce(&mut arboard::Clipboard) -> Result<T, arboard::Error>,
) -> Option<Result<T, arboard::Error>> {
    static CLIPBOARD: Mutex<Option<arboard::Clipboard>> = Mutex::new(None);
    let mut clipboard = CLIPBOARD.lock().unwrap_or_else(PoisonError::into_inner);
    if clipboard.is_none() {
        *clipboard = arboard::Clipboard::new().ok();
    }
    clipboard.as_mut().map(f)
}

/// What to paste, given the files copied here last and the ones the system's
/// clipboard has now.
fn x11_files(
    ours: Option<(Vec<PathBuf>, Mode)>,
    shown: Option<Result<Vec<PathBuf>, arboard::Error>>,
) -> Option<(Vec<PathBuf>, Mode)> {
    match shown {
        // No display to ask.
        None => ours,
        // Something other than files was copied since.
        Some(Err(_)) => None,
        // Other apps' cut files are copied: the format that says which it is
        // can't be read here, and a copy loses nothing.
        Some(Ok(files)) => ours
            .filter(|(paths, _)| *paths == files)
            .or_else(|| (!files.is_empty()).then_some((files, Mode::Copy))),
    }
}

/// Puts cut files on the clipboard in the forms GNOME and KDE apps look for.
/// `wl-copy` can only offer one. Returns whether the compositor allows it.
fn offer_cut(uris: &[String], sequence: u64) -> bool {
    let source = |mime: &str, text: String| MimeSource {
        source: Source::Bytes(text.into_bytes().into()),
        mime_type: MimeType::Specific(mime.to_owned()),
    };
    let sources = vec![
        source(URI_LIST, format!("{}\r\n", uris.join("\r\n"))),
        source(GNOME_FILES, format!("cut\n{}", uris.join("\n"))),
        source(KDE_CUT, "1".to_owned()),
    ];
    let (ready, is_ready) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut options = Options::new();
        options.foreground(true);
        let prepared = options.prepare_copy_multi(sources);
        let _ = ready.send(prepared.is_ok());
        if let Ok(prepared) = prepared {
            // Returns once something else is on the clipboard.
            let _ = prepared.serve();
            let _ = SEQUENCE.compare_exchange(
                sequence,
                sequence + 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            );
        }
    });
    is_ready.recv().unwrap_or(false)
}

fn run_wl_copy(mime: &str, payload: &str) {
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
}

pub fn read_files() -> Option<(Vec<PathBuf>, Mode)> {
    if has_wayland() && crate::linux_tools::command_exists("wl-paste") {
        // Files copied just now may still be on their way to the clipboard.
        let writer = WRITER.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(writer) = writer {
            let _ = writer.join();
        }
        // Only what is on the clipboard now: `FILES` may be long replaced.
        return read_wayland_files();
    }
    let ours = FILES.lock().unwrap_or_else(PoisonError::into_inner).clone();
    x11_files(ours, with_x11(|clipboard| clipboard.get().file_list()))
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
    if has_type(GNOME_FILES)
        && let Some(text) = wl_paste(&["--no-newline", "--type", GNOME_FILES])
        && let Some(parsed) = parse_gnome_copied_files(&text)
    {
        return Some(parsed);
    }
    if has_type(URI_LIST)
        && let Some(text) = wl_paste(&["--no-newline", "--type", URI_LIST])
    {
        let paths = crate::linux_tools::parse_uri_list(&text);
        if !paths.is_empty() {
            let mode = if has_type(KDE_CUT) {
                wl_paste(&["--no-newline", "--type", KDE_CUT])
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

    /// Uses the real clipboard and needs Wayland and `wl-clipboard`.
    #[test]
    #[ignore = "replaces the contents of the system clipboard"]
    fn cut_files_are_forgotten_once_text_is_copied() {
        let paths = [PathBuf::from("/tmp/a b.txt")];
        write_files(&paths, Mode::Cut).expect("write");
        let cut = sequence_number();
        let types = wl_paste(&["--list-types"]).expect("types");
        for mime in [URI_LIST, GNOME_FILES, KDE_CUT] {
            assert!(types.contains(mime), "{types}");
        }
        assert_eq!(read_files(), Some((paths.to_vec(), Mode::Cut)));
        let copied = Command::new("wl-copy").arg("text").status();
        assert!(copied.expect("wl-copy").success());
        assert_eq!(read_files(), None);
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert_ne!(sequence_number(), cut);
    }

    #[test]
    fn x11_pastes_what_was_copied_last_whoever_copied_it() {
        let files = |name: &str| vec![PathBuf::from(name)];
        let ours = Some((files("/ours"), Mode::Cut));
        let gone = || Some(Err(arboard::Error::ContentNotAvailable));
        assert_eq!(x11_files(ours.clone(), Some(Ok(files("/ours")))), ours);
        assert_eq!(
            x11_files(ours.clone(), Some(Ok(files("/theirs")))),
            Some((files("/theirs"), Mode::Copy))
        );
        assert_eq!(x11_files(ours.clone(), gone()), None);
        assert_eq!(x11_files(ours.clone(), None), ours);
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
