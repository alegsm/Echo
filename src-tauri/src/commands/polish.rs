//! Flat dashboard intent only. Do not let serde reflect hostile payloads.
use super::window_authorization::require_dashboard;
use crate::services::{
    credentials::{
        polish::{Provider, Source},
        CredentialService,
    },
    polish::{Action, Envelope, HostedModel, ModelId, Polish},
};
use tauri::{
    ipc::{InvokeBody, Request},
    Manager, Runtime, WebviewWindow,
};

fn uuid(value: &serde_json::Value, key: &str) -> Result<String, &'static str> {
    let id = value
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
    Ok(id.to_owned())
}

#[tauri::command]
pub async fn use_hosted_polish<R: Runtime>(
    window: WebviewWindow<R>,
    payload: Request<'_>,
) -> Result<Envelope, String> {
    require_dashboard(&window)?;
    let InvokeBody::Json(data) = payload.body() else {
        return Err("invalid_request".into());
    };
    if data.as_object().is_none_or(|fields| fields.len() != 6) || data["consent"] != true {
        return Err("invalid_request".into());
    }
    let field = |key: &str| data[key].as_str().ok_or("invalid_request");
    let model: HostedModel =
        serde_json::from_value(field("modelId")?.into()).map_err(|_| "invalid_request")?;
    let provider: Provider =
        serde_json::from_value(field("provider")?.into()).map_err(|_| "invalid_request")?;
    let source: Source =
        serde_json::from_value(field("source")?.into()).map_err(|_| "invalid_request")?;
    if model.provider() != provider {
        return Err("invalid_request".into());
    }
    let generation = uuid(data, "generation")?;
    let credential = uuid(data, "credentialGeneration")?;
    window
        .state::<Polish>()
        .use_hosted(
            &window.state::<CredentialService>(),
            model,
            source,
            &generation,
            credential,
        )
        .map_err(Into::into)
}

#[tauri::command]
pub async fn revoke_hosted_polish<R: Runtime>(
    window: WebviewWindow<R>,
    payload: Request<'_>,
) -> Result<Envelope, String> {
    require_dashboard(&window)?;
    let InvokeBody::Json(data) = payload.body() else {
        return Err("invalid_request".into());
    };
    if data.as_object().is_none_or(|fields| fields.len() != 2) {
        return Err("invalid_request".into());
    }
    let generation = uuid(data, "generation")?;
    let grant = uuid(data, "grantId")?;
    window
        .state::<Polish>()
        .revoke_hosted(&generation, &grant)
        .map_err(Into::into)
}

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
    let id = uuid(value, key)?;
    let model = if scoped {
        Some(match data.get("modelId").and_then(|v| v.as_str()) {
            Some("onivo") => ModelId::Onivo,
            Some("s1") => ModelId::S1,
            _ => return Err("invalid_request".into()),
        })
    } else {
        None
    };
    Ok((model, id))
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
        use crate::services::credentials::{polish::fixture_saved, tests::CountingStore};
        let store = CountingStore::default();
        let service = CredentialService::new(store.clone());
        let db = crate::storage::test_support::initialized(&temp.path().join("db"));
        let gate = Arc::default();
        let polish = Polish::new(
            temp.path().canonicalize().unwrap(),
            Arc::clone(&gate),
            |_| {},
        );
        service.polish.bind(&polish);
        let credential = fixture_saved(&service, &db, &gate, Provider::Groq, Source::Dedicated);
        store.reset_calls();
        let app = mock_builder()
            .manage(polish)
            .manage(service)
            .invoke_handler(tauri::generate_handler![
                get_polish_status,
                use_hosted_polish,
                revoke_hosted_polish,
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
                "use_hosted_polish",
                "revoke_hosted_polish",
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
                assert_eq!(first.get("hosted"), Some(&Value::Null));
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
                let use_hosted = |body| invoke("use_hosted_polish", InvokeBody::Json(body));
                let intent = json!({"generation":first["generation"], "credentialGeneration":credential,
                    "provider":"groq", "modelId":"qwen", "source":"dedicated", "consent":true});
                for (key, value) in [
                    ("consent", json!(false)),
                    ("consent", json!("true")),
                    ("source", json!("fallback")),
                    ("provider", json!("mistral")),
                    ("modelId", json!("qwen/qwen3.8-27b")),
                    (
                        "credentialGeneration",
                        json!("00000000-0000-4000-8000-00000000000A"),
                    ),
                    ("generation", json!("00000000-0000-0000-0000-000000000000")),
                    ("endpoint", json!("foreign")),
                    ("prompt", json!("foreign")),
                    ("apiKey", json!("foreign")),
                ] {
                    let mut bad = intent.clone();
                    bad[key] = value;
                    assert_eq!(use_hosted(bad), Err(json!("invalid_request")));
                }
                let mut bad = intent.clone();
                bad.as_object_mut().unwrap().remove("consent");
                assert_eq!(use_hosted(bad), Err(json!("invalid_request")));
                let mut wrong = intent.clone();
                wrong["source"] = json!("transcription");
                assert_eq!(use_hosted(wrong.clone()), Err(json!("stale_generation")));
                wrong["modelId"] = json!("haiku");
                wrong["provider"] = json!("anthropic");
                assert_eq!(use_hosted(wrong), Err(json!("invalid_request")));
                let busy = gate.reserve_polish_setup().unwrap();
                assert_eq!(use_hosted(intent.clone()), Err(json!("busy")));
                drop(busy);
                let active = use_hosted(intent.clone()).unwrap();
                assert_eq!(use_hosted(intent), Err(json!("stale_generation")));
                assert_eq!(active, read());
                assert!(active["selectedModelId"].is_null() && active["activeModelId"].is_null());
                assert_ne!(
                    active["models"]["onivo"]["generation"],
                    first["models"]["onivo"]["generation"]
                );
                let grant = &active["hosted"]["grantId"];
                assert_eq!(
                    active["hosted"],
                    json!({"modelId":"qwen", "provider":"groq","source":"dedicated",
                    "credentialGeneration":credential,"active":true,"grantId":grant})
                );
                let capture = gate.admit(None).unwrap();
                let off = invoke(
                    "turn_off_polish",
                    InvokeBody::Json(json!({"generation":active["generation"]})),
                )
                .unwrap();
                assert_eq!(off["hosted"]["active"], false);
                assert_eq!(off["hosted"]["grantId"], *grant);
                assert!(app.state::<Polish>().ready().is_none());
                let revoke = |generation: &Value, id: &Value| {
                    invoke(
                        "revoke_hosted_polish",
                        InvokeBody::Json(json!({"generation":generation,"grantId":id})),
                    )
                };
                assert_eq!(
                    revoke(&active["generation"], grant),
                    Err(json!("stale_generation"))
                );
                assert_eq!(
                    revoke(&off["generation"], &first["generation"]),
                    Err(json!("stale_generation"))
                );
                assert_eq!(
                    revoke(&off["generation"], grant).unwrap()["hosted"],
                    Value::Null
                );
                assert!(store.calls().is_empty());
                drop(capture);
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
