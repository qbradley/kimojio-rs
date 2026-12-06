// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Owns the OpenSSL BIOs and translates callback arguments into Rust values.

#![deny(unsafe_op_in_unsafe_fn, clippy::undocumented_unsafe_blocks)]

use super::super::{
    RecordType, RequestType, TlsServerError, ffi, get_ssl_error, record_control::RecordControl,
};
use super::{Control, PlainRecord, WorkerBio, WorkerDirections};
use foreign_types_shared::ForeignType;
use openssl::ssl::{Ssl, SslRef};
use rustix::net::{SendFlags, Shutdown, send, shutdown};
use rustix_uring::Errno;
use std::marker::PhantomData;
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::raw::{c_char, c_int, c_long, c_void};
use std::ptr::{NonNull, null_mut};

const BIO_TYPE_SOCKET: c_int = 5 | 0x0400 | 0x0100;
const GET_KTLS_SEND: c_int = 73;
pub(super) const CLEAR_TX_CTRL: c_int = 75;
const GET_KTLS_RECV: c_int = 76;
pub(super) const BIO_CTRL_DUP: c_int = 12;
pub(super) const BIO_CTRL_EOF: c_int = ffi::BIO_CTRL_EOF;
const RETRY_FLAGS: c_int = 0x0f;
const RETRY_READ: c_int = 0x09;
const RETRY_WRITE: c_int = 0x0a;

#[repr(i32)]
enum SocketControl {
    SendOffloaded = GET_KTLS_SEND,
    ReceiveOffloaded = GET_KTLS_RECV,
    ClearTxControl = CLEAR_TX_CTRL,
}

unsafe extern "C" {
    fn BIO_test_flags(bio: *const ffi::BIO, flags: c_int) -> c_int;
}

pub(in super::super) struct WorkerSsl {
    // Drop SSL and its wrapper before either of the objects the wrapper borrows.
    ssl: Ssl,
    _method: Method,
    state: State,
}

// SAFETY: the SSL, method, and callback state move together. The callback
// pointers still address the same allocations after the move. OpenSSL invokes
// callbacks synchronously, and borrows of the owner cannot cross threads.
unsafe impl Send for WorkerSsl {}

struct State(NonNull<WorkerBio>);

impl Drop for State {
    fn drop(&mut self) {
        // SAFETY: this is the exact Box leaked by WorkerSsl::new, with no live
        // Rust borrows. SSL and its wrapper no longer hold a pointer to it.
        drop(unsafe { Box::from_raw(self.0.as_ptr()) });
    }
}

impl WorkerSsl {
    pub(in super::super) fn new(
        ssl: Ssl,
        fd: OwnedFd,
        directions: WorkerDirections,
    ) -> Result<Self, TlsServerError> {
        let native = NativeBio::new(fd)?;
        let method = Method::new()?;
        let wrapper = method.create_bio()?;
        let state = State(NonNull::from(Box::leak(Box::new(WorkerBio::new(
            native, directions,
        )))));
        // SAFETY: wrapper is live and has no data. State owns this allocation
        // until after SSL and its wrapper are freed.
        unsafe { ffi::BIO_set_data(wrapper.0.as_ptr(), state.0.as_ptr().cast()) };
        // SAFETY: wrapper is live, with its callback state installed.
        unsafe { ffi::BIO_set_init(wrapper.0.as_ptr(), 1) };
        let ptr = wrapper.into_raw();
        // SAFETY: ssl is live and receives the one owned BIO reference.
        // SSL_set_bio accepts the same newly allocated BIO for read and write.
        // WorkerSsl keeps the method and state live until SSL frees the BIO.
        unsafe { ffi::SSL_set_bio(ssl.as_ptr(), ptr, ptr) };
        Ok(Self {
            ssl,
            _method: method,
            state,
        })
    }

    pub(in super::super) fn ssl(&self) -> &SslRef {
        &self.ssl
    }

    pub(in super::super) fn state(&self) -> &WorkerBio {
        // SAFETY: self owns the state allocation. Callbacks can access it
        // synchronously and mutate only through cells, not by moving it.
        unsafe { self.state.0.as_ref() }
    }

