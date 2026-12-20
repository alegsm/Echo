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

    // Resolve occurrence identity before checking formatting. A deletion may
    // change an adjoining comma, never the spelling of the next occurrence.
    pub(super) fn validate(&self, edit: &str) -> Result<Vec<usize>, Rejection> {
        let words = words_in(&self.text);
        let proposed = words_in(edit);
        let omitted = self.omissions(&words, &proposed)?;
        let mut skipped = Vec::new();
        let (mut i, mut source, mut target) = (0, 0, 0);
        for next in proposed {
            let first = i;
            while omitted.get(i) == Some(&true) {
                skipped.push(words[i].token);
                i += 1;
            }
            let word = *words.get(i).ok_or(Rejection::WordOrder)?;
            if !self.matches(word, next.text, source == 0 && next.start == 0) {
                return Err(self.mismatch(word));
            }
            if word.token != next.token + skipped.len() {
                return Err(Rejection::WordOrder);
            }
            let space = &edit[target..next.start];
            let gap = &self.text[source..words[first].start];
            if first < i {
                // Only complete whitespace tokens may disappear. In particular
                // "uh-leave", a URL path and punctuation-only tokens cannot.
                let start = words[first].start;
                if !(start == 0 || self.text[..start].ends_with(' '))
                    || !(first..i).all(|k| pause(between(&self.text, words[k], words[k + 1])))
                    || !outside_quotes(&self.text, start)
                {
                    return Err(Rejection::HesitationContext);
                }
                if space != gap && !(space == " " && pause(gap)) {
                    return Err(Rejection::Spacing);
                }
                let changed = if pause(gap) { source } else { start };
                if !self.editable(changed..word.start) {
                    return Err(Rejection::ProtectedWrite);
                }
            } else if gap != space {
                if !outside_quotes(&self.text, source) {
                    return Err(Rejection::Spacing);
                }
                if !self.editable(source..word.start) {
                    return Err(Rejection::ProtectedWrite);
                }
                if !(source > 0
                    && space == " "
                    && gap.len() > 1
                    && gap.bytes().all(|b| b == b' ')
                    && self.text[..source].ends_with(char::is_alphabetic)
                    && word.text.starts_with(char::is_alphabetic))
                {
                    return Err(Rejection::Spacing);
                }
            }
            source = word.end();
            target = next.end();
            i += 1;
        }
        if i != words.len() {
            return Err(Rejection::WordOrder);
        }
        let tail = &self.text[source..];
        let ending = &edit[target..];
        if !(tail == ending
            || (tail.is_empty()
                && ending == "."
                && self
                    .text
                    .rsplit(' ')
                    .next()
                    .is_some_and(|last| !last.is_empty() && last.chars().all(char::is_alphabetic))))
        {
            return Err(Rejection::Ending);
        }
        Ok(skipped)
    }

    fn mismatch(&self, word: Word<'_>) -> Rejection {
        if self.editable(word.start..word.end()) {
            Rejection::WordOrder
        } else {
            Rejection::ProtectedWrite
        }
    }

    fn omissions(&self, words: &[Word<'_>], proposed: &[Word<'_>]) -> Result<Vec<bool>, Rejection> {
        let mut omitted = vec![false; words.len()];
        if words.len() <= proposed.len() {
            return Ok(omitted);
        }
        let english = matches!(self.language, Language::English | Language::Mixed);
        let (mut i, mut j) = (0, 0);
        while i < words.len() {
            let next = *proposed.get(j).ok_or(Rejection::WordOrder)?;
            if words[i].filler() {
                let count = words[i..].iter().take_while(|w| w.filler()).count();
                let kept = proposed[j..].iter().take_while(|w| w.filler()).count();
                if kept < count {
                    if !english || !self.hesitation(words, i, i + count) {
                        return Err(Rejection::HesitationContext);
                    }
                    align_run(
                        &words[i..i + count],
                        &proposed[j..j + kept],
                        &mut omitted[i..i + count],
                    )?;
                }
                i += count;
                j += kept;
            } else if self.matches(words[i], next.text, j == 0) {
                // Retain matches first, except for a proven incomplete restart.
                if english {
                    if let Some(n) = self.restart(&words[i..], &proposed[j..]) {
                        omitted[i..i + n].fill(true);
                        i += n;
                    }
                }
                i += 1;
                j += 1;
            } else if english && self.number_repair(&words[i..], next.text) {
                omitted[i..i + 3].fill(true);
                i += 3;
            } else {
                return Err(self.mismatch(words[i]));
            }
        }
        Ok(omitted)
    }

    fn hesitation(&self, words: &[Word<'_>], start: usize, end: usize) -> bool {
        let Some(&right) = words.get(end) else {
            return false;
        };
        let initial = sentence_start(&self.text, words[start]);
        if (!initial && words[start].text.starts_with(char::is_uppercase))
            || words[start + 1..end]
                .iter()
                .any(|w| w.text.starts_with(char::is_uppercase))
            || !(start..end).all(|k| pause(between(&self.text, words[k], words[k + 1])))
        {
            return false;
        }

        // Look locally, without borrowing English evidence from another
        // sentence. Ignore hesitations even when the model kept some.
        let mut left = Vec::new();
        for k in (0..start).rev() {
            if !pause(between(&self.text, words[k], words[k + 1])) {
                break;
            }
            if !words[k].filler() {
                left.push(words[k]);
            }
        }
        let mut after = vec![right];
        for k in end + 1..words.len() {
            if !pause(between(&self.text, words[k - 1], words[k])) {
                break;
            }
            if !words[k].filler() {
                after.push(words[k]);
            }
        }
        let new_clause = right.subject() && after.get(1).is_some_and(|w| w.modal() || w.verb());
        // A comma followed by a fresh subject and verb can end a mention.
        // Keep the mention itself protected even if the model drops both runs.
        if let [verb, subject, ..] = left.as_slice() {
            if new_clause
                && verb.verb()
                && subject.subject()
                && self.text[..subject.start].trim_end().ends_with(',')
            {
                left.truncate(2);
            }
        }
        if !initial && left.is_empty()
            || left
                .first()
                .is_some_and(|w| w.quantity() || w.text.eq_ignore_ascii_case(right.text))
            || left.iter().any(|w| w.mention())
            || matches!(
                right.text.to_ascii_lowercase().as_str(),
                "means"
                    | "mean"
                    | "stands"
                    | "is"
                    | "was"
                    | "are"
                    | "were"
                    | "as"
                    | "in"
                    | "on"
                    | "aloud"
            )
            || after
                .iter()
                .take(3)
                .any(|w| matches!(w.text, "word" | "letter" | "filler" | "syllable"))
        {
            return false;
        }

        // A comma can set off the object itself ("use, hm, for ...").
        // Look for a determiner or object pronoun after the pause instead
        // of trying to enumerate every possible preposition.
        if left.first().is_some_and(|w| w.needs_object())
            && !right.determiner()
            && !matches!(
                right.text.to_ascii_lowercase().as_str(),
                "it" | "them" | "me" | "us" | "you" | "him"
            )
        {
            return false;
        }

        // "um" also introduces German times and Portuguese nouns. Never
        // infer a pause solely from the hint or the words before it.
        let has_um = words[start..end]
            .iter()
            .any(|w| w.text.eq_ignore_ascii_case("um"));
        if has_um && !right.english() {
            return false;
        }
        // Portuguese "um do ..." needs more than the homograph "do".
        if has_um
            && right.text.eq_ignore_ascii_case("do")
            && !after.get(1).is_some_and(|w| {
                between(&self.text, right, *w) == " " && (w.subject() || w.determiner())
            })
        {
            return false;
        }
        // Without a pause comma, require a clause starting after the run
        // or a subject, modal and verb spanning the run (in either gap).
        if !initial && !self.text[words[start - 1].end()..right.start].contains(',') {
            return new_clause
                || matches!(left.as_slice(), [modal, subject, ..] if subject.subject() && modal.modal() && right.verb())
                || (left[0].subject() && right.modal() && after.get(1).is_some_and(|w| w.verb()));
        }
        let before = left.iter().take(4).filter(|w| w.english()).count();
        let following = after.iter().take(4).filter(|w| w.english()).count();
        before + following >= 2 && following > 0
    }

    fn restart(&self, words: &[Word<'_>], proposed: &[Word<'_>]) -> Option<usize> {
        if !sentence_start(&self.text, words[0]) || !words[0].subject() {
            return None;
        }
        let n = match (words.get(1)?.text, words.get(2)?.text) {
            ("want" | "need" | "have" | "plan" | "hope" | "intend", "to") => 3,
            ("would", "like") if words.get(3)?.text == "to" => 4,
            ("am" | "are" | "was" | "were", "going") if words.get(3)?.text == "to" => 4,
            _ => return None,
        };
        let continuation = words.get(2 * n)?;
        if !continuation.text.bytes().all(|b| b.is_ascii_lowercase())
            || continuation.subject()
            || continuation.modal()
            || continuation.filler()
            || matches!(
                continuation.text,
                "and" | "or" | "but" | "not" | "no" | "instead"
            )
            || !(0..n).all(|k| words[k].text == words[k + n].text)
            || !(0..2 * n).all(|k| {
                between(&self.text, words[k], words[k + 1]) == if k + 1 == n { ", " } else { " " }
            })
            || proposed.get(n)?.text != continuation.text
        {
            return None;
        }
        Some(n)
    }

    fn number_repair(&self, words: &[Word<'_>], proposed: &str) -> bool {
        let [old, cue, second, new, ..] = words else {
            return false;
        };
        if new.text != proposed
            || old.text == new.text
            || !matches!(
                (cue.text, second.text),
                ("no", "actually") | ("I" | "i", "mean")
            )
            || !whole_number(old.text)
            || !whole_number(new.text)
            || old.text.starts_with(char::is_numeric) != new.text.starts_with(char::is_numeric)
            || (second.text == "mean" && between(&self.text, *cue, *second) != " ")
        {
            return false;
        }
        // Require an affirmative count or value statement all the way to
        // both sentence boundaries. A nearby number alone could be part of
        // a range, measurement, identifier, negation or reported speech.
        let before = &self.text[..old.start];
        let prefix = before
            .rsplit_once(['.', '!', '?'])
            .map_or(Some(before), |(_, s)| s.strip_prefix(' '));
        let after = &self.text[new.end()..];
        let Some(frame) = prefix.and_then(|s| s.strip_suffix(' ')) else {
            return false;
        };
        let lower = frame.to_ascii_lowercase();
        let head = [" should be", " will be", " is", " was", " must be"]
            .iter()
            .find_map(|verb| lower.strip_suffix(verb));
        matches!(
            head,
            Some(
                "it" | "this"
                    | "that"
                    | "the count"
                    | "the total"
                    | "the number"
                    | "the value"
                    | "the answer"
            )
        ) && (matches!(after, "" | ".") || after.starts_with(". "))
    }
}

#[derive(Clone, Copy)]
struct Word<'a> {
    start: usize,
    text: &'a str,
    token: usize,
}

