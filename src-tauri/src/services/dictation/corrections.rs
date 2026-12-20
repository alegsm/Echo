//! Only offsets cross IPC. The previous display is represented by per-capture
//! fingerprints, with raw positions so repeated words cannot trade places.
use super::replacements::{PREVIEW_RANGES, PREVIEW_WORDS};
use serde::Serialize;
use std::{
    collections::VecDeque,
    hash::{BuildHasher, RandomState},
    ops::Range,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Corrections {
    #[serde(skip_serializing_if = "Option::is_none")]
    base_ordinal: Option<u32>,
    tail_start: usize,
    edits: Vec<Edit>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Edit {
    start: usize,
    end: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    from_start: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    from_end: Option<usize>,
}

impl Edit {
    fn new(to: Range<usize>, from: Option<Range<usize>>) -> Self {
        Self {
            start: to.start,
            end: to.end,
            from_start: from.as_ref().map(|r| r.start),
            from_end: from.map(|r| r.end),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Choices {
    pub(crate) original: Option<Corrections>,
    pub(crate) polished: Option<Corrections>,
}

pub(super) struct Winner {
    pub raw: Range<usize>,
    pub output: Range<usize>,
}

#[derive(Clone)]
struct Word {
    key: u64,
    units: Range<usize>,
}

#[derive(Clone)]
struct RawWord {
    index: usize,
    raw: Range<usize>,
    raw_key: u64,
}

#[derive(Default, Clone)]
pub(super) struct Published {
    keys: RandomState,
    ordinal: Option<u32>,
    words: Vec<Word>,
    raw_words: Vec<RawWord>,
    bytes: usize,
    units: usize,
}

fn tokens(text: &str) -> impl DoubleEndedIterator<Item = Range<usize>> + '_ {
    text.split_whitespace().map(|s| {
        let i = s.as_ptr() as usize - text.as_ptr() as usize;
        i..i + s.len()
    })
}

fn units(text: &str, span: Range<usize>) -> Range<usize> {
    let start = text[..span.start].encode_utf16().count();
    start..start + text[span].encode_utf16().count()
}

fn block(words: &[Range<usize>], range: Range<usize>, end: usize) -> Range<usize> {
    if range.is_empty() {
        let at = words.get(range.start).map_or(end, |w| w.start);
        return at..at;
    }
    words[range.start].start..words[range.end - 1].end
}

// Both inputs are one bounded literal rule.
pub(super) fn changes<T: Eq>(
    before: &[T],
    after: &[T],
    mut emit: impl FnMut(Range<usize>, Range<usize>),
) {
    let stride = after.len() + 1;
    let mut lengths = vec![0u16; (before.len() + 1) * stride];
    for i in (0..before.len()).rev() {
        for j in (0..after.len()).rev() {
            let k = i * stride + j;
            lengths[k] = if before[i] == after[j] {
                1 + lengths[k + stride + 1]
            } else {
                lengths[k + stride].max(lengths[k + 1])
            };
        }
    }
    let (mut i, mut j, mut a, mut b) = (0, 0, 0, 0);
    while i < before.len() && j < after.len() {
        let k = i * stride + j;
        if before[i] == after[j] {
            if i > a || j > b {
                emit(a..i, b..j);
            }
            i += 1;
            j += 1;
            a = i;
            b = j;
        } else if lengths[k + stride] >= lengths[k + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
    if a < before.len() || b < after.len() {
        emit(a..before.len(), b..after.len());
    }
}

impl Published {
    // The non-matcher path still publishes deltas. Only Polish can use this
    // base, and only for a complete input within the policy's byte limit.
    pub fn append(&mut self, ordinal: u32, text: &str) {
        let gap = usize::from(self.ordinal.is_some());
        self.ordinal = Some(ordinal);
        let start = self.bytes + gap;
        self.bytes = start + text.len();
        if self.bytes > super::super::polish::MAX_BYTES {
            self.words.clear();
            return;
        }
        for span in tokens(text) {
            let key = self.keys.hash_one(&text[span.clone()]);
            let offset = units(text, span.clone());
            self.words.push(Word {
                key,
                units: self.units + gap + offset.start..self.units + gap + offset.end,
            });
        }
        self.units += gap + text.encode_utf16().count();
    }

    pub fn snapshot(&mut self, ordinal: u32, window: &Window<'_>) {
        self.ordinal = Some(ordinal);
        self.words.clear();
        self.raw_words.clear();
        let mut cursor = 0;
        let mut count = 0;
        for (index, span) in tokens(window.text).take(PREVIEW_WORDS).enumerate() {
            count += window.text[cursor..span.start].encode_utf16().count();
            let start = count;
            count += window.text[span.clone()].encode_utf16().count();
            cursor = span.end;
            // Polish aligns every displayed token. A token spanning a write
            // and punctuation has no single raw span for the matcher.
            self.words.push(Word {
                key: self.keys.hash_one(&window.text[span.clone()]),
                units: start..count,
            });
            let Some(raw) = window.raw_span(span) else {
                continue;
            };
            let Some(source) = window.raw.get(raw.clone()) else {
                continue;
            };
            self.raw_words.push(RawWord {
                index,
                raw: window.base + raw.start..window.base + raw.end,
                raw_key: self.keys.hash_one(source),
            });
        }
    }

    pub fn replacements(&self, window: &Window<'_>, tail_start: usize) -> Option<Corrections> {
        let mut edits = VecDeque::new();
        for winner in window.winners {
            if winner.output.start < window.cut {
                continue;
            }
            let offset = winner.output.start - window.cut;
            let write = &window.text[offset..winner.output.end - window.cut];
            let source = &window.raw[winner.raw.clone()];
            let base = window.base + winner.raw.start;
            let first = self.raw_words.partition_point(|w| w.raw.end <= base);
            let old = &self.raw_words[first..];
            let mut old = &old[..old.partition_point(|w| w.raw.start < base + source.len())];
            // Require the exact ordered occurrence, including its raw spelling.
            // A repair, a cut phrase or a different earlier occurrence cannot
            // authorize red on an unrelated word.
            let bad_neighbor = first
                .checked_sub(1)
                .and_then(|i| self.raw_words.get(i))
                .filter(|w| w.raw.start >= window.base)
                .is_some_and(|w| {
                    window
                        .raw
                        .get(w.raw.start - window.base..w.raw.end - window.base)
                        .is_none_or(|s| self.keys.hash_one(s) != w.raw_key)
                });
            if !old.is_empty()
                && (bad_neighbor
                    || old[0].raw.start != base
                    || old.iter().enumerate().any(|(i, w)| {
                        w.index != old[0].index + i
                            || w.raw.end > base + source.len()
                            || source
                                .get(w.raw.start - base..w.raw.end - base)
                                .is_none_or(|s| self.keys.hash_one(s) != w.raw_key)
                    }))
            {
                old = &[];
            }
            let covered = old.last().map_or(0, |w| w.raw.end - base);
            let displayed = old.first().map_or(&[][..], |first| {
                &self.words[first.index..first.index + old.len()]
            });
            let mut before: Vec<_> = displayed.iter().map(|w| w.key).collect();
            before.extend(
                source[covered..]
                    .split_whitespace()
                    .map(|s| self.keys.hash_one(s)),
            );
            let after: Vec<_> = write
                .split_whitespace()
                .map(|s| self.keys.hash_one(s))
                .collect();
            let spans: Vec<_> = tokens(write).collect();
            changes(&before, &after, |from, to| {
                let from_end = from.end.min(displayed.len());
                let outgoing = (from.start < from_end)
                    .then(|| displayed[from.start].units.start..displayed[from_end - 1].units.end);
                if to.is_empty() && outgoing.is_none() {
                    return;
                }
                let range = block(&spans, to, write.len());
                let target = units(window.text, offset + range.start..offset + range.end);
                if edits.len() == PREVIEW_RANGES {
                    edits.pop_front();
                }
                edits.push_back(Edit::new(target, outgoing));
            });
        }
        self.finish(edits.into(), tail_start)
    }

    fn finish(&self, mut edits: Vec<Edit>, tail_start: usize) -> Option<Corrections> {
        if edits.is_empty() {
            return None;
        }
        edits.drain(..edits.len().saturating_sub(PREVIEW_RANGES));
        Some(Corrections {
            base_ordinal: self.ordinal,
            tail_start,
            edits,
        })
    }

    // Polish never inserts or reorders tokens. Its validated skips identify
    // the retained occurrence even when adjacent words also changed spelling.
    pub fn compose(
        &self,
        input: &str,
        accepted: &str,
        skipped: &[usize],
        original: Option<&Corrections>,
    ) -> Option<Corrections> {
        let old: Vec<_> = tokens(input).map(|s| units(input, s)).collect();
        let new: Vec<_> = tokens(accepted).map(|s| units(accepted, s)).collect();
        let end = accepted.encode_utf16().count();
        let mut edits = Vec::new();
        let mut after = accepted.split_whitespace();
        let mut omissions = skipped.iter().copied().peekable();
        let mut j = 0;
        // A release-tail Replacement can consume a published word and leave
        // an identical, unpublished occurrence at that index. Its source
        // proof takes precedence over matching prefix fingerprints.
        let replaced = original.and_then(|c| c.edits.iter().find_map(|edit| edit.from_start));
        let mut verified = true;
        for (i, word) in input.split_whitespace().enumerate() {
            verified &= self.words.get(i).is_some_and(|w| {
                replaced.is_none_or(|start| w.units.end <= start)
                    && w.key == self.keys.hash_one(word)
            });
            let source = verified.then(|| self.words[i].units.clone());
            if omissions.next_if_eq(&i).is_some() {
                if source.is_some() {
                    edits.push(Edit::new(block(&new, j..j, end), source));
                }
                continue;
            }
            if word != after.next()? {
                edits.push(Edit::new(new[j].clone(), source));
            }
            j += 1;
        }

        // A protected write cannot contain a skip. Shift both boundaries
        // by the number of preceding deletions, including for empty writes.
        let rebase = |i| i - skipped.partition_point(|&k| k < i);
        for edit in original.into_iter().flat_map(|c| &c.edits) {
            let start = rebase(old.partition_point(|span| span.end <= edit.start));
            let stop = rebase(old.partition_point(|span| span.start < edit.end));
            if start <= stop && stop <= new.len() {
                edits.push(Edit::new(
                    block(&new, start..stop, end),
                    edit.from_start.zip(edit.from_end).map(|(a, b)| a..b),
                ));
            }
        }
        edits.sort_by_key(|e| (e.start, e.end));
        edits.dedup_by(|later, earlier| {
            if later.start >= earlier.end {
                return false;
            }
            earlier.end = earlier.end.max(later.end);
            if earlier.from_start.is_none() {
                earlier.from_start = later.from_start;
                earlier.from_end = later.from_end;
            }
            true
        });
        self.finish(edits, 0)
    }
}

pub(super) struct Window<'a> {
    pub raw: &'a str,
    pub text: &'a str,
    pub winners: &'a VecDeque<Winner>,
    pub cut: usize,
    pub base: usize,
}

impl Window<'_> {
    // Map from the right so discarded matches before the window are irrelevant.
    fn raw_span(&self, span: Range<usize>) -> Option<Range<usize>> {
        let start = self.cut + span.start;
        let end = self.cut + span.end;
        if self.winners.len() == PREVIEW_RANGES && start < self.winners[0].output.start {
            return None;
        }
        let i = self.winners.partition_point(|m| m.output.end <= start);
        let (out, raw) = if let Some(m) = self.winners.get(i) {
            if m.output.start < end {
                return (start >= m.output.start
                    && end <= m.output.end
                    && m.output.start >= self.cut)
                    .then(|| m.raw.clone());
            }
            (m.output.start, m.raw.start)
        } else {
            (self.cut + self.text.len(), self.raw.len())
        };
        Some(raw.checked_sub(out - start)?..raw.checked_sub(out - end)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_a_verified_deletion_can_share_the_start_of_a_changed_neighbour() {
        let mut published = Published::default();
        published.append(2, "um, we should");
        let result = published.compose("um, we should uh leave", "We should leave.", &[0, 3], None);
        assert_eq!(
            serde_json::to_value(result).unwrap(),
            json!({"baseOrdinal":2,"tailStart":0,"edits":[
                {"start":0,"end":0,"fromStart":0,"fromEnd":3},
                {"start":0,"end":2,"fromStart":4,"fromEnd":6},
                {"start":10,"end":16}
            ]})
        );
    }

    #[test]
    fn a_replacement_deletion_cannot_also_identify_a_later_matching_pause() {
        let mut published = Published::default();
        published.append(2, "We should um");
        // The release-tail rule removed the published "um". A second "um"
        // in the unpublished tail now occupies exactly the same offset.
        let original = published.finish(vec![Edit::new(9..9, Some(10..12))], 0);
        let result = published.compose(
            "We should um leave",
            "We should leave",
            &[2],
            original.as_ref(),
        );
        assert_eq!(
            serde_json::to_value(result).unwrap(),
            json!({"baseOrdinal":2,"tailStart":0,"edits":[
                {"start":10,"end":10,"fromStart":10,"fromEnd":12}
            ]})
        );
    }

    #[test]
    fn punctuation_on_a_final_replacement_keeps_one_source_and_one_destination() {
        let mut published = Published::default();
        published.append(7, "we meet at git");
        let original = published.finish(vec![Edit::new(11..17, Some(11..14))], 0);
        let result = published.compose(
            "we meet at GitHub",
            "We meet at GitHub.",
            &[],
            original.as_ref(),
        );
        assert_eq!(
            serde_json::to_value(result).unwrap(),
            json!({
                "baseOrdinal":7,"tailStart":0,"edits":[
                    {"start":0,"end":2,"fromStart":0,"fromEnd":2},
                    {"start":11,"end":18,"fromStart":11,"fromEnd":14}
                ]
            })
        );
    }
}
