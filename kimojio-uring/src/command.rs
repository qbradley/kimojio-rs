// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use crate::{
    Buffer, BufferMut, File, Id, Operation, Resources, Ring, RingId, RingState, SubmitError, op,
    raw::Submission, stable::Stable,
};
use rustix::io_uring::{IoringOp, IoringUringCmdFlags, io_uring_sqe};
use std::{any::Any, mem::MaybeUninit};

/// The device's command selector and the 80 bytes starting at SQE offset 48.
#[derive(Debug, Clone, Copy)]
pub struct CommandData {
    pub opcode: u32,
    pub bytes: [u8; 80],
}

/// Raw CQE32 fields. A positive result can be a device status, not a byte
/// count. Interpret extension words only when the device defines them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandResult {
    pub result: i32,
    pub flags: u32,
    pub extra: [u64; 2],
}

/// An owned allocation returned by [`Command::with_state`].
pub struct CommandState(Box<dyn Any>);

impl CommandState {
    /// Check the original type without taking ownership.
    pub fn is<T: 'static>(&self) -> bool {
        self.0.is::<T>()
    }

    /// Recover the original box without reallocating. A mismatch returns
    /// the state intact so another handler can try it.
    pub fn downcast<T: 'static>(self) -> Result<Box<T>, Self> {
        self.0.downcast().map_err(Self)
    }
}

impl std::fmt::Debug for CommandState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CommandState").finish_non_exhaustive()
    }
}

/// Storage retained until the command finishes, including on cancellation.
#[derive(Debug)]
pub enum CommandResources<S = CommandState> {
    None,
    Input(Buffer),
    /// The length is unchanged. Call [`BufferMut::advance_mut`] only after
    /// the device protocol confirms the exact initialized prefix.
    Output(BufferMut),
    State(S),
}

/// Opaque state between command preparation and the terminal CQE.
pub struct PendingState(Stable<dyn Any>);

/// Resource type for generic wrappers around [`Ring::uring_cmd`]. Only a
/// terminal completion converts this to the callback's [`CommandResources`].
pub type Pending = CommandResources<PendingState>;

impl Pending {
    #[inline]
    pub(super) fn complete(self) -> CommandResources {
        match self {
            Self::None => CommandResources::None,
            Self::Input(buffer) => CommandResources::Input(buffer),
            Self::Output(buffer) => CommandResources::Output(buffer),
            Self::State(state) => CommandResources::State(CommandState(state.0.into_box())),
        }
    }
}

/// A single-shot device request. The preparation closure runs during
/// [`Ring::uring_cmd`], after admission checks, and is never stored in the ring.
pub struct Command<T, F> {
    owner: T,
    prepare: F,
    fixed_index: fn(&T, RingId) -> Result<Option<u16>, SubmitError>,
}

impl Command<(), ()> {
    /// A command that needs no storage outside its SQE.
    #[inline]
    pub fn new(data: CommandData) -> Command<(), impl FnOnce(()) -> (CommandData, Pending)> {
        Command {
            owner: (),
            prepare: move |()| (data, CommandResources::None),
            fixed_index: |_, _| Ok(None),
        }
    }

    /// Give the device the initialized input bytes. A fixed lease selects
    /// `IORING_URING_CMD_FIXED` and its index. The driver must support it.
    pub fn write(
        buffer: Buffer,
        prepare: impl FnOnce(&[u8]) -> CommandData,
    ) -> Command<Buffer, impl FnOnce(Buffer) -> (CommandData, Pending)> {
        Command {
            owner: buffer,
            fixed_index: Buffer::fixed_index,
            prepare: move |buffer: Buffer| {
                let data = prepare(buffer.as_ref());
                (data, CommandResources::Input(buffer))
            },
        }
    }

    /// Give the device only the destination's spare capacity. As with
    /// [`Self::write`], a fixed lease selects the registered buffer index.
    /// The driver cannot infer the number of bytes written from a status code.
    pub fn read(
        buffer: impl Into<BufferMut>,
        prepare: impl FnOnce(&mut [MaybeUninit<u8>]) -> CommandData,
    ) -> Command<BufferMut, impl FnOnce(BufferMut) -> (CommandData, Pending)> {
        Command {
            owner: buffer.into(),
            fixed_index: BufferMut::fixed_index,
            prepare: move |mut buffer: BufferMut| {
                let data = prepare(buffer.spare_capacity_mut());
                (data, CommandResources::Output(buffer))
            },
        }
    }

    /// Build a command from stable, application-defined storage. Pointers
    /// into the allocation survive movement of the operation table.
    pub fn with_state<T: 'static>(
        state: Box<T>,
        prepare: impl FnOnce(&mut T) -> CommandData,
    ) -> Command<Box<T>, impl FnOnce(Box<T>) -> (CommandData, Pending)> {
        Command {
            owner: state,
            fixed_index: |_, _| Ok(None),
            prepare: move |state: Box<T>| {
                let (state, data) = Stable::prepare(state, prepare);
                (data, CommandResources::State(PendingState(state.erase())))
            },
        }
    }
}

struct DeviceCommand<T, F> {
    file: File,
    command: Command<T, F>,
}

impl<T, F: FnOnce(T) -> (CommandData, Pending)> op::Single for DeviceCommand<T, F> {
    fn file(&self) -> Option<File> {
        Some(self.file)
    }

    fn prepare_sqe(
        &mut self,
        state: &RingState,
        sqe: &mut io_uring_sqe,
    ) -> Result<(), SubmitError> {
        op::control(state, sqe, self.file, IoringOp::UringCmd)?;
        if let Some(index) = (self.command.fixed_index)(&self.command.owner, state.identity)? {
            sqe.op_flags.uring_cmd_flags = IoringUringCmdFlags::FIXED;
            sqe.buf.buf_index = index;
        }
        Ok(())
    }

    fn into_operation(self, submission: &mut Submission, _: &mut Resources) -> Operation {
        let (data, resources) = (self.command.prepare)(self.command.owner);
        submission.entry.off_or_addr2.cmd_op.cmd_op = data.opcode;
        submission.write_command(data.bytes);
        Operation::Command(resources)
    }
}

impl<S: std::borrow::BorrowMut<RingState>> Ring<S> {
    /// Submit one device command. A local refusal returns the original owner
    /// without calling the preparation closure. [`crate::Handler::command_completed`]
    /// receives the raw result and owner even on a kernel error.
    ///
    /// # Safety
    /// The selector and bytes must match this file's driver. Every embedded
    /// address must remain valid, aligned, and accessible for the specified
    /// length and direction until the terminal CQE. Exclude conflicting access,
    /// keep Rust values valid even on partial failure, and never rely on a
    /// callback for safety. The ring can be forgotten or dropped, and a dropped
    /// ring can leak unresolved owners. Use only single-shot protocols whose
    /// terminal CQE ends all access and needs no undispatched resource cleanup.
    #[inline]
    #[expect(unsafe_code)]
    pub unsafe fn uring_cmd<T, F>(
        &mut self,
        file: File,
        command: Command<T, F>,
    ) -> Result<Id, (SubmitError, T)>
    where
        F: FnOnce(T) -> (CommandData, Pending),
    {
        self.submit(op::Request(DeviceCommand { file, command }))
            .map_err(|(err, r)| (err, r.0.command.owner))
    }
}
