//! "Select matching": selects the items of a folder that match a search,
//! typed the same way as in the search box, without hiding the others. They
//! can also be added to the selection or removed from it.

use super::App;
use super::commands::{ActionToPerform, ModalWindow};
use super::file_ops::escape_pressed;
use super::search::filter::CompiledQuery;
use super::ui::{self, DialogButton};
use super::{Search, dock::TabData};
use egui::{Context, Key};

/// State of the "Select matching" dialog.
#[derive(Debug, Clone, Default)]
pub struct SelectMatching {
    search: Search,
    focused: bool,
}

/// What to do with the items that match.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Choice {
    Select,
    Add,
    Remove,
}

/// The rows of `tab` that `search` matches; none when it is empty.
fn matching_rows(tab: &TabData, search: &Search) -> Vec<usize> {
    let Some(query) = CompiledQuery::new(Some(search)) else {
        return Vec::new();
    };
    let folded = query.needs_folded.then(|| tab.listing.folded_names());
    tab.visible_entries
        .iter()
        .enumerate()
        .filter(|&(_, &index)| query.matches(&tab.listing, folded, index as usize))
        .map(|(row, _)| row)
        .collect()
}

impl TabData {
    /// Selects every item with an extension that a selected item has, or
    /// every folder when one is selected.
    pub(crate) fn select_same_kind(&mut self) {
        let kind = |row: usize| {
            let entry = self.entry_at(row)?;
            let extension = std::path::Path::new(entry.file_name)
                .extension()
                .filter(|_| entry.is_file())
                .map(|ext| ext.to_string_lossy().to_lowercase());
            Some((entry.is_file(), extension))
        };
        let wanted: std::collections::HashSet<_> = self.selection.rows().filter_map(kind).collect();
        let rows: Vec<usize> = (0..self.visible_entries.len())
            .filter(|&row| kind(row).is_some_and(|kind| wanted.contains(&kind)))
            .collect();
        if !rows.is_empty() {
            self.select_rows(rows);
        }
    }
}

impl App {
    /// Draws the dialog for `ModalWindow::SelectMatching`.
    pub(crate) fn select_matching_ui(&mut self, ctx: &Context) {
        let Some(tab) = self.tabs.get_current_tab() else {
            ActionToPerform::CloseActiveModalWindow.schedule();
            return;
        };
        let state = &mut self.select_matching;
        let rows = matching_rows(tab, &state.search);
        let mut choice = None;
        let mut cancel = false;
        let modal = egui::Modal::new(egui::Id::unique(ModalWindow::SelectMatching))
            .frame(ui::dialog_frame(ctx))
            .show(ctx, |ui| {
                ui.set_width((ctx.content_rect().width() - 64.0).clamp(300.0, 460.0));
                ui.heading("Select matching items");
                let label = ui.label("Names, wildcards or filters");
                let field = ui
                    .add(
                        ui::text_field(ui, &mut state.search.value)
                            .hint_text("*.jpg   -draft   kind:video   size:>10mb")
                            .desired_width(ui.available_width()),
                    )
                    .labelled_by(label.id);
                if !state.focused {
                    state.focused = true;
                    field.request_focus();
                    // The text of the last time, for typing over.
                    let count = state.search.value.chars().count();
                    super::rename::select_chars(ctx, field.id, count);
                }
                if field.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                    choice = Some(Choice::Select);
                    // Stays here when nothing matches.
                    field.request_focus();
                }
                ui.weak(match rows.len() {
                    0 if state.search.value.trim().is_empty() => {
                        "Works like the search box, but hides nothing.".to_owned()
                    }
                    1 => "1 item matches".to_owned(),
                    count => format!("{count} items match"),
                });
                let any = !rows.is_empty();
                let buttons = [
                    DialogButton::primary("Select").enabled(any),
                    DialogButton::plain("Add").enabled(any),
                    DialogButton::plain("Remove").enabled(any),
                    DialogButton::plain("Cancel"),
                ];
                match ui::dialog_buttons(ui, false, &buttons) {
                    Some(0) => choice = Some(Choice::Select),
                    Some(1) => choice = Some(Choice::Add),
                    Some(2) => choice = Some(Choice::Remove),
                    Some(_) => cancel = true,
                    None => {}
                }
            });
        if let Some(choice) = choice.filter(|_| !rows.is_empty()) {
            let rows: std::collections::BTreeSet<usize> = match choice {
                Choice::Select => rows.into_iter().collect(),
                Choice::Add => tab.selection.rows().chain(rows).collect(),
                Choice::Remove => {
                    let matches: std::collections::HashSet<usize> = rows.into_iter().collect();
                    let kept = tab.selection.rows().filter(|row| !matches.contains(row));
                    kept.collect()
                }
            };
            tab.select_rows(rows);
        } else if !(cancel || modal.should_close() || escape_pressed(ctx)) {
            return;
        }
        // The text stays for the next time.
        state.focused = false;
        ActionToPerform::CloseActiveModalWindow.schedule();
    }
}
