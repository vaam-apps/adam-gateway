//! The messages of the live dictation session (`GET {speech}/stream`): each is **one CBOR map with integer keys**, carried as
//! one binary WebSocket frame. The table of keys is in `docs/speech.md`; the constants here are that table.
//!
//! The edge in front of the gateway checks a signed ticket and each signed message, and forwards each payload as one binary
//! frame. The gateway reads the map and nothing else: it checks no signature. A text frame, a map that is not one, a key of the
//! wrong type, an unknown message type: all are [`Malformed`], which the session answers with `error bad_message`. A key the
//! table does not name is ignored, so a later field does not break an older gateway.

use ciborium::value::{Integer, Value};

/// The key of the message type, in every message.
pub const K_TYPE: u64 = 0;

/// Message types, up (client to gateway).
pub const T_START: u64 = 1;
/// `audio`.
pub const T_AUDIO: u64 = 2;
/// `stop`.
pub const T_STOP: u64 = 3;
/// Message types, down (gateway to client): `ready`.
pub const T_READY: u64 = 16;
/// `partial`.
pub const T_PARTIAL: u64 = 17;
/// `final`.
pub const T_FINAL: u64 = 18;
/// `done`.
pub const T_DONE: u64 = 19;
/// `error`.
pub const T_ERROR: u64 = 20;

/// `start`: `codec` (text), `rate`, `channels`, `language` (text, optional), `model` (text, optional).
pub const K_CODEC: u64 = 1;
/// `start`: the sample rate, 16000.
pub const K_RATE: u64 = 2;
/// `start`: the channels, 1.
pub const K_CHANNELS: u64 = 3;
/// `start`: the language, optional.
pub const K_LANGUAGE: u64 = 4;
/// `start`: the model, optional.
pub const K_MODEL: u64 = 5;
/// `audio`: the sequence number.
pub const K_SEQ: u64 = 1;
/// `audio`: the data: an array of Opus packets, or the bytes of PCM.
pub const K_DATA: u64 = 2;
/// `ready`: the longest session, in seconds.
pub const K_MAX_SECS: u64 = 1;
/// `partial` and `final`: the segment's number.
pub const K_SEGMENT: u64 = 1;
/// `partial` and `final`: the text.
pub const K_TEXT: u64 = 2;
/// `done`: the seconds billed.
pub const K_BILLED_SECS: u64 = 1;
/// `done`: the call's billing id, when the gateway debits.
pub const K_BILLING_ID: u64 = 2;
/// `error`: the code.
pub const K_CODE: u64 = 1;

/// What `start` says about the audio that follows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    /// Opus packets of 16 kHz mono.
    Opus,
    /// Raw signed 16-bit little-endian PCM, 16 kHz mono.
    Pcm16,
}

/// The first message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Start {
    /// How the audio is coded.
    pub codec: Codec,
    /// The sample rate.
    pub rate: u64,
    /// The channels.
    pub channels: u64,
    /// The language, when given.
    pub language: Option<String>,
    /// The model, when given.
    pub model: Option<String>,
}

/// The audio of one `audio` message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Data {
    /// Opus packets.
    Opus(Vec<Vec<u8>>),
    /// PCM bytes.
    Pcm(Vec<u8>),
}

/// A message from the client.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Up {
    /// The session's first message.
    Start(Start),
    /// Some audio.
    Audio {
        /// The sequence number, which grows with each message.
        seq: u64,
        /// The audio.
        data: Data,
    },
    /// The client has no more audio.
    Stop,
}

/// A message that is not one the session reads. Carries nothing of the bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the message is not valid")]
pub struct Malformed;

fn key(value: u64) -> Value {
    Value::Integer(Integer::from(value))
}

fn field(map: &[(Value, Value)], wanted: u64) -> Option<&Value> {
    map.iter()
        .find(|(k, _)| matches!(k, Value::Integer(i) if u64::try_from(*i) == Ok(wanted)))
        .map(|(_, v)| v)
}

fn uint(value: &Value) -> Result<u64, Malformed> {
    match value {
        Value::Integer(i) => u64::try_from(*i).map_err(|_| Malformed),
        _ => Err(Malformed),
    }
}

fn text(value: &Value) -> Result<&str, Malformed> {
    match value {
        Value::Text(text) => Ok(text),
        _ => Err(Malformed),
    }
}

