//! The dashboard supplies intent and opaque identities only.
use super::window_authorization::require_dashboard;
use crate::services::local_models::{Action, Envelope, LocalModels, ModelId};
use std::sync::Arc;
use tauri::{Emitter, Manager, Runtime, WebviewWindow};

async fn request<R: Runtime>(
    window: WebviewWindow<R>,
    model_id: ModelId,
    action: Action,
) -> Result<Envelope, String> {
    require_dashboard(&window)?;
    let models = window.state::<Arc<LocalModels>>().inner().clone();
    let app = window.app_handle().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let _selection = if matches!(action, Action::Remove(_)) {
            let guard = models
                .engine
                .transition()
                .map_err(|_| "model_request_refused")?;
            let current = app
                .try_state::<crate::storage::EchoStorage>()
                .ok_or("model_request_refused")?
                .read_settings()
                .map_err(|_| "model_request_refused")?;
            if current.settings.selected_parakeet() == Some(model_id) {
                return Err("model_request_refused".into());
            }
            Some(guard)
        } else {
            None
        };
        models
            .request(
                model_id,
                action,
                Arc::new(move |event| {
                    let _ = app.emit_to("dashboard", "echo-local-model-status", event);
                }),
            )
            .map_err(|_| "model_request_refused".to_string())
    })
    .await
    .map_err(|_| "model_worker_failed".to_string())?
}

#[tauri::command]
pub fn get_local_engine_status<R: Runtime>(
    window: WebviewWindow<R>,
) -> Result<crate::services::local_engine::Status, String> {
    require_dashboard(&window)?;
    Ok(window.state::<Arc<LocalModels>>().engine.status())
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct StopProof {
    pub model_id: ModelId,
    pub idle_generation: u64,
}

#[tauri::command]
pub async fn stop_local_engine<R: Runtime>(
    window: WebviewWindow<R>,
    args: FileArgs<StopProof>,
) -> Result<crate::services::local_engine::Status, String> {
    require_dashboard(&window)?;
    let models = window.state::<Arc<LocalModels>>().inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = models.engine.transition()?;
        let proof = args.0;
        models
            .engine
            .unload(Some((proof.model_id, proof.idle_generation)))?;
        Ok(models.engine.status())
    })
    .await
    .map_err(|_| "engine_worker_failed")?
}

// Tauri normally extracts named arguments and ignores additional fields.
// Decode the complete flat payload so paths and sources are rejected.
pub(crate) struct FileArgs<T>(pub T);

