use super::{searchpool, Index, Row, Rows};
use crate::backend::searchbits;
use crate::backend::searchmatch::{fold, subsequence_reach, Letter, Matcher};
use std::ops::Range;

const AND: i32 = 3_250_000;
// A literal inside a word or in a parent ranks below word starts and above split terms.
const LITERAL: i32 = 3_400_000;
const STEM: i32 = 640;
const STEM_END: i32 = 550;
const PREFIX: i32 = 480;
const BOUNDARY: i32 = 320;
const SUBSTRING: i32 = 160;
const CONTEXT_STEM_BONUS: i32 = 96;
const PRIMARY_LEAF_WEIGHT: i32 = 4;
const COMPLETION_LENGTH_CAP: usize = 128;
const WEAK_LEAF_WEIGHT: i32 = 2;
const DIRECTORY_PENALTY: i32 = 768;

#[derive(Clone, Default)]
pub(crate) struct Tokens {
    terms: Vec<Token>,
    bits: u64,
}

impl Tokens {
    pub(crate) fn new(query: &str) -> Self {
        let mut words = query.split_whitespace();
        let (Some(first), Some(second)) = (words.next(), words.next()) else {
            return Self::default();
        };
        let mut bits = 0;
        let terms = std::iter::once(first)
            .chain(std::iter::once(second))
            .chain(words)
            .map(|word| {
                let token = Token::new(word);
                bits |= token.suffix_bits[0];
                token
            })
            .collect();
        Self { terms, bits }
    }

    pub(crate) fn active(&self) -> bool {
        !self.terms.is_empty()
    }

    pub(crate) fn matches_path(&self, path: &[u8]) -> bool {
        self.terms
            .iter()
            .all(|term| subsequence_reach(&term.needle, path, 0) == term.needle.len())
    }

    pub(super) fn score(
        &self,
        matcher: &Matcher,
        index: &Index,
        rows: Rows<'_>,
        threads: usize,
    ) -> Vec<(i32, u32)> {
        if threads == 1 {
            return self.score_rows(matcher, index, rows, 0..rows.len());
        }
        let chunk = rows.len().div_ceil(threads);
        let jobs = (0..rows.len()).step_by(chunk).map(|start| {
            let end = (start + chunk).min(rows.len());
            move || self.score_rows(matcher, index, rows, start..end)
        });
        searchpool::run(jobs).into_iter().flatten().collect()
    }

    fn score_rows(
        &self,
        matcher: &Matcher,
        index: &Index,
        rows: Rows<'_>,
        chunk: Range<usize>,
    ) -> Vec<(i32, u32)> {
        let mut cache = DirCache::new(self.terms.len());
        let mut name_letters = Vec::new();
        let mut cross = Vec::new();
        let postings = index.postings.as_ref();
        let mut score = |(row, entry): (u32, &Row)| -> Option<(i32, u32)> {
            let entry_parent = entry.parent();
            if cache.dir != Some(entry_parent) {
                cache.enter(entry_parent, index, postings, self.bits);
            }
            if !cache.flag(DIR_POSSIBLE) {
                return None;
            }
            let name_bits = index.names.bits(entry.name as usize);
            if !searchbits::possible(self.bits, name_bits | cache.dir_bits, 0) {
                return None;
            }
            if !cache.flag(DIR_REACH) {
                cache.fill_reach(entry_parent, index, &self.terms);
            }
            let name = index.names.get(entry.name);
            if self.terms.iter().zip(&cache.reach).any(|(term, &at)| {
                !searchbits::possible(term.suffix_bits[at], name_bits, 0)
                    || subsequence_reach(&term.needle, name, at) != term.needle.len()
            }) {
                return None;
            }
            if !cache.flag(DIR_RANK) {
                cache.fill_rank(entry_parent, index, matcher, &self.terms);
            }
            fold(name, &mut name_letters);
            self.rank_cached(
                matcher,
                &cache,
                &name_letters,
                &mut cross,
                index.is_dir(row as usize),
            )
            .map(|score| (score, row))
        };
        match rows {
            Rows::All(_) => {
                let ids = chunk.start as u32..chunk.end as u32;
                ids.zip(&index.rows[chunk]).filter_map(&mut score).collect()
            }
            Rows::Subset(subset) => subset[chunk]
                .iter()
                .map(|&row| (row, &index.rows[row as usize]))
                .filter_map(&mut score)
                .collect(),
        }
    }

