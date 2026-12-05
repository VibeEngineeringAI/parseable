/*
 * Parseable Server (C) 2022 - 2025 Parseable, Inc.
 *
 * This program is free software: you can redistribute it and/or modify
 * it under the terms of the GNU Affero General Public License as
 * published by the Free Software Foundation, either version 3 of the
 * License, or (at your option) any later version.
 *
 * This program is distributed in the hope that it will be useful,
 * but WITHOUT ANY WARRANTY; without even the implied warranty of
 * MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
 * GNU Affero General Public License for more details.
 *
 * You should have received a copy of the GNU Affero General Public License
 * along with this program.  If not, see <http://www.gnu.org/licenses/>.
 *
 */

//! Building blocks for constant-pattern `LIKE` / `ILIKE` matchers.
//!
//! The reference semantics are `arrow_string::predicate::regex_like`: `\x` is a
//! literal `x` (a trailing lone `\` is a literal backslash), `%` is any sequence
//! of characters and `_` is exactly one Unicode scalar value, both including
//! `\n`, and the pattern is anchored at both ends. Everything here either
//! implements that directly for literal-only patterns ([`LiteralChain`]) or
//! only rejects rows that provably cannot match before the exact regex runs
//! ([`Prefilter`]).

use std::cell::RefCell;
use std::sync::atomic::{AtomicU64, Ordering};

use memchr::memmem::Finder;
use regex::Regex;

use super::AsciiNeedle;

/// One element of a `LIKE` pattern after escape resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LikeToken {
    /// A character that must appear literally.
    Lit(char),
    /// `_`: exactly one character.
    One,
    /// `%`: any sequence of characters.
    Many,
}

/// Splits a pattern into tokens with the escape rules of
/// `arrow_string::predicate::regex_like` (backslash is the only escape character).
pub(super) fn tokenize(pattern: &str) -> Vec<LikeToken> {
    let mut tokens = Vec::with_capacity(pattern.len());
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        tokens.push(match c {
            // A trailing lone backslash is a literal backslash.
            '\\' => LikeToken::Lit(chars.next().unwrap_or('\\')),
            '%' => LikeToken::Many,
            '_' => LikeToken::One,
            c => LikeToken::Lit(c),
        });
    }
    tokens
}

/// A tokenized pattern split at its `%` wildcards.
#[derive(Debug)]
pub(super) struct LikeShape {
    /// The match must start at the first character (the pattern does not start with `%`).
    pub(super) anchored_start: bool,
    /// The match must end at the last character (the pattern does not end with `%`).
    pub(super) anchored_end: bool,
    /// The non-empty runs of `Lit` / `One` tokens between `%` wildcards, in order.
    pub(super) parts: Vec<Vec<LikeToken>>,
}

impl LikeShape {
    pub(super) fn parse(pattern: &str) -> Self {
        let tokens = tokenize(pattern);
        let anchored_start = tokens.first() != Some(&LikeToken::Many);
        let anchored_end = tokens.last() != Some(&LikeToken::Many);
        let parts = tokens
            .split(|t| *t == LikeToken::Many)
            .filter(|part| !part.is_empty())
            .map(<[LikeToken]>::to_vec)
            .collect();
        Self {
            anchored_start,
            anchored_end,
            parts,
        }
    }

    /// True when the pattern is only `%` wildcards and therefore matches every string.
    pub(super) fn matches_everything(&self) -> bool {
        self.parts.is_empty() && !(self.anchored_start && self.anchored_end)
    }

    /// The parts as plain strings, or `None` if the pattern contains a `_` wildcard.
    pub(super) fn literal_parts(&self) -> Option<Vec<String>> {
        self.parts
            .iter()
            .map(|part| {
                part.iter()
                    .map(|t| match t {
                        LikeToken::Lit(c) => Some(*c),
                        _ => None,
                    })
                    .collect::<Option<String>>()
            })
            .collect()
    }

