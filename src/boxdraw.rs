//! Procedural pixel-exact rasterizer for Unicode Box Drawing (`U+2500..=U+257F`),
//! Block Elements (`U+2580..=U+259F`), and Powerline triangles (`U+E0B0..=U+E0B3`).
//!
//! Rasterizing these characters to exact `(cell_w, cell_h)` bounds guarantees seamless,
//! gap-free borders vertically and horizontally regardless of font metrics or `line_height`.

#[derive(Clone, Copy, PartialEq, Eq)]
enum Line {
    None,
    Light,
    Heavy,
    Double,
}

/// Returns `true` if `ch` is handled by the procedural box-drawing / block / Powerline rasterizer.
pub fn is_box_drawing(ch: char) -> bool {
    matches!(ch, '\u{2500}'..='\u{259F}' | '\u{E0B0}'..='\u{E0B3}')
}

/// Rasterize `ch` into an RGBA8 buffer `(width = cell_w, height = cell_h)` filled with
/// white `(255, 255, 255, alpha)` pixels, ready for upload into the monochrome glyph atlas.
pub fn rasterize(ch: char, cell_w: u32, cell_h: u32) -> Option<Vec<u8>> {
    if cell_w == 0 || cell_h == 0 || !is_box_drawing(ch) {
        return None;
    }

    let mut mask = Canvas::new(cell_w, cell_h);

    match ch {
        '\u{2500}'..='\u{257F}' => {
            if !draw_box_char(&mut mask, ch) {
                return None;
            }
        }
        '\u{2580}'..='\u{259F}' => draw_block_char(&mut mask, ch),
        '\u{E0B0}'..='\u{E0B3}' => draw_powerline_char(&mut mask, ch),
        _ => return None,
    }

    let mut rgba = Vec::with_capacity((cell_w * cell_h * 4) as usize);
    for a in mask.alpha {
        rgba.extend_from_slice(&[255, 255, 255, a]);
    }
    Some(rgba)
}

struct Canvas {
    w: u32,
    h: u32,
    alpha: Vec<u8>,
}

impl Canvas {
    fn new(w: u32, h: u32) -> Self {
        Self {
            w,
            h,
            alpha: vec![0u8; (w * h) as usize],
        }
    }

    fn set_max(&mut self, x: i32, y: i32, a: u8) {
        if x < 0 || y < 0 || x >= self.w as i32 || y >= self.h as i32 {
            return;
        }
        let idx = (y as u32 * self.w + x as u32) as usize;
        if a > self.alpha[idx] {
            self.alpha[idx] = a;
        }
    }

    fn fill_rect(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, a: u8) {
        let sx = x0.max(0);
        let sy = y0.max(0);
        let ex = x1.min(self.w as i32);
        let ey = y1.min(self.h as i32);
        for y in sy..ey {
            for x in sx..ex {
                self.set_max(x, y, a);
            }
        }
    }

    fn fill_frac_rect(&mut self, fx0: f32, fy0: f32, fx1: f32, fy1: f32, a: u8) {
        let x0 = (fx0 * self.w as f32).round() as i32;
        let y0 = (fy0 * self.h as f32).round() as i32;
        let x1 = (fx1 * self.w as f32).round() as i32;
        let y1 = (fy1 * self.h as f32).round() as i32;
        self.fill_rect(x0, y0, x1, y1, a);
    }

    /// Anti-aliased line segment from `(x0, y0)` to `(x1, y1)` with pixel stroke `thickness`.
    fn draw_aa_segment(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, thickness: f32) {
        let dx = x1 - x0;
        let dy = y1 - y0;
        let len_sq = dx * dx + dy * dy;
        if len_sq < 1e-6 {
            return;
        }
        let half = thickness * 0.5;
        for y in 0..self.h as i32 {
            let py = y as f32 + 0.5;
            for x in 0..self.w as i32 {
                let px = x as f32 + 0.5;
                let t = (((px - x0) * dx + (py - y0) * dy) / len_sq).clamp(0.0, 1.0);
                let cx = x0 + t * dx;
                let cy = y0 + t * dy;
                let dist = ((px - cx).powi(2) + (py - cy).powi(2)).sqrt();
                let cov = (half + 0.5 - dist).clamp(0.0, 1.0);
                if cov > 0.0 {
                    self.set_max(x, y, (cov * 255.0).round() as u8);
                }
            }
        }
    }
}

