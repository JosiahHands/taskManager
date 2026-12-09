//! Task Manager for macOS — GUI entry point.

use eframe::egui::{
    self, epaint::Mesh, Align, Color32, CornerRadius, Key, Layout, Modifiers, Pos2, Rect, RichText,
    Sense, Stroke, StrokeKind, Vec2,
};
use egui_extras::{Column, TableBuilder};
use shared::{
    format_bytes, format_duration, format_rate, Command, CommandResult, KillMode, ProcessInfo,
    ProcessKey, Snapshot, SystemStats, Update,
};
use std::cmp::Ordering;
use std::collections::{HashMap, VecDeque};
use std::sync::mpsc::{Receiver, Sender, TryRecvError};

// ---- Entry point: eframe window setup ----

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("Task Manager")
            .with_inner_size([1000.0, 680.0])
            .with_min_inner_size([720.0, 420.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Task Manager",
        options,
        Box::new(|cc| Ok(Box::new(TaskManagerApp::new(cc)))),
    )
}

// ---- App state and per-frame update loop ----

/// Refresh intervals offered in the status bar, in milliseconds.
const INTERVALS_MS: [u64; 4] = [500, 1000, 2000, 5000];
const DEFAULT_INTERVAL_MS: u64 = 1000;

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

struct TaskManagerApp {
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
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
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
            ui.label(RichText::new(FORCE_QUIT_HINT).color(ui.visuals().weak_text_color()));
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
                    action = show_processes_tab(
                        ui,
                        &mut self.processes,
                        self.snapshot.as_ref(),
                        modal_open,
                    );
                }
                Tab::Performance => {
                    show_performance_tab(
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

// ---- Processes tab: sortable, filterable, virtualized process table ----

/// Shown for values macOS doesn't expose to an unprivileged app.
const MISSING: &str = "—";

const END_TASK_HINT: &str =
    "Sends SIGTERM (shortcut: ⌘ Delete, or forward Delete). Most apps exit right away; \
     many Mac apps quit without asking to save unsaved work.";
const FORCE_QUIT_HINT: &str =
    "Sends SIGKILL: the process is stopped immediately and cannot clean up or save.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SortColumn {
    Name,
    Pid,
    User,
    Cpu,
    Memory,
    Disk,
    RunTime,
    Status,
}

impl SortColumn {
    const ALL: [SortColumn; 8] = [
        SortColumn::Name,
        SortColumn::Pid,
        SortColumn::User,
        SortColumn::Cpu,
        SortColumn::Memory,
        SortColumn::Disk,
        SortColumn::RunTime,
        SortColumn::Status,
    ];

    fn title(self) -> &'static str {
        match self {
            SortColumn::Name => "Name",
            SortColumn::Pid => "PID",
            SortColumn::User => "User",
            SortColumn::Cpu => "CPU %",
            SortColumn::Memory => "Memory",
            SortColumn::Disk => "Disk",
            SortColumn::RunTime => "Run time",
            SortColumn::Status => "Status",
        }
    }

    /// Direction used the first time a column is clicked: biggest-first for
    /// numbers people scan for hogs, A→Z for text.
    fn default_dir(self) -> SortDir {
        match self {
            SortColumn::Cpu | SortColumn::Memory | SortColumn::Disk | SortColumn::RunTime => {
                SortDir::Desc
            }
            SortColumn::Name | SortColumn::Pid | SortColumn::User | SortColumn::Status => {
                SortDir::Asc
            }
        }
    }

    fn numeric(self) -> bool {
        matches!(
            self,
            SortColumn::Pid
                | SortColumn::Cpu
                | SortColumn::Memory
                | SortColumn::Disk
                | SortColumn::RunTime
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SortDir {
    Asc,
    Desc,
}

impl SortDir {
    fn arrow(self) -> &'static str {
        match self {
            SortDir::Asc => "⏶",
            SortDir::Desc => "⏷",
        }
    }

    fn apply(self, o: Ordering) -> Ordering {
        match self {
            SortDir::Asc => o,
            SortDir::Desc => o.reverse(),
        }
    }
}

/// New sort state after clicking `clicked`'s header.
fn toggle_sort(current: (SortColumn, SortDir), clicked: SortColumn) -> (SortColumn, SortDir) {
    if current.0 == clicked {
        let dir = match current.1 {
            SortDir::Asc => SortDir::Desc,
            SortDir::Desc => SortDir::Asc,
        };
        (clicked, dir)
    } else {
        (clicked, clicked.default_dir())
    }
}

/// Case-insensitive match on name, or a match on the PID digits.
/// `query_lower` must already be trimmed and lower-cased.
fn matches_filter(p: &ProcessInfo, query_lower: &str) -> bool {
    if query_lower.is_empty() {
        return true;
    }
    if p.name.to_lowercase().contains(query_lower) {
        return true;
    }
    query_lower.bytes().all(|b| b.is_ascii_digit()) && p.pid.to_string().contains(query_lower)
}

/// Read + write bytes; `None` only when neither is readable.
fn disk_total(p: &ProcessInfo) -> Option<u64> {
    match (p.disk_read_bytes, p.disk_write_bytes) {
        (None, None) => None,
        (r, w) => Some(r.unwrap_or(0).saturating_add(w.unwrap_or(0))),
    }
}

/// Compare optional values: present values in `dir` order, `None` always last.
fn cmp_opt<T>(
    a: Option<T>,
    b: Option<T>,
    dir: SortDir,
    cmp: impl FnOnce(&T, &T) -> Ordering,
) -> Ordering {
    match (a, b) {
        (Some(x), Some(y)) => dir.apply(cmp(&x, &y)),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

/// Full row ordering for every column except Name (which uses cached lower-case keys).
/// Ties are broken by PID, then start time, ascending, so rows don't jitter.
fn compare(a: &ProcessInfo, b: &ProcessInfo, col: SortColumn, dir: SortDir) -> Ordering {
    let primary = match col {
        SortColumn::Name => dir.apply(a.name.to_lowercase().cmp(&b.name.to_lowercase())),
        SortColumn::Pid => dir.apply(a.pid.cmp(&b.pid)),
        SortColumn::User => cmp_opt(a.user.as_deref(), b.user.as_deref(), dir, |x, y| x.cmp(y)),
        SortColumn::Cpu => cmp_opt(a.cpu_percent, b.cpu_percent, dir, |x, y| x.total_cmp(y)),
        SortColumn::Memory => cmp_opt(a.memory_bytes, b.memory_bytes, dir, Ord::cmp),
        SortColumn::Disk => cmp_opt(disk_total(a), disk_total(b), dir, Ord::cmp),
        SortColumn::RunTime => dir.apply(a.run_time_secs.cmp(&b.run_time_secs)),
        SortColumn::Status => dir.apply(a.status.label().cmp(b.status.label())),
    };
    primary.then_with(|| tie_break(a, b))
}

fn tie_break(a: &ProcessInfo, b: &ProcessInfo) -> Ordering {
    a.pid.cmp(&b.pid).then(a.start_time.cmp(&b.start_time))
}

/// Indices into `procs` that match `query`, sorted by `col`/`dir`.
fn visible_indices(
    procs: &[ProcessInfo],
    query: &str,
    col: SortColumn,
    dir: SortDir,
) -> Vec<usize> {
    let q = query.trim().to_lowercase();
    let mut idx: Vec<usize> = (0..procs.len())
        .filter(|&i| matches_filter(&procs[i], &q))
        .collect();
    if col == SortColumn::Name {
        // Lower-case each name once instead of on every comparison.
        let keys: Vec<String> = procs.iter().map(|p| p.name.to_lowercase()).collect();
        idx.sort_by(|&a, &b| {
            dir.apply(keys[a].cmp(&keys[b]))
                .then_with(|| tie_break(&procs[a], &procs[b]))
        });
    } else {
        idx.sort_by(|&a, &b| compare(&procs[a], &procs[b], col, dir));
    }
    idx
}

/// Keep `selected` only if that exact process (PID + start time) is among the visible rows.
fn retain_selection(
    selected: Option<ProcessKey>,
    procs: &[ProcessInfo],
    visible: &[usize],
) -> Option<ProcessKey> {
    let key = selected?;
    visible
        .iter()
        .any(|&i| procs[i].key() == key)
        .then_some(key)
}

/// What the user asked the Processes tab to do; executed by the app.
#[derive(Debug, Clone, PartialEq)]
enum ProcAction {
    EndTask { key: ProcessKey, name: String },
    ForceQuit { key: ProcessKey, name: String },
    Copy { text: String, what: &'static str },
}

/// The process a context menu was opened for, captured at right-click time.
/// egui keys the popup by row position, so the menu must not read the row's
/// current contents (the table may have been re-sorted since).
#[derive(Debug, Clone, PartialEq)]
struct MenuTarget {
    key: ProcessKey,
    name: String,
    exe_path: Option<String>,
}

impl MenuTarget {
    fn of(p: &ProcessInfo) -> Self {
        Self {
            key: p.key(),
            name: p.name.clone(),
            exe_path: p.exe_path.clone(),
        }
    }
}

struct ProcessesState {
    sort: (SortColumn, SortDir),
    query: String,
    /// Selected process. Cleared when it exits or is hidden by the search filter.
    selected: Option<ProcessKey>,
    /// Process the open context menu acts on.
    menu_target: Option<MenuTarget>,
    /// Cached result of `visible_indices` for the current snapshot.
    visible: Vec<usize>,
    dirty: bool,
    /// Screen rects of the Name labels drawn last frame (for click tests).
    #[cfg(test)]
    name_rects: Vec<(ProcessKey, egui::Rect)>,
}

impl Default for ProcessesState {
    fn default() -> Self {
        Self {
            sort: (SortColumn::Cpu, SortDir::Desc),
            query: String::new(),
            selected: None,
            menu_target: None,
            visible: Vec::new(),
            dirty: true,
            #[cfg(test)]
            name_rects: Vec::new(),
        }
    }
}

impl ProcessesState {
    /// Call when a new snapshot arrives.
    fn on_new_snapshot(&mut self, snapshot: &Snapshot) {
        self.dirty = true;
        self.refresh(&snapshot.processes);
    }

    /// Recompute the visible rows (if needed) and drop a selection or menu
    /// target that no longer refers to a visible / living process.
    fn refresh(&mut self, procs: &[ProcessInfo]) {
        if !self.dirty {
            return;
        }
        self.visible = visible_indices(procs, &self.query, self.sort.0, self.sort.1);
        self.selected = retain_selection(self.selected, procs, &self.visible);
        if let Some(t) = &self.menu_target {
            if !procs.iter().any(|p| p.key() == t.key) {
                self.menu_target = None;
            }
        }
        self.dirty = false;
    }
}

/// Draw the Processes tab. `blocked` disables keyboard shortcuts (e.g. while a modal is open).
fn show_processes_tab(
    ui: &mut egui::Ui,
    state: &mut ProcessesState,
    snapshot: Option<&Snapshot>,
    blocked: bool,
) -> Option<ProcAction> {
    let mut action = None;
    let empty = Snapshot::default();
    let snap = snapshot.unwrap_or(&empty);
    let procs = &snap.processes;

    // --- Toolbar -------------------------------------------------------------
    let mut search_lost_focus = false;
    let toolbar = ui.horizontal(|ui| {
        let search = ui.add(
            egui::TextEdit::singleline(&mut state.query)
                .hint_text("🔍 Search by name or PID  (⌘F)")
                .desired_width(260.0),
        );
        if search.changed() {
            state.dirty = true;
        }
        if !blocked && ui.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::F)) {
            search.request_focus();
        }
        // TextEdit drops focus on Escape before we see it, so check lost_focus.
        search_lost_focus = search.lost_focus();
        if search_lost_focus && ui.input(|i| i.key_pressed(Key::Escape)) {
            state.query.clear();
            state.dirty = true;
        }
        if !state.query.is_empty() && ui.small_button("×").on_hover_text("Clear search").clicked()
        {
            state.query.clear();
            state.dirty = true;
        }
    });

    // Apply filter changes before anything reads the selection.
    state.refresh(procs);
    let selected_proc = state
        .selected
        .and_then(|key| procs.iter().find(|p| p.key() == key));

    // Toolbar buttons are laid out right-to-left on the same row as the search box.
    let toolbar_rect = toolbar.response.rect;
    let mut buttons_ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(egui::Rect::from_min_max(
                egui::pos2(toolbar_rect.left(), toolbar_rect.top()),
                egui::pos2(ui.max_rect().right(), toolbar_rect.bottom()),
            ))
            .layout(Layout::right_to_left(Align::Center)),
    );
    {
        let ui = &mut buttons_ui;
        let enabled = selected_proc.is_some();
        let force = ui
            .add_enabled(enabled, egui::Button::new("Force quit…"))
            .on_hover_text(FORCE_QUIT_HINT);
        let end = ui
            .add_enabled(enabled, egui::Button::new("End task"))
            .on_hover_text(END_TASK_HINT);
        if let Some(p) = selected_proc {
            if end.clicked() {
                action = Some(ProcAction::EndTask {
                    key: p.key(),
                    name: p.name.clone(),
                });
            }
            if force.clicked() {
                action = Some(ProcAction::ForceQuit {
                    key: p.key(),
                    name: p.name.clone(),
                });
            }
            ui.add(
                egui::Label::new(
                    RichText::new(format!("{} ({})", p.name, p.pid))
                        .color(ui.visuals().weak_text_color()),
                )
                .truncate(),
            );
        }
    }

    // ⌘⌫ or forward-Delete ends the selected task. Never while typing, and never on
    // the frame the search box lost focus (its Enter/Escape would otherwise leak).
    if !blocked && !search_lost_focus && !ui.ctx().text_edit_focused() {
        if let Some(p) = selected_proc {
            let pressed = ui.input_mut(|i| {
                i.consume_key(Modifiers::COMMAND, Key::Backspace)
                    || i.consume_key(Modifiers::NONE, Key::Delete)
            });
            if pressed {
                action = Some(ProcAction::EndTask {
                    key: p.key(),
                    name: p.name.clone(),
                });
            }
        }
    }

    ui.add_space(4.0);

    if snapshot.is_none() {
        ui.centered_and_justified(|ui| {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Waiting for the first sample…");
            });
        });
        return action;
    }

    // --- Table ---------------------------------------------------------------
    // Labels must not take clicks, or clicking on text wouldn't select the row.
    ui.style_mut().interaction.selectable_labels = false;
    let interval = snap.interval_secs;
    let row_height = ui.text_style_height(&egui::TextStyle::Body) + 4.0;
    let mut clicked_sort = None;
    let mut menu_shown = false;
    #[cfg(test)]
    state.name_rects.clear();

    let table = TableBuilder::new(ui)
        .id_salt("process_table")
        .striped(true)
        .resizable(true)
        .sense(Sense::click())
        .cell_layout(Layout::left_to_right(Align::Center))
        .column(Column::initial(240.0).at_least(120.0).clip(true))
        .column(Column::initial(64.0).at_least(48.0))
        .column(Column::initial(110.0).at_least(60.0).clip(true))
        .column(Column::initial(70.0).at_least(56.0))
        .column(Column::initial(90.0).at_least(64.0))
        .column(Column::initial(100.0).at_least(64.0))
        .column(Column::initial(96.0).at_least(64.0))
        .column(Column::remainder().at_least(60.0).clip(true))
        .min_scrolled_height(0.0);

    table
        .header(row_height + 6.0, |mut header| {
            for col in SortColumn::ALL {
                header.col(|ui| {
                    let mut text = col.title().to_owned();
                    if state.sort.0 == col {
                        text.push(' ');
                        text.push_str(state.sort.1.arrow());
                    }
                    let layout = if col.numeric() {
                        Layout::right_to_left(Align::Center)
                    } else {
                        Layout::left_to_right(Align::Center)
                    };
                    ui.with_layout(layout, |ui| {
                        let resp = ui
                            .add(egui::Button::new(RichText::new(text).strong()).frame(false))
                            .on_hover_text(format!("Sort by {}", col.title()));
                        if resp.clicked() {
                            clicked_sort = Some(col);
                        }
                    });
                });
            }
        })
        .body(|body| {
            let ProcessesState {
                visible,
                selected,
                menu_target,
                #[cfg(test)]
                name_rects,
                ..
            } = state;
            body.rows(row_height, visible.len(), |mut row| {
                let p = &procs[visible[row.index()]];
                let key = p.key();
                row.set_selected(*selected == Some(key));

                row.col(|ui| {
                    let _r = ui.label(&p.name);
                    #[cfg(test)]
                    name_rects.push((key, _r.rect));
                });
                right(&mut row, p.pid.to_string());
                row.col(|ui| {
                    ui.label(p.user.as_deref().unwrap_or(MISSING));
                });
                right(
                    &mut row,
                    p.cpu_percent
                        .map_or_else(|| MISSING.into(), |c| format!("{c:.1}")),
                );
                right(
                    &mut row,
                    p.memory_bytes.map_or_else(|| MISSING.into(), format_bytes),
                );
                right(
                    &mut row,
                    disk_total(p).map_or_else(|| MISSING.into(), |b| format_rate(b, interval)),
                );
                right(&mut row, format_duration(p.run_time_secs));
                row.col(|ui| {
                    ui.label(p.status.label());
                });

                let resp = row.response();
                if resp.clicked() {
                    *selected = Some(key);
                }
                if resp.secondary_clicked() {
                    *selected = Some(key);
                    *menu_target = Some(MenuTarget::of(p));
                }
                resp.context_menu(|ui| {
                    menu_shown = true;
                    // Act on the process captured at right-click, not on whatever
                    // now occupies this row.
                    let Some(t) = menu_target.as_ref() else {
                        ui.close();
                        return;
                    };
                    if let Some(a) = context_menu_ui(ui, t) {
                        action = Some(a);
                        ui.close();
                    }
                });
            });
        });

    if !menu_shown {
        state.menu_target = None;
    }

    if let Some(col) = clicked_sort {
        state.sort = toggle_sort(state.sort, col);
        state.dirty = true;
    }

    action
}

