//! Frozen per capture. Only selected transcript text and preview offsets leave this module.
use std::collections::{BTreeMap, VecDeque};
use std::ops::Range;

use unicode_segmentation::{GraphemeCursor, GraphemeIndices, UnicodeSegmentation};

use super::corrections::{changes, Corrections, Published, Window, Winner};
use super::TRANSCRIPTION_GAP;
use crate::storage::MAX_TRANSCRIPT_BYTES;

pub(super) const PREVIEW_BYTES: usize = 16_384;
pub(super) const PREVIEW_WORDS: usize = 768;
pub(super) const PREVIEW_RANGES: usize = 256;

pub(crate) fn source_key(text: &str) -> String {
    text.trim().to_lowercase()
}

#[derive(Default)]
struct Prefix {
    next: BTreeMap<char, Prefix>,
    endings: Vec<(String, String)>,
}

#[derive(Default)]
pub(crate) struct Matcher(Prefix);

impl std::fmt::Debug for Matcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Matcher")
    }
}

// Rust lowercases capital sigma contextually. Share the branch, then verify
// the exact source key at the original grapheme boundary.
fn branch(c: char) -> char {
    if c == 'ς' {
        'σ'
    } else {
        c
    }
}

fn word(grapheme: &str) -> bool {
    grapheme.chars().any(|c| c.is_alphanumeric() || c == '_')
}

