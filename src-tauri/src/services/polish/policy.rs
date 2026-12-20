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

    pub(super) fn resolve(context: &LanguageContext, apple: Option<&str>) -> Self {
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
