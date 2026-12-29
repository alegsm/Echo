use std::collections::HashMap;

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, WebviewWindow};

use crate::commands::storage::events::emit_settings;
use crate::providers::{keys::KeyProvider, ProviderId};
use crate::services::credentials;

/// Deletes the key of a removed model. The current keys change only through the key editor, which
/// inspects them first.
#[tauri::command]
pub async fn delete_provider_api_key<R: tauri::Runtime>(
    provider_id: String,
    window: WebviewWindow<R>,
) -> Result<credentials::DeleteOutcome, String> {
    super::window_authorization::require_dashboard(&window)?;
    let app = window.app_handle().clone();
    let account = provider_id.clone();
    let outcome = tauri::async_runtime::spawn_blocking(move || {
        app.state::<credentials::CredentialService>()
            .remove_retired(
                &app.state::<crate::storage::EchoStorage>(),
                &account,
                |update| emit_settings(&app, update),
            )
    })
    .await
    .map_err(|_| "Keychain delete failed.".to_string())??;
    // An unconfirmed deletion leaves the saved-key marker as it was.
    if outcome != credentials::DeleteOutcome::Unconfirmed {
        announce(window.app_handle(), "delete", &provider_id);
    }
    Ok(outcome)
}

/// The renderer learns only the search outcome; the key stays in Rust.
#[derive(Serialize)]
pub struct FoundCredential {
    outcome: credentials::FindOutcome,
}

#[tauri::command]
pub async fn find_provider_api_key<R: tauri::Runtime>(
    provider_id: String,
    window: WebviewWindow<R>,
) -> Result<FoundCredential, String> {
    super::window_authorization::require_dashboard(&window)?;
    let app = window.app_handle().clone();
    // The settings event refreshes presence; searches publish no credential notification.
    tauri::async_runtime::spawn_blocking(move || {
        let provider =
            ProviderId::try_from(provider_id.as_str()).map_err(|error| error.to_string())?;
        app.state::<credentials::CredentialService>().find(
            &app.state::<crate::storage::EchoStorage>(),
            provider,
            |update| emit_settings(&app, update),
        )
    })
    .await
    .map_err(|_| credentials::search_error())?
    .map(|outcome| FoundCredential { outcome })
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct CredentialsUpdated<'a> {
    action: &'static str,
    provider_id: &'a str,
}

/// Tells the windows that a key was saved or deleted. The settings it depends on are already
/// published.
fn announce<R: tauri::Runtime>(app: &AppHandle<R>, action: &'static str, provider_id: &str) {
    let change = CredentialsUpdated {
        action,
        provider_id,
    };
    let _ = app.emit("echo-credentials-updated", change);
}

/// Announces a change of a current key under its transcription model, or under the company's
/// name when it has none.
pub(super) fn announce_change<R: tauri::Runtime>(
    app: &AppHandle<R>,
    action: &'static str,
    provider: KeyProvider,
) {
    let model = ProviderId::ALL
        .into_iter()
        .find(|id| id.key_provider() == provider);
    announce(app, action, model.map_or("anthropic", ProviderId::as_str));
}

