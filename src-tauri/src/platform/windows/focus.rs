//! All UIA interfaces are created and released on one dedicated MTA thread.
use std::{
    cell::Cell,
    ptr::null_mut,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};
use windows::{
    core::{implement, Ref},
    Win32::{
        System::Com::{
            CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
            COINIT_MULTITHREADED,
        },
        UI::Accessibility::{
            CUIAutomation8, IUIAutomation2, IUIAutomationElement,
            IUIAutomationFocusChangedEventHandler, IUIAutomationFocusChangedEventHandler_Impl,
            IUIAutomationValuePattern, UIA_DocumentControlTypeId, UIA_EditControlTypeId,
            UIA_ValuePatternId,
        },
    },
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, FILETIME, HWND},
    System::Threading::{GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
    UI::{
        Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK},
        WindowsAndMessaging::{
            DispatchMessageW, GetForegroundWindow, GetWindowThreadProcessId, PeekMessageW,
            EVENT_SYSTEM_FOREGROUND, MSG, PM_REMOVE, WINEVENT_OUTOFCONTEXT,
        },
    },
};

#[implement(IUIAutomationFocusChangedEventHandler)]
struct FocusChanged(Arc<AtomicBool>);
impl IUIAutomationFocusChangedEventHandler_Impl for FocusChanged_Impl {
    fn HandleFocusChangedEvent(
        &self,
        _sender: Ref<'_, IUIAutomationElement>,
    ) -> windows::core::Result<()> {
        self.0.store(true, Ordering::Release);
        Ok(())
    }
}

// OUTOFCONTEXT delivers on the thread that installed the hook.
thread_local! {static SWITCHED:Cell<bool>=const{Cell::new(false)};}
unsafe extern "system" fn switched(
    _: HWINEVENTHOOK,
    _: u32,
    _: HWND,
    _: i32,
    _: i32,
    _: u32,
    _: u32,
) {
    SWITCHED.set(true);
}

#[derive(PartialEq, Eq)]
struct Foreground {
    window: HWND,
    pid: u32,
    created: (u32, u32),
}
fn foreground() -> Option<Foreground> {
    if !super::input_desktop_is_active() {
        return None;
    }
    // SAFETY: handles are checked before use. All time outputs are writable
    // and the process handle is closed before returning.
    unsafe {
        let window = GetForegroundWindow();
        let mut pid = 0;
        if window.is_null()
            || GetWindowThreadProcessId(window, &mut pid) == 0
            || pid == 0
            || pid == std::process::id()
        {
            return None;
        }
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return None;
        }
        let mut created = FILETIME::default();
        let result = GetProcessTimes(
            process,
            &mut created,
            &mut FILETIME::default(),
            &mut FILETIME::default(),
            &mut FILETIME::default(),
        );
        CloseHandle(process);
        (result != 0).then_some(Foreground {
            window,
            pid,
            created: (created.dwHighDateTime, created.dwLowDateTime),
        })
    }
}

fn field(automation: &IUIAutomation2, target: &Foreground) -> Option<IUIAutomationElement> {
    // SAFETY: these interfaces are live in this apartment. Only inspect
    // metadata and pattern support, never the value of a focused control.
    unsafe {
        let element = automation.GetFocusedElement().ok()?;
        if element.CurrentProcessId().ok()? as u32 != target.pid
            || !element.CurrentHasKeyboardFocus().ok()?.as_bool()
            || !element.CurrentIsEnabled().ok()?.as_bool()
            || element.CurrentIsPassword().ok()?.as_bool()
        {
            return None;
        }
        let role = element.CurrentControlType().ok()?;
        if role != UIA_EditControlTypeId && role != UIA_DocumentControlTypeId {
            return None;
        }
        let value: IUIAutomationValuePattern =
            element.GetCurrentPatternAs(UIA_ValuePatternId).ok()?;
        if value.CurrentIsReadOnly().ok()?.as_bool() {
            return None;
        }
        let walker = automation.RawViewWalker().ok()?;
        let mut parent = element.clone();
        for _ in 0..32 {
            if parent.CurrentNativeWindowHandle().ok()?.0 == target.window {
                return Some(element);
            }
            parent = walker.GetParentElement(&parent).ok()?;
        }
        None
    }
}

struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: pairs the successful CoInitializeEx on this thread.
        unsafe { CoUninitialize() }
    }
}

struct Events {
    hook: HWINEVENTHOOK,
    automation: IUIAutomation2,
    handler: IUIAutomationFocusChangedEventHandler,
    _apartment: Apartment,
}
impl Drop for Events {
    fn drop(&mut self) {
        // SAFETY: detach both observers before releasing the COM apartment.
        unsafe {
            UnhookWinEvent(self.hook);
            let _ = self
                .automation
                .RemoveFocusChangedEventHandler(&self.handler);
        }
    }
}

pub(crate) struct Observer {
    changed: Arc<AtomicBool>,
    foreground: Foreground,
    element: IUIAutomationElement,
    events: Events,
}

impl Observer {
    pub(crate) fn start(changed: Arc<AtomicBool>) -> Option<Self> {
        // SAFETY: this is a fresh thread. Apartment drops after all interface
        // references on both early error paths and normal teardown.
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok().ok()?;
            let apartment = Apartment;
            let automation: IUIAutomation2 =
                CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER).ok()?;
            automation.SetConnectionTimeout(150).ok()?;
            automation.SetTransactionTimeout(150).ok()?;
            let handler: IUIAutomationFocusChangedEventHandler =
                FocusChanged(changed.clone()).into();
            super::current_message_thread();
            let hook = SetWinEventHook(
                EVENT_SYSTEM_FOREGROUND,
                EVENT_SYSTEM_FOREGROUND,
                null_mut(),
                Some(switched),
                0,
                0,
                WINEVENT_OUTOFCONTEXT,
            );
            if hook.is_null() {
                return None;
            }
            let events = Events {
                automation,
                handler,
                hook,
                _apartment: apartment,
            };
            events
                .automation
                .AddFocusChangedEventHandler(None, &events.handler)
                .ok()?;
            let target = foreground()?;
            let element = field(&events.automation, &target)?;
            let result = Self {
                changed,
                foreground: target,
                element,
                events,
            };
            result.pump();
            Some(result)
        }
    }

    pub(crate) fn matches(&self) -> bool {
        if foreground().as_ref() != Some(&self.foreground) {
            return false;
        }
        let automation = &self.events.automation;
        let Some(current) = field(automation, &self.foreground) else {
            return false;
        };
        // SAFETY: both elements came from this UIA instance on this thread.
        unsafe { automation.CompareElements(&self.element, &current) }
            .is_ok_and(|same| same.as_bool())
    }

    pub(crate) fn pump(&self) {
        // SAFETY: use the observer thread's own queue, with writable MSG storage.
        unsafe {
            let mut message = MSG::default();
            while PeekMessageW(&mut message, null_mut(), 0, 0, PM_REMOVE) != 0 {
                DispatchMessageW(&message);
            }
        }
        if SWITCHED.get() {
            self.changed.store(true, Ordering::Release);
        }
    }
}
