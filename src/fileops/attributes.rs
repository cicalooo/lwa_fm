//! What a copy keeps besides the contents: dates, permissions and the notes
//! other programs attach. All of it is best effort, since many network and
//! phone mounts can't hold it, and that is no reason to fail a finished copy.

use std::fs::{self, File, FileTimes, Metadata};
use std::io;
use std::path::Path;

/// Creates the file a copy is written to. Only the user can read it until it
/// gets the permissions of the original.
pub fn create_private(path: &Path) -> io::Result<File> {
    let mut options = File::options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

/// Lets the new file use the blocks of the original until either changes,
/// which makes a copy of any size instant. Btrfs, XFS, bcachefs and ZFS can.
#[cfg(target_os = "linux")]
pub fn share_contents(from: &File, to: &File) -> bool {
    rustix::fs::ioctl_ficlone(to, from).is_ok()
}

/// Lets the new file use the blocks of the original. Only done on Linux.
#[cfg(not(target_os = "linux"))]
pub const fn share_contents(_: &File, _: &File) -> bool {
    false
}

fn times(meta: &Metadata) -> FileTimes {
    let mut times = FileTimes::new();
    if let Ok(modified) = meta.modified() {
        times = times.set_modified(modified);
    }
    if let Ok(accessed) = meta.accessed() {
        times = times.set_accessed(accessed);
    }
    times
}

/// Gives `target`, just written, what `src` has besides its contents.
pub fn copy_file_details(src: &Path, from: &File, target: &Path, to: &File, meta: &Metadata) {
    #[cfg(target_os = "linux")]
    copy_notes(from, to);
    #[cfg(windows)]
    copy_origin(src, target);
    #[cfg(not(target_os = "linux"))]
    let _ = from;
    #[cfg(not(windows))]
    let _ = src;
    let _ = to.set_times(times(meta));
    copy_permissions(target, meta);
}

/// Gives the new folder `target` what `src` has besides its contents.
pub fn copy_folder_details(src: &Path, target: &Path, meta: &Metadata) {
    #[cfg(target_os = "linux")]
    if let (Ok(from), Ok(to)) = (File::open(src), File::open(target)) {
        copy_notes(&from, &to);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = src;
    if let Ok(folder) = open_folder(target) {
        let _ = folder.set_times(times(meta));
    }
    copy_permissions(target, meta);
}

/// Opens a folder so its dates can be changed.
fn open_folder(path: &Path) -> io::Result<File> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        File::options()
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)
    }
    #[cfg(not(windows))]
    {
        File::open(path)
    }
}

fn copy_permissions(target: &Path, meta: &Metadata) {
    #[allow(unused_mut)]
    let mut permissions = meta.permissions();
    #[cfg(unix)]
    if meta.is_file() {
        use std::os::unix::fs::PermissionsExt as _;
        // The copy belongs to this user, and a program that runs as its owner
        // must not start running as them.
        permissions.set_mode(permissions.mode() & 0o777);
    }
    if let Err(error) = fs::set_permissions(target, permissions) {
        log::warn!("Could not set permissions of {}: {error}", target.display());
    }
}

/// Copies the user's extended attributes: Dolphin's tags, ratings and
/// comments, and where a browser downloaded the file from.
#[cfg(target_os = "linux")]
fn copy_notes(from: &File, to: &File) {
    use rustix::fs::{XattrFlags, fgetxattr, flistxattr, fsetxattr};
    // As much as the kernel allows for the list and for one value.
    const LIMIT: usize = 64 * 1024;
    let mut names = Vec::with_capacity(LIMIT);
    if flistxattr(from, rustix::buffer::spare_capacity(&mut names)).is_err() {
        return;
    }
    for name in names.split(|&byte| byte == 0) {
        if !name.starts_with(b"user.") {
            continue;
        }
        let mut value = Vec::with_capacity(LIMIT);
        if fgetxattr(from, name, rustix::buffer::spare_capacity(&mut value)).is_ok() {
            let _ = fsetxattr(to, name, &value, XattrFlags::empty());
        }
    }
}

/// Copies the mark on downloaded files that makes Windows ask before it runs
/// them.
#[cfg(windows)]
fn copy_origin(src: &Path, target: &Path) {
    let mark = |path: &Path| {
        let mut stream = path.as_os_str().to_os_string();
        stream.push(":Zone.Identifier");
        std::path::PathBuf::from(stream)
    };
    if let Ok(origin) = fs::read(mark(src)) {
        let _ = fs::write(mark(target), origin);
    }
}
