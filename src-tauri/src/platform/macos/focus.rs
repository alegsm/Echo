//! A single gesture's AX references and run loop stay on the observer thread.
use crate::platform::repeat_focus::{Observation, State};
use block2::RcBlock;
use core_foundation::{
    base::{CFType, CFTypeRef, TCFType},
    boolean::CFBoolean,
    runloop::{kCFRunLoopDefaultMode, CFRunLoop, CFRunLoopSource, CFRunLoopSourceRef},
    string::{CFString, CFStringRef},
};
use objc2::{
    class, msg_send,
    rc::{autoreleasepool, Retained},
    runtime::AnyObject,
};
use objc2_foundation::NSNotification;
use std::{
    ffi::c_void,
    ptr::{null, NonNull},
    sync::Arc,
};

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXUIElementCreateApplication(pid: i32) -> CFTypeRef;
    fn AXUIElementGetTypeID() -> usize;
    fn AXUIElementGetPid(element: CFTypeRef, pid: *mut i32) -> i32;
    fn AXUIElementSetMessagingTimeout(element: CFTypeRef, seconds: f32) -> i32;
    fn AXUIElementCopyAttributeValue(
        element: CFTypeRef,
        name: CFStringRef,
        value: *mut CFTypeRef,
    ) -> i32;
    fn AXUIElementIsAttributeSettable(element: CFTypeRef, name: CFStringRef, value: *mut u8)
        -> i32;
    fn AXObserverCreate(
        pid: i32,
        callback: extern "C" fn(CFTypeRef, CFTypeRef, CFStringRef, *mut c_void),
        out: *mut CFTypeRef,
    ) -> i32;
    fn AXObserverAddNotification(
        observer: CFTypeRef,
        element: CFTypeRef,
        name: CFStringRef,
        context: *mut c_void,
    ) -> i32;
    fn AXObserverGetRunLoopSource(observer: CFTypeRef) -> CFRunLoopSourceRef;
}

#[link(name = "AppKit", kind = "framework")]
extern "C" {
    static NSWorkspaceDidActivateApplicationNotification: *const AnyObject;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::platform) enum Gate {
    Window,
    Field,
    Membership,
    Frontmost,
    Focused,
    Enabled,
    Role,
    Subrole,
    Writable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::platform) enum Reason {
    WorkerBusy,
    WorkerSpawn,
    Trust,
    Process,
    Activation,
    Application,
    MessagingTimeout,
    ObserverCreation,
    RegisterWindow,
    RegisterField,
    Source,
    Unbound,
    Transport(Gate),
    Malformed(Gate),
    WrongOwner(Gate),
    Rejected(Gate),
    ProcessChanged,
    WindowChanged,
    FieldChanged,
    Activated,
    WindowNotification,
    FieldNotification,
    Timeout,
    Disconnected,
}

trait Ax {
    fn attribute(&self, element: &CFType, name: &str) -> Result<CFType, i32>;
    fn owner(&self, value: &CFType, gate: Gate) -> Result<i32, Reason>;
    fn writable(&self, field: &CFType) -> Result<bool, Reason>;
}

struct System;
impl Ax for System {
    fn attribute(&self, element: &CFType, name: &str) -> Result<CFType, i32> {
        let mut value = null();
        // SAFETY: the element is an AXUIElement and Copy returns a retained CF object.
        unsafe {
            let code = AXUIElementCopyAttributeValue(
                element.as_CFTypeRef(),
                CFString::new(name).as_concrete_TypeRef(),
                &mut value,
            );
            if code != 0 || value.is_null() {
                return Err(code);
            }
            Ok(CFType::wrap_under_create_rule(value))
        }
    }

    fn owner(&self, value: &CFType, gate: Gate) -> Result<i32, Reason> {
        let mut owner = 0;
        // SAFETY: validate the dynamic CF type before calling AX functions.
        unsafe {
            if value.type_of() != AXUIElementGetTypeID() {
                return Err(Reason::Malformed(gate));
            }
            if AXUIElementGetPid(value.as_CFTypeRef(), &mut owner) != 0
                || AXUIElementSetMessagingTimeout(value.as_CFTypeRef(), 0.1) != 0
            {
                return Err(Reason::Transport(gate));
            }
        }
        Ok(owner)
    }

    fn writable(&self, field: &CFType) -> Result<bool, Reason> {
        let mut writable = 0;
        // SAFETY: query only writability. Never read the user's field value.
        let result = unsafe {
            AXUIElementIsAttributeSettable(
                field.as_CFTypeRef(),
                CFString::new("AXValue").as_concrete_TypeRef(),
                &mut writable,
            )
        };
        if result != 0 {
            return Err(Reason::Transport(Gate::Writable));
        }
        Ok(writable != 0)
    }
}