impl Matcher {
    pub(crate) fn compile<'a>(rules: impl IntoIterator<Item = (&'a str, &'a str)>) -> Self {
        let mut matcher = Self::default();
        for (source, write) in rules {
            let key = source_key(source);
            let mut node = &mut matcher.0;
            for c in key.chars() {
                node = node.next.entry(branch(c)).or_default();
            }
            node.endings.push((key, write.to_owned()));
        }
        matcher
    }

    pub(super) fn enabled(&self) -> bool {
        !self.0.next.is_empty()
    }

    fn longest(
        &self,
        input: &str,
        start: usize,
        mut chars: GraphemeIndices<'_>,
    ) -> Option<(usize, &str)> {
        let mut node = &self.0;
        let mut best = None;
        let mut sigma = false;
        while let Some((offset, grapheme)) = chars.next() {
            for c in grapheme.chars().flat_map(char::to_lowercase) {
                sigma |= branch(c) == 'σ';
                let Some(next) = node.next.get(&branch(c)) else {
                    return best;
                };
                node = next;
            }
            if !node.endings.is_empty() && !chars.clone().next().is_some_and(|(_, next)| word(next))
            {
                let end = offset + grapheme.len();
                let key = sigma.then(|| source_key(&input[start..end]));
                if let Some((_, write)) = node
                    .endings
                    .iter()
                    .find(|(source, _)| key.as_ref().is_none_or(|k| k == source))
                {
                    best = Some((end, write.as_str()));
                }
            }
            if node.next.is_empty() {
                break;
            }
        }
        best
    }

    fn speech(&self, input: &str, base: usize, out: &mut Output) -> Result<(), OutputError> {
        let mut chars = input.grapheme_indices(true);
        let mut previous_word = false;
        let mut copied = 0;
        while let Some((start, grapheme)) = chars.clone().next() {
            if start >= copied && !previous_word {
                if let Some((end, write)) = self.longest(input, start, chars.clone()) {
                    out.push(&input[copied..start])?;
                    out.push(write)?;
                    let offset = out.preview.as_ref().map_or(0, |p| p.discarded) + out.text.len()
                        - write.len();
                    if out.track_all || &input[start..end] != write {
                        if !out.track_all && out.winners.len() == PREVIEW_RANGES {
                            out.winners.pop_front();
                        }
                        out.winners.push_back(Winner {
                            raw: base + start..base + end,
                            output: offset..offset + write.len(),
                        });
                    }
                    if let Some(preview) = &mut out.preview {
                        // Retain the winning source when the raw window would
                        // otherwise start inside it and change the next match.
                        if base + start < preview.raw_start && base + end > preview.raw_start {
                            preview.raw_start = base + start;
                        }
                        changed_words(&input[start..end], write, offset, &mut preview.ranges);
                    } else if !out.track_all {
                        out.writes
                            .push(out.text.len() - write.len()..out.text.len());
                    }
                    copied = end;
                }
            }
            previous_word = word(grapheme);
            chars.next();
        }
        out.push(&input[copied..])
    }

    fn render(
        &self,
        raw: &str,
        gaps: &[Range<usize>],
        mut out: Output,
    ) -> Result<Output, OutputError> {
        let mut start = 0;
        for gap in gaps {
            self.speech(&raw[start..gap.start], start, &mut out)?;
            out.push(&raw[gap.clone()])?;
            let end = out.preview.as_ref().map_or(0, |p| p.discarded) + out.text.len();
            out.gaps.push(end - gap.len()..end);
            start = gap.end;
        }
        self.speech(&raw[start..], start, &mut out)?;
        Ok(out)
    }

    /// Shows one stretch of live text by itself, with the byte ranges of its changed words. Text
    /// that cannot be shown changed stays as it is.
    pub(super) fn shown(&self, raw: &str) -> (String, VecDeque<Range<usize>>) {
        let preview = Some(Preview::default());
        let output = Output {
            preview,
            ..Default::default()
        };
        match self.render(raw, &[], output) {
            Ok(Output {
                text,
                preview: Some(preview),
                ..
            }) if preview.discarded == 0 => (text, preview.ranges),
            _ => (raw.to_owned(), VecDeque::new()),
        }
    }

    pub(super) fn mapped(
        &self,
        raw: &str,
        gaps: &[Range<usize>],
    ) -> Option<(String, VecDeque<Winner>, Vec<Range<usize>>)> {
        let out = self
            .render(
                raw,
                gaps,
                Output {
                    track_all: true,
                    ..Default::default()
                },
            )
            .ok()?;
        Some((out.text, out.winners, out.gaps))
    }

    #[cfg(test)]
    pub(crate) fn apply_final(
        &self,
        text: &mut String,
        gaps: &[Range<usize>],
    ) -> Option<Vec<Range<usize>>> {
        self.final_with_offsets(text, gaps, &Published::default(), &mut None)
    }

    pub(super) fn final_with_offsets(
        &self,
        text: &mut String,
        gaps: &[Range<usize>],
        published: &Published,
        corrections: &mut Option<Corrections>,
    ) -> Option<Vec<Range<usize>>> {
        if text.len() > MAX_TRANSCRIPT_BYTES {
            return None;
        }
        if !self.enabled() {
            return Some(Vec::new());
        }
        let result = self.render(text, gaps, Output::default()).ok()?;
        if !result.winners.is_empty() {
            let cut = window_start(&result.text, &result.gaps, 0);
            *corrections = published.replacements(
                &Window {
                    raw: text,
                    text: &result.text[cut..],
                    winners: &result.winners,
                    cut,
                    base: 0,
                },
                result.text[..cut].encode_utf16().count(),
            );
        }
        *text = result.text;
        Some(result.writes)
    }
}

enum OutputError {
    TooLong,
    Nul,
}

#[derive(Default)]
struct Output {
    track_all: bool,
    winners: VecDeque<Winner>,
    gaps: Vec<Range<usize>>,
    writes: Vec<Range<usize>>,
    text: String,
    preview: Option<Preview>,
}

#[derive(Default)]
struct Preview {
    raw_start: usize,
    first_piece: bool,
    discarded: usize,
    ranges: VecDeque<Range<usize>>,
}

