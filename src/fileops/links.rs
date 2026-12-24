//! Links to files and folders: symbolic links, and on Windows also junctions,
//! which lead to folders and take no special rights to make.

use super::worker::put_in_place;
use std::io;
use std::path::Path;

/// Makes `link` lead to the item `to`.
#[cfg(unix)]
pub fn create(to: &Path, link: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(to, link)
}

/// Makes `link` lead to the item `to`.
#[cfg(windows)]
pub fn create(to: &Path, link: &Path) -> io::Result<()> {
    use std::os::windows::fs::{symlink_dir, symlink_file};
    if to.is_dir() {
        // Junctions can't lead to network folders, symbolic links can.
        return symlink_dir(to, link).or_else(|_| junction::create(to, link));
    }
    symlink_file(to, link).map_err(|error| {
        const PRIVILEGE_NOT_HELD: i32 = 1314;
        if error.raw_os_error() == Some(PRIVILEGE_NOT_HELD) {
            io::Error::other("Windows only makes links to files with Developer Mode on")
        } else {
            error
        }
    })
}

/// Copies the link `src` to `target`, in place of what is there. `None` when
/// this system can't, and what the link leads to should be copied instead.
#[cfg(unix)]
#[allow(clippy::unnecessary_wraps)]
pub fn copy(src: &Path, target: &Path) -> Option<io::Result<()>> {
    Some(std::fs::read_link(src).and_then(|to| put_in_place(target, |part| create(&to, part))))
}

/// Copies the link `src` to `target`, in place of what is there. `None` when
/// this system can't, and what the link leads to should be copied instead.
#[cfg(windows)]
pub fn copy(src: &Path, target: &Path) -> Option<io::Result<()>> {
    use std::os::windows::fs::{FileTypeExt as _, symlink_dir, symlink_file};
    let make = |write: &dyn Fn(&Path) -> io::Result<()>| put_in_place(target, |part| write(part));
    let kind = src.symlink_metadata().ok()?.file_type();
    if junction::exists(src).unwrap_or(false) {
        let to = match junction::get_target(src) {
            Ok(to) => to,
            Err(error) => return Some(Err(error)),
        };
        return Some(make(&|part| junction::create(&to, part)));
    }
    let to = match std::fs::read_link(src) {
        Ok(to) => to,
        Err(error) => return Some(Err(error)),
    };
    if kind.is_symlink_dir() {
        return Some(make(&|part| symlink_dir(&to, part)));
    }
    make(&|part| symlink_file(&to, part)).ok().map(Ok)
}
