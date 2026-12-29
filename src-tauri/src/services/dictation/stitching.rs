use crate::providers::TranscriptionResult;
use crate::storage::MAX_TRANSCRIPT_BYTES;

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

/// The pieces so far, joined in order.
#[derive(Default)]
struct Joined {
    text: super::Transcript,
    spans: Vec<Span>,
}

impl Joined {
    /// How many bytes `add` will add, with the space before them. Seam cleanup can change the case of
    /// a letter, but never the length of what `strip_edge_ellipses` leaves.
    fn growth(&self, piece: Option<&Piece>) -> usize {
        let added = piece.map_or(super::TRANSCRIPTION_GAP.len(), |piece| {
            strip_edge_ellipses(&piece.result.transcript).len()
        });
        let has_space = added > 0 && !self.text.text.is_empty();
        added + usize::from(has_space)
    }

    /// Seam cleanup strips edge ellipses and can lowercase one ASCII
    /// character. Surviving bytes retain their offsets in the original piece.
    fn add(&mut self, piece: Option<Piece>) {
        let text = &mut self.text;
        let Some(piece) = piece else {
            text.append(super::TRANSCRIPTION_GAP, true);
            return;
        };
        let input = &piece.result.transcript;
        let start = text.gaps.last().map_or(0, |gap| gap.end);
        let delta = clean_seam(text.text[start..].trim_start(), input);
        if delta.is_empty() {
            return;
        }
        let offset = strip_edge_ellipses(input).as_ptr() as usize - input.as_ptr() as usize;
        text.append(&delta, false);
        self.spans.push(Span {
            origin: piece.origin,
            raw: text.text.len() - delta.len()..text.text.len(),
            offset,
            quiet: piece.quiet,
        });
    }
}

/// The same text as `assemble`, if a transcript may be that long. A piece that is too much is not
/// even joined, and nothing is when the pieces alone are too long.
pub(super) fn assemble_within_limit(
    pieces: Vec<Option<Piece>>,
) -> Option<(super::Transcript, Vec<Span>)> {
    let spoken = pieces.iter().flatten();
    let length: usize = spoken.map(|piece| piece.result.transcript.len()).sum();
    if length > MAX_TRANSCRIPT_BYTES {
        return None;
    }
    let mut joined = Joined::default();
    for piece in pieces {
        if joined.growth(piece.as_ref()) > MAX_TRANSCRIPT_BYTES - joined.text.text.len() {
            return None;
        }
        joined.add(piece);
    }
    Some((joined.text, joined.spans))
}

/// All pieces with their seams cleaned up, however long that is.
pub(super) fn assemble(pieces: Vec<Option<Piece>>) -> (super::Transcript, Vec<Span>) {
    let mut joined = Joined::default();
    for piece in pieces {
        joined.add(piece);
    }
    (joined.text, joined.spans)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::dictation::TRANSCRIPTION_GAP as GAP;

    fn piece(transcript: &str) -> Option<Piece> {
        Some(Piece {
            origin: Origin::Original(0),
            result: std::sync::Arc::new(TranscriptionResult {
                transcript: transcript.into(),
                provider_id: None,
                provider_model: "",
                provider_ms: 0,
                edges: None,
            }),
            quiet: true,
        })
    }

    // Keep: the spaces and the gap markers count before a piece is joined, so no text ever grows
    // beyond the limit. The final text has none.
    #[test]
    fn a_text_is_joined_up_to_its_last_byte_and_never_beyond() {
        let left = "ñandú";
        let fill = |used: usize, bytes: usize| format!("The {}", "a".repeat(bytes - used - 4));
        for bytes in [
            MAX_TRANSCRIPT_BYTES - 1,
            MAX_TRANSCRIPT_BYTES,
            MAX_TRANSCRIPT_BYTES + 1,
        ] {
            let two = fill(left.len() + 1, bytes);
            let gap = fill(left.len() + GAP.len() + 2, bytes);
            let around = fill(2 * GAP.len() + 2, bytes);
            for (case, make) in [
                (
                    "two pieces",
                    &(|| vec![piece(left), piece(&two)]) as &dyn Fn() -> Vec<_>,
                ),
                ("a gap between", &|| {
                    vec![piece(left), None, piece(""), piece(&gap)]
                }),
                ("a gap at both ends", &|| vec![None, piece(&around), None]),
            ] {
                let mut joined = Joined::default();
                for piece in make() {
                    let expected = joined.text.text.len() + joined.growth(piece.as_ref());
                    joined.add(piece);
                    assert_eq!(joined.text.text.len(), expected, "{case}");
                }
                let whole = assemble(make()).0.text;
                assert_eq!(whole.len(), bytes, "{case}");
                let bounded = assemble_within_limit(make()).map(|(text, _)| text.text);
                let expected = (bytes <= MAX_TRANSCRIPT_BYTES).then_some(whole);
                assert!(bounded == expected, "{case}, {bytes} bytes");
            }
        }
    }
}
