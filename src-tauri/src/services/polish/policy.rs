use std::ops::Range;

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
}

pub(super) const MAX_BYTES: usize = 384;
