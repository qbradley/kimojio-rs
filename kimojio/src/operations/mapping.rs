// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::*;
use std::ptr::NonNull;

/// An exclusively owned, page-aligned anonymous mapping.
pub struct Mapping {
    addr: NonNull<u8>,
    len: usize,
}

impl Mapping {
    pub fn new(len: usize) -> Result<Self, Errno> {
        if len == 0 || len > isize::MAX as usize {
            return Err(Errno::INVAL);
        }
        // SAFETY: No fixed address or file is supplied. The new mapping is
        // private, readable, writable and initialized to zero.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(Errno::from_raw_os_error(
                std::io::Error::last_os_error().raw_os_error().unwrap(),
            ));
        }
        let Some(addr) = NonNull::new(ptr.cast()) else {
            // SAFETY: Even a successful mapping at address zero is unusable as a Rust slice.
            unsafe { libc::munmap(ptr, len) };
            return Err(Errno::NOMEM);
        };
        Ok(Self { addr, len })
    }
}

// SAFETY: Only this owner can access or unmap the region.
unsafe impl IoBuf for Mapping {
    fn as_bytes(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.addr.as_ptr(), self.len) }
    }
}
unsafe impl IoBufMut for Mapping {
    fn as_bytes_mut(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.addr.as_ptr(), self.len) }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: The last owner releases exactly the mapping created by new.
        unsafe { libc::munmap(self.addr.as_ptr().cast(), self.len) };
    }
}

/// Advise the kernel about access patterns without discarding the mapping's bytes.
pub async fn madvise(mapping: Mapping, advice: Advice) -> (Mapping, Result<(), Errno>) {
    if !matches!(
        advice,
        Advice::Normal | Advice::Sequential | Advice::Random | Advice::WillNeed
    ) || mapping.len > u32::MAX as usize
    {
        return (mapping, Err(Errno::INVAL));
    }
    let entry =
        opcode::Madvise::new(mapping.addr.as_ptr().cast(), mapping.len as u32, advice).build();
    let data = request::Slot::new(mapping);
    let result = UnitFuture::with_polled(
        entry,
        -1,
        None,
        IOType::MAdvise,
        false,
        data.resources(None),
    )
    .await;
    (data.finish(), result)
}
