//! Everyday work through the real app loop, on real folders: jumping to
//! names, renaming in place, conflicts, links and panes.

use super::ui_tests::{app_loop_harness, settle, shown_window, wait};
use super::*;
use super::{commands::ModalWindow, dock::TabData, dock::WindowId, dock::Workspace};
use egui::{Event, Key, Modifiers};
use egui_kittest::{Harness, kittest::Queryable as _};

/// A folder of its own, and the app showing it.
struct Session {
    harness: Harness<'static, App>,
    base: PathBuf,
}

impl Session {
    /// Creates `items`, folders ending in `/`, and opens their folder.
    fn new(name: &str, items: &[&str]) -> Self {
        while COMMANDS_QUEUE.pop().is_some() {}
        let base = std::env::temp_dir()
            .canonicalize()
            .expect("temp dir")
            .join(format!("dirfleet_workflow_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("creates");
        for item in items {
            let path = base.join(item);
            if item.ends_with('/') {
                std::fs::create_dir_all(&path).expect("creates");
            } else {
                std::fs::create_dir_all(path.parent().expect("parent")).expect("creates");
                std::fs::write(&path, item).expect("writes");
            }
        }
        let mut tabs = Workspace::from_tabs(vec![TabData::from_path(&base)]);
        tabs.focused = true;
        let harness = app_loop_harness(App {
            tabs,
            ..Default::default()
        });
        let mut session = Self { harness, base };
        session.loaded();
        session
    }

    fn loaded(&mut self) {
        wait(&mut self.harness, "the folder to load", |harness| {
            harness.state().file_ops.running.is_empty()
                && harness
                    .state()
                    .tabs
                    .tabs()
                    .all(|tab| !tab.load.is_loading())
        });
        settle(&mut self.harness);
    }

    fn tab(&mut self) -> &mut TabData {
        self.harness
            .state_mut()
            .tabs
            .get_current_tab()
            .expect("tab")
    }

    fn names(&mut self) -> Vec<String> {
        let tab = self.tab();
        (0..tab.visible_entries.len())
            .filter_map(|row| tab.entry_at(row).map(|entry| entry.file_name.to_owned()))
            .collect()
    }

    fn selected(&mut self) -> Vec<String> {
        let tab = self.tab();
        tab.selection
            .rows()
            .filter_map(|row| tab.entry_at(row).map(|entry| entry.file_name.to_owned()))
            .collect()
    }

    fn select(&mut self, names: &[&str]) {
        let all = self.names();
        let rows: Vec<usize> = names
            .iter()
            .map(|name| all.iter().position(|item| item == name).expect("listed"))
            .collect();
        self.tab().selection.select_only(rows[0]);
        self.tab().selection.set_rows(rows);
        settle(&mut self.harness);
    }

    /// Types like a keyboard does: a key press together with its text, in one
    /// frame.
    fn type_text(&mut self, text: &str) {
        for letter in text.chars() {
            let key = if letter == ' ' {
                Key::Space
            } else {
                Key::from_name(&letter.to_uppercase().to_string()).expect("a key")
            };
            let press = |pressed| Event::Key {
                key,
                physical_key: None,
                pressed,
                repeat: false,
                modifiers: Modifiers::NONE,
            };
            let events = &mut self.harness.input_mut().events;
            events.extend([press(true), Event::Text(letter.to_string())]);
            self.harness.step();
            self.harness.input_mut().events.push(press(false));
            self.harness.step();
        }
    }

    /// Replaces what is selected in the focused text field.
    fn fill_in(&mut self, text: &str) {
        self.harness.event(Event::Text(text.to_owned()));
        settle(&mut self.harness);
    }

    fn press(&mut self, modifiers: Modifiers, key: Key) {
        self.harness.key_press_modifiers(modifiers, key);
        settle(&mut self.harness);
    }

    fn click(&mut self, label: &str) {
        self.harness.get_by_label(label).click();
        settle(&mut self.harness);
    }

    /// Opens a second window at the folder `name` and draws that one.
    fn open_window(&mut self, name: &str) -> WindowId {
        let folder = self.base.join(name);
        let id = self.harness.state_mut().tabs.open_window_at(&folder);
        self.show_window(id);
        self.loaded();
        id
    }

    fn show_window(&mut self, id: WindowId) {
        self.harness
            .ctx
            .data_mut(|data| data.insert_temp(shown_window(), id));
        self.harness.state_mut().tabs.set_current_window(id);
        settle(&mut self.harness);
    }

    fn modal(&self) -> Option<ModalWindow> {
        self.harness.state().display_modal.clone()
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.base.join(name)).expect("reads")
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        while COMMANDS_QUEUE.pop().is_some() {}
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

#[test]
fn every_letter_and_a_space_jump_to_names() {
    let _guard = egui_mev_test::snapshot_lock();
    let mut session = Session::new(
        "typing",
        &[
            "apple.txt",
            "banana.txt",
            "image.png",
            "my file.txt",
            "myth.txt",
        ],
    );
    for (typed, name) in [("a", "apple.txt"), ("i", "image.png"), ("b", "banana.txt")] {
        session.press(Modifiers::NONE, Key::Escape);
        session.type_text(typed);
        assert_eq!(session.selected(), [name], "typed {typed}");
        // Long enough for the next letters to start a new name.
        for _ in 0..70 {
            session.harness.step();
        }
    }
    session.type_text("my ");
    assert_eq!(session.selected(), ["my file.txt"]);
    assert!(!session.tab().quick_look, "the space was part of the name");
    for _ in 0..70 {
        session.harness.step();
    }
    session.type_text(" ");
    assert!(session.tab().quick_look, "on its own it previews");
}

#[test]
fn renaming_happens_in_place_and_tab_goes_on() {
    let _guard = egui_mev_test::snapshot_lock();
    let mut session = Session::new("rename", &["a.txt", "b.txt", "c.txt"]);
    session.select(&["a.txt"]);
    session.press(Modifiers::NONE, Key::F2);
    assert_eq!(session.modal(), Some(ModalWindow::Rename));
    let field = session.harness.get_by_label("New name").rect();
    let row = session.tab().view.name_rects[0].1;
    assert!(
        (field.top() - row.top()).abs() < 2.0 && (field.left() - row.left()).abs() < 2.0,
        "the field at {field:?} is over the name at {row:?}"
    );
    // The name is selected without its extension.
    session.fill_in("first");
    session.press(Modifiers::NONE, Key::Tab);
    assert_eq!(session.modal(), Some(ModalWindow::Rename), "on to b.txt");
    session.fill_in("second");
    session.press(Modifiers::NONE, Key::Enter);
    session.loaded();
    assert_eq!(session.modal(), None);
    assert_eq!(session.names(), ["c.txt", "first.txt", "second.txt"]);
    assert_eq!(session.read("second.txt"), "b.txt");
    assert_eq!(session.selected(), ["second.txt"]);

    // A name that is taken keeps the field open; Esc gives up.
    session.press(Modifiers::NONE, Key::F2);
    session.fill_in("first");
    session.press(Modifiers::NONE, Key::Enter);
    assert_eq!(session.modal(), Some(ModalWindow::Rename));
    let _ = session
        .harness
        .get_by_label("An item with this name already exists.");
    session.press(Modifiers::NONE, Key::Escape);
    assert_eq!(session.modal(), None);
    assert_eq!(session.names(), ["c.txt", "first.txt", "second.txt"]);
}

#[test]
fn a_click_elsewhere_finishes_renaming_in_the_grid() {
    let _guard = egui_mev_test::snapshot_lock();
    let mut session = Session::new("rename_grid", &["old.txt", "other.txt"]);
    session.press(Modifiers::COMMAND | Modifiers::SHIFT, Key::Num2);
    session.loaded();
    session.select(&["old.txt"]);
    session.press(Modifiers::NONE, Key::F2);
    let field = session.harness.get_by_label("New name").rect();
    session.fill_in("new");
    let elsewhere = field.right_bottom() + egui::vec2(150.0, 200.0);
    session.harness.hover_at(elsewhere);
    session.harness.drag_at(elsewhere);
    session.harness.step();
    session.harness.drop_at(elsewhere);
    settle(&mut session.harness);
    session.loaded();
    assert_eq!(session.modal(), None);
    assert_eq!(session.names(), ["new.txt", "other.txt"]);
}

#[cfg(unix)]
#[test]
fn a_link_to_a_folder_leads_back_to_where_it_is() {
    let _guard = egui_mev_test::snapshot_lock();
    let mut session = Session::new("links", &["here/", "far/away/deep/x.txt"]);
    let link = session.base.join("here/models");
    std::os::unix::fs::symlink(session.base.join("far/away"), &link).expect("link");
    let here = session.base.join("here");
    TabAction::ChangePaths(CurrentPath::One(here.clone())).schedule_active_tab();
    session.loaded();
    session.select(&["models"]);
    session.press(Modifiers::NONE, Key::Enter);
    session.loaded();
    assert_eq!(session.names(), ["deep"]);
    session.select(&["deep"]);
    session.press(Modifiers::NONE, Key::Enter);
    session.loaded();
    let shown = |session: &mut Session| session.tab().current_path.single_path();
    assert_eq!(shown(&mut session), Some(link.join("deep")));
    assert_eq!(session.names(), ["x.txt"]);

    session.press(Modifiers::ALT, Key::ArrowUp);
    session.loaded();
    assert_eq!(shown(&mut session), Some(link.clone()));
    assert_eq!(session.selected(), ["deep"]);
    session.press(Modifiers::ALT, Key::ArrowUp);
    session.loaded();
    assert_eq!(shown(&mut session), Some(here));
    assert_eq!(session.selected(), ["models"]);

    // New items in a folder reached through a link are found and named too.
    TabAction::ChangePaths(CurrentPath::One(link)).schedule_active_tab();
    session.loaded();
    session.press(Modifiers::COMMAND | Modifiers::SHIFT, Key::N);
    session.loaded();
    assert_eq!(session.modal(), Some(ModalWindow::Rename));
    session.press(Modifiers::NONE, Key::Escape);
    assert!(session.base.join("far/away/New folder").is_dir());
}

#[test]
fn conflicts_say_what_differs_and_can_be_settled_by_it() {
    let _guard = egui_mev_test::snapshot_lock();
    let mut session = Session::new(
        "conflicts",
        &[
            "from/same.txt",
            "from/changed.txt",
            "to/same.txt",
            "to/changed.txt",
        ],
    );
    let date = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    for (name, text, later) in [
        ("from/same.txt", "same", 0),
        ("to/same.txt", "same", 0),
        ("from/changed.txt", "new", 60),
        ("to/changed.txt", "old", 0),
    ] {
        let path = session.base.join(name);
        std::fs::write(&path, text).expect("writes");
        std::fs::File::options()
            .write(true)
            .open(path)
            .and_then(|file| file.set_modified(date + Duration::from_secs(later)))
            .expect("dates");
    }
    let ctx = session.harness.ctx.clone();
    let srcs = ["same.txt", "changed.txt"].map(|name| session.base.join("from").join(name));
    let dst = session.base.join("to");
    session
        .harness
        .state_mut()
        .transfer(&ctx, srcs.to_vec(), dst, false);
    settle(&mut session.harness);
    assert_eq!(session.modal(), Some(ModalWindow::Conflict));
    let _ = session
        .harness
        .get_by_label("Of the new items, 1 is the same, 1 is newer.");
    session.click("Replace only items that changed");
    session.loaded();
    assert_eq!(session.modal(), None);
    assert_eq!(session.read("to/changed.txt"), "new");
    let message = &session.harness.state().file_ops.finished[0].message;
    assert!(
        message.ends_with("1 replaced · 1 left as they were"),
        "{message}"
    );
}

#[test]
fn what_an_operation_made_is_selected() {
    let _guard = egui_mev_test::snapshot_lock();
    let mut session = Session::new("made", &["a.txt", "b.txt"]);
    session.select(&["a.txt"]);
    session.press(Modifiers::COMMAND, Key::D);
    session.loaded();
    assert_eq!(session.names(), ["a - Copy.txt", "a.txt", "b.txt"]);
    assert_eq!(session.selected(), ["a - Copy.txt"]);
}

#[test]
fn matching_items_can_be_selected_without_hiding_the_rest() {
    let _guard = egui_mev_test::snapshot_lock();
    let mut session = Session::new("matching", &["a.png", "b.jpg", "c.png", "d.txt", "sub/"]);
    session.press(Modifiers::COMMAND | Modifiers::SHIFT, Key::A);
    assert_eq!(session.modal(), Some(ModalWindow::SelectMatching));
    session.fill_in("*.png");
    let _ = session.harness.get_by_label("2 items match");
    session.press(Modifiers::NONE, Key::Enter);
    assert_eq!(session.modal(), None);
    // Closing a dialog reads the folder again.
    session.loaded();
    assert_eq!(session.selected(), ["a.png", "c.png"]);
    assert_eq!(session.names().len(), 5);

    // Typing replaces the last search.
    session.press(Modifiers::COMMAND | Modifiers::SHIFT, Key::A);
    session.fill_in("b.*");
    session.click("Add");
    session.loaded();
    assert_eq!(session.selected(), ["a.png", "b.jpg", "c.png"]);

    session.select(&["b.jpg", "a.png"]);
    session.press(Modifiers::COMMAND | Modifiers::ALT, Key::A);
    assert_eq!(session.selected(), ["a.png", "b.jpg", "c.png"]);
}

#[test]
fn items_go_to_the_other_pane() {
    let _guard = egui_mev_test::snapshot_lock();
    let mut session = Session::new("panes", &["left/a.txt", "left/b.txt", "right/"]);
    let folder = |name: &str| CurrentPath::One(session.base.join(name));
    let (left, right) = (folder("left"), folder("right"));
    TabAction::ChangePaths(left).schedule_active_tab();
    session.loaded();
    session.press(Modifiers::COMMAND, Key::Backslash);
    session.loaded();
    assert!(session.harness.state().tabs.is_split());
    session.press(Modifiers::NONE, Key::F6);
    TabAction::ChangePaths(right).schedule_active_tab();
    session.loaded();
    session.press(Modifiers::NONE, Key::F6);
    assert_eq!(session.names(), ["a.txt", "b.txt"], "back in the left pane");

    session.select(&["a.txt"]);
    session.press(Modifiers::SHIFT, Key::F5);
    session.loaded();
    session.select(&["b.txt"]);
    session.press(Modifiers::SHIFT, Key::F6);
    session.loaded();
    assert_eq!(session.names(), ["a.txt"]);
    assert_eq!(session.read("right/a.txt"), "left/a.txt");
    assert_eq!(session.read("right/b.txt"), "left/b.txt");
}

#[test]
fn a_new_folder_is_named_in_the_window_it_was_made_in() {
    let _guard = egui_mev_test::snapshot_lock();
    let mut session = Session::new("two_new", &["a.txt", "other/b.txt"]);
    let other = session.open_window("other");
    let ctx = session.harness.ctx.clone();
    session.harness.state_mut().new_item(&ctx, true);
    // The main window is drawn first, also when it has nothing to do with it.
    session
        .harness
        .ctx
        .data_mut(|data| data.insert_temp(shown_window(), WindowId::MAIN));
    wait(&mut session.harness, "the name field", |harness| {
        harness.state().display_modal == Some(ModalWindow::Rename)
    });
    assert_eq!(session.harness.state().modal_window, Some(other));
    session.show_window(other);
    session.fill_in("named");
    session.press(Modifiers::NONE, Key::Enter);
    session.loaded();
    assert!(session.base.join("other/named").is_dir());
}

#[test]
fn using_another_window_ends_a_rename_and_starts_its_own() {
    let _guard = egui_mev_test::snapshot_lock();
    let mut session = Session::new("two_rename", &["a.txt", "other/b.txt"]);
    let other = session.open_window("other");
    session.select(&["b.txt"]);
    session.press(Modifiers::NONE, Key::F2);
    assert_eq!(session.harness.state().modal_window, Some(other));
    session.fill_in("done");

    session.show_window(WindowId::MAIN);
    assert_eq!(session.modal(), Some(ModalWindow::Rename), "only looked at");
    session.select(&["a.txt"]);
    session.press(Modifiers::NONE, Key::F2);
    assert_eq!(session.modal(), Some(ModalWindow::Rename));
    assert_eq!(session.harness.state().modal_window, Some(WindowId::MAIN));
    session.fill_in("mine");
    session.press(Modifiers::NONE, Key::Enter);
    session.loaded();
    assert_eq!(session.read("other/done.txt"), "other/b.txt");
    assert_eq!(session.read("mine.txt"), "a.txt");
    assert_eq!(session.modal(), None);
}

#[test]
fn a_dialog_closes_with_its_window() {
    let _guard = egui_mev_test::snapshot_lock();
    let mut session = Session::new("two_close", &["a.txt", "other/b.txt"]);
    let other = session.open_window("other");
    session.select(&["b.txt"]);
    session.press(Modifiers::NONE, Key::F2);
    let ctx = session.harness.ctx.clone();
    session.harness.state_mut().close_window(&ctx, other);
    session.show_window(WindowId::MAIN);
    assert_eq!(session.modal(), None, "or the main window would be stuck");
    session.select(&["a.txt"]);
    session.press(Modifiers::NONE, Key::F2);
    assert_eq!(session.harness.state().modal_window, Some(WindowId::MAIN));
}

#[test]
fn closing_the_main_window_keeps_the_others_as_they_are() {
    let _guard = egui_mev_test::snapshot_lock();
    let mut session = Session::new("two_main", &["a.txt", "one/b.txt", "two/c.txt"]);
    let one = session.open_window("one");
    session.open_window("two");
    session.show_window(one);
    session.select(&["b.txt"]);
    session.press(Modifiers::NONE, Key::F2);
    let ctx = session.harness.ctx.clone();
    let app = session.harness.state_mut();
    app.focused_window = one;
    // The window that is taken over is what the screen keeps showing.
    assert_eq!(app.close_main_window(&ctx), Some(one));
    assert_eq!(app.focused_window, WindowId::MAIN);
    assert_eq!(app.tabs.window_ids().len(), 2);
    session.show_window(WindowId::MAIN);
    assert_eq!(session.names(), ["b.txt"]);
    assert_eq!(session.modal(), Some(ModalWindow::Rename), "still open");
    session.fill_in("kept");
    session.press(Modifiers::NONE, Key::Enter);
    session.loaded();
    assert_eq!(session.read("one/kept.txt"), "one/b.txt");
}

#[test]
fn the_activity_list_stays_narrow() {
    let _guard = egui_mev_test::snapshot_lock();
    let mut session = Session::new("activity", &["a.txt"]);
    let long = "Copied 1 item to A Folder With A Very Long Name That Goes On And On And On";
    for (message, errors) in [
        ("Copied 3 items to Movies", Vec::new()),
        (long, Vec::new()),
        (
            "Copied 1 item to TV",
            vec!["a.mkv: no space left".to_owned()],
        ),
    ] {
        let finished = &mut session.harness.state_mut().file_ops.finished;
        finished.push_back(file_ops::FinishedOp {
            message: message.to_owned(),
            errors,
            cancelled: false,
            when: std::time::Instant::now(),
        });
    }
    let mut op = activity::RunningOp::new(999, format!("{long} And On"));
    op.update(0.5, "a.mkv".to_owned(), Some((500_000, 1_000_000)));
    session.harness.state_mut().file_ops.running.push(op);
    settle(&mut session.harness);
    session.click("Activity");
    let window = session.harness.ctx.content_rect();
    let rect = |label: &str| session.harness.get_by_label(label).rect();
    let (title, short, cut) = (
        rect("RECENT ACTIVITY"),
        rect("Copied 3 items to Movies"),
        rect(long),
    );
    let error = rect("just now · a.mkv: no space left");
    assert!(title.top() > rect("IN PROGRESS").bottom());
    for row in [short, cut, error] {
        assert!(row.left() > title.left(), "beside its icon: {row:?}");
        assert!(row.right() <= title.left() + 290.0, "too wide: {row:?}");
        assert!(window.contains_rect(row), "outside the window: {row:?}");
    }
    assert!(cut.height() < short.height() * 1.5, "on one line: {cut:?}");
    session.harness.state_mut().file_ops.running.clear();
}

#[test]
fn closing_waits_for_file_operations() {
    let _guard = egui_mev_test::snapshot_lock();
    let mut session = Session::new("quit", &["a.txt"]);
    assert!(session.harness.state_mut().may_quit());
    let mut op = activity::RunningOp::new(999, "Copying 1 item to b".to_owned());
    op.set_paused(true);
    session.harness.state_mut().file_ops.running.push(op);
    let quits = |session: &Session| session.harness.state().quit.is_some();
    for (answer, quitting) in [
        ("Quit when done", true),
        // The button in the status bar.
        ("Quits when done", false),
        ("Quit when done", true),
    ] {
        if quitting {
            assert!(!session.harness.state_mut().may_quit(), "still copying");
            settle(&mut session.harness);
            assert_eq!(session.modal(), Some(ModalWindow::ConfirmQuit));
        }
        session.click(answer);
        assert_eq!(session.modal(), None);
        assert_eq!(quits(&session), quitting, "{answer}");
    }
    let op = &session.harness.state().file_ops.running[0];
    assert_eq!(op.status(), None, "a paused copy would never be done");
    session.harness.state_mut().file_ops.running.clear();
    assert!(session.harness.state_mut().may_quit());
}

#[test]
fn quick_look_shows_text_and_what_folders_hold() {
    let _guard = egui_mev_test::snapshot_lock();
    let mut session = Session::new("look", &["folder/inside.txt", "folder/more/", "notes.md"]);
    session.select(&["notes.md"]);
    session.press(Modifiers::NONE, Key::Space);
    // The test files hold their own names.
    wait(&mut session.harness, "the text", |harness| {
        harness.query_all_by_label("notes.md").count() >= 2
    });
    session.press(Modifiers::NONE, Key::ArrowUp);
    wait(&mut session.harness, "the folder's items", |harness| {
        harness.query_by_label("1 folder, 1 file").is_some()
            && harness.query_by_label("inside.txt").is_some()
    });
}
