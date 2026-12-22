// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The ring owns the input until release. The consumer sees only the final
//! output, even when it checks for readiness while Linux is using the input.

#![forbid(unsafe_code)]

use super::{Entry, Prepared, Success};
use crate::{OperationError, SubmitError};
use std::cell::{Cell, Ref, RefCell};
use std::rc::Rc;

/// Both plain and buffer-returning operations have one fallible result.
/// Replacing it for executor policy must preserve the returned storage.
pub trait Output: Sized {
    fn error(&self) -> Option<OperationError>;
    fn with_error(self, error: OperationError) -> Self;
}

impl<T> Output for Result<T, OperationError> {
    fn error(&self) -> Option<OperationError> {
        self.as_ref().err().copied()
    }
    fn with_error(self, error: OperationError) -> Self {
        Err(error)
    }
}

impl<B, T> Output for (B, Result<T, OperationError>) {
    fn error(&self) -> Option<OperationError> {
        self.1.error()
    }
    fn with_error(self, error: OperationError) -> Self {
        (self.0, Err(error))
    }
}

// Only the typed conversion varies. The driver can read the entry directly
// through Rc<Slot<dyn Publish>> without dispatching through a trait method.
pub(super) struct Slot<P: ?Sized> {
    pub(super) entry: Entry,
    pub(super) result: P,
}

struct Conversion<B, T> {
    input: Cell<Option<B>>,
    output: RefCell<Option<T>>,
    finish: fn(B, Result<Success, OperationError>) -> T,
}

impl<B, T: Output> Slot<Conversion<B, T>> {
    fn empty(finish: fn(B, Result<Success, OperationError>) -> T) -> Rc<Self> {
        Rc::new(Self {
            entry: Entry::new(Default::default(), super::Lease::None),
            result: Conversion {
                input: Cell::new(None),
                output: RefCell::new(None),
                finish,
            },
        })
    }

    fn prepare(
        &mut self,
        buffer: B,
        prepare: impl FnOnce(&mut B) -> Result<Entry, OperationError>,
    ) -> Result<(), OperationError> {
        // Inline buffers must reach their final address before encoding the SQE.
        match prepare(self.result.input.get_mut().insert(buffer)) {
            Ok(entry) => {
                self.entry = entry;
                Ok(())
            }
            Err(error) => {
                self.result.publish(Err(error));
                Err(error)
            }
        }
    }
}

type TransferSlot<B> = Slot<Conversion<B, (B, Result<usize, OperationError>)>>;

/// Stable storage for one scalar transfer at a time. Take the receipt's
/// output and drop the completion notification before preparing the next
/// transfer. While either still holds the slot, a new request fails with
/// `OperationError::Rejected(SubmitError::TicketBusy)` and returns its own buffer.
pub struct TransferTicket<B>(Rc<TransferSlot<B>>);

impl<B> Default for TransferTicket<B> {
    fn default() -> Self {
        Self(Slot::empty(|buffer, result| {
            (buffer, result.map(Success::count))
        }))
    }
}

impl<B: 'static> TransferTicket<B> {
    pub fn new() -> Self {
        Self::default()
    }

    pub(super) fn prepare(
        &mut self,
        buffer: B,
        prepare: impl FnOnce(&mut B) -> Result<Entry, OperationError>,
    ) -> super::Transfer<B> {
        let Some(storage) = Rc::get_mut(&mut self.0) else {
            return super::Transfer::failed(
                buffer,
                OperationError::Rejected(SubmitError::TicketBusy),
            );
        };
        // An abandoned receipt may have left an unclaimed result.
        storage.result.output.get_mut().take();
        let result = storage.prepare(buffer, prepare);
        Request::from_slot(self.0.clone(), result)
    }
}

pub(super) trait Publish {
    fn publish(&self, result: Result<Success, OperationError>);
    fn error(&self) -> Option<OperationError>;
}

impl<B, T: Output> Publish for Conversion<B, T> {
    fn publish(&self, result: Result<Success, OperationError>) {
        let input = self.input.take().expect("operation already completed");
        self.output.replace(Some((self.finish)(input, result)));
    }
    fn error(&self) -> Option<OperationError> {
        self.output.borrow().as_ref().and_then(Output::error)
    }
}

trait Consumer<T> {
    fn output(&self) -> &RefCell<Option<T>>;
}

impl<B: 'static, T: 'static> Consumer<T> for Slot<Conversion<B, T>> {
    fn output(&self) -> &RefCell<Option<T>> {
        &self.result.output
    }
}

/// The consumer of exactly one operation. Dropping it cannot release
/// storage while the kernel can still access it.
pub struct Receipt<T>(Option<Rc<dyn Consumer<T>>>);

impl<T: 'static> Receipt<T> {
    pub fn is_taken(&self) -> bool {
        self.0.is_none()
    }

    /// Borrow the completed output without consuming it.
    pub fn get(&self) -> Option<Ref<'_, T>> {
        Ref::filter_map(self.0.as_ref()?.output().borrow(), Option::as_ref).ok()
    }

    /// None before completion or after the output has been taken.
    pub fn try_take(&mut self) -> Option<T> {
        let output = self.0.as_ref()?.output().take()?;
        self.0.take();
        Some(output)
    }
}

/// An owned submission and its statically typed output channel.
#[must_use]
pub struct Request<T> {
    pub(super) plan: Result<Prepared, OperationError>,
    receipt: Receipt<T>,
}

impl<T: 'static> Request<Result<T, OperationError>> {
    pub fn failed(error: OperationError) -> Self {
        Self::build((), |_| Err(error), |(), result| Err(result.err().unwrap()))
    }
}

impl<T: Output + 'static> Request<T> {
    pub(super) fn build<B: 'static>(
        buffer: B,
        prepare: impl FnOnce(&mut B) -> Result<Entry, OperationError>,
        finish: fn(B, Result<Success, OperationError>) -> T,
    ) -> Self {
        let mut slot = Slot::empty(finish);
        let result = Rc::get_mut(&mut slot).unwrap().prepare(buffer, prepare);
        Self::from_slot(slot, result)
    }

    fn from_slot<B: 'static>(
        slot: Rc<Slot<Conversion<B, T>>>,
        result: Result<(), OperationError>,
    ) -> Self {
        Self {
            plan: result.map(|()| Prepared { slot: slot.clone() }),
            receipt: Receipt(Some(slot)),
        }
    }

    /// On preparation failure the output is already available. Otherwise
    /// submit the plan or refuse it locally to return the original owner.
    pub fn split(self) -> (Result<Prepared, OperationError>, Receipt<T>) {
        (self.plan, self.receipt)
    }
}
