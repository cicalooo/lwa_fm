//! Renaming several items at once: replacing text, or building the names from
//! a pattern.

use super::App;
use super::commands::{ActionToPerform, ModalWindow};
use super::file_ops::{AfterOp, escape_pressed};
use super::ui::{self, DialogButton};
use crate::fileops::{self, FileOp, display_name};
use egui::Context;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// How the batch rename dialog builds new names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatchMode {
    /// Replace text in every name.
    Replace,
    /// Build names from a pattern with `{name}`, `{n}` and `{ext}`.
    Pattern,
}

/// State of the batch rename dialog.
#[derive(Debug, Clone)]
pub struct BatchRename {
    paths: Vec<PathBuf>,
    mode: BatchMode,
    find: String,
    replace: String,
    pattern: String,
    start: usize,
    focused: bool,
}

impl BatchRename {
    pub fn new(paths: Vec<PathBuf>) -> Self {
        Self {
            paths,
            mode: BatchMode::Replace,
            find: String::new(),
            replace: String::new(),
            pattern: "{name} ({n}){ext}".to_owned(),
            start: 1,
            focused: false,
        }
    }

    /// The new name for each item, with a problem when it can't be used.
    // `{name}` and friends are the pattern's own placeholders, not format args.
    #[allow(clippy::literal_string_with_formatting_args)]
    pub fn preview(&self) -> Vec<(PathBuf, String, Option<&'static str>)> {
        let width = (self.start + self.paths.len()).to_string().len();
        let names: Vec<String> = self
            .paths
            .iter()
            .enumerate()
            .map(|(index, path)| {
                let name = display_name(path);
                match self.mode {
                    BatchMode::Replace if self.find.is_empty() => name,
                    BatchMode::Replace => name.replace(&self.find, &self.replace),
                    BatchMode::Pattern => {
                        let is_dir = path.is_dir() && !crate::fs_enum::is_package(path);
                        let (stem, ext) = match name.rfind('.') {
                            Some(dot) if dot > 0 && !is_dir => name.split_at(dot),
                            _ => (name.as_str(), ""),
                        };
                        let number = format!("{:0width$}", self.start + index);
                        self.pattern
                            .replace("{name}", stem)
                            .replace("{ext}", ext)
                            .replace("{n}", &number)
                    }
                }
            })
            .collect();
        let mut uses: HashMap<&str, usize> = HashMap::new();
        for name in &names {
            *uses.entry(name).or_default() += 1;
        }
        let renamed: HashSet<&Path> = self.paths.iter().map(PathBuf::as_path).collect();
        self.paths
            .iter()
            .zip(&names)
            .map(|(path, name)| {
                let target = path.with_file_name(name);
                let problem = fileops::validate_name(name).err().or_else(|| {
                    if uses[name.as_str()] > 1 {
                        Some("Two items would get this name.")
                    } else if !renamed.contains(target.as_path())
                        && target.symlink_metadata().is_ok()
                    {
                        Some("An item with this name already exists.")
                    } else {
                        None
                    }
                });
                (path.clone(), name.clone(), problem)
            })
            .collect()
    }
}

