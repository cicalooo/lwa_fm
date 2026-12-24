//! The dialog for a copy or move into a folder that already has items with
//! the same names: what is different about them, and what to do.

use super::App;
use super::commands::{ActionToPerform, ModalWindow};
use super::file_ops::escape_pressed;
use super::ui::{self, DialogButton};
use crate::data::time::TimestampSeconds;
use crate::fileops::{ConflictPolicy, display_name};
use egui::{Context, Ui};
use egui_mev_core::format::format_bytes;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How a new item compares with the one it would replace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Comparison {
    /// The same size and date, so almost certainly the same contents.
    Same,
    Newer,
    Older,
    /// The same date but another size, such as a copy that was cut short.
    Resized,
    /// Both are folders, so their contents are merged.
    Folders,
    /// One is a file and the other a folder; neither gives way.
    Kinds,
}

/// An item whose name is taken in the destination.
#[derive(Debug, Clone)]
pub struct Conflict {
    name: String,
    new: Option<Side>,
    old: Option<Side>,
    pub comparison: Comparison,
}

#[derive(Debug, Clone, Copy)]
struct Side {
    size: u64,
    modified: Option<std::time::SystemTime>,
    is_dir: bool,
}

impl Side {
    fn of(path: &Path) -> Option<Self> {
        let meta = std::fs::metadata(path)
            .or_else(|_| path.symlink_metadata())
            .ok()?;
        Some(Self {
            size: meta.len(),
            modified: meta.modified().ok(),
            is_dir: meta.is_dir(),
        })
    }

    fn describe(self) -> String {
        if self.is_dir {
            return "folder".to_owned();
        }
        let date = self
            .modified
            .map(TimestampSeconds::from)
            .unwrap_or_default();
        format!(
            "{} · {}",
            format_bytes(self.size),
            super::inspector::format_date(date)
        )
    }
}

fn compare(new: Option<Side>, old: Option<Side>) -> Comparison {
    /// FAT stores times in steps of two seconds.
    const SAME_TIME: Duration = Duration::from_secs(2);
    let (Some(new), Some(old)) = (new, old) else {
        return Comparison::Newer;
    };
    match (new.is_dir, old.is_dir) {
        (true, true) => return Comparison::Folders,
        (false, false) => {}
        _ => return Comparison::Kinds,
    }
    let (Some(new_time), Some(old_time)) = (new.modified, old.modified) else {
        return Comparison::Newer;
    };
    match new_time.duration_since(old_time) {
        Ok(later) if later > SAME_TIME => Comparison::Newer,
        Err(earlier) if earlier.duration() > SAME_TIME => Comparison::Older,
        _ if new.size == old.size => Comparison::Same,
        _ => Comparison::Resized,
    }
}

impl Conflict {
    /// The conflict of copying `src` into the folder `dst`, if there is one.
    /// `real_dst` is where that folder is when `dst` is a link to it.
    pub fn find(src: &Path, dst: &Path, real_dst: Option<&Path>) -> Option<Self> {
        let name = src.file_name()?;
        // An item in its own folder is copied next to itself, or stays.
        if src.parent() == Some(dst) || src.parent() == real_dst {
            return None;
        }
        let target = dst.join(name);
        target.symlink_metadata().ok()?;
        let (new, old) = (Side::of(src), Side::of(&target));
        Some(Self {
            name: name.to_string_lossy().into_owned(),
            new,
            old,
            comparison: compare(new, old),
        })
    }

    /// A row of the list: the name, and how the new item differs.
    fn row(&self, ui: &mut Ui) {
        let palette = ui::Palette::of(ui);
        let (word, color) = match self.comparison {
            Comparison::Same => ("same", palette.text_weak),
            Comparison::Newer => ("newer", palette.accent),
            Comparison::Older => ("older", ui.visuals().warn_fg_color),
            Comparison::Resized => ("other size", palette.accent),
            Comparison::Folders => ("merge", palette.text_weak),
            Comparison::Kinds => ("can't replace", ui.visuals().error_fg_color),
        };
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.colored_label(color, word);
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.add(egui::Label::new(&self.name).truncate());
                });
            });
        })
        .response
        .on_hover_ui(|ui| {
            for (which, side) in [("New", self.new), ("In the folder", self.old)] {
                if let Some(side) = side {
                    ui.label(format!("{which}: {}", side.describe()));
                }
            }
        });
    }
}

/// "2 are the same, 1 is newer", for the line above the choices.
fn summary(conflicts: &[Conflict]) -> String {
    let parts: Vec<String> = [
        (Comparison::Same, "the same"),
        (Comparison::Newer, "newer"),
        (Comparison::Older, "older"),
        (Comparison::Resized, "a different size"),
        (Comparison::Folders, "folders to merge"),
        (Comparison::Kinds, "a file and a folder"),
    ]
    .into_iter()
    .filter_map(|(comparison, words)| {
        let count = conflicts
            .iter()
            .filter(|conflict| conflict.comparison == comparison)
            .count();
        let verb = if count == 1 { "is" } else { "are" };
        (count > 0).then(|| format!("{count} {verb} {words}"))
    })
    .collect();
    format!("Of the new items, {}.", parts.join(", "))
}

