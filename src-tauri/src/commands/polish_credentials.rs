//! Authorize before decoding. Never return a parser or backend error to the webview.
use super::window_authorization::require_dashboard;
use crate::services::{
    credentials::{
        polish::{Action, Provider, Snapshot, Source},
        validate_api_key, CredentialService,
    },
    local_models::LocalModels,
};
use std::sync::Arc;
use tauri::{
    ipc::{InvokeBody, Request},
    Manager, Runtime, WebviewWindow,
};

enum Command {
    Get,
    Inspect,
    Save,
    Delete,
    Cancel,
}
enum Intent {
    Get,
    Cancel(String),
    Start(Provider, Source, String, Action),
}

fn decode<R: Runtime>(
    window: &WebviewWindow<R>,
    command: Command,
    body: &InvokeBody,
) -> Result<Intent, String> {
    require_dashboard(window)?;
    let InvokeBody::Json(value) = body else {
        return Err("invalid_request".into());
    };
    let data = value.as_object().ok_or("invalid_request")?;
    let field = |key: &str| {
        data.get(key)
            .and_then(|v| v.as_str())
            .ok_or("invalid_request")
    };
    let uuid = |key: &str| {
        let raw = field(key)?;
        uuid::Uuid::parse_str(raw)
            .ok()
            .filter(|id| {
                id.get_variant() == uuid::Variant::RFC4122
                    && id.get_version_num() == 4
                    && id.to_string() == raw
            })
            .map(|_| raw.to_owned())
            .ok_or("invalid_request")
    };
    let provider = || {
        serde_json::from_value::<Provider>(field("provider")?.into()).map_err(|_| "invalid_request")
    };
    let generation = || uuid("generation");
    Ok(match (command, data.len()) {
        (Command::Get, 0) => Intent::Get,
        (Command::Cancel, 1) => Intent::Cancel(uuid("operationId")?),
        (Command::Inspect, 3) => {
            let source = serde_json::from_value::<Source>(field("source")?.into())
                .map_err(|_| "invalid_request")?;
            Intent::Start(provider()?, source, generation()?, Action::Inspect)
        }
        (Command::Save, 4) => {
            let key = validate_api_key(field("apiKey")?)
                .map_err(|_| "invalid_request")?
                .to_owned();
            let action = match field("intent")? {
                "create" => Action::Create(key),
                "replace" => Action::Replace(key),
                _ => return Err("invalid_request".into()),
            };
            Intent::Start(provider()?, Source::Dedicated, generation()?, action)
        }
        (Command::Delete, 3) if field("intent")? == "delete" => Intent::Start(
            provider()?,
            Source::Dedicated,
            generation()?,
            Action::Delete,
        ),
        _ => return Err("invalid_request".into()),
    })
}

async fn execute<R: Runtime>(window: WebviewWindow<R>, intent: Intent) -> Result<Snapshot, String> {
    let authority = &window.state::<CredentialService>().inner().polish;
    match intent {
        Intent::Get => authority.snapshot().map_err(Into::into),
        Intent::Cancel(id) => authority.cancel(&id).map_err(Into::into),
        Intent::Start(provider, source, generation, action) => {
            let gate = window.state::<Arc<LocalModels>>().engine.clone();
            let job = authority.begin(&gate, provider, source, &generation, action)?;
            let app = window.app_handle().clone();
            tauri::async_runtime::spawn_blocking(move || {
                app.state::<CredentialService>().run_polish(
                    &app.state::<crate::storage::EchoStorage>(),
                    &gate,
                    job,
                    |update| super::storage::events::emit_settings(&app, update),
                )
            })
            .await
            .map_err(|_| "io_failed")?
            .map_err(Into::into)
        }
    }
}

