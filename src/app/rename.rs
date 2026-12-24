//! Renaming one item.

use super::App;
use super::commands::{ActionToPerform, ModalWindow};
use super::file_ops::{AfterOp, escape_pressed};
use super::ui::{self, DialogButton};
use crate::fileops::{self, FileOp, display_name};
use egui::Context;
use std::path::{Path, PathBuf};

/// State of the rename dialog.
#[derive(Debug, Clone)]
pub struct RenameState {
    path: PathBuf,
    name: String,
    initialized: bool,
}

impl App {
    pub(crate) fn begin_rename(&mut self, path: PathBuf) {
        self.rename = Some(RenameState {
            name: display_name(&path),
            path,
            initialized: false,
        });
        self.display_modal = Some(ModalWindow::Rename);
    }

    /// Draws the dialog for `ModalWindow::Rename`.
    pub(crate) fn rename_ui(&mut self, ctx: &Context) {
        let Some(state) = &mut self.rename else {
            ActionToPerform::CloseActiveModalWindow.schedule();
            return;
        };
        let mut commit = false;
        let mut cancel = false;
        let original = display_name(&state.path);
        let error = rename_error(&state.path, &original, &state.name);
        let modal = egui::Modal::new(egui::Id::unique(ModalWindow::Rename))
            .frame(ui::dialog_frame(ctx))
            .show(ctx, |ui| {
                ui.set_width((ctx.content_rect().width() - 64.0).clamp(280.0, 420.0));
                ui.heading("Rename");
                let label = ui.label("New name");
                let id = egui::Id::unique("rename_field");
                let response = ui
                    .add(
                        ui::text_field(ui, &mut state.name)
                            .id(id)
                            .desired_width(ui.available_width()),
                    )
                    .labelled_by(label.id);
                if !state.initialized {
                    state.initialized = true;
                    response.request_focus();
                    select_stem(
                        ctx,
                        id,
                        &state.name,
                        state.path.is_dir() && !crate::fs_enum::is_package(&state.path),
                    );
                }
                if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    commit = true;
                }
                if let Some(error) = error {
                    ui.colored_label(ui.visuals().error_fg_color, error);
                }
                let can_rename = error.is_none() && state.name != original;
                match ui::dialog_buttons(
                    ui,
                    false,
                    &[
                        DialogButton::primary("Rename").enabled(can_rename),
                        DialogButton::plain("Cancel"),
                    ],
                ) {
                    Some(0) => commit = true,
                    Some(_) => cancel = true,
                    None => {}
                }
            });
        let unchanged = state.name == original;
        if commit && (error.is_some() || unchanged) {
            // Enter on an unchanged name just closes; on an invalid one, stay.
            commit = false;
            cancel = unchanged;
        }
        if commit {
            let from = state.path.clone();
            let to = from.with_file_name(&state.name);
            self.rename = None;
            self.submit_file_op(ctx, FileOp::Rename { from, to }, AfterOp::Select);
            ActionToPerform::CloseActiveModalWindow.schedule();
        } else if cancel || modal.should_close() || escape_pressed(ctx) {
            self.rename = None;
            ActionToPerform::CloseActiveModalWindow.schedule();
        }
    }
}

/// Why `name` can't be used for renaming `path`, if it can't.
fn rename_error(path: &Path, original: &str, name: &str) -> Option<&'static str> {
    if name == original {
        return None;
    }
    if let Err(error) = fileops::validate_name(name) {
        return Some(error);
    }
    let target = path.with_file_name(name);
    if target.symlink_metadata().is_ok() && !fileops::is_respelling(path, &target) {
        return Some("An item with this name already exists.");
    }
    None
}

/// Selects the name without its extension, so typing replaces just the stem.
fn select_stem(ctx: &Context, id: egui::Id, name: &str, is_dir: bool) {
    use egui::text::{CCursor, CCursorRange};
    let stem_chars = match name.rfind('.') {
        Some(dot) if dot > 0 && !is_dir => name[..dot].chars().count(),
        _ => name.chars().count(),
    };
    let mut state = egui::TextEdit::load_state(ctx, id).unwrap_or_default();
    state.cursor.set_char_range(Some(CCursorRange::two(
        CCursor::new(0),
        CCursor::new(stem_chars),
    )));
    egui::TextEdit::store_state(ctx, id, state);
}