    pub(in super::super) fn fd(&self) -> &OwnedFd {
        &self.state().native.fd
    }

    pub(in super::super) fn offload(&self) -> (bool, bool) {
        let native = &self.state().native;
        (native.send_offloaded(), native.receive_offloaded())
    }
}

struct Method(NonNull<ffi::BIO_METHOD>);

impl Method {
    fn new() -> Result<Self, TlsServerError> {
        // SAFETY: the name is a static NUL-terminated C string. The socket
        // method type lets OpenSSL discover the descriptor through ctrl.
        let method =
            unsafe { ffi::BIO_meth_new(BIO_TYPE_SOCKET, c"kimojio worker socket".as_ptr()) };
        let method = Self(NonNull::new(method).ok_or_else(ssl_error)?);
        let ptr = method.0.as_ptr();
        // SAFETY: this method is live, not yet in use, and read has the BIO read ABI.
        let read_ok = unsafe { ffi::BIO_meth_set_read__fixed_rust(ptr, Some(read)) };
        // SAFETY: this method is live, not yet in use, and write has the BIO write ABI.
        let write_ok = unsafe { ffi::BIO_meth_set_write__fixed_rust(ptr, Some(write)) };
        // SAFETY: this method is live, not yet in use, and ctrl has the BIO ctrl ABI.
        let ctrl_ok = unsafe { ffi::BIO_meth_set_ctrl__fixed_rust(ptr, Some(ctrl)) };
        if [read_ok, write_ok, ctrl_ok].contains(&0) {
            return Err(ssl_error());
        }
        Ok(method)
    }

    fn create_bio(&self) -> Result<OwnedBio<'_>, TlsServerError> {
        // SAFETY: the method is live, and OwnedBio borrows it.
        let bio = unsafe { ffi::BIO_new(self.0.as_ptr()) };
        Ok(OwnedBio(
            NonNull::new(bio).ok_or_else(ssl_error)?,
            PhantomData,
        ))
    }
}

impl Drop for Method {
    fn drop(&mut self) {
        // SAFETY: this is the owned method. No BIO still uses it.
        unsafe { ffi::BIO_meth_free(self.0.as_ptr()) };
    }
}

struct OwnedBio<'method>(NonNull<ffi::BIO>, PhantomData<&'method Method>);

impl OwnedBio<'_> {
    fn borrow(&self) -> Bio<'_> {
        Bio(self.0, PhantomData)
    }

    fn into_raw(self) -> *mut ffi::BIO {
        let ptr = self.0.as_ptr();
        std::mem::forget(self);
        ptr
    }
}

impl Drop for OwnedBio<'_> {
    fn drop(&mut self) {
        // SAFETY: this BIO reference is owned and has not been passed to SSL.
        unsafe { ffi::BIO_free_all(self.0.as_ptr()) };
    }
}

pub(super) struct NativeBio {
    // BIO_NOCLOSE leaves the descriptor owned by fd. Free the BIO first.
    bio: OwnedBio<'static>,
    fd: OwnedFd,
}

impl NativeBio {
    fn new(fd: OwnedFd) -> Result<Self, TlsServerError> {
        // SAFETY: fd is open and remains owned here. BIO_NOCLOSE (0) means
        // OpenSSL will not close it.
        let bio = unsafe { ffi::BIO_new_socket(fd.as_raw_fd(), 0) };
        let bio = OwnedBio(NonNull::new(bio).ok_or_else(ssl_error)?, PhantomData);
        Ok(Self { bio, fd })
    }

    pub(super) fn abort(&self) {
        let _ = shutdown(&self.fd, Shutdown::Both);
    }

    fn send(&self, input: &[u8], request_type: RequestType) -> Result<usize, Errno> {
        match request_type {
            RequestType::ApplicationData => {
                send(&self.fd, input, SendFlags::DONTWAIT | SendFlags::NOSIGNAL)
            }
            RequestType::Explicit(record_type) => send_typed(&self.fd, input, record_type),
        }
    }

