//! What a live speech provider supplies to the shared session in `services::dictation::live`.
//! The session owns the socket, the timers, cancellation and the text. An adapter only says
//! where to connect, how to phrase each message and what an answer means.

use std::fmt;
use std::time::Duration;

use reqwest::header::{HeaderName, HeaderValue};

use super::keys::KeyProvider;
use super::ProviderError;
use crate::storage::HostedUsage;

pub(crate) mod deepgram;
#[cfg(test)]
pub(crate) mod fixtures;
pub(crate) mod scribe;
pub(crate) mod transport;

use scribe::ScribeError;

/// Every live provider receives 16-bit mono audio at this rate.
pub(crate) const SAMPLE_RATE: u32 = 16_000;

/// The closed name a diagnostic record gives a live provider.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LiveProvider {
    ScribeV3Live,
    Nova3Live,
    #[cfg(test)]
    JsonFixture,
    #[cfg(test)]
    BinaryFixture,
}

impl LiveProvider {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::ScribeV3Live => scribe::MODEL,
            Self::Nova3Live => deepgram::MODEL,
            #[cfg(test)]
            Self::JsonFixture => "json_fixture",
            #[cfg(test)]
            Self::BinaryFixture => "binary_fixture",
        }
    }

    /// The company that runs it.
    pub(crate) const fn company(self) -> KeyProvider {
        match self {
            Self::ScribeV3Live => KeyProvider::ElevenLabs,
            Self::Nova3Live => KeyProvider::Deepgram,
            #[cfg(test)]
            Self::JsonFixture => KeyProvider::Groq,
            #[cfg(test)]
            Self::BinaryFixture => KeyProvider::OpenAi,
        }
    }
}

/// One application message to the provider. It can hold audio, so it has no `Debug`.
#[derive(Clone)]
pub(crate) enum Frame {
    Text(String),
    Binary(Vec<u8>),
}

/// A stretch of text, numbered from zero within one connection.
///
/// An adapter gives a span the provider sends again the number it had, and gives a phrase the
/// user repeats a new one. The session never compares words to tell the two apart.
pub(crate) struct Span {
    pub ordinal: usize,
    /// What goes between this span and the text before it, if both have words.
    pub separator: &'static str,
    pub text: String,
}

impl fmt::Debug for Span {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "Span({}, <redacted>)", self.ordinal)
    }
}

#[derive(Debug)]
pub(crate) enum LiveEvent {
    /// Text the provider may still change. It replaces the interim text before it.
    Interim(Span),
    /// Text the provider will not change.
    Committed {
        span: Span,
        /// Whether this answers the outstanding commit, or the last request of the session.
        acknowledges: bool,
    },
    /// The provider has answered the last request and says no more. It brings no text.
    Finished {
        /// How much audio the provider says it processed, when it gives a usable number.
        duration_ms: Option<u64>,
    },
    /// Final text for audio whose words are final already. It can hold old and new words.
    Overlap,
    /// The provider refused the key after it had accepted the connection.
    Refused,
    /// The provider reported any other error.
    Failed,
}

/// The provider sent something its protocol does not allow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Malformed;

/// Sent whenever no application message has left for `idle`.
pub(crate) struct KeepAlive {
    pub idle: Duration,
    pub frame: Frame,
}

/// Sent after every `audio` of speech. The next one waits until the provider has answered.
pub(crate) struct PeriodicCommit {
    pub audio: Duration,
    pub frame: Frame,
    /// How much audio may follow the commit before the answer to it. The rest waits in the queue.
    pub unanswered: Option<Duration>,
}

/// What the last chunk of a dictation holds, which is seldom full.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tail {
    /// The captured samples and then silence up to a whole chunk.
    #[cfg(test)]
    Padded,
    /// The captured samples alone.
    Exact,
}

/// What an adapter noted for the diagnostic record: closed words and numbers, never anything the
/// provider wrote.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct LiveReport {
    /// The documented error the provider reported.
    pub provider_error: Option<ScribeError>,
    /// Well-formed messages of a type the adapter does not know. It ignored them.
    pub unknown_messages: u32,
    /// Final segments that the session did not take as the answer to a commit.
    pub unsolicited_commits: u32,
    /// What only Nova-3 has to say. It takes the place of the errors and the segments above.
    pub nova3: Option<Nova3Report>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Nova3Report {
    /// Messages of Echo's that Deepgram could not read. The stream went on.
    pub schema_errors: u32,
    /// Results that came again, or that were older than the text in their place.
    pub stale_results: u32,
    /// Where the last final with words ended, counted from the start of the audio.
    pub last_final_ms: u64,
}

