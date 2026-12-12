//! Display-width measurement for the code column grid.
//!
//! The code surfaces draw in one monospace face and model a row as a run of
//! cells. A Latin character fills one cell; a Han, Hangul, Kana, fullwidth, or
//! emoji cluster is about twice as wide, so counting bytes or characters puts
//! it past the panel edge and breaks the gutter grid. Wrapping, truncation, and
//! gutter alignment all measure with this module, so they agree on one grid.
//!
//! Measurement walks grapheme clusters, never `char`s: a base plus its
//! combining marks is one unit, and an emoji ZWJ sequence is one unit, so a
//! split or a truncation cannot cut one in half. Unicode East Asian Width is
//! the source of each cluster's width; ambiguous-width characters (Greek or
//! Cyrillic next to CJK text, for instance) stay one cell, which keeps the grid
//! independent of the surrounding language.
//!
//! The grid is conservative. A wide glyph in the code face is usually a little
//! narrower than two advances, so a line may wrap one cell early rather than
//! overflow its panel.

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Cells one tab occupies. A tab is a layout decision rather than a glyph
/// width, so it is expanded here, once, for every caller: a fixed four cells,
/// matching the four-space indent the code surfaces draw and the editor's tab
/// stop. Aligning to the next multiple of the stop is not attempted because a
/// wrapped row restarts the text mid-line, where that multiple would be wrong.
pub(crate) const TAB_CELLS: usize = 4;

/// Display cells one grapheme cluster occupies in the code face: none for a
/// cluster with no spacing glyph (combining marks, a lone variation selector,
/// a zero-width space), two for a wide cluster, one otherwise. A tab is
/// [`TAB_CELLS`].
pub(crate) fn cluster_cells(cluster: &str) -> usize {
    if cluster == "\t" {
        return TAB_CELLS;
    }
    if cluster.chars().all(char::is_control) {
        return 0;
    }
    cluster.width()
}

/// Display cells a string occupies in the code face, summed over grapheme
/// clusters.
pub(crate) fn display_width(text: &str) -> usize {
    text.graphemes(true).map(cluster_cells).sum()
}