    /// The longest run of consecutive literal characters, i.e. a string every
    /// match must contain (case-sensitively for `LIKE`, up to case folding for
    /// `ILIKE`). With `ascii_only`, non-ASCII characters also end a run. Ties
    /// keep the earliest run.
    pub(super) fn longest_literal_run(&self, ascii_only: bool) -> Option<String> {
        let mut best: Option<String> = None;
        let mut keep = |run: &mut String| {
            if !run.is_empty() && best.as_ref().is_none_or(|b| run.len() > b.len()) {
                best = Some(std::mem::take(run));
            } else {
                run.clear();
            }
        };
        let mut run = String::new();
        for part in &self.parts {
            for token in part {
                match token {
                    LikeToken::Lit(c) if !ascii_only || c.is_ascii() => run.push(*c),
                    _ => keep(&mut run),
                }
            }
            keep(&mut run);
        }
        best
    }
}

/// Case-sensitive matcher for a pattern made only of literals and `%`
/// (`'%a\_b%'`, `'%a%b%'`, `'a%b'`): ordered `memmem` searches, no regex.
///
/// Byte-wise search is exact for UTF-8: a valid UTF-8 needle can only occur at
/// character boundaries of a valid UTF-8 haystack.
#[derive(Debug)]
pub(super) struct LiteralChain {
    anchored_start: bool,
    anchored_end: bool,
    /// Sum of all part lengths: no shorter haystack can match.
    min_len: usize,
    parts: Vec<Finder<'static>>,
}

impl LiteralChain {
    /// `parts` must be non-empty strings (as produced by [`LikeShape::literal_parts`]).
    pub(super) fn new(anchored_start: bool, anchored_end: bool, parts: &[String]) -> Self {
        Self {
            anchored_start,
            anchored_end,
            min_len: parts.iter().map(String::len).sum(),
            parts: parts
                .iter()
                .map(|p| Finder::new(p.as_bytes()).into_owned())
                .collect(),
        }
    }

    #[inline]
    pub(super) fn is_match(&self, haystack: &[u8]) -> bool {
        if let [only] = self.parts.as_slice()
            && !self.anchored_start
            && !self.anchored_end
        {
            return only.find(haystack).is_some();
        }
        self.is_match_general(haystack)
    }

    fn is_match_general(&self, haystack: &[u8]) -> bool {
        if haystack.len() < self.min_len {
            return false;
        }
        let mut parts = self.parts.as_slice();
        let mut lo = 0;
        let mut hi = haystack.len();

        if self.anchored_start {
            let Some((first, rest)) = parts.split_first() else {
                // No literal and anchored at both ends: only the empty string matches.
                return haystack.is_empty();
            };
            let needle = first.needle();
            if !haystack.starts_with(needle) {
                return false;
            }
            if rest.is_empty() && self.anchored_end {
                return haystack.len() == needle.len();
            }
            lo = needle.len();
            parts = rest;
        }
        if self.anchored_end
            && let Some((last, rest)) = parts.split_last()
        {
            let needle = last.needle();
            // `min_len` guarantees `hi - lo >= needle.len()`.
            if !haystack[lo..].ends_with(needle) {
                return false;
            }
            hi -= needle.len();
            parts = rest;
        }
        // The remaining parts may float: taking the leftmost occurrence of each
        // leaves the most room for the following ones.
        for part in parts {
            match part.find(&haystack[lo..hi]) {
                Some(at) => lo += at + part.needle().len(),
                None => return false,
            }
        }
        true
    }
}

/// A cheap necessary condition for a match: a row that fails it cannot match
/// the pattern, a row that passes still has to be confirmed by the exact regex.
#[derive(Debug)]
pub(super) enum Prefilter {
    /// `LIKE`: the haystack must contain these exact bytes.
    Bytes(Box<Finder<'static>>),
    /// `ILIKE`: the haystack must contain the needle up to case folding.
    AsciiCi(AsciiNeedle),
}

impl Prefilter {
    /// Longest ASCII needle the quadratic-worst-case `AsciiNeedle` scan is used for.
    const MAX_ASCII_CI_LEN: usize = 64;
    /// Shorter required literals are too common to be worth a separate pass.
    const MIN_LEN: usize = 2;

