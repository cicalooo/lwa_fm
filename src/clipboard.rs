//! Copy, cut and paste of files through the system clipboard.
//!
//! On Windows this uses the same clipboard formats as Explorer (`CF_HDROP`
//! plus `Preferred DropEffect`), so files can be copied between `DirFleet` and
//! Explorer in both directions. On macOS it uses file URLs on the general
//! pasteboard, as Finder does. On Linux Wayland it uses `wl-clipboard`
//! (`text/uri-list`, `x-special/gnome-copied-files`, and KDE cut selection)
//! and on X11 an in-process clipboard, with the paths as text for other apps.

#[cfg(all(unix, not(target_os = "macos")))]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Copy,
    Cut,
}

/// Puts `paths` on the clipboard for a later paste.
pub fn write_files(paths: &[PathBuf], mode: Mode) -> Result<(), String> {
    #[cfg(windows)]
    {
        windows::write_files(paths, mode)
    }
    #[cfg(target_os = "macos")]
    {
        macos::write_files(paths, mode)
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        linux::write_files(paths, mode)
    }
}

/// The files on the clipboard, if it holds files.
pub fn read_files() -> Option<(Vec<PathBuf>, Mode)> {
    #[cfg(windows)]
    {
        windows::read_files()
    }
    #[cfg(target_os = "macos")]
    {
        macos::read_files()
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        linux::read_files()
    }
}

/// Changes whenever anything (in any application) writes to the clipboard.
pub fn sequence_number() -> u64 {
    #[cfg(windows)]
    {
        windows::sequence_number()
    }
    #[cfg(target_os = "macos")]
    {
        macos::sequence_number()
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        linux::sequence_number()
    }
}

#[cfg(test)]
mod tests {
    use super::{Mode, read_files, sequence_number, write_files};
    use std::path::PathBuf;

    /// Uses the real system clipboard, so it only runs on request.
    #[test]
    #[ignore = "replaces the contents of the system clipboard"]
    fn files_round_trip_through_the_clipboard() {
        let paths = vec![
            std::env::temp_dir().join("a file.txt"),
            std::env::temp_dir().join("zażółć folder"),
        ];
        let before = sequence_number();
        write_files(&paths, Mode::Cut).expect("write");
        assert_ne!(sequence_number(), before);
        assert_eq!(read_files(), Some((paths.clone(), Mode::Cut)));
        write_files(&paths[..1], Mode::Copy).expect("write");
        assert_eq!(
            read_files(),
            Some((vec![PathBuf::from(&paths[0])], Mode::Copy))
        );
    }
}
