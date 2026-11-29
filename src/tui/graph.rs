//! The dependency graph pane: layout, edge routing and rendering.

use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::Span,
};

use super::{RunView, TaskRow, TaskState, state_span};

/// Rows a node box occupies, and the pitch between stacked boxes.
pub(super) const NODE_H: usize = 3;
pub(super) const ROW_PITCH: usize = NODE_H + 1;
/// Blank columns between node boxes, where the connectors run.
pub(super) const COL_GAP: usize = 4;
pub(super) const MAX_NAME_W: usize = 28;
/// Width reserved for the status note (`12.3s`, `↻ 1/3`, `skip`).
pub(super) const NOTE_W: usize = 6;

/// Stage layout of the run: a task sits one column right of its deepest
/// dependency, like the stages of a GitHub Actions workflow graph.
pub(super) struct GraphLayout {
    /// Task indices of each column, top to bottom.
    pub(super) cols: Vec<Vec<usize>>,
    /// `(column, row)` of every task.
    pub(super) pos: Vec<(usize, usize)>,
}

pub(super) fn graph_layout(tasks: &[TaskRow]) -> GraphLayout {
    let n = tasks.len();
    let mut depth = vec![0usize; n];
    // Longest path from a root. Plans are acyclic; the pass cap only guards
    // against malformed input.
    for _ in 0..n {
        let mut changed = false;
        for (i, t) in tasks.iter().enumerate() {
            for &d in &t.deps {
                if d != i && depth[i] < depth[d] + 1 {
                    depth[i] = depth[d] + 1;
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }

    let ncols = depth.iter().max().map_or(0, |d| d + 1);
    let mut cols: Vec<Vec<usize>> = vec![Vec::new(); ncols];
    for (i, d) in depth.iter().enumerate() {
        cols[*d].push(i);
    }

    // Order each column by the mean row of its dependencies so connectors
    // cross as little as possible; ties keep plan order.
    let mut row_of: Vec<Option<usize>> = vec![None; n];
    for col in &mut cols {
        let key = |i: usize| -> usize {
            let rows: Vec<usize> = tasks[i].deps.iter().filter_map(|&d| row_of[d]).collect();
            if rows.is_empty() {
                0
            } else {
                rows.iter().sum::<usize>() * 1000 / rows.len()
            }
        };
        col.sort_by_key(|&i| (key(i), i));
        for (r, &i) in col.iter().enumerate() {
            row_of[i] = Some(r);
        }
    }

    let mut pos = vec![(0, 0); n];
    for (c, col) in cols.iter().enumerate() {
        for (r, &i) in col.iter().enumerate() {
            pos[i] = (c, r);
        }
    }
    GraphLayout { cols, pos }
}

/// Selection target after moving `dy` within a column or `dx` between columns.
pub(super) fn graph_move(layout: &GraphLayout, from: usize, dx: isize, dy: isize) -> usize {
    let Some(&(c, r)) = layout.pos.get(from) else {
        return from;
    };
    if dy != 0 {
        let col = &layout.cols[c];
        let r = (r as isize + dy).rem_euclid(col.len() as isize) as usize;
        return col[r];
    }
    let nc = c as isize + dx;
    if nc < 0 || nc as usize >= layout.cols.len() {
        return from;
    }
    let col = &layout.cols[nc as usize];
    col[r.min(col.len() - 1)]
}

pub(super) fn text_width(s: &str) -> usize {
    Span::raw(s).width()
}

/// Truncate `s` to at most `max` columns, ending in `…` when cut.
pub(super) fn fit(s: &str, max: usize) -> String {
    if text_width(s) <= max {
        return s.to_string();
    }
    let mut out = String::new();
    for c in s.chars() {
        let mut next = out.clone();
        next.push(c);
        if text_width(&next) + 1 > max {
            break;
        }
        out = next;
    }
    out.push('…');
    out
}

pub(super) fn graph_node_width(tasks: &[TaskRow]) -> usize {
    let name_w = tasks
        .iter()
        .map(|t| text_width(&t.name))
        .max()
        .unwrap_or(0)
        .min(MAX_NAME_W);
    // border, pad, icon, space, name, space, note, pad, border
    name_w + NOTE_W + 7
}

/// Total size of the drawn graph in cells.
pub(super) fn graph_size(layout: &GraphLayout, node_w: usize) -> (usize, usize) {
    let cols = layout.cols.len();
    let rows = layout.cols.iter().map(Vec::len).max().unwrap_or(0);
    (
        cols * node_w + cols.saturating_sub(1) * COL_GAP,
        (rows * ROW_PITCH).saturating_sub(ROW_PITCH - NODE_H),
    )
}

pub(super) const UP: u8 = 1;
pub(super) const DOWN: u8 = 2;
pub(super) const LEFT: u8 = 4;
pub(super) const RIGHT: u8 = 8;

pub(super) fn connector(mask: u8) -> &'static str {
    match mask {
        0 => " ",
        m if m == UP | DOWN || m == UP || m == DOWN => "│",
        m if m == LEFT | RIGHT || m == LEFT || m == RIGHT => "─",
        m if m == DOWN | RIGHT => "┌",
        m if m == DOWN | LEFT => "┐",
        m if m == UP | RIGHT => "└",
        m if m == UP | LEFT => "┘",
        m if m == UP | DOWN | RIGHT => "├",
        m if m == UP | DOWN | LEFT => "┤",
        m if m == LEFT | RIGHT | DOWN => "┬",
        m if m == LEFT | RIGHT | UP => "┴",
        _ => "┼",
    }
}

/// Draw an orthogonal polyline into the connector canvas.
pub(super) fn draw_path(canvas: &mut [Vec<u8>], points: &[(usize, usize)]) {
    for pair in points.windows(2) {
        let ((x0, y0), (x1, y1)) = (pair[0], pair[1]);
        let (toward, back) = if y0 == y1 {
            if x1 >= x0 {
                (RIGHT, LEFT)
            } else {
                (LEFT, RIGHT)
            }
        } else if y1 > y0 {
            (DOWN, UP)
        } else {
            (UP, DOWN)
        };
        let cells: Vec<(usize, usize)> = if y0 == y1 {
            let (a, b) = (x0.min(x1), x0.max(x1));
            let mut xs: Vec<usize> = (a..=b).collect();
            if x1 < x0 {
                xs.reverse();
            }
            xs.into_iter().map(|x| (x, y0)).collect()
        } else {
            let (a, b) = (y0.min(y1), y0.max(y1));
            let mut ys: Vec<usize> = (a..=b).collect();
            if y1 < y0 {
                ys.reverse();
            }
            ys.into_iter().map(|y| (x0, y)).collect()
        };
        let last = cells.len() - 1;
        for (k, &(x, y)) in cells.iter().enumerate() {
            if k > 0 {
                canvas[y][x] |= back;
            }
            if k < last {
                canvas[y][x] |= toward;
            }
        }
    }
}

/// Short status note shown at the right of a node.
pub(super) fn node_note(t: &TaskRow) -> String {
    match &t.state {
        TaskState::Pending => String::new(),
        TaskState::Running => t
            .started
            .map(|s| format!("{:.1}s", s.elapsed().as_secs_f64()))
            .unwrap_or_default(),
        TaskState::Retrying(a, m) => format!("↻ {}/{}", a, m),
        TaskState::Succeeded(d) => format!("{:.1}s", d.as_secs_f64()),
        TaskState::Skipped(_) => "skip".into(),
        TaskState::Failed(_) => "fail".into(),
        TaskState::Cancelled(_) => "cancel".into(),
    }
}

pub(super) fn node_color(state: &TaskState) -> Color {
    match state {
        TaskState::Pending | TaskState::Skipped(_) => Color::DarkGray,
        TaskState::Running => Color::Cyan,
        TaskState::Retrying(..) | TaskState::Cancelled(_) => Color::Yellow,
        TaskState::Succeeded(_) => Color::Green,
        TaskState::Failed(_) => Color::Red,
    }
}

/// Write `text` at graph cell `(x, y)`, shifted by the scroll `offset` and
/// clipped to `area`.
pub(super) fn put(
    buf: &mut Buffer,
    area: Rect,
    offset: (usize, usize),
    x: usize,
    y: usize,
    text: &str,
    style: Style,
) {
    if y < offset.1 || y - offset.1 >= area.height as usize || x < offset.0 {
        return;
    }
    let sx = x - offset.0;
    if sx >= area.width as usize {
        return;
    }
    let room = area.width as usize - sx;
    buf.set_string(
        area.x + sx as u16,
        area.y + (y - offset.1) as u16,
        fit(text, room),
        style,
    );
}

pub(super) fn render_graph(
    buf: &mut Buffer,
    area: Rect,
    run: &RunView,
    layout: &GraphLayout,
    tick: usize,
) {
    if area.width == 0 || area.height == 0 || run.tasks.is_empty() {
        return;
    }
    let node_w = graph_node_width(&run.tasks);
    let pitch = node_w + COL_GAP;
    let (total_w, total_h) = graph_size(layout, node_w);
    let selected = run.selected.min(run.tasks.len() - 1);

    // Keep the selected node centred when the graph is larger than the pane.
    let (sc, sr) = layout.pos[selected];
    let scroll = |sel: usize, size: usize, view: usize, total: usize| {
        if total <= view {
            0
        } else {
            (sel + size / 2).saturating_sub(view / 2).min(total - view)
        }
    };
    let offset = (
        scroll(sc * pitch, node_w, area.width as usize, total_w),
        scroll(sr * ROW_PITCH, NODE_H, area.height as usize, total_h),
    );

    // Connectors first, so boxes drawn afterwards cover the ends that tuck
    // under their borders. An edge to the next column runs straight to a
    // trunk in the gap before the dependent; edges into the same task share
    // that trunk. An edge spanning more columns drops into the blank row
    // below its source and travels there, so it never passes through a box.
    let mut canvas = vec![vec![0u8; total_w]; total_h];
    let mid = |row: usize| row * ROW_PITCH + 1;
    for (i, t) in run.tasks.iter().enumerate() {
        let (c, r) = layout.pos[i];
        let (x_in, y_in) = (c * pitch, mid(r));
        if x_in < 2 {
            continue;
        }
        let trunk = x_in - 2;
        for &d in &t.deps {
            let (dc, dr) = layout.pos[d];
            let (x_out, y_out) = (dc * pitch + node_w, mid(dr));
            if dc >= c || x_out > trunk {
                continue;
            }
            let mut path = vec![(x_out - 1, y_out)];
            if dc + 1 < c {
                let lane = y_out + 2;
                path.extend([(x_out, y_out), (x_out, lane), (trunk, lane)]);
            } else {
                path.push((trunk, y_out));
            }
            path.extend([(trunk, y_in), (x_in, y_in)]);
            draw_path(&mut canvas, &path);
        }
    }
    let wire = Style::default().fg(Color::DarkGray);
    for (y, row) in canvas.iter().enumerate() {
        for (x, &mask) in row.iter().enumerate() {
            if mask != 0 {
                put(buf, area, offset, x, y, connector(mask), wire);
            }
        }
    }

    let name_w = node_w - NOTE_W - 7;
    for (i, t) in run.tasks.iter().enumerate() {
        let (c, r) = layout.pos[i];
        let (x, y) = (c * pitch, r * ROW_PITCH);
        let is_selected = i == selected;
        let color = node_color(&t.state);
        let mut edge = Style::default().fg(color);
        if is_selected {
            edge = edge.add_modifier(Modifier::BOLD);
        }
        let (tl, tr, bl, br, h, v) = if is_selected {
            ("┏", "┓", "┗", "┛", "━", "┃")
        } else {
            ("┌", "┐", "└", "┘", "─", "│")
        };
        let bar = h.repeat(node_w - 2);
        put(buf, area, offset, x, y, &format!("{tl}{bar}{tr}"), edge);
        put(buf, area, offset, x, y + 1, v, edge);
        put(buf, area, offset, x + node_w - 1, y + 1, v, edge);
        put(buf, area, offset, x, y + 2, &format!("{bl}{bar}{br}"), edge);

        let icon = state_span(&t.state, tick);
        let name = fit(&t.name, name_w);
        let pad = name_w - text_width(&name);
        let note = node_note(t);
        let note_pad = NOTE_W - text_width(&fit(&note, NOTE_W));
        let mut name_style = Style::default();
        if is_selected {
            name_style = name_style.add_modifier(Modifier::BOLD);
        }
        let inner = format!(
            " {} {}{} {}{} ",
            icon.content,
            name,
            " ".repeat(pad),
            " ".repeat(note_pad),
            fit(&note, NOTE_W)
        );
        put(buf, area, offset, x + 1, y + 1, &inner, name_style);
        // Re-paint the icon and note in their state colors.
        put(buf, area, offset, x + 2, y + 1, &icon.content, icon.style);
        let note_x = x + node_w - 2 - NOTE_W;
        put(
            buf,
            area,
            offset,
            note_x,
            y + 1,
            &format!("{}{}", " ".repeat(note_pad), fit(&note, NOTE_W)),
            Style::default().fg(Color::DarkGray),
        );
    }
}