macro_rules! commands {
    ($($name:ident => $command:ident,)*) => {
        $(
            #[tauri::command]
            pub async fn $name<R: Runtime>(
                window: WebviewWindow<R>,
                payload: Request<'_>,
            ) -> Result<Snapshot, String> {
                let intent = decode(&window, Command::$command, payload.body())?;
                execute(window, intent).await
            }
        )*
    }
}
commands! {
    get_polish_credentials => Get,
    inspect_polish_credential => Inspect,
    save_polish_key => Save,
    delete_polish_key => Delete,
    cancel_polish_credential => Cancel,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::credentials::tests::CountingStore;
    use serde_json::{json, Value};
    use tauri::{
        ipc::CallbackFn,
        test::{get_ipc_response, mock_builder, INVOKE_KEY},
        webview::InvokeRequest,
    };

    #[test]
    fn polish_credentials_ipc_enforces_compiled_acl_exact_intent_and_safe_snapshots() {
        let dir = tempfile::tempdir().unwrap();
        let store = CountingStore::default();
        let service = CredentialService::new(store.clone());
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = events.clone();
        service.polish.observe(move |snapshot| {
            sink.lock()
                .unwrap()
                .push(serde_json::to_value(snapshot).unwrap())
        });
        let app = mock_builder()
            .manage(service)
            .manage(crate::storage::test_support::initialized(
                &dir.path().join("db"),
            ))
            .manage(Arc::new(LocalModels::new(dir.path().into())))
            .invoke_handler(tauri::generate_handler![
                get_polish_credentials,
                inspect_polish_credential,
                save_polish_key,
                delete_polish_key,
                cancel_polish_credential
            ])
            .build(tauri::generate_context!(test = true))
            .unwrap();
        let get = "get_polish_credentials";
        let inspect = "inspect_polish_credential";
        let save = "save_polish_key";
        let delete = "delete_polish_key";
        let cancel = "cancel_polish_credential";
        for label in ["overlay", "dashboard"] {
            let window = WebviewWindow::builder(&app, label, Default::default())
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
            for cmd in [get, inspect, save, delete, cancel] {
                for body in [
                    InvokeBody::Raw(vec![]),
                    InvokeBody::Json(json!({"unknown":"private-sentinel"})),
                ] {
                    if label == "overlay" {
                        assert_eq!(
                            decode(&window, Command::Get, &body).err().unwrap(),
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
            if label == "overlay" {
                continue;
            }
            let call = |cmd: &str, v: Value| invoke(cmd, InvokeBody::Json(v));
            let first = call(get, json!({})).unwrap();
            assert_eq!(first, call(get, json!({})).unwrap());
            let generation = |v: &Value| {
                v["entries"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|e| e["provider"] == "groq" && e["source"] == "dedicated")
                    .unwrap()["generation"]
                    .clone()
            };
            let g = generation(&first);
            let key = "private-sentinel";
            for (cmd, body) in [
                (
                    inspect,
                    json!({"provider":"anthropic","source":"transcription","generation":g}),
                ),
                (
                    inspect,
                    json!({"provider":"groq","source":"env","generation":g}),
                ),
                (
                    inspect,
                    json!({"provider":"mistral","source":"dedicated","generation":g}),
                ),
                (
                    inspect,
                    json!({"provider":"groq","source":"dedicated","generation":g,"model":"gpt"}),
                ),
                (
                    inspect,
                    json!({"provider":"groq","source":"dedicated","generation":"AAAAAAAA-AAAA-4AAA-8AAA-AAAAAAAAAAAA"}),
                ),
                (
                    cancel,
                    json!({"operationId":"00000000-0000-0000-0000-000000000000"}),
                ),
                (
                    delete,
                    json!({"provider":"groq","generation":g,"intent":"replace"}),
                ),
                (
                    delete,
                    json!({"provider":"groq","generation":g,"intent":"delete","source":"transcription"}),
                ),
                (
                    save,
                    json!({"provider":"groq","generation":g,"intent":"create","apiKey":"  "}),
                ),
                (
                    save,
                    json!({"provider":"groq","generation":g,"intent":"create","apiKey":"é".repeat(2049)}),
                ),
                (
                    save,
                    json!({"provider":"groq","generation":g,"intent":"create","apiKey":key,"source":"transcription"}),
                ),
                (
                    save,
                    json!({"provider":"groq","generation":g,"intent":"save","apiKey":key}),
                ),
            ] {
                assert_eq!(call(cmd, body), Err(json!("invalid_request")));
            }
            assert_eq!(
                call(
                    save,
                    json!({"provider":"groq","generation":g,"intent":"create","apiKey":key})
                ),
                Err(json!("stale_generation"))
            );
            assert!(store.calls().is_empty());
            let check = |v: &Value| {
                call(
                    inspect,
                    json!({"provider":"groq","source":"dedicated","generation":generation(v)}),
                )
                .unwrap()
            };
            let missing = check(&first);
            let saved=call(save,json!({"provider":"groq","generation":generation(&missing),"intent":"create","apiKey":format!(" {key} ")})).unwrap();
            assert_eq!(saved, call(get, json!({})).unwrap());
            assert!(!saved.to_string().contains(key));
            store.deny_reads(true);
            let denied = check(&saved);
            assert_eq!(denied["errorCode"], "io_failed");
            store.deny_reads(false);
            let inspected = check(&denied);
            let deleted = call(
                delete,
                json!({"provider":"groq","generation":generation(&inspected),"intent":"delete"}),
            )
            .unwrap();
            assert_eq!(deleted, call(get, json!({})).unwrap());
            let events = events.lock().unwrap();
            assert_eq!(events.last(), Some(&deleted));
            assert!(events
                .windows(2)
                .all(|pair| pair[0]["sequence"].as_u64() < pair[1]["sequence"].as_u64()));
            for event in events.iter() {
                assert_eq!(event.as_object().unwrap().len(), 4);
                assert!(event["entries"].as_array().unwrap().iter().all(|row| row
                    .as_object()
                    .unwrap()
                    .len()
                    == 4));
                assert!(!event.to_string().contains(key));
                assert!(!event.to_string().contains("private OS detail"));
            }
        }
    }
}