impl Output {
    fn push(&mut self, text: &str) -> Result<(), OutputError> {
        if let Some(preview) = &mut self.preview {
            if preview.first_piece && self.text.len() + text.len() > PREVIEW_BYTES {
                return Err(OutputError::TooLong);
            }
            // Keep one full window plus slack. Absolute offsets survive
            // compaction, so even highly expanded input needs bounded space.
            if self.text.len() > 2 * PREVIEW_BYTES {
                let drop = self
                    .text
                    .floor_char_boundary(self.text.len() - PREVIEW_BYTES);
                self.text.drain(..drop);
                preview.discarded += drop;
            }
        } else if text.len() > MAX_TRANSCRIPT_BYTES - self.text.len() {
            return Err(OutputError::TooLong);
        }
        if text.contains('\0') {
            return Err(OutputError::Nul);
        }
        self.text.push_str(text);
        Ok(())
    }
}

// Each side is a single bounded rule. Align exact words so that inserting or
// removing a word in a phrase doesn't highlight the unchanged suffix.
fn changed_words(source: &str, write: &str, offset: usize, ranges: &mut VecDeque<Range<usize>>) {
    if source == write {
        return;
    }
    let before: Vec<_> = source.split_whitespace().collect();
    let after: Vec<_> = write.split_whitespace().collect();
    changes(&before, &after, |_, dest| {
        for token in &after[dest] {
            let start = offset + (token.as_ptr() as usize - write.as_ptr() as usize);
            if ranges.len() == PREVIEW_RANGES {
                ranges.pop_front();
            }
            ranges.push_back(start..start + token.len());
        }
    });
}

#[derive(Default)]
pub(super) struct Transcript {
    base: usize,
    pub text: String,
    pub gaps: Vec<Range<usize>>,
}

impl Transcript {
    pub fn append(&mut self, piece: &str, gap: bool) {
        if piece.is_empty() {
            return;
        }
        if !self.text.is_empty() {
            self.text.push(' ');
        }
        let start = self.text.len();
        self.text.push_str(piece);
        if gap {
            self.gaps.push(start..self.text.len());
        }
    }

    #[cfg(test)]
    pub fn preview(
        &mut self,
        matcher: &Matcher,
        chunk: Option<&str>,
    ) -> Option<(String, Vec<Range<usize>>)> {
        self.publish(matcher, chunk, 0, &mut Published::default(), &mut None)
    }

