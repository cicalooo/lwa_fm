//! What file operations are doing and have done: the status bar's progress
//! and the Activity list.

use super::App;
use super::commands::ActionToPerform;
use super::file_ops::{FileOps, FinishedOp};
use super::keymap::Command;
use super::ui;
use egui::{Context, Ui};
use egui_mev_core::format::format_bytes;
use lucide_icons::Icon;
use std::time::{Duration, Instant};

/// An operation that takes this long asks for attention when it finishes
/// while another app is in front.
const LONG_OP: Duration = Duration::from_secs(10);
/// A copy that gets nowhere for this long waits for the disk or the network,
/// so the last speed and time left no longer hold.
const STALLED: Duration = Duration::from_secs(5);
const LIST_WIDTH: f32 = 280.0;
/// About seven finished operations; the rest are a scroll away.
const RECENT_HEIGHT: f32 = 280.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpState {
    /// Queued behind an operation it has to wait for.
    Waiting,
    Running,
    Paused,
}

/// A file operation that hasn't finished.
#[derive(Debug, Clone)]
pub struct RunningOp {
    pub id: u64,
    pub description: String,
    pub state: OpState,
    pub fraction: f32,
    pub current: String,
    /// Bytes copied so far and in all, when it copies data.
    pub bytes: Option<(u64, u64)>,
    speed: Speed,
    since: Instant,
    /// When the last progress was made.
    moved: Instant,
}

impl RunningOp {
    pub fn new(id: u64, description: String) -> Self {
        Self {
            id,
            description,
            state: OpState::Waiting,
            fraction: 0.0,
            current: String::new(),
            bytes: None,
            speed: Speed::default(),
            since: Instant::now(),
            moved: Instant::now(),
        }
    }

    pub fn update(&mut self, fraction: f32, current: String, bytes: Option<(u64, u64)>) {
        self.fraction = fraction;
        self.current = current;
        self.bytes = bytes;
        self.moved = Instant::now();
        if let Some((done, _)) = bytes {
            self.speed.update(done, Instant::now());
        }
    }

    pub fn set_paused(&mut self, paused: bool) {
        self.state = if paused {
            OpState::Paused
        } else {
            OpState::Running
        };
        self.speed = Speed::default();
        self.moved = Instant::now();
    }

    fn stalled(&self) -> bool {
        self.state == OpState::Running && self.bytes.is_some() && self.moved.elapsed() >= STALLED
    }

    /// Whether it ran long enough that the user may be doing something else.
    pub fn took_long(&self) -> bool {
        self.since.elapsed() >= LONG_OP
    }

    fn time_left(&self) -> Option<Duration> {
        let (done, total) = self.bytes?;
        self.speed.time_for(total.saturating_sub(done))
    }

    /// A few words after the description, such as "15 s left".
    pub fn status(&self) -> Option<String> {
        match self.state {
            OpState::Waiting => Some("waiting".to_owned()),
            OpState::Paused => Some("paused".to_owned()),
            OpState::Running if self.stalled() => Some("waiting for the disk".to_owned()),
            OpState::Running => self.time_left().map(|left| duration_left(left.as_secs())),
        }
    }

    /// Everything known about the progress, such as
    /// "1.2 GB of 4 GB · 180 MB/s · 15 s left".
    fn details(&self) -> String {
        let mut parts = Vec::new();
        if let Some((done, total)) = self.bytes {
            parts.push(format!("{} of {}", format_bytes(done), format_bytes(total)));
        }
        if self.state == OpState::Running
            && !self.stalled()
            && let Some(speed) = self.speed.per_second
        {
            parts.push(format!("{}/s", format_bytes(speed as u64)));
        }
        parts.extend(self.status());
        parts.join(" · ")
    }
}

/// How fast bytes are copied, evened out so the time left doesn't jump around.
#[derive(Debug, Clone, Copy, Default)]
struct Speed {
    per_second: Option<f64>,
    /// When it was last measured, and the bytes copied by then.
    measured: Option<(Instant, u64)>,
}

