use alacritty_terminal::{
    grid::Dimensions,
    index::{Column, Line},
    term::cell::{Cell, Flags},
};
use gpui::{Bounds, Pixels, Point, px};

/// Terminal selection.
///
/// Rows are stored as **alacritty grid absolute line indices** (not viewport
/// rows). This means the selection stays anchored to the text content as the
/// viewport scrolls, instead of sliding with the viewport.
///
/// Conversion: viewport_row = grid_line + display_offset
#[derive(Clone, Debug)]
pub(crate) struct Selection {
    pub(crate) active: bool,
    pub(crate) start_col: usize,
    pub(crate) start_row: i32,
    pub(crate) end_col: usize,
    pub(crate) end_row: i32,
}

impl Selection {
    pub(crate) fn new(col: usize, row: i32) -> Self {
        Self {
            active: true,
            start_col: col,
            start_row: row,
            end_col: col,
            end_row: row,
        }
    }

    /// Whether the selection is visually a no-op (nothing to highlight).
    ///
    /// For an in-progress drag selection (`active == true`), a single-cell
    /// span means the user clicked but hasn't dragged yet — we hide the
    /// highlight so a plain click doesn't visually select a cell.
    ///
    /// Word/line selections from double/triple click are `active == false`
    /// and always count as non-empty (they may legitimately span one cell).
    pub(crate) fn is_empty(&self) -> bool {
        self.active && self.start_row == self.end_row && self.start_col == self.end_col
    }

    /// Returns (start_row, end_row, start_col, end_col) in grid coordinates,
    /// normalized so start <= end.
    pub(crate) fn range(&self) -> (i32, i32, usize, usize) {
        if self.start_row < self.end_row {
            (self.start_row, self.end_row, self.start_col, self.end_col)
        } else if self.start_row > self.end_row {
            (self.end_row, self.start_row, self.end_col, self.start_col)
        } else {
            let (lo, hi) = if self.start_col <= self.end_col {
                (self.start_col, self.end_col)
            } else {
                (self.end_col, self.start_col)
            };
            (self.start_row, self.end_row, lo, hi)
        }
    }
}

/// Semantic classification of a single grid cell for word-boundary
/// detection. This mirrors the classic terminal (and Alacritty) approach:
/// characters are grouped into classes so that a "word" consists of adjacent
/// characters of the same class, and whitespace acts as a separator.
#[derive(PartialEq, Eq, Clone, Copy)]
enum CharClass {
    Whitespace,
    Word,  // alphanumeric, underscore
    Punct, // other printable, non-word characters
}

/// Determine the [`CharClass`] of a cell at `col`, resolving `WIDE_CHAR_SPACER`
/// to its owning wide character at `col - 1` so double-clicking a CJK word
/// selects across adjacent wide characters instead of stopping at every spacer.
fn classify_at(
    grid: &alacritty_terminal::grid::Grid<Cell>,
    li: Line,
    col: usize,
) -> CharClass {
    let cell = &grid[li][Column(col)];
    if cell.flags.contains(Flags::LEADING_WIDE_CHAR_SPACER) {
        return CharClass::Whitespace;
    }
    let owner = if cell.flags.contains(Flags::WIDE_CHAR_SPACER) && col > 0 {
        &grid[li][Column(col - 1)]
    } else {
        cell
    };
    classify_cell(owner.c, owner.flags)
}

/// Determine the [`CharClass`] of a non-spacer cell.
fn classify_cell(c: char, flags: Flags) -> CharClass {
    if flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
        return CharClass::Whitespace;
    }
    if c == ' ' || c == '\t' || c == '\u{00a0}' {
        return CharClass::Whitespace;
    }
    if c.is_alphanumeric() || c == '_' {
        return CharClass::Word;
    }
    CharClass::Punct
}

