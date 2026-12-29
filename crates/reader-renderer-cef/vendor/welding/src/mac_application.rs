// SPDX-License-Identifier: MPL-2.0

//! CEF's NSApplication contract (include/cef_application_mac.h). Register this
//! before winit obtains the AppKit singleton, without loading Chromium.

use crate::WeldError;
use objc2::{
    MainThreadMarker, class, msg_send,
    rc::{Retained, autoreleasepool},
    runtime::{AnyObject, AnyProtocol, Bool, ClassBuilder, ProtocolBuilder, Sel},
    sel,
};
use objc2_foundation::NSPoint;
use std::{
    cell::Cell,
    ffi::{CStr, c_void},
    sync::atomic::{AtomicUsize, Ordering},
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum BrowserState {
    Unprepared,
    Ready,
    Running,
    Failed(i32),
    Shutdown,
}

thread_local! {
    // NSApplication is a main-thread singleton. Chromium can also set this
    // flag itself while dispatching a nested event.
    static HANDLING_EVENT: Cell<bool> = const { Cell::new(false) };
    static BROWSER: Cell<BrowserState> = const { Cell::new(BrowserState::Unprepared) };
    static PUMPING: Cell<bool> = const { Cell::new(false) };
}

extern "C-unwind" fn handling(_: &AnyObject, _: Sel) -> Bool {
    Bool::new(HANDLING_EVENT.get())
}

extern "C-unwind" fn set_handling(_: &AnyObject, _: Sel, value: Bool) {
    HANDLING_EVENT.set(value.as_bool());
}

struct SendingEvent(bool);

impl SendingEvent {
    fn enter() -> Self {
        Self(HANDLING_EVENT.replace(true))
    }
}

impl Drop for SendingEvent {
    fn drop(&mut self) {
        HANDLING_EVENT.set(self.0);
    }
}

extern "C-unwind" fn send_event(app: &AnyObject, _: Sel, event: &AnyObject) {
    let _scope = SendingEvent::enter();
    // SAFETY: registered below as an NSApplication override. winit chains to
    // this method, and we forward the original NSEvent to AppKit exactly once.
    unsafe { msg_send![super(app, class!(NSApplication)), sendEvent: event] }
}

extern "C-unwind" fn terminate(app: &AnyObject, _: Sel, sender: *mut AnyObject) {
    // The default terminate: calls exit(), bypassing browser close and
    // CefShutdown. Stop and wake the loop as winit does for an ordinary exit.
    // SAFETY: NSApplication and NSEvent selectors run on the AppKit thread.
    unsafe {
        let _: () = msg_send![app, stop: sender];
        let event: Option<Retained<AnyObject>> = msg_send![class!(NSEvent),
            otherEventWithType: 15usize, // NSEventTypeApplicationDefined
            location: NSPoint::new(0., 0.),
            modifierFlags: 0usize,
            timestamp: 0.0f64,
            windowNumber: 0isize,
            context: std::ptr::null_mut::<AnyObject>(),
            subtype: 0i16,
            data1: 0isize,
            data2: 0isize,
        ];
        if let Some(event) = event {
            let _: () = msg_send![app, postEvent: &*event, atStart: true];
        }
    }
}

// The protocols normally come from compiling cef_application_mac.h into the
// host. They must exist even when the framework hasn't been dlopen'd yet.
fn protocol(
    name: &CStr,
    define: impl FnOnce(&mut ProtocolBuilder),
) -> Result<&'static AnyProtocol, WeldError> {
    if let Some(protocol) = AnyProtocol::get(name) {
        return Ok(protocol);
    }
    let mut builder = ProtocolBuilder::new(name)
        .ok_or_else(|| WeldError::BrowserOp(format!("cannot register {name:?}")))?;
    define(&mut builder);
    Ok(builder.register())
}

pub(crate) fn main_thread() -> Result<MainThreadMarker, WeldError> {
    MainThreadMarker::new()
        .ok_or_else(|| WeldError::BrowserOp("macOS CEF must run on the AppKit main thread".into()))
}