impl Speed {
    fn update(&mut self, done: u64, now: Instant) {
        const INTERVAL: Duration = Duration::from_millis(500);
        let Some((at, before)) = self.measured else {
            self.measured = Some((now, done));
            return;
        };
        let elapsed = now.duration_since(at);
        if elapsed < INTERVAL {
            return;
        }
        let current = done.saturating_sub(before) as f64 / elapsed.as_secs_f64();
        self.per_second = Some(
            self.per_second
                .map_or(current, |known| known.mul_add(0.7, current * 0.3)),
        );
        self.measured = Some((now, done));
    }

    fn time_for(self, bytes: u64) -> Option<Duration> {
        let speed = self.per_second.filter(|&speed| speed >= 1.0)?;
        Some(Duration::from_secs((bytes as f64 / speed).ceil() as u64))
    }
}

/// "5 s left", "3 min left", "1 h 20 min left".
fn duration_left(secs: u64) -> String {
    match secs {
        0..=59 => format!("{} s left", secs.max(1)),
        60..=3599 => format!("{} min left", secs.div_ceil(60)),
        _ => format!("{} h {} min left", secs / 3600, secs % 3600 / 60),
    }
}

/// "just now", "5 min ago", "2 h ago".
fn ago(when: Instant) -> String {
    let secs = when.elapsed().as_secs();
    match secs {
        0..=59 => "just now".to_owned(),
        60..=3599 => format!("{} min ago", secs / 60),
        _ => format!("{} h ago", secs / 3600),
    }
}

/// What a click on an operation's buttons asks for.
#[derive(Debug, Clone, Copy)]
enum OpRequest {
    Cancel(u64),
    Pause(u64, bool),
}

/// Pause (for copies, which can take long) and Cancel.
fn op_buttons(ui: &mut Ui, op: &RunningOp) -> Option<OpRequest> {
    let pause = op.bytes.is_some().then_some({
        if op.state == OpState::Paused {
            (Icon::Play, "Resume", OpRequest::Pause(op.id, false))
        } else {
            (Icon::Pause, "Pause", OpRequest::Pause(op.id, true))
        }
    });
    let mut buttons = [pause, Some((Icon::X, "Cancel", OpRequest::Cancel(op.id)))];
    if ui.layout().prefer_right_to_left() {
        buttons.reverse();
    }
    let mut request = None;
    for (icon, label, asked) in buttons.into_iter().flatten() {
        if ui::icon_button(ui, icon, label, false).clicked() {
            request = Some(asked);
        }
    }
    request
}

/// A line of small, quiet text, cut short where it doesn't fit.
fn caption(ui: &mut Ui, text: &str, hover: &str) {
    if !text.is_empty() {
        let text = egui::RichText::new(text).small().weak();
        let label = egui::Label::new(text).truncate();
        ui.add(label.show_tooltip_when_elided(false))
            .on_hover_text(hover);
    }
}

/// What was done, with when it was and what went wrong below it.
fn finished_row(ui: &mut Ui, op: &FinishedOp) {
    let palette = ui::Palette::of(ui);
    let (icon, color) = if !op.errors.is_empty() {
        (Icon::CircleAlert, ui.visuals().error_fg_color)
    } else if op.cancelled {
        (Icon::CircleSlash, palette.text_weak)
    } else {
        (Icon::CircleCheck, palette.success)
    };
    ui.horizontal_top(|ui| {
        ui.label(ui::glyph(icon).color(color));
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 1.0;
            ui.add(egui::Label::new(&op.message).truncate());
            let ago = ago(op.when);
            if let Some(error) = op.errors.first() {
                caption(ui, &format!("{ago} · {error}"), &op.errors.join("\n"));
            } else {
                caption(ui, &ago, &ago);
            }
        });
    });
    ui.add_space(3.0);
}

impl FileOps {
    fn request(&mut self, request: OpRequest) {
        match request {
            OpRequest::Cancel(id) => self.cancel(id),
            OpRequest::Pause(id, paused) => {
                self.set_paused(id, paused);
                if let Some(op) = self.running.iter_mut().find(|op| op.id == id) {
                    op.set_paused(paused);
                }
            }
        }
    }

    /// Whether an operation finished with errors after `when`.
    fn failed_since(&self, when: Instant) -> bool {
        self.finished
            .iter()
            .any(|op| op.when >= when && !op.errors.is_empty())
    }

