//! The text of a live dictation as the overlay shows it: the newest words, with the frozen
//! Replacements applied. The final text is made anew from what the provider wrote.

use std::collections::VecDeque;
use std::ops::Range;

use super::LivePreview;
use crate::services::dictation::replacements::{to_utf16, window_start, Matcher, PREVIEW_RANGES};

#[derive(Default)]
pub(super) struct Shown {
    /// How many bytes of the provider's final text `settled` already shows.
    taken: usize,
    /// Shown once and then never changed, whatever the provider revises after it.
    settled: Window,
}

#[derive(Clone, Default)]
struct Window {
    text: String,
    changed: VecDeque<Range<usize>>,
}

impl Shown {
    /// The words to show now and the UTF-16 ranges of those that Replacements changed.
    pub(super) fn snapshot(
        &mut self,
        matcher: Option<&Matcher>,
        preview: &LivePreview,
    ) -> (String, Vec<Range<usize>>) {
        let committed = preview.committed();
        self.settled.append(matcher, &committed[self.taken..]);
        self.taken = committed.len();
        let mut window = self.settled.clone();
        window.append(matcher, preview.interim());
        let mut changed = Vec::from(window.changed);
        to_utf16(&window.text, &mut changed);
        (window.text, changed)
    }
}

impl Window {
    /// Adds `raw` and keeps the newest words that fit a preview.
    fn append(&mut self, matcher: Option<&Matcher>, raw: &str) {
        let (text, changed) = match matcher {
            Some(matcher) => matcher.shown(raw),
            None => (raw.to_owned(), VecDeque::new()),
        };
        let start = self.text.len();
        self.text.push_str(&text);
        let moved = changed
            .iter()
            .map(|word| start + word.start..start + word.end);
        self.changed.extend(moved);
        let cut = window_start(&self.text, &[], 0);
        self.text.drain(..cut);
        self.changed.retain_mut(|word| {
            let kept = word.start >= cut;
            if kept {
                *word = word.start - cut..word.end - cut;
            }
            kept
        });
        let surplus = self.changed.len().saturating_sub(PREVIEW_RANGES);
        self.changed.drain(..surplus);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::dictation::replacements::{PREVIEW_BYTES, PREVIEW_WORDS};

    fn preview(committed: &str, interim: &str) -> LivePreview {
        LivePreview {
            text: format!("{committed}{interim}"),
            committed: committed.len(),
        }
    }

    // Keep: a word the user has seen settle must not change under a later revision.
    #[test]
    fn settled_words_stay_while_the_interim_text_is_replaced() {
        let matcher = Matcher::compile([("nova lumen", "🎧 Lumen"), ("lumen", "Faro")]);
        let mut shown = Shown::default();
        let mut show = |committed: &str, interim: &str| {
            shown.snapshot(Some(&matcher), &preview(committed, interim))
        };
        assert_eq!(show("", "nova").0, "nova");
        // Each word is a match by itself. Together they would be another one.
        assert_eq!(show("nova", " lumen").0, "nova Faro");
        assert_eq!(show("nova", " lumbre").0, "nova lumbre");
        let (text, changed) = show("nova", " nova lumen");
        assert_eq!(
            (text.as_str(), changed),
            ("nova 🎧 Lumen", vec![5..7, 8..13])
        );
        assert_eq!(show("nova luz", ""), ("nova luz".into(), Vec::new()));
    }

    #[test]
    fn a_long_dictation_shows_its_newest_words_within_the_preview_limits() {
        let mut shown = Shown::default();
        let long = "palabra ".repeat(PREVIEW_WORDS + 50);
        let (text, _) = shown.snapshot(None, &preview(&long, "última"));
        assert_eq!(text.split_whitespace().count(), PREVIEW_WORDS);
        assert!(text.ends_with("última"));
        let wide = format!("{long}{}", "ancha".repeat(400) + " ").repeat(12);
        let (text, _) = Shown::default().snapshot(None, &preview(&wide, "fin"));
        assert!(text.len() <= PREVIEW_BYTES && text.ends_with("fin"));
    }
}