    pub(super) fn receive_offloaded(&self) -> bool {
        self.ctrl_without_pointer(SocketControl::ReceiveOffloaded) > 0
    }

    pub(super) fn send_offloaded(&self) -> bool {
        self.ctrl_without_pointer(SocketControl::SendOffloaded) > 0
    }

    pub(super) fn clear_tx_control(&self) {
        self.ctrl_without_pointer(SocketControl::ClearTxControl);
    }

    fn ctrl_without_pointer(&self, command: SocketControl) -> c_long {
        // SAFETY: this is a live native socket BIO. These commands take no
        // pointer or numeric argument.
        unsafe { self.bio.borrow().ctrl(command as c_int, 0, null_mut()) }
    }
}

fn ssl_error() -> TlsServerError {
    TlsServerError::TlsError(get_ssl_error())
}

fn send_typed(fd: &OwnedFd, input: &[u8], record_type: RecordType) -> Result<usize, Errno> {
    let mut iov = libc::iovec {
        iov_base: input.as_ptr().cast_mut().cast(),
        iov_len: input.len(),
    };
    let control = RecordControl::send(record_type);
    // SAFETY: msghdr has only raw pointers, integers, and padding. Zero
    // initializes the unused address fields, flags, and private libc fields.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &raw mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = (&raw const control).cast_mut().cast();
    msg.msg_controllen = RecordControl::SEND_LEN as _;
    // SAFETY: the owned fd stays open. sendmsg reads the initialized slice and
    // control message within their lengths and retains no pointers on return.
    let amount = unsafe {
        libc::sendmsg(
            fd.as_raw_fd(),
            &msg,
            libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
        )
    };
    usize::try_from(amount).map_err(|_| Errno::from_raw_os_error(errno()))
}

struct Bio<'a>(NonNull<ffi::BIO>, PhantomData<&'a ffi::BIO>);

impl Bio<'_> {
    fn read(&self, output: &mut [MaybeUninit<u8>]) -> c_int {
        let len = c_int::try_from(output.len()).expect("BIO read length fits in c_int");
        // SAFETY: this BIO is live and output is exclusive writable storage
        // for len bytes. The socket BIO does not retain the pointer.
        unsafe { ffi::BIO_read(self.0.as_ptr(), output.as_mut_ptr().cast(), len) }
    }

    /// `ptr` and `num` must satisfy the BIO contract for `command`.
    unsafe fn ctrl(&self, command: c_int, num: c_long, ptr: *mut c_void) -> c_long {
        // SAFETY: the borrow keeps the BIO live; the caller provides arguments
        // valid for this command.
        unsafe { ffi::BIO_ctrl(self.0.as_ptr(), command, num, ptr) }
    }

    fn flags(&self) -> c_int {
        // SAFETY: the BIO is live, and this call reads only its flags.
        unsafe { BIO_test_flags(self.0.as_ptr(), RETRY_FLAGS) }
    }

    fn set_flags(&self, flags: c_int) {
        // SAFETY: the BIO is live and can be modified on this thread.
        unsafe { ffi::BIO_clear_flags(self.0.as_ptr(), RETRY_FLAGS) };
        // SAFETY: the BIO is still live; flags contains only retry flags.
        unsafe { ffi::BIO_set_flags(self.0.as_ptr(), flags) };
    }

    fn result(&self, result: Result<usize, Errno>, retry: c_int) -> c_int {
        match result {
            Ok(amount) => {
                self.set_flags(0);
                set_errno(0);
                amount as c_int
            }
            Err(error) => {
                let flags = if matches!(error, Errno::AGAIN | Errno::INTR) {
                    retry
                } else {
                    0
                };
                self.set_flags(flags);
                set_errno(error.raw_os_error());
                -1
            }
        }
    }

    fn copy_retry_flags(&self, source: Bio<'_>) {
        let saved_errno = errno();
        self.set_flags(source.flags());
        set_errno(saved_errno);
    }
}

fn errno() -> c_int {
    // SAFETY: libc returns the live errno slot for this thread.
    unsafe { *libc::__errno_location() }
}

