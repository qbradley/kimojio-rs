// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Blocks SIGPIPE around synchronous socket BIO calls without changing the
//! disposition for the process or consuming an already pending signal.

#![deny(clippy::undocumented_unsafe_blocks)]

use super::{Errno, TlsServerError};
use std::marker::PhantomData;
use std::mem::MaybeUninit;
use std::ptr::null_mut;
use std::rc::Rc;

struct SignalSet(MaybeUninit<libc::sigset_t>);

impl SignalSet {
    fn sigpipe() -> Result<Self, Errno> {
        let mut set = MaybeUninit::zeroed();
        // SAFETY: set points to writable sigset_t storage.
        check(unsafe { libc::sigemptyset(set.as_mut_ptr()) })?;
        // SAFETY: sigemptyset initialized the set and SIGPIPE is a valid signal.
        check(unsafe { libc::sigaddset(set.as_mut_ptr(), libc::SIGPIPE) })?;
        Ok(Self(set))
    }

    fn pending() -> Result<Self, Errno> {
        let mut set = MaybeUninit::zeroed();
        // SAFETY: set points to writable sigset_t storage.
        check(unsafe { libc::sigpending(set.as_mut_ptr()) })?;
        Ok(Self(set))
    }

    fn has_sigpipe(&self) -> bool {
        // SAFETY: every constructor initializes the signal set through libc.
        unsafe { libc::sigismember(self.0.as_ptr(), libc::SIGPIPE) == 1 }
    }

    fn block(&self) -> Result<Self, Errno> {
        let mut old = MaybeUninit::zeroed();
        // SAFETY: self is an initialized set and old points to separate writable
        // storage where libc records this thread's previous mask.
        let error =
            unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, self.0.as_ptr(), old.as_mut_ptr()) };
        if error == 0 {
            Ok(Self(old))
        } else {
            Err(Errno::from_raw_os_error(error))
        }
    }

    fn restore(&self) {
        // SAFETY: self holds an initialized mask previously returned by libc.
        // A null old-mask pointer means the caller does not need the output.
        unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, self.0.as_ptr(), null_mut()) };
    }

    fn take_signal(&self) -> libc::c_int {
        let timeout = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        loop {
            // SAFETY: self is initialized and blocked on this thread. The zero
            // timeout is valid, and null means no siginfo output is requested.
            let result = unsafe { libc::sigtimedwait(self.0.as_ptr(), null_mut(), &timeout) };
            if result >= 0 || last_errno() != Errno::INTR {
                return result;
            }
        }
    }

    #[cfg(test)]
    fn current_mask() -> Self {
        let mut mask = MaybeUninit::zeroed();
        // SAFETY: a null input leaves the mask unchanged; mask is writable
        // sigset_t storage for the old-mask output.
        let result =
            unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, std::ptr::null(), mask.as_mut_ptr()) };
        assert_eq!(result, 0);
        Self(mask)
    }
}

fn last_errno() -> Errno {
    Errno::from_io_error(&std::io::Error::last_os_error()).unwrap()
}

fn check(result: libc::c_int) -> Result<(), Errno> {
    if result == 0 {
        Ok(())
    } else {
        Err(last_errno())
    }
}

pub(super) struct SocketSigpipeGuard {
    blocked: SignalSet,
    old_mask: SignalSet,
    consume: bool,
    _same_thread: PhantomData<Rc<()>>,
}

impl SocketSigpipeGuard {
    pub(super) fn new() -> Result<Self, TlsServerError> {
        Self::block().map_err(TlsServerError::Errno)
    }

    fn block() -> Result<Self, Errno> {
        let blocked = SignalSet::sigpipe()?;
        let old_mask = blocked.block()?;
        let mut guard = Self {
            blocked,
            old_mask,
            consume: false,
            _same_thread: PhantomData,
        };
        guard.consume = !guard.old_mask.has_sigpipe() && !SignalSet::pending()?.has_sigpipe();
        Ok(guard)
    }
}

impl Drop for SocketSigpipeGuard {
    fn drop(&mut self) {
        if self.consume {
            self.blocked.take_signal();
        }
        self.old_mask.restore();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guard_preserves_existing_mask_and_pending_signal() {
        std::thread::spawn(|| {
            let sigpipe = SignalSet::sigpipe().unwrap();
            let old_mask = sigpipe.block().unwrap();
            // SAFETY: SIGPIPE is valid and already blocked on this thread,
            // so raise marks it pending without running a signal handler.
            assert_eq!(unsafe { libc::raise(libc::SIGPIPE) }, 0);
            drop(SocketSigpipeGuard::new().unwrap());
            assert!(SignalSet::pending().unwrap().has_sigpipe());
            assert!(SignalSet::current_mask().has_sigpipe());
            assert_eq!(sigpipe.take_signal(), libc::SIGPIPE);
            old_mask.restore();
        })
        .join()
        .unwrap();
    }
}