    /// Lets every paused operation go on.
    fn resume_all(&mut self) {
        let paused: Vec<u64> = self
            .running
            .iter()
            .filter(|op| op.state == OpState::Paused)
            .map(|op| op.id)
            .collect();
        for id in paused {
            self.request(OpRequest::Pause(id, false));
        }
    }

    /// The Activity popup's contents: what is running, what is done, and
    /// what Undo would do.
    fn activity_list(&self, ui: &mut Ui) -> Option<OpRequest> {
        let mut request = None;
        ui.set_width(LIST_WIDTH.min(ui.ctx().content_rect().width() - 32.0));
        if !self.running.is_empty() {
            ui::section(ui, "In progress");
            for op in &self.running {
                ui.allocate_ui_with_layout(
                    egui::vec2(ui.available_width(), 0.0),
                    egui::Layout::right_to_left(egui::Align::Center),
                    |ui| {
                        ui.push_id(op.id, |ui| request = op_buttons(ui, op).or(request));
                        ui.vertical(|ui| {
                            ui.add(egui::Label::new(&op.description).truncate());
                            ui.add(egui::ProgressBar::new(op.fraction).desired_height(6.0));
                            let details = op.details();
                            caption(ui, &details, &details);
                        });
                    },
                );
            }
        }
        if !self.finished.is_empty() {
            ui::section(ui, "Recent activity");
            egui::ScrollArea::vertical()
                .max_height(RECENT_HEIGHT)
                .show(ui, |ui| {
                    for op in self.finished.iter().rev() {
                        finished_row(ui, op);
                    }
                });
        }
        if let Some(next) = self.undo.peek_undo() {
            ui.separator();
            let undo = egui::Button::new(format!("Undo {}", next.label()))
                .shortcut_text("Ctrl+Z")
                .truncate();
            if ui.add(undo).clicked() {
                ActionToPerform::RunCommand(Command::Undo).schedule();
                ui.close();
            }
        }
        request
    }

    /// Status-bar indicator: the first running operation with its progress,
    /// and the Activity list with the others and the finished ones.
    pub(crate) fn status(&mut self, ui: &mut Ui) {
        let mut request = None;
        if !self.finished.is_empty() || !self.running.is_empty() {
            ui.separator();
            let response = ui::icon_button(ui, Icon::History, "Activity", false);
            egui::Popup::menu(&response)
                .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                .show(|ui| {
                    request = crate::app::menus::fit_to_window(ui, |ui| self.activity_list(ui));
                });
        }
        // The one that is getting somewhere, else the one that is next.
        let shown = self
            .running
            .iter()
            .find(|op| op.state == OpState::Running)
            .or_else(|| self.running.first());
        if let Some(op) = shown {
            // A copy that hangs reports nothing, which has to show too.
            ui.ctx().request_repaint_after(Duration::from_secs(1));
            ui.separator();
            let details = op.details();
            let lines = [&op.description, &op.current, &details];
            let hover: Vec<&str> = lines
                .into_iter()
                .map(String::as_str)
                .filter(|line| !line.is_empty())
                .collect();
            ui.add(
                egui::ProgressBar::new(op.fraction)
                    .desired_width(140.0)
                    .show_percentage(),
            )
            .on_hover_text(hover.join("\n"));
            ui.weak(op.status().map_or_else(
                || op.description.clone(),
                |status| format!("{} · {status}", op.description),
            ));
            request = op_buttons(ui, op).or(request);
            let more = self.running.len() - 1;
            if more > 0 {
                ui.weak(format!("+{more} more"));
            }
        }
        if let Some(request) = request {
            self.request(request);
        }
    }
}

/// How the app closes while operations still run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quit {
    /// Once every operation is done, as asked at this time.
    WhenDone(Instant),
    /// After stopping them, which takes a moment to clean up.
    Stopping,
}

impl App {
    /// Whether the app may close now. Asks first when operations are still
    /// running, since closing would cut them short.
    pub(crate) fn may_quit(&mut self) -> bool {
        if self.file_ops.running.is_empty() {
            return true;
        }
        if self.quit != Some(Quit::Stopping) {
            self.display_modal = Some(super::commands::ModalWindow::ConfirmQuit);
            self.modal_window = Some(super::dock::WindowId::MAIN);
        }
        false
    }