struct Metrics {
    w: i32,
    h: i32,
    light: i32,
    heavy: i32,
    /// Top/left coordinate of the centered light stroke.
    cx: i32,
    cy: i32,
    /// Double-line pair offsets (first and second line start coords).
    dx1: i32,
    dx2: i32,
    dy1: i32,
    dy2: i32,
}

impl Metrics {
    fn for_cell(w: u32, h: u32) -> Self {
        let w = w as i32;
        let h = h as i32;
        let light = ((w as f32) / 9.0).round().max(1.0) as i32;
        let heavy = (light * 2).min((w / 2).max(1));
        let cx = (w - light) / 2;
        let cy = (h - light) / 2;
        let gap = light.max(1);
        let double_span = light * 2 + gap;
        let dx1 = (w - double_span) / 2;
        let dx2 = dx1 + light + gap;
        let dy1 = (h - double_span) / 2;
        let dy2 = dy1 + light + gap;
        Self {
            w,
            h,
            light,
            heavy,
            cx,
            cy,
            dx1,
            dx2,
            dy1,
            dy2,
        }
    }

    fn heavy_x(&self) -> i32 {
        (self.w - self.heavy) / 2
    }

    fn heavy_y(&self) -> i32 {
        (self.h - self.heavy) / 2
    }
}

fn draw_box_char(c: &mut Canvas, ch: char) -> bool {
    let m = Metrics::for_cell(c.w, c.h);

    // Special box characters: dashed, rounded arcs, diagonals.
    match ch {
        // Dashed horizontals / verticals
        '┄' => return draw_h_dash(c, &m, 3, false),
        '┅' => return draw_h_dash(c, &m, 3, true),
        '┆' => return draw_v_dash(c, &m, 3, false),
        '┇' => return draw_v_dash(c, &m, 3, true),
        '┈' => return draw_h_dash(c, &m, 4, false),
        '┉' => return draw_h_dash(c, &m, 4, true),
        '┊' => return draw_v_dash(c, &m, 4, false),
        '┋' => return draw_v_dash(c, &m, 4, true),
        '╌' => return draw_h_dash(c, &m, 2, false),
        '╍' => return draw_h_dash(c, &m, 2, true),
        '╎' => return draw_v_dash(c, &m, 2, false),
        '╏' => return draw_v_dash(c, &m, 2, true),
        // Rounded corners
        '╭' => return draw_arc_corner(c, &m, true, true),
        '╮' => return draw_arc_corner(c, &m, false, true),
        '╯' => return draw_arc_corner(c, &m, false, false),
        '╰' => return draw_arc_corner(c, &m, true, false),
        // Diagonals
        '╱' => {
            c.draw_aa_segment(0.0, m.h as f32, m.w as f32, 0.0, m.light as f32);
            return true;
        }
        '╲' => {
            c.draw_aa_segment(0.0, 0.0, m.w as f32, m.h as f32, m.light as f32);
            return true;
        }
        '╳' => {
            c.draw_aa_segment(0.0, m.h as f32, m.w as f32, 0.0, m.light as f32);
            c.draw_aa_segment(0.0, 0.0, m.w as f32, m.h as f32, m.light as f32);
            return true;
        }
        _ => {}
    }

    let Some((left, right, up, down)) = box_arms(ch) else {
        return false;
    };

    draw_arms(c, &m, left, right, up, down);
    true
}

fn draw_h_dash(c: &mut Canvas, m: &Metrics, dashes: i32, heavy: bool) -> bool {
    let thick = if heavy { m.heavy } else { m.light };
    let y0 = if heavy { m.heavy_y() } else { m.cy };
    let slots = dashes * 2;
    for i in 0..dashes {
        let x0 = (i * 2 * m.w) / slots;
        let x1 = ((i * 2 + 1) * m.w + slots - 1) / slots;
        c.fill_rect(x0, y0, x1.max(x0 + 1), y0 + thick, 255);
    }
    true
}

