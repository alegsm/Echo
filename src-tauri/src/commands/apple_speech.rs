use super::window_authorization::require_dashboard;
use crate::{
    services::{
        apple_speech::{AppleSpeech, Approval, Snapshot},
        local_models::LocalModels,
    },
    storage::EchoStorage,
};
use std::sync::Arc;
use tauri::{Emitter, Manager, Runtime, WebviewWindow};

const EVENT: &str = "echo-apple-speech-status";

async fn request<R: Runtime>(
    window: WebviewWindow<R>,
    approval: Option<Approval>,
) -> Result<Snapshot, String> {
    require_dashboard(&window)?;
    let app = window.app_handle().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let speech = app.state::<AppleSpeech>();
        let storage = app.state::<EchoStorage>();
        let publish = |status| {
            let _ = app.emit_to("dashboard", EVENT, status);
        };
        let result = match approval {
            None => speech.read(&storage),
            Some(approval) => speech.install(
                approval,
                &storage,
                &app.state::<Arc<LocalModels>>().engine,
                publish,
            ),
        }?;
        publish(result.clone());
        Ok(result)
    })
    .await
    .map_err(|_| "apple_speech_worker_failed")?
}

#[tauri::command]
pub async fn get_apple_speech_status<R: Runtime>(
    window: WebviewWindow<R>,
) -> Result<Snapshot, String> {
    request(window, None).await
}

#[tauri::command]
pub async fn install_apple_speech<R: Runtime>(
    window: WebviewWindow<R>,
    approval: Approval,
) -> Result<Snapshot, String> {
    request(window, Some(approval)).await
}

#[tauri::command]
pub fn cancel_apple_speech_install<R: Runtime>(
    window: WebviewWindow<R>,
    operation_id: String,
) -> Result<Snapshot, String> {
    require_dashboard(&window)?;
    let result = window.state::<AppleSpeech>().cancel(&operation_id)?;
    let _ = window.emit_to("dashboard", EVENT, result.clone());
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tauri::{
        ipc::{CallbackFn, InvokeBody},
        test::{get_ipc_response, mock_builder, INVOKE_KEY},
        webview::InvokeRequest,
    };

    #[test]
    fn authorization_precedes_every_state_access() {
        let app = mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let window = tauri::WebviewWindowBuilder::new(&app, "overlay", Default::default())
            .build()
            .unwrap();
        tauri::async_runtime::block_on(async {
            let approval =
                serde_json::from_value(json!({"locale":"en-US","generation":"old","revision":0}))
                    .unwrap();
            for result in [
                get_apple_speech_status(window.clone()).await,
                install_apple_speech(window.clone(), approval).await,
                cancel_apple_speech_install(window, "old".into()),
            ] {
                assert_eq!(result.unwrap_err(), "window_not_authorized");
            }
        });
    }

    #[test]
    fn compiled_grants_and_unsupported_handlers() {
        let temp = tempfile::tempdir().unwrap();
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        let speech = AppleSpeech::fixture(temp.path().join("absent"), false);
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        let speech = AppleSpeech::default();
        let app = mock_builder()
            .manage(speech)
            .manage(Arc::new(LocalModels::new(temp.path().to_owned())))
            .manage(crate::storage::test_support::initialized(
                &temp.path().join("settings"),
            ))
            .invoke_handler(tauri::generate_handler![
                get_apple_speech_status,
                install_apple_speech,
                cancel_apple_speech_install
            ])
            .build(tauri::generate_context!(test = true))
            .unwrap();
        for label in ["dashboard", "overlay"] {
            let window = tauri::WebviewWindowBuilder::new(&app, label, Default::default())
                .build()
                .unwrap();
            for cmd in [
                "get_apple_speech_status",
                "install_apple_speech",
                "cancel_apple_speech_install",
            ] {
                let response = get_ipc_response(&window, InvokeRequest {
                    cmd: cmd.into(), callback: CallbackFn(0), error: CallbackFn(1),
                    url: if cfg!(windows) { "http://tauri.localhost" } else { "tauri://localhost" }.parse().unwrap(),
                    body: InvokeBody::Json(json!({"operationId":"old","approval":{"locale":"en-US","generation":"old","revision":0}})),
                    headers: Default::default(), invoke_key: INVOKE_KEY.into(),
                }).map(|body| body.deserialize::<serde_json::Value>().unwrap()).map_err(|e| e.to_string());
                if label == "overlay" {
                    assert!(response.unwrap_err().contains("not allowed"));
                } else if cmd == "get_apple_speech_status" {
                    let status = response.unwrap();
                    assert_eq!(status["availability"], "unsupported");
                    assert_eq!(status["locales"], json!({}));
                    assert!(status["generation"].is_null());
                } else {
                    assert!(response
                        .unwrap_err()
                        .contains("apple_speech_request_refused"));
                }
            }
        }
    }
}
