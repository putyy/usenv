use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{Bounds, Pixels, Point, TextLayout, point, px};

pub(super) type Lines = Arc<VecDeque<Arc<str>>>;
type Position = (usize, usize); // row, UTF-8 byte offset

#[derive(Clone)]
pub(super) struct Selection {
    // The live buffer can discard old lines while a command is running.
    pub lines: Lines,
    pub omitted: usize,
    anchor: Position,
    head: Position,
    pub dragging: bool,
}

impl Selection {
    pub fn new(lines: Lines, omitted: usize, at: Position, clicks: usize) -> Self {
        let (row, byte) = at;
        let text = &lines[row];
        let range = match clicks {
            0 | 1 => byte..byte,
            2 => word(text, byte),
            _ => 0..text.len(),
        };
        Self {
            anchor: (row, range.start),
            head: (row, range.end),
            lines,
            omitted,
            dragging: clicks == 1,
        }
    }

    pub fn all(lines: Lines, omitted: usize) -> Self {
        let end = (lines.len() - 1, lines.back().unwrap().len());
        Self { lines, omitted, anchor: (0, 0), head: end, dragging: false }
    }

    pub fn extend(&mut self, to: Position) -> bool {
        let changed = self.head != to;
        self.head = to;
        changed
    }

    pub fn is_empty(&self) -> bool {
        self.head == self.anchor
    }

    pub fn range(&self, row: usize) -> Option<Range<usize>> {
        let start = self.anchor.min(self.head);
        let end = self.anchor.max(self.head);
        if row < start.0 || row > end.0 {
            return None;
        }
        let left = if row == start.0 { start.1 } else { 0 };
        let right = if row == end.0 { end.1 } else { self.lines[row].len() };
        Some(left..right)
    }

    pub fn text(&self) -> String {
        let first = self.anchor.0.min(self.head.0);
        let last = self.anchor.0.max(self.head.0);
        (first..=last).map(|row| &self.lines[row][self.range(row).unwrap()])
            .collect::<Vec<_>>().join("\n")
    }
}

fn word(text: &str, offset: usize) -> Range<usize> {
    let Some((byte, ch)) = text[offset..].chars().next().map(|ch| (offset, ch))
        .or_else(|| text.char_indices().next_back()) else { return 0..0 };
    let class = |ch: char| (ch.is_alphanumeric() || ch == '_', ch.is_whitespace());
    let matches = |c: char| class(c) == class(ch);
    let left = text[..byte].char_indices().rev().take_while(|&(_, c)| matches(c))
        .last().map_or(byte, |(index, _)| index);
    let right = text[byte..].find(|c| !matches(c)).map_or(text.len(), |index| byte + index);
    left..right
}

// Register only painted rows. The virtual list also measures offscreen items
// whose TextLayout has no screen bounds and cannot be hit-tested.
#[derive(Clone, Default)]
pub(super) struct VisibleRows(Rc<RefCell<BTreeMap<usize, (Bounds<Pixels>, TextLayout)>>>);

impl VisibleRows {
    pub fn record(&self, row: usize, bounds: Bounds<Pixels>, layout: TextLayout) {
        self.0.borrow_mut().insert(row, (bounds, layout));
    }

    pub fn hit(&self, position: Point<Pixels>, lines: &Lines) -> Option<Position> {
        let rows = self.0.borrow();
        let (&row, (bounds, layout)) = rows.iter().find(|(_, (bounds, _))| position.y < bounds.bottom())
            .or_else(|| rows.last_key_value())?;
        let text = lines.get(row)?;
        if text.is_empty() || (row == 0 && position.y < bounds.top()) {
            return Some((row, 0));
        }
        if row + 1 == lines.len() && position.y >= bounds.bottom() {
            return Some((row, text.len()));
        }
        let x = position.x - layout.bounds().left();
        let index = layout.line_layout_for_index(0)?
            .closest_index_for_position(point(x, px(0.)), layout.line_height())
            .unwrap_or_else(|index| index);
        text.is_char_boundary(index).then_some((row, index))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies_partial_utf8_rows_in_either_direction_with_blank_lines() {
        let lines: Lines = Arc::new(["日志abc", "", "结束!"].map(Arc::from).into());
        let mut selection = Selection::new(lines.clone(), 19, (2, 6), 1);
        selection.extend((0, 3));
        assert_eq!(selection.text(), "志abc\n\n结束");
        let mut forward = Selection::new(lines.clone(), 19, (0, 3), 1);
        forward.extend((2, 6));
        assert_eq!(forward.text(), selection.text());
        forward.extend((0, 6));
        assert_eq!(forward.text(), "志");
        assert_eq!(Selection::all(lines.clone(), 19).text(), "日志abc\n\n结束!");
        assert_eq!(Selection::new(lines.clone(), 19, (2, 3), 2).text(), "结束");
        assert_eq!(Selection::new(lines, 19, (0, 3), 3).text(), "日志abc");
    }

    #[test]
    fn rolling_output_does_not_move_the_selection() {
        let mut lines: Lines = Arc::new(["first", "second"].map(Arc::from).into());
        let mut selection = Selection::new(lines.clone(), 0, (0, 2), 1);
        selection.extend((1, 3));
        Arc::make_mut(&mut lines).pop_front();
        Arc::make_mut(&mut lines).push_back(Arc::from("third"));
        assert_eq!(selection.text(), "rst\nsec");
        assert_eq!(Selection::all(lines, 1).text(), "second\nthird");
    }
}