fn draw_v_dash(c: &mut Canvas, m: &Metrics, dashes: i32, heavy: bool) -> bool {
    let thick = if heavy { m.heavy } else { m.light };
    let x0 = if heavy { m.heavy_x() } else { m.cx };
    let slots = dashes * 2;
    for i in 0..dashes {
        let y0 = (i * 2 * m.h) / slots;
        let y1 = ((i * 2 + 1) * m.h + slots - 1) / slots;
        c.fill_rect(x0, y0, x0 + thick, y1.max(y0 + 1), 255);
    }
    true
}

/// Draw a seamless rounded corner (`╭ ╮ ╯ ╰`) whose straight tails match `cx` and `cy`
/// at the cell edges so adjacent `─` and `│` connect without any step.
fn draw_arc_corner(c: &mut Canvas, m: &Metrics, go_right: bool, go_down: bool) -> bool {
    let cx = m.cx as f32 + m.light as f32 * 0.5;
    let cy = m.cy as f32 + m.light as f32 * 0.5;
    let r = (cx.min(m.w as f32 - cx))
        .min(cy.min(m.h as f32 - cy))
        .max(1.5);
    let half = m.light as f32 * 0.5;

    // Arc center sits diagonally inward from (cx, cy) by radius r.
    let acx = if go_right { cx + r } else { cx - r };
    let acy = if go_down { cy + r } else { cy - r };

    // Straight tails from arc tangent point to the cell border.
    if go_right {
        c.fill_rect(acx.floor() as i32, m.cy, m.w, m.cy + m.light, 255);
    } else {
        c.fill_rect(0, m.cy, acx.ceil() as i32, m.cy + m.light, 255);
    }
    if go_down {
        c.fill_rect(m.cx, acy.floor() as i32, m.cx + m.light, m.h, 255);
    } else {
        c.fill_rect(m.cx, 0, m.cx + m.light, acy.ceil() as i32, 255);
    }

    // Quarter-circle arc via exact SDF distance.
    for y in 0..m.h {
        let py = y as f32 + 0.5;
        let in_y = if go_down {
            py <= acy + 0.5
        } else {
            py >= acy - 0.5
        };
        if !in_y {
            continue;
        }
        for x in 0..m.w {
            let px = x as f32 + 0.5;
            let in_x = if go_right {
                px <= acx + 0.5
            } else {
                px >= acx - 0.5
            };
            if !in_x {
                continue;
            }
            let dist = (((px - acx).powi(2) + (py - acy).powi(2)).sqrt() - r).abs();
            let cov = (half + 0.5 - dist).clamp(0.0, 1.0);
            if cov > 0.0 {
                c.set_max(x, y, (cov * 255.0).round() as u8);
            }
        }
    }
    true
}