pub(crate) fn prepare() -> Result<(), WeldError> {
    let _main = main_thread()?;
    let app = protocol(c"CrAppProtocol", |p| {
        p.add_method_description::<(), Bool>(sel!(isHandlingSendEvent), true);
    })?;
    let control = protocol(c"CrAppControlProtocol", |p| {
        p.add_protocol(app);
        p.add_method_description::<(Bool,), ()>(sel!(setHandlingSendEvent:), true);
    })?;
    let cef = protocol(c"CefAppProtocol", |p| p.add_protocol(control))?;
    let mut builder = ClassBuilder::new(c"WeldApplication", class!(NSApplication))
        .ok_or_else(|| WeldError::BrowserOp("cannot register WeldApplication".into()))?;
    builder.add_protocol(cef);
    // SAFETY: the two BOOL signatures match CrAppControlProtocol. The two
    // overrides have the NSApplication signatures void(id, SEL, id).
    unsafe {
        builder.add_method(
            sel!(isHandlingSendEvent),
            handling as extern "C-unwind" fn(_, _) -> _,
        );
        builder.add_method(
            sel!(setHandlingSendEvent:),
            set_handling as extern "C-unwind" fn(_, _, _),
        );
        builder.add_method(
            sel!(sendEvent:),
            send_event as extern "C-unwind" fn(_, _, _),
        );
        builder.add_method(sel!(terminate:), terminate as extern "C-unwind" fn(_, _, _));
    }
    let class = builder.register();
    autoreleasepool(|_| {
        // SAFETY: +sharedApplication on our NSApplication subclass, on main.
        let app: Retained<AnyObject> = unsafe { msg_send![class, sharedApplication] };
        if !app.class().conforms_to(cef) {
            return Err(WeldError::BrowserOp(
                "NSApplication was created before the CEF application subclass".into(),
            ));
        }
        BROWSER.set(BrowserState::Ready);
        Ok(())
    })
}

pub(crate) fn require_ready() -> Result<(), WeldError> {
    main_thread()?;
    match BROWSER.get() {
        BrowserState::Ready => Ok(()),
        BrowserState::Failed(code) => Err(WeldError::InitFailed { code }),
        BrowserState::Unprepared => Err(WeldError::BrowserOp(
            "prepare_macos_application must run before CEF initialization".into(),
        )),
        BrowserState::Running | BrowserState::Shutdown => Err(WeldError::BrowserOp(
            "CEF can only be initialized once per process".into(),
        )),
    }
}

pub(crate) fn initialization_failed(code: i32) {
    // After a false CefInitialize result no further CEF entry is allowed.
    // Leave the native loop, even if a redraw is already pending.
    BROWSER.set(BrowserState::Failed(code));
    eprintln!("CEF initialization requested exit with code {code}");
    // SAFETY: prepare() created this singleton on the current thread.
    let app: Retained<AnyObject> = unsafe { msg_send![class!(NSApplication), sharedApplication] };
    terminate(&app, sel!(terminate:), std::ptr::null_mut());
}

// OnScheduleMessagePumpWork may run on any Chromium thread. Use libdispatch's
// main queue, not a nested AppKit run loop. Only a ticket crosses the thread
// boundary; there is no browser pointer to outlive shutdown.
unsafe extern "C" {
    static _dispatch_main_q: c_void;
    fn dispatch_time(when: u64, delta: i64) -> u64;
    fn dispatch_after_f(
        when: u64,
        queue: *const c_void,
        context: *mut c_void,
        work: extern "C" fn(*mut c_void),
    );
}

static PUMP_TICKET: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn schedule_pump(delay_ms: i64) {
    let ticket = PUMP_TICKET.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
    let nanos = delay_ms.max(0).saturating_mul(1_000_000);
    // SAFETY: _dispatch_main_q is the process-lifetime queue returned by
    // dispatch_get_main_queue(). The context is an opaque integer, never read
    // through a pointer. A newer request supersedes any pending deadline.
    unsafe {
        dispatch_after_f(
            dispatch_time(0, nanos),
            &raw const _dispatch_main_q,
            std::ptr::without_provenance_mut(ticket),
            pump_on_main,
        );
    }
}

extern "C" fn pump_on_main(context: *mut c_void) {
    if context.addr() == PUMP_TICKET.load(Ordering::Relaxed) {
        pump();
    }
}

pub(crate) fn pump() {
    // A native modal event loop can drain the main queue inside a host frame.
    // Never nest CEF loops or accept a late wake after shutdown.
    if BROWSER.get() != BrowserState::Running || PUMPING.replace(true) {
        return;
    }
    autoreleasepool(|_| cef::do_message_loop_work());
    PUMPING.set(false);
}

pub(crate) fn start_pump() {
    BROWSER.set(BrowserState::Running);
    schedule_pump(0);
}

pub(crate) fn stop_pump() {
    BROWSER.set(BrowserState::Shutdown);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_events_restore_the_callers_dispatch_state() {
        let outer = SendingEvent::enter();
        drop(SendingEvent::enter());
        assert!(HANDLING_EVENT.get());
        drop(outer);
        assert!(!HANDLING_EVENT.get());
    }
}
