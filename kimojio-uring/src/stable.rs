// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::ptr::NonNull;

/// Moving a slot must not reassert a Box's exclusive access while Linux
/// uses the allocation. Keep only the raw owner until the terminal CQE.
pub(super) struct Stable<T: ?Sized>(NonNull<T>);

impl<T: ?Sized> Stable<T> {
    /// Derive device pointers after giving up Box exclusivity. Only the
    /// preparation closure can borrow the value before ownership returns.
    #[inline]
    pub(super) fn prepare<R>(value: Box<T>, prepare: impl FnOnce(&mut T) -> R) -> (Self, R) {
        let mut owner = Self(NonNull::new(Box::into_raw(value)).unwrap());
        // SAFETY: The freshly consumed box was exclusive. The owner also
        // reclaims the allocation if preparation unwinds.
        let result = prepare(unsafe { owner.0.as_mut() });
        (owner, result)
    }

    fn into_ptr(self) -> NonNull<T> {
        std::mem::ManuallyDrop::new(self).0
    }

    pub(super) fn erase(self) -> Stable<dyn std::any::Any>
    where
        T: Sized + 'static,
    {
        Stable(self.into_ptr())
    }

    pub(super) fn into_box(self) -> Box<T> {
        // SAFETY: into_ptr transfers the original Box allocation and its
        // metadata exactly once, without running the owner's destructor.
        unsafe { Box::from_raw(self.into_ptr().as_ptr()) }
    }
}

impl<T: ?Sized> Drop for Stable<T> {
    fn drop(&mut self) {
        // SAFETY: The slot drops its sole owner only after kernel access ends.
        unsafe { drop(Box::from_raw(self.0.as_ptr())) };
    }
}

#[test]
fn uring_aliasing_erased_state_remains_writable_until_recovery() {
    let (state, destination) = Stable::prepare(Box::new([0u8; 4]), |bytes| bytes.as_mut_ptr());
    let state = state.erase();
    // SAFETY: The erased owner still holds the array. This models the only
    // writer, which finishes before the box is recovered.
    unsafe { destination.write_bytes(42, 4) };
    assert_eq!(*state.into_box().downcast::<[u8; 4]>().unwrap(), [42; 4]);
}
