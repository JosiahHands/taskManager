//! App state and the per-frame update loop.

use crate::history::{percent, History};
use crate::performance::{self, PerformanceState};
use crate::processes::{self, ProcAction, ProcessesState};
use eframe::egui::{self, Align, Color32, Layout, RichText};
use shared::{format_bytes, Command, CommandResult, KillMode, ProcessKey, Snapshot, Update};
use std::collections::HashMap;
use std::sync::mpsc::{Receiver, Sender, TryRecvError};

/// Refresh intervals offered in the status bar, in milliseconds.
pub const INTERVALS_MS: [u64; 4] = [500, 1000, 2000, 5000];
pub const DEFAULT_INTERVAL_MS: u64 = 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    Processes,
    Performance,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MsgKind {
    Info,
    Error,
}

#[derive(Debug, Clone)]
struct StatusMsg {
    text: String,
    kind: MsgKind,
}

pub struct TaskManagerApp {
    cmd_tx: Sender<Command>,
    upd_rx: Receiver<Update>,
    backend_alive: bool,

    snapshot: Option<Snapshot>,
    history: History,

    tab: Tab,
    processes: ProcessesState,
    performance: PerformanceState,
    interval_ms: u64,

    /// Last command result / notice, shown in the status bar.
    status: Option<StatusMsg>,
    /// Errors stay in a banner until dismissed so they are not missed.
    error_banner: Option<String>,
    /// Process awaiting "Force quit" confirmation.
    confirm_force: Option<ForceConfirm>,
    /// Names of processes we sent kill commands for, so results can name them.
    pending_kills: HashMap<ProcessKey, String>,
}

#[derive(Debug, Clone)]
struct ForceConfirm {
    key: ProcessKey,
    name: String,
    /// Frames the modal has been shown; focus moves to Cancel on the second one so
    /// the key press that opened the modal can't also activate a button.
    frames_shown: u32,
}

/// Is the process identified by `key` (PID + start time) in `snapshot`?
fn process_present(snapshot: &Snapshot, key: ProcessKey) -> bool {
    snapshot.processes.iter().any(|p| p.key() == key)
}

/// The kill command for `key`.
fn kill_command(key: ProcessKey, mode: KillMode) -> Command {
    Command::Kill { target: key, mode }
}