fn context_menu_ui(ui: &mut egui::Ui, t: &MenuTarget) -> Option<ProcAction> {
    ui.label(RichText::new(format!("{} ({})", t.name, t.key.pid)).strong());
    ui.separator();
    let mut action = None;
    if ui.button("End task").on_hover_text(END_TASK_HINT).clicked() {
        action = Some(ProcAction::EndTask {
            key: t.key,
            name: t.name.clone(),
        });
    }
    if ui
        .button("Force quit…")
        .on_hover_text(FORCE_QUIT_HINT)
        .clicked()
    {
        action = Some(ProcAction::ForceQuit {
            key: t.key,
            name: t.name.clone(),
        });
    }
    ui.separator();
    if ui.button("Copy PID").clicked() {
        action = Some(ProcAction::Copy {
            text: t.key.pid.to_string(),
            what: "PID",
        });
    }
    let path_btn = ui.add_enabled(t.exe_path.is_some(), egui::Button::new("Copy path"));
    if path_btn.clicked() {
        if let Some(path) = &t.exe_path {
            action = Some(ProcAction::Copy {
                text: path.clone(),
                what: "path",
            });
        }
    }
    action
}

/// A right-aligned (numeric) cell.
fn right(row: &mut egui_extras::TableRow<'_, '_>, text: String) {
    row.col(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.label(text);
        });
    });
}