    /// Builds a prefilter from the longest literal run of `shape`, if it is long enough.
    pub(super) fn for_shape(shape: &LikeShape, case_insensitive: bool) -> Option<Self> {
        let run = shape.longest_literal_run(case_insensitive)?;
        if run.len() < Self::MIN_LEN {
            return None;
        }
        Some(if case_insensitive {
            // Any substring of a required literal is itself required.
            let run = &run[..run.len().min(Self::MAX_ASCII_CI_LEN)];
            Self::AsciiCi(AsciiNeedle::new(run, ""))
        } else {
            Self::Bytes(Box::new(Finder::new(run.as_bytes()).into_owned()))
        })
    }

    #[inline]
    pub(super) fn may_match(&self, haystack: &[u8]) -> bool {
        match self {
            Self::Bytes(finder) => finder.find(haystack).is_some(),
            // Only `U+212A` and `U+017F` fold onto ASCII letters from outside
            // ASCII; a row containing either goes to the regex unfiltered.
            Self::AsciiCi(needle) => {
                needle.contains_ascii_ci(haystack)
                    || (needle.needs_unicode_fallback && has_unicode_ascii_fold_partner(haystack))
            }
        }
    }
}

/// True iff `bytes` (valid UTF-8) contains `U+212A` KELVIN SIGN (`E2 84 AA`,
/// folds to `k`) or `U+017F` LATIN SMALL LETTER LONG S (`C5 BF`, folds to `s`),
/// the only two non-ASCII characters whose simple case folding is an ASCII letter.
#[inline]
pub(super) fn has_unicode_ascii_fold_partner(bytes: &[u8]) -> bool {
    let mut at = 0;
    while let Some(found) = memchr::memchr2(0xE2, 0xC5, &bytes[at..]) {
        let lead = at + found;
        let rest = &bytes[lead + 1..];
        if (bytes[lead] == 0xE2 && rest.starts_with(&[0x84, 0xAA]))
            || (bytes[lead] == 0xC5 && rest.first() == Some(&0xBF))
        {
            return true;
        }
        at = lead + 1;
    }
    false
}

/// Rows evaluated with the prefilter before its pass rate is judged.
const PREFILTER_PROBE_ROWS: u32 = 1024;

/// Per-batch evaluation of "prefilter, then regex" that stops prefiltering when
/// it does not pay: if more than half of the first [`PREFILTER_PROBE_ROWS`] rows
/// pass, the rest of the batch goes straight to the regex.
pub(super) struct PrefilteredEval<'a> {
    prefilter: &'a Prefilter,
    regex: &'a Regex,
    seen: u32,
    passed: u32,
    bypass: bool,
}

impl<'a> PrefilteredEval<'a> {
    pub(super) fn new(prefilter: &'a Prefilter, regex: &'a Regex) -> Self {
        Self {
            prefilter,
            regex,
            seen: 0,
            passed: 0,
            bypass: false,
        }
    }

    /// True once the prefilter has been switched off for the rest of the batch.
    #[cfg(test)]
    pub(super) fn bypassed(&self) -> bool {
        self.bypass
    }

    #[inline]
    pub(super) fn is_match(&mut self, haystack: &str) -> bool {
        if self.bypass {
            return self.regex.is_match(haystack);
        }
        let pass = self.prefilter.may_match(haystack.as_bytes());
        self.seen += 1;
        self.passed += u32::from(pass);
        if self.seen == PREFILTER_PROBE_ROWS && self.passed > PREFILTER_PROBE_ROWS / 2 {
            self.bypass = true;
        }
        pass && self.regex.is_match(haystack)
    }
}

