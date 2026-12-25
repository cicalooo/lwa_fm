//! File operations (copy, move, trash, delete, rename, create) run on a
//! background worker, with progress reporting, cancellation and undo.
//!
//! The UI decides how name conflicts are handled before an operation starts
//! ([`ConflictPolicy`]), so the worker never has to stop and ask.

mod attributes;
#[cfg(target_os = "macos")]
mod clone;
mod links;
mod naming;
pub mod trash_bin;
pub mod volume;
mod worker;
#[cfg(target_os = "linux")]
mod write_behind;

pub use naming::{copy_name, is_respelling, unique_name, validate_name};
pub use worker::{Checksums, FileOpEvent, Outcome, Worker, exists, put_in_place};

use crate::helper::on_disk;
use std::path::{Path, PathBuf};

/// What to do when a target name already exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConflictPolicy {
    /// Overwrite files; merge folders into the existing folder. A folder never
    /// gives way to a file, nor a file to a folder.
    Replace,
    /// Like `Replace`, but only for files older than the new ones.
    ReplaceOlder,
    /// Like `Replace`, but leave files alone that have the size and date of
    /// the new ones. Finishes a copy that was cut short without redoing it.
    ReplaceChanged,
    /// Leave the existing item alone and skip the source.
    Skip,
    /// Give the new item a free name such as `name (2).txt`.
    #[default]
    KeepBoth,
}

#[derive(Debug, Clone)]
pub enum FileOp {
    Copy {
        srcs: Vec<PathBuf>,
        dst: PathBuf,
        policy: ConflictPolicy,
    },
    Move {
        srcs: Vec<PathBuf>,
        dst: PathBuf,
        policy: ConflictPolicy,
    },
    /// Move to the Recycle Bin / trash.
    Trash(Vec<PathBuf>),
    /// Delete permanently.
    Delete(Vec<PathBuf>),
    /// Put items from the Recycle Bin back where they came from.
    RestoreTrashed(Vec<trash_bin::TrashKey>),
    /// Delete items in the Recycle Bin permanently.
    PurgeTrashed(Vec<trash_bin::TrashKey>),
    /// Delete everything in the Recycle Bin permanently.
    EmptyTrash,
    Rename {
        from: PathBuf,
        to: PathBuf,
    },
    /// Several renames as one undoable step (batch rename).
    RenameMany(Vec<(PathBuf, PathBuf)>),
    NewFolder {
        parent: PathBuf,
    },
    NewFile {
        parent: PathBuf,
        /// Changed to a free name, such as `name (2).txt`, when it is taken.
        name: String,
        contents: Contents,
    },
    /// Make a link to each item in a folder.
    Link {
        srcs: Vec<PathBuf>,
        dst: PathBuf,
    },
    /// Copy each item next to itself as "name - Copy".
    Duplicate(Vec<PathBuf>),
    /// Work out the SHA-256 of files, and compare it with an expected one.
    Checksum {
        files: Vec<PathBuf>,
        expected: Option<String>,
    },
    /// Reverts an earlier operation.
    Undo(Undo),
}

/// What a new file starts out with.
#[derive(Clone, Default)]
pub enum Contents {
    #[default]
    Empty,
    Text(String),
    /// A picture, saved as PNG.
    Image(image::RgbaImage),
}

impl std::fmt::Debug for Contents {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => f.write_str("Empty"),
            Self::Text(text) => write!(f, "Text({} bytes)", text.len()),
            Self::Image(image) => write!(f, "Image({}x{})", image.width(), image.height()),
        }
    }
}

impl FileOp {
    /// An empty text document.
    pub fn new_text_document(parent: PathBuf) -> Self {
        Self::NewFile {
            parent,
            name: "New Text Document.txt".to_owned(),
            contents: Contents::Empty,
        }
    }

