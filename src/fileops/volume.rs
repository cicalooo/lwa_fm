//! Which volume (drive, partition, network share) items are on.

use std::path::Path;

/// `path`, or the closest folder around it that exists.
fn existing(path: &Path) -> &Path {
    path.ancestors()
        .find(|path| path.symlink_metadata().is_ok())
        .unwrap_or(path)
}

/// The number of the file system `path` is on, or would be on.
#[cfg(unix)]
pub fn device(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt as _;
    // Follows links, as opening something in the folder does.
    std::fs::metadata(existing(path))
        .ok()
        .map(|meta| meta.dev())
}

/// The number of the volume, which is only known on Unix.
#[cfg(not(unix))]
pub const fn device(_: &Path) -> Option<u64> {
    None
}

/// Whether `src` can be renamed into the folder `dst` instead of copied. A
/// guess in rare cases (bind mounts, drives mounted in a folder), so a rename
/// can still fail.
pub fn same(src: &Path, dst: &Path) -> bool {
    #[cfg(unix)]
    {
        // The folder's, because a link counts where it is, not where it leads.
        let from = device(src.parent().unwrap_or(src));
        from.is_some() && from == device(dst)
    }
    #[cfg(not(unix))]
    {
        existing(src).components().next() == existing(dst).components().next()
    }
}

/// Bytes the user may still write to the volume of `path`. `None` when the
/// system doesn't know, as for many network mounts.
#[cfg(unix)]
pub fn free_space(path: &Path) -> Option<u64> {
    let stats = rustix::fs::statvfs(existing(path)).ok()?;
    (stats.f_blocks > 0).then(|| stats.f_bavail.saturating_mul(stats.f_frsize))
}

#[cfg(windows)]
#[allow(unsafe_code)]
pub fn free_space(path: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt as _;
    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    use windows::core::PCWSTR;
    let wide: Vec<u16> = existing(path)
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut free = 0_u64;
    // SAFETY: the path is NUL-terminated and both outlive the call.
    unsafe { GetDiskFreeSpaceExW(PCWSTR(wide.as_ptr()), Some(&raw mut free), None, None) }.ok()?;
    Some(free)
}