/// A compiled regex shared by every thread that evaluates the same matcher.
///
/// `Regex::is_match` borrows per-regex scratch space from a pool whose fast
/// path only serves the first thread that used it; every other thread takes a
/// lock per call. Batches are evaluated on many threads, so each thread keeps
/// its own clone (which shares the compiled program but owns its scratch
/// space) in a small thread-local cache and reuses it across batches.
#[derive(Debug)]
pub(super) struct SharedRegex {
    id: u64,
    regex: Regex,
}

/// Clones kept per thread; the least recently used one is dropped beyond this.
const MAX_LOCAL_REGEXES: usize = 8;

static NEXT_REGEX_ID: AtomicU64 = AtomicU64::new(0);

thread_local! {
    /// Most recently used first. Ids are never reused, so an entry can only
    /// ever belong to the regex it was cloned from.
    static LOCAL_REGEXES: RefCell<Vec<(u64, Regex)>> = const { RefCell::new(Vec::new()) };
}

impl SharedRegex {
    pub(super) fn new(regex: Regex) -> Self {
        Self {
            id: NEXT_REGEX_ID.fetch_add(1, Ordering::Relaxed),
            regex,
        }
    }

    /// The shared instance, for one-off (scalar) evaluation.
    pub(super) fn shared(&self) -> &Regex {
        &self.regex
    }

    /// Runs `f` with this thread's own clone of the regex.
    pub(super) fn with_local<R>(&self, f: impl FnOnce(&Regex) -> R) -> R {
        // The clone is taken out of the cache while `f` runs, so a nested call
        // on the same thread never observes a borrowed cache.
        let cached = LOCAL_REGEXES
            .try_with(|cache| {
                let mut cache = cache.borrow_mut();
                let at = cache.iter().position(|(id, _)| *id == self.id)?;
                Some(cache.remove(at).1)
            })
            .ok()
            .flatten();
        let local = cached.unwrap_or_else(|| self.regex.clone());
        let result = f(&local);
        let _ = LOCAL_REGEXES.try_with(|cache| {
            let mut cache = cache.borrow_mut();
            // PERF-ALLOW(vec-front-shift): the cache holds at most MAX_LOCAL_REGEXES (8) entries.
            cache.insert(0, (self.id, local));
            cache.truncate(MAX_LOCAL_REGEXES);
        });
        result
    }
}

/// Leading rows of a batch inspected to decide whether its views repeat.
const VIEW_MEMO_SAMPLE_ROWS: usize = 512;
/// Fewer out-of-line views than this among them and no memo is used.
const VIEW_MEMO_MIN_SAMPLE: u32 = 16;
/// Slots in a [`ViewMemo`] (direct-mapped; a multiple of 64).
const VIEW_MEMO_SLOTS: usize = 256;
const _: () = assert!(
    VIEW_MEMO_SLOTS == 256,
    "`ViewMemo::slot` takes the top 8 hash bits"
);
/// The memo's hit rate is judged once per this many lookups.
const VIEW_MEMO_WINDOW: u32 = 128;
/// Fewer hits than this per window and the memo is switched off for the batch.
const VIEW_MEMO_MIN_HITS: u32 = VIEW_MEMO_WINDOW / 4;

/// Remembers the result of the row predicate for recently seen string views of
/// one `StringViewArray`.
///
/// Two equal views in the same array denote the same bytes (same length and
/// the same buffer and offset). Parquet dictionary pages decode to exactly
/// such repeated views, so on dictionary-encoded columns most rows are
/// answered from the memo. [`ViewMemo::for_views`] only hands out a memo when
/// a batch starts with repeated views, and a memo switches itself off for the
/// rest of the batch once a window of lookups stops hitting.
pub(super) struct ViewMemo {
    keys: [u128; VIEW_MEMO_SLOTS],
    /// Bit `i` set: slot `i` holds a key.
    known: [u64; VIEW_MEMO_SLOTS / 64],
    /// Bit `i`: the predicate result for the key in slot `i`.
    results: [u64; VIEW_MEMO_SLOTS / 64],
    lookups: u32,
    hits: u32,
    enabled: bool,
}