    /// The same operation with every path as the disk has it; see [`on_disk`].
    fn on_disk(mut self) -> Self {
        fn item(path: &mut PathBuf) {
            *path = on_disk(path).into_owned();
        }
        // Doesn't exist yet, so only its folder can be looked up.
        fn new_item(path: &mut PathBuf) {
            if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
                *path = on_disk(parent).join(name);
            }
        }
        match &mut self {
            Self::Copy { srcs, dst, .. }
            | Self::Move { srcs, dst, .. }
            | Self::Link { srcs, dst } => {
                srcs.iter_mut().for_each(item);
                item(dst);
            }
            Self::Trash(paths)
            | Self::Delete(paths)
            | Self::Duplicate(paths)
            | Self::Checksum { files: paths, .. } => {
                paths.iter_mut().for_each(item);
            }
            Self::Rename { from, to } => {
                item(from);
                new_item(to);
            }
            Self::RenameMany(pairs) => {
                for (from, to) in pairs {
                    item(from);
                    new_item(to);
                }
            }
            Self::NewFolder { parent } | Self::NewFile { parent, .. } => item(parent),
            // These hold paths an operation already looked up.
            Self::RestoreTrashed(_) | Self::PurgeTrashed(_) | Self::EmptyTrash | Self::Undo(_) => {}
        }
        self
    }

    /// Every path the operation reads or writes, for finding the operations
    /// that would keep a drive busy. Recycle Bin entries are not listed.
    pub fn paths(&self) -> Vec<&Path> {
        match self {
            Self::Copy { srcs, dst, .. }
            | Self::Move { srcs, dst, .. }
            | Self::Link { srcs, dst } => srcs
                .iter()
                .map(PathBuf::as_path)
                .chain(std::iter::once(dst.as_path()))
                .collect(),
            Self::Trash(paths)
            | Self::Delete(paths)
            | Self::Duplicate(paths)
            | Self::Checksum { files: paths, .. } => paths.iter().map(PathBuf::as_path).collect(),
            Self::Rename { from, to } => vec![from, to],
            Self::RenameMany(pairs) => pairs
                .iter()
                .flat_map(|(from, to)| [from.as_path(), to.as_path()])
                .collect(),
            Self::NewFolder { parent } | Self::NewFile { parent, .. } => vec![parent],
            Self::RestoreTrashed(_) | Self::PurgeTrashed(_) | Self::EmptyTrash | Self::Undo(_) => {
                Vec::new()
            }
        }
    }

    /// Every item this reads or changes. Operations that share one, or work
    /// inside a folder another one has, must run in the order they were asked
    /// for; see [`Worker`].
    fn touches(&self) -> std::collections::HashSet<PathBuf> {
        /// Stands for the Recycle Bin, whose items have no path of their own.
        const BIN: &str = "<Recycle Bin>";
        let mut items: Vec<PathBuf> = match self {
            Self::Copy { srcs, dst, .. }
            | Self::Move { srcs, dst, .. }
            | Self::Link { srcs, dst } => srcs
                .iter()
                .flat_map(|src| {
                    let target = src.file_name().map(|name| dst.join(name));
                    std::iter::once(src.clone()).chain(target)
                })
                .collect(),
            Self::NewFolder { parent } | Self::NewFile { parent, .. } => {
                vec![parent.join("New item")]
            }
            Self::RestoreTrashed(keys) => keys.iter().map(|key| key.path.clone()).collect(),
            Self::Undo(Undo::Rename { from, to }) => vec![from.clone(), to.clone()],
            Self::Undo(Undo::Moves(pairs)) => pairs
                .iter()
                .flat_map(|(now, was)| [now.clone(), was.clone()])
                .collect(),
            Self::Undo(Undo::Created(paths) | Undo::Trashed(paths)) => paths.clone(),
            _ => self.paths().into_iter().map(Path::to_path_buf).collect(),
        };
        if self.changes_trash() {
            items.push(PathBuf::from(BIN));
        }
        items.into_iter().collect()
    }

    /// Whether this copies the contents of files, which can take long.
    fn copies_data(&self) -> bool {
        match self {
            Self::Copy { .. } | Self::Duplicate(_) => true,
            Self::Move { srcs, dst, .. } => srcs.iter().any(|src| !volume::same(src, dst)),
            Self::Undo(Undo::Moves(pairs)) => pairs
                .iter()
                .any(|(now, was)| !volume::same(now, was.parent().unwrap_or(was))),
            _ => false,
        }
    }

    /// Whether running this can add to or take from the Recycle Bin.
    pub const fn changes_trash(&self) -> bool {
        matches!(
            self,
            Self::Trash(_)
                | Self::RestoreTrashed(_)
                | Self::PurgeTrashed(_)
                | Self::EmptyTrash
                | Self::Undo(_)
        )
    }

    /// A past-tense summary for the message shown when it finishes.
    pub fn describe_done(&self) -> String {
        match self {
            Self::Copy { srcs, dst, .. } => {
                format!("Copied {} to {}", count(srcs.len()), display_name(dst))
            }
            Self::Move { srcs, dst, .. } => {
                format!("Moved {} to {}", count(srcs.len()), display_name(dst))
            }
            Self::Link { srcs, dst } => {
                format!("Linked {} in {}", count(srcs.len()), display_name(dst))
            }
            Self::Trash(paths) => format!("Moved {} to the Recycle Bin", count(paths.len())),
            Self::Delete(paths) => format!("Deleted {}", count(paths.len())),
            Self::RestoreTrashed(keys) => format!("Restored {}", count(keys.len())),
            Self::PurgeTrashed(keys) => format!("Deleted {}", count(keys.len())),
            Self::EmptyTrash => format!("Emptied the {}", trash_bin::LABEL),
            Self::Rename { to, .. } => format!("Renamed to {}", display_name(to)),
            Self::RenameMany(pairs) => format!("Renamed {}", count(pairs.len())),
            Self::NewFolder { .. } => "Created a folder".to_owned(),
            Self::NewFile { .. } => "Created a file".to_owned(),
            Self::Duplicate(paths) => format!("Duplicated {}", count(paths.len())),
            Self::Checksum { files, .. } => format!("Checked {}", count(files.len())),
            Self::Undo(undo) => format!("Undid {}", undo.describe()),
        }
    }

    /// A short description for progress UI and messages.
    pub fn describe(&self) -> String {
        fn items(count: usize) -> String {
            if count == 1 {
                "1 item".to_owned()
            } else {
                format!("{count} items")
            }
        }
        match self {
            Self::Copy { srcs, dst, .. } => {
                format!("Copying {} to {}", items(srcs.len()), display_name(dst))
            }
            Self::Move { srcs, dst, .. } => {
                format!("Moving {} to {}", items(srcs.len()), display_name(dst))
            }
            Self::Link { srcs, dst } => {
                format!("Linking {} in {}", items(srcs.len()), display_name(dst))
            }
            Self::Trash(paths) => format!("Moving {} to the Recycle Bin", items(paths.len())),
            Self::Delete(paths) => format!("Deleting {}", items(paths.len())),
            Self::RestoreTrashed(keys) => format!("Restoring {}", items(keys.len())),
            Self::PurgeTrashed(keys) => format!("Deleting {}", items(keys.len())),
            Self::EmptyTrash => format!("Emptying the {}", trash_bin::LABEL),
            Self::RenameMany(pairs) => format!("Renaming {}", items(pairs.len())),
            Self::Rename { from, to } => {
                format!("Renaming {} to {}", display_name(from), display_name(to))
            }
            Self::NewFolder { .. } => "Creating a folder".to_owned(),
            Self::NewFile { .. } => "Creating a file".to_owned(),
            Self::Duplicate(paths) => format!("Duplicating {}", items(paths.len())),
            Self::Checksum { files, .. } => format!("Checking {}", items(files.len())),
            Self::Undo(undo) => format!("Undo {}", undo.describe()),
        }
    }
}

