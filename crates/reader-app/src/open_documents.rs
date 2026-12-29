//! Launch Services delivers Finder opens as Apple events rather than argv.
use std::{
    cell::RefCell,
    ffi::{CStr, OsStr, c_char},
    os::unix::ffi::OsStrExt,
    path::PathBuf,
};

thread_local! {
    static DOCUMENTS: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) };
}

unsafe extern "C" {
    fn reader_register_open_documents(callback: unsafe extern "C" fn(*const c_char));
}

unsafe extern "C" fn enqueue(path: *const c_char) {
    // SAFETY: the callback borrows a non-null NSURL filesystem representation
    // for this call. Copy it before AppKit releases the event.
    let bytes = unsafe { CStr::from_ptr(path) }.to_bytes();
    let path = PathBuf::from(OsStr::from_bytes(bytes));
    if path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("epub"))
    {
        DOCUMENTS.with_borrow_mut(|files| files.push(path));
    }
}

pub(super) fn register() {
    // SAFETY: registered once on the main thread before AppKit launches.
    // Delivery and egui both run on that thread, including modal event loops.
    unsafe { reader_register_open_documents(enqueue) };
}

pub(super) fn take() -> Vec<PathBuf> {
    DOCUMENTS.take()
}
