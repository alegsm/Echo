//! A single gesture's AX references and run loop stay on the observer thread.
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
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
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

fn attribute(element: &CFType, name: &str) -> Result<CFType, i32> {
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

fn element(parent: &CFType, name: &str, pid: i32) -> Option<CFType> {
    let value = attribute(parent, name).ok()?;
    let mut owner = 0;
    // SAFETY: validate the dynamic CF type before calling AX functions.
    unsafe {
        if value.type_of() != AXUIElementGetTypeID()
            || AXUIElementGetPid(value.as_CFTypeRef(), &mut owner) != 0
            || owner != pid
            || AXUIElementSetMessagingTimeout(value.as_CFTypeRef(), 0.1) != 0
        {
            return None;
        }
    }
    Some(value)
}

fn process() -> Option<(i32, u64)> {
    if !super::is_accessibility_trusted() {
        return None;
    }
    // SAFETY: NSWorkspace and NSRunningApplication return retained wrappers
    // for these selectors. A missing launch date cannot identify a process.
    autoreleasepool(|_| unsafe {
        let workspace: Retained<AnyObject> = msg_send![class!(NSWorkspace), sharedWorkspace];
        let app: Option<Retained<AnyObject>> = msg_send![&*workspace, frontmostApplication];
        let app = app?;
        let pid: i32 = msg_send![&*app, processIdentifier];
        let date: Option<Retained<AnyObject>> = msg_send![&*app, launchDate];
        let date = date?;
        let launch: f64 = msg_send![&*date, timeIntervalSinceReferenceDate];
        (pid > 0 && pid as u32 != std::process::id() && launch.is_finite())
            .then_some((pid, launch.to_bits()))
    })
}

fn editable_role(role: &CFString, subrole: Result<CFType, i32>) -> bool {
    if !matches!(role.to_string().as_str(), "AXTextField" | "AXTextArea") {
        return false;
    }
    // Plain controls commonly have no subrole. Reject secure and unknown
    // subroles, as well as transport failures when requesting the attribute.
    match subrole {
        Err(-25205 | -25212) => true,
        Ok(value) => value
            .downcast::<CFString>()
            .is_some_and(|value| value == "AXSearchField"),
        _ => false,
    }
}

fn same_target(
    identity: (i32, u64),
    expected: &(CFType, CFType),
    current: Option<(i32, u64)>,
    read: impl FnOnce() -> Option<(CFType, CFType)>,
) -> bool {
    current == Some(identity) && read().as_ref() == Some(expected)
}

fn target(app: &CFType, pid: i32) -> Option<(CFType, CFType)> {
    let window = element(app, "AXFocusedWindow", pid)?;
    let field = element(app, "AXFocusedUIElement", pid)?;
    if element(&field, "AXWindow", pid)? != window {
        return None;
    }
    for (item, name) in [
        (app, "AXFrontmost"),
        (&field, "AXFocused"),
        (&field, "AXEnabled"),
    ] {
        if !bool::from(attribute(item, name).ok()?.downcast::<CFBoolean>()?) {
            return None;
        }
    }
    let role = attribute(&field, "AXRole").ok()?.downcast::<CFString>()?;
    if !editable_role(&role, attribute(&field, "AXSubrole")) {
        return None;
    }
    let mut writable = 0;
    // SAFETY: query only writability. Never read the user's field value.
    let result = unsafe {
        AXUIElementIsAttributeSettable(
            field.as_CFTypeRef(),
            CFString::new("AXValue").as_concrete_TypeRef(),
            &mut writable,
        )
    };
    (result == 0 && writable != 0).then_some((window, field))
}

struct Activation {
    center: Retained<AnyObject>,
    token: Retained<AnyObject>,
}
impl Activation {
    fn new(changed: Arc<AtomicBool>) -> Option<Self> {
        // SAFETY: NSNotificationCenter copies the block, which owns its Arc.
        autoreleasepool(|_| unsafe {
            let workspace: Retained<AnyObject> = msg_send![class!(NSWorkspace), sharedWorkspace];
            let center: Retained<AnyObject> = msg_send![&*workspace, notificationCenter];
            let block = RcBlock::new(move |_: NonNull<NSNotification>| {
                changed.store(true, Ordering::Release)
            });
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

extern "C" fn change(_: CFTypeRef, _: CFTypeRef, _: CFStringRef, context: *mut c_void) {
    // SAFETY: only the observer thread runs this source. Drop detaches it
    // before releasing the Arc that backs the callback context.
    unsafe { &*context.cast::<AtomicBool>() }.store(true, Ordering::Release);
}

pub(crate) struct Observer {
    _activation: Activation,
    _observer: CFType,
    _changed: Arc<AtomicBool>,
    source: CFRunLoopSource,
    app: CFType,
    process: (i32, u64),
    target: (CFType, CFType),
}
impl Observer {
    pub(crate) fn start(changed: Arc<AtomicBool>) -> Option<Self> {
        let activation = Activation::new(changed.clone())?;
        let identity = process()?;
        let pid = identity.0;
        // SAFETY: Create results transfer ownership. Observer source follows
        // the Get rule and is retained until removed from this thread's loop.
        unsafe {
            let raw = AXUIElementCreateApplication(pid);
            if raw.is_null() {
                return None;
            }
            let app = CFType::wrap_under_create_rule(raw);
            if AXUIElementSetMessagingTimeout(raw, 0.1) != 0 {
                return None;
            }
            let mut observer = null();
            if AXObserverCreate(pid, change, &mut observer) != 0 || observer.is_null() {
                return None;
            }
            let observer = CFType::wrap_under_create_rule(observer);
            for name in ["AXFocusedWindowChanged", "AXFocusedUIElementChanged"] {
                if AXObserverAddNotification(
                    observer.as_CFTypeRef(),
                    raw,
                    CFString::new(name).as_concrete_TypeRef(),
                    Arc::as_ptr(&changed).cast_mut().cast(),
                ) != 0
                {
                    return None;
                }
            }
            let source = AXObserverGetRunLoopSource(observer.as_CFTypeRef());
            if source.is_null() {
                return None;
            }
            let source = CFRunLoopSource::wrap_under_get_rule(source);
            let target = target(&app, pid)?;
            CFRunLoop::get_current().add_source(&source, kCFRunLoopDefaultMode);
            let result = Self {
                _activation: activation,
                _observer: observer,
                _changed: changed,
                source,
                app,
                process: identity,
                target,
            };
            result.pump();
            (process() == Some(identity)).then_some(result)
        }
    }
    pub(crate) fn matches(&self) -> bool {
        same_target(self.process, &self.target, process(), || {
            target(&self.app, self.process.0)
        })
    }
    pub(crate) fn pump(&self) {
        // SAFETY: this mode is a system constant. Drain queued AX changes.
        CFRunLoop::run_in_mode(
            unsafe { kCFRunLoopDefaultMode },
            std::time::Duration::ZERO,
            false,
        );
    }
}
impl Drop for Observer {
    fn drop(&mut self) {
        // SAFETY: remove from the same mode and thread used in start.
        CFRunLoop::get_current().remove_source(&self.source, unsafe { kCFRunLoopDefaultMode });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeat_focus_rejects_secure_or_unverifiable_roles() {
        let role = CFString::new("AXTextField");
        let subrole = |name| Ok(CFString::new(name).as_CFType());
        assert!(editable_role(&role, Err(-25205)));
        assert!(editable_role(&CFString::new("AXTextArea"), Err(-25212)));
        assert!(editable_role(&role, subrole("AXSearchField")));
        assert!(!editable_role(&role, subrole("AXSecureTextField")));
        assert!(!editable_role(&role, subrole("unknown")));
        assert!(!editable_role(&role, Err(-25204)));
        assert!(!editable_role(&CFString::new("AXButton"), Err(-25205)));
    }

    #[test]
    fn repeat_focus_rejects_reused_pid_permission_loss_or_same_app_switch() {
        let pair = |window, field| {
            (
                CFString::new(window).as_CFType(),
                CFString::new(field).as_CFType(),
            )
        };
        let identity = (42, 1234);
        let expected = pair("window", "field");
        for current in [None, Some((42, 9876)), Some((43, 1234))] {
            assert!(!same_target(identity, &expected, current, || panic!(
                "foreign process"
            )));
        }
        let matches = |actual| same_target(identity, &expected, Some(identity), || actual);
        assert!(matches(Some(pair("window", "field"))));
        assert!(!matches(None));
        assert!(!matches(Some(pair("other", "field"))));
        assert!(!matches(Some(pair("window", "other"))));
    }
}
