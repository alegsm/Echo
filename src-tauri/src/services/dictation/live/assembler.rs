//! Joins the spans of one connection. Final text only grows. Interim text after it is replaced.

use std::fmt;
use std::ops::Range;

use crate::providers::live::Span;
use crate::storage::MAX_TRANSCRIPT_BYTES;

pub(super) const MAX_SPANS: usize = 10_000;

/// The text so far, for the overlay.
#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct LivePreview {
    pub text: String,
    /// How many leading bytes of `text` are final.
    pub committed: usize,
}

impl LivePreview {
    pub(crate) fn committed(&self) -> &str {
        &self.text[..self.committed]
    }

    pub(crate) fn interim(&self) -> &str {
        &self.text[self.committed..]
    }
}

impl fmt::Debug for LivePreview {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("LivePreview(<redacted>)")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SpanError {
    /// A span came too early, or final text came back changed.
    Order,
    /// The text or the number of spans is larger than a transcript may be.
    Limit,
}

#[derive(Default)]
pub(super) struct Assembler {
    preview: LivePreview,
    /// The separator and the place of every final span, by ordinal.
    spans: Vec<(&'static str, Range<usize>)>,
}

impl Assembler {
    /// Shows `span` in place of the interim text. Answers whether the preview changed.
    pub(super) fn interim(&mut self, span: &Span) -> Result<bool, SpanError> {
        if span.ordinal < self.spans.len() {
            // The span is final already, so this revision is too old.
            return Ok(false);
        }
        let before = self.preview.interim().to_owned();
        self.replace_interim(span)?;
        Ok(self.preview.interim() != before)
    }

    /// Adds `span` for good. Answers false for one the provider has only sent again.
    pub(super) fn commit(&mut self, span: &Span) -> Result<bool, SpanError> {
        if let Some((separator, place)) = self.spans.get(span.ordinal) {
            let same =
                *separator == span.separator && self.preview.text[place.clone()] == span.text;
            return if same {
                Ok(false)
            } else {
                Err(SpanError::Order)
            };
        }
        if self.spans.len() == MAX_SPANS {
            return Err(SpanError::Limit);
        }
        self.replace_interim(span)?;
        let end = self.preview.text.len();
        self.spans
            .push((span.separator, end - span.text.len()..end));
        self.preview.committed = end;
        Ok(true)
    }

    fn replace_interim(&mut self, span: &Span) -> Result<(), SpanError> {
        if span.ordinal != self.spans.len() {
            return Err(SpanError::Order);
        }
        let LivePreview { text, committed } = &mut self.preview;
        let separator = if *committed == 0 || span.text.is_empty() {
            ""
        } else {
            span.separator
        };
        if *committed + separator.len() + span.text.len() > MAX_TRANSCRIPT_BYTES {
            return Err(SpanError::Limit);
        }
        text.truncate(*committed);
        text.push_str(separator);
        text.push_str(&span.text);
        Ok(())
    }

    pub(super) fn preview(&self) -> &LivePreview {
        &self.preview
    }

    pub(super) fn into_committed(self) -> String {
        let LivePreview {
            mut text,
            committed,
        } = self.preview;
        text.truncate(committed);
        text
    }
}
