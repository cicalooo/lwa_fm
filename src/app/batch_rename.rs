//! Renaming several items at once: find and replace, or names built from a
//! pattern, with every new name shown before anything changes.

use super::App;
use super::commands::{ActionToPerform, ModalWindow};
use super::file_ops::{AfterOp, escape_pressed};
use super::ui::{self, DialogButton};
use crate::fileops::{self, FileOp, display_name};
use egui::{Context, Ui};
use std::borrow::Cow;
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

/// What happens to the letters of the new names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Letters {
    Keep,
    Lower,
    Upper,
    /// Every Word Starts With A Capital.
    Title,
}

impl Letters {
    const ALL: [Self; 4] = [Self::Keep, Self::Lower, Self::Upper, Self::Title];

    const fn label(self) -> &'static str {
        match self {
            Self::Keep => "Unchanged",
            Self::Lower => "lowercase",
            Self::Upper => "UPPERCASE",
            Self::Title => "Title Case",
        }
    }

    fn apply(self, text: &str) -> String {
        match self {
            Self::Keep => text.to_owned(),
            Self::Lower => text.to_lowercase(),
            Self::Upper => text.to_uppercase(),
            Self::Title => {
                let mut starts = true;
                text.chars()
                    .flat_map(|c| {
                        let first =
                            std::mem::replace(&mut starts, !c.is_alphanumeric() && c != '\'');
                        let cased: Vec<char> = if first {
                            c.to_uppercase().collect()
                        } else {
                            c.to_lowercase().collect()
                        };
                        cased
                    })
                    .collect()
            }
        }
    }
}

/// Everything the new names depend on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rules {
    pub mode: BatchMode,
    pub find: String,
    pub replace: String,
    /// `find` is a regular expression, and `replace` may use its groups.
    pub regex: bool,
    pub match_case: bool,
    /// Only change the part before the extension, unless the pattern leaves
    /// it out.
    pub keep_extension: bool,
    pub pattern: String,
    pub start: usize,
    pub letters: Letters,
}

impl Default for Rules {
    fn default() -> Self {
        Self {
            mode: BatchMode::Replace,
            find: String::new(),
            replace: String::new(),
            regex: false,
            match_case: true,
            keep_extension: false,
            pattern: "{name} ({n}){ext}".to_owned(),
            start: 1,
            letters: Letters::Keep,
        }
    }
}

/// An item and the name it would get, with a problem when it can't have it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub path: PathBuf,
    pub name: String,
    pub problem: Option<&'static str>,
}

impl Row {
    fn changes(&self) -> bool {
        display_name(&self.path) != self.name
    }
}

/// The names for a set of rules, or why the rules don't work.
type Preview = Result<Vec<Row>, String>;

/// State of the batch rename dialog.
#[derive(Debug, Clone)]
pub struct BatchRename {
    paths: Vec<PathBuf>,
    pub rules: Rules,
    /// The preview of the rules it was made for. Checking which names are
    /// taken asks the disk about every item.
    preview: Option<(Rules, Preview)>,
    focused: bool,
}

/// `name` split into its stem and its extension with the dot. Folders and
/// names like `.config` have no extension.
fn split_extension(name: &str, is_dir: bool) -> (&str, &str) {
    match name.rfind('.') {
        Some(dot) if dot > 0 && !is_dir => name.split_at(dot),
        _ => (name, ""),
    }
}

/// `$1` followed by letters means group 1 to a person, but a group named
/// after all of them to the regex library: `$1_old` becomes `${1}_old`.
fn explicit_groups(replace: &str) -> String {
    let mut result = String::with_capacity(replace.len() + 4);
    let mut rest = replace;
    while let Some((before, after)) = rest.split_once('$') {
        result.push_str(before);
        let digits = after.len() - after.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        if let Some(after) = after.strip_prefix('$') {
            // An escaped dollar sign.
            result.push_str("$$");
            rest = after;
        } else if digits > 0 {
            let (group, after) = after.split_at(digits);
            result.push_str("${");
            result.push_str(group);
            result.push('}');
            rest = after;
        } else {
            result.push('$');
            rest = after;
        }
    }
    result.push_str(rest);
    result
}

