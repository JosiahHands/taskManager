//! Processes tab: sortable, filterable, virtualized process table.

use eframe::egui::{self, Align, Key, Layout, Modifiers, RichText, Sense};
use egui_extras::{Column, TableBuilder};
use shared::{format_bytes, format_duration, format_rate, ProcessInfo, Snapshot};
use std::cmp::Ordering;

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

fn compare(a: &ProcessInfo, b: &ProcessInfo, col: SortColumn) -> Ordering {
    match col {
        SortColumn::Name => a
            .name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.name.cmp(&b.name)),
        SortColumn::Pid => a.pid.cmp(&b.pid),
        SortColumn::User => a.user.cmp(&b.user),
        SortColumn::Cpu => a.cpu_percent.total_cmp(&b.cpu_percent),
        SortColumn::Memory => a.memory_bytes.cmp(&b.memory_bytes),
        SortColumn::Disk => disk_total(a).cmp(&disk_total(b)),
        SortColumn::RunTime => a.run_time_secs.cmp(&b.run_time_secs),
        SortColumn::Status => a.status.cmp(&b.status),
    }
}

fn disk_total(p: &ProcessInfo) -> u64 {
    p.disk_read_bytes.saturating_add(p.disk_write_bytes)
}

/// Indices into `procs` that match `query`, sorted by `col`/`dir`.
/// Ties are broken by PID (ascending) so rows don't jitter between refreshes.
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
            let o = keys[a].cmp(&keys[b]);
            let o = if dir == SortDir::Desc { o.reverse() } else { o };
            o.then_with(|| procs[a].pid.cmp(&procs[b].pid))
        });
    } else {
        idx.sort_by(|&a, &b| {
            let o = compare(&procs[a], &procs[b], col);
            let o = if dir == SortDir::Desc { o.reverse() } else { o };
            o.then_with(|| procs[a].pid.cmp(&procs[b].pid))
        });
    }
    idx
}

/// What the user asked the Processes tab to do; executed by the app.
#[derive(Debug, Clone, PartialEq)]
pub enum ProcAction {
    EndTask { pid: u32, name: String },
    ForceQuit { pid: u32, name: String },
    Copy { text: String, what: &'static str },
}

pub struct ProcessesState {
    pub sort: (SortColumn, SortDir),
    pub query: String,
    /// Selected process, tracked by PID so it survives re-sorting and refreshes.
    pub selected: Option<u32>,
    /// Cached result of `visible_indices` for the current snapshot.
    visible: Vec<usize>,
    dirty: bool,
}

impl Default for ProcessesState {
    fn default() -> Self {
        Self {
            sort: (SortColumn::Cpu, SortDir::Desc),
            query: String::new(),
            selected: None,
            visible: Vec::new(),
            dirty: true,
        }
    }
}

impl ProcessesState {
    /// Call when a new snapshot arrives.
    pub fn on_new_snapshot(&mut self, snapshot: &Snapshot) {
        self.dirty = true;
        if let Some(pid) = self.selected {
            if !snapshot.processes.iter().any(|p| p.pid == pid) {
                self.selected = None;
            }
        }
    }

    fn refresh(&mut self, procs: &[ProcessInfo]) {
        if self.dirty {
            self.visible = visible_indices(procs, &self.query, self.sort.0, self.sort.1);
            self.dirty = false;
        }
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
    let selected_proc = state
        .selected
        .and_then(|pid| procs.iter().find(|p| p.pid == pid));

    // --- Toolbar -------------------------------------------------------------
    ui.horizontal(|ui| {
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
        if search.has_focus() && ui.input(|i| i.key_pressed(Key::Escape)) {
            state.query.clear();
            state.dirty = true;
            search.surrender_focus();
        }
        if !state.query.is_empty() && ui.small_button("✕").on_hover_text("Clear search").clicked()
        {
            state.query.clear();
            state.dirty = true;
        }

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let enabled = selected_proc.is_some();
            let force = ui
                .add_enabled(enabled, egui::Button::new("Force quit…"))
                .on_hover_text("Terminate immediately (SIGKILL)");
            let end = ui
                .add_enabled(enabled, egui::Button::new("End task"))
                .on_hover_text("Ask the process to quit (SIGTERM) — Delete key");
            if let Some(p) = selected_proc {
                if end.clicked() {
                    action = Some(ProcAction::EndTask {
                        pid: p.pid,
                        name: p.name.clone(),
                    });
                }
                if force.clicked() {
                    action = Some(ProcAction::ForceQuit {
                        pid: p.pid,
                        name: p.name.clone(),
                    });
                }
                ui.label(
                    RichText::new(format!("{} ({})", p.name, p.pid))
                        .color(ui.visuals().weak_text_color()),
                );
            }
        });
    });

