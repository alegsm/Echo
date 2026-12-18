//! The dashboard supplies intent and opaque identities only.
use super::window_authorization::require_dashboard;
use crate::services::local_models::{Action, Envelope, LocalModels};
use std::sync::Arc;
use tauri::{Emitter, Manager, Runtime, WebviewWindow};

async fn request<R: Runtime>(window: WebviewWindow<R>, action: Action) -> Result<Envelope, String> {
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
            if current.settings.transcription_source == crate::storage::TranscriptionSource::Local {
                return Err("model_request_refused".into());
            }
            Some(guard)
        } else {
            None
        };
        models
            .request(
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

#[tauri::command]
pub async fn stop_local_engine<R: Runtime>(
    window: WebviewWindow<R>,
    idle_generation: u64,
) -> Result<crate::services::local_engine::Status, String> {
    require_dashboard(&window)?;
    let models = window.state::<Arc<LocalModels>>().inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = models.engine.transition()?;
        models.engine.unload(Some(idle_generation))?;
        Ok(models.engine.status())
    })
    .await
    .map_err(|_| "engine_worker_failed")?
}

#[tauri::command]
pub async fn get_local_model_status<R: Runtime>(
    window: WebviewWindow<R>,
) -> Result<Envelope, String> {
    request(window, Action::Read).await
}

#[tauri::command]
pub async fn download_local_model<R: Runtime>(
    window: WebviewWindow<R>,
) -> Result<Envelope, String> {
    request(window, Action::Download).await
}

#[tauri::command]
pub async fn verify_local_model<R: Runtime>(window: WebviewWindow<R>) -> Result<Envelope, String> {
    request(window, Action::Verify).await
}

#[tauri::command]
pub async fn cancel_local_model_download<R: Runtime>(
    window: WebviewWindow<R>,
    operation_id: String,
) -> Result<Envelope, String> {
    request(window, Action::Cancel(operation_id)).await
}

#[tauri::command]
pub async fn discard_local_model_partial<R: Runtime>(
    window: WebviewWindow<R>,
    generation: String,
) -> Result<Envelope, String> {
    request(window, Action::Discard(generation)).await
}

#[tauri::command]
pub async fn remove_local_model<R: Runtime>(
    window: WebviewWindow<R>,
    generation: String,
) -> Result<Envelope, String> {
    request(window, Action::Remove(generation)).await
}

#[cfg(test)]
mod tests {
    use tauri::ipc::{CallbackFn, InvokeBody};
    use tauri::test::{get_ipc_response, mock_builder, MockRuntime, INVOKE_KEY};
    use tauri::webview::InvokeRequest;
    use tauri::Manager;

    use super::*;

    fn invoke(
        app: &tauri::App<MockRuntime>,
        label: &str,
        command: &str,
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
                body: InvokeBody::Json(
                    serde_json::json!({"operationId":"stale","generation":"stale","idleGeneration":1}),
                ),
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
        let status =
            tauri::async_runtime::block_on(get_local_model_status(window.clone())).unwrap();
        let generation = serde_json::to_value(status).unwrap()["status"]["generation"]
            .as_str()
            .unwrap()
            .to_owned();
        let guard = models.engine.transition().unwrap();
        let removal =
            tauri::async_runtime::spawn(remove_local_model(window.clone(), generation.clone()));
        select(0, TranscriptionSource::Local);
        drop(guard);
        assert!(tauri::async_runtime::block_on(removal).unwrap().is_err());

        let pin = models.reserve().verify(|| true).unwrap();
        select(1, TranscriptionSource::Hosted);
        let remove = || {
            tauri::async_runtime::block_on(remove_local_model(window.clone(), generation.clone()))
        };
        assert!(remove().is_err());
        pin.check().unwrap();
        drop(pin);
        assert_eq!(
            serde_json::to_value(remove().unwrap()).unwrap()["status"]["state"],
            "missing"
        );
    }

    #[test]
    fn compiled_grants_and_handlers_are_dashboard_only() {
        let root = tempfile::tempdir().unwrap();
        // A non-directory makes even a mistaken attempt to download offline.
        let blocked = root.path().join("models");
        std::fs::write(&blocked, b"untouched").unwrap();
        let app = mock_builder()
            .manage(Arc::new(LocalModels::new(root.path().into())))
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
            .unwrap();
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
            let denied = invoke(&app, "overlay", command).unwrap_err();
            assert!(denied.contains("not allowed"), "{command}: {denied}");
            let reply = invoke(&app, "dashboard", command);
            if command == "get_local_engine_status" {
                assert_eq!(reply.unwrap()["state"], "stopped");
            } else if command == "stop_local_engine" {
                assert!(reply.is_err());
            } else if command == "get_local_model_status" {
                let value = reply.unwrap();
                assert_eq!(value["status"]["state"], "unavailable");
                assert_eq!(value["catalog"]["languages"].as_array().unwrap().len(), 25);
                assert_eq!(value["catalog"]["bytes"], 485425504);
                assert!(value["catalog"]["notice"]
                    .as_str()
                    .unwrap()
                    .contains("NVIDIA"));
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
                stop_local_engine(window.clone(), 1).await.unwrap_err(),
                "window_not_authorized"
            );
            assert_eq!(
                get_local_model_status(window.clone()).await.unwrap_err(),
                "window_not_authorized"
            );
            assert_eq!(
                download_local_model(window.clone()).await.unwrap_err(),
                "window_not_authorized"
            );
            assert_eq!(
                verify_local_model(window.clone()).await.unwrap_err(),
                "window_not_authorized"
            );
            assert_eq!(
                cancel_local_model_download(window.clone(), String::new())
                    .await
                    .unwrap_err(),
                "window_not_authorized"
            );
            assert_eq!(
                discard_local_model_partial(window.clone(), String::new())
                    .await
                    .unwrap_err(),
                "window_not_authorized"
            );
            assert_eq!(
                remove_local_model(window.clone(), String::new())
                    .await
                    .unwrap_err(),
                "window_not_authorized"
            );
        });
    }
}
