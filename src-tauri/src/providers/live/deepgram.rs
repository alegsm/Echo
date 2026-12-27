//! Deepgram Nova-3 while the user speaks: binary audio, and results that Deepgram finalizes on
//! its own. The messages are those of Deepgram's documentation as read on 2026-12-25. Where that
//! documentation is silent, a comment here says that the rule is Echo's.

use std::borrow::Cow;
use std::fmt;
use std::marker::PhantomData;
use std::time::Duration;

use reqwest::header::{HeaderName, HeaderValue, AUTHORIZATION};
use reqwest::Url;
use serde::de::value::MapAccessDeserializer;
use serde::de::{MapAccess, Visitor};
use serde::{Deserialize, Deserializer};

#[cfg(test)]
use super::transport::Connection;
use super::{
    pcm16le, Frame, KeepAlive, LiveAdapter, LiveEvent, LiveProvider, LiveReport, Malformed,
    Nova3Report, PeriodicCommit, Span, StopActions, Tail,
};
use crate::providers::deepgram::{query, usage, Nova3Options, PATH};
use crate::providers::{sensitive_header, whole_ms, ProviderError};
use crate::storage::HostedUsage;

const ORIGIN: &str = "wss://api.deepgram.com";
/// What usage and a diagnostic record call a live Nova-3 session. The request asks for `nova-3`.
pub(crate) const MODEL: &str = "nova-3-live";
/// What a live request carries beyond the parameters of every Nova-3 request. Deepgram recommends
/// 100 ms of silence before a pause ends a span for mixed languages, and Echo asks for it in all.
const LIVE_QUERY: [(&str, &str); 4] = [
    ("encoding", "linear16"),
    ("sample_rate", "16000"),
    ("interim_results", "true"),
    ("endpointing", "100"),
];
/// How far a result may reach back into audio whose words are final. The figure is Echo's.
/// Deepgram documents only that the next result starts where a final ended.
const OVERLAP_TOLERANCE_MS: u64 = 100;
/// Deepgram's streaming guide allows audio at up to 1.25 times the speed of speech. How the hosted
/// service treats a faster burst is unknown. It may slow it down. A chunk holds 100 ms.
const AUDIO_GAP: Duration = Duration::from_millis(80);

#[derive(Deserialize)]
struct Kind<'a> {
    #[serde(rename = "type", borrow)]
    name: Cow<'a, str>,
}

#[derive(Deserialize)]
struct ErrorKind<'a> {
    #[serde(borrow)]
    variant: Cow<'a, str>,
}

/// The one field of the summary that Echo reads, in seconds.
#[derive(Deserialize)]
struct Summary {
    duration: serde_json::Value,
}

/// The fields of a `Results` message that Echo needs. Whatever else it holds may be of any type.
#[derive(Deserialize)]
struct Results {
    /// In seconds, like `duration`.
    start: f64,
    duration: f64,
    /// Not among the fields that the reference requires.
    #[serde(default)]
    is_final: bool,
    channel: Object<Channel>,
}

#[derive(Deserialize)]
struct Channel {
    alternatives: Vec<Object<Alternative>>,
}

#[derive(Deserialize)]
struct Alternative {
    transcript: String,
}

/// A `T` that stands in the message as an object. A derived struct also accepts its fields as an
/// array.
struct Object<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Object<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Fields<T>(PhantomData<T>);

        impl<'de, T: Deserialize<'de>> Visitor<'de> for Fields<T> {
            type Value = T;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("an object")
            }

            fn visit_map<A: MapAccess<'de>>(self, fields: A) -> Result<T, A::Error> {
                T::deserialize(MapAccessDeserializer::new(fields))
            }
        }

        deserializer.deserialize_map(Fields(PhantomData)).map(Self)
    }
}

/// The audio a result covers, in whole milliseconds, so that a final to 3.260 s and a result from
/// 3.260 s meet exactly.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Stretch {
    start: u64,
    end: u64,
}

impl Stretch {
    fn of(results: &Results) -> Result<Self, Malformed> {
        let Results {
            start, duration, ..
        } = *results;
        if ![start, duration].iter().all(|n| n.is_finite() && *n >= 0.0) {
            return Err(Malformed);
        }
        let milliseconds = |seconds: f64| (seconds * 1_000.0).round() as u64;
        Ok(Self {
            start: milliseconds(start),
            end: milliseconds(start + duration),
        })
    }
}

/// A final with words. Its place in the list is the number of its span.
struct Final {
    stretch: Stretch,
    separator: &'static str,
}

