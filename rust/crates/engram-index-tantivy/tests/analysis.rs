//! Analysis rule v1: the properties the multilingual promises rest on.
//!
//! Removing NFKC folding, case folding, zhconv, or the bigram rule turns one
//! of these red.

use engram_index_tantivy::analysis::{grams, query_terms};

fn terms(text: &str) -> Vec<String> {
    let mut terms = query_terms(text);
    terms.sort();
    terms
}

#[test]
fn width_case_and_diacritics_fold_together() {
    assert_eq!(terms("ＡＰＩ"), terms("api"));
    assert_eq!(terms("MEMORY"), terms("memory"));
    assert_eq!(terms("Café"), terms("cafe"));
}

#[test]
fn simplified_and_traditional_fold_together() {
    assert_eq!(terms("記憶"), terms("记忆"));
    assert_eq!(terms("檢索"), terms("检索"));
}

#[test]
fn similar_characters_are_not_the_same_term() {
    let indexed: Vec<String> = grams("记录与回忆")
        .into_iter()
        .map(|(term, _, _)| term)
        .collect();
    assert!(!indexed.iter().any(|term| term == "记忆"));
    assert_eq!(terms("记忆"), vec!["记忆".to_owned()]);
}

#[test]
fn japanese_and_korean_produce_terms() {
    assert!(
        terms("検索エンジン")
            .iter()
            .any(|term| term.contains("検索"))
    );
    assert_ne!(terms("기반"), Vec::<String>::new());
}

#[test]
fn grams_carry_byte_offsets_and_spans_find_them() {
    let text = "alpha beta";
    let found = grams(text);
    let alpha = found
        .iter()
        .find(|(term, _, _)| term == "alpha")
        .expect("alpha is a term");
    assert_eq!(&text[alpha.1..alpha.2], "alpha");
}
