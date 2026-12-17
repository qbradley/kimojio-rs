// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use kimojio::{Errno, TimeoutError};
use rustls::unbuffered::{EncodeError, EncryptError};

/// TLS failures retain their cause during construction. Established streams
/// report `Errno` as required by Kimojio's stream traits.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum TlsError {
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
            TlsError::Closed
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