// ---- Performance tab: resource list with sparklines, detail graph ----

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Resource {
    #[default]
    Cpu,
    Memory,
    Disk,
    Network,
}

impl Resource {
    const ALL: [Resource; 4] = [
        Resource::Cpu,
        Resource::Memory,
        Resource::Disk,
        Resource::Network,
    ];

    fn title(self) -> &'static str {
        match self {
            Resource::Cpu => "CPU",
            Resource::Memory => "Memory",
            Resource::Disk => "Disk",
            Resource::Network => "Network",
        }
    }

    /// Primary series colour.
    fn color(self) -> Color32 {
        match self {
            Resource::Cpu => Color32::from_rgb(0x3d, 0x9b, 0xe9),
            Resource::Memory => Color32::from_rgb(0xa8, 0x6b, 0xe0),
            Resource::Disk => Color32::from_rgb(0x3f, 0xb9, 0x7a),
            Resource::Network => Color32::from_rgb(0xe8, 0x8a, 0x2e),
        }
    }

    /// Secondary series colour (disk writes, network upload).
    fn color2(self) -> Color32 {
        match self {
            Resource::Disk => Color32::from_rgb(0x1f, 0x7a, 0x4c),
            Resource::Network => Color32::from_rgb(0xd9, 0x4f, 0x70),
            _ => self.color(),
        }
    }
}

#[derive(Default)]
struct PerformanceState {
    selected: Resource,
}

/// Draw the Performance tab.
fn show_performance_tab(
    ui: &mut egui::Ui,
    state: &mut PerformanceState,
    history: &History,
    snapshot: Option<&Snapshot>,
) {
    let Some(snap) = snapshot else {
        ui.centered_and_justified(|ui| {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Waiting for the first sample…");
            });
        });
        return;
    };

    egui::Panel::left("perf_resource_list")
        .resizable(false)
        .exact_size(230.0)
        .show(ui, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                for r in Resource::ALL {
                    if resource_card(ui, r, state.selected == r, history, snap).clicked() {
                        state.selected = r;
                    }
                    ui.add_space(6.0);
                }
                ui.add_space(8.0);
                let s = &snap.stats;
                ui.label(
                    RichText::new(format!("{}\n{}", s.host_name, s.os_version))
                        .small()
                        .color(ui.visuals().weak_text_color()),
                );
            });
        });

    egui::CentralPanel::default().show(ui, |ui| {
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| detail(ui, state.selected, history, snap));
    });
}