/// Build a selection spanning the word at `(col, row)` in the given grid.
///
/// "Word" here means a maximal run of cells with the same [`CharClass`] as
/// the cell at `(col, row)`, *excluding* leading/trailing whitespace. If the
/// clicked cell is whitespace, the word is just that single cell (you can't
/// drag-select starting from a space).
///
/// Returns `None` if the grid lookup fails (out of bounds).
pub(crate) fn select_word(
    grid: &alacritty_terminal::grid::Grid<Cell>,
    num_cols: usize,
    col: usize,
    row: i32,
) -> Option<Selection> {
    let li = Line(row);
    if row < grid.topmost_line().0 || row > grid.bottommost_line().0 {
        return None;
    }
    let mut col = col.min(num_cols.saturating_sub(1));
    if col > 0 && grid[li][Column(col)].flags.contains(Flags::WIDE_CHAR_SPACER) {
        col -= 1;
    }
    let class = classify_at(grid, li, col);

    // Find the left boundary: scan backwards while the cell shares the same
    // class, stopping at column 0 or a class change.
    let start_col = {
        let mut c = col;
        while c > 0 {
            if classify_at(grid, li, c - 1) != class {
                break;
            }
            c -= 1;
        }
        c
    };

    // Find the right boundary: scan forwards while the cell shares the same
    // class, stopping at the last column or a class change.
    let end_col = {
        let mut c = col;
        while c + 1 < num_cols {
            if classify_at(grid, li, c + 1) != class {
                break;
            }
            c += 1;
        }
        c
    };

    Some(Selection {
        active: false,
        start_col,
        start_row: row,
        end_col,
        end_row: row,
    })
}

/// Extract plain text from columns `col_start..col_end` of a single grid row,
/// skipping wide-character spacer cells (`WIDE_CHAR_SPACER` and
/// `LEADING_WIDE_CHAR_SPACER`) and preserving any combining zero-width chars.
///
/// If `col_start` lands on the trailing spacer (right half) of a wide glyph,
/// it steps left by one cell so the owning character is included.
pub(crate) fn extract_row_text(
    grid: &alacritty_terminal::grid::Grid<Cell>,
    row: i32,
    col_start: usize,
    col_end: usize,
) -> String {
    let num_cols = grid.columns();
    if num_cols == 0 {
        return String::new();
    }
    let li = Line(row);
    let mut cs = col_start.min(num_cols);
    let ce = col_end.min(num_cols);
    if cs >= ce {
        return String::new();
    }
    if cs > 0 && grid[li][Column(cs)].flags.contains(Flags::WIDE_CHAR_SPACER) {
        cs -= 1;
    }

    let mut out = String::with_capacity(ce - cs);
    for col in cs..ce {
        let cell = &grid[li][Column(col)];
        if cell
            .flags
            .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
        {
            continue;
        }
        out.push(cell.c);
        if let Some(extra) = cell.zerowidth() {
            for &zw in extra {
                out.push(zw);
            }
        }
    }
    out
}

/// Extract plain text for a normalized [`Selection`] across one or more grid
/// rows, skipping wide-character spacers and joining soft-wrapped rows
/// (`Flags::WRAPLINE`) without inserting synthetic newlines.
pub(crate) fn extract_selection_text(
    grid: &alacritty_terminal::grid::Grid<Cell>,
    sel: &Selection,
) -> String {
    let num_cols = grid.columns();
    if num_cols == 0 {
        return String::new();
    }
    let (sr, er, sc, ec) = sel.range();
    let mut result = String::new();
    for row in sr..=er {
        let li = Line(row);
        let cs = if row == sr { sc } else { 0 };
        let ce = if row == er { ec + 1 } else { num_cols };
        let line_text = extract_row_text(grid, row, cs, ce);
        let is_wrapped = row < er
            && grid[li][Column(num_cols - 1)]
                .flags
                .contains(Flags::WRAPLINE);
        if is_wrapped {
            result.push_str(&line_text);
        } else {
            result.push_str(line_text.trim_end());
            if row < er {
                result.push('\n');
            }
        }
    }
    result
}

/// Build a selection spanning the entire line at `row`.
///
/// The selection covers columns 0..num_cols-1 (inclusive). Used for triple-
/// click line selection.
pub(crate) fn select_line(num_cols: usize, row: i32) -> Selection {
    let last = num_cols.saturating_sub(1);
    Selection {
        active: false,
        start_col: 0,
        start_row: row,
        end_col: last,
        end_row: row,
    }
}

