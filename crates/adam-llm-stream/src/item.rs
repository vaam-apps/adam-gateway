//! The items of the stream.

/// Why the answer ended, as the trailer's code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stop {
    /// 0: `stop`, `end_turn` or `completed`.
    Stop,
    /// 1: `length` or `max_tokens`.
    Length,
    /// 2: anything else.
    Other,
    /// 3: the answer ends with tool calls to run.
    ToolCalls,
}

impl Stop {
    /// The wire code.
    #[must_use]
    pub fn code(self) -> u64 {
        match self {
            Self::Stop => 0,
            Self::Length => 1,
            Self::Other => 2,
            Self::ToolCalls => 3,
        }
    }

    /// A code read from the wire; one this version does not know reads as [`Stop::Other`].
    #[must_use]
    pub fn from_code(code: u64) -> Self {
        match code {
            0 => Self::Stop,
            1 => Self::Length,
            3 => Self::ToolCalls,
            _ => Self::Other,
        }
    }
}

/// The class of an error item.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorClass {
    /// 0: the provider refused or failed the call.
    Provider,
    /// 1: the provider went silent past the read timeout.
    Silent,
    /// 2: the provider closed the stream early.
    Closed,
    /// 3: the gateway failed.
    Gateway,
}

impl ErrorClass {
    /// The wire code.
    #[must_use]
    pub fn code(self) -> u64 {
        match self {
            Self::Provider => 0,
            Self::Silent => 1,
            Self::Closed => 2,
            Self::Gateway => 3,
        }
    }

    /// A code read from the wire; one this version does not know reads as [`ErrorClass::Gateway`].
    #[must_use]
    pub fn from_code(code: u64) -> Self {
        match code {
            0 => Self::Provider,
            1 => Self::Silent,
            2 => Self::Closed,
            _ => Self::Gateway,
        }
    }

    /// Whether a client may retry: classes 1 and 2.
    #[must_use]
    pub fn retryable(self) -> bool {
        matches!(self, Self::Silent | Self::Closed)
    }
}

/// One item of the stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Item {
    /// `[1, {0: id, 1: model, 2: created}]`: exactly one, first.
    Header {
        /// The provider's response id.
        id: String,
        /// The catalogue id of the model.
        model: String,
        /// Unix seconds, when the provider sent one.
        created: Option<u64>,
    },
    /// A bare CBOR text string: a batch of the answer's text.
    Text(String),
    /// `[2, {0: stop, 1: input, 2: output, 3: cached, 4: reasoning}]`: exactly one, last, on success.
    Trailer {
        /// Why the answer ended.
        stop: Stop,
        /// Input tokens.
        input_tokens: u64,
        /// Output tokens.
        output_tokens: u64,
        /// Cached input tokens, when known.
        cached_input_tokens: Option<u64>,
        /// Reasoning output tokens, when known.
        reasoning_output_tokens: Option<u64>,
    },
    /// `[3, text]`: a batch of the provider's reasoning summary.
    Reasoning(String),
    /// `[4, {0: call_id, 1: name, 2: arguments}]`: one complete tool call.
    ToolCall {
        /// The call id.
        call_id: String,
        /// The function name.
        name: String,
        /// The arguments, as JSON text.
        arguments: String,
    },
    /// `[5, {0: class, 1: retryable, 2: message}]`: ends the stream instead of a trailer.
    Error {
        /// The class.
        class: ErrorClass,
        /// Whether a retry may work.
        retryable: bool,
        /// Fixed text written by the gateway.
        message: String,
    },
    /// `[6]`.
    KeepAlive,
    /// An array whose kind this version does not know. A client skips it. Never encoded.
    Unknown(u64),
}

impl Item {
    /// Whether the item ends the stream: a trailer or an error. A stream that ends without one was cut.
    #[must_use]
    pub fn is_closing(&self) -> bool {
        matches!(self, Self::Trailer { .. } | Self::Error { .. })
    }
}