fn draw_arms(c: &mut Canvas, m: &Metrics, left: Line, right: Line, up: Line, down: Line) {
    // Center bounding box across all active arms so corners and T-junctions join cleanly.
    let v_span = |line: Line| -> Option<(i32, i32)> {
        match line {
            Line::None => None,
            Line::Light => Some((m.cx, m.cx + m.light)),
            Line::Heavy => Some((m.heavy_x(), m.heavy_x() + m.heavy)),
            Line::Double => Some((m.dx1, m.dx2 + m.light)),
        }
    };
    let h_span = |line: Line| -> Option<(i32, i32)> {
        match line {
            Line::None => None,
            Line::Light => Some((m.cy, m.cy + m.light)),
            Line::Heavy => Some((m.heavy_y(), m.heavy_y() + m.heavy)),
            Line::Double => Some((m.dy1, m.dy2 + m.light)),
        }
    };

    let (vx0, vx1) = merge_spans(v_span(up), v_span(down)).unwrap_or((m.cx, m.cx + m.light));
    let (hy0, hy1) = merge_spans(h_span(left), h_span(right)).unwrap_or((m.cy, m.cy + m.light));

    // Horizontal arms
    match left {
        Line::None => {}
        Line::Light => c.fill_rect(0, m.cy, vx1, m.cy + m.light, 255),
        Line::Heavy => c.fill_rect(0, m.heavy_y(), vx1, m.heavy_y() + m.heavy, 255),
        Line::Double => {
            let top_end = if up == Line::Double {
                m.dx1 + m.light
            } else if down == Line::Double && up == Line::None {
                m.dx2 + m.light
            } else {
                vx1
            };
            let bot_end = if down == Line::Double {
                m.dx1 + m.light
            } else if up == Line::Double && down == Line::None {
                m.dx2 + m.light
            } else {
                vx1
            };
            c.fill_rect(0, m.dy1, top_end, m.dy1 + m.light, 255);
            c.fill_rect(0, m.dy2, bot_end, m.dy2 + m.light, 255);
        }
    }

    match right {
        Line::None => {}
        Line::Light => c.fill_rect(vx0, m.cy, m.w, m.cy + m.light, 255),
        Line::Heavy => c.fill_rect(vx0, m.heavy_y(), m.w, m.heavy_y() + m.heavy, 255),
        Line::Double => {
            let top_start = if up == Line::Double {
                m.dx2
            } else if down == Line::Double && up == Line::None {
                m.dx1
            } else {
                vx0
            };
            let bot_start = if down == Line::Double {
                m.dx2
            } else if up == Line::Double && down == Line::None {
                m.dx1
            } else {
                vx0
            };
            c.fill_rect(top_start, m.dy1, m.w, m.dy1 + m.light, 255);
            c.fill_rect(bot_start, m.dy2, m.w, m.dy2 + m.light, 255);
        }
    }

    // Vertical arms
    match up {
        Line::None => {}
        Line::Light => c.fill_rect(m.cx, 0, m.cx + m.light, hy1, 255),
        Line::Heavy => c.fill_rect(m.heavy_x(), 0, m.heavy_x() + m.heavy, hy1, 255),
        Line::Double => {
            let left_end = if left == Line::Double {
                m.dy1 + m.light
            } else if right == Line::Double && left == Line::None {
                m.dy2 + m.light
            } else {
                hy1
            };
            let right_end = if right == Line::Double {
                m.dy1 + m.light
            } else if left == Line::Double && right == Line::None {
                m.dy2 + m.light
            } else {
                hy1
            };
            c.fill_rect(m.dx1, 0, m.dx1 + m.light, left_end, 255);
            c.fill_rect(m.dx2, 0, m.dx2 + m.light, right_end, 255);
        }
    }

    match down {
        Line::None => {}
        Line::Light => c.fill_rect(m.cx, hy0, m.cx + m.light, m.h, 255),
        Line::Heavy => c.fill_rect(m.heavy_x(), hy0, m.heavy_x() + m.heavy, m.h, 255),
        Line::Double => {
            let left_start = if left == Line::Double {
                m.dy2
            } else if right == Line::Double && left == Line::None {
                m.dy1
            } else {
                hy0
            };
            let right_start = if right == Line::Double {
                m.dy2
            } else if left == Line::Double && right == Line::None {
                m.dy1
            } else {
                hy0
            };
            c.fill_rect(m.dx1, left_start, m.dx1 + m.light, m.h, 255);
            c.fill_rect(m.dx2, right_start, m.dx2 + m.light, m.h, 255);
        }
    }
}

