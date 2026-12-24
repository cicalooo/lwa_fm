//! Copy, cut and paste of files through the system clipboard.
//!
//! On Windows this uses the same clipboard formats as Explorer (`CF_HDROP`
//! plus `Preferred DropEffect`), so files can be copied between `DirFleet` and
//! Explorer in both directions. On macOS it uses file URLs on the general
//! pasteboard, as Finder does. On Linux Wayland it uses `wl-clipboard`
//! (`text/uri-list`, `x-special/gnome-copied-files`, and KDE cut selection)
//! and on X11 `text/uri-list`.

#[cfg(all(unix, not(target_os = "macos")))]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

use crate::fileops::Contents;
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

pub fn read_text() -> Option<String> {
    arboard::Clipboard::new().ok()?.get_text().ok()
}

/// The text or picture on the clipboard, for pasting it as a file, with a name
/// that suits it.
pub fn read_contents() -> Option<(&'static str, Contents)> {
    let mut clipboard = arboard::Clipboard::new().ok()?;
    // Text first: apps that copy text often add a picture of it.
    if let Ok(text) = clipboard.get_text()
        && !text.trim().is_empty()
    {
        return Some((name_for_text(&text), Contents::Text(text)));
    }
    let picture = clipboard.get_image().ok()?;
    let width = u32::try_from(picture.width).ok()?;
    let height = u32::try_from(picture.height).ok()?;
    let image = image::RgbaImage::from_raw(width, height, picture.bytes.into_owned())?;
    Some(("Pasted image.png", Contents::Image(image)))
}

/// A file name for pasted text, with the extension of what it looks like.
fn name_for_text(text: &str) -> &'static str {
    let start = text.trim_start().trim_start_matches('\u{feff}');
    let begins = |tag: &str| {
        start
            .get(..tag.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(tag))
    };
    if start.starts_with(['{', '[']) && serde_json::from_str::<serde::de::IgnoredAny>(text).is_ok()
    {
        "Pasted text.json"
    } else if begins("<!doctype html") || begins("<html") {
        "Pasted text.html"
    } else if begins("<svg") {
        "Pasted text.svg"
    } else if begins("<?xml") {
        if text.contains("<svg") {
            "Pasted text.svg"
        } else {
            "Pasted text.xml"
        }
    } else if begins("#!")
        && start
            .lines()
            .next()
            .is_some_and(|line| line.contains("python"))
    {
        "Pasted text.py"
    } else if begins("#!") {
        "Pasted text.sh"
    } else {
        "Pasted text.txt"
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
    use super::{Mode, name_for_text, read_files, sequence_number, write_files};
    use std::path::PathBuf;

    #[test]
    fn pasted_text_is_named_after_what_it_is() {
        for (text, name) in [
            ("hello", "Pasted text.txt"),
            (" {\"nodes\": [1, 2]}", "Pasted text.json"),
            ("{ not json }", "Pasted text.txt"),
            ("<!DOCTYPE HTML><p>", "Pasted text.html"),
            ("<?xml version=\"1.0\"?><svg/>", "Pasted text.svg"),
            ("#!/usr/bin/env python3\n", "Pasted text.py"),
            ("#!/bin/sh\n", "Pasted text.sh"),
            ("é", "Pasted text.txt"),
        ] {
            assert_eq!(name_for_text(text), name, "{text}");
        }
    }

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
