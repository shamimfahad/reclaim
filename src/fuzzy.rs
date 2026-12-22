//! Fuzzy matching for the search box. Pure text: it never touches the disk.

/// How well a query fits a piece of text, and which characters it landed on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Match {
    /// Higher is a better fit.
    pub score: i64,
    /// Character (not byte) positions in the text, ascending.
    pub positions: Vec<usize>,
}

/// Match `query` against `text`, ignoring case. The query is split on spaces
/// and every word must be found. An empty query matches everything.
///
/// A word's letters must appear in order inside one name: they never stretch
/// across a `/` or a line break. Between two letters at most [`MAX_SKIP`]
/// characters may be left out, unless the second letter begins a new part of
/// the name (`node_modules`, `DerivedData`), so initials work too. This is
/// deliberately strict: a match can be selected, so it should be one the
/// person typing would recognise.
pub fn matches(query: &str, text: &str) -> Option<Match> {
    let original: Vec<char> = text.chars().collect();
    let lowered: Vec<char> = original.iter().map(|c| lower(*c)).collect();
    let mut score = 0;
    let mut positions = std::collections::BTreeSet::new();
    for word in query.split_whitespace() {
        let word: Vec<char> = word.chars().map(lower).collect();
        let (word_score, word_positions) = best_fit(&word, &lowered, &original)?;
        score += word_score;
        positions.extend(word_positions);
    }
    Some(Match { score, positions: positions.into_iter().collect() })
}

/// Characters that may be left out between two matched letters.
pub const MAX_SKIP: usize = 2;

fn lower(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

/// Does a new name, or a new part of one, start at `at`?
fn starts_a_name(text: &[char], at: usize) -> bool {
    at == 0
        || matches!(text[at - 1], '/' | '.' | '_' | '-' | ' ' | '\n')
        || (text[at].is_uppercase() && text[at - 1].is_lowercase())
}

/// The best way to lay `word` over the text, if there is one.
fn best_fit(word: &[char], lowered: &[char], original: &[char]) -> Option<(i64, Vec<usize>)> {
    // best[i][p]: with word[i] sitting at p, the best score for word[i..]
    // and where word[i + 1] goes. Filled from the last letter backwards.
    let mut best: Vec<Vec<Option<(i64, usize)>>> = vec![vec![None; lowered.len()]; word.len()];
    for i in (0..word.len()).rev() {
        for p in (0..lowered.len()).filter(|p| lowered[*p] == word[i]) {
            let here = if starts_a_name(original, p) { 4 } else { 1 };
            if i + 1 == word.len() {
                best[i][p] = Some((here, p));
                continue;
            }
            for q in p + 1..lowered.len() {
                let skipped = q - p - 1;
                if let Some((rest, _)) = best[i + 1][q]
                    && (skipped <= MAX_SKIP || starts_a_name(original, q))
                {
                    let step = if skipped == 0 { 5 } else { -(skipped.min(5) as i64) };
                    let total = here + step + rest;
                    if best[i][p].is_none_or(|(top, _)| total > top) {
                        best[i][p] = Some((total, q));
                    }
                }
                // A typed "/" may be matched, but nothing reaches past one.
                if matches!(lowered[q], '/' | '\n') {
                    break;
                }
            }
        }
    }
    let first = best.first()?;
    // Among equally good fits, the earliest one.
    let start = (0..lowered.len())
        .filter(|p| first[*p].is_some())
        .max_by_key(|p| (first[*p].map(|(score, _)| score), std::cmp::Reverse(*p)))?;
    let score = first[start]?.0;
    let mut positions = vec![start];
    for row in &best[..word.len() - 1] {
        let at = *positions.last()?;
        positions.push(row[at]?.1);
    }
    Some((score, positions))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn score(query: &str, text: &str) -> i64 {
        matches(query, text).unwrap_or_else(|| panic!("{query:?} should match {text:?}")).score
    }

    #[test]
    fn letters_in_order_match_even_with_gaps() {
        let m = matches("nmod", "~/code/a/node_modules").unwrap();
        assert_eq!(m.positions.len(), 4);
        assert!(m.positions.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn letters_out_of_order_do_not_match() {
        assert_eq!(matches("dome", "node_m"), None);
        assert_eq!(matches("xyz", "~/code/a/node_modules"), None);
    }

    #[test]
    fn case_is_ignored_both_ways() {
        assert!(matches("deriv", "~/Library/Developer/Xcode/DerivedData").is_some());
        assert!(matches("XCODE", "~/Library/Developer/Xcode/DerivedData").is_some());
    }

    #[test]
    fn an_empty_query_matches_everything() {
        assert_eq!(matches("", "anything"), Some(Match { score: 0, positions: vec![] }));
        assert_eq!(matches("   ", "anything"), Some(Match { score: 0, positions: vec![] }));
    }

    #[test]
    fn a_run_of_letters_beats_the_same_letters_scattered() {
        assert!(score("mod", "~/a/modules") > score("mod", "~/a/m_o_d"));
    }

    #[test]
    fn the_best_place_is_found_not_just_the_first() {
        // The first "t" is in "tmp"; the real hit is the whole word later on.
        let m = matches("target", "~/tmp/a/r/g/core/target").unwrap();
        assert_eq!(m.positions, (17..23).collect::<Vec<_>>());
    }

    #[test]
    fn the_start_of_a_name_beats_the_middle_of_one() {
        assert!(score("mod", "~/code/modules") > score("mod", "~/code/unmodified"));
    }

    #[test]
    fn a_word_never_stretches_across_folders() {
        assert_eq!(matches("cab", "~/code/a/b"), None);
        assert_eq!(matches("modnode", "~/a/node_modules\nnode_modules"), None, "nor across lines");
        assert!(matches("code/a", "~/code/a/b").is_some(), "but a typed slash is fine");
    }

    #[test]
    fn letters_far_apart_inside_a_long_name_are_not_a_match() {
        assert_eq!(matches("ferr", "REQ-sf-018-a-removed-arrival-is-lost-on-reload"), None);
        assert_eq!(matches("odd", "node_modules"), None);
    }

    #[test]
    fn a_letter_or_two_may_be_left_out() {
        assert!(matches("tgt", "~/code/x/target").is_some());
        assert!(matches("drvd", "DerivedData").is_some());
    }

    #[test]
    fn initials_of_the_parts_of_a_name_match() {
        assert_eq!(matches("nm", "node_modules").unwrap().positions, [0, 5]);
        assert_eq!(matches("bc", "BuildCache").unwrap().positions, [0, 5]);
        assert_eq!(matches("gbo", "Gradle build output").unwrap().positions, [0, 7, 13]);
    }

    #[test]
    fn every_word_must_match() {
        assert!(matches("myapp target", "~/code/myapp/core/target").is_some());
        assert!(matches("target myapp", "~/code/myapp/core/target").is_some(), "any order");
        assert_eq!(matches("myapp gradle", "~/code/myapp/core/target"), None);
    }

    #[test]
    fn text_that_is_not_ascii_does_not_panic() {
        let m = matches("data", "~/Проекты/日本語/data").unwrap();
        assert_eq!(m.positions, vec![14, 15, 16, 17]);
    }
}