impl Rules {
    /// The new names of `paths`, in order.
    // `{name}` and friends are the pattern's own placeholders, not format args.
    #[allow(clippy::literal_string_with_formatting_args)]
    fn names(&self, paths: &[PathBuf]) -> Result<Vec<String>, String> {
        let finder = if self.mode == BatchMode::Replace && !self.find.is_empty() {
            let pattern: Cow<'_, str> = if self.regex {
                Cow::Borrowed(self.find.as_str())
            } else {
                Cow::Owned(regex::escape(&self.find))
            };
            let regex = regex::RegexBuilder::new(&pattern)
                .case_insensitive(!self.match_case)
                .build()
                .map_err(|error| match error {
                    regex::Error::Syntax(text) => {
                        // The last line says what is wrong; the ones before
                        // point into the expression.
                        let reason = text.lines().last().unwrap_or_default();
                        reason.trim_start_matches("error: ").to_owned()
                    }
                    other => other.to_string(),
                })?;
            Some(regex)
        } else {
            None
        };
        let groups = explicit_groups(&self.replace);
        let width = (self.start + paths.len()).to_string().len();
        Ok(paths
            .iter()
            .enumerate()
            .map(|(index, path)| {
                let old = display_name(path);
                let is_dir = path.is_dir() && !crate::fs_enum::is_package(path);
                let (stem, ext) = split_extension(&old, is_dir);
                let new = match self.mode {
                    BatchMode::Replace => {
                        let replaced = |text: &str| match &finder {
                            None => text.to_owned(),
                            Some(finder) if self.regex => {
                                finder.replace_all(text, groups.as_str()).into_owned()
                            }
                            Some(finder) => finder
                                .replace_all(text, regex::NoExpand(&self.replace))
                                .into_owned(),
                        };
                        if self.keep_extension {
                            replaced(stem) + ext
                        } else {
                            replaced(&old)
                        }
                    }
                    BatchMode::Pattern => {
                        let number = format!("{:0width$}", self.start + index);
                        let folder = || path.parent().map(display_name).unwrap_or_default();
                        // The old name last, so nothing in it counts as a
                        // placeholder.
                        let mut new = self.pattern.replace("{n}", &number).replace("{ext}", ext);
                        if new.contains("{date}") {
                            new = new.replace("{date}", &modified_date(path));
                        }
                        if new.contains("{folder}") {
                            new = new.replace("{folder}", &folder());
                        }
                        new.replace("{name}", stem)
                    }
                };
                if self.letters == Letters::Keep {
                    new
                } else {
                    let (stem, ext) = split_extension(&new, is_dir);
                    let ext = if self.keep_extension || self.letters == Letters::Title {
                        ext.to_owned()
                    } else {
                        self.letters.apply(ext)
                    };
                    self.letters.apply(stem) + &ext
                }
            })
            .collect())
    }
}

/// The day a file was last changed, such as "2026-12-24".
fn modified_date(path: &Path) -> String {
    path.metadata()
        .and_then(|meta| meta.modified())
        .map_or_else(
            |_| String::new(),
            |time| {
                chrono::DateTime::<chrono::Local>::from(time)
                    .format("%Y-%m-%d")
                    .to_string()
            },
        )
}

impl BatchRename {
    pub fn new(paths: Vec<PathBuf>) -> Self {
        Self {
            paths,
            rules: Rules::default(),
            preview: None,
            focused: false,
        }
    }

    /// The new name for each item, with a problem when it can't be used.
    pub fn preview(&mut self) -> &Preview {
        if self
            .preview
            .as_ref()
            .is_none_or(|(rules, _)| *rules != self.rules)
        {
            let rows = self.make_preview();
            self.preview = Some((self.rules.clone(), rows));
        }
        self.preview
            .as_ref()
            .map(|(_, preview)| preview)
            .expect("made above")
    }

    fn make_preview(&self) -> Preview {
        let names = self.rules.names(&self.paths)?;
        // By folder too: search results can have one name in several.
        let mut uses: HashMap<(Option<&Path>, &str), usize> = HashMap::new();
        for (path, name) in self.paths.iter().zip(&names) {
            *uses.entry((path.parent(), name)).or_default() += 1;
        }
        let renamed: HashSet<&Path> = self.paths.iter().map(PathBuf::as_path).collect();
        Ok(self
            .paths
            .iter()
            .zip(&names)
            .map(|(path, name)| {
                let target = path.with_file_name(name);
                let problem = fileops::validate_name(name).err().or_else(|| {
                    if uses[&(path.parent(), name.as_str())] > 1 {
                        Some("Two items would get this name.")
                    } else if !renamed.contains(target.as_path())
                        && target.symlink_metadata().is_ok()
                        && !fileops::is_respelling(path, &target)
                    {
                        Some("An item with this name already exists.")
                    } else {
                        None
                    }
                });
                Row {
                    path: path.clone(),
                    name: name.clone(),
                    problem,
                }
            })
            .collect())
    }
}