/// Convert a mouse position to a **grid absolute line** + viewport column.
///
/// `viewport_row` is the visible row (0 = top of viewport).
/// The grid line is `viewport_row - display_offset` (matching alacritty's
/// `Line(row as i32 - offset as i32)` indexing used in prepaint).
pub(crate) fn mouse_to_grid(
    pos: Point<Pixels>,
    bounds: Bounds<Pixels>,
    cell_width: Pixels,
    line_height: Pixels,
    display_offset: i32,
) -> Option<(usize, i32)> {
    let local_x = pos.x - bounds.origin.x;
    let local_y = pos.y - bounds.origin.y;
    if local_x < px(0.0) || local_y < px(0.0) {
        return None;
    }
    let col = ((local_x / cell_width) as f32).floor() as usize;
    let viewport_row = ((local_y / line_height) as f32).floor() as i32;
    // Convert viewport row to grid line.
    let grid_line = viewport_row - display_offset;
    Some((col.min(999), grid_line))
}

#[cfg(test)]
mod tests {
    use alacritty_terminal::grid::Grid;
    use alacritty_terminal::index::{Column, Line};
    use alacritty_terminal::term::cell::{Cell, Flags};

    use super::{Selection, extract_selection_text, select_word};

    fn make_cjk_grid(cols: usize, rows: usize) -> Grid<Cell> {
        let mut grid: Grid<Cell> = Grid::new(rows, cols, 0);
        // Write "中文 abc" starting at row 0, col 0:
        // col 0: '中' (WIDE_CHAR), col 1: ' ' (WIDE_CHAR_SPACER)
        // col 2: '文' (WIDE_CHAR), col 3: ' ' (WIDE_CHAR_SPACER)
        // col 4: ' ' (normal space)
        // col 5..8: 'a', 'b', 'c'
        grid[Line(0)][Column(0)].c = '中';
        grid[Line(0)][Column(0)].flags.insert(Flags::WIDE_CHAR);
        grid[Line(0)][Column(1)].c = ' ';
        grid[Line(0)][Column(1)].flags.insert(Flags::WIDE_CHAR_SPACER);

        grid[Line(0)][Column(2)].c = '文';
        grid[Line(0)][Column(2)].flags.insert(Flags::WIDE_CHAR);
        grid[Line(0)][Column(3)].c = ' ';
        grid[Line(0)][Column(3)].flags.insert(Flags::WIDE_CHAR_SPACER);

        grid[Line(0)][Column(4)].c = ' ';
        grid[Line(0)][Column(5)].c = 'a';
        grid[Line(0)][Column(6)].c = 'b';
        grid[Line(0)][Column(7)].c = 'c';
        grid
    }

    #[test]
    fn copy_cjk_has_no_phantom_spaces_between_wide_chars() {
        let grid = make_cjk_grid(20, 4);

        // Selecting both Chinese characters ("中文") across cols 0..=3.
        let sel = Selection {
            active: false,
            start_col: 0,
            start_row: 0,
            end_col: 3,
            end_row: 0,
        };
        assert_eq!(extract_selection_text(&grid, &sel), "中文");

        // Selecting across mixed CJK + real space + ASCII preserves the real space.
        let mixed = Selection {
            active: false,
            start_col: 0,
            start_row: 0,
            end_col: 7,
            end_row: 0,
        };
        assert_eq!(extract_selection_text(&grid, &mixed), "中文 abc");

        // Starting selection on the right half (spacer) of '中' still includes '中'.
        let from_spacer = Selection {
            active: false,
            start_col: 1,
            start_row: 0,
            end_col: 2,
            end_row: 0,
        };
        assert_eq!(extract_selection_text(&grid, &from_spacer), "中文");
    }

    #[test]
    fn double_click_selects_full_cjk_word() {
        let grid = make_cjk_grid(20, 4);
        let sel = select_word(&grid, 20, 1, 0).expect("word selection");
        assert_eq!((sel.start_col, sel.end_col), (0, 3));
        assert_eq!(extract_selection_text(&grid, &sel), "中文");
    }
}
