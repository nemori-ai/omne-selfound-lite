//! Analysis rule v1: normalization, script detection and CJK grams.
//!
//! Documents and queries pass through the same function, so a query and the
//! passage it names meet on the same terms. The identifier changes whenever
//! this rule changes; an index built under another identifier is rebuilt.

use charabia::{Script, TokenizerBuilder};
use unicode_normalization::UnicodeNormalization;
use zhconv::{Variant, zhconv};

/// The stable identifier of this analysis.
pub const ANALYSIS_ID: &str = "charabia-0.10/zhconv-0.4/nfkc-lower/grams-v1";

/// One analysed surface with its byte span in the original text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unit {
    pub text: String,
    pub cj: bool,
    pub start: usize,
    pub end: usize,
}

/// Split text into words, folding width, case and Traditional Chinese.
pub fn units(text: &str) -> Vec<Unit> {
    let mut builder = TokenizerBuilder::default();
    let tokenizer = builder.build();
    let mut out = Vec::new();
    for token in tokenizer.tokenize(text) {
        if !token.is_word() {
            continue;
        }
        let cj = token.script == Script::Cj;
        let base = if cj {
            &text[token.byte_start..token.byte_end]
        } else {
            token.lemma()
        };
        let folded: String = base
            .nfkc()
            .flat_map(char::to_lowercase)
            .map(|character| {
                if cj {
                    zhconv(&character.to_string(), Variant::ZhCN)
                        .chars()
                        .next()
                        .unwrap_or(character)
                } else {
                    character
                }
            })
            .collect();
        if !folded.is_empty() {
            out.push(Unit {
                text: folded,
                cj,
                start: token.byte_start,
                end: token.byte_end,
            });
        }
    }
    out
}

/// The terms an index document carries: words, plus a unigram and a bigram
/// over every unbroken CJK run. Offsets are byte spans in `text`.
pub fn grams(text: &str) -> Vec<(String, usize, usize)> {
    let mut out = Vec::new();
    let mut run: Vec<Unit> = Vec::new();
    let flush = |run: &mut Vec<Unit>, out: &mut Vec<(String, usize, usize)>| {
        for unit in run.iter() {
            out.push((unit.text.clone(), unit.start, unit.end));
        }
        for pair in run.windows(2) {
            let joined: String = pair.iter().map(|unit| unit.text.as_str()).collect();
            out.push((joined, pair[0].start, pair[1].end));
        }
        run.clear();
    };
    for unit in units(text) {
        if unit.cj {
            run.push(unit);
        } else {
            flush(&mut run, &mut out);
            out.push((unit.text, unit.start, unit.end));
        }
    }
    flush(&mut run, &mut out);
    out
}

/// The terms a query must match: a word, or the bigram of a CJK run (the
/// unigram when the run is one character).
pub fn query_terms(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut run: Vec<Unit> = Vec::new();
    let flush = |run: &mut Vec<Unit>, out: &mut Vec<String>| {
        if run.len() == 1 {
            out.push(run[0].text.clone());
        }
        for pair in run.windows(2) {
            out.push(pair.iter().map(|unit| unit.text.as_str()).collect());
        }
        run.clear();
    };
    for unit in units(text) {
        if unit.cj {
            run.push(unit);
        } else {
            flush(&mut run, &mut out);
            out.push(unit.text);
        }
    }
    flush(&mut run, &mut out);
    out.sort();
    out.dedup();
    out
}