fn sparkline_series(r: Resource, h: &History) -> (Vec<Series<'_>>, f32) {
    match r {
        Resource::Cpu => (
            vec![Series {
                values: &h.cpu,
                color: r.color(),
            }],
            100.0,
        ),
        Resource::Memory => (
            vec![Series {
                values: &h.memory,
                color: r.color(),
            }],
            100.0,
        ),
        Resource::Disk => (
            vec![
                Series {
                    values: &h.disk_read,
                    color: r.color(),
                },
                Series {
                    values: &h.disk_write,
                    color: r.color2(),
                },
            ],
            nice_bytes_ceiling(h.disk_read.max().max(h.disk_write.max())),
        ),
        Resource::Network => (
            vec![
                Series {
                    values: &h.net_rx,
                    color: r.color(),
                },
                Series {
                    values: &h.net_tx,
                    color: r.color2(),
                },
            ],
            nice_bytes_ceiling(h.net_rx.max().max(h.net_tx.max())),
        ),
    }
}

fn summary(r: Resource, snap: &Snapshot) -> String {
    let s = &snap.stats;
    let secs = snap.interval_secs;
    match r {
        Resource::Cpu => format!("{:.0}%", s.cpu_percent),
        Resource::Memory => format!(
            "{} / {} ({:.0}%)",
            format_bytes(s.memory_used_bytes),
            format_bytes(s.memory_total_bytes),
            percent(s.memory_used_bytes, s.memory_total_bytes)
        ),
        Resource::Disk => format!(
            "R {}  W {}",
            format_rate(s.disk_read_bytes, secs),
            format_rate(s.disk_write_bytes, secs)
        ),
        Resource::Network => format!(
            "↓ {}  ↑ {}",
            format_rate(s.net_rx_bytes, secs),
            format_rate(s.net_tx_bytes, secs)
        ),
    }
}

/// One clickable entry in the left list: sparkline + title + current value.
fn resource_card(
    ui: &mut egui::Ui,
    r: Resource,
    selected: bool,
    history: &History,
    snap: &Snapshot,
) -> egui::Response {
    let width = ui.available_width();
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, 58.0), Sense::click());
    let visuals = ui.visuals();
    let bg = if selected {
        visuals.selection.bg_fill.gamma_multiply(0.35)
    } else if response.hovered() {
        visuals.widgets.hovered.weak_bg_fill
    } else {
        Color32::TRANSPARENT
    };
    ui.painter().rect_filled(rect, CornerRadius::same(4), bg);
    if selected {
        ui.painter().rect_stroke(
            rect,
            CornerRadius::same(4),
            Stroke::new(1.0, r.color()),
            StrokeKind::Inside,
        );
    }

    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(rect.shrink(6.0))
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    let (series, max) = sparkline_series(r, history);
    sparkline(&mut child, Vec2::new(64.0, 42.0), &series, max);
    child.add_space(6.0);
    child.vertical(|ui| {
        ui.label(RichText::new(r.title()).strong().size(15.0));
        ui.add(
            egui::Label::new(
                RichText::new(summary(r, snap))
                    .small()
                    .color(ui.visuals().weak_text_color()),
            )
            .truncate(),
        );
    });
    response
}

fn detail(ui: &mut egui::Ui, r: Resource, h: &History, snap: &Snapshot) {
    let s = &snap.stats;
    let secs = snap.interval_secs;

    // Header: title on the left, device/description on the right.
    ui.horizontal(|ui| {
        ui.label(RichText::new(r.title()).size(26.0).strong());
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let subtitle = match r {
                Resource::Cpu => s.cpu_brand.clone(),
                Resource::Memory => format!("{} installed", format_bytes(s.memory_total_bytes)),
                Resource::Disk => "All physical disks".to_owned(),
                Resource::Network => "All interfaces".to_owned(),
            };
            ui.label(RichText::new(subtitle).size(15.0));
        });
    });
    ui.add_space(4.0);

    let (series, max) = sparkline_series(r, h);
    let axis_label = match r {
        Resource::Cpu => "% Utilization".to_owned(),
        Resource::Memory => "Memory usage".to_owned(),
        Resource::Disk => "Read / write speed".to_owned(),
        Resource::Network => "Throughput".to_owned(),
    };
    let max_label = match r {
        Resource::Cpu | Resource::Memory => "100%".to_owned(),
        Resource::Disk | Resource::Network => format_rate(max as u64, 1.0),
    };
    let weak = ui.visuals().weak_text_color();
    ui.horizontal(|ui| {
        ui.label(RichText::new(axis_label).small().color(weak));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(RichText::new(max_label).small().color(weak));
        });
    });
    let graph_height = (ui.available_height() * 0.55).clamp(160.0, 360.0);
    big_graph(
        ui,
        Vec2::new(ui.available_width(), graph_height),
        &series,
        max,
        r.color(),
    );
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(format!("{HISTORY_LEN} samples"))
                .small()
                .color(weak),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(RichText::new("0").small().color(weak));
        });
    });
    ui.add_space(10.0);

    match r {
        Resource::Cpu => {
            stats_grid(
                ui,
                &[
                    ("Utilization", format!("{:.1}%", s.cpu_percent)),
                    ("Processes", s.process_count.to_string()),
                    ("Up time", format_duration(s.uptime_secs)),
                    ("Logical cores", s.per_core_percent.len().to_string()),
                ],
            );
            ui.add_space(10.0);
            ui.label(RichText::new("Per core").strong());
            per_core_bars(ui, &s.per_core_percent, r.color());
        }
        Resource::Memory => {
            let avail = s.memory_total_bytes.saturating_sub(s.memory_used_bytes);
            stats_grid(
                ui,
                &[
                    (
                        "In use",
                        format!(
                            "{} ({:.0}%)",
                            format_bytes(s.memory_used_bytes),
                            percent(s.memory_used_bytes, s.memory_total_bytes)
                        ),
                    ),
                    ("Available", format_bytes(avail)),
                    ("Total", format_bytes(s.memory_total_bytes)),
                    (
                        "Swap used",
                        format!(
                            "{} / {}",
                            format_bytes(s.swap_used_bytes),
                            format_bytes(s.swap_total_bytes)
                        ),
                    ),
                ],
            );
        }
        Resource::Disk => {
            legend(ui, &[("Read", r.color()), ("Write", r.color2())]);
            stats_grid(
                ui,
                &[
                    ("Read speed", format_rate(s.disk_read_bytes, secs)),
                    ("Write speed", format_rate(s.disk_write_bytes, secs)),
                    (
                        "Peak (60 samples)",
                        format_rate(max_of(&[&h.disk_read, &h.disk_write]), 1.0),
                    ),
                ],
            );
        }
        Resource::Network => {
            legend(ui, &[("Receive", r.color()), ("Send", r.color2())]);
            stats_grid(
                ui,
                &[
                    ("Receive", format_rate(s.net_rx_bytes, secs)),
                    ("Send", format_rate(s.net_tx_bytes, secs)),
                    (
                        "Peak (60 samples)",
                        format_rate(max_of(&[&h.net_rx, &h.net_tx]), 1.0),
                    ),
                ],
            );
        }
    }
}

