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
    /// Text line `line` (0 the title, then the rows, then the status line,
    /// then each tab's name) with its top left corner at `x`, `y`: the
    /// line's name, or, when `value`, its current choice, in a column of
    /// its own. `scale` is the text's height; the host sets the width
    /// the game's own text has at that height.
    Text {
        x: f32,
        y: f32,
        scale: f32,
        rgba: Rgba,
        line: usize,
        value: bool,
        /// Whether the game's dark text shadow stays on: off for dark
        /// text, which it smears.
        shadow: bool,
    },
}

/// The panel's left edge and width, and where its title bar starts.
const LEFT: f32 = 0.05;
const WIDTH: f32 = 0.30;
/// Where a row's choice starts, right of the longest row name.
const VALUE_X: f32 = LEFT + 0.12;
const TOP: f32 = 0.12;
const TITLE_HEIGHT: f32 = 0.05;
const ROW_HEIGHT: f32 = 0.034;
/// Text inset from a box's left and top edges.
const PAD_X: f32 = 0.012;
const PAD_Y: f32 = 0.006;
const TITLE_SCALE: f32 = 0.6;
const ROW_SCALE: f32 = 0.4;

const TITLE_BAR: Rgba = [20, 20, 20, 230];
const PANEL: Rgba = [0, 0, 0, 170];
/// The highlight, unless the player's file names another.
pub const ACCENT: [u8; 3] = [235, 235, 235];
const ACCENT_ALPHA: u8 = 220;
const TEXT: Rgba = [235, 235, 235, 255];
/// Text on the highlight (the selected row and the current tab): dark, and
/// drawn without the game's text shadow.
const SELECTED_TEXT: Rgba = [0, 0, 0, 255];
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

/// Text in a box with its top left corner at `left`, `top`.
fn text(left: f32, top: f32, scale: f32, rgba: Rgba, line: usize, value: bool) -> Shape {
    Shape::Text {
        x: if value { VALUE_X } else { left + PAD_X },
        y: top + PAD_Y,
        scale,
        rgba,
        line,
        value,
        shadow: rgba != SELECTED_TEXT,
    }
}