/// Read one payload.
///
/// # Errors
/// [`Malformed`] when it is not a CBOR map with the keys its type needs.
pub fn parse(payload: &[u8]) -> Result<Up, Malformed> {
    let value: Value = ciborium::de::from_reader(payload).map_err(|_| Malformed)?;
    let Value::Map(map) = value else {
        return Err(Malformed);
    };
    let kind = uint(field(&map, K_TYPE).ok_or(Malformed)?)?;
    match kind {
        T_START => {
            let codec = match text(field(&map, K_CODEC).ok_or(Malformed)?)? {
                "opus" => Codec::Opus,
                "pcm16" => Codec::Pcm16,
                _ => return Err(Malformed),
            };
            let optional = |wanted| -> Result<Option<String>, Malformed> {
                field(&map, wanted)
                    .map(|v| text(v).map(str::to_owned))
                    .transpose()
            };
            Ok(Up::Start(Start {
                codec,
                rate: uint(field(&map, K_RATE).ok_or(Malformed)?)?,
                channels: uint(field(&map, K_CHANNELS).ok_or(Malformed)?)?,
                language: optional(K_LANGUAGE)?,
                model: optional(K_MODEL)?,
            }))
        }
        T_AUDIO => {
            let seq = uint(field(&map, K_SEQ).ok_or(Malformed)?)?;
            let data = match field(&map, K_DATA).ok_or(Malformed)? {
                Value::Bytes(bytes) => Data::Pcm(bytes.clone()),
                Value::Array(items) => Data::Opus(
                    items
                        .iter()
                        .map(|item| match item {
                            Value::Bytes(bytes) => Ok(bytes.clone()),
                            _ => Err(Malformed),
                        })
                        .collect::<Result<_, _>>()?,
                ),
                _ => return Err(Malformed),
            };
            Ok(Up::Audio { seq, data })
        }
        T_STOP => Ok(Up::Stop),
        _ => Err(Malformed),
    }
}

fn encode(pairs: Vec<(u64, Value)>) -> Vec<u8> {
    let map = Value::Map(pairs.into_iter().map(|(k, v)| (key(k), v)).collect());
    let mut out = Vec::new();
    // Writing a map of integers, text and bytes into a `Vec` cannot fail.
    if ciborium::ser::into_writer(&map, &mut out).is_err() {
        out.clear();
    }
    out
}

fn number(value: u64) -> Value {
    Value::Integer(Integer::from(value))
}

/// `ready`.
#[must_use]
pub fn ready(max_secs: u64) -> Vec<u8> {
    encode(vec![
        (K_TYPE, number(T_READY)),
        (K_MAX_SECS, number(max_secs)),
    ])
}

/// `partial`.
#[must_use]
pub fn partial(segment: u64, text: &str) -> Vec<u8> {
    encode(vec![
        (K_TYPE, number(T_PARTIAL)),
        (K_SEGMENT, number(segment)),
        (K_TEXT, Value::Text(text.to_owned())),
    ])
}

/// `final`.
#[must_use]
pub fn final_(segment: u64, text: &str) -> Vec<u8> {
    encode(vec![
        (K_TYPE, number(T_FINAL)),
        (K_SEGMENT, number(segment)),
        (K_TEXT, Value::Text(text.to_owned())),
    ])
}

/// `done`.
#[must_use]
pub fn done(billed_secs: u64, billing_id: Option<&str>) -> Vec<u8> {
    let mut pairs = vec![
        (K_TYPE, number(T_DONE)),
        (K_BILLED_SECS, number(billed_secs)),
    ];
    if let Some(id) = billing_id {
        pairs.push((K_BILLING_ID, Value::Text(id.to_owned())));
    }
    encode(pairs)
}

/// The codes of an `error`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Code {
    /// The balance is spent.
    OutOfCredit,
    /// No speech service answered, or the balance could not be read.
    SpeechUnavailable,
    /// The audio could not be decoded.
    BadAudio,
    /// The message is not one the session reads.
    BadMessage,
    /// The session reached its longest.
    TimeLimit,
}

impl Code {
    /// The code as it is written on the wire, and as a log reason.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OutOfCredit => "out_of_credit",
            Self::SpeechUnavailable => "speech_unavailable",
            Self::BadAudio => "bad_audio",
            Self::BadMessage => "bad_message",
            Self::TimeLimit => "time_limit",
        }
    }
}

/// `error`.
#[must_use]
pub fn error(code: Code) -> Vec<u8> {
    encode(vec![
        (K_TYPE, number(T_ERROR)),
        (K_CODE, Value::Text(code.as_str().to_owned())),
    ])
}

/// A client message, for a test or a client written against this module.
#[must_use]
pub fn up(message: &Up) -> Vec<u8> {
    match message {
        Up::Start(start) => {
            let mut pairs = vec![
                (K_TYPE, number(T_START)),
                (
                    K_CODEC,
                    Value::Text(
                        match start.codec {
                            Codec::Opus => "opus",
                            Codec::Pcm16 => "pcm16",
                        }
                        .to_owned(),
                    ),
                ),
                (K_RATE, number(start.rate)),
                (K_CHANNELS, number(start.channels)),
            ];
            if let Some(language) = &start.language {
                pairs.push((K_LANGUAGE, Value::Text(language.clone())));
            }
            if let Some(model) = &start.model {
                pairs.push((K_MODEL, Value::Text(model.clone())));
            }
            encode(pairs)
        }
        Up::Audio { seq, data } => encode(vec![
            (K_TYPE, number(T_AUDIO)),
            (K_SEQ, number(*seq)),
            (
                K_DATA,
                match data {
                    Data::Pcm(bytes) => Value::Bytes(bytes.clone()),
                    Data::Opus(packets) => {
                        Value::Array(packets.iter().cloned().map(Value::Bytes).collect())
                    }
                },
            ),
        ]),
        Up::Stop => encode(vec![(K_TYPE, number(T_STOP))]),
    }
}

