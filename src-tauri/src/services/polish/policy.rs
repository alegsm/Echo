use std::ops::Range;

use crate::services::dictation::{FrozenJobSettings, LanguageContext};

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) enum Language {
    English,
    Spanish,
    Mixed,
    Bilingual,
    Unsupported,
}

impl Language {
    pub(crate) fn for_job(settings: &FrozenJobSettings) -> Self {
        let apple = settings
            .local
            .as_ref()
            .is_some_and(|engine| engine.model() == crate::storage::APPLE_MODEL);
        if apple && settings.language.is_none() {
            return Self::Unsupported;
        }
        Self::resolve(
            &settings.language_context,
            if apple {
                settings.language.as_deref()
            } else {
                None
            },
        )
    }

    pub(crate) fn resolve(context: &LanguageContext, apple: Option<&str>) -> Self {
        let locale = Self::from_hint(apple);
        match context {
            LanguageContext::Automatic => locale,
            LanguageContext::Fixed(tag) => {
                let fixed = Self::from_hint(Some(tag));
                if apple.is_some() && fixed != locale {
                    Self::Unsupported
                } else {
                    fixed
                }
            }
            LanguageContext::Dynamic(ids)
                if ids.len() == 2
                    && ids.iter().any(|id| id == "en")
                    && ids.iter().any(|id| id == "es")
                    && locale != Self::Unsupported =>
            {
                Self::Bilingual
            }
            LanguageContext::Dynamic(_) => Self::Unsupported,
        }
    }

    pub(super) fn from_hint(hint: Option<&str>) -> Self {
        match hint.and_then(|s| s.split('-').next()) {
            None => Self::Mixed,
            Some(s) if s.eq_ignore_ascii_case("en") => Self::English,
            Some(s) if s.eq_ignore_ascii_case("es") => Self::Spanish,
            _ => Self::Unsupported,
        }
    }
}

pub(super) struct Input {
    pub text: String,
    pub instructions: super::Instructions,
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
    /// `limit` is the longest text the chosen route takes, in bytes.
    pub(super) fn eligible(&self, limit: usize) -> Result<(), Skip> {
        if self.partial {
            return Err(Skip::Partial);
        }
        if self.text.len() > limit {
            return Err(Skip::TooLong);
        }
        if unsafe_text(&self.text) {
            return Err(Skip::Controls);
        }
        if words(&self.text) < MIN_WORDS {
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

    /// Whether `reply` holds the text of every Replacement, in order and without overlap. The first
    /// letter may become a capital, and nothing else may change. Custom instructions may ask for
    /// anything. Low and Medium ask the model to replace long dashes, so a Replacement that holds one
    /// is not checked. `eligible` has accepted the ranges.
    pub(super) fn replacements_kept(&self, reply: &str) -> bool {
        if matches!(self.instructions, super::Instructions::Custom(_)) {
            return true;
        }
        self.protected
            .iter()
            .map(|range| &self.text[range.clone()])
            .filter(|written| !written.contains(['—', '–']))
            .try_fold(reply, |rest, written| {
                let mut chars = written.chars();
                let first = chars.next().into_iter().flat_map(char::to_uppercase);
                let capital: String = first.chain(chars).collect();
                // The earlier match leaves the most text for the next Replacement.
                [written, &capital]
                    .into_iter()
                    .filter_map(|form| Some(rest.find(form)? + form.len()))
                    .min()
                    .map(|end| &rest[end..])
            })
            .is_some()
    }
}

pub(crate) const MIN_WORDS: usize = 4;

pub(crate) fn words(text: &str) -> usize {
    text.split_whitespace()
        .filter(|part| part.chars().any(char::is_alphabetic))
        .count()
}

fn unsafe_text(text: &str) -> bool {
    text.chars()
        .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
}
