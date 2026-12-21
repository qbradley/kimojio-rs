// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! `bipipe()` returns a pair of read-write pipes where the read
//! of one is connected to the write of the other.
//!
//! # Usage
//!
//! ```
//! use kimojio::{Errno, pipe};
//! async fn create_some_pipes() {
//!     let (readwrite_pipe_client, readwrite_pipe_server) = pipe::bipipe();
//! }
//! ```
//!
use std::io::Error;

use crate::Errno;
use libc::pipe2;
use rustix::{
    fd::{FromRawFd, OwnedFd},
    net::{AddressFamily, SocketFlags, SocketType, socketpair},
};

/// Creates a pair of bidirectional connected pipes.
///
/// Returns two file descriptors where data written to one can be read from the other.
pub fn bipipe() -> (OwnedFd, OwnedFd) {
    socketpair(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::empty(),
        None,
    )
    .unwrap()
}

/// Create a unidirectional pipe for IPC/inter-thread communication. The first
/// OwnedFd is the read end of the pipe, while the second OwnedFd is the write
/// end of the pipe.
pub fn pipe() -> Result<(OwnedFd, OwnedFd), Errno> {
    let mut fds = [0i32; 2];
    // SAFETY: Safe because the fds array is 2 elements long as requires to
    // safely call pipe2()
    if unsafe { pipe2(fds.as_mut_ptr(), 0) } < 0 {
        Err(Errno::from_io_error(&Error::last_os_error()).unwrap())
    } else {
        Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
    }
}

#[cfg(test)]
mod test {
    use crate::{operations, pipe::pipe};
    use std::io::{IoSlice, IoSliceMut};

    #[crate::test]
    async fn pipe_test() {
        let (read, write) = pipe().unwrap();

        let output1 = *b"hello";
        let output2 = *b"world";
        let output = [IoSlice::new(&output1), IoSlice::new(&output2)];
        operations::writev(&write, &output[..], None).await.unwrap();
        let mut buf1 = [0u8; 3];
        let mut buf2 = [0u8; 7];
        let mut input = &mut [IoSliceMut::new(&mut buf1), IoSliceMut::new(&mut buf2)][..];
        while !input.is_empty() {
            let amount = operations::readv(&read, input, None).await.unwrap();
            assert_ne!(amount, 0);
            IoSliceMut::advance_slices(&mut input, amount);
        }
        assert_eq!(&buf1, b"hel");
        assert_eq!(&buf2, b"loworld");
    }
}