fn set_errno(value: c_int) {
    // SAFETY: libc returns a writable errno slot for this thread. No reference
    // to the slot is retained across calls.
    unsafe { *libc::__errno_location() = value };
}

struct CallbackBio<'a>(Bio<'a>);

impl CallbackBio<'_> {
    /// The caller must pass the live wrapper BIO and limit the borrow to the callback.
    unsafe fn new(ptr: NonNull<ffi::BIO>) -> Self {
        Self(Bio(ptr, PhantomData))
    }

    fn state(&self) -> Option<&WorkerBio> {
        // SAFETY: this is a live instance of our wrapper BIO. Its data is
        // either null before initialization or the Box installed by WorkerSsl.
        let ptr = unsafe { ffi::BIO_get_data(self.0.0.as_ptr()).cast::<WorkerBio>() };
        // SAFETY: nonnull data belongs to WorkerSsl, which outlives this
        // synchronous callback. The borrow cannot overlap destruction.
        unsafe { ptr.as_ref() }
    }
}

unsafe extern "C" fn read(bio: *mut ffi::BIO, output: *mut c_char, len: c_int) -> c_int {
    let Some(bio) = NonNull::new(bio) else {
        return -1;
    };
    // SAFETY: OpenSSL calls this method with its live wrapper BIO. The borrow is local.
    let bio = unsafe { CallbackBio::new(bio) };
    let Some(state) = bio.state() else {
        return bio.0.result(Err(Errno::INVAL), RETRY_READ);
    };
    if state.is_aborted() {
        return bio.0.result(Err(Errno::PIPE), RETRY_READ);
    }
    if output.is_null() || len <= 0 {
        return bio.0.result(Ok(0), RETRY_READ);
    }
    // SAFETY: OpenSSL provides exclusive writable storage for len bytes for this
    // callback. MaybeUninit permits unwritten bytes, and the slice never escapes.
    let output =
        unsafe { std::slice::from_raw_parts_mut(output.cast::<MaybeUninit<u8>>(), len as usize) };
    if state.use_read_worker() {
        let result = state.read_record(output.len()).map(|record| {
            let Some(PlainRecord { header, bytes }) = record else {
                return 0;
            };
            let written = header.len() + bytes.len();
            let (header_out, payload_out) = output[..written].split_at_mut(header.len());
            header_out.write_copy_of_slice(&header);
            payload_out.write_copy_of_slice(&bytes);
            written
        });
        return bio.0.result(result, RETRY_READ);
    }
    let ret = state.native.bio.borrow().read(output);
    bio.0.copy_retry_flags(state.native.bio.borrow());
    ret
}

unsafe extern "C" fn write(bio: *mut ffi::BIO, input: *const c_char, len: c_int) -> c_int {
    let Some(bio) = NonNull::new(bio) else {
        return -1;
    };
    // SAFETY: OpenSSL calls this method with its live wrapper BIO. The borrow is local.
    let bio = unsafe { CallbackBio::new(bio) };
    let Some(state) = bio.state() else {
        return bio.0.result(Err(Errno::INVAL), RETRY_WRITE);
    };
    if state.is_aborted() {
        return bio.0.result(Err(Errno::PIPE), RETRY_WRITE);
    }
    if input.is_null() || len <= 0 {
        return bio.0.result(Ok(0), RETRY_WRITE);
    }
    // SAFETY: OpenSSL supplies len initialized, readable bytes for the call.
    // The slice never escapes. Staged requests copy the bytes they retain.
    let input = unsafe { std::slice::from_raw_parts(input.cast::<u8>(), len as usize) };
    if state.use_write_worker() {
        return bio.0.result(state.write_record(input), RETRY_WRITE);
    }
    let request_type = state.request_type.get();
    let result = state.native.send(input, request_type);
    // Linux sends typed records atomically. Do not retry a partial control
    // record if the socket ever violates that contract.
    if matches!(request_type, RequestType::Explicit(_))
        && result.is_ok_and(|amount| amount != input.len())
    {
        state.abort();
        return bio.0.result(Err(Errno::IO), RETRY_WRITE);
    }
    if result.is_ok() {
        state.did_write();
    }
    bio.0.result(result, RETRY_WRITE)
}