fn merge_spans(a: Option<(i32, i32)>, b: Option<(i32, i32)>) -> Option<(i32, i32)> {
    match (a, b) {
        (Some((a0, a1)), Some((b0, b1))) => Some((a0.min(b0), a1.max(b1))),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

/// Complete Unicode Box Drawing arm table `(left, right, up, down)`.
fn box_arms(ch: char) -> Option<(Line, Line, Line, Line)> {
    use Line::{Double as D, Heavy as H, Light as L, None as N};
    let arms = match ch {
        '─' => (L, L, N, N),
        '━' => (H, H, N, N),
        '│' => (N, N, L, L),
        '┃' => (N, N, H, H),
        '┌' => (N, L, N, L),
        '┍' => (N, H, N, L),
        '┎' => (N, L, N, H),
        '┏' => (N, H, N, H),
        '┐' => (L, N, N, L),
        '┑' => (H, N, N, L),
        '┒' => (L, N, N, H),
        '┓' => (H, N, N, H),
        '└' => (N, L, L, N),
        '┕' => (N, H, L, N),
        '┖' => (N, L, H, N),
        '┗' => (N, H, H, N),
        '┘' => (L, N, L, N),
        '┙' => (H, N, L, N),
        '┚' => (L, N, H, N),
        '┛' => (H, N, H, N),
        '├' => (N, L, L, L),
        '┝' => (N, H, L, L),
        '┞' => (N, L, H, L),
        '┟' => (N, L, L, H),
        '┠' => (N, L, H, H),
        '┡' => (N, H, H, L),
        '┢' => (N, H, L, H),
        '┣' => (N, H, H, H),
        '┤' => (L, N, L, L),
        '┥' => (H, N, L, L),
        '┦' => (L, N, H, L),
        '┧' => (L, N, L, H),
        '┨' => (L, N, H, H),
        '┩' => (H, N, H, L),
        '┪' => (H, N, L, H),
        '┫' => (H, N, H, H),
        '┬' => (L, L, N, L),
        '┭' => (H, L, N, L),
        '┮' => (L, H, N, L),
        '┯' => (H, H, N, L),
        '┰' => (L, L, N, H),
        '┱' => (H, L, N, H),
        '┲' => (L, H, N, H),
        '┳' => (H, H, N, H),
        '┴' => (L, L, L, N),
        '┵' => (H, L, L, N),
        '┶' => (L, H, L, N),
        '┷' => (H, H, L, N),
        '┸' => (L, L, H, N),
        '┹' => (H, L, H, N),
        '┺' => (L, H, H, N),
        '┻' => (H, H, H, N),
        '┼' => (L, L, L, L),
        '┽' => (H, L, L, L),
        '┾' => (L, H, L, L),
        '┿' => (H, H, L, L),
        '╀' => (L, L, H, L),
        '╁' => (L, L, L, H),
        '╂' => (L, L, H, H),
        '╃' => (H, L, H, L),
        '╄' => (L, H, H, L),
        '╅' => (H, L, L, H),
        '╆' => (L, H, L, H),
        '╇' => (H, H, H, L),
        '╈' => (H, H, L, H),
        '╉' => (H, L, H, H),
        '╊' => (L, H, H, H),
        '╋' => (H, H, H, H),
        // Double and mixed single/double
        '═' => (D, D, N, N),
        '║' => (N, N, D, D),
        '╒' => (N, D, N, L),
        '╓' => (N, L, N, D),
        '╔' => (N, D, N, D),
        '╕' => (D, N, N, L),
        '╖' => (L, N, N, D),
        '╗' => (D, N, N, D),
        '╘' => (N, D, L, N),
        '╙' => (N, L, D, N),
        '╚' => (N, D, D, N),
        '╛' => (D, N, L, N),
        '╜' => (L, N, D, N),
        '╝' => (D, N, D, N),
        '╞' => (N, D, L, L),
        '╟' => (N, L, D, D),
        '╠' => (N, D, D, D),
        '╡' => (D, N, L, L),
        '╢' => (L, N, D, D),
        '╣' => (D, N, D, D),
        '╤' => (D, D, N, L),
        '╥' => (L, L, N, D),
        '╦' => (D, D, N, D),
        '╧' => (D, D, L, N),
        '╨' => (L, L, D, N),
        '╩' => (D, D, D, N),
        '╪' => (D, D, L, L),
        '╫' => (L, L, D, D),
        '╬' => (D, D, D, D),
        // Half-lines and mixed light/heavy straights
        '╴' => (L, N, N, N),
        '╵' => (N, N, L, N),
        '╶' => (N, L, N, N),
        '╷' => (N, N, N, L),
        '╸' => (H, N, N, N),
        '╹' => (N, N, H, N),
        '╺' => (N, H, N, N),
        '╻' => (N, N, N, H),
        '╼' => (L, H, N, N),
        '╽' => (N, N, L, H),
        '╾' => (H, L, N, N),
        '╿' => (N, N, H, L),
        _ => return None,
    };
    Some(arms)
}

fn draw_block_char(c: &mut Canvas, ch: char) {
    match ch {
        '▀' => c.fill_frac_rect(0.0, 0.0, 1.0, 0.5, 255),
        '▁' => c.fill_frac_rect(0.0, 7.0 / 8.0, 1.0, 1.0, 255),
        '▂' => c.fill_frac_rect(0.0, 6.0 / 8.0, 1.0, 1.0, 255),
        '▃' => c.fill_frac_rect(0.0, 5.0 / 8.0, 1.0, 1.0, 255),
        '▄' => c.fill_frac_rect(0.0, 0.5, 1.0, 1.0, 255),
        '▅' => c.fill_frac_rect(0.0, 3.0 / 8.0, 1.0, 1.0, 255),
        '▆' => c.fill_frac_rect(0.0, 2.0 / 8.0, 1.0, 1.0, 255),
        '▇' => c.fill_frac_rect(0.0, 1.0 / 8.0, 1.0, 1.0, 255),
        '█' => c.fill_frac_rect(0.0, 0.0, 1.0, 1.0, 255),
        '▉' => c.fill_frac_rect(0.0, 0.0, 7.0 / 8.0, 1.0, 255),
        '▊' => c.fill_frac_rect(0.0, 0.0, 6.0 / 8.0, 1.0, 255),
        '▋' => c.fill_frac_rect(0.0, 0.0, 5.0 / 8.0, 1.0, 255),
        '▌' => c.fill_frac_rect(0.0, 0.0, 0.5, 1.0, 255),
        '▍' => c.fill_frac_rect(0.0, 0.0, 3.0 / 8.0, 1.0, 255),
        '▎' => c.fill_frac_rect(0.0, 0.0, 2.0 / 8.0, 1.0, 255),
        '▏' => c.fill_frac_rect(0.0, 0.0, 1.0 / 8.0, 1.0, 255),
        '▐' => c.fill_frac_rect(0.5, 0.0, 1.0, 1.0, 255),
        '░' => c.fill_frac_rect(0.0, 0.0, 1.0, 1.0, 64),
        '▒' => c.fill_frac_rect(0.0, 0.0, 1.0, 1.0, 128),
        '▓' => c.fill_frac_rect(0.0, 0.0, 1.0, 1.0, 192),
        '▔' => c.fill_frac_rect(0.0, 0.0, 1.0, 1.0 / 8.0, 255),
        '▕' => c.fill_frac_rect(7.0 / 8.0, 0.0, 1.0, 1.0, 255),
        // Quadrants (bits: UL=1, UR=2, LL=4, LR=8)
        '▖' => draw_quadrants(c, 0b0100),
        '▗' => draw_quadrants(c, 0b1000),
        '▘' => draw_quadrants(c, 0b0001),
        '▙' => draw_quadrants(c, 0b1101),
        '▚' => draw_quadrants(c, 0b1001),
        '▛' => draw_quadrants(c, 0b0111),
        '▜' => draw_quadrants(c, 0b1011),
        '▝' => draw_quadrants(c, 0b0010),
        '▞' => draw_quadrants(c, 0b0110),
        '▟' => draw_quadrants(c, 0b1110),
        _ => {}
    }
}

fn draw_quadrants(c: &mut Canvas, mask: u8) {
    let mx = (c.w as i32 + 1) / 2;
    let my = (c.h as i32 + 1) / 2;
    if mask & 0b0001 != 0 {
        c.fill_rect(0, 0, mx, my, 255);
    }
    if mask & 0b0010 != 0 {
        c.fill_rect(mx, 0, c.w as i32, my, 255);
    }
    if mask & 0b0100 != 0 {
        c.fill_rect(0, my, mx, c.h as i32, 255);
    }
    if mask & 0b1000 != 0 {
        c.fill_rect(mx, my, c.w as i32, c.h as i32, 255);
    }
}

fn draw_powerline_char(c: &mut Canvas, ch: char) {
    let w = c.w as f32;
    let h = c.h as f32;
    let mid_y = h * 0.5;
    let thick = (w / 9.0).max(1.2);

    match ch {
        // Solid right-pointing triangle ()
        '\u{E0B0}' => {
            for y in 0..c.h as i32 {
                let py = y as f32 + 0.5;
                let edge_x = w * (1.0 - ((py - mid_y).abs() / mid_y).min(1.0));
                for x in 0..c.w as i32 {
                    let px = x as f32 + 0.5;
                    let cov = (edge_x - px + 0.5).clamp(0.0, 1.0);
                    if cov > 0.0 {
                        c.set_max(x, y, (cov * 255.0).round() as u8);
                    }
                }
            }
        }
        // Thin right-pointing chevron ()
        '\u{E0B1}' => {
            c.draw_aa_segment(0.0, 0.0, w, mid_y, thick);
            c.draw_aa_segment(w, mid_y, 0.0, h, thick);
        }
        // Solid left-pointing triangle ()
        '\u{E0B2}' => {
            for y in 0..c.h as i32 {
                let py = y as f32 + 0.5;
                let edge_x = w * (((py - mid_y).abs() / mid_y).min(1.0));
                for x in 0..c.w as i32 {
                    let px = x as f32 + 0.5;
                    let cov = (px - edge_x + 0.5).clamp(0.0, 1.0);
                    if cov > 0.0 {
                        c.set_max(x, y, (cov * 255.0).round() as u8);
                    }
                }
            }
        }
        // Thin left-pointing chevron ()
        '\u{E0B3}' => {
            c.draw_aa_segment(w, 0.0, 0.0, mid_y, thick);
            c.draw_aa_segment(0.0, mid_y, w, h, thick);
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alpha_at(rgba: &[u8], w: u32, x: u32, y: u32) -> u8 {
        rgba[((y * w + x) * 4 + 3) as usize]
    }

    #[test]
    fn vertical_and_horizontal_borders_touch_cell_edges_without_gaps() {
        let (w, h) = (10, 20);

        // Single vertical bar touches top row (y=0) and bottom row (y=h-1)
        let v = rasterize('│', w, h).unwrap();
        assert!((0..w).any(|x| alpha_at(&v, w, x, 0) == 255));
        assert!((0..w).any(|x| alpha_at(&v, w, x, h - 1) == 255));

        // Double horizontal bar touches left (x=0) and right (x=w-1) with two distinct lines
        let dh = rasterize('═', w, h).unwrap();
        let left_lit: Vec<u32> = (0..h).filter(|&y| alpha_at(&dh, w, 0, y) == 255).collect();
        let right_lit: Vec<u32> = (0..h)
            .filter(|&y| alpha_at(&dh, w, w - 1, y) == 255)
            .collect();
        assert_eq!(left_lit, right_lit);
        assert!(left_lit.len() >= 2);
        // Must have an unlit gap between the two double strokes
        assert!(left_lit.windows(2).any(|pair| pair[1] > pair[0] + 1));

        // Double corners & junctions used by hexe all rasterize cleanly
        for ch in [
            '╔', '╗', '╚', '╝', '═', '║', '╠', '╣', '╦', '╩', '╬', '╭', '╮', '╯', '╰',
        ] {
            let buf = rasterize(ch, w, h).expect("box char must rasterize");
            assert_eq!(buf.len(), (w * h * 4) as usize);
            assert!(buf.iter().skip(3).step_by(4).any(|&a| a > 0));
        }

        // Full block fills every pixel; shades have strictly increasing alpha
        let full = rasterize('█', w, h).unwrap();
        assert!(full.iter().skip(3).step_by(4).all(|&a| a == 255));
        let s1 = alpha_at(&rasterize('░', w, h).unwrap(), w, 0, 0);
        let s2 = alpha_at(&rasterize('▒', w, h).unwrap(), w, 0, 0);
        let s3 = alpha_at(&rasterize('▓', w, h).unwrap(), w, 0, 0);
        assert!(s1 < s2 && s2 < s3);

        // Powerline triangles touch full vertical span
        let pl = rasterize('\u{E0B0}', w, h).unwrap();
        assert!(alpha_at(&pl, w, 0, 0) > 0);
        assert!(alpha_at(&pl, w, 0, h - 1) > 0);
    }
}