/// The longest prefix of `text` that fits in `cells` display cells. A cluster
/// that would cross the budget ends the prefix instead of being split, so the
/// result is always a whole number of grapheme clusters.
pub(crate) fn truncate_to_cells(text: &str, cells: usize) -> &str {
    let mut used = 0;
    for (index, cluster) in text.grapheme_indices(true) {
        let width = cluster_cells(cluster);
        if used + width > cells {
            return &text[..index];
        }
        used += width;
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cluster_wears_its_east_asian_width() {
        let table = [
            ("a", 1, "ASCII"),
            ("~", 1, "ASCII punctuation"),
            ("é", 1, "precomposed Latin"),
            ("中", 2, "Han"),
            ("文", 2, "Han"),
            ("한", 2, "Hangul syllable"),
            ("글", 2, "Hangul syllable"),
            ("ひ", 2, "Hiragana"),
            ("カ", 2, "Katakana"),
            ("，", 2, "fullwidth comma"),
            ("。", 2, "ideographic full stop"),
            ("！", 2, "fullwidth exclamation"),
            ("😀", 2, "emoji"),
            ("👨‍👩‍👧‍👦", 2, "ZWJ family"),
            ("🇨🇳", 2, "flag"),
            ("👍🏽", 2, "skin-tone modifier"),
            ("e\u{301}", 1, "base plus combining acute"),
            ("e\u{301}\u{302}", 1, "base plus two combining marks"),
            ("\u{301}", 0, "lone combining mark"),
            ("\u{200b}", 0, "zero-width space"),
            ("\u{0}", 0, "control character"),
            ("\u{2764}\u{fe0f}", 2, "emoji presentation selector"),
        ];
        for (cluster, cells, what) in table {
            assert_eq!(cluster_cells(cluster), cells, "{what} ({cluster:?})");
        }
    }

    #[test]
    fn a_tab_is_four_cells() {
        assert_eq!(cluster_cells("\t"), TAB_CELLS);
        assert_eq!(TAB_CELLS, 4, "the documented tab stop");
        assert_eq!(display_width("\t"), 4);
        assert_eq!(display_width("a\tb"), 6);
    }

    #[test]
    fn a_string_sums_its_clusters() {
        assert_eq!(display_width(""), 0);
        assert_eq!(display_width("hello"), 5);
        assert_eq!(display_width("中文"), 4);
        assert_eq!(display_width("a中b"), 4);
        assert_eq!(display_width("café"), 4);
        assert_eq!(display_width("e\u{301}"), 1);
        assert_eq!(display_width("😀😀"), 4);
        assert_eq!(display_width("👨‍👩‍👧‍👦!"), 3);
    }

    #[test]
    fn truncation_keeps_whole_clusters() {
        assert_eq!(truncate_to_cells("abcdef", 3), "abc");
        assert_eq!(truncate_to_cells("abcdef", 0), "");
        assert_eq!(truncate_to_cells("abcdef", 6), "abcdef");
        assert_eq!(truncate_to_cells("abcdef", 99), "abcdef");
        // A Han cluster needs both of its cells; one spare cell cannot take it.
        assert_eq!(truncate_to_cells("中文", 3), "中");
        assert_eq!(truncate_to_cells("中文", 4), "中文");
        assert_eq!(truncate_to_cells("a中b", 2), "a");
        assert_eq!(truncate_to_cells("a中b", 3), "a中");
    }

    #[test]
    fn truncation_never_splits_a_grapheme() {
        // A combining mark travels with its base, an emoji with its ZWJ
        // sequence, and a flag with both regional indicators.
        assert_eq!(truncate_to_cells("e\u{301}x", 1), "e\u{301}");
        assert_eq!(truncate_to_cells("e\u{301}x", 0), "");
        assert_eq!(truncate_to_cells("👨‍👩‍👧‍👦x", 1), "");
        assert_eq!(truncate_to_cells("👨‍👩‍👧‍👦x", 2), "👨‍👩‍👧‍👦");
        assert_eq!(truncate_to_cells("🇨🇳x", 1), "");
        assert_eq!(truncate_to_cells("🇨🇳x", 2), "🇨🇳");
    }

    #[test]
    fn every_truncation_is_a_prefix_of_whole_clusters() {
        let text = "a中e\u{301}😀글👨‍👩‍👧‍👦🇨🇳\tZ";
        let width = display_width(text);
        let mut boundaries: Vec<usize> = text
            .grapheme_indices(true)
            .map(|(index, _)| index)
            .collect();
        boundaries.push(text.len());
        for cells in 0..=width + 2 {
            let prefix = truncate_to_cells(text, cells);
            assert!(
                text.starts_with(prefix),
                "truncating to {cells} returns a prefix"
            );
            assert!(
                boundaries.contains(&prefix.len()),
                "truncating to {cells} stops on a cluster boundary: {prefix:?}"
            );
            assert!(
                display_width(prefix) <= cells,
                "truncating to {cells} stays inside the budget"
            );
            // It is the *longest* such prefix: the next cluster would not fit,
            // unless the whole text fits.
            if let Some(next) = text[prefix.len()..].graphemes(true).next() {
                assert!(
                    display_width(prefix) + cluster_cells(next) > cells,
                    "truncating to {cells} takes every cluster that fits"
                );
            }
        }
    }

    /// The views measure in cells. The only place a pixel width is divided by
    /// the font's advance is the wrap budget, whose quotient is a cell count;
    /// any other division would mean some caller still turns pixels into a
    /// character count.
    #[test]
    fn only_the_wrap_budget_divides_pixels_by_the_advance() {
        fn scan(dir: &std::path::Path, divisions: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).expect("views directory is readable") {
                let path = entry.expect("directory entry is readable").path();
                if path.is_dir() {
                    scan(&path, divisions);
                    continue;
                }
                if path.extension().is_none_or(|extension| extension != "rs") {
                    continue;
                }
                let source = std::fs::read_to_string(&path).expect("view source is readable");
                // Only production code counts: a test may divide freely.
                let production = source
                    .replace("\r\n", "\n")
                    .split("#[cfg(test)]\nmod ")
                    .next()
                    .unwrap_or_default()
                    .to_owned();
                for (index, line) in production.lines().enumerate() {
                    // A comment may mention the advance without dividing by it.
                    if line.trim_start().starts_with("//") {
                        continue;
                    }
                    if line.contains("advance") && line.contains('/') {
                        divisions.push(format!(
                            "{}:{}: {}",
                            path.file_name().unwrap_or_default().to_string_lossy(),
                            index + 1,
                            line.trim()
                        ));
                    }
                }
            }
        }

        let views = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/views");
        assert!(views.is_dir(), "the views source directory exists");
        let mut divisions = Vec::new();
        scan(&views, &mut divisions);
        assert_eq!(
            divisions.len(),
            1,
            "exactly one pixel-to-cell division is expected: {divisions:#?}"
        );
        assert!(
            divisions[0].starts_with("code_lines.rs:") && divisions[0].contains("as usize"),
            "the division is the wrap budget's pixel-to-cell conversion: {}",
            divisions[0]
        );
    }
}
