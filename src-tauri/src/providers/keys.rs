//! Whose key Echo uses and where it is saved. Several models of one company share a key, so
//! neither a speech model ID nor a correction model ID names it.

use super::ProviderId;

/// A company whose API key Echo can hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum KeyProvider {
    Groq,
    OpenAi,
    ElevenLabs,
    Deepgram,
    Anthropic,
}

/// The two saved items a Groq key can live in. No other company has a choice.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum GroqSlot {
    /// The item Echo saves for transcription.
    Speech,
    /// The item Echo saved for AI Correction before both features shared a key.
    Legacy,
}

/// Every item Echo may open. The list is closed, so no setting or window can name another one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum KeyAddress {
    GroqSpeech,
    GroqLegacy,
    OpenAi,
    ElevenLabs,
    Deepgram,
    Anthropic,
}

impl KeyAddress {
    pub const ALL: [Self; 6] = [
        Self::GroqSpeech,
        Self::GroqLegacy,
        Self::OpenAi,
        Self::ElevenLabs,
        Self::Deepgram,
        Self::Anthropic,
    ];

    /// The item's account name. A speech account is also its name in the settings row, and it
    /// is the ID of the model the key was first saved for.
    pub const fn account(self) -> &'static str {
        match self {
            Self::GroqSpeech => "groq-whisper-turbo",
            Self::GroqLegacy => "polish-groq",
            Self::OpenAi => "openai-gpt-4o-mini-transcribe",
            Self::ElevenLabs => super::retired::SCRIBE_V2,
            Self::Deepgram => "deepgram-nova-3",
            Self::Anthropic => "polish-anthropic",
        }
    }

    /// Whether the item belongs to the service Echo keeps for AI Correction keys.
    pub const fn is_correction_item(self) -> bool {
        matches!(self, Self::GroqLegacy | Self::Anthropic)
    }
}

impl KeyProvider {
    pub const ALL: [Self; 5] = [
        Self::Groq,
        Self::OpenAi,
        Self::ElevenLabs,
        Self::Deepgram,
        Self::Anthropic,
    ];

    /// The item this company's key is in. Without a saved choice Groq uses the speech item.
    pub const fn address(self, groq: Option<GroqSlot>) -> KeyAddress {
        match (self, groq) {
            (Self::Groq, Some(GroqSlot::Legacy)) => KeyAddress::GroqLegacy,
            (Self::Groq, _) => KeyAddress::GroqSpeech,
            (Self::OpenAi, _) => KeyAddress::OpenAi,
            (Self::ElevenLabs, _) => KeyAddress::ElevenLabs,
            (Self::Deepgram, _) => KeyAddress::Deepgram,
            (Self::Anthropic, _) => KeyAddress::Anthropic,
        }
    }
}

impl ProviderId {
    pub(crate) const fn key_provider(self) -> KeyProvider {
        match self {
            Self::GroqWhisperTurbo => KeyProvider::Groq,
            Self::OpenAiTranscribe => KeyProvider::OpenAi,
            Self::ElevenLabsScribeV3 => KeyProvider::ElevenLabs,
            Self::DeepgramNova3 => KeyProvider::Deepgram,
        }
    }

    /// The name of this model's saved-key metadata in the settings row, and of its key item
    /// unless a Groq selection names the other one. Requests, consent and History use the
    /// model ID. Scribe v3 keeps the name its key was first saved under.
    pub const fn account(self) -> &'static str {
        self.key_provider().address(None).account()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Keep: these names are what released builds saved. A changed one loses the user's key.
    #[test]
    fn every_key_keeps_the_item_a_released_build_saved_it_under() {
        let items = KeyAddress::ALL.map(|item| (item.account(), item.is_correction_item()));
        assert_eq!(
            items,
            [
                ("groq-whisper-turbo", false),
                ("polish-groq", true),
                ("openai-gpt-4o-mini-transcribe", false),
                ("elevenlabs-scribe-v2", false),
                ("deepgram-nova-3", false),
                ("polish-anthropic", true),
            ]
        );
        for provider in ProviderId::ALL {
            let key = provider.key_provider();
            assert_eq!(key.address(None), key.address(Some(GroqSlot::Speech)));
            let other = key.address(Some(GroqSlot::Legacy));
            let expected = if key == KeyProvider::Groq {
                KeyAddress::GroqLegacy
            } else {
                key.address(None)
            };
            assert_eq!(other, expected);
        }
    }
}