fn max_of(bufs: &[&RingBuffer<f32>]) -> u64 {
    bufs.iter().map(|b| b.max()).fold(0.0, f32::max) as u64
}

/// Label/value pairs laid out as a row of "big number" tiles.
fn stats_grid(ui: &mut egui::Ui, items: &[(&str, String)]) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 28.0;
        for (label, value) in items {
            ui.vertical(|ui| {
                ui.label(
                    RichText::new(*label)
                        .small()
                        .color(ui.visuals().weak_text_color()),
                );
                ui.label(RichText::new(value).size(20.0));
            });
        }
    });
}

fn legend(ui: &mut egui::Ui, items: &[(&str, Color32)]) {
    ui.horizontal(|ui| {
        for (label, color) in items {
            let (rect, _) = ui.allocate_exact_size(Vec2::new(12.0, 12.0), Sense::hover());
            ui.painter()
                .rect_filled(rect, CornerRadius::same(2), *color);
            ui.label(*label);
            ui.add_space(12.0);
        }
    });
    ui.add_space(6.0);
}

/// Grid of small horizontal bars, one per logical core.
fn per_core_bars(ui: &mut egui::Ui, cores: &[f32], color: Color32) {
    if cores.is_empty() {
        ui.label("No per-core data.");
        return;
    }
    let cell_w = 170.0;
    let cols = ((ui.available_width() / cell_w).floor() as usize).max(1);
    egui::Grid::new("per_core")
        .num_columns(cols)
        .spacing(Vec2::new(16.0, 6.0))
        .show(ui, |ui| {
            for (i, pct) in cores.iter().enumerate() {
                ui.horizontal(|ui| {
                    // Fixed-width labels keep the bars aligned across rows.
                    let weak = ui.visuals().weak_text_color();
                    ui.add_sized(
                        [18.0, 14.0],
                        egui::Label::new(RichText::new(i.to_string()).small().color(weak)),
                    );
                    usage_bar(ui, Vec2::new(90.0, 10.0), *pct, color);
                    ui.add_sized(
                        [36.0, 14.0],
                        egui::Label::new(RichText::new(format!("{pct:.0}%")).small()),
                    );
                });
                if (i + 1) % cols == 0 {
                    ui.end_row();
                }
            }
        });
}

// ---- Graph drawing: sparklines and the large graph via egui's `Painter` ----

/// One line on a graph.
struct Series<'a> {
    values: &'a RingBuffer<f32>,
    color: Color32,
}

/// Map samples to screen points. The newest sample sits on the right edge and each
/// sample takes `rect.width() / (capacity - 1)`, so a partially filled history grows
/// in from the right like a strip chart. Values are clamped to `0..=max`.
fn series_points(
    values: impl ExactSizeIterator<Item = f32>,
    capacity: usize,
    rect: Rect,
    max: f32,
) -> Vec<Pos2> {
    let n = values.len();
    if n == 0 || capacity == 0 {
        return Vec::new();
    }
    let step = if capacity > 1 {
        rect.width() / (capacity - 1) as f32
    } else {
        0.0
    };
    let max = if max > 0.0 { max } else { 1.0 };
    values
        .enumerate()
        .map(|(i, v)| {
            let from_right = (n - 1 - i) as f32;
            let x = rect.right() - from_right * step;
            let t = (v / max).clamp(0.0, 1.0);
            Pos2::new(x, rect.bottom() - t * rect.height())
        })
        .collect()
}

/// Round `v` up to a "nice" axis maximum: 1, 2 or 5 × 10ⁿ (and at least `floor`).
fn nice_ceiling(v: f32, floor: f32) -> f32 {
    let v = v.max(floor);
    if v <= 0.0 || !v.is_finite() {
        return 1.0;
    }
    let exp = v.log10().floor();
    let base = 10f32.powf(exp);
    for m in [1.0, 2.0, 5.0, 10.0] {
        let candidate = m * base;
        // Small tolerance so exact powers don't bump up a step due to float error.
        if candidate >= v * 0.9999 {
            return candidate;
        }
    }
    10.0 * base
}

/// Like [`nice_ceiling`] but for byte rates: picks 1/2/5/10/20/50/100/200/500 of the
/// largest binary unit (KB, MB, GB…) below `v`, so axis labels read "2.0 MB/s"
/// rather than "1.9 MB/s". Never below 1 KB/s.
fn nice_bytes_ceiling(v: f32) -> f32 {
    let mut unit = 1024.0f32;
    while v / unit >= 1024.0 {
        unit *= 1024.0;
    }
    nice_ceiling(v / unit, 1.0) * unit
}

/// Draw a filled area + line for one series.
fn paint_series(painter: &egui::Painter, points: &[Pos2], rect: Rect, color: Color32, fill: bool) {
    if points.is_empty() {
        return;
    }
    if fill && points.len() >= 2 {
        let fill_color = color.gamma_multiply(0.18);
        let mut mesh = Mesh::default();
        for p in points {
            mesh.colored_vertex(*p, fill_color);
            mesh.colored_vertex(Pos2::new(p.x, rect.bottom()), fill_color);
        }
        for i in 0..points.len() as u32 - 1 {
            let (top, bot, next_top, next_bot) = (2 * i, 2 * i + 1, 2 * i + 2, 2 * i + 3);
            mesh.add_triangle(top, bot, next_top);
            mesh.add_triangle(next_top, bot, next_bot);
        }
        painter.add(mesh);
    }
    if points.len() == 1 {
        painter.circle_filled(points[0], 1.5, color);
    } else {
        painter.line(points.to_vec(), Stroke::new(1.5, color));
    }
}

