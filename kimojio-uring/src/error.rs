// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use crate::{InvalidRequest, SubmitError};
use rustix::io::Errno;

/// The outcome of one failed operation. A refusal never reached Linux.
/// Cancellation and expiry do not guarantee that an operation had no effects.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum OperationError {
    #[error("request rejected: {0}")]
    Rejected(#[from] SubmitError),
    #[error("could not flush earlier submissions: {0}")]
    Flush(#[from] FlushError),
    #[error("operation canceled")]
    Canceled,
    /// The linked timer expired and the operation completed with ECANCELED.
    /// This takes precedence over a concurrent cancellation request. Linux
    /// does not identify which request caused the cancellation.
    /// A transport's own ETIMEDOUT remains an OS error.
    #[error("operation timed out")]
    TimedOut,
    #[error("operation would block")]
    WouldBlock,
    #[error("broken pipe")]
    BrokenPipe,
    #[error(transparent)]
    Os(Errno),
}

impl From<InvalidRequest> for OperationError {
    fn from(reason: InvalidRequest) -> Self {
        Self::Rejected(SubmitError::Invalid(reason))
    }
}

impl From<Errno> for OperationError {
    #[inline]
    fn from(error: Errno) -> Self {
        match error {
            Errno::CANCELED => Self::Canceled,
            Errno::AGAIN => Self::WouldBlock,
            Errno::PIPE => Self::BrokenPipe,
            other => Self::Os(other),
        }
    }
}

/// Linux could not make progress submitting or processing work.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum FlushError {
    #[error("drain completions before retrying: {0}")]
    Backpressure(#[source] Errno),
    #[error("the kernel consumed no pending submissions")]
    NoProgress,
    #[error(transparent)]
    Os(Errno),
}

/// Entering the ring can also fail while preparing a bounded wait.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum EnterError {
    #[error(transparent)]
    Flush(#[from] FlushError),
    #[error("wait duration exceeds the kernel timespec range")]
    WaitTooLong,
}

/// The request was not staged. A flush can have submitted older requests.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum AdmissionError {
    #[error(transparent)]
    Rejected(#[from] SubmitError),
    #[error("could not flush earlier submissions: {0}")]
    Flush(#[from] FlushError),
}

impl From<AdmissionError> for OperationError {
    fn from(error: AdmissionError) -> Self {
        match error {
            AdmissionError::Rejected(reason) => Self::Rejected(reason),
            AdmissionError::Flush(reason) => Self::Flush(reason),
        }
    }
}