    fn rank_cached(
        &self,
        matcher: &Matcher,
        cache: &DirCache,
        name: &[Letter],
        cross: &mut Vec<Letter>,
        dir: bool,
    ) -> Option<i32> {
        if let Some(score) = matcher.literal_name(name) {
            return Some(score);
        }
        let literal_name = match_text(name, &matcher.needle);
        if literal_name >= SUBSTRING || cache.flag(DIR_LITERAL) {
            return Some(LITERAL + literal_name);
        }
        let qlen = matcher.needle.len();
        if qlen > 1 && !cache.parent_letters.is_empty() {
            let take_left = cache.parent_letters.len().min(qlen - 1);
            let take_right = name.len().min(qlen - 1);
            cross.clear();
            cross.extend_from_slice(&cache.parent_letters[cache.parent_letters.len() - take_left..]);
            cross.extend_from_slice(&name[..take_right]);
            if match_text(cross, &matcher.needle) >= SUBSTRING {
                return Some(LITERAL + literal_name);
            }
        }

        let mut earlier = 0;
        let (last, first) = self.terms.split_last()?;
        for (term, &context) in first.iter().zip(&cache.parent_earlier) {
            let leaf = match_text(name, &term.needle);
            earlier += context.max(leaf) + i32::from(context == STEM) * CONTEXT_STEM_BONUS;
        }

        let leaf = match_text(name, &last.needle);
        let score = if !dir && leaf < SUBSTRING && cache.parent_primary == STEM {
            PRIMARY_LEAF_WEIGHT * STEM
        } else if leaf >= SUBSTRING {
            // Shorter stem completions beat longer completions inside each match tier.
            PRIMARY_LEAF_WEIGHT * leaf + COMPLETION_LENGTH_CAP.saturating_sub(name.len()) as i32
        } else {
            cache.parent_last.max(leaf * WEAK_LEAF_WEIGHT)
        };
        let context = earlier / first.len().max(1) as i32;
        let directory = if dir { DIRECTORY_PENALTY } else { 0 };
        Some(AND + score + context - directory)
    }

    #[cfg(test)]
    fn rank(&self, matcher: &Matcher, path: &[Letter], base: usize, dir: bool) -> Option<i32> {
        let (parents, name) = path.split_at(base);
        if let Some(score) = matcher.literal_name(name) {
            return Some(score);
        }
        let literal_name = match_text(name, &matcher.needle);
        if literal_name >= SUBSTRING || match_text(path, &matcher.needle) >= SUBSTRING {
            return Some(LITERAL + literal_name);
        }
        let (last, first) = self.terms.split_last()?;
        let mut earlier = 0;
        for term in first {
            let context = match_text(parents, &term.needle);
            let leaf = match_text(name, &term.needle);
            earlier += context.max(leaf) + i32::from(context == STEM) * CONTEXT_STEM_BONUS;
        }
        let last = &last.needle;
        let leaf = match_text(name, last);
        let primary_parent = parents
            .get(..parents.len().saturating_sub(1))
            .and_then(|parents| parents.rsplit(|c| c.lower == '/').next())
            .map_or(0, |part| match_text(part, last));
        let score = if !dir && leaf < SUBSTRING && primary_parent == STEM {
            PRIMARY_LEAF_WEIGHT * STEM
        } else if leaf >= SUBSTRING {
            PRIMARY_LEAF_WEIGHT * leaf + COMPLETION_LENGTH_CAP.saturating_sub(name.len()) as i32
        } else {
            match_text(parents, last).max(leaf * WEAK_LEAF_WEIGHT)
        };
        Some(AND + score + earlier / first.len().max(1) as i32 - if dir { DIRECTORY_PENALTY } else { 0 })
    }
}

const DIR_POSSIBLE: u8 = 1;
const DIR_REACH: u8 = 2;
const DIR_RANK: u8 = 4;
const DIR_LITERAL: u8 = 8;

struct DirCache {
    dir: Option<u32>,
    dir_bits: u64,
    flags: u8,
    ancestors: Vec<u32>,
    reach: Vec<usize>,
    parent_raw: Vec<u8>,
    parent_letters: Vec<Letter>,
    parent_earlier: Vec<i32>,
    parent_last: i32,
    parent_primary: i32,
}