/// A small graph with no grid; used in the Performance tab's resource list.
fn sparkline(ui: &mut egui::Ui, size: Vec2, series: &[Series<'_>], max: f32) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(size, Sense::hover());
    if ui.is_rect_visible(rect) {
        let painter = ui.painter_at(rect);
        let visuals = ui.visuals();
        painter.rect_filled(rect, CornerRadius::same(2), visuals.extreme_bg_color);
        let inner = rect.shrink(1.0);
        for s in series {
            let pts = series_points(s.values.iter(), s.values.capacity(), inner, max);
            paint_series(&painter, &pts, inner, s.color, true);
        }
        painter.rect_stroke(
            rect,
            CornerRadius::same(2),
            Stroke::new(1.0, visuals.widgets.noninteractive.bg_stroke.color),
            StrokeKind::Inside,
        );
    }
    response
}

/// The large graph in the Performance tab: background grid, filled series, frame.
fn big_graph(
    ui: &mut egui::Ui,
    size: Vec2,
    series: &[Series<'_>],
    max: f32,
    accent: Color32,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(size, Sense::hover());
    if !ui.is_rect_visible(rect) {
        return response;
    }
    let painter = ui.painter_at(rect);
    let visuals = ui.visuals();
    painter.rect_filled(rect, CornerRadius::ZERO, visuals.extreme_bg_color);

    // Grid: 10 vertical divisions (one every 6 samples), 4 horizontal.
    let grid = Stroke::new(1.0, accent.gamma_multiply(0.15));
    for i in 1..10 {
        let x = rect.left() + rect.width() * i as f32 / 10.0;
        painter.vline(x, rect.y_range(), grid);
    }
    for i in 1..4 {
        let y = rect.top() + rect.height() * i as f32 / 4.0;
        painter.hline(rect.x_range(), y, grid);
    }

    for s in series {
        let pts = series_points(s.values.iter(), s.values.capacity(), rect, max);
        paint_series(&painter, &pts, rect, s.color, true);
    }
    painter.rect_stroke(
        rect,
        CornerRadius::ZERO,
        Stroke::new(1.0, accent.gamma_multiply(0.6)),
        StrokeKind::Inside,
    );
    response
}

/// A horizontal usage bar (0..=100 %); used for per-core CPU.
fn usage_bar(ui: &mut egui::Ui, size: Vec2, percent: f32, color: Color32) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(size, Sense::hover());
    if ui.is_rect_visible(rect) {
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, CornerRadius::same(2), ui.visuals().extreme_bg_color);
        let t = (percent / 100.0).clamp(0.0, 1.0);
        let filled = Rect::from_min_max(
            rect.min,
            Pos2::new(rect.left() + rect.width() * t, rect.bottom()),
        );
        painter.rect_filled(filled, CornerRadius::same(2), color);
        painter.rect_stroke(
            rect,
            CornerRadius::same(2),
            Stroke::new(1.0, color.gamma_multiply(0.5)),
            StrokeKind::Inside,
        );
    }
    response
}

// ---- Sample history (fixed-size ring buffers) for the Performance graphs ----

/// Number of samples kept per series (the graphs show "the last 60 samples").
const HISTORY_LEN: usize = 60;

/// A fixed-capacity FIFO: pushing onto a full buffer drops the oldest value.
#[derive(Debug, Clone)]
struct RingBuffer<T> {
    buf: VecDeque<T>,
    capacity: usize,
}

impl<T: Copy> RingBuffer<T> {
    fn new(capacity: usize) -> Self {
        assert!(capacity > 0, "RingBuffer capacity must be > 0");
        Self {
            buf: VecDeque::with_capacity(capacity),
            capacity,
        }
    }

    fn push(&mut self, value: T) {
        if self.buf.len() == self.capacity {
            self.buf.pop_front();
        }
        self.buf.push_back(value);
    }

    fn capacity(&self) -> usize {
        self.capacity
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.buf.len()
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// Most recent value, if any.
    #[cfg(test)]
    fn latest(&self) -> Option<T> {
        self.buf.back().copied()
    }

    /// Values from oldest to newest.
    fn iter(&self) -> impl ExactSizeIterator<Item = T> + '_ {
        self.buf.iter().copied()
    }
}

impl RingBuffer<f32> {
    /// Largest value in the buffer (0 when empty).
    fn max(&self) -> f32 {
        self.iter().fold(0.0, f32::max)
    }
}

/// Rolling history of the whole-machine numbers.
#[derive(Debug, Clone)]
struct History {
    /// Average CPU %, 0..=100.
    cpu: RingBuffer<f32>,
    /// Memory used %, 0..=100.
    memory: RingBuffer<f32>,
    /// Bytes per second.
    disk_read: RingBuffer<f32>,
    disk_write: RingBuffer<f32>,
    net_rx: RingBuffer<f32>,
    net_tx: RingBuffer<f32>,
}

impl Default for History {
    fn default() -> Self {
        Self::new(HISTORY_LEN)
    }
}

impl History {
    fn new(capacity: usize) -> Self {
        Self {
            cpu: RingBuffer::new(capacity),
            memory: RingBuffer::new(capacity),
            disk_read: RingBuffer::new(capacity),
            disk_write: RingBuffer::new(capacity),
            net_rx: RingBuffer::new(capacity),
            net_tx: RingBuffer::new(capacity),
        }
    }

    fn push(&mut self, stats: &SystemStats, interval_secs: f32) {
        self.cpu.push(stats.cpu_percent.clamp(0.0, 100.0));
        self.memory
            .push(percent(stats.memory_used_bytes, stats.memory_total_bytes));
        self.disk_read
            .push(rate(stats.disk_read_bytes, interval_secs));
        self.disk_write
            .push(rate(stats.disk_write_bytes, interval_secs));
        self.net_rx.push(rate(stats.net_rx_bytes, interval_secs));
        self.net_tx.push(rate(stats.net_tx_bytes, interval_secs));
    }
}

/// `part / whole` as a percentage, 0 when `whole` is 0.
fn percent(part: u64, whole: u64) -> f32 {
    if whole == 0 {
        0.0
    } else {
        (part as f64 / whole as f64 * 100.0) as f32
    }
}