    pub fn publish(
        &mut self,
        matcher: &Matcher,
        chunk: Option<&str>,
        ordinal: u32,
        published: &mut Published,
        corrections: &mut Option<Corrections>,
    ) -> Option<(String, Vec<Range<usize>>)> {
        let gap = chunk.is_none();
        let chunk = chunk.unwrap_or(TRANSCRIPTION_GAP);
        if chunk.len() > PREVIEW_BYTES
            || chunk.split_whitespace().nth(PREVIEW_WORDS).is_some()
            || chunk.contains('\0')
        {
            // A skipped piece must never join the speech on either side.
            *self = Self {
                base: crate::storage::MAX_TRANSCRIPT_BYTES + 1,
                ..Default::default()
            };
            return None;
        }
        let start = self.gaps.last().map_or(0, |gap| gap.end);
        let delta = if gap {
            chunk.to_string()
        } else {
            super::clean_seam(self.text[start..].trim_start(), chunk)
        };
        if delta.is_empty() {
            return None;
        }
        let first_piece = self.text.is_empty();
        self.append(&delta, gap);
        let raw_start = window_start(&self.text, &self.gaps, 0);
        let out = matcher.render(
            &self.text,
            &self.gaps,
            Output {
                preview: Some(Preview {
                    raw_start,
                    first_piece,
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        let output = match out {
            Ok(output) => output,
            Err(OutputError::TooLong) => {
                *self = Self {
                    base: crate::storage::MAX_TRANSCRIPT_BYTES + 1,
                    ..Default::default()
                };
                return None;
            }
            Err(OutputError::Nul) => {
                self.discard_prefix(raw_start);
                return Some((self.text.clone(), Vec::new()));
            }
        };
        let preview = output.preview?;
        let cut = window_start(&output.text, &output.gaps, preview.discarded);
        let start = preview.raw_start;
        let offset = preview.discarded + cut;
        let snapshot = preview.snapshot(output.text, cut);
        if let Some((text, _)) = &snapshot {
            let window = Window {
                raw: &self.text,
                text,
                winners: &output.winners,
                cut: offset,
                base: self.base,
            };
            *corrections = published.replacements(&window, 0);
            published.snapshot(ordinal, &window);
        }
        self.discard_prefix(start);
        snapshot
    }

    fn discard_prefix(&mut self, start: usize) {
        if start == 0 {
            return;
        }
        self.base += start;
        self.text.drain(..start);
        self.gaps.retain_mut(|gap| {
            if gap.end <= start {
                return false;
            }
            gap.start -= start;
            gap.end -= start;
            true
        });
    }
}

impl Preview {
    fn snapshot(self, mut text: String, cut: usize) -> Option<(String, Vec<Range<usize>>)> {
        if cut == text.len() || (self.first_piece && cut > 0) {
            return None;
        }
        text.drain(..cut);
        let offset = self.discarded + cut;
        let mut ranges: Vec<_> = self
            .ranges
            .into_iter()
            .filter(|range| range.start >= offset)
            .collect();
        for range in &mut ranges {
            *range = range.start - offset..range.end - offset;
        }
        to_utf16(&text, &mut ranges);
        Some((text, ranges))
    }
}

/// Turns ordered byte ranges of `text` into the UTF-16 ranges a window counts in.
pub(super) fn to_utf16(text: &str, ranges: &mut [Range<usize>]) {
    let mut cursor = 0;
    let mut units = 0;
    for range in ranges {
        for pos in [&mut range.start, &mut range.end] {
            units += text[cursor..*pos].encode_utf16().count();
            cursor = *pos;
            *pos = units;
        }
    }
}

// Publish complete trailing words. A whitespace character may itself be
// followed by combining marks, and the two words of a generated gap are atomic.
pub(super) fn window_start(text: &str, gaps: &[Range<usize>], discarded: usize) -> usize {
    if discarded == 0
        && text.len() <= PREVIEW_BYTES
        && text.split_whitespace().nth(PREVIEW_WORDS).is_none()
    {
        return 0;
    }
    let mut start = text.len();
    for token in text.split_whitespace().rev().take(PREVIEW_WORDS) {
        let at = token.as_ptr() as usize - text.as_ptr() as usize;
        if text.len() - at > PREVIEW_BYTES {
            break;
        }
        start = at;
    }
    for token in text[start..].split_whitespace() {
        let at = token.as_ptr() as usize - text.as_ptr() as usize;
        let absolute = discarded + at;
        if at > 0
            && !gaps
                .iter()
                .any(|gap| gap.start < absolute && absolute < gap.end)
            && GraphemeCursor::new(at, text.len(), true).is_boundary(text, 0) == Ok(true)
        {
            return at;
        }
    }
    text.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_boundaries_longest_first_and_unicode_expansion() {
        let matcher = Matcher::compile([
            (" Echo ", "short"),
            ("echo studio", "Exact  $1\\ "),
            ("exact", "cascade"),
            ("a  b", "double"),
            ("C++", "cpp"),
            ("İ", "expanded"),
            ("i", "single"),
            ("e", "base"),
            ("👩", "woman"),
            ("ος", "final"),
            ("οσ", "normal"),
        ]);
        let mut text = "ECHO studio! Echo_echo 2echo echolocation echo. a b a  b (C++), i İ i\u{307} e\u{301} e 👩‍💻 👩 ΟΣ οσ".to_owned();
        matcher.apply_final(&mut text, &[]);
        assert_eq!(text, "Exact  $1\\ ! Echo_echo 2echo echolocation short. a b double (cpp), single expanded expanded e\u{301} base 👩‍💻 woman final normal");
        assert!(!format!("{matcher:?}").contains("short"));
    }

    #[test]
    fn rolling_previews_emphasize_the_newest_changes_in_utf16() {
        let matcher = Matcher::compile([("x", "🎧")]);
        let mut raw = Transcript::default();
        for count in [300, 600, 768] {
            let (text, ranges) = raw.preview(&matcher, Some(&"x ".repeat(300))).unwrap();
            assert_eq!(text, "🎧 ".repeat(count).trim_end());
            assert_eq!(
                ranges,
                ((count - 256)..count)
                    .map(|i| i * 3..i * 3 + 2)
                    .collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn rolling_previews_preserve_greedy_matches_seams_and_generated_gaps() {
        let matcher = Matcher::compile([
            ("a b", "pair"),
            ("b a", "wrong"),
            ("pair", "cascade"),
            ("gap", "wrong"),
            ("echo studio", "Echo studio"),
        ]);
        let mut raw = Transcript::default();
        raw.preview(&matcher, Some(&"a b ".repeat(384))).unwrap();
        for chunk in [
            Some("a"),
            Some("b"),
            None,
            Some("alpha beta echo"),
            Some("alpha beta echo"),
            Some("studio"),
        ] {
            let (text, _) = raw.preview(&matcher, chunk).unwrap();
            assert!(!text.contains("wrong") && !text.contains("cascade"));
            assert!(text.starts_with("pair "));
            if chunk == Some("studio") {
                assert!(text
                    .ends_with("pair [Transcription gap] alpha beta echo alpha beta Echo studio"));
            }
        }
    }

    #[test]
    fn rolling_previews_avoid_partial_gaps_and_graphemes_at_the_left_edge() {
        let matcher = Matcher::compile([("gap", "wrong"), ("\u{301}x", "wrong")]);
        for prefix in [None, Some("before \u{301}x")] {
            let mut raw = Transcript::default();
            raw.preview(&matcher, prefix).unwrap();
            let tail = "word ".repeat(767);
            let (text, ranges) = raw.preview(&matcher, Some(&tail)).unwrap();
            assert_eq!(text, tail.trim_end());
            assert!(ranges.is_empty());
            let (text, _) = raw.preview(&matcher, Some("again")).unwrap();
            assert_eq!(text, format!("{tail}again"));
        }
    }

    #[test]
    fn rolling_previews_rebase_ranges_after_repeated_expansion() {
        let write = "🦀".repeat(31);
        let matcher = Matcher::compile([("x", write.as_str())]);
        let mut raw = Transcript::default();
        for i in 0..6 {
            let (text, ranges) = raw.preview(&matcher, Some(&"x ".repeat(100))).unwrap();
            let count = if i == 0 { 100 } else { 131 };
            assert_eq!(text, format!("{write} ").repeat(count).trim_end());
            assert_eq!(
                ranges,
                (0..count).map(|j| j * 63..j * 63 + 62).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn oversized_or_unsafe_substitutions_fall_back_atomically() {
        let large = "x".repeat(128);
        let matcher = Matcher::compile([("a", large.as_str()), ("b", "unsafe\0value")]);
        assert_eq!(
            Transcript::default().preview(&matcher, Some("a b")),
            Some(("a b".into(), vec![]))
        );
        let mut raw = Transcript::default();
        assert!(raw.preview(&matcher, Some(&"a ".repeat(200))).is_none());
        assert_eq!(
            raw.preview(&matcher, Some("next")),
            Some(("next".into(), vec![]))
        );
        for input in ["a b".into(), "a ".repeat(8000)] {
            let mut text = input.clone();
            matcher.apply_final(&mut text, &[]);
            assert_eq!(text, input);
        }
    }

    #[test]
    #[ignore = "release timing on the reference Mac"]
    fn benchmark_replacements() {
        use std::hint::black_box;
        use std::time::Instant;
        let input = concat!(
            "I met with the echo studio team on Monday to review our first round of feedback. ",
            "The biggest request was a simpler way to add project names without training a new model. ",
            "We tried echo on a call with the design team and opened the notes in visual studio code. ",
            "The first draft looked good, but the punctuation around product names still needed some work. ",
            "Please send the next build to the people who tested it last week, then ask them to try another recording. ",
            "We need a few examples in Spanish and one with a long pause between sentences. ",
            "After lunch I will check the history view in echo studio, compare the copied text with the preview, ",
            "and write up the results for Friday. If the test goes well we can share the build with the rest of the team next week."
        );
        let mut rules: Vec<_> = (0..196)
            .map(|i| (format!("echo project {i}"), format!("Project {i}")))
            .collect();
        rules.extend([
            ("echo".into(), "Echo".into()),
            ("echo studio".into(), "Echo Studio".into()),
            ("visual studio".into(), "Visual Studio".into()),
            ("visual studio code".into(), "VS Code".into()),
        ]);
        let start = Instant::now();
        let matcher = Matcher::compile(rules.iter().map(|(s, w)| (s.as_str(), w.as_str())));
        let preparation = start.elapsed();
        let mut samples = Vec::new();
        let mut preview = Vec::new();
        for i in 0..1100 {
            let mut text = black_box(input.to_owned());
            let start = Instant::now();
            black_box(&matcher).apply_final(&mut text, &[]);
            let elapsed = start.elapsed();
            assert!(black_box(&text).contains("VS Code"));
            let mut raw = Transcript::default();
            let start = Instant::now();
            let snapshot = raw.preview(black_box(&matcher), Some(input)).unwrap();
            let preview_elapsed = start.elapsed();
            assert_eq!(black_box(snapshot.0), text);
            if i >= 100 {
                samples.push(elapsed);
                preview.push(preview_elapsed);
            }
        }
        samples.sort_unstable();
        preview.sort_unstable();
        println!("rules={} bytes={} words={} preparation={preparation:?} warmup=100 iterations=1000 final median={:?} p95={:?} preview median={:?} p95={:?}", rules.len(), input.len(), input.split_whitespace().count(), samples[500], samples[949], preview[500], preview[949]);
    }
}

#[cfg(test)]
mod provenance {
    use super::*;
    use serde_json::json;

    #[test]
    fn attached_punctuation_preserves_later_polish_offsets_without_guessing_a_raw_source() {
        let matcher = Matcher::compile([("git hub", "GitHub")]);
        let mut published = Published::default();
        let mut text = "🎧 open git hub. thanks".to_owned();
        let (preview, _) = Transcript::default()
            .publish(&matcher, Some(&text), 3, &mut published, &mut None)
            .unwrap();
        assert_eq!(preview, "🎧 open GitHub. thanks");
        let mut original = None;
        matcher
            .final_with_offsets(&mut text, &[], &published, &mut original)
            .unwrap();
        assert_eq!(text, preview);
        let result = published.compose(&text, "🎧 open GitHub. Thanks.", original.as_ref());
        assert_eq!(
            serde_json::to_value(result).unwrap(),
            json!({"baseOrdinal":3,"tailStart":0,"edits":[
                {"start":8,"end":15},
                {"start":16,"end":23,"fromStart":16,"fromEnd":22}
            ]})
        );
    }

    #[test]
    fn offsets_anchor_the_last_occurrence_and_exclude_cut_words_and_protected_literals() {
        let matcher = Matcher::compile([("git hub", "GitHub"), ("keep", "keep")]);
        let mut published = Published::default();
        let mut rolling = Transcript::default();
        let mut edits = None;
        rolling
            .publish(
                &matcher,
                Some("🎧 keep git git"),
                4,
                &mut published,
                &mut edits,
            )
            .unwrap();
        assert!(edits.is_none());
        rolling
            .publish(&matcher, Some("hub"), 5, &mut published, &mut edits)
            .unwrap();
        assert_eq!(
            serde_json::to_value(&edits).unwrap(),
            json!({"baseOrdinal":4,"tailStart":0,"edits":[{"start":12,"end":18,"fromStart":12,"fromEnd":15}]})
        );

        let mut text = format!("{}git hub", "🎧 ".repeat(800));
        matcher
            .final_with_offsets(&mut text, &[], &published, &mut edits)
            .unwrap();
        assert_eq!(
            serde_json::to_value(&edits).unwrap(),
            json!({"baseOrdinal":5,"tailStart":99,"edits":[{"start":2301,"end":2307}]})
        );
    }
}
