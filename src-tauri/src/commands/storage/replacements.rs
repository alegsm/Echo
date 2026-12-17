//! Read the raw body so malformed inputs never become serde error messages in IPC.
use tauri::ipc::{InvokeBody, Request};
use tauri::{Manager, Runtime, WebviewWindow};

use crate::commands::window_authorization::require_dashboard;
use crate::storage::{EchoStorage, ReplacementSnapshot, StorageError};

fn error_code(error: StorageError) -> String {
    match error {
        StorageError::RevisionConflict { .. } => "revision_conflict",
        StorageError::Validation(field) => field,
        _ => "storage_unavailable",
    }
    .into()
}

#[tauri::command]
pub fn get_replacement_rules<R: Runtime>(
    window: WebviewWindow<R>,
) -> Result<ReplacementSnapshot, String> {
    require_dashboard(&window)?;
    window
        .state::<EchoStorage>()
        .read_replacement_rules()
        .map_err(error_code)
}

#[tauri::command]
pub fn save_replacement_rules<R: Runtime>(
    window: WebviewWindow<R>,
    payload: Request<'_>,
) -> Result<ReplacementSnapshot, String> {
    save(window, payload.body())
}

fn save<R: Runtime>(
    window: WebviewWindow<R>,
    body: &InvokeBody,
) -> Result<ReplacementSnapshot, String> {
    require_dashboard(&window)?;
    let InvokeBody::Json(args) = body else {
        return Err("invalid_request".into());
    };
    let args = args
        .as_object()
        .filter(|v| v.len() == 1)
        .ok_or("invalid_request")?;
    let request = args
        .get("request")
        .and_then(|v| v.as_object())
        .filter(|v| v.len() == 2)
        .ok_or("invalid_request")?;
    let revision = request
        .get("expectedRevision")
        .and_then(|v| v.as_u64())
        .ok_or("invalid_request")?;
    let rules = request.get("rules").ok_or("invalid_request")?;
    window
        .state::<EchoStorage>()
        .save_replacement_rules(revision, rules)
        .map_err(error_code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::test_support::{cleanup, initialized, test_database};
    use serde_json::{json, Value};
    use tauri::ipc::CallbackFn;
    use tauri::test::{get_ipc_response, mock_builder, MockRuntime, INVOKE_KEY};
    use tauri::webview::InvokeRequest;

    fn invoke(
        app: &tauri::App<MockRuntime>,
        label: &str,
        command: &str,
        args: Value,
    ) -> Result<Value, Value> {
        let window = app.get_webview_window(label).unwrap_or_else(|| {
            tauri::WebviewWindowBuilder::new(app, label, Default::default())
                .build()
                .unwrap()
        });
        get_ipc_response(
            &window,
            InvokeRequest {
                cmd: command.into(),
                callback: CallbackFn(0),
                error: CallbackFn(1),
                url: if cfg!(windows) {
                    "http://tauri.localhost"
                } else {
                    "tauri://localhost"
                }
                .parse()
                .unwrap(),
                body: InvokeBody::Json(args),
                headers: Default::default(),
                invoke_key: INVOKE_KEY.to_string(),
            },
        )
        .map(|body| body.deserialize::<Value>().unwrap())
    }

    #[test]
    fn replacement_ipc_uses_production_acl_and_refuses_malformed_payloads_without_echoing_text() {
        let path = test_database("replacement-ipc");
        let app = mock_builder()
            .manage(initialized(&path))
            .invoke_handler(tauri::generate_handler![
                get_replacement_rules,
                save_replacement_rules
            ])
            .build(tauri::generate_context!(test = true))
            .unwrap();
        let get = "get_replacement_rules";
        let put = "save_replacement_rules";
        let rules = json!([{"heardAs":"private source","write":"private output","enabled":true}]);
        let args = json!({"request":{"expectedRevision":0,"rules":rules}});
        for label in ["overlay", "unknown"] {
            for command in [get, put] {
                let denial = invoke(&app, label, command, args.clone()).unwrap_err();
                assert!(denial.to_string().contains("not allowed"));
                assert!(!denial.to_string().contains("private"));
            }
        }
        let read = || invoke(&app, "dashboard", get, json!({})).unwrap();
        let save = |args| invoke(&app, "dashboard", put, args);
        assert_eq!(read(), json!({"revision":0,"rules":[]}));
        let saved = save(args.clone()).unwrap();
        assert_eq!(saved, json!({"revision":1,"rules":rules}));
        assert_eq!(save(args), Err(json!("revision_conflict")));
        for malformed in [
            json!({}),
            json!({"private":1}),
            json!({"request":{"expectedRevision":1,"rules":[]},"private":true}),
            json!({"request":{"expectedRevision":1,"rules":[],"private":true}}),
            json!({"request":{"expectedRevision":"private","rules":[]}}),
            json!({"request":[1,[]]}),
            json!({"request":{"expectedRevision":-1,"rules":[]}}),
        ] {
            assert_eq!(save(malformed), Err(json!("invalid_request")));
        }
        for invalid in [
            json!(null),
            json!([["private", "text", true]]),
            json!([{"heardAs":"private","write":"text","enabled":true,"other":"private"}]),
            json!([{"heardAs":"private","write":"text","enabled":"true"}]),
            json!([{"heardAs":"private","write":42,"enabled":true}]),
            json!([{"heard_as":"private","write":"text","enabled":true}]),
            json!([{"heardAs":"private","write":"text"}]),
        ] {
            assert_eq!(
                save(json!({"request":{"expectedRevision":1,"rules":invalid}})),
                Err(json!("invalid_rules"))
            );
        }
        assert_eq!(
            save(json!({"request":{"expectedRevision":1,"rules":[rules[0],rules[0]]}})),
            Err(json!("duplicate_heard_as"))
        );
        assert_eq!(read(), saved);
        drop(app);
        cleanup(&path);
    }

    #[test]
    fn replacement_handlers_authorize_before_parsing_or_reading_state() {
        let app = mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        for label in ["overlay", "unexpected"] {
            let window = tauri::WebviewWindowBuilder::new(&app, label, Default::default())
                .build()
                .unwrap();
            assert_eq!(
                get_replacement_rules(window.clone()).err().as_deref(),
                Some("window_not_authorized")
            );
            assert_eq!(
                save(window, &InvokeBody::default()).err().as_deref(),
                Some("window_not_authorized")
            );
        }
    }
}
