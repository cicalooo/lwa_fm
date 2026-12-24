//! Sharing dragged files with sandboxed (Flatpak) apps through the desktop's
//! [FileTransfer portal](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.FileTransfer.html).
//!
//! Such apps can't open most paths. Given a transfer's key instead, the portal
//! hands them the files.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::Context as _;
use zbus::blocking::{Connection, connection};
use zbus::zvariant::{DynamicType, Fd, Value};

/// The drag-and-drop type whose data is a transfer's key.
pub const MIME: &str = "application/vnd.portal.filetransfer";

/// D-Bus limits how many open files one message may carry.
const MAX_FILES_PER_CALL: usize = 16;

/// The session bus, where the portal is. Stays connected, because the portal
/// ends a transfer when the app that started it disconnects.
pub fn portal() -> anyhow::Result<&'static Connection> {
    static SESSION: OnceLock<zbus::Result<Connection>> = OnceLock::new();
    SESSION
        .get_or_init(|| {
            connection::Builder::session()?
                .method_timeout(Duration::from_secs(2))
                .build()
        })
        .as_ref()
        .context("no session bus")
}

fn call<B>(portal: &Connection, method: &str, body: &B) -> zbus::Result<zbus::Message>
where
    B: serde::Serialize + DynamicType,
{
    portal.call_method(
        Some("org.freedesktop.portal.Documents"),
        "/org/freedesktop/portal/documents",
        Some("org.freedesktop.portal.FileTransfer"),
        method,
        body,
    )
}

/// Files that any app given [`Self::key`] can read, until this is dropped.
pub struct FileTransfer {
    portal: Connection,
    key: String,
}

impl FileTransfer {
    pub fn share(portal: &Connection, paths: &[PathBuf]) -> anyhow::Result<Self> {
        // The portal swaps a link for its target, so an app asked to move the
        // link would move the real file.
        anyhow::ensure!(
            !paths.iter().any(|path| path.is_symlink()),
            "links can't be shared"
        );
        // Apps may read the files more than once, or while only hovered over.
        let options = HashMap::from([("autostop", Value::from(false))]);
        let key = call(portal, "StartTransfer", &(options,))?
            .body()
            .deserialize()?;
        let transfer = Self {
            portal: portal.clone(),
            key,
        };
        for batch in paths.chunks(MAX_FILES_PER_CALL) {
            let files = batch
                .iter()
                .map(|path| {
                    OpenOptions::new()
                        .read(true)
                        .custom_flags(libc::O_PATH)
                        .open(path)
                })
                .collect::<std::io::Result<Vec<File>>>()?;
            let fds: Vec<Fd<'_>> = files.iter().map(Fd::from).collect();
            let options = HashMap::<&str, Value<'_>>::new();
            call(portal, "AddFiles", &(&transfer.key, fds, options))?;
        }
        Ok(transfer)
    }

    pub fn key(&self) -> &str {
        &self.key
    }
}

impl Drop for FileTransfer {
    fn drop(&mut self) {
        let _ = call(&self.portal, "StopTransfer", &(&self.key,));
    }
}

/// The files another app shared under `key`.
pub fn retrieve(portal: &Connection, key: &str) -> anyhow::Result<Vec<PathBuf>> {
    // GTK sends the NUL byte its strings end in along with the key.
    let key = key.trim_end_matches('\0');
    let options = HashMap::<&str, Value<'_>>::new();
    Ok(call(portal, "RetrieveFiles", &(key, options))?
        .body()
        .deserialize()?)
}