/// A copy or move waiting for the user to decide how to handle conflicts.
#[derive(Debug, Clone)]
pub struct PendingTransfer {
    pub srcs: Vec<PathBuf>,
    pub dst: PathBuf,
    pub moving: bool,
    pub conflicts: Vec<Conflict>,
}

/// What each choice is called, what it does, and the policy behind it.
const CHOICES: [(&str, &str, ConflictPolicy); 5] = [
    (
        "Replace the items in the destination",
        "Folders are merged. This can't be undone.",
        ConflictPolicy::Replace,
    ),
    (
        "Replace only items that changed",
        "Leaves files alone that have the same size and date. Finishes a copy that was cut short.",
        ConflictPolicy::ReplaceChanged,
    ),
    (
        "Replace only older items",
        "Leaves files alone that are as new as the ones being added, or newer.",
        ConflictPolicy::ReplaceOlder,
    ),
    (
        "Skip these items",
        "Only adds items whose names are free.",
        ConflictPolicy::Skip,
    ),
    (
        "Keep both (rename the new items)",
        "The new items get a number after their name.",
        ConflictPolicy::KeepBoth,
    ),
];

impl App {
    /// Draws the dialog for `ModalWindow::Conflict`.
    pub(crate) fn conflict_ui(&mut self, ctx: &Context) {
        let Some(pending) = &self.pending_transfer else {
            ActionToPerform::CloseActiveModalWindow.schedule();
            return;
        };
        let mut choice = None;
        let mut cancel = false;
        let modal = egui::Modal::new(egui::Id::unique(ModalWindow::Conflict))
            .frame(ui::dialog_frame(ctx))
            .show(ctx, |ui| {
                ui.set_width((ctx.content_rect().width() - 64.0).clamp(300.0, 460.0));
                ui.heading("Replace or skip items");
                ui.label(match pending.conflicts.as_slice() {
                    [one] => format!(
                        "The destination \"{}\" already has an item named \"{}\".",
                        display_name(&pending.dst),
                        one.name
                    ),
                    many => format!(
                        "The destination \"{}\" already has {} items with the same names.",
                        display_name(&pending.dst),
                        many.len()
                    ),
                });
                if let [Conflict { new, old, .. }] = pending.conflicts.as_slice() {
                    for (which, side) in [("New", new), ("In the folder", old)] {
                        if let Some(side) = side {
                            ui.weak(format!("{which}: {}", side.describe()));
                        }
                    }
                } else {
                    ui.weak(summary(&pending.conflicts));
                    ui.add_space(4.0);
                    let row_height = ui.spacing().interact_size.y;
                    egui::ScrollArea::vertical().max_height(140.0).show_rows(
                        ui,
                        row_height,
                        pending.conflicts.len(),
                        |ui, rows| {
                            for conflict in &pending.conflicts[rows] {
                                conflict.row(ui);
                            }
                        },
                    );
                }
                ui.add_space(12.0);
                let size = [ui.available_width(), ui::control_height(ui)];
                for (label, hint, policy) in CHOICES {
                    if ui
                        .add_sized(size, egui::Button::new(label))
                        .on_hover_text(hint)
                        .clicked()
                    {
                        choice = Some(policy);
                    }
                }
                cancel = ui::dialog_buttons(ui, false, &[DialogButton::plain("Cancel")]).is_some();
            });
        if let Some(policy) = choice
            && let Some(pending) = self.pending_transfer.take()
        {
            self.submit_transfer(ctx, pending.srcs, pending.dst, pending.moving, policy);
            ActionToPerform::CloseActiveModalWindow.schedule();
        } else if cancel || modal.should_close() || escape_pressed(ctx) {
            self.pending_transfer = None;
            ActionToPerform::CloseActiveModalWindow.schedule();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Comparison, Side, compare, summary};
    use std::time::{Duration, SystemTime};

    fn side(size: u64, secs: u64, is_dir: bool) -> Side {
        Side {
            size,
            modified: SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(secs)),
            is_dir,
        }
    }

    #[test]
    fn items_are_compared_by_size_and_date() {
        let old = side(10, 1_000, false);
        for (new, expected) in [
            (side(10, 1_000, false), Comparison::Same),
            // A FAT drive rounds the date.
            (side(10, 1_002, false), Comparison::Same),
            (side(4, 1_000, false), Comparison::Resized),
            (side(10, 2_000, false), Comparison::Newer),
            (side(10, 500, false), Comparison::Older),
            (side(10, 1_000, true), Comparison::Kinds),
        ] {
            assert_eq!(compare(Some(new), Some(old)), expected);
        }
        let folders = [side(0, 1, true), side(0, 2, true)].map(Some);
        assert_eq!(compare(folders[0], folders[1]), Comparison::Folders);
    }

    #[test]
    fn the_summary_counts_each_kind() {
        let conflict = |comparison| super::Conflict {
            name: String::new(),
            new: None,
            old: None,
            comparison,
        };
        assert_eq!(
            summary(&[
                conflict(Comparison::Same),
                conflict(Comparison::Newer),
                conflict(Comparison::Same),
            ]),
            "Of the new items, 2 are the same, 1 is newer."
        );
    }
}