/// Whether text in the script of `character` puts no space between its sentences: Thai, Hiragana,
/// Katakana, Han, CJK punctuation and the fullwidth forms. Hangul is not among them, so its
/// halfwidth letters from U+FFA0 are left out. The kana from U+1AFF0 fill four blocks in a row.
const fn is_unspaced(character: char) -> bool {
    matches!(
        character,
        '\u{0E00}'..='\u{0E7F}'
            | '\u{3001}'..='\u{30FF}'
            | '\u{31F0}'..='\u{31FF}'
            | '\u{3400}'..='\u{4DBF}'
            | '\u{4E00}'..='\u{9FFF}'
            | '\u{F900}'..='\u{FAFF}'
            | '\u{FF01}'..='\u{FF9F}'
            | '\u{FFE0}'..='\u{FFE6}'
            | '\u{1AFF0}'..='\u{1B16F}'
            | '\u{20000}'..='\u{3FFFF}'
    )
}

pub(crate) struct Nova3Live {
    path_and_query: String,
    usage: HostedUsage,
    finals: Vec<Final>,
    /// The last character of the final text.
    last: Option<char>,
    /// What the words cover that Deepgram is still revising. `None` when there are none.
    open: Option<Stretch>,
    unknown_messages: u32,
    schema_errors: u32,
    stale_results: u32,
    /// Where a test listens. A build without tests knows only `ORIGIN`.
    #[cfg(test)]
    pub origin: &'static str,
    #[cfg(test)]
    pub opened: Option<Box<dyn Connection>>,
}

impl Nova3Live {
    pub(crate) fn new(options: &Nova3Options) -> Self {
        let mut url =
            Url::parse(&format!("{ORIGIN}{PATH}")).expect("the compiled address is a URL");
        let options = Nova3Options {
            // The favorites of an inactive mode stay on this computer.
            favorites: match options.language {
                Some(_) => &[],
                None => options.favorites,
            },
            ..*options
        };
        let query = query(&options);
        url.query_pairs_mut()
            .extend_pairs(&query)
            .extend_pairs(LIVE_QUERY);
        Self {
            path_and_query: url.as_str()[ORIGIN.len()..].to_owned(),
            usage: usage(&query),
            finals: Vec::new(),
            last: None,
            open: None,
            unknown_messages: 0,
            schema_errors: 0,
            stale_results: 0,
            #[cfg(test)]
            origin: ORIGIN,
            #[cfg(test)]
            opened: None,
        }
    }

    /// The span after the last final. Its text decides about the space, not the language that was
    /// asked for, because one dictation can hold several.
    fn next_span(&self, text: &str) -> Span {
        let unspaced = |character: Option<char>| character.is_some_and(is_unspaced);
        let joins = unspaced(self.last) && unspaced(text.chars().next());
        Span {
            ordinal: self.finals.len(),
            separator: if joins { "" } else { " " },
            text: text.to_owned(),
        }
    }

    /// Deepgram gives a result a time range and no number, so the order of arrival numbers the
    /// finals. What an early, old or empty result means is Echo's rule, and so is the order of the
    /// checks. A final that is accepted ends after the one before it.
    fn read(&mut self, results: &Results) -> Result<Option<LiveEvent>, Malformed> {
        let stretch = Stretch::of(results)?;
        let alternatives = &results.channel.0.alternatives;
        let text = alternatives.first().ok_or(Malformed)?.0.transcript.trim();
        let overlaps = self.finals.last().is_some_and(|last| {
            let settled = last.stretch.end;
            stretch.end <= settled || settled.saturating_sub(stretch.start) > OVERLAP_TOLERANCE_MS
        });
        if !results.is_final {
            // The second case is that of open words that cover no time.
            let is_older = |open: Stretch| stretch.end < open.end || stretch.end <= open.start;
            if overlaps || self.open.is_some_and(is_older) {
                count(&mut self.stale_results);
                return Ok(None);
            }
            self.open = (!text.is_empty()).then_some(stretch);
            return Ok(Some(LiveEvent::Interim(self.next_span(text))));
        }
        if text.is_empty() {
            // There were no words after all. This takes the open ones back and settles nothing.
            self.open = None;
            return Ok(Some(LiveEvent::Interim(self.next_span(""))));
        }
        let same = |earlier: &Final| earlier.stretch == stretch;
        if let Some(ordinal) = self.finals.iter().rposition(same) {
            // The session compares the text and refuses a changed one.
            count(&mut self.stale_results);
            return Ok(Some(LiveEvent::Committed {
                span: Span {
                    ordinal,
                    separator: self.finals[ordinal].separator,
                    text: text.to_owned(),
                },
                acknowledges: false,
            }));
        }
        if overlaps {
            return Ok(Some(LiveEvent::Overlap));
        }
        let span = self.next_span(text);
        self.finals.push(Final {
            stretch,
            separator: span.separator,
        });
        self.last = text.chars().next_back();
        self.open = None;
        Ok(Some(LiveEvent::Committed {
            span,
            acknowledges: false,
        }))
    }
}