/// Bytes over `secs` as bytes/second, 0 for a non-positive interval.
fn rate(bytes: u64, secs: f32) -> f32 {
    if secs <= 0.0 {
        0.0
    } else {
        (bytes as f64 / secs as f64) as f32
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, PointerButton};
    use shared::ProcessStatus;
    use std::sync::mpsc::channel;

    // ---- App ----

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

    // ---- Processes tab ----

    fn proc(pid: u32, name: &str, cpu: Option<f32>, mem: Option<u64>) -> ProcessInfo {
        ProcessInfo {
            pid,
            start_time: 1_000 + pid as u64,
            parent_pid: None,
            name: name.into(),
            user: Some("me".into()),
            cpu_percent: cpu,
            memory_bytes: mem,
            disk_read_bytes: None,
            disk_write_bytes: None,
            run_time_secs: 0,
            status: ProcessStatus::Running,
            exe_path: Some(format!("/bin/{name}")),
        }
    }

    fn sample() -> Vec<ProcessInfo> {
        vec![
            proc(10, "Safari", Some(5.0), Some(300)),
            proc(2, "kernel_task", Some(12.0), Some(100)),
            proc(33, "safariBookmarks", Some(0.5), Some(50)),
            proc(4, "Finder", Some(12.0), Some(200)),
        ]
    }

    fn pids(procs: &[ProcessInfo], idx: &[usize]) -> Vec<u32> {
        idx.iter().map(|&i| procs[i].pid).collect()
    }

    #[test]
    fn sort_cpu_desc_with_pid_tiebreak() {
        let p = sample();
        let idx = visible_indices(&p, "", SortColumn::Cpu, SortDir::Desc);
        assert_eq!(pids(&p, &idx), vec![2, 4, 10, 33]);
    }

    #[test]
    fn sort_name_is_case_insensitive() {
        let p = sample();
        let idx = visible_indices(&p, "", SortColumn::Name, SortDir::Asc);
        assert_eq!(pids(&p, &idx), vec![4, 2, 10, 33]);
        let idx = visible_indices(&p, "", SortColumn::Name, SortDir::Desc);
        assert_eq!(pids(&p, &idx), vec![33, 10, 2, 4]);
    }

    #[test]
    fn sort_memory_and_pid() {
        let p = sample();
        let idx = visible_indices(&p, "", SortColumn::Memory, SortDir::Asc);
        assert_eq!(pids(&p, &idx), vec![33, 2, 4, 10]);
        let idx = visible_indices(&p, "", SortColumn::Pid, SortDir::Asc);
        assert_eq!(pids(&p, &idx), vec![2, 4, 10, 33]);
    }

    #[test]
    fn missing_values_sort_last_in_both_directions() {
        let mut p = vec![
            proc(1, "a", None, None),
            proc(2, "b", Some(3.0), Some(30)),
            proc(3, "c", None, None),
            proc(4, "d", Some(9.0), Some(10)),
        ];
        p[1].disk_read_bytes = Some(1);
        p[3].disk_write_bytes = Some(2);
        for col in [SortColumn::Cpu, SortColumn::Memory, SortColumn::Disk] {
            for dir in [SortDir::Asc, SortDir::Desc] {
                let order = pids(&p, &visible_indices(&p, "", col, dir));
                assert_eq!(&order[2..], &[1, 3], "{col:?} {dir:?}: {order:?}");
            }
        }
        let cpu = |dir| pids(&p, &visible_indices(&p, "", SortColumn::Cpu, dir));
        assert_eq!(cpu(SortDir::Desc), vec![4, 2, 1, 3]);
        assert_eq!(cpu(SortDir::Asc), vec![2, 4, 1, 3]);
    }

    #[test]
    fn disk_total_partial_values() {
        let mut p = proc(1, "a", None, None);
        assert_eq!(disk_total(&p), None);
        p.disk_write_bytes = Some(5);
        assert_eq!(disk_total(&p), Some(5));
        p.disk_read_bytes = Some(7);
        assert_eq!(disk_total(&p), Some(12));
    }

    #[test]
    fn filter_by_name_and_pid() {
        let p = sample();
        let idx = visible_indices(&p, "  SAFARI ", SortColumn::Pid, SortDir::Asc);
        assert_eq!(pids(&p, &idx), vec![10, 33]);
        let idx = visible_indices(&p, "3", SortColumn::Pid, SortDir::Asc);
        assert_eq!(pids(&p, &idx), vec![33]);
        let idx = visible_indices(&p, "nope", SortColumn::Pid, SortDir::Asc);
        assert!(idx.is_empty());
    }

    #[test]
    fn digits_only_match_pid() {
        let p = vec![proc(7, "app2", None, None), proc(12, "x", None, None)];
        // "2" matches the name "app2" and PID 12.
        let idx = visible_indices(&p, "2", SortColumn::Pid, SortDir::Asc);
        assert_eq!(pids(&p, &idx), vec![7, 12]);
    }

    #[test]
    fn toggle_sort_flips_or_switches() {
        let s = (SortColumn::Cpu, SortDir::Desc);
        assert_eq!(
            toggle_sort(s, SortColumn::Cpu),
            (SortColumn::Cpu, SortDir::Asc)
        );
        assert_eq!(
            toggle_sort(s, SortColumn::Name),
            (SortColumn::Name, SortDir::Asc)
        );
        assert_eq!(
            toggle_sort((SortColumn::Name, SortDir::Asc), SortColumn::Memory),
            (SortColumn::Memory, SortDir::Desc)
        );
    }

    #[test]
    fn retain_selection_rules() {
        let p = sample();
        let all = visible_indices(&p, "", SortColumn::Pid, SortDir::Asc);
        let key = p[0].key(); // Safari, pid 10
        assert_eq!(retain_selection(Some(key), &p, &all), Some(key));
        // Hidden by the filter.
        let filtered = visible_indices(&p, "finder", SortColumn::Pid, SortDir::Asc);
        assert_eq!(retain_selection(Some(key), &p, &filtered), None);
        // Same PID, different start time = PID reused by another process.
        let reused = ProcessKey {
            pid: 10,
            start_time: 1,
        };
        assert_eq!(retain_selection(Some(reused), &p, &all), None);
        assert_eq!(retain_selection(None, &p, &all), None);
    }

    #[test]
    fn selection_cleared_when_process_exits_or_is_filtered() {
        let mut snap = Snapshot {
            processes: sample(),
            ..Default::default()
        };
        let key = snap.processes[0].key();
        let mut state = ProcessesState {
            selected: Some(key),
            ..Default::default()
        };
        state.on_new_snapshot(&snap);
        assert_eq!(state.selected, Some(key));

        state.query = "finder".into();
        state.dirty = true;
        state.refresh(&snap.processes);
        assert_eq!(state.selected, None);

        state.query.clear();
        state.selected = Some(key);
        snap.processes.retain(|p| p.key() != key);
        state.on_new_snapshot(&snap);
        assert_eq!(state.selected, None);
    }

    #[test]
    fn menu_target_cleared_when_process_exits() {
        let mut snap = Snapshot {
            processes: sample(),
            ..Default::default()
        };
        let mut state = ProcessesState {
            menu_target: Some(MenuTarget::of(&snap.processes[1])),
            ..Default::default()
        };
        state.on_new_snapshot(&snap);
        assert!(state.menu_target.is_some());
        snap.processes.remove(1);
        state.on_new_snapshot(&snap);
        assert!(state.menu_target.is_none());
    }

    // --- Headless UI tests ---------------------------------------------------

    struct Harness {
        ctx: egui::Context,
        state: ProcessesState,
        snap: Snapshot,
    }

    impl Harness {
        fn new() -> Self {
            let snap = Snapshot {
                processes: sample(),
                interval_secs: 1.0,
                ..Default::default()
            };
            let mut h = Self {
                ctx: egui::Context::default(),
                state: ProcessesState::default(),
                snap,
            };
            h.state.on_new_snapshot(&h.snap);
            h.frame(vec![]);
            h.frame(vec![]);
            h
        }

        fn frame(&mut self, events: Vec<Event>) -> Option<ProcAction> {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1000.0, 600.0))),
                events,
                ..Default::default()
            };
            let mut action = None;
            let (state, snap) = (&mut self.state, &self.snap);
            let mut out = self.ctx.run_ui(raw, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    if let Some(a) = show_processes_tab(ui, state, Some(snap), false) {
                        action = Some(a);
                    }
                });
            });
            out.textures_delta.clear();
            action
        }

        fn click(&mut self, pos: Pos2, button: PointerButton) {
            self.frame(vec![Event::PointerMoved(pos)]);
            let ev = |pressed| Event::PointerButton {
                pos,
                button,
                pressed,
                modifiers: Modifiers::NONE,
            };
            self.frame(vec![ev(true)]);
            self.frame(vec![ev(false)]);
            self.frame(vec![]);
        }

        fn key(&mut self, key: Key, modifiers: Modifiers) -> Option<ProcAction> {
            self.frame(vec![Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers,
            }])
        }

        fn name_rect(&self, pid: u32) -> Rect {
            self.state
                .name_rects
                .iter()
                .find(|(k, _)| k.pid == pid)
                .map(|(_, r)| *r)
                .expect("row drawn")
        }
    }

    #[test]
    fn clicking_on_cell_text_selects_row() {
        let mut h = Harness::new();
        let rect = h.name_rect(10);
        h.click(rect.center(), PointerButton::Primary);
        assert_eq!(h.state.selected.map(|k| k.pid), Some(10));

        let rect = h.name_rect(33);
        h.click(rect.center(), PointerButton::Secondary);
        assert_eq!(h.state.selected.map(|k| k.pid), Some(33));
        assert_eq!(h.state.menu_target.as_ref().map(|t| t.key.pid), Some(33));
    }

    #[test]
    fn context_menu_keeps_its_process_after_resort() {
        let mut h = Harness::new();
        // CPU desc: rows are 2, 4, 10, 33. Right-click row 0 (pid 2).
        let rect = h.name_rect(2);
        h.click(rect.center(), PointerButton::Secondary);
        assert_eq!(h.state.menu_target.as_ref().map(|t| t.key.pid), Some(2));
        // Re-sort so a different process occupies row 0 while the menu is open.
        h.state.sort = (SortColumn::Pid, SortDir::Desc);
        h.state.dirty = true;
        h.frame(vec![]);
        assert_eq!(h.name_rect(33).center().y, rect.center().y);
        assert_eq!(h.state.menu_target.as_ref().map(|t| t.key.pid), Some(2));
        // The process exits: the menu target goes away and the menu closes.
        h.snap.processes.retain(|p| p.pid != 2);
        h.state.on_new_snapshot(&h.snap);
        h.frame(vec![]);
        h.frame(vec![]);
        assert!(h.state.menu_target.is_none());
    }

    #[test]
    fn delete_shortcuts() {
        let mut h = Harness::new();
        let rect = h.name_rect(10);
        h.click(rect.center(), PointerButton::Primary);
        assert_eq!(h.key(Key::Backspace, Modifiers::NONE), None);
        let a = h.key(Key::Backspace, Modifiers::COMMAND);
        assert!(matches!(a, Some(ProcAction::EndTask { key, .. }) if key.pid == 10));
        let a = h.key(Key::Delete, Modifiers::NONE);
        assert!(matches!(a, Some(ProcAction::EndTask { key, .. }) if key.pid == 10));
    }

    #[test]
    fn escape_clears_search_and_does_not_end_task() {
        let mut h = Harness::new();
        let rect = h.name_rect(10);
        h.click(rect.center(), PointerButton::Primary);
        h.state.query = "saf".into();
        h.state.dirty = true;
        h.key(Key::F, Modifiers::COMMAND); // focus search
        h.frame(vec![]);
        assert!(h.ctx.text_edit_focused());
        let a = h.key(Key::Escape, Modifiers::NONE);
        assert_eq!(a, None);
        assert!(h.state.query.is_empty());
        assert!(!h.ctx.text_edit_focused());
        // Typing-style Backspace after leaving the box never kills.
        assert_eq!(h.key(Key::Backspace, Modifiers::NONE), None);
        assert_eq!(h.state.selected.map(|k| k.pid), Some(10));
    }

    // ---- Graph drawing ----

    fn rect() -> Rect {
        Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(100.0, 50.0))
    }

    #[test]
    fn points_are_right_aligned_and_scaled() {
        let pts = series_points([0.0, 50.0, 100.0].into_iter(), 11, rect(), 100.0);
        assert_eq!(pts.len(), 3);
        // Newest sample at the right edge, one step = 10 px.
        assert_eq!(pts[2], Pos2::new(100.0, 0.0));
        assert_eq!(pts[1], Pos2::new(90.0, 25.0));
        assert_eq!(pts[0], Pos2::new(80.0, 50.0));
    }

    #[test]
    fn points_clamp_and_handle_empty() {
        assert!(series_points(std::iter::empty::<f32>(), 10, rect(), 1.0).is_empty());
        let pts = series_points([200.0, -5.0].into_iter(), 2, rect(), 100.0);
        assert_eq!(pts[0].y, 0.0);
        assert_eq!(pts[1].y, 50.0);
        // Zero max does not divide by zero.
        let pts = series_points([0.0].into_iter(), 2, rect(), 0.0);
        assert_eq!(pts[0], Pos2::new(100.0, 50.0));
    }

    #[test]
    fn nice_ceiling_steps() {
        assert_eq!(nice_ceiling(0.0, 0.0), 1.0);
        assert_eq!(nice_ceiling(1.0, 0.0), 1.0);
        assert_eq!(nice_ceiling(1.3, 0.0), 2.0);
        assert_eq!(nice_ceiling(3.0, 0.0), 5.0);
        assert_eq!(nice_ceiling(7.0, 0.0), 10.0);
        assert_eq!(nice_ceiling(1000.0, 0.0), 1000.0);
        assert_eq!(nice_ceiling(1001.0, 0.0), 2000.0);
        assert_eq!(nice_ceiling(10.0, 1024.0), 2000.0);
    }

    #[test]
    fn nice_bytes_ceiling_uses_binary_units() {
        assert_eq!(nice_bytes_ceiling(0.0), 1024.0);
        assert_eq!(nice_bytes_ceiling(1500.0), 2048.0);
        assert_eq!(
            nice_bytes_ceiling(3.0 * 1024.0 * 1024.0),
            5.0 * 1024.0 * 1024.0
        );
        assert_eq!(nice_bytes_ceiling(600.0 * 1024.0), 1000.0 * 1024.0);
    }

    // ---- History ----

    #[test]
    fn ring_buffer_drops_oldest() {
        let mut rb = RingBuffer::new(3);
        assert!(rb.is_empty());
        assert_eq!(rb.latest(), None);
        for v in 1..=5 {
            rb.push(v);
        }
        assert_eq!(rb.len(), 3);
        assert_eq!(rb.capacity(), 3);
        assert_eq!(rb.iter().collect::<Vec<_>>(), vec![3, 4, 5]);
        assert_eq!(rb.latest(), Some(5));
    }

    #[test]
    fn ring_buffer_max() {
        let mut rb = RingBuffer::new(4);
        assert_eq!(rb.max(), 0.0);
        rb.push(2.0);
        rb.push(7.5);
        rb.push(1.0);
        assert_eq!(rb.max(), 7.5);
    }

    #[test]
    fn history_push_converts_to_rates_and_percent() {
        let mut h = History::new(2);
        let stats = SystemStats {
            cpu_percent: 150.0, // clamped
            memory_used_bytes: 25,
            memory_total_bytes: 100,
            disk_read_bytes: 2048,
            disk_write_bytes: 1024,
            net_rx_bytes: 500,
            net_tx_bytes: 0,
            ..Default::default()
        };
        h.push(&stats, 2.0);
        assert_eq!(h.cpu.latest(), Some(100.0));
        assert_eq!(h.memory.latest(), Some(25.0));
        assert_eq!(h.disk_read.latest(), Some(1024.0));
        assert_eq!(h.disk_write.latest(), Some(512.0));
        assert_eq!(h.net_rx.latest(), Some(250.0));
        assert_eq!(h.net_tx.latest(), Some(0.0));
    }

    #[test]
    fn helpers_handle_zero() {
        assert_eq!(percent(5, 0), 0.0);
        assert_eq!(rate(5, 0.0), 0.0);
        assert_eq!(rate(5, -1.0), 0.0);
    }
}