/// The shapes of a menu with `tabs` tabs in a strip under the title, tab
/// `tab` highlighted, and that tab's `rows` rows, row `selected`
/// highlighted, a colour swatch on each row in `swatches` (row, red green
/// blue), and a status line under the rows when `status`, the highlights in
/// `accent`; boxes before the text on them.
pub fn layout(
    tabs: usize,
    tab: usize,
    rows: usize,
    selected: usize,
    status: bool,
    swatches: &[(usize, [u8; 3])],
    accent: [u8; 3],
) -> Vec<Shape> {
    let [ar, ag, ab] = accent;
    let accent = [ar, ag, ab, ACCENT_ALPHA];
    let strip = TOP + TITLE_HEIGHT;
    let body = strip + ROW_HEIGHT;
    let lines = rows + status as usize;
    let row_top = |i: usize| body + i as f32 * ROW_HEIGHT;
    let tab_width = WIDTH / tabs.max(1) as f32;
    let tab_left = |i: usize| LEFT + i as f32 * tab_width;
    // The current tab and the selected row share one highlight.
    let highlight = |left: f32, top: f32, w: f32| rect(left, top, w, ROW_HEIGHT, accent);
    let text_on = |highlit: bool| if highlit { SELECTED_TEXT } else { TEXT };
    let mut out = vec![
        rect(LEFT, TOP, WIDTH, TITLE_HEIGHT, TITLE_BAR),
        rect(LEFT, strip, WIDTH, (1 + lines) as f32 * ROW_HEIGHT, PANEL),
    ];
    if tab < tabs {
        out.push(highlight(tab_left(tab), strip, tab_width));
    }
    if selected < rows {
        out.push(highlight(LEFT, row_top(selected), WIDTH));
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
    out.push(text(LEFT, TOP, TITLE_SCALE, TEXT, 0, false));
    for i in 0..rows {
        let rgba = text_on(i == selected);
        out.push(text(LEFT, row_top(i), ROW_SCALE, rgba, i + 1, false));
        out.push(text(LEFT, row_top(i), ROW_SCALE, rgba, i + 1, true));
    }
    let status_line = rows + 1;
    if status {
        let top = row_top(rows);
        out.push(text(LEFT, top, ROW_SCALE, STATUS_TEXT, status_line, false));
    }
    for i in 0..tabs {
        let line = status_line + 1 + i;
        let rgba = text_on(i == tab);
        out.push(text(tab_left(i), strip, ROW_SCALE, rgba, line, false));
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
        let v = layout(0, 0, 9, 2, true, &[], ACCENT);
        let t = texts(&v);
        assert_eq!(
            t.iter().map(|x| x.0).collect::<Vec<_>>(),
            (0..=10).collect::<Vec<_>>()
        );
        assert_eq!(t[3].1, SELECTED_TEXT);
        assert_eq!(t.iter().filter(|x| x.1 == SELECTED_TEXT).count(), 1);
        // Dark text has no shadow, which would smear it; light text keeps it.
        for s in &v {
            if let Shape::Text { rgba, shadow, .. } = *s {
                assert_eq!(shadow, rgba != SELECTED_TEXT, "{s:?}");
            }
        }
        assert_eq!(t[10].1, STATUS_TEXT);
        assert_eq!(texts(&layout(0, 0, 9, 2, false, &[], ACCENT)).len(), 10);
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
        let v = layout(4, 1, 5, 4, false, &[], [1, 2, 3]);
        let Some(&Shape::Rect { y, h, .. }) = v
            .iter()
            .find(|s| matches!(s, Shape::Rect { w, h, rgba: [1, 2, 3, _], .. } if *w == WIDTH && *h == ROW_HEIGHT))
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
        let v = layout(
            4,
            0,
            4,
            0,
            false,
            &[(2, [10, 20, 30]), (7, [1, 1, 1])],
            ACCENT,
        );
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
        let row_mid = TOP + TITLE_HEIGHT + 3.5 * ROW_HEIGHT;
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
        // Each tab in turn the current one: its highlight stays on the panel.
        let swatches = [(11, [1, 2, 3]), (0, [4, 5, 6])];
        let all = (0..4).flat_map(|tab| layout(4, tab, 12, 11, true, &swatches, ACCENT));
        for s in all {
            let (x0, y0, x1, y1) = match s {
                Shape::Rect { x, y, w, h, .. } => {
                    (x - w / 2.0, y - h / 2.0, x + w / 2.0, y + h / 2.0)
                }
                Shape::Text { x, y, .. } => (x, y, x, y),
            };
            assert!(x0 >= 0.0 && y0 >= 0.0 && x1 <= 1.0 && y1 <= 1.0, "{s:?}");
        }
    }

    #[test]
    fn tab_strip_has_a_cell_per_tab_and_one_stands_out() {
        const TABS: usize = 4;
        let (rows, strip) = (3, TOP + TITLE_HEIGHT);
        let v = layout(TABS, 2, rows, 0, true, &[], [1, 2, 3]);
        // One highlighted cell, a quarter of the panel wide, in the strip.
        let cells: Vec<_> = v
            .iter()
            .filter_map(|s| match *s {
                Shape::Rect {
                    x,
                    y,
                    w,
                    rgba: [1, 2, 3, _],
                    ..
                } if w < WIDTH => Some((x, y, w)),
                _ => None,
            })
            .collect();
        let width = WIDTH / TABS as f32;
        assert_eq!(cells.len(), 1);
        let (x, y, w) = cells[0];
        assert!((w - width).abs() < 1e-6 && (x - (LEFT + 2.5 * width)).abs() < 1e-6);
        assert!((y - (strip + ROW_HEIGHT / 2.0)).abs() < 1e-6);
        // The tab names are the lines after the status line, left to right,
        // each inside its own cell, above the rows.
        let names: Vec<_> = v
            .iter()
            .filter_map(|s| match *s {
                Shape::Text { x, y, line, .. } if line > rows + 1 => Some((line, x, y)),
                _ => None,
            })
            .collect();
        assert_eq!(names.len(), TABS);
        for (i, &(line, x, y)) in names.iter().enumerate() {
            let left = LEFT + i as f32 * width;
            assert_eq!(line, rows + 2 + i);
            assert!(x > left && x < left + width, "tab {i}");
            assert!(y > strip && y < strip + ROW_HEIGHT, "tab {i}");
        }
        // The rows start under the strip.
        let Some(&Shape::Text { y, .. }) =
            v.iter().find(|s| matches!(s, Shape::Text { line: 1, .. }))
        else {
            panic!("no row 1");
        };
        assert!(y > strip + ROW_HEIGHT);
        // Boxes come before any text, so text is drawn on top.
        let first_text = v
            .iter()
            .position(|s| matches!(s, Shape::Text { .. }))
            .unwrap();
        assert!(v[first_text..]
            .iter()
            .all(|s| matches!(s, Shape::Text { .. })));
        // No tabs: no cell and no names, and a tab out of range has no cell.
        assert_eq!(
            layout(0, 0, rows, 0, false, &[], [1, 2, 3]).len(),
            3 + 1 + 2 * rows
        );
        assert_eq!(
            layout(TABS, TABS, rows, 0, false, &[], [1, 2, 3]).len(),
            3 + 1 + 2 * rows + TABS
        );
    }
}
