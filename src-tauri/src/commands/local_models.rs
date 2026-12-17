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
                    serde_json::json!({"operationId":"stale","generation":"stale"}),
                ),
                headers: Default::default(),
                invoke_key: INVOKE_KEY.to_string(),
            },
        )
        .map(|body| body.deserialize::<serde_json::Value>().unwrap())
        .map_err(|error| error.to_string())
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
            if command == "get_local_model_status" {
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