fn read_error(code: i32, gate: Gate) -> Reason {
    if code == 0 {
        Reason::Malformed(gate)
    } else {
        Reason::Transport(gate)
    }
}

fn element(
    ax: &impl Ax,
    parent: &CFType,
    name: &str,
    gate: Gate,
    pid: i32,
) -> Result<CFType, Reason> {
    let value = ax
        .attribute(parent, name)
        .map_err(|code| read_error(code, gate))?;
    if ax.owner(&value, gate)? != pid {
        return Err(Reason::WrongOwner(gate));
    }
    Ok(value)
}

fn process() -> Result<(i32, u64), Reason> {
    if !super::is_accessibility_trusted() {
        return Err(Reason::Trust);
    }
    // SAFETY: NSWorkspace and NSRunningApplication return retained wrappers
    // for these selectors. A missing launch date cannot identify a process.
    autoreleasepool(|_| unsafe {
        let workspace: Retained<AnyObject> = msg_send![class!(NSWorkspace), sharedWorkspace];
        let app: Option<Retained<AnyObject>> = msg_send![&*workspace, frontmostApplication];
        let app = app.ok_or(Reason::Process)?;
        let pid: i32 = msg_send![&*app, processIdentifier];
        let date: Option<Retained<AnyObject>> = msg_send![&*app, launchDate];
        let date = date.ok_or(Reason::Process)?;
        let launch: f64 = msg_send![&*date, timeIntervalSinceReferenceDate];
        (pid > 0 && pid as u32 != std::process::id() && launch.is_finite())
            .then_some((pid, launch.to_bits()))
            .ok_or(Reason::Process)
    })
}

struct Target {
    window: CFType,
    field: CFType,
}

impl Target {
    fn bind(ax: &impl Ax, app: &CFType, pid: i32) -> Result<Self, Reason> {
        Ok(Self {
            window: element(ax, app, "AXFocusedWindow", Gate::Window, pid)?,
            field: element(ax, app, "AXFocusedUIElement", Gate::Field, pid)?,
        })
    }

    fn validate(&self, ax: &impl Ax, app: &CFType, pid: i32) -> Result<(), Reason> {
        let field = &self.field;
        if element(ax, field, "AXWindow", Gate::Membership, pid)? != self.window {
            return Err(Reason::Rejected(Gate::Membership));
        }
        for (item, name, gate) in [
            (app, "AXFrontmost", Gate::Frontmost),
            (field, "AXFocused", Gate::Focused),
            (field, "AXEnabled", Gate::Enabled),
        ] {
            let flag = ax
                .attribute(item, name)
                .map_err(|code| read_error(code, gate))?
                .downcast::<CFBoolean>()
                .ok_or(Reason::Malformed(gate))?;
            if !bool::from(flag) {
                return Err(Reason::Rejected(gate));
            }
        }
        let role = ax
            .attribute(field, "AXRole")
            .map_err(|code| read_error(code, Gate::Role))?
            .downcast::<CFString>()
            .ok_or(Reason::Malformed(Gate::Role))?;
        if role != "AXTextField" && role != "AXTextArea" {
            return Err(Reason::Rejected(Gate::Role));
        }
        // Only unsupported/no-value means a plain control without a subrole.
        match ax.attribute(field, "AXSubrole") {
            Err(-25205 | -25212) => {}
            Ok(value) => {
                let subrole = value
                    .downcast::<CFString>()
                    .ok_or(Reason::Malformed(Gate::Subrole))?;
                if subrole != "AXSearchField" {
                    return Err(Reason::Rejected(Gate::Subrole));
                }
            }
            Err(code) => return Err(read_error(code, Gate::Subrole)),
        }
        if !ax.writable(field)? {
            return Err(Reason::Rejected(Gate::Writable));
        }
        Ok(())
    }

    fn recheck(
        &self,
        ax: &impl Ax,
        app: &CFType,
        identity: (i32, u64),
        current: (i32, u64),
    ) -> Result<(), Reason> {
        if current != identity {
            return Err(Reason::ProcessChanged);
        }
        let target = Self::bind(ax, app, identity.0)?;
        if target.window != self.window {
            return Err(Reason::WindowChanged);
        }
        if target.field != self.field {
            return Err(Reason::FieldChanged);
        }
        target.validate(ax, app, identity.0)
    }
}

