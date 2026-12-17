// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use kimojio::{Errno, TimeoutError};
use rustls::unbuffered::{EncodeError, EncryptError};

/// Failure to establish a TLS stream. Deadlines have the same outcome
/// whether they expire before submission or while waiting on the socket.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum HandshakeError {
    #[error("socket operation failed: {0}")]
    Transport(#[source] Errno),
    #[error("TLS handshake failed: {0}")]
    Tls(#[from] rustls::Error),
    #[error("the server accepted unsupported TLS early data")]
    EarlyDataUnsupported,
    #[error("the TLS handshake exceeded its deadline")]
    Timeout,
    #[error("the TLS handshake was canceled")]
    Canceled,
    #[error("the peer closed the transport before the handshake completed")]
    Truncated,
    #[error("the TLS adapter could not complete the handshake: {0}")]
    Adapter(#[source] Box<dyn std::error::Error + Send + Sync>),
}

pub(super) fn interruption(error: Errno) -> Option<TimeoutError> {
    match error {
        Errno::TIME | Errno::TIMEDOUT => Some(TimeoutError::Timeout),
        Errno::CANCELED => Some(TimeoutError::Canceled),
        _ => None,
    }
}

impl From<Errno> for HandshakeError {
    fn from(error: Errno) -> Self {
        match interruption(error) {
            Some(TimeoutError::Timeout) => Self::Timeout,
            Some(TimeoutError::Canceled) => Self::Canceled,
            None => Self::Transport(error),
        }
    }
}

impl From<TlsError> for HandshakeError {
    fn from(error: TlsError) -> Self {
        match error {
            TlsError::Transport(e) => e.into(),
            TlsError::Timeout | TlsError::FlightInterrupted(TimeoutError::Timeout) => Self::Timeout,
            TlsError::Canceled | TlsError::FlightInterrupted(TimeoutError::Canceled) => {
                Self::Canceled
            }
            TlsError::Tls(e) => Self::Tls(e),
            TlsError::EarlyDataUnsupported => Self::EarlyDataUnsupported,
            TlsError::Truncated => Self::Truncated,
            other => Self::Adapter(Box::new(other)),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum TlsError {
    #[error("socket operation failed: {0}")]
    Transport(#[from] Errno),
    #[error("TLS protocol error: {0}")]
    Tls(#[from] rustls::Error),
    #[error("the server accepted unsupported TLS early data")]
    EarlyDataUnsupported,
    #[error("the TLS operation exceeded its deadline")]
    Timeout,
    #[error("the TLS operation was canceled")]
    Canceled,
    #[error("TLS control transmission was interrupted: {0:?}")]
    FlightInterrupted(TimeoutError),
    #[error("the peer closed the transport without close_notify")]
    Truncated,
    #[error("the TLS stream is closed")]
    Closed,
    #[error("the socket accepted no bytes of a pending TLS record")]
    WriteZero,
    #[error("the incomplete TLS message filled the receive buffer")]
    InputFull,
    #[error("unexpected rustls state while {0}")]
    UnexpectedState(&'static str),
    #[error("could not encode a TLS control record: {0}")]
    Encode(#[from] EncodeError),
    #[error("could not encrypt a TLS record: {0}")]
    Encrypt(#[from] EncryptError),
}

impl From<TimeoutError> for TlsError {
    fn from(error: TimeoutError) -> Self {
        match error {
            TimeoutError::Timeout => Self::Timeout,
            TimeoutError::Canceled => Self::Canceled,
        }
    }
}

impl From<TlsError> for Errno {
    fn from(error: TlsError) -> Self {
        match error {
            TlsError::Transport(e) => e,
            TlsError::Timeout => Self::TIMEDOUT,
            TlsError::Canceled => Self::CANCELED,
            TlsError::EarlyDataUnsupported => Self::NOTSUP,
            TlsError::Truncated => Self::CONNRESET,
            TlsError::FlightInterrupted(_)
            | TlsError::Closed
            | TlsError::WriteZero
            | TlsError::Encrypt(EncryptError::EncryptExhausted) => Self::PIPE,
            TlsError::Tls(_)
            | TlsError::InputFull
            | TlsError::UnexpectedState(_)
            | TlsError::Encode(_)
            | TlsError::Encrypt(EncryptError::InsufficientSize(_)) => Self::PROTO,
        }
    }
}