/// Inline views (at most 12 bytes) hold the string itself; evaluating them is
/// as cheap as a memo lookup, so they bypass the memo.
#[inline]
fn view_is_inline(view: u128) -> bool {
    view as u32 <= 12
}

impl ViewMemo {
    /// A memo for a batch with these views, or `None` when its leading
    /// out-of-line views do not repeat. Columns whose strings are stored once
    /// per row (plain-encoded pages, freshly built arrays) then run exactly
    /// the loop they would run without a memo.
    pub(super) fn for_views(views: &[u128]) -> Option<Self> {
        let mut probe = Self::new();
        let (mut sampled, mut repeats) = (0u32, 0u32);
        for &view in views.iter().take(VIEW_MEMO_SAMPLE_ROWS) {
            if view_is_inline(view) {
                continue;
            }
            let (slot, word, bit) = Self::slot(view);
            if probe.known[word] & bit != 0 && probe.keys[slot] == view {
                repeats += 1;
            } else {
                probe.keys[slot] = view;
                probe.known[word] |= bit;
            }
            sampled += 1;
            if sampled == VIEW_MEMO_WINDOW {
                break;
            }
        }
        (sampled >= VIEW_MEMO_MIN_SAMPLE && repeats * 4 >= sampled).then(Self::new)
    }

    /// Slot of a view, with the word and bit of its flags.
    #[inline]
    fn slot(view: u128) -> (usize, usize, u64) {
        let folded = (view as u64) ^ ((view >> 64) as u64);
        let slot = (folded.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 56) as usize;
        (slot, slot >> 6, 1u64 << (slot & 63))
    }

    pub(super) fn new() -> Self {
        Self {
            keys: [0; VIEW_MEMO_SLOTS],
            known: [0; VIEW_MEMO_SLOTS / 64],
            results: [0; VIEW_MEMO_SLOTS / 64],
            lookups: 0,
            hits: 0,
            enabled: true,
        }
    }

    /// Returns `predicate()` for the row with this `view`, reusing the answer
    /// of an earlier row with the same view when it is still in the memo.
    #[inline]
    pub(super) fn eval(&mut self, view: u128, predicate: impl FnOnce() -> bool) -> bool {
        if !self.enabled || view_is_inline(view) {
            return predicate();
        }
        let (slot, word, bit) = Self::slot(view);
        let hit = self.known[word] & bit != 0 && self.keys[slot] == view;
        let result = if hit {
            self.hits += 1;
            self.results[word] & bit != 0
        } else {
            let result = predicate();
            self.keys[slot] = view;
            self.known[word] |= bit;
            if result {
                self.results[word] |= bit;
            } else {
                self.results[word] &= !bit;
            }
            result
        };
        self.lookups += 1;
        if self.lookups == VIEW_MEMO_WINDOW {
            self.enabled = self.hits >= VIEW_MEMO_MIN_HITS;
            self.lookups = 0;
            self.hits = 0;
        }
        result
    }

    /// Fallible variant of [`Self::eval`]; errors are not remembered.
    #[inline]
    pub(super) fn try_eval<E>(
        &mut self,
        view: u128,
        predicate: impl FnOnce() -> Result<bool, E>,
    ) -> Result<bool, E> {
        let mut error = None;
        let result = self.eval(view, || match predicate() {
            Ok(result) => result,
            Err(e) => {
                error = Some(e);
                false
            }
        });
        match error {
            // The slot now holds a placeholder for this view: forget it.
            Some(e) => {
                self.known = [0; VIEW_MEMO_SLOTS / 64];
                Err(e)
            }
            None => Ok(result),
        }
    }
}