impl<'a, R: Runtime, T: serde::de::DeserializeOwned> tauri::ipc::CommandArg<'a, R> for FileArgs<T> {
    fn from_command(
        command: tauri::ipc::CommandItem<'a, R>,
    ) -> Result<Self, tauri::ipc::InvokeError> {
        let tauri::ipc::InvokeBody::Json(body) = command.message.payload() else {
            return Err("invalid_model_arguments".into());
        };
        if !body["modelId"].is_string() {
            return Err("invalid_model_arguments".into());
        }
        serde::Deserialize::deserialize(body)
            .map(Self)
            .map_err(|_| "invalid_model_arguments".into())
    }
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Target {
    pub model_id: ModelId,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Cancellation {
    model_id: ModelId,
    operation_id: String,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Confirmation {
    pub model_id: ModelId,
    pub generation: String,
}

#[tauri::command]
pub async fn get_local_model_status<R: Runtime>(
    window: WebviewWindow<R>,
    args: FileArgs<Target>,
) -> Result<Envelope, String> {
    request(window, args.0.model_id, Action::Read).await
}

#[tauri::command]
pub async fn download_local_model<R: Runtime>(
    window: WebviewWindow<R>,
    args: FileArgs<Target>,
) -> Result<Envelope, String> {
    request(window, args.0.model_id, Action::Download).await
}

#[tauri::command]
pub async fn verify_local_model<R: Runtime>(
    window: WebviewWindow<R>,
    args: FileArgs<Target>,
) -> Result<Envelope, String> {
    request(window, args.0.model_id, Action::Verify).await
}

#[tauri::command]
pub async fn cancel_local_model_download<R: Runtime>(
    window: WebviewWindow<R>,
    args: FileArgs<Cancellation>,
) -> Result<Envelope, String> {
    request(window, args.0.model_id, Action::Cancel(args.0.operation_id)).await
}

#[tauri::command]
pub async fn discard_local_model_partial<R: Runtime>(
    window: WebviewWindow<R>,
    args: FileArgs<Confirmation>,
) -> Result<Envelope, String> {
    request(window, args.0.model_id, Action::Discard(args.0.generation)).await
}

#[tauri::command]
pub async fn remove_local_model<R: Runtime>(
    window: WebviewWindow<R>,
    args: FileArgs<Confirmation>,
) -> Result<Envelope, String> {
    request(window, args.0.model_id, Action::Remove(args.0.generation)).await
}

#[cfg(test)]
mod tests {
    use tauri::ipc::{CallbackFn, InvokeBody};
    use tauri::test::{get_ipc_response, mock_builder, MockRuntime, INVOKE_KEY};
    use tauri::webview::InvokeRequest;
    use tauri::Manager;

    use super::*;
    use serde_json::{json, Value};

    const Q4_ID: &str = "parakeet-v3-q4-k-m";
    const Q8_ID: &str = "parakeet-v3-q8-0";

    fn invoke(
        app: &tauri::App<MockRuntime>,
        label: &str,
        command: &str,
        body: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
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
                body: InvokeBody::Json(body),
                headers: Default::default(),
                invoke_key: INVOKE_KEY.to_string(),
            },
        )
        .map(|body| body.deserialize::<serde_json::Value>().unwrap())
        .map_err(|error| error.to_string())
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn removal_observes_committed_selection_then_the_outstanding_capture_pin() {
        use crate::storage::{EchoStorage, SettingsPatch, TranscriptionSource};
        let root = tempfile::tempdir().unwrap();
        let models = LocalModels::fixture(root.path().into(), None, root.path().join("unused"));
        let app = mock_builder()
            .manage(models.clone())
            .manage(crate::storage::test_support::initialized(
                &root.path().join("settings.sqlite3"),
            ))
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let window = tauri::WebviewWindowBuilder::new(&app, "dashboard", Default::default())
            .build()
            .unwrap();
        let select = |revision, source| {
            app.state::<EchoStorage>()
                .update_settings(
                    revision,
                    SettingsPatch {
                        transcription_source: Some(source),
                        ..Default::default()
                    },
                )
                .unwrap();
        };
        let observed = |model_id| {
            let status = tauri::async_runtime::block_on(get_local_model_status(
                window.clone(),
                FileArgs(Target { model_id }),
            ))
            .unwrap();
            FileArgs(Confirmation {
                model_id,
                generation: serde_json::to_value(status).unwrap()["status"]["generation"]
                    .as_str()
                    .unwrap()
                    .to_owned(),
            })
        };
        let q4_generation = observed(ModelId::Q4).0.generation;
        let q4 = || {
            FileArgs(Confirmation {
                model_id: ModelId::Q4,
                generation: q4_generation.clone(),
            })
        };
        let remove = |confirmation| {
            tauri::async_runtime::block_on(remove_local_model(window.clone(), confirmation))
        };
        let guard = models.engine.transition().unwrap();
        let removal = tauri::async_runtime::spawn(remove_local_model(window.clone(), q4()));
        select(0, TranscriptionSource::Local);
        drop(guard);
        assert!(tauri::async_runtime::block_on(removal).unwrap().is_err());

        assert!(remove(q4()).is_err());
        let q8 = root.path().join("models/small-q8.gguf");
        std::fs::write(&q8, b"invalid").unwrap();
        let activity = models.engine.admit(None).unwrap();
        assert!(remove(observed(ModelId::Q8)).is_err());
        drop(activity);
        let pin = models.reserve(ModelId::Q4).verify(|| true).unwrap();
        remove(observed(ModelId::Q8)).unwrap();
        assert!(!q8.exists());
        select(1, TranscriptionSource::Hosted);
        assert!(remove(q4()).is_err());
        pin.check().unwrap();
        drop(pin);
        std::fs::write(&q8, b"wxyz").unwrap();
        app.state::<EchoStorage>()
            .update_settings(
                2,
                SettingsPatch {
                    transcription_source: Some(TranscriptionSource::Local),
                    local_model: Some(crate::storage::LocalModel::ParakeetQ8),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(remove(observed(ModelId::Q8)).is_err());
        assert!(q8.exists());
        assert_eq!(
            serde_json::to_value(remove(q4()).unwrap()).unwrap()["status"]["state"],
            "missing"
        );
    }

    fn model_app(
        root: &std::path::Path,
        models: impl Into<Arc<LocalModels>>,
    ) -> tauri::App<MockRuntime> {
        mock_builder()
            .manage(models.into())
            .manage(crate::storage::test_support::initialized(
                &root.join("settings.sqlite3"),
            ))
            .invoke_handler(tauri::generate_handler![
                get_local_engine_status,
                stop_local_engine,
                get_local_model_status,
                download_local_model,
                verify_local_model,
                cancel_local_model_download,
                discard_local_model_partial,
                remove_local_model
            ])
            .build(tauri::generate_context!(test = true))
            .unwrap()
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn resident_owner_rejects_crossed_runs_and_stop_proofs_over_ipc() {
        use crate::services::{dictation::SttJobErrorCode, local_engine::Engine};
        use std::{fs, os::unix::fs::PermissionsExt};
        use tauri::async_runtime::block_on;

        let root = tempfile::tempdir().unwrap();
        let helper = root.path().join("fixture");
        let log = root.path().join("frames");
        fs::write(
            &helper,
            format!(
                r#"#!/bin/sh
while true; do
    set -- $(/bin/dd bs=1 count=12 2>/dev/null | /usr/bin/od -An -tu4)
    [ "$#" -eq 3 ] || exit 0
    case "$2" in
        65538) descriptor=$(/usr/bin/head -c "$3")
               model=$(/bin/cat "$descriptor") || exit 1 ;;
        131074) /usr/bin/head -c "$3" >/dev/null || exit 1 ;;
        196610) [ "$3" = 0 ] || exit 1 ;;
        *) exit 1 ;;
    esac
    echo "$$ $model $2" >> '{}'
    case "$2" in
        65538) printf 'EIPC\002\000\001\200\000\000\000\000' ;;
        131074) printf 'EIPC\002\000\002\200\002\000\000\000ok' ;;
        196610) printf 'EIPC\002\000\004\200\000\000\000\000' ;;
    esac
done
"#,
                log.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();
        let models = LocalModels::fixture(root.path().into(), None, helper);
        let app = model_app(root.path(), models.clone());
        let read = || invoke(&app, "dashboard", "get_local_engine_status", json!({})).unwrap();
        let stop = |id, generation| {
            invoke(
                &app,
                "dashboard",
                "stop_local_engine",
                json!({"modelId":id,"idleGeneration":generation}),
            )
        };
        let run = |attempt: &Engine| {
            let wav = crate::audio::encode_wav(&[0.2; 320], 16000, 1);
            block_on(attempt.run(wav.into(), Arc::new(|| true)))
        };
        let (send, events) = std::sync::mpsc::channel();
        models.engine.observe(move |status| {
            let _ = send.send(serde_json::to_value(status).unwrap());
        });
        let mut old = None;
        let mut sequence = 0;
        let mut expected = String::new();
        for (id, other, bytes) in [
            (ModelId::Q4, ModelId::Q8, "abc"),
            (ModelId::Q8, ModelId::Q4, "wxyz"),
            (ModelId::Q4, ModelId::Q8, "abc"),
        ] {
            let first = Engine::start(models.reserve(id));
            assert_eq!(run(&first).unwrap(), "ok");
            block_on(first.finish()).unwrap();
            assert!(first.stages().load_ms.is_some());
            drop(first);
            let idle = read();
            let generation = idle["idleGeneration"].as_u64().unwrap();
            let rejected = Engine::start(models.reserve(other));
            assert_eq!(
                run(&rejected).unwrap_err().code,
                SttJobErrorCode::LocalFailed
            );
            drop(rejected);
            assert_eq!(idle["modelId"], json!(id));
            assert_eq!(stop(other, generation).unwrap_err(), "\"engine_changed\"");
            if let Some(stale) = old {
                assert!(stop(id, stale).is_err());
            }
            assert_eq!(read()["idleGeneration"], generation);
            assert_eq!(read()["modelId"], json!(id));
            let warm = Engine::start(models.reserve(id));
            assert_eq!(run(&warm).unwrap(), "ok");
            block_on(warm.finish()).unwrap();
            assert!(warm.stages().load_ms.is_none());
            drop(warm);
            let current = read()["idleGeneration"].as_u64().unwrap();
            assert!(current > generation);
            assert!(stop(id, generation).is_err());
            let stopped = stop(id, current).unwrap();
            assert_eq!(stopped["state"], "stopped");
            for key in ["modelId", "idleGeneration", "footprintBytes"] {
                assert_eq!(stopped.get(key), Some(&Value::Null));
            }
            old.get_or_insert(current);
            let frames = fs::read_to_string(&log).unwrap();
            let pid: i32 = frames
                .lines()
                .last()
                .unwrap()
                .split_whitespace()
                .next()
                .unwrap()
                .parse()
                .unwrap();
            for op in [65538, 131074, 196610, 131074, 196610] {
                expected.push_str(&format!("{pid} {bytes} {op}\n"));
            }
            assert_eq!(frames, expected);
            assert_eq!(
                // SAFETY: only inspect the fixture child after Stop returns.
                unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) },
                -1
            );
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::ECHILD)
            );
            // Publication happens outside the slot lock. Compare by global sequence.
            let end = stopped["sequence"].as_u64().unwrap();
            let mut batch: Vec<_> = (sequence..end)
                .map(|_| {
                    events
                        .recv_timeout(std::time::Duration::from_secs(3))
                        .unwrap()
                })
                .collect();
            batch.sort_by_key(|event| event["sequence"].as_u64().unwrap());
            assert_eq!(batch.last().unwrap(), &stopped);
            assert_eq!(batch[0]["state"], "loading");
            assert_eq!(batch[batch.len() - 2]["state"], "stopping");
            assert!(batch.iter().any(|event| event["state"] == "running"));
            assert!(batch.iter().any(|event| event["state"] == "idle"));
            for event in batch {
                sequence += 1;
                assert_eq!(event["sequence"], sequence);
                if sequence != end {
                    assert_eq!(event["modelId"], json!(id));
                }
            }
        }
    }

    #[test]
    fn dashboard_manages_only_the_requested_variant_over_ipc() {
        use tauri::Listener;
        let root = tempfile::tempdir().unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}/model", listener.local_addr().unwrap());
        let app = model_app(
            root.path(),
            LocalModels::stalled_download(root.path().into(), origin.parse().unwrap()),
        );
        let window = tauri::WebviewWindowBuilder::new(&app, "dashboard", Default::default())
            .build()
            .unwrap();
        let (send, events) = std::sync::mpsc::channel();
        window.listen("echo-local-model-status", move |event| {
            let value: Value = serde_json::from_str(event.payload()).unwrap();
            send.send(value).unwrap();
        });
        let wait = |phase: &str| loop {
            let value = events
                .recv_timeout(std::time::Duration::from_secs(8))
                .unwrap();
            assert_eq!(value["modelId"], Q8_ID);
            assert!(value.get("catalog").is_none());
            if value["status"]["state"] == phase {
                break;
            }
        };
        let call = |name, mut args: Value| {
            args["modelId"] = Q8_ID.into();
            let value = invoke(&app, "dashboard", name, args).unwrap();
            assert_eq!(value["modelId"], Q8_ID);
            assert_eq!(value["status"]["totalBytes"], 4);
            value["status"].clone()
        };
        let status = || call("get_local_model_status", json!({}));
        assert_eq!(status()["state"], "missing");
        let started = call("download_local_model", json!({}));
        let cancel = json!({"operationId": started["operationId"]});
        assert_eq!(
            call("cancel_local_model_download", cancel)["state"],
            "cancelling"
        );
        wait("missing");
        let partial = root.path().join("models/small-q8.gguf.part");
        std::fs::write(&partial, b"w").unwrap();
        assert_eq!(
            call(
                "discard_local_model_partial",
                json!({"generation": status()["generation"]})
            )["state"],
            "missing"
        );
        wait("missing");
        std::fs::write(&partial, b"wxyz").unwrap();
        assert_eq!(call("verify_local_model", json!({}))["state"], "verifying");
        wait("installed");
        let generation = status()["generation"].clone();
        assert!(invoke(
            &app,
            "dashboard",
            "remove_local_model",
            json!({"modelId": Q4_ID, "generation":generation})
        )
        .is_err());
        assert_eq!(
            call("remove_local_model", json!({"generation":generation}))["state"],
            "missing"
        );
        assert!(app
            .state::<crate::storage::EchoStorage>()
            .read_settings()
            .unwrap()
            .settings
            .selected_parakeet()
            .is_none());
    }

    #[test]
    fn compiled_grants_and_handlers_are_dashboard_only() {
        let root = tempfile::tempdir().unwrap();
        // A non-directory makes even a mistaken attempt to download offline.
        let blocked = root.path().join("models");
        std::fs::write(&blocked, b"untouched").unwrap();
        let app = model_app(root.path(), LocalModels::new(root.path().into()));
        for command in [
            "get_local_engine_status",
            "stop_local_engine",
            "get_local_model_status",
            "download_local_model",
            "verify_local_model",
            "cancel_local_model_download",
            "discard_local_model_partial",
            "remove_local_model",
        ] {
            let mut args = match command {
                "stop_local_engine" => json!({"idleGeneration":1}),
                "cancel_local_model_download" => json!({"operationId":"stale"}),
                "discard_local_model_partial" | "remove_local_model" => {
                    json!({"generation":"stale"})
                }
                _ => json!({}),
            };
            if command.contains("local_model") || command == "stop_local_engine" {
                assert!(
                    invoke(&app, "dashboard", command, args.clone())
                        .unwrap_err()
                        .contains("invalid_model_arguments"),
                    "{command} accepted missing modelId"
                );
                for invalid in [
                    json!("unknown"),
                    Value::Null,
                    json!({"parakeet-v3-q4-k-m":null}),
                ] {
                    args["modelId"] = invalid;
                    let error = invoke(&app, "dashboard", command, args.clone()).unwrap_err();
                    assert!(
                        error.contains("invalid_model_arguments"),
                        "{command} reached state"
                    );
                }
                args["modelId"] = Q4_ID.into();
                for key in ["path", "source"] {
                    let mut injected = args.clone();
                    injected[key] = "foreign".into();
                    let error = invoke(&app, "dashboard", command, injected).unwrap_err();
                    assert!(
                        error.contains("invalid_model_arguments"),
                        "{command} reached state"
                    );
                }
            }
            let denied = invoke(&app, "overlay", command, args.clone()).unwrap_err();
            assert!(denied.contains("not allowed"), "{command}: {denied}");
            let reply = invoke(&app, "dashboard", command, args);
            if command == "get_local_engine_status" {
                let value = reply.unwrap();
                assert_eq!(value["state"], "stopped");
                assert_eq!(value.get("modelId"), Some(&Value::Null));
            } else if command == "stop_local_engine" {
                assert!(reply.is_err());
            } else if command == "get_local_model_status" {
                let value = reply.unwrap();
                assert_eq!(value["modelId"], Q4_ID);
                assert_eq!(value["catalog"]["modelId"], Q4_ID);
                assert_eq!(value["status"]["state"], "unavailable");
                assert_eq!(value["catalog"]["languages"].as_array().unwrap().len(), 25);
                assert_eq!(value["catalog"]["bytes"], 485425504);
                assert!(value["catalog"]["notice"]
                    .as_str()
                    .unwrap()
                    .contains("NVIDIA"));
                let other = invoke(&app, "dashboard", command, json!({"modelId":Q8_ID})).unwrap();
                assert_eq!(other["modelId"], Q8_ID);
                let catalog = &other["catalog"];
                assert_eq!(catalog["modelId"], Q8_ID);
                assert_eq!(catalog["filename"], "parakeet-tdt-0.6b-v3-Q8_0.gguf");
                assert_eq!(catalog["bytes"], 739508576);
                assert_eq!(
                    catalog["sha256"],
                    "5859f77944efcd8eafa23a6350731960b2b55b2203df51f319665c807d802cc7"
                );
                assert_eq!(
                    catalog["revision"],
                    "d8d8c32cb2017c57e5307767343e97870f8a7f53"
                );
                assert_eq!(
                    catalog["source"],
                    "https://huggingface.co/handy-computer/parakeet-tdt-0.6b-v3-gguf"
                );
                for key in ["notice", "license", "languages"] {
                    assert_eq!(catalog[key], value["catalog"][key]);
                }
                assert!(catalog["notice"].as_str().unwrap().contains("Q8_0"));
            } else {
                assert!(
                    reply.unwrap_err().contains("model_request_refused"),
                    "{command}"
                );
            }
        }
        assert_eq!(std::fs::read(blocked).unwrap(), b"untouched");
    }

    #[test]
    fn handler_refuses_before_accessing_state() {
        let app = mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let window = tauri::WebviewWindowBuilder::new(&app, "unexpected", Default::default())
            .build()
            .unwrap();
        tauri::async_runtime::block_on(async {
            assert_eq!(
                get_local_engine_status(window.clone()).unwrap_err(),
                "window_not_authorized"
            );
            assert_eq!(
                stop_local_engine(
                    window.clone(),
                    FileArgs(StopProof {
                        model_id: ModelId::Q4,
                        idle_generation: 1,
                    })
                )
                .await
                .unwrap_err(),
                "window_not_authorized"
            );
            for model_id in [ModelId::Q4, ModelId::Q8] {
                let target = || FileArgs(Target { model_id });
                let confirmation = || {
                    FileArgs(Confirmation {
                        model_id,
                        generation: String::new(),
                    })
                };
                let cancel = FileArgs(Cancellation {
                    model_id,
                    operation_id: String::new(),
                });
                for result in [
                    get_local_model_status(window.clone(), target()).await,
                    download_local_model(window.clone(), target()).await,
                    verify_local_model(window.clone(), target()).await,
                    cancel_local_model_download(window.clone(), cancel).await,
                    discard_local_model_partial(window.clone(), confirmation()).await,
                    remove_local_model(window.clone(), confirmation()).await,
                ] {
                    assert_eq!(result.unwrap_err(), "window_not_authorized");
                }
            }
        });
    }
}
