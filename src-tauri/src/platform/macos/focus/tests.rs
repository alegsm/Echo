use super::*;

fn text(value: &str) -> CFType {
    CFString::new(value).as_CFType()
}

// Opaque synthetic objects. Reject unexpected attributes, including AXValue.
#[derive(Default)]
pub(in crate::platform) struct Editor {
    fault: &'static str,
}

impl Ax for Editor {
    fn attribute(&self, element: &CFType, name: &str) -> Result<CFType, i32> {
        let app = matches!(
            name,
            "AXFocusedWindow" | "AXFocusedUIElement" | "AXFrontmost"
        );
        assert_eq!(*element, text(if app { "app" } else { "field" }));
        match (name, self.fault) {
            ("AXFocusedWindow", "window") | ("AXWindow", "membership") => Ok(text("other")),
            ("AXFocusedUIElement", "field") => Ok(text("other")),
            ("AXFocusedWindow" | "AXWindow", _) => Ok(text("window")),
            ("AXFocusedUIElement", _) => Ok(text("field")),
            ("AXFocused", "malformed") => Ok(text("yes")),
            ("AXFrontmost" | "AXFocused" | "AXEnabled", _) => {
                Ok(CFBoolean::from(name != self.fault).as_CFType())
            }
            ("AXRole", "button") => Ok(text("AXButton")),
            ("AXRole", "native" | "search") => Ok(text("AXTextField")),
            ("AXRole", _) => Ok(text("AXTextArea")),
            ("AXSubrole", "native") => Err(-25205),
            ("AXSubrole", "search") => Ok(text("AXSearchField")),
            ("AXSubrole", "secure") => Ok(text("AXSecureTextField")),
            ("AXSubrole", "unknown") => Ok(text("unknown")),
            ("AXSubrole", "transport") => Err(-25204),
            ("AXSubrole", "null") => Err(0),
            ("AXSubrole", _) => Err(-25212),
            _ => panic!("unexpected attribute"),
        }
    }

    fn owner(&self, _: &CFType, gate: Gate) -> Result<i32, Reason> {
        Ok(if self.fault == "owner" && gate == Gate::Field {
            99
        } else {
            42
        })
    }

    fn writable(&self, field: &CFType) -> Result<bool, Reason> {
        assert_eq!(*field, text("field"));
        Ok(self.fault != "readonly")
    }
}

const IDENTITY: (i32, u64) = (42, 1234);

pub(in crate::platform) struct BoundEditor(Target);

impl BoundEditor {
    pub(in crate::platform) fn bind() -> Self {
        Self(Target::bind(&Editor::default(), &text("app"), 42).unwrap())
    }

    pub(in crate::platform) fn validate(&self, fault: &'static str) -> Result<(), Reason> {
        self.0.validate(&Editor { fault }, &text("app"), 42)
    }

    pub(in crate::platform) fn recheck(&self, fault: &'static str) -> Result<(), Reason> {
        self.0
            .recheck(&Editor { fault }, &text("app"), IDENTITY, IDENTITY)
    }
}

#[test]
fn repeat_focus_requires_owned_elements_and_writable_text_metadata() {
    use Gate::*;
    use Reason::*;
    let target = BoundEditor::bind();
    for fault in ["native", "search", ""] {
        assert_eq!(target.validate(fault), Ok(()));
        assert_eq!(target.recheck(fault), Ok(()));
    }
    for (fault, reason) in [
        ("membership", Rejected(Membership)),
        ("AXFrontmost", Rejected(Frontmost)),
        ("AXFocused", Rejected(Focused)),
        ("AXEnabled", Rejected(Enabled)),
        ("malformed", Malformed(Focused)),
        ("button", Rejected(Role)),
        ("secure", Rejected(Subrole)),
        ("unknown", Rejected(Subrole)),
        ("transport", Transport(Subrole)),
        ("null", Malformed(Subrole)),
        ("readonly", Rejected(Writable)),
    ] {
        assert_eq!(target.validate(fault), Err(reason));
        assert_eq!(target.recheck(fault), Err(reason));
    }
    assert_eq!(System.owner(&text("invalid"), Field), Err(Malformed(Field)));
    assert!(matches!(
        Target::bind(&Editor { fault: "owner" }, &text("app"), 42),
        Err(WrongOwner(Field))
    ));
}

#[test]
fn repeat_focus_rejects_reused_pid_or_same_app_switch() {
    let target = BoundEditor::bind();
    for current in [(42, 9876), (43, 1234)] {
        assert_eq!(
            target
                .0
                .recheck(&Editor::default(), &text("app"), IDENTITY, current),
            Err(Reason::ProcessChanged)
        );
    }
    assert_eq!(target.recheck("window"), Err(Reason::WindowChanged));
    assert_eq!(target.recheck("field"), Err(Reason::FieldChanged));
    assert_eq!(
        target.recheck("owner"),
        Err(Reason::WrongOwner(Gate::Field))
    );
}