impl TaskManagerApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        cc.egui_ctx.set_theme(egui::ThemePreference::System);
        let ctx = cc.egui_ctx.clone();
        let (cmd_tx, upd_rx) = backend::spawn(DEFAULT_INTERVAL_MS, move || ctx.request_repaint());
        Self::with_channels(cmd_tx, upd_rx)
    }

    fn with_channels(cmd_tx: Sender<Command>, upd_rx: Receiver<Update>) -> Self {
        Self {
            cmd_tx,
            upd_rx,
            backend_alive: true,
            snapshot: None,
            history: History::default(),
            tab: Tab::Processes,
            processes: ProcessesState::default(),
            performance: PerformanceState::default(),
            interval_ms: DEFAULT_INTERVAL_MS,
            status: None,
            error_banner: None,
            confirm_force: None,
            pending_kills: HashMap::new(),
        }
    }

    /// Drain everything the backend has sent since the last frame.
    fn drain_updates(&mut self) {
        loop {
            match self.upd_rx.try_recv() {
                Ok(Update::Snapshot(snap)) => self.apply_snapshot(snap),
                Ok(Update::CommandResult(res)) => self.apply_result(res),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    if self.backend_alive {
                        self.backend_alive = false;
                        self.set_error("Backend stopped: no more updates will arrive.".into());
                    }
                    break;
                }
            }
        }
    }

    fn apply_snapshot(&mut self, snap: Snapshot) {
        self.history.push(&snap.stats, snap.interval_secs);
        self.processes.on_new_snapshot(&snap);
        if let Some(c) = &self.confirm_force {
            if !process_present(&snap, c.key) {
                self.status = Some(StatusMsg {
                    text: format!(
                        "{} exited before it was force-quit",
                        describe(c.key.pid, Some(&c.name))
                    ),
                    kind: MsgKind::Info,
                });
                self.confirm_force = None;
            }
        }
        self.snapshot = Some(snap);
    }

    fn apply_result(&mut self, res: CommandResult) {
        match res {
            CommandResult::SignalSent { target, mode } => {
                let name = self.pending_kills.remove(&target);
                let who = describe(target.pid, name.as_deref());
                self.status = Some(StatusMsg {
                    text: match mode {
                        KillMode::Graceful => format!("Sent quit signal to {who}"),
                        KillMode::Force => format!("Force-quit {who}"),
                    },
                    kind: MsgKind::Info,
                });
            }
            CommandResult::Failed { target, error } => {
                let name = self.pending_kills.remove(&target);
                self.set_error(format!(
                    "Could not stop {}: {error}",
                    describe(target.pid, name.as_deref())
                ));
            }
        }
    }

    fn set_error(&mut self, text: String) {
        self.error_banner = Some(text.clone());
        self.status = Some(StatusMsg {
            text,
            kind: MsgKind::Error,
        });
    }

    fn send(&mut self, cmd: Command) {
        if let Err(e) = self.cmd_tx.send(cmd) {
            self.backend_alive = false;
            self.set_error(format!("Backend is not running; command not sent ({e})."));
        }
    }

    fn kill(&mut self, key: ProcessKey, name: String, mode: KillMode) {
        self.pending_kills.insert(key, name);
        self.send(kill_command(key, mode));
    }

    fn handle_action(&mut self, ctx: &egui::Context, action: ProcAction) {
        match action {
            ProcAction::EndTask { key, name } => self.kill(key, name, KillMode::Graceful),
            ProcAction::ForceQuit { key, name } => {
                self.confirm_force = Some(ForceConfirm {
                    key,
                    name,
                    frames_shown: 0,
                });
            }
            ProcAction::Copy { text, what } => {
                ctx.copy_text(text.clone());
                self.status = Some(StatusMsg {
                    text: format!("Copied {what}: {text}"),
                    kind: MsgKind::Info,
                });
            }
        }
    }

    fn tab_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            for (tab, label) in [
                (Tab::Processes, "Processes"),
                (Tab::Performance, "Performance"),
            ] {
                let text = RichText::new(label).size(15.0);
                let text = if self.tab == tab { text.strong() } else { text };
                if ui
                    .add(
                        egui::Button::selectable(self.tab == tab, text)
                            .min_size(egui::vec2(110.0, 28.0)),
                    )
                    .clicked()
                {
                    self.tab = tab;
                }
            }
        });
    }

    fn status_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            if let Some(snap) = &self.snapshot {
                let s = &snap.stats;
                ui.label(format!("Processes: {}", snap.processes.len()));
                ui.separator();
                ui.label(format!("CPU: {:.0}%", s.cpu_percent));
                ui.separator();
                ui.label(format!(
                    "Memory: {:.0}% ({} / {})",
                    percent(s.memory_used_bytes, s.memory_total_bytes),
                    format_bytes(s.memory_used_bytes),
                    format_bytes(s.memory_total_bytes)
                ));
            } else {
                ui.label("Collecting data…");
            }
            ui.separator();
            ui.label("Refresh:");
            let before = self.interval_ms;
            egui::ComboBox::from_id_salt("refresh_interval")
                .selected_text(interval_label(self.interval_ms))
                .width(64.0)
                .show_ui(ui, |ui| {
                    for ms in INTERVALS_MS {
                        ui.selectable_value(&mut self.interval_ms, ms, interval_label(ms));
                    }
                });
            if self.interval_ms != before {
                self.send(Command::SetInterval {
                    millis: self.interval_ms,
                });
            }

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if let Some(msg) = &self.status {
                    let color = match msg.kind {
                        MsgKind::Info => ui.visuals().weak_text_color(),
                        MsgKind::Error => ui.visuals().error_fg_color,
                    };
                    let prefix = if msg.kind == MsgKind::Error {
                        "⚠ "
                    } else {
                        ""
                    };
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("{prefix}{}", msg.text)).color(color),
                        )
                        .truncate(),
                    );
                }
            });
        });
    }

    fn error_banner(&mut self, ui: &mut egui::Ui) {
        let Some(err) = &self.error_banner else {
            return;
        };
        let mut dismiss = false;
        let err_color = ui.visuals().error_fg_color;
        egui::Frame::new()
            .fill(err_color.gamma_multiply(0.15))
            .stroke(egui::Stroke::new(1.0, err_color))
            .corner_radius(4)
            .inner_margin(egui::Margin::symmetric(8, 4))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("⚠").color(err_color).strong());
                    ui.label(RichText::new(err).color(err_color));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.small_button("Dismiss").clicked() {
                            dismiss = true;
                        }
                    });
                });
            });
        if dismiss {
            self.error_banner = None;
        }
        ui.add_space(4.0);
    }

    fn force_quit_modal(&mut self, ctx: &egui::Context) {
        let Some(confirm) = &mut self.confirm_force else {
            return;
        };
        let (key, name) = (confirm.key, confirm.name.clone());
        let focus_cancel = confirm.frames_shown == 1;
        confirm.frames_shown = confirm.frames_shown.saturating_add(1);

        let mut confirmed = false;
        let mut cancelled = false;
        let resp = egui::Modal::new(egui::Id::unique("confirm_force_quit")).show(ctx, |ui| {
            ui.set_width(380.0);
            ui.heading("Force quit?");
            ui.add_space(6.0);
            ui.label(format!("Force quit “{name}” (PID {})?", key.pid));
            ui.label(
                RichText::new(processes::FORCE_QUIT_HINT).color(ui.visuals().weak_text_color()),
            );
            ui.add_space(10.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let force = egui::Button::new(RichText::new("Force quit").color(Color32::WHITE))
                    .fill(Color32::from_rgb(0xc4, 0x2b, 0x1c));
                confirmed = ui.add(force).clicked();
                let cancel = ui.button("Cancel");
                if focus_cancel {
                    cancel.request_focus();
                }
                cancelled = cancel.clicked();
            });
        });
        // Cancel wins over confirm: never kill on an ambiguous frame.
        if cancelled || resp.should_close() {
            self.confirm_force = None;
        } else if confirmed {
            self.confirm_force = None;
            self.kill(key, name, KillMode::Force);
        }
    }
}

