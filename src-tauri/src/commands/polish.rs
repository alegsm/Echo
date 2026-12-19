//! Flat dashboard intent only. Do not let serde reflect hostile payloads.
use super::window_authorization::require_dashboard;
use crate::services::polish::{Action, Envelope, Polish};
use tauri::{
    ipc::{InvokeBody, Request},
    Manager, Runtime, WebviewWindow,
};

fn decode<R: Runtime>(
    window: &WebviewWindow<R>,
    action: Action,
    body: &InvokeBody,
) -> Result<String, String> {
    require_dashboard(window)?;
    let InvokeBody::Json(value) = body else {
        return Err("invalid_request".into());
    };
    let data = value.as_object().ok_or("invalid_request")?;
    if action == Action::Read && data.is_empty() {
        return Ok(String::new());
    }
    if action == Action::Read || data.len() != 1 {
        return Err("invalid_request".into());
    }
    let key = if action == Action::Cancel {
        "operationId"
    } else {
        "generation"
    };
    let id = data
        .get(key)
        .and_then(|v| v.as_str())
        .filter(|s| {
            s.len() == 36
                && uuid::Uuid::parse_str(s).is_ok_and(|u| {
                    u.get_variant() == uuid::Variant::RFC4122
                        && u.get_version_num() == 4
                        && u.to_string() == *s
                })
        })
        .ok_or("invalid_request")?;
    Ok(id.into())
}

macro_rules! polish_commands {
    ($($command:ident => $action:ident,)*) => {
        $(
            #[tauri::command]
            pub async fn $command<R: Runtime>(
                window: WebviewWindow<R>,
                payload: Request<'_>,
            ) -> Result<Envelope, String> {
                let action = Action::$action;
                let id = decode(&window, action, payload.body())?;
                let polish = window.state::<Polish>().inner().clone();
                tauri::async_runtime::spawn_blocking(move || polish.request(action, &id))
                    .await
                    .map_err(|_| "io_failed")?
                    .map_err(Into::into)
            }
        )*
    }
}

polish_commands! {
    get_polish_status => Read,
    setup_onivo => Setup,
    use_onivo => Use,
    stop_onivo => Stop,
    turn_off_polish => Off,
    remove_onivo => Remove,
    cancel_polish => Cancel,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use std::sync::Arc;
    use tauri::{
        ipc::CallbackFn,
        test::{get_ipc_response, mock_builder, INVOKE_KEY},
        webview::InvokeRequest,
    };

    #[test]
    fn polish_acl_rejects_overlay_and_untrusted_arguments_before_access() {
        let temp = tempfile::tempdir().unwrap();
        let app = mock_builder()
            .manage(Polish::new(
                temp.path().canonicalize().unwrap(),
                Arc::default(),
                |_| {},
            ))
            .invoke_handler(tauri::generate_handler![
                get_polish_status,
                setup_onivo,
                use_onivo,
                stop_onivo,
                turn_off_polish,
                remove_onivo,
                cancel_polish
            ])
            .build(tauri::generate_context!(test = true))
            .unwrap();
        for label in ["overlay", "dashboard"] {
            let window = tauri::WebviewWindowBuilder::new(&app, label, Default::default())
                .build()
                .unwrap();
            let invoke = |cmd: &str, body: InvokeBody| {
                get_ipc_response(
                    &window,
                    InvokeRequest {
                        cmd: cmd.into(),
                        callback: CallbackFn(0),
                        error: CallbackFn(1),
                        url: if cfg!(windows) {
                            "http://tauri.localhost"
                        } else {
                            "tauri://localhost"
                        }
                        .parse()
                        .unwrap(),
                        body,
                        headers: Default::default(),
                        invoke_key: INVOKE_KEY.into(),
                    },
                )
                .map(|b| b.deserialize::<Value>().unwrap())
            };
            for cmd in [
                "get_polish_status",
                "setup_onivo",
                "use_onivo",
                "stop_onivo",
                "turn_off_polish",
                "remove_onivo",
                "cancel_polish",
            ] {
                for body in [
                    InvokeBody::Raw(vec![]),
                    InvokeBody::Json(json!({"generation":"bad"})),
                    InvokeBody::Json(
                        json!({"generation":uuid::Uuid::new_v4().to_string(),"path":"unsafe"}),
                    ),
                ] {
                    if label == "overlay" {
                        assert_eq!(
                            decode(&window, Action::Read, &body).unwrap_err(),
                            "window_not_authorized"
                        );
                        assert!(invoke(cmd, body)
                            .unwrap_err()
                            .to_string()
                            .contains("not allowed"));
                    } else {
                        assert_eq!(invoke(cmd, body), Err(json!("invalid_request")));
                    }
                }
            }
            if label == "dashboard" {
                let read = || invoke("get_polish_status", InvokeBody::Json(json!({}))).unwrap();
                let first = read();
                assert_eq!(first, read());
                assert_eq!(first["modelBytes"], 529289408);
                assert_eq!(first["runtimeBytes"], 35006808);
                assert_eq!(first["selected"], false);
                assert_eq!(first["installed"], false);
                let supported = cfg!(all(target_os = "macos", target_arch = "aarch64"));
                assert_eq!(
                    first["state"],
                    if supported { "missing" } else { "unavailable" }
                );
                let proof = json!({"generation":uuid::Uuid::new_v4().to_string()});
                assert_eq!(
                    invoke("use_onivo", InvokeBody::Json(proof)),
                    Err(json!(if supported {
                        "stale_generation"
                    } else {
                        "unsupported_platform"
                    }))
                );
            }
        }
    }
}