unsafe extern "C" fn ctrl(
    bio: *mut ffi::BIO,
    command: c_int,
    num: c_long,
    ptr: *mut c_void,
) -> c_long {
    let Some(bio) = NonNull::new(bio) else {
        return 0;
    };
    // SAFETY: OpenSSL calls this method with its live wrapper BIO. The borrow is local.
    let bio = unsafe { CallbackBio::new(bio) };
    let Some(state) = bio.state() else { return 0 };
    match state.control(command, num) {
        Control::Forward => {
            let native = state.native.bio.borrow();
            // SAFETY: the caller supplies arguments for this native socket BIO
            // command. We forward them unchanged and never retain the pointer.
            let ret = unsafe { native.ctrl(command, num, ptr) };
            bio.0.copy_retry_flags(native);
            ret
        }
        Control::Return(value) => value,
        Control::Reject(error) => {
            bio.0.result(Err(error), RETRY_WRITE);
            0
        }
    }
}

#[cfg(test)]
pub(super) fn last_errno() -> c_int {
    errno()
}

#[cfg(test)]
impl WorkerSsl {
    fn wrapper(&self) -> Bio<'_> {
        // SAFETY: this live SSL owns the installed wrapper for the borrow.
        let bio = unsafe { ffi::SSL_get_rbio(self.ssl.as_ptr()) };
        Bio(NonNull::new(bio).unwrap(), PhantomData)
    }

    pub(super) fn test_read(&self) -> c_int {
        self.wrapper().read(&mut [MaybeUninit::uninit(); 64])
    }

    pub(super) fn test_write(&self, input: &[u8]) -> c_int {
        let wrapper = self.wrapper();
        let len = c_int::try_from(input.len()).unwrap();
        // SAFETY: the SSL borrow keeps the wrapper live. The callback reads
        // len initialized bytes and owns any data it needs after the call.
        unsafe { ffi::BIO_write(wrapper.0.as_ptr(), input.as_ptr().cast(), len) }
    }

    pub(super) fn test_read_needs_retry(&self) -> bool {
        self.wrapper().flags() == RETRY_READ
    }

    pub(super) fn test_ctrl(&self, command: c_int, num: c_long) -> c_long {
        assert!(matches!(command, super::SET_TX_CTRL | BIO_CTRL_EOF | 105));
        // SAFETY: these commands accept a null pointer (105 is BIO_C_GET_FD).
        unsafe { self.wrapper().ctrl(command, num, null_mut()) }
    }

    pub(super) fn rejects_duplication(&self) -> bool {
        unsafe extern "C" {
            fn BIO_dup_chain(bio: *mut ffi::BIO) -> *mut ffi::BIO;
        }
        // SAFETY: the SSL borrow keeps the wrapper and its method live.
        let dup = unsafe { BIO_dup_chain(self.wrapper().0.as_ptr()) };
        if let Some(dup) = NonNull::new(dup) {
            let _dup = OwnedBio(dup, PhantomData);
            false
        } else {
            true
        }
    }

    pub(super) fn empty_callback_results(&self) -> (c_int, c_int, c_long) {
        let empty = self._method.create_bio().unwrap();
        let ptr = empty.0.as_ptr();
        // SAFETY: empty is a live custom BIO with null data. The local output
        // is writable for 64 bytes until the callback returns.
        let read_result = unsafe { read(ptr, [0u8; 64].as_mut_ptr().cast(), 64) };
        // SAFETY: the BIO is still live; the one-byte input is initialized.
        let write_result = unsafe { write(ptr, b"x".as_ptr().cast(), 1) };
        // SAFETY: the BIO is still live; FLUSH requires no pointer argument.
        let ctrl_result = unsafe { ctrl(ptr, ffi::BIO_CTRL_FLUSH, 0, null_mut()) };
        (read_result, write_result, ctrl_result)
    }
}