impl eframe::App for TaskManagerApp {
    fn logic(&mut self, _ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain_updates();
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();

        egui::Panel::top("tabs")
            .frame(
                egui::Frame::side_top_panel(ui.style()).inner_margin(egui::Margin::symmetric(8, 6)),
            )
            .show(ui, |ui| self.tab_bar(ui));

        egui::Panel::bottom("status")
            .frame(
                egui::Frame::side_top_panel(ui.style()).inner_margin(egui::Margin::symmetric(8, 4)),
            )
            .show(ui, |ui| self.status_bar(ui));

        let modal_open = self.confirm_force.is_some();
        let mut action = None;
        egui::CentralPanel::default().show(ui, |ui| {
            self.error_banner(ui);
            match self.tab {
                Tab::Processes => {
                    action =
                        processes::ui(ui, &mut self.processes, self.snapshot.as_ref(), modal_open);
                }
                Tab::Performance => {
                    performance::ui(
                        ui,
                        &mut self.performance,
                        &self.history,
                        self.snapshot.as_ref(),
                    );
                }
            }
        });
        if let Some(action) = action {
            self.handle_action(&ctx, action);
        }

        self.force_quit_modal(&ctx);
    }
}

fn describe(pid: u32, name: Option<&str>) -> String {
    match name {
        Some(n) => format!("“{n}” (PID {pid})"),
        None => format!("PID {pid}"),
    }
}