/// The controls for finding and replacing.
fn replace_rules(ui: &mut Ui, rules: &mut Rules, focused: &mut bool) {
    egui::Grid::new("batch_replace")
        .num_columns(2)
        .show(ui, |ui| {
            let label = ui.label("Find");
            let find = ui
                .add(ui::text_field(ui, &mut rules.find))
                .labelled_by(label.id);
            if !*focused {
                *focused = true;
                find.request_focus();
            }
            ui.end_row();
            let label = ui.label("Replace with");
            ui.add(ui::text_field(ui, &mut rules.replace))
                .labelled_by(label.id);
            ui.end_row();
        });
    ui.horizontal_wrapped(|ui| {
        ui.checkbox(&mut rules.match_case, "Match case");
        ui.checkbox(&mut rules.regex, "Regular expression");
    });
    if rules.regex {
        ui.weak("$1 is what the first (group) found, $2 the second, and $0 the whole match.");
    }
}

/// The controls for building names from a pattern.
fn pattern_rules(ui: &mut Ui, rules: &mut Rules) {
    egui::Grid::new("batch_pattern")
        .num_columns(2)
        .show(ui, |ui| {
            let label = ui.label("Pattern");
            ui.add(ui::text_field(ui, &mut rules.pattern))
                .labelled_by(label.id);
            ui.end_row();
            let label = ui.label("Start at");
            ui.add(egui::DragValue::new(&mut rules.start).range(0..=100_000))
                .labelled_by(label.id);
            ui.end_row();
        });
    ui.weak(
        "{name} is the old name, {ext} its extension, {n} a number, {date} the day it was \
         changed and {folder} the folder's name.",
    );
}

/// The old and new names, side by side.
fn preview_rows(ui: &mut Ui, rows: &[Row]) {
    let row_height = ui.spacing().interact_size.y;
    egui::ScrollArea::vertical().max_height(260.0).show_rows(
        ui,
        row_height,
        rows.len(),
        |ui, shown| {
            egui::Grid::new("batch_preview")
                .num_columns(3)
                .striped(true)
                .start_row(shown.start)
                .show(ui, |ui| {
                    for row in &rows[shown] {
                        ui.label(display_name(&row.path));
                        ui.label(ui::glyph(lucide_icons::Icon::ArrowRight));
                        match row.problem {
                            Some(problem) => {
                                ui.colored_label(ui.visuals().error_fg_color, &row.name)
                                    .on_hover_text(problem);
                            }
                            None if row.changes() => {
                                ui.strong(&row.name);
                            }
                            None => {
                                ui.weak(&row.name);
                            }
                        }
                        ui.end_row();
                    }
                });
        },
    );
}

