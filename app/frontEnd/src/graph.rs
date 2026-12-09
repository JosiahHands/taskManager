//! Hand-drawn line graphs (sparklines and the large Performance graph) using egui's `Painter`.

use crate::history::RingBuffer;
use eframe::egui::{
    self, epaint::Mesh, Color32, CornerRadius, Pos2, Rect, Sense, Stroke, StrokeKind, Vec2,
};

/// One line on a graph.
pub struct Series<'a> {
    pub values: &'a RingBuffer<f32>,
    pub color: Color32,
}

/// Map samples to screen points. The newest sample sits on the right edge and each
/// sample takes `rect.width() / (capacity - 1)`, so a partially filled history grows
/// in from the right like a strip chart. Values are clamped to `0..=max`.
pub fn series_points(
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
pub fn nice_ceiling(v: f32, floor: f32) -> f32 {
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
pub fn nice_bytes_ceiling(v: f32) -> f32 {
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
pub fn sparkline(ui: &mut egui::Ui, size: Vec2, series: &[Series<'_>], max: f32) -> egui::Response {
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
pub fn big_graph(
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
pub fn usage_bar(ui: &mut egui::Ui, size: Vec2, percent: f32, color: Color32) -> egui::Response {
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