#[cfg(test)]
// The code zbus generates for the stand-in portal.
#[allow(clippy::needless_pass_by_value, clippy::used_underscore_binding)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;
    use std::sync::{Arc, Mutex};
    use zbus::zvariant::{OwnedFd, OwnedValue};

    /// The portal's rules that matter here: a key reads the files back, once
    /// unless `autostop` is off, and a call takes at most 16 of them.
    #[derive(Default)]
    struct Portal {
        files: Vec<String>,
        autostop: bool,
        running: Arc<Mutex<bool>>,
    }

    #[zbus::interface(name = "org.freedesktop.portal.FileTransfer")]
    impl Portal {
        fn start_transfer(&mut self, options: HashMap<String, OwnedValue>) -> String {
            self.autostop = options
                .get("autostop")
                .is_none_or(|value| bool::try_from(value).expect("a bool"));
            *self.running.lock().expect("lock") = true;
            "key".to_owned()
        }

        fn add_files(
            &mut self,
            key: &str,
            fds: Vec<OwnedFd>,
            _options: HashMap<String, OwnedValue>,
        ) -> zbus::fdo::Result<()> {
            if key != "key" || fds.len() > 16 {
                return Err(zbus::fdo::Error::InvalidArgs(fds.len().to_string()));
            }
            for fd in fds {
                let fd = std::os::fd::AsRawFd::as_raw_fd(&fd);
                let path = std::fs::read_link(format!("/proc/self/fd/{fd}")).expect("open file");
                self.files.push(path.to_string_lossy().into_owned());
            }
            Ok(())
        }

        fn retrieve_files(
            &self,
            key: &str,
            _options: HashMap<String, OwnedValue>,
        ) -> zbus::fdo::Result<Vec<String>> {
            let mut running = self.running.lock().expect("lock");
            if key != "key" || !*running {
                return Err(zbus::fdo::Error::AccessDenied("Invalid transfer".into()));
            }
            *running = !self.autostop;
            drop(running);
            Ok(self.files.clone())
        }

        fn stop_transfer(&self, _key: &str) {
            *self.running.lock().expect("lock") = false;
        }
    }

    /// A connection to a [`Portal`], what keeps it up, and whether it is sharing.
    fn portal() -> (Connection, Connection, Arc<Mutex<bool>>) {
        let portal = Portal::default();
        let running = portal.running.clone();
        let (ours, theirs) = UnixStream::pair().expect("socket pair");
        let server = std::thread::spawn(move || {
            zbus::blocking::connection::Builder::async_io_unix_stream(theirs)
                .server(zbus::Guid::generate())
                .and_then(|server| {
                    server
                        .p2p()
                        .serve_at("/org/freedesktop/portal/documents", portal)
                })
                .and_then(zbus::blocking::connection::Builder::build)
                .expect("portal")
        });
        let client = zbus::blocking::connection::Builder::async_io_unix_stream(ours)
            .p2p()
            .build()
            .expect("client");
        (client, server.join().expect("portal thread"), running)
    }

    fn files(name: &str, count: usize) -> (PathBuf, Vec<PathBuf>) {
        let dir = std::env::temp_dir().join(format!("lwa_transfer_{name}_{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let dir = dir.canonicalize().expect("temp dir");
        let paths = (0..count)
            .map(|i| {
                let path = dir.join(format!("clip {i}.mp4"));
                std::fs::write(&path, b"video").expect("write");
                path
            })
            .collect();
        (dir, paths)
    }

    #[test]
    fn shared_files_can_be_read_back_more_than_once() {
        let (client, _portal, _) = portal();
        let (dir, paths) = files("read", 40);
        let transfer = FileTransfer::share(&client, &paths).expect("share");
        assert_eq!(retrieve(&client, transfer.key()).expect("first"), paths);
        assert_eq!(retrieve(&client, transfer.key()).expect("again"), paths);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn keys_from_gtk_end_in_a_nul_byte() {
        let (client, _portal, _) = portal();
        let (dir, paths) = files("nul", 1);
        let transfer = FileTransfer::share(&client, &paths).expect("share");
        let key = format!("{}\0", transfer.key());
        assert_eq!(retrieve(&client, &key).expect("files"), paths);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn dropping_the_transfer_ends_access() {
        let (client, _portal, running) = portal();
        let (dir, paths) = files("drop", 1);
        let transfer = FileTransfer::share(&client, &paths).expect("share");
        assert!(*running.lock().expect("lock"));
        drop(transfer);
        assert!(!*running.lock().expect("lock"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn links_are_not_shared_because_the_portal_swaps_them_for_their_target() {
        let (client, _portal, running) = portal();
        let (dir, mut paths) = files("link", 1);
        let link = dir.join("link.mp4");
        std::os::unix::fs::symlink(&paths[0], &link).expect("link");
        paths.push(link);
        assert!(FileTransfer::share(&client, &paths).is_err());
        assert!(!*running.lock().expect("lock"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_file_that_cannot_be_opened_leaves_no_transfer_behind() {
        let (client, _portal, running) = portal();
        let (dir, mut paths) = files("missing", 1);
        paths.push(dir.join("missing.mp4"));
        assert!(FileTransfer::share(&client, &paths).is_err());
        assert!(!*running.lock().expect("lock"));
        let _ = std::fs::remove_dir_all(dir);
    }
}