impl App {
    /// Draws the dialog for `ModalWindow::BatchRename`.
    pub(crate) fn batch_rename_ui(&mut self, ctx: &Context) {
        let Some(state) = &mut self.batch_rename else {
            ActionToPerform::CloseActiveModalWindow.schedule();
            return;
        };
        let mut confirm = false;
        let mut cancel = false;
        let modal = egui::Modal::new(egui::Id::unique(ModalWindow::BatchRename))
            .frame(ui::dialog_frame(ctx))
            .show(ctx, |ui| {
                ui.set_width((ctx.content_rect().width() - 64.0).clamp(320.0, 620.0));
                ui.heading(format!("Rename {} items", state.paths.len()));
                let rules = &mut state.rules;
                ui.horizontal(|ui| {
                    ui.selectable_value(&mut rules.mode, BatchMode::Replace, "Find and replace");
                    ui.selectable_value(&mut rules.mode, BatchMode::Pattern, "Name pattern");
                });
                match rules.mode {
                    BatchMode::Replace => replace_rules(ui, rules, &mut state.focused),
                    BatchMode::Pattern => pattern_rules(ui, rules),
                }
                ui.horizontal(|ui| {
                    let label = ui.label("Letters");
                    egui::ComboBox::from_id_salt("batch_letters")
                        .selected_text(rules.letters.label())
                        .show_ui(ui, |ui| {
                            for letters in Letters::ALL {
                                ui.selectable_value(&mut rules.letters, letters, letters.label());
                            }
                        })
                        .response
                        .labelled_by(label.id);
                    ui.checkbox(&mut rules.keep_extension, "Leave extensions alone");
                });
                ui.separator();
                let preview = state.preview();
                let rows = preview.as_deref().unwrap_or_default();
                match preview {
                    Ok(rows) => preview_rows(ui, rows),
                    Err(error) => {
                        ui.colored_label(
                            ui.visuals().error_fg_color,
                            format!("The expression doesn't work: {error}"),
                        );
                    }
                }
                ui.separator();
                let changes = rows.iter().filter(|row| row.changes()).count();
                let problems = rows.iter().filter(|row| row.problem.is_some()).count();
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
            let pairs: Vec<(PathBuf, PathBuf)> = state
                .preview()
                .iter()
                .flatten()
                .filter(|row| row.changes())
                .map(|row| (row.path.clone(), row.path.with_file_name(&row.name)))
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
    use super::{BatchMode, BatchRename, Letters, Rules, explicit_groups};
    use std::path::PathBuf;

    fn names(paths: &[&str], rules: Rules) -> Vec<String> {
        let mut batch = BatchRename::new(paths.iter().map(PathBuf::from).collect());
        batch.rules = rules;
        let rows = batch.preview().as_ref().expect("the rules work");
        rows.iter().map(|row| row.name.clone()).collect()
    }

    #[test]
    fn batch_rename_previews_patterns_and_problems() {
        let photos = ["/nowhere/a.jpg", "/nowhere/b.jpg"];
        let pattern = |pattern: &str| Rules {
            mode: BatchMode::Pattern,
            pattern: pattern.into(),
            ..Rules::default()
        };
        assert_eq!(
            names(&photos, pattern("Trip {n}{ext}")),
            ["Trip 1.jpg", "Trip 2.jpg"]
        );
        assert_eq!(
            names(&["/nowhere/{n}.jpg"], pattern("{folder} {name}{ext}")),
            ["nowhere {n}.jpg"],
            "an old name isn't a pattern"
        );
        let mut batch = BatchRename::new(photos.map(PathBuf::from).to_vec());
        batch.rules = pattern("same");
        let rows = batch.preview().as_ref().expect("rows");
        assert!(rows.iter().all(|row| row.problem.is_some()));
        // The same name in two folders is fine.
        let mut batch = BatchRename::new(["/a/x.txt", "/b/y.txt"].map(PathBuf::from).to_vec());
        batch.rules = pattern("same");
        let rows = batch.preview().as_ref().expect("rows");
        assert!(rows.iter().all(|row| row.problem.is_none()));
        assert_eq!(
            names(
                &photos,
                Rules {
                    find: ".jpg".into(),
                    replace: ".jpeg".into(),
                    ..Rules::default()
                }
            ),
            ["a.jpeg", "b.jpeg"]
        );
    }

    #[test]
    fn regular_expressions_can_use_groups_and_say_what_is_wrong() {
        let rules = |find: &str, replace: &str| Rules {
            find: find.into(),
            replace: replace.into(),
            regex: true,
            ..Rules::default()
        };
        assert_eq!(
            names(
                &["/n/IMG_2026-12-24.png"],
                rules(r"IMG_(\d+)-(\d+)-(\d+)", "$3.$2.$1_photo")
            ),
            ["24.12.2026_photo.png"]
        );
        let mut batch = BatchRename::new(vec![PathBuf::from("/n/a.png")]);
        batch.rules = rules("(a", "");
        assert!(batch.preview().is_err());
        // Without the option, the same text is only text.
        batch.rules.regex = false;
        assert_eq!(batch.preview().as_ref().expect("rows")[0].name, "a.png");
        assert_eq!(explicit_groups("$1_a $$1 $name $"), "${1}_a $$1 $name $");
    }

    #[test]
    fn plain_text_can_ignore_case_and_leave_extensions_alone() {
        let rules = Rules {
            find: "TXT".into(),
            replace: "$1".into(),
            match_case: false,
            keep_extension: true,
            ..Rules::default()
        };
        assert_eq!(names(&["/n/my txt.txt"], rules), ["my $1.txt"]);
        let title = Rules {
            letters: Letters::Title,
            ..Rules::default()
        };
        assert_eq!(
            names(&["/n/the DOG'S day_out.JPG"], title),
            ["The Dog's Day_Out.JPG"]
        );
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
        batch.rules.mode = BatchMode::Pattern;
        batch.rules.pattern = "{n}{ext}".into();
        batch.rules.start = 2;
        let rows = batch.preview().as_ref().expect("rows");
        let problems: Vec<bool> = rows.iter().map(|row| row.problem.is_some()).collect();
        assert_eq!(problems, [false, true]);
        let _ = std::fs::remove_dir_all(dir);
    }
}
