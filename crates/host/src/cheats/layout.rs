//! Where the menu's boxes and text go, in the game's screen units (0 to 1
//! across and down, whatever the resolution). Pure: the host hands each
//! shape to the game's own box and text natives, so the menu uses the
//! game's font and looks like part of it.

/// Red, green, blue, alpha.
pub type Rgba = [u8; 4];

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Shape {
    /// A filled box by its centre and size (how the game's box native
    /// takes it).
    Rect {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        rgba: Rgba,
    },
    /// Text line `line` (0 the title, then the rows, then the status line)
    /// with its top left corner at `x`, `y`.
    Text {
        x: f32,
        y: f32,
        scale: f32,
        rgba: Rgba,
        line: usize,
    },
}

/// The panel's left edge and width, and where its title bar starts.
const LEFT: f32 = 0.05;
const WIDTH: f32 = 0.30;
const TOP: f32 = 0.12;
const TITLE_HEIGHT: f32 = 0.05;
const ROW_HEIGHT: f32 = 0.034;
/// Text inset from a box's left and top edges.
const PAD_X: f32 = 0.012;
const PAD_Y: f32 = 0.006;
const TITLE_SCALE: f32 = 0.5;
const ROW_SCALE: f32 = 0.32;

const TITLE_BAR: Rgba = [20, 20, 20, 230];
const PANEL: Rgba = [0, 0, 0, 170];
const HIGHLIGHT: Rgba = [235, 235, 235, 220];
const TEXT: Rgba = [235, 235, 235, 255];
const SELECTED_TEXT: Rgba = [0, 0, 0, 255];
const STATUS_TEXT: Rgba = [170, 200, 255, 255];

/// A box from its top left corner and size.
fn rect(left: f32, top: f32, w: f32, h: f32, rgba: Rgba) -> Shape {
    Shape::Rect {
        x: left + w / 2.0,
        y: top + h / 2.0,
        w,
        h,
        rgba,
    }
}

fn text(top: f32, scale: f32, rgba: Rgba, line: usize) -> Shape {
    Shape::Text {
        x: LEFT + PAD_X,
        y: top + PAD_Y,
        scale,
        rgba,
        line,
    }
}

/// The shapes of a menu with `rows` rows, row `selected` highlighted, and
/// a status line under them when `status`; boxes before the text on them.
pub fn layout(rows: usize, selected: usize, status: bool) -> Vec<Shape> {
    let body = TOP + TITLE_HEIGHT;
    let lines = rows + status as usize;
    let row_top = |i: usize| body + i as f32 * ROW_HEIGHT;
    let mut out = vec![
        rect(LEFT, TOP, WIDTH, TITLE_HEIGHT, TITLE_BAR),
        rect(LEFT, body, WIDTH, lines as f32 * ROW_HEIGHT, PANEL),
    ];
    if selected < rows {
        out.push(rect(LEFT, row_top(selected), WIDTH, ROW_HEIGHT, HIGHLIGHT));
    }
    out.push(text(TOP, TITLE_SCALE, TEXT, 0));
    for i in 0..rows {
        let colour = if i == selected { SELECTED_TEXT } else { TEXT };
        out.push(text(row_top(i), ROW_SCALE, colour, i + 1));
    }
    if status {
        out.push(text(row_top(rows), ROW_SCALE, STATUS_TEXT, rows + 1));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(v: &[Shape]) -> Vec<(usize, Rgba)> {
        v.iter()
            .filter_map(|s| match *s {
                Shape::Text { line, rgba, .. } => Some((line, rgba)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn one_text_per_line_and_the_selected_row_stands_out() {
        let v = layout(9, 2, true);
        let t = texts(&v);
        assert_eq!(
            t.iter().map(|x| x.0).collect::<Vec<_>>(),
            (0..=10).collect::<Vec<_>>()
        );
        assert_eq!(t[3].1, SELECTED_TEXT);
        assert!(t.iter().filter(|x| x.1 == SELECTED_TEXT).count() == 1);
        assert_eq!(t[10].1, STATUS_TEXT);
        assert_eq!(texts(&layout(9, 2, false)).len(), 10);
    }

    #[test]
    fn highlight_sits_behind_the_selected_row() {
        let v = layout(5, 4, false);
        let Some(&Shape::Rect { y, h, .. }) = v
            .iter()
            .find(|s| matches!(s, Shape::Rect { rgba, .. } if *rgba == HIGHLIGHT))
        else {
            panic!("no highlight");
        };
        let Some(&Shape::Text { y: ty, .. }) =
            v.iter().find(|s| matches!(s, Shape::Text { line: 5, .. }))
        else {
            panic!("no row 5");
        };
        assert!(ty > y - h / 2.0 && ty < y + h / 2.0);
        // Boxes come before any text, so text is drawn on top.
        let first_text = v
            .iter()
            .position(|s| matches!(s, Shape::Text { .. }))
            .unwrap();
        assert!(v[first_text..]
            .iter()
            .all(|s| matches!(s, Shape::Text { .. })));
    }

    #[test]
    fn a_long_menu_stays_on_screen() {
        for s in layout(12, 11, true) {
            let (x0, y0, x1, y1) = match s {
                Shape::Rect { x, y, w, h, .. } => {
                    (x - w / 2.0, y - h / 2.0, x + w / 2.0, y + h / 2.0)
                }
                Shape::Text { x, y, .. } => (x, y, x, y),
            };
            assert!(x0 >= 0.0 && y0 >= 0.0 && x1 <= 1.0 && y1 <= 1.0, "{s:?}");
        }
    }
}