/// A message from the gateway, read back (for a test or a client).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Down {
    /// `ready`.
    Ready {
        /// The longest session, in seconds.
        max_secs: u64,
    },
    /// `partial`.
    Partial {
        /// The segment's number.
        segment: u64,
        /// The text so far.
        text: String,
    },
    /// `final`.
    Final {
        /// The segment's number.
        segment: u64,
        /// The text.
        text: String,
    },
    /// `done`.
    Done {
        /// The seconds billed.
        billed_secs: u64,
        /// The billing id, when the gateway debits.
        billing_id: Option<String>,
    },
    /// `error`.
    Error {
        /// The code, as written.
        code: String,
    },
}

/// Read a message of the gateway.
///
/// # Errors
/// [`Malformed`] when it is not one.
pub fn down(payload: &[u8]) -> Result<Down, Malformed> {
    let value: Value = ciborium::de::from_reader(payload).map_err(|_| Malformed)?;
    let Value::Map(map) = value else {
        return Err(Malformed);
    };
    let need = |wanted| field(&map, wanted).ok_or(Malformed);
    match uint(need(K_TYPE)?)? {
        T_READY => Ok(Down::Ready {
            max_secs: uint(need(K_MAX_SECS)?)?,
        }),
        T_PARTIAL => Ok(Down::Partial {
            segment: uint(need(K_SEGMENT)?)?,
            text: text(need(K_TEXT)?)?.to_owned(),
        }),
        T_FINAL => Ok(Down::Final {
            segment: uint(need(K_SEGMENT)?)?,
            text: text(need(K_TEXT)?)?.to_owned(),
        }),
        T_DONE => Ok(Down::Done {
            billed_secs: uint(need(K_BILLED_SECS)?)?,
            billing_id: field(&map, K_BILLING_ID)
                .map(|v| text(v).map(str::to_owned))
                .transpose()?,
        }),
        T_ERROR => Ok(Down::Error {
            code: text(need(K_CODE)?)?.to_owned(),
        }),
        _ => Err(Malformed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_up_message_round_trips() {
        for message in [
            Up::Start(Start {
                codec: Codec::Opus,
                rate: 16_000,
                channels: 1,
                language: Some("fr".into()),
                model: Some("m".into()),
            }),
            Up::Start(Start {
                codec: Codec::Pcm16,
                rate: 16_000,
                channels: 1,
                language: None,
                model: None,
            }),
            Up::Audio {
                seq: 7,
                data: Data::Opus(vec![vec![1, 2], vec![3]]),
            },
            Up::Audio {
                seq: 8,
                data: Data::Pcm(vec![0, 1, 2, 3]),
            },
            Up::Stop,
        ] {
            assert_eq!(parse(&up(&message)), Ok(message));
        }
    }

    #[test]
    fn every_down_message_round_trips_with_integer_keys() {
        assert_eq!(down(&ready(120)), Ok(Down::Ready { max_secs: 120 }));
        assert_eq!(
            down(&partial(2, "bonjour")),
            Ok(Down::Partial {
                segment: 2,
                text: "bonjour".into()
            })
        );
        assert_eq!(
            down(&final_(2, "bonjour.")),
            Ok(Down::Final {
                segment: 2,
                text: "bonjour.".into()
            })
        );
        assert_eq!(
            down(&done(61, Some("b-1"))),
            Ok(Down::Done {
                billed_secs: 61,
                billing_id: Some("b-1".into())
            })
        );
        assert_eq!(
            down(&error(Code::TimeLimit)),
            Ok(Down::Error {
                code: "time_limit".into()
            })
        );
        // The type is key 0, an integer: the bytes of `{0: 16, 1: 120}` are a2 00 10 01 18 78.
        assert_eq!(ready(120), [0xa2, 0x00, 0x10, 0x01, 0x18, 0x78]);
    }

    #[test]
    fn what_is_not_a_message_is_malformed() {
        let bad: &[&[u8]] = &[
            b"",
            b"{\"type\":\"start\"}",
            &[0x80],                   // an empty array
            &[0xa0],                   // an empty map: no type
            &[0xa1, 0x00, 0x09],       // an unknown type
            &[0xa1, 0x00, 0x01],       // `start` without its fields
            &[0xa1, 0x00, 0x02],       // `audio` without its fields
            &[0xa1, 0x61, 0x61, 0x01], // a text key
        ];
        for payload in bad {
            assert_eq!(parse(payload), Err(Malformed), "{payload:?}");
        }
        // A wrong type for a field, and an unknown codec.
        let wrong = up(&Up::Start(Start {
            codec: Codec::Opus,
            rate: 16_000,
            channels: 1,
            language: None,
            model: None,
        }));
        let mut tampered = wrong.clone();
        let at = tampered.windows(4).position(|w| w == b"opus").unwrap();
        tampered[at..at + 4].copy_from_slice(b"flac");
        assert_eq!(parse(&tampered), Err(Malformed));
        // A key that the table does not name is ignored.
        let extra = [0xa2, 0x00, 0x03, 0x18, 0x63, 0x00];
        assert_eq!(parse(&extra), Ok(Up::Stop));
    }
}