fn words_in(text: &str) -> Vec<Word<'_>> {
    let mut words = Vec::new();
    for (token, part) in text.split_whitespace().enumerate() {
        let offset = part.as_ptr() as usize - text.as_ptr() as usize;
        words.extend(part.unicode_word_indices().map(|(i, text)| Word {
            start: offset + i,
            text,
            token,
        }));
    }
    words
}

fn between<'a>(text: &'a str, left: Word<'_>, right: Word<'_>) -> &'a str {
    &text[left.end()..right.start]
}

fn pause(gap: &str) -> bool {
    let spaces = gap.strip_prefix(',').unwrap_or(gap);
    !spaces.is_empty() && spaces.bytes().all(|b| b == b' ')
}

fn sentence_start(text: &str, word: Word<'_>) -> bool {
    word.start == 0
        || text[..word.start]
            .trim_end_matches(' ')
            .ends_with(['.', '!', '?'])
}

// Earliest and latest subsequence matches must agree. Otherwise the model
// left an indistinguishable copy and we cannot identify what disappeared.
fn align_run(
    run: &[Word<'_>],
    retained: &[Word<'_>],
    omitted: &mut [bool],
) -> Result<(), Rejection> {
    omitted.fill(true);
    let mut first = 0;
    for word in retained {
        first += run[first..]
            .iter()
            .position(|w| w.text == word.text)
            .ok_or(Rejection::WordOrder)?;
        omitted[first] = false;
        first += 1;
    }
    let mut end = run.len();
    for word in retained.iter().rev() {
        end = run[..end]
            .iter()
            .rposition(|w| w.text == word.text)
            .ok_or(Rejection::WordOrder)?;
        if omitted[end] {
            return Err(Rejection::HesitationContext);
        }
    }
    Ok(())
}

fn whole_number(word: &str) -> bool {
    const NUMBERS: &[&str] = &[
        "zero",
        "one",
        "two",
        "three",
        "four",
        "five",
        "six",
        "seven",
        "eight",
        "nine",
        "ten",
        "eleven",
        "twelve",
        "thirteen",
        "fourteen",
        "fifteen",
        "sixteen",
        "seventeen",
        "eighteen",
        "nineteen",
        "twenty",
        "thirty",
        "forty",
        "fifty",
        "sixty",
        "seventy",
        "eighty",
        "ninety",
    ];
    (word.bytes().all(|b| b.is_ascii_digit()) && (word == "0" || !word.starts_with('0')))
        || NUMBERS.contains(&word)
}

impl Word<'_> {
    fn end(self) -> usize {
        self.start + self.text.len()
    }

    fn filler(self) -> bool {
        matches!(
            self.text,
            "um" | "uh" | "hm" | "hmm" | "erm" | "Um" | "Uh" | "Hm" | "Hmm" | "Erm"
        )
    }

    fn subject(self) -> bool {
        ["i", "we", "they", "she", "he", "you", "it"]
            .iter()
            .any(|s| self.text.eq_ignore_ascii_case(s))
    }

    fn modal(self) -> bool {
        matches!(
            self.text.to_ascii_lowercase().as_str(),
            "should" | "could" | "would" | "will" | "can" | "must" | "might"
        )
    }

    // A unit such as hm can follow a decimal, a compound number or a scale
    // word. This guard is broader than the standalone values allowed in repairs.
    fn quantity(self) -> bool {
        let lower = self.text.to_ascii_lowercase();
        lower.contains(char::is_numeric)
            || whole_number(&lower)
            || matches!(
                lower.as_str(),
                "hundred"
                    | "thousand"
                    | "million"
                    | "billion"
                    | "trillion"
                    | "half"
                    | "quarter"
                    | "dozen"
            )
    }

    fn determiner(self) -> bool {
        matches!(
            self.text.to_ascii_lowercase().as_str(),
            "the"
                | "a"
                | "an"
                | "this"
                | "that"
                | "these"
                | "those"
                | "my"
                | "your"
                | "our"
                | "their"
                | "his"
                | "her"
                | "its"
        )
    }

    fn verb(self) -> bool {
        const VERBS: &[&str] = &[
            "is", "was", "are", "were", "have", "has", "had", "think", "know", "want", "need",
            "be", "bring", "call", "change", "check", "do", "get", "go", "keep", "leave", "make",
            "meet", "move", "open", "put", "run", "see", "send", "start", "stay", "stop", "take",
            "test", "try", "use", "visit", "wait", "write", "let", "come", "forget", "forgot",
            "remember", "talk",
        ];
        let lower = self.text.to_ascii_lowercase();
        VERBS.contains(&lower.as_str())
            || lower.split_once(['\'', '’']).is_some_and(|(stem, suffix)| {
                suffix == "t"
                    && matches!(
                        stem,
                        "don" | "can" | "won" | "isn" | "didn" | "wouldn" | "shouldn"
                    )
            })
    }

    fn needs_object(self) -> bool {
        const VERBS: &[&str] = &[
            "use", "uses", "used", "using", "put", "puts", "putting", "keep", "keeps", "kept",
            "keeping", "add", "adds", "added", "adding",
        ];
        VERBS.contains(&self.text.to_ascii_lowercase().as_str())
    }

    fn mention(self) -> bool {
        const MENTIONS: &[&str] = &[
            "say",
            "says",
            "said",
            "saying",
            "spell",
            "spelled",
            "write",
            "wrote",
            "type",
            "typed",
            "word",
            "words",
            "term",
            "expression",
            "syllable",
            "abbreviation",
            "symbol",
            "interjection",
            "letter",
            "sound",
            "means",
            "stands",
            "pronounce",
            "repeat",
            "quote",
            "call",
            "called",
            "named",
            "literal",
            "phrase",
            "aloud",
            "filler",
            "heard",
            "token",
            "label",
            "mention",
            "mentioning",
            "mentions",
            "quoted",
            "printed",
            "print",
            "delete",
            "remove",
        ];
        MENTIONS.contains(&self.text.to_ascii_lowercase().as_str())
    }

    fn english(self) -> bool {
        const ANCHORS: &[&str] = &[
            "the", "this", "that", "then", "well", "please", "my", "your", "our", "their", "there",
            "let's", "let’s", "what", "when", "where", "how", "which", "why", "because", "about",
            "just", "really", "talking", "going", "trying", "tomorrow", "today", "tonight",
        ];
        let lower = self.text.to_ascii_lowercase();
        self.subject()
            || self.modal()
            || self.verb()
            || ANCHORS.contains(&lower.as_str())
            || lower.split_once(['\'', '’']).is_some_and(|(stem, suffix)| {
                let stems = ["i", "we", "they", "you", "she", "he", "it", "that", "there"];
                matches!(suffix, "ll" | "re" | "ve" | "m" | "d" | "s") && stems.contains(&stem)
            })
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