fn interval_label(ms: u64) -> String {
    if ms.is_multiple_of(1000) {
        format!("{} s", ms / 1000)
    } else {
        format!("{} s", ms as f32 / 1000.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::{ProcessInfo, ProcessStatus, SystemStats};
    use std::sync::mpsc::channel;

    fn key(pid: u32) -> ProcessKey {
        ProcessKey {
            pid,
            start_time: 100 + pid as u64,
        }
    }

    fn fake_snapshot(pids: &[u32]) -> Snapshot {
        Snapshot {
            processes: pids
                .iter()
                .map(|&pid| ProcessInfo {
                    pid,
                    start_time: key(pid).start_time,
                    parent_pid: None,
                    name: format!("proc{pid}"),
                    user: Some("me".into()),
                    cpu_percent: Some(pid as f32),
                    memory_bytes: Some(1 << 20),
                    disk_read_bytes: None,
                    disk_write_bytes: None,
                    run_time_secs: 1,
                    status: ProcessStatus::Running,
                    exe_path: None,
                })
                .collect(),
            stats: SystemStats {
                cpu_percent: 42.0,
                memory_used_bytes: 1,
                memory_total_bytes: 4,
                ..Default::default()
            },
            interval_secs: 1.0,
        }
    }

    fn app() -> (TaskManagerApp, Receiver<Command>, Sender<Update>) {
        let (cmd_tx, cmd_rx) = channel();
        let (upd_tx, upd_rx) = channel();
        (
            TaskManagerApp::with_channels(cmd_tx, upd_rx),
            cmd_rx,
            upd_tx,
        )
    }

    #[test]
    fn interval_labels() {
        assert_eq!(interval_label(500), "0.5 s");
        assert_eq!(interval_label(2000), "2 s");
    }

    #[test]
    fn drains_snapshots_and_results() {
        let (mut app, cmd_rx, upd_tx) = app();
        upd_tx
            .send(Update::Snapshot(fake_snapshot(&[1, 2])))
            .unwrap();
        upd_tx
            .send(Update::Snapshot(fake_snapshot(&[1, 2, 3])))
            .unwrap();
        app.drain_updates();
        assert_eq!(app.snapshot.as_ref().unwrap().processes.len(), 3);
        assert_eq!(app.history.cpu.len(), 2);
        assert_eq!(app.history.memory.latest(), Some(25.0));

        app.kill(key(3), "proc3".into(), KillMode::Graceful);
        assert_eq!(
            cmd_rx.try_recv().unwrap(),
            kill_command(key(3), KillMode::Graceful)
        );
        upd_tx
            .send(Update::CommandResult(CommandResult::Failed {
                target: key(3),
                error: "Operation not permitted".into(),
            }))
            .unwrap();
        app.drain_updates();
        let status = app.status.clone().unwrap();
        assert_eq!(status.kind, MsgKind::Error);
        assert!(status.text.contains("proc3"));
        assert!(status.text.contains("Operation not permitted"));
        assert!(app.error_banner.is_some());

        drop(upd_tx);
        app.drain_updates();
        assert!(!app.backend_alive);
    }

    #[test]
    fn signal_sent_wording() {
        let (mut app, _cmd_rx, _upd_tx) = app();
        app.kill(key(5), "Notes".into(), KillMode::Graceful);
        app.apply_result(CommandResult::SignalSent {
            target: key(5),
            mode: KillMode::Graceful,
        });
        assert_eq!(
            app.status.as_ref().unwrap().text,
            "Sent quit signal to “Notes” (PID 5)"
        );
        app.kill(key(6), "Mail".into(), KillMode::Force);
        app.apply_result(CommandResult::SignalSent {
            target: key(6),
            mode: KillMode::Force,
        });
        assert_eq!(
            app.status.as_ref().unwrap().text,
            "Force-quit “Mail” (PID 6)"
        );
    }

    #[test]
    fn send_failure_is_reported() {
        let (mut app, cmd_rx, _upd_tx) = app();
        drop(cmd_rx);
        app.send(Command::SetInterval { millis: 500 });
        assert_eq!(app.status.unwrap().kind, MsgKind::Error);
    }

    #[test]
    fn force_modal_closes_when_process_exits_or_pid_reused() {
        let (mut app, cmd_rx, _upd_tx) = app();
        app.apply_snapshot(fake_snapshot(&[1, 2]));
        let ctx = egui::Context::default();
        app.handle_action(
            &ctx,
            ProcAction::ForceQuit {
                key: key(2),
                name: "proc2".into(),
            },
        );
        app.apply_snapshot(fake_snapshot(&[1, 2]));
        assert!(app.confirm_force.is_some());

        // Same PID, new start time: a different process now.
        let mut snap = fake_snapshot(&[1, 2]);
        snap.processes[1].start_time += 1;
        app.apply_snapshot(snap);
        assert!(app.confirm_force.is_none());
        assert!(app.status.as_ref().unwrap().text.contains("exited"));
        assert!(cmd_rx.try_recv().is_err(), "nothing was killed");
    }

    /// Run one frame that shows only the force-quit modal.
    fn modal_frame(app: &mut TaskManagerApp, ctx: &egui::Context, events: Vec<egui::Event>) {
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1000.0, 600.0),
            )),
            events,
            ..Default::default()
        };
        let mut out = ctx.run_ui(raw, |ui| app.force_quit_modal(ui.ctx()));
        out.textures_delta.clear();
    }

    fn enter() -> egui::Event {
        egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    #[test]
    fn enter_never_force_quits() {
        let (mut app, cmd_rx, _upd_tx) = app();
        app.apply_snapshot(fake_snapshot(&[7]));
        let ctx = egui::Context::default();
        app.handle_action(
            &ctx,
            ProcAction::ForceQuit {
                key: key(7),
                name: "proc7".into(),
            },
        );
        // The Enter that opened the modal is still in this frame's input.
        modal_frame(&mut app, &ctx, vec![enter()]);
        assert!(app.confirm_force.is_some(), "modal stays open");
        modal_frame(&mut app, &ctx, vec![]);
        // Cancel now has focus, so Enter cancels.
        modal_frame(&mut app, &ctx, vec![enter()]);
        modal_frame(&mut app, &ctx, vec![]);
        assert!(app.confirm_force.is_none());
        assert!(cmd_rx.try_recv().is_err(), "nothing was killed");
    }
}