    // Delete / ⌫ ends the selected task (unless typing in the search box).
    if !blocked && !ui.ctx().text_edit_focused() {
        if let Some(p) = selected_proc {
            if ui.input(|i| i.key_pressed(Key::Delete) || i.key_pressed(Key::Backspace)) {
                action = Some(ProcAction::EndTask {
                    pid: p.pid,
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

    state.refresh(procs);

    // --- Table ---------------------------------------------------------------
    let interval = snap.interval_secs;
    let row_height = ui.text_style_height(&egui::TextStyle::Body) + 4.0;
    let mut clicked_sort = None;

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
            let visible = &state.visible;
            let selected = &mut state.selected;
            body.rows(row_height, visible.len(), |mut row| {
                let p = &procs[visible[row.index()]];
                row.set_selected(*selected == Some(p.pid));

                row.col(|ui| {
                    ui.label(&p.name);
                });
                right(&mut row, p.pid.to_string());
                row.col(|ui| {
                    ui.label(p.user.as_deref().unwrap_or("—"));
                });
                right(&mut row, format!("{:.1}", p.cpu_percent));
                right(&mut row, format_bytes(p.memory_bytes));
                right(&mut row, format_rate(disk_total(p), interval));
                right(&mut row, format_duration(p.run_time_secs));
                row.col(|ui| {
                    ui.label(&p.status);
                });

                let resp = row.response();
                if resp.clicked() || resp.secondary_clicked() {
                    *selected = Some(p.pid);
                }
                resp.context_menu(|ui| {
                    ui.label(RichText::new(format!("{} ({})", p.name, p.pid)).strong());
                    ui.separator();
                    if ui.button("End task").clicked() {
                        action = Some(ProcAction::EndTask {
                            pid: p.pid,
                            name: p.name.clone(),
                        });
                        ui.close();
                    }
                    if ui.button("Force quit…").clicked() {
                        action = Some(ProcAction::ForceQuit {
                            pid: p.pid,
                            name: p.name.clone(),
                        });
                        ui.close();
                    }
                    ui.separator();
                    if ui.button("Copy PID").clicked() {
                        action = Some(ProcAction::Copy {
                            text: p.pid.to_string(),
                            what: "PID",
                        });
                        ui.close();
                    }
                    let path_btn =
                        ui.add_enabled(p.exe_path.is_some(), egui::Button::new("Copy path"));
                    if path_btn.clicked() {
                        if let Some(path) = &p.exe_path {
                            action = Some(ProcAction::Copy {
                                text: path.clone(),
                                what: "path",
                            });
                        }
                        ui.close();
                    }
                });
            });
        });

    if let Some(col) = clicked_sort {
        state.sort = toggle_sort(state.sort, col);
        state.dirty = true;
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

    fn proc(pid: u32, name: &str, cpu: f32, mem: u64) -> ProcessInfo {
        ProcessInfo {
            pid,
            parent_pid: None,
            name: name.into(),
            user: None,
            cpu_percent: cpu,
            memory_bytes: mem,
            disk_read_bytes: 0,
            disk_write_bytes: 0,
            run_time_secs: 0,
            status: "Run".into(),
            exe_path: None,
        }
    }

    fn sample() -> Vec<ProcessInfo> {
        vec![
            proc(10, "Safari", 5.0, 300),
            proc(2, "kernel_task", 12.0, 100),
            proc(33, "safariBookmarks", 0.5, 50),
            proc(4, "Finder", 12.0, 200),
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
        let p = vec![proc(7, "app2", 0.0, 0), proc(12, "x", 0.0, 0)];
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
    fn selection_cleared_when_process_exits() {
        let mut state = ProcessesState {
            selected: Some(10),
            ..Default::default()
        };
        let mut snap = Snapshot {
            processes: sample(),
            ..Default::default()
        };
        state.on_new_snapshot(&snap);
        assert_eq!(state.selected, Some(10));
        snap.processes.retain(|p| p.pid != 10);
        state.on_new_snapshot(&snap);
        assert_eq!(state.selected, None);
    }
}
