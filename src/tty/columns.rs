//! Text measured in terminal columns, where a Hangul or CJK character or an emoji takes two and a
//! zero-width character none. `{:<N}` and `.chars().take(N)` count chars, and so misalign a column
//! that holds such text.

use unicode_width::UnicodeWidthStr as _;

// Public interface.
// ----------------------------------------------------------------------------

/// The number of terminal columns `text` takes.
pub fn display_width(text: &str) -> usize {
    text.width()
}

/// `text`, or as much of it as fits in `cols` columns with "…" after it. A wide character that
/// would straddle the edge is dropped as well, so the result can be one column short. Nothing fits
/// in zero columns, not even the "…".
pub fn cut(text: &str, cols: usize) -> String {
    if text.width() <= cols {
        return text.to_string();
    }
    if cols == 0 {
        return String::new();
    }
    let room = cols - 1;
    let end = text
        .char_indices()
        .map(|(i, c)| i + c.len_utf8())
        .take_while(|&end| text[..end].width() <= room)
        .last()
        .unwrap_or(0);
    format!("{}…", &text[..end])
}

/// `text` in exactly `cols` columns: cut as `cut` does, then padded with spaces.
pub fn fit(text: &str, cols: usize) -> String {
    let mut out = cut(text, cols);
    out.push_str(&" ".repeat(cols.saturating_sub(out.width())));
    out
}

// Tests.
// ----------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wide_characters_take_two_columns() {
        assert_eq!(display_width("Jane"), 4);
        assert_eq!(display_width("등기소"), 6);
        assert_eq!(display_width("카페 🍵"), 7);
    }

    #[test]
    fn cut_leaves_text_that_fits() {
        assert_eq!(cut("Jane", 4), "Jane");
        assert_eq!(cut("등기소", 6), "등기소");
        assert_eq!(cut("", 0), "");
    }

    #[test]
    fn cut_ends_in_an_ellipsis() {
        assert_eq!(cut("Jane Doe Ltd", 6), "Jane …");
        assert_eq!(cut("대법원 인터넷등기소", 8), "대법원 …");
        // A wide character that would straddle the edge is dropped.
        assert_eq!(cut("대법원인터넷등기소", 8), "대법원…");
        assert_eq!(cut("Jane", 1), "…");
        assert_eq!(cut("Jane", 0), "");
    }

    #[test]
    fn fit_fills_the_columns_exactly() {
        assert_eq!(fit("Jane", 6), "Jane  ");
        assert_eq!(fit("등기소", 8), "등기소  ");
        assert_eq!(fit("카페 🍵", 8), "카페 🍵 ");
        assert_eq!(fit("Jane Doe Ltd", 6), "Jane …");
        // A space fills the column of the dropped wide character.
        assert_eq!(fit("대법원인터넷등기소", 8), "대법원… ");
        assert_eq!(fit("Jane", 0), "");
        for s in [
            "Jane",
            "등기부등본 열람",
            "Ship it 🚀",
            "新しい機能を追加する",
        ] {
            assert_eq!(fit(s, 12).width(), 12, "{s:?}");
        }
    }
}
