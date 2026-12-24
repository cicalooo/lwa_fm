//! Later launches hand their folder to the copy that is already running. It
//! opens a window at once, without starting the GPU driver again.

use std::ffi::{OsStr, OsString};
use std::io::{self, Read as _, Write as _};
use std::net::Shutdown;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crossbeam::queue::SegQueue;

/// Set by the launcher, and lets the new window take the focus.
const TOKEN_VAR: &str = "XDG_ACTIVATION_TOKEN";

/// A copy that takes longer than this to open the window is taken for stuck.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(1);

/// More than any path and token.
const MAX_REQUEST: u64 = 64 * 1024;

static REQUESTS: SegQueue<Request> = SegQueue::new();

struct Request {
    folder: PathBuf,
    token: OsString,
    /// Told once the window opens.
    launch: UnixStream,
}

fn socket_file() -> Option<PathBuf> {
    crate::paths::project_dirs().map(|dirs| dirs.data_dir.join("app.sock"))
}

/// Has the running copy open a window at `folder`. `false` when none answers.
pub fn hand_off(folder: &Path) -> bool {
    let token = std::env::var_os(TOKEN_VAR).unwrap_or_default();
    socket_file().is_some_and(|socket| ask(&socket, folder, &token).is_ok())
}

fn ask(socket: &Path, folder: &Path, token: &OsStr) -> io::Result<()> {
    let folder = std::path::absolute(folder)?;
    let mut stream = UnixStream::connect(socket)?;
    stream.set_write_timeout(Some(ANSWER_TIMEOUT))?;
    stream.set_read_timeout(Some(ANSWER_TIMEOUT))?;
    stream.write_all(&[folder.as_os_str().as_bytes(), b"\0", token.as_bytes()].concat())?;
    stream.shutdown(Shutdown::Write)?;
    stream.read_exact(&mut [0])
}

/// Takes launches from now on. Only for the copy that
/// [owns the settings](crate::paths::owns_settings).
pub fn listen() -> Option<UnixListener> {
    let socket = socket_file()?;
    // Left behind by a copy that has ended.
    let _ = std::fs::remove_file(&socket);
    UnixListener::bind(&socket)
        .inspect_err(|error| log::warn!("Later launches start on their own: {error}"))
        .ok()
}

/// Queues the launches `listener` gets for [`next_folder`].
pub fn serve(listener: UnixListener, ctx: egui::Context) {
    // Without the thread the listener closes, and later launches start on their own.
    let _ = std::thread::Builder::new()
        .name("launches".into())
        .spawn(move || {
            while let Ok((launch, _)) = listener.accept() {
                if let Ok(request) = read(launch) {
                    REQUESTS.push(request);
                    ctx.request_repaint();
                }
            }
        });
}

fn read(launch: UnixStream) -> io::Result<Request> {
    launch.set_read_timeout(Some(ANSWER_TIMEOUT))?;
    let mut bytes = Vec::new();
    (&launch).take(MAX_REQUEST).read_to_end(&mut bytes)?;
    let end = memchr::memchr(0, &bytes).ok_or(io::ErrorKind::InvalidData)?;
    let token = OsString::from_vec(bytes.split_off(end + 1));
    bytes.truncate(end);
    Ok(Request {
        folder: PathBuf::from(OsString::from_vec(bytes)),
        token,
        launch,
    })
}

/// Whether a launch waits for its window.
pub fn waiting() -> bool {
    !REQUESTS.is_empty()
}

/// The folder of the next launch still waiting for its window, which has to
/// open in this frame: it takes the launch's token from the environment.
pub fn next_folder() -> Option<PathBuf> {
    while let Some(mut request) = REQUESTS.pop() {
        // A launch that gave up has started on its own.
        if request.launch.write_all(&[1]).is_err() {
            continue;
        }
        if !request.token.is_empty() {
            // SAFETY: Rust code reads the environment under std's lock. C code
            // reading it on another thread right now is a risk egui-winit
            // already takes when it clears this variable for the new window.
            #[allow(unsafe_code)]
            unsafe {
                std::env::set_var(TOKEN_VAR, &request.token);
            }
        }
        return Some(request.folder);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_launch_is_answered_once_its_window_opens() {
        let dir = std::env::temp_dir().join(format!("lwa_fm_launch_{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let socket = dir.join("app.sock");
        let folder = Path::new(OsStr::from_bytes(b"/tmp/not utf-8 \xff"));

        assert!(
            ask(&socket, folder, OsStr::new("")).is_err(),
            "no copy runs"
        );

        let listener = UnixListener::bind(&socket).expect("bind");
        std::thread::scope(|scope| {
            let launch = scope.spawn(|| ask(&socket, folder, OsStr::new("")));
            let request = read(listener.accept().expect("accept").0).expect("request");
            assert!(!launch.is_finished(), "answered before the window opened");
            REQUESTS.push(request);
            assert!(waiting());
            assert_eq!(next_folder().as_deref(), Some(folder));
            launch.join().expect("join").expect("answered");
        });

        // One that gave up is skipped.
        let (gone, launch) = UnixStream::pair().expect("pair");
        drop(gone);
        REQUESTS.push(Request {
            folder: folder.into(),
            token: OsString::new(),
            launch,
        });
        assert_eq!(next_folder(), None);

        drop(listener);
        assert!(
            ask(&socket, folder, OsStr::new("")).is_err(),
            "a left over file"
        );
        std::fs::remove_dir_all(dir).expect("clean up");
    }
}