impl App {
    /// Draws the dialog for `ModalWindow::BatchRename`.
    #[allow(clippy::too_many_lines)]
    pub(crate) fn batch_rename_ui(&mut self, ctx: &Context) {
        let Some(state) = &mut self.batch_rename else {
            ActionToPerform::CloseActiveModalWindow.schedule();
            return;
        };
        let mut confirm = false;
        let mut cancel = false;
        let preview = state.preview();
        let changes = preview
            .iter()
            .filter(|(path, name, _)| display_name(path) != *name)
            .count();
        let problems = preview.iter().filter(|(_, _, p)| p.is_some()).count();
        let modal = egui::Modal::new(egui::Id::unique(ModalWindow::BatchRename))
            .frame(ui::dialog_frame(ctx))
            .show(ctx, |ui| {
                ui.set_width((ctx.content_rect().width() - 64.0).clamp(320.0, 620.0));
                ui.heading(format!("Rename {} items", state.paths.len()));
                ui.horizontal(|ui| {
                    ui.selectable_value(&mut state.mode, BatchMode::Replace, "Find and replace");
                    ui.selectable_value(&mut state.mode, BatchMode::Pattern, "Name pattern");
                });
                match state.mode {
                    BatchMode::Replace => {
                        egui::Grid::new("batch_replace")
                            .num_columns(2)
                            .show(ui, |ui| {
                                let label = ui.label("Find");
                                let find = ui
                                    .add(ui::text_field(ui, &mut state.find))
                                    .labelled_by(label.id);
                                if !state.focused {
                                    state.focused = true;
                                    find.request_focus();
                                }
                                ui.end_row();
                                let label = ui.label("Replace with");
                                ui.add(ui::text_field(ui, &mut state.replace))
                                    .labelled_by(label.id);
                                ui.end_row();
                            });
                    }
                    BatchMode::Pattern => {
                        egui::Grid::new("batch_pattern")
                            .num_columns(2)
                            .show(ui, |ui| {
                                let label = ui.label("Pattern");
                                ui.add(ui::text_field(ui, &mut state.pattern))
                                    .labelled_by(label.id);
                                ui.end_row();
                                let label = ui.label("Start at");
                                ui.add(egui::DragValue::new(&mut state.start).range(0..=100_000))
                                    .labelled_by(label.id);
                                ui.end_row();
                            });
                        ui.weak("{name} is the old name, {ext} its extension, {n} a number.");
                    }
                }
                ui.separator();
                let row_height = ui.spacing().interact_size.y;
                egui::ScrollArea::vertical().max_height(260.0).show_rows(
                    ui,
                    row_height,
                    preview.len(),
                    |ui, rows| {
                        egui::Grid::new("batch_preview")
                            .num_columns(3)
                            .striped(true)
                            .start_row(rows.start)
                            .show(ui, |ui| {
                                for (path, name, problem) in &preview[rows] {
                                    ui.label(display_name(path));
                                    ui.label(ui::glyph(lucide_icons::Icon::ArrowRight));
                                    match problem {
                                        Some(problem) => {
                                            ui.colored_label(ui.visuals().error_fg_color, name)
                                                .on_hover_text(*problem);
                                        }
                                        None => {
                                            ui.strong(name);
                                        }
                                    }
                                    ui.end_row();
                                }
                            });
                    },
                );
                ui.separator();
                if problems > 0 {
                    ui.colored_label(
                        ui.visuals().error_fg_color,
                        format!("{problems} names can't be used; hover them for details."),
                    );
                }
                let rename = format!("Rename {changes} items");
                match ui::dialog_buttons(
                    ui,
                    false,
                    &[
                        DialogButton::primary(&rename).enabled(problems == 0 && changes > 0),
                        DialogButton::plain("Cancel"),
                    ],
                ) {
                    Some(0) => confirm = true,
                    Some(_) => cancel = true,
                    None => {}
                }
            });
        if confirm {
            let pairs: Vec<(PathBuf, PathBuf)> = preview
                .into_iter()
                .filter(|(path, name, _)| display_name(path) != *name)
                .map(|(path, name, _)| {
                    let target = path.with_file_name(&name);
                    (path, target)
                })
                .collect();
            self.batch_rename = None;
            self.submit_file_op(ctx, FileOp::RenameMany(pairs), AfterOp::Select);
            ActionToPerform::CloseActiveModalWindow.schedule();
        } else if cancel || modal.should_close() || escape_pressed(ctx) {
            self.batch_rename = None;
            ActionToPerform::CloseActiveModalWindow.schedule();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{BatchMode, BatchRename};
    use std::path::PathBuf;

    #[test]
    fn batch_rename_previews_patterns_and_problems() {
        let mut batch = BatchRename::new(vec![
            PathBuf::from("/nowhere/a.jpg"),
            PathBuf::from("/nowhere/b.jpg"),
        ]);
        batch.mode = BatchMode::Pattern;
        batch.pattern = "Trip {n}{ext}".into();
        let names: Vec<String> = batch.preview().into_iter().map(|(_, n, _)| n).collect();
        assert_eq!(names, vec!["Trip 1.jpg", "Trip 2.jpg"]);
        batch.pattern = "same".into();
        assert!(
            batch
                .preview()
                .iter()
                .all(|(_, _, problem)| problem.is_some())
        );
        batch.mode = BatchMode::Replace;
        batch.find = ".jpg".into();
        batch.replace = ".jpeg".into();
        assert_eq!(batch.preview()[0].1, "a.jpeg");
    }

    #[test]
    fn a_batch_may_take_over_its_own_names_but_no_others() {
        let dir = std::env::temp_dir().join(format!("lwa_batch_{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let paths = ["1.txt", "2.txt", "3.txt"].map(|name| dir.join(name));
        for path in &paths {
            std::fs::write(path, "").expect("write");
        }
        let mut batch = BatchRename::new(paths[..2].to_vec());
        batch.mode = BatchMode::Pattern;
        batch.pattern = "{n}{ext}".into();
        batch.start = 2;
        let problems: Vec<bool> = batch.preview().iter().map(|row| row.2.is_some()).collect();
        assert_eq!(problems, [false, true]);
        let _ = std::fs::remove_dir_all(dir);
    }
}
