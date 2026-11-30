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
    /// with its top left corner at `x`, `y`: the line's name, or, when
    /// `value`, its current choice, in a column of its own.
    Text {
        x: f32,
        y: f32,
        scale: f32,
        rgba: Rgba,
        line: usize,
        value: bool,
    },
}

/// The panel's left edge and width, and where its title bar starts.
const LEFT: f32 = 0.05;
const WIDTH: f32 = 0.36;
/// Where a row's choice starts, right of the longest row name.
const VALUE_X: f32 = LEFT + 0.16;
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
/// The highlight and the line under the title, unless the player's file
/// names another. The game draws text with a dark shadow, so text on it
/// stays light: dark text there smears.
pub const ACCENT: [u8; 3] = [200, 120, 0];
const ACCENT_ALPHA: u8 = 230;
const RULE_HEIGHT: f32 = 0.004;
const TEXT: Rgba = [235, 235, 235, 255];
const STATUS_TEXT: Rgba = [170, 200, 255, 255];
/// A colour swatch at the right end of a row, with a light rim so a dark
/// swatch shows on the dark panel.
const SWATCH_W: f32 = 0.022;
const SWATCH_H: f32 = 0.022;
const SWATCH_RIM: f32 = 0.002;
const SWATCH_RIM_COLOUR: Rgba = [235, 235, 235, 255];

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

fn text(top: f32, scale: f32, rgba: Rgba, line: usize, value: bool) -> Shape {
    Shape::Text {
        x: if value { VALUE_X } else { LEFT + PAD_X },
        y: top + PAD_Y,
        scale,
        rgba,
        line,
        value,
    }
}

/// The shapes of a menu with `rows` rows, row `selected` highlighted, a
/// colour swatch on each row in `swatches` (row, red green blue), and a
/// status line under the rows when `status`, the highlight in `accent`;
/// boxes before the text on them.
pub fn layout(
    rows: usize,
    selected: usize,
    status: bool,
    swatches: &[(usize, [u8; 3])],
    accent: [u8; 3],
) -> Vec<Shape> {
    let [ar, ag, ab] = accent;
    let accent = [ar, ag, ab, ACCENT_ALPHA];
    let body = TOP + TITLE_HEIGHT;
    let lines = rows + status as usize;
    let row_top = |i: usize| body + i as f32 * ROW_HEIGHT;
    let mut out = vec![
        rect(LEFT, TOP, WIDTH, TITLE_HEIGHT, TITLE_BAR),
        rect(LEFT, body, WIDTH, lines as f32 * ROW_HEIGHT, PANEL),
        rect(LEFT, body - RULE_HEIGHT, WIDTH, RULE_HEIGHT, accent),
    ];
    if selected < rows {
        out.push(rect(LEFT, row_top(selected), WIDTH, ROW_HEIGHT, accent));
    }
    for &(row, [r, g, b]) in swatches.iter().filter(|s| s.0 < rows) {
        let left = LEFT + WIDTH - PAD_X - SWATCH_W;
        let top = row_top(row) + (ROW_HEIGHT - SWATCH_H) / 2.0;
        let rim = SWATCH_RIM;
        out.push(rect(
            left - rim,
            top - rim,
            SWATCH_W + 2.0 * rim,
            SWATCH_H + 2.0 * rim,
            SWATCH_RIM_COLOUR,
        ));
        out.push(rect(left, top, SWATCH_W, SWATCH_H, [r, g, b, 255]));
    }
    out.push(text(TOP, TITLE_SCALE, TEXT, 0, false));
    for i in 0..rows {
        out.push(text(row_top(i), ROW_SCALE, TEXT, i + 1, false));
        out.push(text(row_top(i), ROW_SCALE, TEXT, i + 1, true));
    }
    if status {
        out.push(text(row_top(rows), ROW_SCALE, STATUS_TEXT, rows + 1, false));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(v: &[Shape]) -> Vec<(usize, Rgba)> {
        v.iter()
            .filter_map(|s| match *s {
                Shape::Text {
                    line,
                    rgba,
                    value: false,
                    ..
                } => Some((line, rgba)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn one_text_per_line_and_the_selected_row_stands_out() {
        let v = layout(9, 2, true, &[], ACCENT);
        let t = texts(&v);
        assert_eq!(
            t.iter().map(|x| x.0).collect::<Vec<_>>(),
            (0..=10).collect::<Vec<_>>()
        );
        // Light text everywhere: the game's text shadow smears dark text.
        assert!(t[..10].iter().all(|x| x.1 == TEXT));
        assert_eq!(t[10].1, STATUS_TEXT);
        assert_eq!(texts(&layout(9, 2, false, &[], ACCENT)).len(), 10);
        // Each row has a choice column right of its name; the title has none.
        let values: Vec<_> = v
            .iter()
            .filter_map(|s| match *s {
                Shape::Text {
                    line,
                    x,
                    value: true,
                    ..
                } => Some((line, x)),
                _ => None,
            })
            .collect();
        assert_eq!(values.len(), 9);
        assert!(values.iter().all(|&(line, x)| line >= 1 && x == VALUE_X));
    }

    #[test]
    fn highlight_sits_behind_the_selected_row() {
        let v = layout(5, 4, false, &[], [1, 2, 3]);
        let Some(&Shape::Rect { y, h, .. }) = v
            .iter()
            .find(|s| matches!(s, Shape::Rect { h, rgba: [1, 2, 3, _], .. } if *h == ROW_HEIGHT))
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
    fn swatches_sit_inside_their_rows_in_their_colour() {
        let v = layout(4, 0, false, &[(2, [10, 20, 30]), (7, [1, 1, 1])], ACCENT);
        let swatch: Vec<_> = v
            .iter()
            .filter_map(|s| match *s {
                Shape::Rect {
                    y,
                    h,
                    rgba: [10, 20, 30, 255],
                    ..
                } => Some((y, h)),
                _ => None,
            })
            .collect();
        let row_mid = TOP + TITLE_HEIGHT + 2.5 * ROW_HEIGHT;
        assert_eq!(swatch.len(), 1);
        assert!((swatch[0].0 - row_mid).abs() < 1e-6 && swatch[0].1 < ROW_HEIGHT);
        // A swatch for a row the menu does not have is not drawn.
        assert!(!v.iter().any(|s| matches!(
            s,
            Shape::Rect {
                rgba: [1, 1, 1, 255],
                ..
            }
        )));
    }

    #[test]
    fn a_long_menu_stays_on_screen() {
        for s in layout(12, 11, true, &[(11, [1, 2, 3]), (0, [4, 5, 6])], ACCENT) {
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
