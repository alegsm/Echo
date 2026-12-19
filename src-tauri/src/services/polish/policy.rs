use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;

#[derive(Clone, Copy)]
pub(super) enum Language {
    English,
    Spanish,
    Mixed,
    Unsupported,
}

pub(super) struct Input {
    pub text: String,
    pub partial: bool,
    pub language: Language,
    pub protected: Vec<Range<usize>>,
}

impl Input {
    pub(super) fn eligible(&self) -> bool {
        !self.partial
            && !matches!(self.language, Language::Unsupported)
            && self.text.len() <= MAX_BYTES
            && !self
                .text
                .chars()
                .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
            && self
                .text
                .split_whitespace()
                .filter(|part| part.chars().any(char::is_alphabetic))
                .take(4)
                .count()
                == 4
            && self
                .protected
                .iter()
                .all(|range| !range.is_empty() && self.text.get(range.clone()).is_some())
    }

    fn editable(&self, range: Range<usize>) -> bool {
        !self
            .protected
            .iter()
            .any(|p| p.start < range.end && range.start < p.end)
    }

    // The only deletions are explicit English lead-ins before a subject.
    // Keep "like", "este", interjections, quoted words and repetitions.
    fn start(&self, edit: &str) -> usize {
        if matches!(self.language, Language::English)
            && !edit.starts_with("um, ")
            && !edit.starts_with("uh, ")
            && (self.text.starts_with("um, ") || self.text.starts_with("uh, "))
            && self.editable(0..4)
            && self.text[4..]
                .split_once(' ')
                .is_some_and(|(word, _)| matches!(word, "we" | "they" | "she" | "he" | "I"))
        {
            4
        } else {
            0
        }
    }

    fn sentence_case(&self, word: &str) -> bool {
        match self.language {
            Language::English => matches!(
                word,
                "i" | "we" | "they" | "she" | "he" | "please" | "the" | "this"
            ),
            Language::Spanish => matches!(
                word,
                "yo" | "nosotros" | "ellas" | "el" | "la" | "hoy" | "mañana" | "por"
            ),
            Language::Mixed | Language::Unsupported => false,
        }
    }

    // Compare original byte slices. Never normalize the transcript wholesale.
    // In particular, commas, signs, quotes and sentence boundaries inside it
    // are immutable. Even punctuation alone can change the intended meaning.
    pub(super) fn accepts(&self, edit: &str) -> bool {
        let start = self.start(edit);
        let mut source = start;
        let mut target = 0;
        let mut words = edit.unicode_word_indices();
        for (offset, word) in self.text[start..].unicode_word_indices() {
            let Some((at, next)) = words.next() else {
                return false;
            };
            let offset = start + offset;
            let gap = &self.text[source..offset];
            let space = &edit[target..at];
            if gap != space
                && !(source > start
                    && space == " "
                    && gap.len() > 1
                    && gap.bytes().all(|b| b == b' ')
                    && self.editable(source..offset)
                    && self.text[..source].ends_with(char::is_alphabetic)
                    && word.starts_with(char::is_alphabetic))
            {
                return false;
            }
            source = offset + word.len();
            target = at + next.len();
            if word != next
                && !(offset == start
                    && self.sentence_case(word)
                    && self.text[source..].starts_with(' ')
                    && self.editable(offset..source)
                    && next == format!("{}{}", word[..1].to_ascii_uppercase(), &word[1..]))
            {
                return false;
            }
        }
        if words.next().is_some() {
            return false;
        }
        let tail = &self.text[source..];
        let ending = &edit[target..];
        tail == ending
            || (tail.is_empty()
                && ending == "."
                && self
                    .text
                    .rsplit(' ')
                    .next()
                    .is_some_and(|last| last.chars().all(char::is_alphabetic)))
    }
}
pub(super) const MAX_BYTES: usize = 384;
