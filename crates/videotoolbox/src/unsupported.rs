//! There is no pixel transfer here, which each of these says the way Apple's
//! does on a machine without one.
#![allow(non_snake_case)]

use corefoundation::api::CFAllocatorRef;

use crate::constants::{kVTInvalidSessionErr, kVTParameterErr, kVTPixelTransferNotSupportedErr};
use crate::types::{OSStatus, VTSessionRef};

/// What a pixel transfer comes to, as no session was made.
extern "C" fn no_session(_session: VTSessionRef) -> OSStatus {
    kVTInvalidSessionErr
}

/// `void VTPixelTransferSessionInvalidate(VTPixelTransferSessionRef)`.
extern "C" fn invalidate(_session: VTSessionRef) {}

/// `OSStatus VTPixelTransferSessionCreate(CFAllocatorRef,
/// VTPixelTransferSessionRef *)`.
///
/// # Safety
///
/// `out` must be null or a writable slot.
pub unsafe extern "C" fn VTPixelTransferSessionCreate(
    _allocator: CFAllocatorRef,
    out: *mut VTSessionRef,
) -> OSStatus {
    if out.is_null() {
        return kVTParameterErr;
    }
    // SAFETY: the caller's obligation.
    unsafe { out.write(std::ptr::null_mut()) };
    kVTPixelTransferNotSupportedErr
}

exports::exports! {
    functions {
        "VTPixelTransferSessionCreate" => VTPixelTransferSessionCreate,
        "VTPixelTransferSessionTransferImage" => no_session,
        "VTPixelTransferSessionInvalidate" => invalidate,
    }
}