#[tauri::command]
pub async fn provider_api_key_presence<R: tauri::Runtime>(
    window: WebviewWindow<R>,
) -> Result<HashMap<String, bool>, String> {
    super::window_authorization::require_dashboard(&window)?;
    let settings = window
        .state::<crate::storage::EchoStorage>()
        .read_settings()
        .map_err(|_| "Provider settings are unavailable.".to_string())?
        .settings;
    Ok(window
        .state::<credentials::CredentialService>()
        .presence(&settings))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::window_authorization::WINDOW_NOT_AUTHORIZED;
    use crate::storage::test_support::{cleanup, initialized, test_database};

    // Keep: mock windows cross the real command, credential service and SQLite boundary.
    #[test]
    fn find_command_requires_the_dashboard_and_publishes_only_settings() {
        use crate::services::credentials::{
            tests::CountingStore, CredentialService, CredentialStore,
        };
        use std::sync::{Arc, Mutex};
        use tauri::Listener;
        let path = test_database("echo-credential-find-command");
        let provider = ProviderId::GroqWhisperTurbo;
        let store = CountingStore::default();
        store
            .write("app.echostt.desktop", provider, "synthetic-fixture")
            .unwrap();
        store.reset_calls();
        let app = tauri::test::mock_builder()
            .manage(CredentialService::new(store.clone()))
            .manage(initialized(&path))
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let events = Arc::new(Mutex::new(Vec::new()));
        for name in ["echo-settings-committed", "echo-credentials-updated"] {
            let events = Arc::clone(&events);
            app.listen(name, move |_| events.lock().unwrap().push(name));
        }
        let dashboard = tauri::WebviewWindowBuilder::new(&app, "dashboard", Default::default())
            .build()
            .unwrap();
        let overlay = tauri::WebviewWindowBuilder::new(&app, "overlay", Default::default())
            .build()
            .unwrap();
        let find = |window: &tauri::WebviewWindow<tauri::test::MockRuntime>, id: &str| {
            tauri::async_runtime::block_on(find_provider_api_key(id.into(), window.clone()))
                .map(|response| serde_json::to_value(response).unwrap())
        };
        assert_eq!(
            find(&overlay, provider.as_str()),
            Err(WINDOW_NOT_AUTHORIZED.into())
        );
        assert!(find(&dashboard, "retired-provider").is_err());
        assert!(store.calls().is_empty(), "denied search accessed the store");
        assert_eq!(
            find(&dashboard, provider.as_str()),
            Ok(serde_json::json!({ "outcome": "found" }))
        );
        assert_eq!(store.calls(), ["construct", "read"]);
        assert_eq!(*events.lock().unwrap(), ["echo-settings-committed"]);
        assert_eq!(
            find(&dashboard, provider.as_str()),
            Ok(serde_json::json!({ "outcome": "already_saved" }))
        );
        assert_eq!(
            find(&overlay, provider.as_str()),
            Err(WINDOW_NOT_AUTHORIZED.into())
        );
        assert_eq!(store.calls(), ["construct", "read"]);
        assert_eq!(*events.lock().unwrap(), ["echo-settings-committed"]);
        drop(dashboard);
        drop(overlay);
        drop(app);
        cleanup(&path);
    }

    // Keep: mock windows cross the real command, credential service and SQLite boundary. Only the
    // dashboard may delete a retired key, and nothing else may be done with one.
    #[test]
    fn retired_accounts_accept_only_a_dashboard_deletion() {
        use crate::providers::retired;
        use crate::services::credentials::{tests::CountingStore, AccountStore, CredentialService};
        use std::sync::{Arc, Mutex};
        use tauri::Listener;
        let path = test_database("echo-credential-retired-command");
        let store = CountingStore::default();
        let storage = initialized(&path);
        for account in retired::ACCOUNTS {
            store
                .write_item("app.echostt.desktop", account, "synthetic-retired")
                .unwrap();
            storage.set_provider_key_saved(account, true).unwrap();
        }
        store.reset_calls();
        let app = tauri::test::mock_builder()
            .manage(CredentialService::new(store.clone()))
            .manage(storage)
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let events = Arc::new(Mutex::new(Vec::new()));
        for name in ["echo-settings-committed", "echo-credentials-updated"] {
            let events = Arc::clone(&events);
            app.listen(name, move |_| events.lock().unwrap().push(name));
        }
        let window = |label| {
            tauri::WebviewWindowBuilder::new(&app, label, Default::default())
                .build()
                .unwrap()
        };
        let (dashboard, overlay) = (window("dashboard"), window("overlay"));
        let delete = |window: &tauri::WebviewWindow<tauri::test::MockRuntime>, id: &str| {
            tauri::async_runtime::block_on(delete_provider_api_key(id.into(), window.clone()))
                .map(|outcome| serde_json::to_value(outcome).unwrap())
        };
        for account in retired::ACCOUNTS {
            assert_eq!(delete(&overlay, account), Err(WINDOW_NOT_AUTHORIZED.into()));
            let found = tauri::async_runtime::block_on(find_provider_api_key(
                account.into(),
                dashboard.clone(),
            ));
            assert!(found.is_err());
        }
        assert!(delete(&dashboard, retired::SCRIBE_V2).is_err());
        assert!(store.calls().is_empty());
        assert!(events.lock().unwrap().is_empty());

        for outcome in ["deleted", "not_found"] {
            assert_eq!(
                delete(&dashboard, "xai-stt"),
                Ok(serde_json::json!(outcome))
            );
        }
        assert_eq!(store.calls(), ["construct", "delete"]);
        assert_eq!(
            *events.lock().unwrap(),
            [
                "echo-settings-committed",
                "echo-credentials-updated",
                "echo-credentials-updated"
            ]
        );
        events.lock().unwrap().clear();
        store.answer_deletions_unconfirmed();
        assert_eq!(
            delete(&dashboard, "mistral-voxtral-3"),
            Ok(serde_json::json!("unconfirmed"))
        );
        assert!(events.lock().unwrap().is_empty());
        let settings = app
            .state::<crate::storage::EchoStorage>()
            .read_settings()
            .unwrap()
            .settings;
        assert_eq!(settings.provider_key_saved.get("xai-stt"), None);
        assert!(settings.provider_key_saved["mistral-voxtral-3"]);
        drop((dashboard, overlay));
        drop(app);
        cleanup(&path);
    }

    // Keep: until a replacement commits, the removed model is still the user's choice, so its key
    // stays. A key no destination uses may go, also while Local holds the removed ID.
    #[test]
    fn a_selected_retired_key_is_deleted_only_after_its_replacement_commits() {
        use crate::providers::retired;
        use crate::services::credentials::{tests::CountingStore, AccountStore, CredentialService};
        use crate::storage::EchoStorage;
        use std::sync::{Arc, Mutex};
        use tauri::Listener;
        const SERVICE: &str = "app.echostt.desktop";
        for [selected, unused] in [
            retired::ACCOUNTS,
            [retired::ACCOUNTS[1], retired::ACCOUNTS[0]],
        ] {
            for replacement in [
                serde_json::json!({"providerId": "deepgram-nova-3"}),
                serde_json::json!({"transcriptionSource": "local"}),
            ] {
                let path = test_database("echo-credential-retired-selected");
                let store = CountingStore::default();
                let storage = initialized(&path);
                for account in retired::ACCOUNTS {
                    store
                        .write_item(SERVICE, account, "synthetic-retired")
                        .unwrap();
                    storage.set_provider_key_saved(account, true).unwrap();
                }
                let connection = rusqlite::Connection::open(&path).unwrap();
                connection
                    .execute(
                        "UPDATE settings SET value_json=json_set(value_json,'$.providerId',?1,
                         '$.providerKeyStatuses',json_object(?1,'valid'))",
                        [selected],
                    )
                    .unwrap();
                let row = || -> (u64, String) {
                    connection
                        .query_row("SELECT revision,value_json FROM settings", [], |row| {
                            Ok((row.get(0)?, row.get(1)?))
                        })
                        .unwrap()
                };
                store.reset_calls();
                let app = tauri::test::mock_builder()
                    .manage(CredentialService::new(store.clone()))
                    .manage(storage)
                    .build(tauri::test::mock_context(tauri::test::noop_assets()))
                    .unwrap();
                let events = Arc::new(Mutex::new(0));
                for name in ["echo-settings-committed", "echo-credentials-updated"] {
                    let events = Arc::clone(&events);
                    app.listen(name, move |_| *events.lock().unwrap() += 1);
                }
                let dashboard =
                    tauri::WebviewWindowBuilder::new(&app, "dashboard", Default::default())
                        .build()
                        .unwrap();
                let delete = |id: &str| {
                    tauri::async_runtime::block_on(delete_provider_api_key(
                        id.into(),
                        dashboard.clone(),
                    ))
                };

                let original = row();
                assert!(
                    delete(selected).is_err(),
                    "{selected}: deletion was accepted"
                );
                assert!(
                    store.calls().is_empty(),
                    "{selected}: refusal used the store"
                );
                assert_eq!(row(), original);
                assert_eq!(*events.lock().unwrap(), 0);

                // The other removed model's key is not in use.
                let deleted = credentials::DeleteOutcome::Deleted;
                assert_eq!(delete(unused), Ok(deleted));

                let storage = app.state::<EchoStorage>();
                let revision = storage.read_settings().unwrap().revision;
                let patch = serde_json::from_value(replacement).unwrap();
                storage.update_settings(revision, patch).unwrap();
                assert_eq!(delete(selected), Ok(deleted));
                assert_eq!(
                    store.calls(),
                    ["construct", "delete", "construct", "delete"]
                );
                let settings = storage.read_settings().unwrap().settings;
                for account in retired::ACCOUNTS {
                    assert_eq!(settings.provider_key_saved.get(account), None);
                }
                drop(dashboard);
                drop(app);
                drop(connection);
                cleanup(&path);
            }
        }
    }

    #[test]
    fn find_responses_serialize_only_their_outcome() {
        use crate::services::credentials::FindOutcome;
        for (outcome, name) in [
            (FindOutcome::Found, "found"),
            (FindOutcome::NotFound, "not_found"),
            (FindOutcome::Invalid, "invalid"),
            (FindOutcome::Unavailable, "unavailable"),
            (FindOutcome::AlreadySaved, "already_saved"),
            (FindOutcome::SaveFailed, "save_failed"),
        ] {
            let response = serde_json::to_value(FoundCredential { outcome }).unwrap();
            assert_eq!(response, serde_json::json!({ "outcome": name }));
            assert_eq!(response.as_object().unwrap().len(), 1);
        }
    }
}
