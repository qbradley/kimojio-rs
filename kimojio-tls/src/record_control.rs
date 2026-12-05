// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The Linux ancillary record type shared by the runtime and socket tests.

#![deny(unsafe_code)]

use super::{Errno, RecordType};
use std::mem::{offset_of, size_of};

/// Linux's `cmsghdr` followed by the one-byte kTLS record type.
#[derive(Default)]
#[repr(C)]
pub struct RecordControl {
    len: usize,
    level: libc::c_int,
    kind: libc::c_int,
    byte: u8,
}

impl RecordControl {
    /// The length of a send control message, without trailing alignment padding.
    pub const SEND_LEN: usize = offset_of!(Self, byte) + size_of::<u8>();

    pub fn send(record_type: RecordType) -> Self {
        Self {
            len: Self::SEND_LEN,
            level: libc::SOL_TLS,
            kind: libc::TLS_SET_RECORD_TYPE,
            byte: record_type.as_byte(),
        }
    }

    pub fn received(&self, len: usize) -> Result<RecordType, Errno> {
        if !(Self::SEND_LEN..=size_of::<Self>()).contains(&len)
            || self.len != Self::SEND_LEN
            || self.level != libc::SOL_TLS
            || self.kind != libc::TLS_GET_RECORD_TYPE
        {
            return Err(Errno::BADMSG);
        }
        Ok(RecordType::from_byte(self.byte))
    }
}
