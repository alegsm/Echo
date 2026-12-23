use crate::providers::TranscriptionResult;

pub(super) fn stitch<'a>(results: impl Iterator<Item = &'a TranscriptionResult>) -> String {
    let mut text = String::new();
    for result in results {
        let delta = clean_seam(&text, &result.transcript);
        if !delta.is_empty() {
            if !text.is_empty() {
                text.push(' ');
            }
            text.push_str(&delta);
        }
    }
    text
}

pub(super) fn strip_edge_ellipses(mut text: &str) -> &str {
    text = text.trim();
    loop {
        let stripped = text.strip_prefix('…').or_else(|| text.strip_prefix("..."));
        match stripped {
            Some(rest) => text = rest.trim_start(),
            None => break,
        }
    }
    loop {
        let stripped = text.strip_suffix('…').or_else(|| text.strip_suffix("..."));
        match stripped {
            Some(rest) => text = rest.trim_end(),
            None => break,
        }
    }
    text
}

/// Only seam edits are allowed: edge ellipses and joining case. Repeated phrases stay.
pub(super) fn clean_seam(previous: &str, chunk: &str) -> String {
    let chunk = strip_edge_ellipses(chunk);
    if !previous.is_empty() && !previous.ends_with(['.', '!', '?']) {
        if let Some(token) = chunk.split_whitespace().next() {
            let word =
                token.trim_end_matches(|c: char| !c.is_alphanumeric() && c != '\'' && c != '’');
            let lower = word.to_ascii_lowercase();
            if !word.is_empty()
                && word.as_bytes()[0].is_ascii_uppercase()
                && word.as_bytes()[1..].iter().all(u8::is_ascii_lowercase)
                && CLIP_START_FUNCTION_WORDS.contains(&lower.as_str())
            {
                return format!("{}{}", &lower[..1], &chunk[1..]);
            }
        }
    }
    chunk.to_string()
}

const CLIP_START_FUNCTION_WORDS: &[&str] = &[
    "the", "a", "an", "and", "but", "or", "so", "then", "that", "this", "these", "those", "it",
    "its", "we", "you", "they", "he", "she", "to", "of", "in", "on", "at", "for", "with", "from",
    "by", "as", "if", "when", "because", "which", "what", "there", "here", "my", "our", "your",
    "their", "is", "are", "was", "were", "be", "been", "have", "has", "had", "do", "does", "did",
    "not", "just", "also", "very", "really", "now", "like", "about", "into", "out", "up", "over",
    "after", "before", "than", "more", "some", "any", "all", "one", "two",
];

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Origin {
    Original(u32),
    Repair(u32),
    Whole,
}

pub(super) struct Piece {
    pub origin: Origin,
    pub result: std::sync::Arc<TranscriptionResult>,
    pub quiet: bool,
}

pub(super) struct Span {
    pub origin: Origin,
    pub raw: std::ops::Range<usize>,
    pub offset: usize,
    pub quiet: bool,
}

impl Span {
    pub fn whole(len: usize) -> Self {
        Self {
            origin: Origin::Whole,
            raw: 0..len,
            offset: 0,
            quiet: true,
        }
    }
}

/// Seam cleanup strips edge ellipses and can lowercase one ASCII
/// character. Surviving bytes retain their offsets in the original piece.
pub(super) fn assemble(pieces: Vec<Option<Piece>>) -> (super::Transcript, Vec<Span>) {
    let mut text = super::Transcript::default();
    let mut spans = Vec::new();
    for piece in pieces {
        let Some(piece) = piece else {
            text.append(super::TRANSCRIPTION_GAP, true);
            continue;
        };
        let input = &piece.result.transcript;
        let start = text.gaps.last().map_or(0, |gap| gap.end);
        let delta = clean_seam(text.text[start..].trim_start(), input);
        if delta.is_empty() {
            continue;
        }
        let offset = strip_edge_ellipses(input).as_ptr() as usize - input.as_ptr() as usize;
        text.append(&delta, false);
        spans.push(Span {
            origin: piece.origin,
            raw: text.text.len() - delta.len()..text.text.len(),
            offset,
            quiet: piece.quiet,
        });
    }
    (text, spans)
}