impl DirCache {
    fn new(terms: usize) -> Self {
        Self {
            dir: None,
            dir_bits: 0,
            flags: 0,
            ancestors: Vec::new(),
            reach: vec![0; terms],
            parent_raw: Vec::new(),
            parent_letters: Vec::new(),
            parent_earlier: Vec::new(),
            parent_last: 0,
            parent_primary: 0,
        }
    }

    #[inline]
    fn flag(&self, bit: u8) -> bool {
        self.flags & bit != 0
    }

    fn enter(
        &mut self,
        dir: u32,
        index: &Index,
        postings: Option<&super::postings::Postings>,
        query_bits: u64,
    ) {
        self.dir = Some(dir);
        self.dir_bits = index.blocks.bits(dir);
        let possible = match postings {
            Some(postings) if dir != super::EMPTY => {
                searchbits::possible(query_bits, self.dir_bits | postings.leaf_bits(dir as usize), 0)
            }
            _ => true,
        };
        self.flags = if possible { DIR_POSSIBLE } else { 0 };
    }

    fn fill_reach(&mut self, dir: u32, index: &Index, terms: &[Token]) {
        self.flags |= DIR_REACH;
        index.blocks.ancestors(dir, &mut self.ancestors);
        for (term, at) in terms.iter().zip(&mut self.reach) {
            *at = 0;
            for &name in self.ancestors.iter().rev() {
                *at = subsequence_reach(&term.needle, index.names.get(name), *at);
                *at += usize::from(term.needle.get(*at) == Some(&'/'));
            }
        }
    }

    fn fill_rank(&mut self, dir: u32, index: &Index, matcher: &Matcher, terms: &[Token]) {
        self.flags |= DIR_RANK;
        self.parent_raw.clear();
        if dir != super::EMPTY {
            for &name in self.ancestors.iter().rev() {
                self.parent_raw.extend_from_slice(index.names.get(name));
                self.parent_raw.push(b'/');
            }
        }
        fold(&self.parent_raw, &mut self.parent_letters);
        if match_text(&self.parent_letters, &matcher.needle) >= SUBSTRING {
            self.flags |= DIR_LITERAL;
        }
        self.parent_earlier.clear();
        if let Some((last, first)) = terms.split_last() {
            for term in first {
                self.parent_earlier
                    .push(match_text(&self.parent_letters, &term.needle));
            }
            self.parent_last = match_text(&self.parent_letters, &last.needle);
            self.parent_primary = self
                .parent_letters
                .get(..self.parent_letters.len().saturating_sub(1))
                .and_then(|parents| parents.rsplit(|c| c.lower == '/').next())
                .map_or(0, |part| match_text(part, &last.needle));
        } else {
            self.parent_last = 0;
            self.parent_primary = 0;
        }
    }
}

// Exact path components and stems count above contiguous matches inside a word.
fn match_text(text: &[Letter], query: &[char]) -> i32 {
    let mut strongest = 0;
    for (at, window) in text.windows(query.len()).enumerate() {
        if !window.iter().zip(query).all(|(a, b)| a.lower == *b) {
            continue;
        }
        let starts = at == 0 || text[at - 1].lower == '/';
        let suffix = text.get(at + query.len()).map(|c| c.lower);
        if starts && matches!(suffix, None | Some('.' | '/')) {
            return STEM;
        }
        strongest = strongest.max(if matches!(suffix, None | Some('.' | '/')) {
            STEM_END
        } else if starts {
            PREFIX
        } else if window[0].boundary {
            BOUNDARY
        } else {
            SUBSTRING
        });
    }
    strongest
}

// Cache a presence mask for every token suffix an ancestor can leave to the basename.
#[derive(Clone)]
struct Token {
    needle: Vec<char>,
    suffix_bits: Vec<u64>,
}

impl Token {
    fn new(word: &str) -> Self {
        let needle: Vec<_> = word
            .chars()
            .map(|c| c.to_lowercase().next().unwrap_or(c))
            .collect();
        let mut suffix_bits = vec![0; needle.len() + 1];
        for (at, &letter) in needle.iter().enumerate().rev() {
            suffix_bits[at] = suffix_bits[at + 1] | searchbits::char_mask(letter);
        }
        Self {
            needle,
            suffix_bits,
        }
    }
}

#[cfg(test)]
#[path = "searchtokens_bitmap_tests.rs"]
mod bitmap_tests;
