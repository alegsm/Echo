//! Flat dashboard intent only. Do not let serde reflect hostile payloads.
use super::window_authorization::require_dashboard;
use crate::services::polish::{Action, Envelope, ModelId, Polish};
use tauri::{
    ipc::{InvokeBody, Request},
    Manager, Runtime, WebviewWindow,
};

fn decode<R: Runtime>(
    window: &WebviewWindow<R>,
    action: Action,
    body: &InvokeBody,
    scoped: bool,
) -> Result<(Option<ModelId>, String), String> {
    require_dashboard(window)?;
    let InvokeBody::Json(value) = body else {
        return Err("invalid_request".into());
    };
    let data = value.as_object().ok_or("invalid_request")?;
    if action == Action::Read && data.is_empty() {
        return Ok((None, String::new()));
    }
    if action == Action::Read || data.len() != 1 + usize::from(scoped) {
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
    let model = if scoped {
        Some(match data.get("modelId").and_then(|v| v.as_str()) {
            Some("onivo") => ModelId::Onivo,
            Some("s1") => ModelId::S1,
            _ => return Err("invalid_request".into()),
        })
    } else {
        None
    };
    Ok((model, id.into()))
}

macro_rules! polish_commands {
    ($($command:ident => $action:ident, $scoped:literal,)*) => {
        $(
            #[tauri::command]
            pub async fn $command<R: Runtime>(
                window: WebviewWindow<R>,
                payload: Request<'_>,
            ) -> Result<Envelope, String> {
                let action = Action::$action;
                let (target,id) = decode(&window, action, payload.body(),$scoped)?;
                let polish = window.state::<Polish>().inner().clone();
                tauri::async_runtime::spawn_blocking(move || match target {
                    Some(model) => polish.request_model(action,model,&id),
                    None => polish.request(action,&id),
                })
                    .await
                    .map_err(|_| "io_failed")?
                    .map_err(Into::into)
            }
        )*
    }
}

polish_commands! {
    get_polish_status => Read, false,
    setup_onivo => Setup, false,
    use_onivo => Use, false,
    stop_onivo => Stop, false,
    turn_off_polish => Off, false,
    remove_onivo => Remove, false,
    cancel_polish => Cancel, false,
    download_polish_model => Download, true,
    use_polish_model => Use, true,
    stop_polish_model => Stop, true,
    remove_polish_model => Remove, true,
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
                cancel_polish,
                download_polish_model,
                use_polish_model,
                stop_polish_model,
                remove_polish_model,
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
                "download_polish_model",
                "use_polish_model",
                "stop_polish_model",
                "remove_polish_model",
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
                            decode(&window, Action::Read, &body, false).unwrap_err(),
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
                #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
                assert_eq!(first["archiveBytes"], 17281988);
                #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
                assert_eq!(first["archiveBytes"], 0);
                assert_eq!(first["progress"], Value::Null);
                assert_eq!(first["state"], first["models"]["onivo"]["state"]);
                assert_eq!(first["errorCode"], first["models"]["onivo"]["errorCode"]);
                assert_eq!(first["selected"], false);
                assert_eq!(first["installed"], false);
                assert_eq!(first["models"]["s1"]["modelBytes"], 484219808);
                for id in ["onivo", "s1"] {
                    assert_eq!(first["models"][id]["runtimeBytes"], 35006808);
                    assert_eq!(first["models"][id]["downloadedBytes"], 0);
                    assert_eq!(first["models"][id]["totalBytes"], 0);
                    assert_ne!(first["models"][id]["generation"], first["generation"]);
                }
                assert_ne!(
                    first["models"]["onivo"]["generation"],
                    first["models"]["s1"]["generation"]
                );
                let supported = cfg!(all(target_os = "macos", target_arch = "aarch64"));
                assert_eq!(
                    first["state"],
                    if supported { "missing" } else { "unavailable" }
                );
                for cmd in [
                    "download_polish_model",
                    "use_polish_model",
                    "stop_polish_model",
                    "remove_polish_model",
                ] {
                    for id in ["onivo", "s1"] {
                        for generation in [
                            &first["generation"],
                            &first["models"][if id == "onivo" { "s1" } else { "onivo" }]
                                ["generation"],
                        ] {
                            assert_eq!(
                                invoke(
                                    cmd,
                                    InvokeBody::Json(json!({"modelId":id,"generation":generation}))
                                ),
                                Err(json!(if supported {
                                    "stale_generation"
                                } else {
                                    "unsupported_platform"
                                }))
                            );
                        }
                    }
                    let generation = &first["models"]["onivo"]["generation"];
                    for body in [
                        json!({"modelId":"ONIVO","generation":generation}),
                        json!({"modelId":"s1","generation":generation,"url":"unsafe"}),
                        json!({"modelId":"s1","generation":"00000000-0000-0000-0000-000000000000"}),
                        json!({"modelId":1,"generation":generation}),
                        json!({"generation":generation}),
                    ] {
                        assert_eq!(
                            invoke(cmd, InvokeBody::Json(body)),
                            Err(json!("invalid_request"))
                        );
                    }
                }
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
