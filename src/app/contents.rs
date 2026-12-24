//! What is inside files and folders that have no picture: the beginning of a
//! text file, and the items of a folder. Read in the background, for Quick
//! Look, the inspector and the Size column.

use crate::data::files::EntryRef;
use egui::Ui;
use lru::LruCache;
use std::fs::File;
use std::io::Read as _;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

/// How much of a text file is shown.
const TEXT_BYTES: usize = 64 * 1024;
/// How many items of a folder are named.
const FOLDER_NAMES: usize = 200;
/// Counting stops here, so a folder with a huge number of items is quick too.
const FOLDER_LIMIT: usize = 10_000;

/// Reads a few files at a time, apart from the pool that lists folders: a
/// slow drive must not hold those up.
static READERS: LazyLock<rayon::ThreadPool> = LazyLock::new(|| {
    rayon::ThreadPoolBuilder::new()
        .num_threads(2)
        .thread_name(|i| format!("contents_{i}"))
        .build()
        .expect("Failed to create the contents thread pool")
});

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Contents {
    Text {
        text: String,
        /// The file goes on after this.
        cut: bool,
    },
    Folder(FolderItems),
    /// Nothing that can be shown as text.
    Unknown,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FolderItems {
    pub folders: usize,
    pub files: usize,
    /// Folders first, each with whether it is one.
    names: Vec<(String, bool)>,
    /// There are more than [`FOLDER_LIMIT`].
    more: bool,
}

impl FolderItems {
    fn read(path: &Path, show_hidden: bool) -> Option<Self> {
        let mut items = Self::default();
        let mut names = Vec::new();
        for entry in std::fs::read_dir(path).ok()?.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if crate::data::files::is_system_clutter(&name)
                || (!show_hidden && crate::data::files::is_hidden_name(&name))
            {
                continue;
            }
            if items.folders + items.files == FOLDER_LIMIT {
                items.more = true;
                break;
            }
            let is_folder = entry
                .file_type()
                .is_ok_and(|kind| kind.is_dir() || (kind.is_symlink() && entry.path().is_dir()));
            if is_folder {
                items.folders += 1;
            } else {
                items.files += 1;
            }
            names.push((name, is_folder));
        }
        names.sort_by_cached_key(|(name, is_folder)| (!is_folder, name.to_lowercase()));
        names.truncate(FOLDER_NAMES);
        items.names = names;
        Some(items)
    }

    pub const fn count(&self) -> usize {
        self.folders + self.files
    }

    /// "12 items", "1 item", "10000+ items".
    pub fn label(&self) -> String {
        match self.count() {
            1 => "1 item".to_owned(),
            count if self.more => format!("{count}+ items"),
            count => format!("{count} items"),
        }
    }
}

