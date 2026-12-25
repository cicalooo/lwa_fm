//! Renaming one item, in place over its name when it is on screen.

use super::App;
use super::commands::{ActionToPerform, ModalWindow, in_window};
use super::dock::{TabData, WindowId};
use super::file_ops::{AfterOp, escape_pressed};
use super::ui::{self, DialogButton};
use crate::fileops::{self, FileOp, display_name};
use egui::{Context, Key, Modifiers, Rect};
use std::path::{Path, PathBuf};

/// Narrowest the field gets when it is drawn over a name.
const MIN_FIELD_WIDTH: f32 = 180.0;

/// The rename in progress.
#[derive(Debug, Clone)]
pub struct RenameState {
    path: PathBuf,
    name: String,
    initialized: bool,
}

/// What the field was left with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Finish {
    /// Enter, or a click elsewhere.
    Rename,
    /// Tab: rename, then go on with the next item (or the previous one).
    Next {
        forward: bool,
    },
    Cancel,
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

    /// Whether the open dialog is the field over an item's name, which the
    /// rest of the window stays readable around.
    pub(crate) fn renaming_in_place(&mut self) -> bool {
        let current = self.tabs.current_window();
        if self.modal_window.is_some_and(|window| window != current) {
            return self.renaming_elsewhere().is_some();
        }
        self.display_modal == Some(ModalWindow::Rename) && self.rename_place().is_some()
    }

    /// The other window where an item is being renamed in place, when the new
    /// name can be used.
    fn renaming_elsewhere(&mut self) -> Option<WindowId> {
        let current = self.tabs.current_window();
        let window = self.modal_window.filter(|&window| window != current)?;
        let state = self.rename.as_ref()?;
        let original = display_name(&state.path);
        if self.display_modal != Some(ModalWindow::Rename)
            || rename_error(&state.path, &original, &state.name).is_some()
        {
            return None;
        }
        self.tabs.set_current_window(window);
        let in_place = self.rename_place().is_some();
        self.tabs.set_current_window(current);
        in_place.then_some(window)
    }

    /// Using this window ends a rename in another one, as a click elsewhere
    /// in that one does.
    pub(crate) fn end_rename_elsewhere(&mut self, ctx: &Context) {
        let used = ctx.input(|input| {
            input.pointer.any_pressed()
                || input
                    .events
                    .iter()
                    .any(|event| matches!(event, egui::Event::Key { pressed: true, .. }))
        });
        if !used {
            return;
        }
        let Some(window) = self.renaming_elsewhere() else {
            return;
        };
        let current = self.tabs.current_window();
        self.tabs.set_current_window(window);
        in_window(window, || {
            if let Some(state) = self.rename.take()
                && state.name != display_name(&state.path)
            {
                let to = state.path.with_file_name(&state.name);
                let from = state.path;
                self.submit_file_op(ctx, FileOp::Rename { from, to }, AfterOp::Select);
            }
            self.handle_action(ctx, ActionToPerform::CloseActiveModalWindow);
        });
        self.modal_window = None;
        self.tabs.set_current_window(current);
    }

    /// Where the name of the item being renamed is drawn, if it is on screen.
    fn rename_place(&mut self) -> Option<(usize, Rect)> {
        let path = self.rename.as_ref()?.path.clone();
        let tab = self.tabs.get_current_tab()?;
        let row = tab.row_of(&path)?;
        let rect = tab
            .view
            .name_rects
            .iter()
            .find(|(drawn, _)| *drawn == row)?
            .1;
        tab.view
            .rows_area
            .is_some_and(|area| area.contains_rect(rect.shrink(1.0)))
            .then_some((row, rect))
    }

    /// Scrolls to the item being renamed when it is in the list but not on
    /// screen, as after renaming moved it to its place in the order.
    fn scroll_to_rename(&mut self, ctx: &Context) {
        let Some(path) = self.rename.as_ref().map(|state| state.path.clone()) else {
            return;
        };
        if let Some(tab) = self.tabs.get_current_tab()
            && let Some(row) = tab.row_of(&path)
        {
            tab.select_rows([row]);
            ctx.request_repaint();
        }
    }

    /// Draws the field for `ModalWindow::Rename`: over the item's name, or in
    /// a dialog when the item isn't on screen.
    pub(crate) fn rename_ui(&mut self, ctx: &Context) {
        let place = self.rename_place();
        if place.is_none() {
            self.scroll_to_rename(ctx);
        }
        let Some(state) = &mut self.rename else {
            ActionToPerform::CloseActiveModalWindow.schedule();
            return;
        };
        let original = display_name(&state.path);
        let error = rename_error(&state.path, &original, &state.name);
        let finish = match place {
            Some((_, rect)) => field_in_place(ctx, state, rect, error),
            None => dialog(ctx, state, &original, error),
        };
        let Some(finish) = finish else {
            return;
        };
        let changed = state.name != original;
        if finish != Finish::Cancel && error.is_some() {
            // Nothing is lost by a click elsewhere: the field stays, with
            // the reason under it.
            return;
        }
        let from = state.path.clone();
        let to = from.with_file_name(&state.name);
        self.rename = None;
        let next = match finish {
            Finish::Next { forward } => place.and_then(|(row, _)| self.neighbour(row, forward)),
            Finish::Rename | Finish::Cancel => None,
        };
        if changed && finish != Finish::Cancel {
            let after = if next.is_some() {
                AfterOp::Nothing
            } else {
                AfterOp::Select
            };
            self.submit_file_op(ctx, FileOp::Rename { from, to }, after);
        }
        if let Some(next) = next {
            self.begin_rename(next);
            self.scroll_to_rename(ctx);
        } else {
            ActionToPerform::CloseActiveModalWindow.schedule();
        }
    }

    /// The item after (or before) `row`.
    fn neighbour(&mut self, row: usize, forward: bool) -> Option<PathBuf> {
        let tab = self.tabs.get_current_tab()?;
        let row = if forward {
            row.checked_add(1)
        } else {
            row.checked_sub(1)
        }?;
        tab.entry_at(row).map(|entry| entry.get_path())
    }
}