fn count(counter: &mut u32) {
    *counter = counter.saturating_add(1);
}

fn parse<'a, T: Deserialize<'a>>(message: &'a str) -> Result<T, Malformed> {
    serde_json::from_str(message).map_err(|_| Malformed)
}

fn control(message: &str) -> Frame {
    Frame::Text(message.to_owned())
}

impl LiveAdapter for Nova3Live {
    fn provider(&self) -> LiveProvider {
        LiveProvider::Nova3Live
    }

    #[cfg(not(test))]
    fn origin(&self) -> &'static str {
        ORIGIN
    }

    #[cfg(test)]
    fn origin(&self) -> &'static str {
        self.origin
    }

    #[cfg(test)]
    fn opened(&mut self) -> Option<Box<dyn Connection>> {
        self.opened.take()
    }

    fn path_and_query(&self) -> String {
        self.path_and_query.clone()
    }

    fn credential(&self, key: &str) -> Result<(HeaderName, HeaderValue), ProviderError> {
        Ok((AUTHORIZATION, sensitive_header(&format!("Token {key}"))?))
    }

    fn audio(&self, samples: &[i16]) -> Frame {
        Frame::Binary(pcm16le(samples))
    }

    fn tail(&self) -> Tail {
        Tail::Exact
    }

    fn audio_gap(&self) -> Option<Duration> {
        Some(AUDIO_GAP)
    }

    fn decode(&mut self, message: &str, requested: bool) -> Result<Option<LiveEvent>, Malformed> {
        // A derived struct would also accept its fields as an array.
        if !message.trim_start().starts_with('{') {
            return Err(Malformed);
        }
        match &*parse::<Kind>(message)?.name {
            "Results" => return self.read(&parse(message)?),
            // Deepgram documents it only as the summary after `CloseStream`. One that comes before
            // that can be no answer. It ends the dictation whatever its duration looks like.
            "Metadata" => {
                return Ok(requested.then(|| LiveEvent::Finished {
                    duration_ms: parse::<Summary>(message)
                        .ok()
                        .and_then(|summary| whole_ms(&summary.duration)),
                }))
            }
            "SpeechStarted" | "UtteranceEnd" => {}
            // Deepgram closes the connection after a fault it cannot go on from.
            "Error" if parse::<ErrorKind>(message).is_ok_and(|e| e.variant == "SchemaError") => {
                count(&mut self.schema_errors);
            }
            _ => count(&mut self.unknown_messages),
        }
        Ok(None)
    }

    fn keep_alive(&self) -> Option<KeepAlive> {
        // Deepgram closes after about 12 s without a message and recommends one every 3 to 5 s.
        // The capture sends silence too, but a microphone that stalls sends nothing.
        Some(KeepAlive {
            idle: Duration::from_secs(4),
            frame: control(r#"{"type":"KeepAlive"}"#),
        })
    }

    fn periodic_commit(&self) -> Option<PeriodicCommit> {
        None
    }

    fn stop(&self) -> StopActions {
        StopActions {
            quiet: Duration::ZERO,
            // Deepgram answers it with the results it still owes, a summary and a close.
            finish: control(r#"{"type":"CloseStream"}"#),
            end: None,
            // Its code is not documented. Faults are documented as 1008 and 1011, and everything
            // before a close has been read, so a normal one loses nothing.
            clean_close_ends: true,
        }
    }

    fn usage(&self) -> (&'static str, HostedUsage) {
        (MODEL, self.usage)
    }

    fn report(&self) -> Option<LiveReport> {
        Some(LiveReport {
            unknown_messages: self.unknown_messages,
            nova3: Some(Nova3Report {
                schema_errors: self.schema_errors,
                stale_results: self.stale_results,
                last_final_ms: self.finals.last().map_or(0, |last| last.stretch.end),
            }),
            ..LiveReport::default()
        })
    }
}

#[cfg(test)]
mod tests;