struct Activation {
    center: Retained<AnyObject>,
    token: Retained<AnyObject>,
}
impl Activation {
    fn new(state: Arc<State>) -> Option<Self> {
        // SAFETY: NSNotificationCenter copies the block, which owns its Arc.
        autoreleasepool(|_| unsafe {
            let workspace: Retained<AnyObject> = msg_send![class!(NSWorkspace), sharedWorkspace];
            let center: Retained<AnyObject> = msg_send![&*workspace, notificationCenter];
            let block =
                RcBlock::new(move |_: NonNull<NSNotification>| state.changed(Reason::Activated));
            let token: Option<Retained<AnyObject>> = msg_send![&*center,addObserverForName:NSWorkspaceDidActivateApplicationNotification,object:null::<AnyObject>(),queue:null::<AnyObject>(),usingBlock:&*block];
            Some(Self {
                center,
                token: token?,
            })
        })
    }
}
impl Drop for Activation {
    fn drop(&mut self) {
        // SAFETY: this center issued the retained token.
        unsafe {
            let _: () = msg_send![&*self.center,removeObserver:&*self.token];
        }
    }
}

extern "C" fn change(_: CFTypeRef, _: CFTypeRef, name: CFStringRef, context: *mut c_void) {
    // SAFETY: AX lends its notification name for this callback. Only the
    // observer thread runs the source and detaches it before dropping state.
    let (state, name) = unsafe {
        (
            &*context.cast::<State>(),
            CFString::wrap_under_get_rule(name),
        )
    };
    state.changed(if name == "AXFocusedWindowChanged" {
        Reason::WindowNotification
    } else {
        Reason::FieldNotification
    });
}

struct Source(CFRunLoopSource);
impl Drop for Source {
    fn drop(&mut self) {
        // SAFETY: remove from the same mode and thread used in start.
        CFRunLoop::get_current().remove_source(&self.0, unsafe { kCFRunLoopDefaultMode });
    }
}

pub(in crate::platform) struct Observer {
    // Detach first, including when binding or process confirmation fails.
    _source: Source,
    _activation: Activation,
    _observer: CFType,
    _state: Arc<State>,
    app: CFType,
    process: (i32, u64),
    target: Target,
}
impl Observer {
    pub(in crate::platform) fn start(state: Arc<State>) -> Result<Self, Reason> {
        let activation = Activation::new(state.clone()).ok_or(Reason::Activation)?;
        let identity = process()?;
        let pid = identity.0;
        // SAFETY: Create results transfer ownership. Observer source follows
        // the Get rule and is retained until removed from this thread's loop.
        unsafe {
            let raw = AXUIElementCreateApplication(pid);
            if raw.is_null() {
                return Err(Reason::Application);
            }
            let app = CFType::wrap_under_create_rule(raw);
            if AXUIElementSetMessagingTimeout(raw, 0.1) != 0 {
                return Err(Reason::MessagingTimeout);
            }
            let mut observer = null();
            if AXObserverCreate(pid, change, &mut observer) != 0 || observer.is_null() {
                return Err(Reason::ObserverCreation);
            }
            let observer = CFType::wrap_under_create_rule(observer);
            for (name, failure) in [
                ("AXFocusedWindowChanged", Reason::RegisterWindow),
                ("AXFocusedUIElementChanged", Reason::RegisterField),
            ] {
                if AXObserverAddNotification(
                    observer.as_CFTypeRef(),
                    raw,
                    CFString::new(name).as_concrete_TypeRef(),
                    Arc::as_ptr(&state).cast_mut().cast(),
                ) != 0
                {
                    return Err(failure);
                }
            }
            let source = AXObserverGetRunLoopSource(observer.as_CFTypeRef());
            if source.is_null() {
                return Err(Reason::Source);
            }
            let source = Source(CFRunLoopSource::wrap_under_get_rule(source));
            let run_loop = CFRunLoop::get_current();
            run_loop.add_source(&source.0, kCFRunLoopDefaultMode);
            if !run_loop.contains_source(&source.0, kCFRunLoopDefaultMode) {
                return Err(Reason::Source);
            }
            let target = Target::bind(&System, &app, pid)?;
            let result = Self {
                _source: source,
                _activation: activation,
                _observer: observer,
                _state: state,
                app,
                process: identity,
                target,
            };
            result.pump();
            if process()? != identity {
                return Err(Reason::ProcessChanged);
            }
            Ok(result)
        }
    }
}

impl Observation for Observer {
    fn validate(&self) -> Result<(), Reason> {
        self.target.validate(&System, &self.app, self.process.0)
    }
    fn recheck(&self) -> Result<(), Reason> {
        self.target
            .recheck(&System, &self.app, self.process, process()?)
    }
    fn pump(&self) {
        // SAFETY: this mode is a system constant. Drain queued AX changes.
        CFRunLoop::run_in_mode(
            unsafe { kCFRunLoopDefaultMode },
            std::time::Duration::ZERO,
            false,
        );
    }
}

#[cfg(test)]
pub(in crate::platform) mod tests;
