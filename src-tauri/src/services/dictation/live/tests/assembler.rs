use super::super::assembler::{Assembler, SpanError, MAX_SPANS};
use crate::providers::live::Span;
use crate::storage::MAX_TRANSCRIPT_BYTES;

fn span(ordinal: usize, text: &str) -> Span {
    Span {
        ordinal,
        separator: " ",
        text: text.into(),
    }
}

#[test]
fn spans_out_of_order_or_changed_after_they_were_final_are_refused() {
    let mut spans = Assembler::default();
    assert_eq!(spans.commit(&span(0, "la primera nota")), Ok(true));
    assert_eq!(spans.commit(&span(0, "la primera nota")), Ok(false));
    for wrong in [span(0, "la primera nave"), span(2, "too early")] {
        assert_eq!(spans.commit(&wrong), Err(SpanError::Order));
    }
    let separated = Span {
        separator: "",
        ..span(0, "la primera nota")
    };
    assert_eq!(spans.commit(&separated), Err(SpanError::Order));
    assert_eq!(spans.interim(&span(2, "too early")), Err(SpanError::Order));
    assert!(
        spans.preview().text == "la primera nota",
        "the text is wrong"
    );
    // Text that never became final is shown but not returned.
    spans.interim(&span(1, "pendiente")).unwrap();
    assert!(
        spans.preview().interim() == " pendiente",
        "the text is wrong"
    );
    assert!(
        spans.into_committed() == "la primera nota",
        "the text is wrong"
    );
}

#[test]
fn a_late_revision_of_final_text_changes_nothing() {
    let mut spans = Assembler::default();
    spans.commit(&span(0, "uno")).unwrap();
    assert_eq!(spans.interim(&span(1, "dos")), Ok(true));
    assert_eq!(spans.interim(&span(0, "una")), Ok(false));
    assert!(spans.preview().text == "uno dos", "the text is wrong");
    // A span without words adds no separator either.
    assert_eq!(spans.commit(&span(1, "")), Ok(true));
    spans.commit(&span(2, "tres")).unwrap();
    assert!(spans.into_committed() == "uno tres", "the text is wrong");
}

#[test]
fn text_and_spans_stop_at_their_limits() {
    let mut spans = Assembler::default();
    // Two bytes a letter, so a limit counted in characters would let twice as much through.
    let half = "ñ".repeat(MAX_TRANSCRIPT_BYTES / 4);
    spans.commit(&span(0, &half)).unwrap();
    let fits = "a".repeat(MAX_TRANSCRIPT_BYTES / 2 - 1);
    assert_eq!(spans.interim(&span(1, &fits)), Ok(true));
    let long = format!("{fits}a");
    assert_eq!(spans.interim(&span(1, &long)), Err(SpanError::Limit));
    assert_eq!(spans.commit(&span(1, &long)), Err(SpanError::Limit));
    assert_eq!(spans.commit(&span(1, &fits)), Ok(true));
    assert_eq!(spans.into_committed().len(), MAX_TRANSCRIPT_BYTES);

    let mut spans = Assembler::default();
    for ordinal in 0..MAX_SPANS {
        spans.commit(&span(ordinal, "")).unwrap();
    }
    assert_eq!(spans.commit(&span(MAX_SPANS, "")), Err(SpanError::Limit));
}
