//! Keeps copies honest. The system takes written data into memory at once and
//! sends it on later, so to a slow disk or a network folder a copy looks done
//! within a second and then hangs until gigabytes have really arrived.

use std::fs::File;
use std::io;
use std::ops::Range;
use std::os::fd::{AsRawFd as _, IntoRawFd as _};
use std::time::{Duration, Instant};

/// Enough on its way at once that a gigabit network is never idle.
const WINDOW: u64 = 32 * 1024 * 1024;
const SMALLEST_WINDOW: u64 = 1024 * 1024;
/// Waits longer than this make the window smaller, as progress, Pause and
/// Cancel stand still meanwhile.
const LONG_WAIT: Duration = Duration::from_secs(1);

/// Lets at most two windows of a copy wait in memory.
#[derive(Debug)]
pub struct WriteBehind {
    window: u64,
    written: u64,
    /// What is on its way to the disk; everything before it has arrived.
    sent: Range<u64>,
}

impl Default for WriteBehind {
    fn default() -> Self {
        Self {
            window: WINDOW,
            written: 0,
            sent: 0..0,
        }
    }
}

impl WriteBehind {
    /// Starts a new file, with the window that suited the ones before it.
    pub const fn next_file(&mut self) {
        self.written = 0;
        self.sent = 0..0;
    }

    /// Counts `bytes` just added to the end of `file`. Once there is a window
    /// of them, sends it on and waits until the one before it has arrived.
    pub fn wrote(&mut self, file: &File, bytes: u64) -> io::Result<()> {
        self.written += bytes;
        let next = self.sent.end..self.written;
        if next.end - next.start < self.window {
            return Ok(());
        }
        sync(file, &next, libc::SYNC_FILE_RANGE_WRITE)?;
        let started = Instant::now();
        sync(
            file,
            &self.sent,
            libc::SYNC_FILE_RANGE_WAIT_BEFORE
                | libc::SYNC_FILE_RANGE_WRITE
                | libc::SYNC_FILE_RANGE_WAIT_AFTER,
        )?;
        self.window = window_after(self.window, started.elapsed());
        self.sent = next;
        Ok(())
    }
}

fn window_after(window: u64, waited: Duration) -> u64 {
    if waited > LONG_WAIT {
        (window / 2).max(SMALLEST_WINDOW)
    } else {
        window
    }
}

fn sync(file: &File, range: &Range<u64>, flags: libc::c_uint) -> io::Result<()> {
    // An empty range would mean everything up to the end.
    if range.is_empty() {
        return Ok(());
    }
    // SAFETY: only takes numbers, and `file` keeps the descriptor open.
    #[allow(unsafe_code)]
    let result = unsafe {
        libc::sync_file_range(
            file.as_raw_fd(),
            range.start.cast_signed(),
            (range.end - range.start).cast_signed(),
            flags,
        )
    };
    if result == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    match error.kind() {
        // Some file systems can't be asked; they write as they see fit.
        io::ErrorKind::Unsupported | io::ErrorKind::InvalidInput => Ok(()),
        _ => Err(error),
    }
}

/// Closes a written file. Network folders only say now when data that was
/// still on its way didn't arrive, which dropping the file would ignore.
pub fn close(file: File) -> io::Result<()> {
    // SAFETY: the descriptor belongs to `file`, which is gone after this.
    #[allow(unsafe_code)]
    let result = unsafe { libc::close(file.into_raw_fd()) };
    if result == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.kind() == io::ErrorKind::Interrupted {
        // That kind stands for a cancel by the user here.
        return Err(io::Error::other("the end of the file may not have arrived"));
    }
    Err(error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_long_waits_make_the_window_smaller() {
        assert_eq!(window_after(WINDOW, Duration::from_millis(400)), WINDOW);
        assert_eq!(window_after(WINDOW, Duration::from_secs(2)), WINDOW / 2);
        assert_eq!(
            window_after(SMALLEST_WINDOW, Duration::from_secs(9)),
            SMALLEST_WINDOW
        );
    }

    #[test]
    fn at_most_two_windows_wait_in_memory() {
        use std::io::Write as _;
        let path = std::env::temp_dir().join(format!("dirfleet_behind_{}", std::process::id()));
        let mut file = File::create(&path).expect("file");
        let mut behind = WriteBehind::default();
        let chunk = vec![1; 1024 * 1024];
        for _ in 0..100 {
            file.write_all(&chunk).expect("write");
            behind.wrote(&file, chunk.len() as u64).expect("sync");
            assert!(behind.written - behind.sent.start <= 2 * WINDOW + chunk.len() as u64);
        }
        assert!(behind.sent.start >= WINDOW, "the first one has arrived");
        behind.next_file();
        assert_eq!((behind.written, behind.sent), (0, 0..0));
        close(file).expect("closes");
        let _ = std::fs::remove_file(path);
    }
}
