//! Performance tab: resource list with sparklines on the left, detail graph on the right.

use crate::graph::{self, nice_bytes_ceiling, Series};
use crate::history::{percent, History, HISTORY_LEN};
use eframe::egui::{self, Color32, CornerRadius, RichText, Sense, Stroke, StrokeKind, Vec2};
use shared::{format_bytes, format_duration, format_rate, Snapshot};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Resource {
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
pub struct PerformanceState {
    pub selected: Resource,
}

pub fn ui(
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
    graph::sparkline(&mut child, Vec2::new(64.0, 42.0), &series, max);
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
    graph::big_graph(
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

fn max_of(bufs: &[&crate::history::RingBuffer<f32>]) -> u64 {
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
                    graph::usage_bar(ui, Vec2::new(90.0, 10.0), *pct, color);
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