    /// Status-bar reminder that the app will close, which takes it back when
    /// clicked.
    pub(crate) fn quit_status(&mut self, ui: &mut Ui) {
        if matches!(self.quit, Some(Quit::WhenDone(_)))
            && ui
                .button("Quits when done")
                .on_hover_text("Click to stay open")
                .clicked()
        {
            self.quit = None;
        }
    }

    /// Closes the app once the operations it waited for are done. It stays
    /// open when one failed, or nobody would know.
    pub(crate) fn finish_quit(&mut self, ctx: &Context) {
        if let Some(Quit::WhenDone(asked)) = self.quit
            && self.file_ops.failed_since(asked)
        {
            self.quit = None;
        }
        if self.quit.is_some() && self.file_ops.running.is_empty() {
            ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::Close);
        }
    }

    /// Draws the dialog for `ModalWindow::ConfirmQuit`.
    pub(crate) fn confirm_quit_ui(&mut self, ctx: &Context) {
        use super::ui::DialogButton;
        let mut choice = None;
        let modal = egui::Modal::new(egui::Id::unique("confirm_quit"))
            .frame(ui::dialog_frame(ctx))
            .show(ctx, |ui| {
                ui.set_width((ctx.content_rect().width() - 64.0).clamp(300.0, 460.0));
                ui.heading("Files are still being worked on");
                for op in &self.file_ops.running {
                    ui.label(op.status().map_or_else(
                        || op.description.clone(),
                        |status| format!("{} · {status}", op.description),
                    ));
                }
                ui.add_space(4.0);
                ui.weak("Stopping leaves the items that are done, and removes half-written files.");
                choice = ui::dialog_buttons(
                    ui,
                    true,
                    &[
                        DialogButton::primary("Quit when done"),
                        DialogButton::danger("Stop and quit"),
                        DialogButton::plain("Cancel"),
                    ],
                );
                // Nothing left to ask about.
                if self.file_ops.running.is_empty() {
                    choice = Some(0);
                }
            });
        match choice {
            Some(0) => {
                self.quit = Some(Quit::WhenDone(Instant::now()));
                self.file_ops.resume_all();
            }
            Some(1) => {
                self.quit = Some(Quit::Stopping);
                self.file_ops.cancel_all();
            }
            Some(_) => self.quit = None,
            None if modal.should_close() || super::file_ops::escape_pressed(ctx) => {}
            None => return,
        }
        ActionToPerform::CloseActiveModalWindow.schedule();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_time_left_follows_the_speed() {
        let mb = 1_000_000;
        let start = Instant::now();
        let mut speed = Speed::default();
        speed.update(0, start);
        assert_eq!(speed.time_for(mb), None, "nothing measured yet");
        speed.update(10 * mb, start + Duration::from_secs(1));
        assert_eq!(speed.time_for(20 * mb), Some(Duration::from_secs(2)));
        // One slow second doesn't throw the estimate off.
        speed.update(10 * mb, start + Duration::from_secs(2));
        assert_eq!(speed.time_for(21 * mb), Some(Duration::from_secs(3)));
        // Reports in quick succession don't count as measurements.
        let known = speed.per_second;
        speed.update(90 * mb, start + Duration::from_millis(2100));
        assert_eq!(speed.per_second, known);
    }

    #[test]
    fn a_copy_that_hangs_shows_no_old_speed() {
        let mut op = RunningOp::new(1, "Copying".to_owned());
        op.state = OpState::Running;
        op.update(0.5, "a".to_owned(), Some((50, 100)));
        op.speed.per_second = Some(10.0);
        assert_eq!(op.status().as_deref(), Some("5 s left"));
        op.moved = Instant::now().checked_sub(STALLED).expect("time");
        assert_eq!(op.status().as_deref(), Some("waiting for the disk"));
        assert!(!op.details().contains("/s"), "{}", op.details());
        op.update(0.6, "a".to_owned(), Some((60, 100)));
        assert_eq!(op.status().as_deref(), Some("4 s left"));
    }

    #[test]
    fn time_left_is_short_to_read() {
        assert_eq!(duration_left(0), "1 s left");
        assert_eq!(duration_left(59), "59 s left");
        assert_eq!(duration_left(61), "2 min left");
        assert_eq!(duration_left(4_800), "1 h 20 min left");
    }
}