impl TabData {
    /// The row showing the item at `path`.
    fn row_of(&self, path: &Path) -> Option<usize> {
        let name = path.file_name()?.to_string_lossy();
        (0..self.visible_entries.len()).find(|&row| {
            self.entry_at(row)
                .is_some_and(|entry| entry.file_name == name && entry.get_path() == path)
        })
    }
}

/// The text field, focused and with the name selected up to its extension.
fn name_field(ui: &mut egui::Ui, state: &mut RenameState) -> egui::Response {
    let id = egui::Id::unique("rename_field");
    // The name starts out selected: keep it readable on the selection.
    ui.visuals_mut().selection.stroke.color = ui.visuals().text_color();
    let response = ui.add(
        ui::text_field(ui, &mut state.name)
            .id(id)
            // Tab goes on to the next item instead of another control.
            .lock_focus(true)
            .desired_width(ui.available_width()),
    );
    if !state.initialized {
        state.initialized = true;
        response.request_focus();
        let is_folder = state.path.is_dir() && !crate::fs_enum::is_package(&state.path);
        select_stem(ui.ctx(), id, &state.name, is_folder);
    }
    response
}

/// Draws the field over the item's name.
fn field_in_place(
    ctx: &Context,
    state: &mut RenameState,
    rect: Rect,
    error: Option<&'static str>,
) -> Option<Finish> {
    // Read first, or the field would take them.
    let tab = ctx.input_mut(|input| {
        if input.consume_key(Modifiers::SHIFT, Key::Tab) {
            Some(Finish::Next { forward: false })
        } else if input.consume_key(Modifiers::NONE, Key::Tab) {
            Some(Finish::Next { forward: true })
        } else {
            None
        }
    });
    let screen = ctx.content_rect();
    let width = rect.width().max(MIN_FIELD_WIDTH).min(screen.width() - 16.0);
    let left = rect.left().min(screen.right() - width - 8.0).max(8.0);
    let id = egui::Id::unique(ModalWindow::Rename);
    let mut entered = false;
    let modal = egui::Modal::new(id)
        .area(
            egui::Area::new(id)
                .kind(egui::UiKind::Modal)
                .order(egui::Order::Foreground)
                .fixed_pos(egui::pos2(left, rect.top()))
                .constrain(false),
        )
        .backdrop_color(egui::Color32::TRANSPARENT)
        .frame(egui::Frame::NONE)
        .show(ctx, |ui| {
            ui.set_width(width);
            let response = name_field(ui, state);
            response.widget_info(|| {
                let mut info =
                    egui::WidgetInfo::text_edit(true, &state.name, &state.name, "New name");
                info.label = Some("New name".to_owned());
                info
            });
            entered = response.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
            if entered && error.is_some() {
                response.request_focus();
            }
            if let Some(error) = error {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.colored_label(ui.visuals().error_fg_color, error);
                });
            }
        });
    if escape_pressed(ctx) {
        Some(Finish::Cancel)
    } else if entered || modal.backdrop_response.clicked() {
        Some(Finish::Rename)
    } else {
        tab
    }
}

/// Draws the field in a dialog, for an item that isn't on screen.
fn dialog(
    ctx: &Context,
    state: &mut RenameState,
    original: &str,
    error: Option<&'static str>,
) -> Option<Finish> {
    let mut finish = None;
    let modal = egui::Modal::new(egui::Id::unique(ModalWindow::Rename).with("dialog"))
        .frame(ui::dialog_frame(ctx))
        .show(ctx, |ui| {
            ui.set_width((ctx.content_rect().width() - 64.0).clamp(280.0, 420.0));
            ui.heading("Rename");
            let label = ui.label("New name");
            let response = name_field(ui, state).labelled_by(label.id);
            if response.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                finish = Some(Finish::Rename);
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
                Some(0) => finish = Some(Finish::Rename),
                Some(_) => finish = Some(Finish::Cancel),
                None => {}
            }
        });
    if modal.should_close() || escape_pressed(ctx) {
        finish = Some(Finish::Cancel);
    }
    finish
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
    let stem_chars = match name.rfind('.') {
        Some(dot) if dot > 0 && !is_dir => name[..dot].chars().count(),
        _ => name.chars().count(),
    };
    select_chars(ctx, id, stem_chars);
}

/// Selects the first `count` characters of the text field `id`.
pub(super) fn select_chars(ctx: &Context, id: egui::Id, count: usize) {
    use egui::text::{CCursor, CCursorRange};
    let mut state = egui::TextEdit::load_state(ctx, id).unwrap_or_default();
    let range = CCursorRange::two(CCursor::new(0), CCursor::new(count));
    state.cursor.set_char_range(Some(range));
    egui::TextEdit::store_state(ctx, id, state);
}