/// How to revert a finished operation. Running an `Undo` produces the
/// inverse `Undo`, which is what makes redo work.
#[derive(Debug, Clone)]
pub enum Undo {
    Rename {
        from: PathBuf,
        to: PathBuf,
    },
    /// Items now at `.0` that were moved from `.1`.
    Moves(Vec<(PathBuf, PathBuf)>),
    /// Items the operation created; undone by trashing them.
    Created(Vec<PathBuf>),
    /// Items moved to the trash, by their original path.
    Trashed(Vec<PathBuf>),
}

impl Undo {
    pub fn describe(&self) -> String {
        match self {
            Self::Rename { .. } => "rename".to_owned(),
            Self::Moves(pairs) => format!("move of {}", count(pairs.len())),
            Self::Created(paths) => format!("creation of {}", count(paths.len())),
            Self::Trashed(paths) => format!("delete of {}", count(paths.len())),
        }
    }
}

fn count(n: usize) -> String {
    if n == 1 {
        "1 item".to_owned()
    } else {
        format!("{n} items")
    }
}

pub fn display_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

pub use egui_mev_core::history::Origin;

/// Undo and redo history. Generic so the app can keep file operations and
/// its own edits in one history.
pub type UndoStack<T = Undo> = egui_mev_core::history::UndoStack<T>;

#[cfg(test)]
mod tests;
