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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Skip {
    Inactive,
    Busy,
    MissingSpeech,
    Partial,
    Gaps,
    ProtectionUnavailable,
    UnsupportedLanguage,
    TooLong,
    Controls,
    TooShort,
    InvalidRange,
    RequestBudget,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Rejection {
    WordOrder,
    ProtectedWrite,
    HesitationContext,
    Spacing,
    Ending,
}

impl Input {
    pub(super) fn eligible(&self) -> Result<(), Skip> {
        if self.partial {
            return Err(Skip::Partial);
        }
        if matches!(self.language, Language::Unsupported) {
            return Err(Skip::UnsupportedLanguage);
        }
        if self.text.len() > MAX_BYTES {
            return Err(Skip::TooLong);
        }
        if self
            .text
            .chars()
            .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
        {
            return Err(Skip::Controls);
        }
        if self
            .text
            .split_whitespace()
            .filter(|part| part.chars().any(char::is_alphabetic))
            .take(4)
            .count()
            < 4
        {
            return Err(Skip::TooShort);
        }
        if self
            .protected
            .iter()
            .any(|range| range.is_empty() || self.text.get(range.clone()).is_none())
        {
            return Err(Skip::InvalidRange);
        }
        Ok(())
    }

    fn editable(&self, range: Range<usize>) -> bool {
        !self
            .protected
            .iter()
            .any(|p| p.start < range.end && range.start < p.end)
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

    fn matches(&self, word: Word<'_>, next: &str, initial: bool) -> bool {
        word.text == next
            || (initial
                && self.sentence_case(word.text)
                && self.text[word.end()..].starts_with(' ')
                && self.editable(word.start..word.end())
                && next == format!("{}{}", word.text[..1].to_ascii_uppercase(), &word.text[1..]))
    }

    // Return the exact whitespace-token positions removed from the input.
    // Match retained words first. An omission must land on the next word
    // immediately, so repeated occurrences can never exchange places.
    pub(super) fn validate(&self, edit: &str) -> Result<Vec<usize>, Rejection> {
        let words: Vec<_> = self
            .text
            .unicode_word_indices()
            .map(|(start, text)| Word { start, text })
            .collect();
        let mut skipped = Vec::new();
        let (mut i, mut source, mut target) = (0, 0, 0);
        for (at, next) in edit.unicode_word_indices() {
            let mut word = *words.get(i).ok_or(Rejection::WordOrder)?;
            let space = &edit[target..at];
            if self.matches(word, next, word.start == 0) {
                let gap = &self.text[source..word.start];
                if gap != space
                    && !(source > 0
                        && space == " "
                        && gap.len() > 1
                        && gap.bytes().all(|b| b == b' ')
                        && self.editable(source..word.start)
                        && self.text[..source].ends_with(char::is_alphabetic)
                        && word.text.starts_with(char::is_alphabetic))
                {
                    return Err(if self.editable(source..word.start) {
                        Rejection::Spacing
                    } else {
                        Rejection::ProtectedWrite
                    });
                }
            } else {
                if !self.editable(word.start..word.end()) {
                    return Err(Rejection::ProtectedWrite);
                }
                let right = *words.get(i + 1).ok_or(Rejection::WordOrder)?;
                if !self.matches(right, next, i == 0) {
                    return Err(Rejection::WordOrder);
                }
                if space != (if i == 0 { "" } else { " " }) {
                    return Err(Rejection::Spacing);
                }
                if !self.editable(source..right.start) {
                    return Err(Rejection::ProtectedWrite);
                }
                if !word.filler() {
                    return Err(Rejection::WordOrder);
                }
                if !self.hesitation(&words, i) {
                    return Err(Rejection::HesitationContext);
                }
                skipped.push(self.text[..word.start].split_whitespace().count());
                word = right;
                i += 1;
            }
            source = word.end();
            target = at + next.len();
            i += 1;
        }
        let tail = &self.text[source..];
        let ending = &edit[target..];
        let valid_end = tail == ending
            || (tail.is_empty()
                && ending == "."
                && self
                    .text
                    .rsplit(' ')
                    .next()
                    .is_some_and(|last| last.chars().all(char::is_alphabetic)));
        if i != words.len() {
            return Err(Rejection::WordOrder);
        }
        if !valid_end {
            return Err(Rejection::Ending);
        }
        Ok(skipped)
    }

    fn hesitation(&self, words: &[Word<'_>], i: usize) -> bool {
        let word = words[i];
        let right = words[i + 1];
        if !matches!(self.language, Language::English | Language::Mixed)
            || right.filler()
            || !outside_quotes(&self.text, word.start)
        {
            return false;
        }
        let separator = &self.text[word.end()..right.start];
        if !matches!(separator, " " | ", ") {
            return false;
        }
        if i == 0 {
            if word.start != 0 {
                return false;
            }
            if matches!(self.language, Language::English) {
                return right.subject() || matches!(right.text, "please" | "Please");
            }
        } else {
            let left = words[i - 1];
            if left.filler()
                || left.text.eq_ignore_ascii_case(right.text)
                || &self.text[left.end()..word.start] != separator
            {
                return false;
            }
        }

        // In "should um ..." the following word could also be a German
        // time or a Portuguese noun. Require a known English verb there.
        const VERBS_AFTER_UM: &[&str] = &[
            "be", "bring", "call", "change", "check", "do", "get", "go", "have", "keep", "leave",
            "make", "meet", "move", "open", "put", "run", "see", "send", "start", "stay", "stop",
            "take", "test", "try", "use", "visit", "wait", "write",
        ];
        if word.text == "um"
            && separator == " "
            && i > 0
            && words[i - 1].modal()
            && !VERBS_AFTER_UM.contains(&right.text)
        {
            return false;
        }
        self.english_frame(words, i)
    }

    // Read the clause from the source, including hesitations the model
    // kept. Only a space or one isolated hesitation can join its words.
    fn english_frame(&self, words: &[Word<'_>], i: usize) -> bool {
        let content: Vec<_> = (0..words.len()).filter(|&k| !words[k].filler()).collect();
        let crosses = |frame: &[usize]| {
            (frame[0] < i || (i == 0 && frame[0] == 1))
                && i < frame[frame.len() - 1]
                && frame.windows(2).all(|pair| {
                    let (a, b) = (pair[0], pair[1]);
                    let gap = &self.text[words[a].end()..words[b].start];
                    match b - a {
                        1 => gap == " ",
                        2 => {
                            let pause = words[a + 1];
                            let before = &self.text[words[a].end()..pause.start];
                            matches!(before, " " | ", ")
                                && before == &self.text[pause.end()..words[b].start]
                        }
                        _ => false,
                    }
                })
        };
        content.windows(3).any(|f| {
            words[f[0]].subject() && words[f[1]].modal() && words[f[2]].predicate() && crosses(f)
        }) || content.windows(4).any(|f| {
            matches!(words[f[0]].text, "i" | "I")
                && words[f[1]].text == "think"
                && words[f[2]].subject()
                && words[f[3]].modal()
                && crosses(f)
        })
    }
}

#[derive(Clone, Copy)]
struct Word<'a> {
    start: usize,
    text: &'a str,
}

impl Word<'_> {
    fn end(self) -> usize {
        self.start + self.text.len()
    }

    fn filler(self) -> bool {
        matches!(self.text, "um" | "uh" | "hmm" | "erm")
            || (self.start == 0 && matches!(self.text, "Um" | "Uh" | "Hmm" | "Erm"))
    }

    fn subject(self) -> bool {
        matches!(
            self.text,
            "i" | "I" | "we" | "We" | "they" | "They" | "she" | "She" | "he" | "He"
        )
    }

    fn modal(self) -> bool {
        matches!(
            self.text,
            "should" | "could" | "would" | "will" | "can" | "must" | "might"
        )
    }

    fn predicate(self) -> bool {
        self.text.bytes().all(|b| b.is_ascii_lowercase())
            && !self.subject()
            && !self.modal()
            && !matches!(
                self.text,
                "or" | "and" | "is" | "means" | "was" | "word" | "instead"
            )
    }
}

// A quote with no matching end makes the entire proposal ambiguous.
// Apostrophes inside words (including contractions) are ordinary text.
fn outside_quotes(text: &str, offset: usize) -> bool {
    let mut closing = Vec::new();
    for (at, c) in text.char_indices() {
        if at == offset && !closing.is_empty() {
            return false;
        }
        if matches!(c, '\'' | '’')
            && text[..at].ends_with(char::is_alphanumeric)
            && text[at + c.len_utf8()..].starts_with(char::is_alphanumeric)
        {
            continue;
        }
        if closing.last() == Some(&c) {
            closing.pop();
            continue;
        }
        match c {
            '"' | '\'' | '`' => closing.push(c),
            '“' => closing.push('”'),
            '‘' => closing.push('’'),
            '«' => closing.push('»'),
            '‹' => closing.push('›'),
            '「' => closing.push('」'),
            '『' => closing.push('』'),
            '”' | '’' | '»' | '›' | '」' | '』' | '„' | '‚' => return false,
            _ => {}
        }
    }
    closing.is_empty()
}

pub(super) const MAX_BYTES: usize = 384;
