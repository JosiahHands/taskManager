//! Processes tab: sortable, filterable, virtualized process table.

use eframe::egui::{self, Align, Key, Layout, Modifiers, RichText, Sense};
use egui_extras::{Column, TableBuilder};
use shared::{format_bytes, format_duration, format_rate, ProcessInfo, ProcessKey, Snapshot};
use std::cmp::Ordering;

/// Shown for values macOS doesn't expose to an unprivileged app.
pub const MISSING: &str = "—";

pub const END_TASK_HINT: &str =
    "Sends SIGTERM (shortcut: ⌘ Delete, or forward Delete). Most apps exit right away; \
     many Mac apps quit without asking to save unsaved work.";
pub const FORCE_QUIT_HINT: &str =
    "Sends SIGKILL: the process is stopped immediately and cannot clean up or save.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortColumn {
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
    pub const ALL: [SortColumn; 8] = [
        SortColumn::Name,
        SortColumn::Pid,
        SortColumn::User,
        SortColumn::Cpu,
        SortColumn::Memory,
        SortColumn::Disk,
        SortColumn::RunTime,
        SortColumn::Status,
    ];

    pub fn title(self) -> &'static str {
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
    pub fn default_dir(self) -> SortDir {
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
pub enum SortDir {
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
pub fn toggle_sort(current: (SortColumn, SortDir), clicked: SortColumn) -> (SortColumn, SortDir) {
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
pub fn matches_filter(p: &ProcessInfo, query_lower: &str) -> bool {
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
pub fn compare(a: &ProcessInfo, b: &ProcessInfo, col: SortColumn, dir: SortDir) -> Ordering {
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
pub fn visible_indices(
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
pub fn retain_selection(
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
pub enum ProcAction {
    EndTask { key: ProcessKey, name: String },
    ForceQuit { key: ProcessKey, name: String },
    Copy { text: String, what: &'static str },
}

/// The process a context menu was opened for, captured at right-click time.
/// egui keys the popup by row position, so the menu must not read the row's
/// current contents (the table may have been re-sorted since).
#[derive(Debug, Clone, PartialEq)]
pub struct MenuTarget {
    pub key: ProcessKey,
    pub name: String,
    pub exe_path: Option<String>,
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

pub struct ProcessesState {
    pub sort: (SortColumn, SortDir),
    pub query: String,
    /// Selected process. Cleared when it exits or is hidden by the search filter.
    pub selected: Option<ProcessKey>,
    /// Process the open context menu acts on.
    pub menu_target: Option<MenuTarget>,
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
    pub fn on_new_snapshot(&mut self, snapshot: &Snapshot) {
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

/// Draw the tab. `blocked` disables keyboard shortcuts (e.g. while a modal is open).
pub fn ui(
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

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, PointerButton, Pos2, Rect, Vec2};
    use shared::ProcessStatus;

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
                    if let Some(a) = super::ui(ui, state, Some(snap), false) {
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
}