/// Text in one of the encodings files really have, or `None` for anything
/// that isn't text. `whole` says that `bytes` is all of the file.
fn decode(bytes: &[u8], whole: bool) -> Option<String> {
    let utf16 = |bytes: &[u8], unit: fn([u8; 2]) -> u16| {
        let units: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|pair| unit([pair[0], pair[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    };
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        return Some(utf16(rest, u16::from_le_bytes));
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        return Some(utf16(rest, u16::from_be_bytes));
    }
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    if bytes.contains(&0) {
        return None;
    }
    match std::str::from_utf8(bytes) {
        Ok(text) => Some(text.to_owned()),
        // Cut in the middle of a character.
        Err(error) if !whole && error.error_len().is_none() => {
            Some(String::from_utf8_lossy(&bytes[..error.valid_up_to()]).into_owned())
        }
        Err(_) => {
            // Older files use one byte per letter. Anything else has far more
            // control characters than text does.
            let control = bytes
                .iter()
                .filter(|&&byte| {
                    byte < 0x20 && !matches!(byte, b'\t' | b'\n' | b'\r' | 0x0C | 0x1B)
                })
                .count();
            (control * 100 <= bytes.len())
                .then(|| bytes.iter().map(|&byte| char::from(byte)).collect())
        }
    }
}

fn read_file(path: &Path) -> Contents {
    let read = || -> Option<Contents> {
        // Opening a pipe would wait for someone to write to it.
        let meta = std::fs::metadata(path).ok()?;
        if !meta.is_file() || is_online_only(&meta) {
            return None;
        }
        let mut bytes = Vec::with_capacity(TEXT_BYTES + 1);
        File::open(path)
            .ok()?
            .take(TEXT_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        let cut = bytes.len() > TEXT_BYTES;
        bytes.truncate(TEXT_BYTES);
        let text = decode(&bytes, !cut)?;
        Some(Contents::Text { text, cut })
    };
    read().unwrap_or(Contents::Unknown)
}

/// Whether reading the file would download it from the cloud first.
#[cfg(windows)]
fn is_online_only(meta: &std::fs::Metadata) -> bool {
    const OFFLINE: u32 = 0x1000;
    const RECALL_ON_OPEN: u32 = 0x0004_0000;
    const RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;
    std::os::windows::fs::MetadataExt::file_attributes(meta)
        & (OFFLINE | RECALL_ON_OPEN | RECALL_ON_DATA_ACCESS)
        != 0
}

/// Whether reading the file would download it from the cloud first.
#[cfg(not(windows))]
const fn is_online_only(_: &std::fs::Metadata) -> bool {
    false
}

/// An item as it was when last looked at. A folder's date changes when an
/// item is added or removed, and a file's when it is written to.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Key {
    path: PathBuf,
    revision: u128,
    size: u64,
    show_hidden: bool,
}

/// `None` while it is being read.
type Slot = Option<Arc<Contents>>;

static CACHE: LazyLock<Mutex<LruCache<Key, Slot>>> =
    LazyLock::new(|| Mutex::new(LruCache::new(NonZeroUsize::new(512).expect("not zero"))));

/// What is inside `entry`, once it is known; the first call starts reading.
pub fn of_entry(entry: &EntryRef<'_>, show_hidden: bool) -> Option<Arc<Contents>> {
    let key = Key {
        path: entry.get_path(),
        revision: entry.meta.source_revision,
        size: entry.meta.size,
        show_hidden,
    };
    let is_folder = !entry.is_file();
    let mut cache = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(slot) = cache.get(&key) {
        return slot.clone();
    }
    cache.put(key.clone(), None);
    drop(cache);
    READERS.spawn_fifo(move || {
        let contents = if is_folder {
            FolderItems::read(&key.path, show_hidden).map_or(Contents::Unknown, Contents::Folder)
        } else {
            read_file(&key.path)
        };
        CACHE
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .put(key, Some(Arc::new(contents)));
        crate::watcher::request_repaint();
    });
    None
}

/// The number of items in the folder `entry`, for the Size column.
pub fn folder_count(entry: &EntryRef<'_>, show_hidden: bool) -> Option<String> {
    match of_entry(entry, show_hidden)?.as_ref() {
        Contents::Folder(items) => Some(items.label()),
        _ => None,
    }
}

impl Contents {
    /// Draws the contents in at most `max_height`. False when there is
    /// nothing to draw.
    pub fn show(&self, ui: &mut Ui, max_height: f32) -> bool {
        let area = || {
            egui::ScrollArea::vertical()
                .max_height(max_height)
                .auto_shrink([false, true])
        };
        match self {
            Self::Unknown => return false,
            Self::Text { text, .. } if text.trim().is_empty() => {
                ui.weak("This file is empty.");
            }
            Self::Text { text, cut } => {
                area().show(ui, |ui| {
                    ui.add(
                        egui::Label::new(egui::RichText::new(text).monospace())
                            .wrap()
                            .selectable(false),
                    );
                    if *cut {
                        ui.weak("…");
                    }
                });
            }
            Self::Folder(items) if items.count() == 0 => {
                ui.weak("This folder is empty.");
            }
            Self::Folder(items) => {
                let (folders, files) = (items.folders, items.files);
                ui.weak(format!(
                    "{folders} {}, {files} {}{}",
                    if folders == 1 { "folder" } else { "folders" },
                    if files == 1 { "file" } else { "files" },
                    if items.more { " and more" } else { "" }
                ));
                area().show(ui, |ui| {
                    for (name, is_folder) in &items.names {
                        ui.horizontal(|ui| {
                            ui.label(super::ui::glyph(if *is_folder {
                                lucide_icons::Icon::Folder
                            } else {
                                lucide_icons::Icon::File
                            }));
                            ui.add(egui::Label::new(name).truncate().selectable(false));
                        });
                    }
                    if items.count() > items.names.len() {
                        ui.weak("…");
                    }
                });
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::{Contents, FolderItems, TEXT_BYTES, decode, read_file};

    #[test]
    fn text_is_told_from_other_files() {
        assert_eq!(decode(b"plain", true).as_deref(), Some("plain"));
        assert_eq!(
            decode("\u{feff}größe".as_bytes(), true).as_deref(),
            Some("größe")
        );
        assert_eq!(decode(b"\xFF\xFEh\0i\0", true).as_deref(), Some("hi"));
        assert_eq!(decode(b"\xFE\xFF\0h\0i", true).as_deref(), Some("hi"));
        // An older file, one byte per letter.
        assert_eq!(
            decode(b"caf\xE9 au lait", true).as_deref(),
            Some("café au lait")
        );
        assert_eq!(decode(b"\x89PNG\r\n\x1a\n\0\0\0", true), None);
        assert_eq!(decode(b"\x80\x01\x02\x03\x04\x05", true), None);
        // The end is in the middle of a letter.
        assert_eq!(decode(b"na\xC3", false).as_deref(), Some("na"));
    }

    #[test]
    fn long_files_are_cut_and_folders_counted() {
        let dir = std::env::temp_dir().join(format!("lwa_contents_{}", std::process::id()));
        std::fs::create_dir_all(dir.join("Zoo")).expect("dir");
        let long = dir.join("long.log");
        std::fs::write(&long, "é".repeat(TEXT_BYTES)).expect("write");
        std::fs::write(dir.join(".hidden"), "").expect("write");
        let Contents::Text { text, cut } = read_file(&long) else {
            panic!("the file is text");
        };
        assert!(cut);
        assert_eq!(text.chars().count(), TEXT_BYTES / 2);

        let items = FolderItems::read(&dir, false).expect("folder");
        assert_eq!((items.folders, items.files), (1, 1));
        assert_eq!(items.names[0], ("Zoo".to_owned(), true), "folders first");
        assert_eq!(items.label(), "2 items");
        assert_eq!(FolderItems::read(&dir, true).expect("folder").count(), 3);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_pipe_is_not_opened() {
        let dir = std::env::temp_dir().join(format!("lwa_pipe_{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let pipe = dir.join("pipe");
        let made = std::process::Command::new("mkfifo").arg(&pipe).status();
        assert!(made.expect("mkfifo").success());
        assert_eq!(read_file(&pipe), Contents::Unknown);
        let _ = std::fs::remove_dir_all(dir);
    }
}