/// How the provider's protocol ends.
pub(crate) struct StopActions {
    /// How long the last audio must have been gone before `finish`.
    pub quiet: Duration,
    /// Asks for the final result.
    pub finish: Frame,
    /// Sent after the final result, before the socket closes.
    pub end: Option<Frame>,
    /// Whether a normal close after `finish` has left also is the final result.
    pub clean_close_ends: bool,
}

pub(crate) trait LiveAdapter: Send {
    fn provider(&self) -> LiveProvider;
    /// `wss://` and a host name, compiled in. No setting and no window may supply it.
    fn origin(&self) -> &'static str;
    fn path_and_query(&self) -> String;
    /// The only place where the key travels. The value must be marked sensitive.
    fn credential(&self, key: &str) -> Result<(HeaderName, HeaderValue), ProviderError>;
    /// Wraps mono samples at `SAMPLE_RATE`. `pcm16le` gives their bytes.
    fn audio(&self, samples: &[i16]) -> Frame;
    fn tail(&self) -> Tail;
    /// The least time from one chunk of audio leaving to the next while the user speaks. After the
    /// stop nothing holds audio back. `None` sets no pace.
    fn audio_gap(&self) -> Option<Duration>;
    /// Reads one complete text message, whose size `transport` limits. `None` means it carries
    /// nothing the session needs. Neither documented protocol answers in binary, so the session
    /// refuses binary messages itself. `requested` says whether the message may answer an
    /// outstanding request for committed text.
    fn decode(&mut self, message: &str, requested: bool) -> Result<Option<LiveEvent>, Malformed>;
    fn keep_alive(&self) -> Option<KeepAlive>;
    fn periodic_commit(&self) -> Option<PeriodicCommit>;
    fn stop(&self) -> StopActions;
    /// The model and the choices of the request at `path_and_query`, as usage names them.
    fn usage(&self) -> (&'static str, HostedUsage);
    /// `None` leaves the diagnostic record without the part about the provider.
    fn report(&self) -> Option<LiveReport>;
    /// A connection the test has opened itself, in place of the name lookup and TCP. The origin
    /// is still checked, and a `wss` one still needs its TLS handshake.
    #[cfg(test)]
    fn opened(&mut self) -> Option<Box<dyn transport::Connection>> {
        None
    }
}

/// The settings of a recording choose its adapter, so its type is known only then.
impl LiveAdapter for Box<dyn LiveAdapter> {
    fn provider(&self) -> LiveProvider {
        (**self).provider()
    }
    fn origin(&self) -> &'static str {
        (**self).origin()
    }
    fn path_and_query(&self) -> String {
        (**self).path_and_query()
    }
    fn credential(&self, key: &str) -> Result<(HeaderName, HeaderValue), ProviderError> {
        (**self).credential(key)
    }
    fn audio(&self, samples: &[i16]) -> Frame {
        (**self).audio(samples)
    }
    fn tail(&self) -> Tail {
        (**self).tail()
    }
    fn audio_gap(&self) -> Option<Duration> {
        (**self).audio_gap()
    }
    fn decode(&mut self, message: &str, requested: bool) -> Result<Option<LiveEvent>, Malformed> {
        (**self).decode(message, requested)
    }
    fn keep_alive(&self) -> Option<KeepAlive> {
        (**self).keep_alive()
    }
    fn periodic_commit(&self) -> Option<PeriodicCommit> {
        (**self).periodic_commit()
    }
    fn stop(&self) -> StopActions {
        (**self).stop()
    }
    fn usage(&self) -> (&'static str, HostedUsage) {
        (**self).usage()
    }
    fn report(&self) -> Option<LiveReport> {
        (**self).report()
    }
    #[cfg(test)]
    fn opened(&mut self) -> Option<Box<dyn transport::Connection>> {
        (**self).opened()
    }
}

pub(crate) fn pcm16le(samples: &[i16]) -> Vec<u8> {
    samples
        .iter()
        .flat_map(|sample| sample.to_le_bytes())
        .collect()
}

#[cfg(test)]
mod tests;
