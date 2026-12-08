//! Passage properties.
//!
//! A passage is a byte-closed interval on character boundaries. These tests
//! pin the four properties every consumer relies on: passages are ordered,
//! non-overlapping, bounded, and their slices are exactly the body text.
//! Removing the bound check, the character-boundary split, or the blank-line
//! rule turns one of them red.

use engram_data::passage::{MAX_PASSAGE_BYTES, passages};

/// A passage's closed byte range as indexes into the body.
fn span(passage: &engram_data::Passage) -> (usize, usize) {
    let index = |offset: u64| usize::try_from(offset).expect("an offset into a body fits in usize");
    (index(passage.start), index(passage.end))
}

fn slices(body: &str) -> Vec<&str> {
    passages(body)
        .iter()
        .map(|passage| {
            let (start, end) = span(passage);
            &body[start..=end]
        })
        .collect()
}

#[test]
fn empty_and_blank_bodies_have_no_passages() {
    assert_eq!(passages(""), Vec::<engram_data::Passage>::new());
    assert_eq!(passages("\n\n  \n\t\n"), Vec::<engram_data::Passage>::new());
}

#[test]
fn blank_lines_separate_paragraphs() {
    let body = "first line\nsecond line\n\nthird\n";
    assert_eq!(slices(body), ["first line\nsecond line", "third"]);
}

#[test]
fn passages_are_ordered_bounded_and_on_character_boundaries() {
    let body = "记".repeat(3000);
    let found = passages(&body);
    assert!(found.len() > 1);
    let mut previous_end = None;
    for passage in &found {
        let (start, end) = span(passage);
        assert!(start <= end);
        assert!(end - start < MAX_PASSAGE_BYTES);
        assert!(body.is_char_boundary(start));
        assert!(body.is_char_boundary(end + 1));
        if let Some(previous) = previous_end {
            assert!(start > previous, "passages must not overlap");
        }
        previous_end = Some(end);
    }
    let joined: String = slices(&body).concat();
    assert_eq!(joined, body);
}

#[test]
fn an_oversize_paragraph_is_split_at_line_boundaries() {
    let line = "a".repeat(100);
    let body = std::iter::repeat_n(line.as_str(), 30)
        .collect::<Vec<_>>()
        .join("\n");
    let found = slices(&body);
    assert!(found.len() > 1);
    for passage in &found {
        assert!(passage.len() <= MAX_PASSAGE_BYTES);
        assert!(!passage.starts_with('\n') && !passage.ends_with('\n'));
    }
    // The newline between two chunks belongs to neither passage.
    assert_eq!(found.join("\n"), body);
}

#[test]
fn a_whitespace_only_line_does_not_join_paragraphs() {
    assert_eq!(slices("one\n   \ntwo"), ["one", "two"]);
}
