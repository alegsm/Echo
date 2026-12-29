//! The dashboard's key editor. Authorize before decoding. Never return a parser or backend error
//! to the webview.
use super::credentials::announce_change;
use super::window_authorization::require_dashboard;
use crate::providers::keys::{GroqSlot, KeyProvider};
use crate::services::{
    credentials::{
        polish::{Action, Job, Snapshot},
        validate_api_key, CredentialService,
    },
    local_engine::Supervisor,
    local_models::LocalModels,
    polish::{HostedModel, Polish},
};
use crate::storage::EchoStorage;
use serde::de::DeserializeOwned;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;
use tauri::{
    ipc::{InvokeBody, Request},
    AppHandle, Manager, Runtime, WebviewWindow,
};

enum Command {
    Get,
    Inspect,
    Save,
    Remove,
    Cancel,
    Compare,
    Choose,
    Check,
}
enum Intent {
    Get,
    Cancel(String),
    Start(KeyProvider, String, Action),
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
    let provider = || known::<KeyProvider>(field("provider")?);
    let generation = || uuid("generation");
    Ok(match (command, data.len()) {
        (Command::Get, 0) => Intent::Get,
        (Command::Cancel, 1) => Intent::Cancel(uuid("operationId")?),
        (Command::Inspect, 2) => Intent::Start(provider()?, generation()?, Action::Inspect),
        (Command::Save, 4) => {
            let key = validate_api_key(field("apiKey")?)
                .map_err(|_| "invalid_request")?
                .to_owned();
            let action = match field("intent")? {
                "create" => Action::Create(key),
                "replace" => Action::Replace(key),
                _ => return Err("invalid_request".into()),
            };
            Intent::Start(provider()?, generation()?, action)
        }
        (Command::Remove, 2) => Intent::Start(provider()?, generation()?, Action::Delete),
        (Command::Compare, 1) => Intent::Start(KeyProvider::Groq, generation()?, Action::Compare),
        (Command::Choose, 2) => {
            let item = known::<GroqSlot>(field("item")?)?;
            Intent::Start(KeyProvider::Groq, generation()?, Action::Choose(item))
        }
        (Command::Check, 3) => {
            let model = known::<HostedModel>(field("modelId")?)?;
            let provider = provider()?;
            if model.provider() != provider {
                return Err("invalid_request".into());
            }
            Intent::Start(provider, generation()?, Action::Check(model))
        }
        _ => return Err("invalid_request".into()),
    })
}

fn known<T: DeserializeOwned>(name: &str) -> Result<T, &'static str> {
    serde_json::from_value(name.into()).map_err(|_| "invalid_request")
}

/// The snapshot with the saved markers and the Groq choice, read from settings alone. If they
/// cannot be read, the dashboard is told so instead of being shown a guess.
pub(crate) fn describe<R: Runtime>(app: &AppHandle<R>, snapshot: Snapshot) -> Snapshot {
    let storage = app.try_state::<EchoStorage>();
    match storage.map(|storage| storage.read_settings()) {
        Some(Ok(current)) => snapshot.describe(&current.settings),
        _ => snapshot,
    }
}

async fn execute<R: Runtime>(window: WebviewWindow<R>, intent: Intent) -> Result<Snapshot, String> {
    let app = window.app_handle().clone();
    let authority = &window.state::<CredentialService>().inner().polish;
    let snapshot = match intent {
        Intent::Get => authority.snapshot()?,
        Intent::Cancel(id) => authority.cancel(&id)?,
        Intent::Start(provider, generation, action) => {
            let gate = window.state::<Arc<LocalModels>>().engine.clone();
            let change = match &action {
                Action::Create(_) | Action::Replace(_) => Some("set"),
                Action::Delete => Some("delete"),
                _ => None,
            };
            let model = match &action {
                Action::Check(model) => Some(*model),
                _ => None,
            };
            let job = authority.begin(&gate, provider, &generation, action)?;
            let finished = match model {
                Some(model) => check(&app, gate, job, model).await?,
                None => run(&app, gate, job).await?,
            };
            if let Some(action) = change.filter(|_| finished.succeeded()) {
                announce_change(&app, action, provider);
            }
            finished
        }
    };
    Ok(describe(&app, snapshot))
}

async fn run<R: Runtime>(
    app: &AppHandle<R>,
    gate: Arc<Supervisor>,
    job: Job,
) -> Result<Snapshot, String> {
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        app.state::<CredentialService>().run_polish(
            &app.state::<EchoStorage>(),
            &gate,
            job,
            |update| super::storage::events::emit_settings(&app, update),
        )
    })
    .await
    .map_err(|_| "io_failed")?
    .map_err(Into::into)
}

/// One correction key check: read the key, send one fixed sentence, keep the answer for this
/// session.
async fn check<R: Runtime>(
    app: &AppHandle<R>,
    gate: Arc<Supervisor>,
    job: Job,
    model: HostedModel,
) -> Result<Snapshot, String> {
    let credentials = app.state::<CredentialService>();
    let reading = app.clone();
    let (job, key) = tauri::async_runtime::spawn_blocking(move || {
        let read = || {
            reading.state::<CredentialService>().key_to_check(
                &reading.state::<EchoStorage>(),
                &job,
                |update| super::storage::events::emit_settings(&reading, update),
            )
        };
        // The job must reach `finish_check` even then, or no key operation could start again.
        let key = catch_unwind(AssertUnwindSafe(read)).unwrap_or(Err("io_failed"));
        (job, key)
    })
    .await
    .map_err(|_| "io_failed")?;
    let checked = match key {
        Ok(key) => {
            let answer = app.state::<Polish>().check_key(model, &key).await;
            answer.map(|allowed| (key, allowed))
        }
        Err(error) => Err(error),
    };
    credentials
        .finish_check(&gate, job, checked)
        .map_err(Into::into)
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
    get_provider_credentials => Get,
    inspect_provider_credential => Inspect,
    save_provider_credential => Save,
    remove_provider_credential => Remove,
    cancel_provider_credential => Cancel,
    compare_groq_keys => Compare,
    choose_groq_key => Choose,
    probe_correction_model => Check,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::keys::KeyAddress;
    use crate::services::credentials::{
        polish::fixture_saved,
        tests::{CountingStore, ITEM_SERVICES},
        AccountStore,
    };
    use crate::services::polish::{preview, Action::Read, Dispatch, Instructions, Language};
    use crate::storage::test_support::initialized;
    use serde_json::{json, Value};
    use std::sync::Mutex;
    use tauri::{
        ipc::CallbackFn,
        test::{get_ipc_response, mock_builder, MockRuntime, INVOKE_KEY},
        webview::InvokeRequest,
        Listener,
    };

    const GET: &str = "get_provider_credentials";
    const INSPECT: &str = "inspect_provider_credential";
    const SAVE: &str = "save_provider_credential";
    const REMOVE: &str = "remove_provider_credential";
    const CANCEL: &str = "cancel_provider_credential";
    const COMPARE: &str = "compare_groq_keys";
    const CHOOSE: &str = "choose_groq_key";
    const CHECK: &str = "probe_correction_model";

    /// The address, body and headers of each request, in order.
    type Sent = Arc<Mutex<Vec<(String, Value, reqwest::header::HeaderMap)>>>;

    /// The real commands, permissions, settings and services over a store in memory.
    struct Desktop {
        app: tauri::App<MockRuntime>,
        store: CountingStore,
        /// Every credential snapshot, settings commit and key notice, in order.
        events: Arc<Mutex<Vec<(&'static str, Value)>>>,
        dir: tempfile::TempDir,
    }

    impl Desktop {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let store = CountingStore::default();
            let models = Arc::new(LocalModels::new(dir.path().into()));
            let service = CredentialService::new(store.clone());
            let polish = Polish::new(dir.path().into(), models.engine.clone(), |_| {});
            service.polish.bind(&polish);
            let events = Arc::new(Mutex::new(Vec::new()));
            let sink = events.clone();
            service.polish.observe(move |snapshot| {
                sink.lock().unwrap().push(("snapshot", json!(snapshot)));
            });
            let app = mock_builder()
                .manage(service)
                .manage(polish)
                .manage(initialized(&dir.path().join("db")))
                .manage(models)
                .invoke_handler(tauri::generate_handler![
                    get_provider_credentials,
                    inspect_provider_credential,
                    save_provider_credential,
                    remove_provider_credential,
                    cancel_provider_credential,
                    compare_groq_keys,
                    choose_groq_key,
                    probe_correction_model
                ])
                .build(tauri::generate_context!(test = true))
                .unwrap();
            for name in ["echo-settings-committed", "echo-credentials-updated"] {
                let sink = events.clone();
                app.listen(name, move |event| {
                    let payload = serde_json::from_str(event.payload()).unwrap();
                    sink.lock().unwrap().push((name, payload));
                });
            }
            Self {
                app,
                store,
                events,
                dir,
            }
        }

        fn window(&self, label: &str) -> WebviewWindow<MockRuntime> {
            WebviewWindow::builder(&self.app, label, Default::default())
                .build()
                .unwrap()
        }

        fn settings(&self) -> crate::storage::SettingsEnvelope {
            self.app.state::<EchoStorage>().read_settings().unwrap()
        }

        fn put(&self, address: KeyAddress, key: &str) {
            let service = ITEM_SERVICES[usize::from(address.is_correction_item())];
            self.store
                .write_item(service, address.account(), key)
                .unwrap();
        }

        /// Answers every correction request with `status` and keeps what was sent.
        fn answer(&self, status: u16) -> Sent {
            self.answer_each(vec![status])
        }

        /// Answers the first request with the first status. The last status answers every later one.
        fn answer_each(&self, statuses: Vec<u16>) -> Sent {
            let sent = Sent::default();
            let log = sent.clone();
            let send = move |request: reqwest::Request| {
                let body = request.body().unwrap().as_bytes().unwrap();
                let body = serde_json::from_slice(body).unwrap();
                let mut log = log.lock().unwrap();
                let status = statuses[log.len().min(statuses.len() - 1)];
                log.push((request.url().to_string(), body, request.headers().clone()));
                let status = reqwest::StatusCode::from_u16(status).unwrap();
                let pending = async move { Ok((status, vec!["private-reply".into()])) };
                Box::pin(pending) as std::pin::Pin<Box<_>>
            };
            self.app.state::<Polish>().mock_transport(Arc::new(send));
            sent
        }

        /// The correction permission that Settings shows.
        fn permission(&self) -> Value {
            let status = self.app.state::<Polish>().request(Read, "").unwrap();
            json!(status)["hosted"].clone()
        }
    }

    fn invoke(
        window: &WebviewWindow<MockRuntime>,
        cmd: &str,
        body: InvokeBody,
    ) -> Result<Value, Value> {
        let url = if cfg!(windows) {
            "http://tauri.localhost"
        } else {
            "tauri://localhost"
        };
        let request = InvokeRequest {
            cmd: cmd.into(),
            callback: CallbackFn(0),
            error: CallbackFn(1),
            url: url.parse().unwrap(),
            body,
            headers: Default::default(),
            invoke_key: INVOKE_KEY.into(),
        };
        get_ipc_response(window, request).map(|b| b.deserialize::<Value>().unwrap())
    }

    fn call(window: &WebviewWindow<MockRuntime>, cmd: &str, body: Value) -> Result<Value, Value> {
        invoke(window, cmd, InvokeBody::Json(body))
    }

    fn row<'a>(snapshot: &'a Value, provider: &str) -> &'a Value {
        let mut rows = snapshot["entries"].as_array().unwrap().iter();
        rows.find(|row| row["provider"] == provider).unwrap()
    }

    /// Inspects the key the way a card does, from the state on screen.
    fn inspect(window: &WebviewWindow<MockRuntime>, provider: &str) -> Value {
        let current = call(window, GET, json!({})).unwrap();
        let generation = &row(&current, provider)["generation"];
        let body = json!({"provider": provider, "generation": generation});
        call(window, INSPECT, body).unwrap()
    }

    #[test]
    fn polish_credentials_ipc_enforces_compiled_acl_exact_intent_and_safe_snapshots() {
        let desktop = Desktop::new();
        let store = &desktop.store;
        desktop.put(KeyAddress::Anthropic, "private-sentinel-anthropic");
        store.reset_calls();
        for label in ["overlay", "dashboard"] {
            let window = desktop.window(label);
            for raw in [true, false] {
                for (command, cmd) in [
                    (Command::Get, GET),
                    (Command::Inspect, INSPECT),
                    (Command::Save, SAVE),
                    (Command::Remove, REMOVE),
                    (Command::Cancel, CANCEL),
                    (Command::Compare, COMPARE),
                    (Command::Choose, CHOOSE),
                    (Command::Check, CHECK),
                ] {
                    let body = match raw {
                        true => InvokeBody::Raw(vec![]),
                        false => InvokeBody::Json(json!({"unknown":"private-sentinel"})),
                    };
                    if label == "overlay" {
                        // The command checks the window itself, behind the compiled permission.
                        assert_eq!(
                            decode(&window, command, &body).err().unwrap(),
                            "window_not_authorized",
                            "{cmd}"
                        );
                        assert!(invoke(&window, cmd, body)
                            .unwrap_err()
                            .to_string()
                            .contains("not allowed"));
                    } else {
                        assert_eq!(invoke(&window, cmd, body), Err(json!("invalid_request")));
                    }
                }
            }
            if label == "overlay" {
                continue;
            }
            let call = |cmd: &str, body: Value| call(&window, cmd, body);
            let first = call(GET, json!({})).unwrap();
            assert_eq!(first, call(GET, json!({})).unwrap());
            assert_eq!(first["groqItem"], Value::Null);
            for entry in first["entries"].as_array().unwrap() {
                assert_eq!(entry["saved"], false);
            }
            let g = row(&first, "groq")["generation"].clone();
            let key = "private-sentinel";
            let create = json!({"provider":"groq","generation":g,"intent":"create","apiKey":key});
            let check = json!({"provider":"groq","modelId":"gpt","generation":g});
            let altered = |body: &Value, field: &str, value: Value| {
                let mut body = body.clone();
                body[field] = value;
                body
            };
            for (cmd, body) in [
                (INSPECT, json!({"provider":"mistral","generation":g})),
                (INSPECT, json!({"provider":"polish-groq","generation":g})),
                (
                    INSPECT,
                    json!({"provider":"groq","generation":g,"source":"dedicated"}),
                ),
                (
                    INSPECT,
                    json!({"provider":"groq","generation":g,"account":"polish-groq"}),
                ),
                (
                    INSPECT,
                    json!({"provider":"groq","generation":"AAAAAAAA-AAAA-4AAA-8AAA-AAAAAAAAAAAA"}),
                ),
                (
                    CANCEL,
                    json!({"operationId":"00000000-0000-0000-0000-000000000000"}),
                ),
                (
                    REMOVE,
                    json!({"provider":"groq","generation":g,"intent":"delete"}),
                ),
                (
                    REMOVE,
                    json!({"provider":"groq-whisper-turbo","generation":g}),
                ),
                (SAVE, altered(&create, "apiKey", json!("  "))),
                (SAVE, altered(&create, "apiKey", json!("é".repeat(2049)))),
                (SAVE, altered(&create, "source", json!("transcription"))),
                (SAVE, altered(&create, "intent", json!("save"))),
                (COMPARE, json!({"provider":"groq","generation":g})),
                (CHOOSE, json!({"generation":g,"item":"polish-groq"})),
                (CHOOSE, json!({"generation":g,"item":"speech","apiKey":key})),
                (CHECK, altered(&check, "modelId", json!("haiku"))),
                (CHECK, altered(&check, "provider", json!("anthropic"))),
                (CHECK, altered(&check, "modelId", json!("qwen"))),
                (CHECK, altered(&check, "modelId", json!("luna"))),
                (CHECK, altered(&check, "provider", json!("openai"))),
                (CHECK, altered(&check, "endpoint", json!("foreign"))),
                (CHECK, altered(&check, "text", json!("foreign"))),
            ] {
                assert_eq!(
                    call(cmd, body.clone()),
                    Err(json!("invalid_request")),
                    "{cmd} {body}"
                );
            }
            // Nothing was inspected or compared, so there is nothing to change or choose.
            let choice = json!({"generation":g,"item":"speech"});
            for (cmd, body) in [(SAVE, &create), (CHOOSE, &choice)] {
                assert_eq!(call(cmd, body.clone()), Err(json!("stale_generation")));
            }
            assert_eq!(
                call(REMOVE, json!({"provider":"groq","generation":g})),
                Err(json!("stale_generation"))
            );
            assert!(store.calls().is_empty());

            let missing = inspect(&window, "groq");
            assert_eq!(row(&missing, "groq")["presence"], "missing");
            let mut create = create;
            create["generation"] = row(&missing, "groq")["generation"].clone();
            create["apiKey"] = json!(format!(" {key} "));
            let saved = call(SAVE, create.clone()).unwrap();
            assert_eq!(row(&saved, "groq")["saved"], true);
            assert_eq!(
                call(SAVE, create),
                Err(json!("stale_generation")),
                "replayed"
            );
            assert_eq!(saved, call(GET, json!({})).unwrap());
            store.deny_reads(true);
            assert_eq!(inspect(&window, "groq")["errorCode"], "io_failed");
            store.deny_reads(false);

            let g = |snapshot: &Value| row(snapshot, "groq")["generation"].clone();
            let current = call(GET, json!({})).unwrap();
            let compared = call(COMPARE, json!({"generation":g(&current)})).unwrap();
            assert_eq!(compared["comparison"]["outcome"], "speech");
            let choice = json!({"generation":compared["comparison"]["generation"],"item":"speech"});
            let chosen = call(CHOOSE, choice.clone()).unwrap();
            assert_eq!(chosen["groqItem"], "speech");
            assert_eq!(chosen["comparison"], Value::Null);
            assert_eq!(
                call(CHOOSE, choice),
                Err(json!("stale_generation")),
                "replayed"
            );

            let inspected = inspect(&window, "groq");
            let removed = call(
                REMOVE,
                json!({"provider":"groq","generation":g(&inspected)}),
            )
            .unwrap();
            assert_eq!(removed, call(GET, json!({})).unwrap());
            assert_eq!(row(&removed, "groq")["saved"], false);
            assert_eq!(
                row(&inspect(&window, "anthropic"), "anthropic")["saved"],
                true
            );

            let events = desktop.events.lock().unwrap();
            let snapshots: Vec<_> = events
                .iter()
                .filter(|(name, _)| *name == "snapshot")
                .collect();
            assert!(snapshots
                .windows(2)
                .all(|pair| pair[0].1["sequence"].as_u64() < pair[1].1["sequence"].as_u64()));
            for (_, event) in &snapshots {
                assert_eq!(event.as_object().unwrap().len(), 6);
                for row in event["entries"].as_array().unwrap() {
                    let mut fields: Vec<_> = row.as_object().unwrap().keys().collect();
                    fields.sort();
                    assert_eq!(
                        fields,
                        ["access", "generation", "presence", "provider", "saved"]
                    );
                }
            }
            for (_, event) in events.iter() {
                assert!(!event.to_string().contains(key));
                assert!(!event.to_string().contains("private OS detail"));
            }
        }
    }

    // Keep: the dashboard learns what is saved before it learns that a change succeeded, and an
    // unproved change is never announced as done.
    #[test]
    fn shared_changes_publish_settings_before_success_and_withhold_failed_metadata() {
        for (provider, notice, address) in [
            ("groq", "groq-whisper-turbo", KeyAddress::GroqSpeech),
            ("elevenlabs", "elevenlabs-scribe-v3", KeyAddress::ElevenLabs),
            ("anthropic", "anthropic", KeyAddress::Anthropic),
        ] {
            for change in [
                "create",
                "replace",
                "remove",
                "unconfirmed",
                "metadata",
                "denied",
            ] {
                let case = format!("{provider} {change}");
                let desktop = Desktop::new();
                let window = desktop.window("dashboard");
                if change != "create" {
                    desktop.put(address, "synthetic-1");
                }
                let inspected = inspect(&window, provider);
                let generation = row(&inspected, provider)["generation"].clone();
                match change {
                    "unconfirmed" => desktop.store.answer_deletions_unconfirmed(),
                    "metadata" => {
                        rusqlite::Connection::open(desktop.dir.path().join("db"))
                            .unwrap()
                            .execute_batch("CREATE TRIGGER reject_metadata BEFORE UPDATE ON settings BEGIN SELECT RAISE(FAIL,'private database detail'); END;")
                            .unwrap();
                    }
                    "denied" => desktop.store.deny_reads(true),
                    _ => {}
                }
                desktop.events.lock().unwrap().clear();
                let body = json!({"provider":provider,"generation":generation});
                let done = if matches!(change, "create" | "replace") {
                    let mut body = body;
                    body["intent"] = json!(change);
                    body["apiKey"] = json!("synthetic-2");
                    call(&window, SAVE, body)
                } else {
                    call(&window, REMOVE, body)
                }
                .unwrap();
                let succeeded = matches!(change, "create" | "replace" | "remove");
                assert_eq!(done["errorCode"].is_null(), succeeded, "{case}");
                if matches!(change, "unconfirmed" | "metadata") {
                    assert_eq!(done["errorCode"], "unconfirmed", "{case}");
                }
                let gone = matches!(change, "remove");
                assert_eq!(row(&done, provider)["saved"], !gone, "{case}");
                let events = desktop.events.lock().unwrap();
                let order: Vec<_> = events
                    .iter()
                    .filter(|(name, event)| *name != "snapshot" || event["operation"].is_null())
                    .map(|(name, _)| *name)
                    .collect();
                let mut expected = vec!["snapshot"];
                if succeeded {
                    // Replacing an unchecked key changes nothing the settings say about it.
                    if change != "replace" {
                        expected.insert(0, "echo-settings-committed");
                    }
                    expected.push("echo-credentials-updated");
                    let action = if gone { "delete" } else { "set" };
                    assert_eq!(
                        events.last().unwrap().1,
                        json!({"action": action, "providerId": notice})
                    );
                }
                assert_eq!(order, expected, "{case}");
            }
        }
    }

    // Keep: a correction check may cost money, so only a press sends one, it sends one, and what
    // it sends is fixed. It is not permission to correct anything.
    #[test]
    fn a_correction_check_sends_one_fixed_sentence_per_press_and_turns_nothing_on() {
        const GROQ: &str = "https://api.groq.com/openai/v1/chat/completions";
        const ANTHROPIC: &str = "https://api.anthropic.com/v1/messages";
        const OPENAI: &str = "https://api.openai.com/v1/responses";
        let schema = json!({
            "type":"object", "properties":{"dictation":{"type":"string"}},
            "required":["dictation"], "additionalProperties":false
        });
        let mut rows = 0;
        for (provider, model, wire, url, address) in [
            (
                "groq",
                "gpt",
                "openai/gpt-oss-20b",
                GROQ,
                KeyAddress::GroqSpeech,
            ),
            (
                "groq",
                "gpt",
                "openai/gpt-oss-20b",
                GROQ,
                KeyAddress::GroqLegacy,
            ),
            (
                "anthropic",
                "haiku",
                "claude-haiku-5-5",
                ANTHROPIC,
                KeyAddress::Anthropic,
            ),
            ("openai", "luna", "gpt-6-luna", OPENAI, KeyAddress::OpenAi),
        ] {
            // Only Anthropic documents a 402, for a billing problem.
            let unpaid = match model {
                "haiku" => "check_limited",
                _ => "check_failed",
            };
            // Groq refuses a model with 403, so its 404 says nothing about the key.
            let missing = match model {
                "gpt" => (404, "unchecked", json!("check_failed")),
                _ => (404, "denied", Value::Null),
            };
            for (status, access, error) in [
                (200, "confirmed", Value::Null),
                (401, "denied", Value::Null),
                (403, "denied", Value::Null),
                missing,
                (400, "unchecked", json!("check_failed")),
                (402, "unchecked", json!(unpaid)),
                (429, "unchecked", json!("check_limited")),
                (500, "unchecked", json!("check_failed")),
            ] {
                let desktop = Desktop::new();
                let sent = desktop.answer(status);
                let window = desktop.window("dashboard");
                let app = &desktop.app;
                let engine = app.state::<Arc<LocalModels>>().engine.clone();
                let service = app.state::<CredentialService>();
                let polish = app.state::<Polish>();
                fixture_saved(&service, &app.state::<EchoStorage>(), &engine, address);
                inspect(&window, provider);
                let current = call(&window, GET, json!({})).unwrap();
                assert!(
                    sent.lock().unwrap().is_empty(),
                    "saving or looking sent a request"
                );
                let before = desktop.settings();
                desktop.store.reset_calls();
                let generation = row(&current, provider)["generation"].clone();
                let body = json!({"provider":provider,"modelId":model,"generation":generation});
                let checked = call(&window, CHECK, body).unwrap();

                assert_eq!(checked["errorCode"], error, "{status}");
                assert_eq!(row(&checked, provider)["access"], access, "{status}");
                assert_eq!(desktop.store.read_accounts(), [address.account()]);
                {
                    let sent = sent.lock().unwrap();
                    assert_eq!(sent.len(), 1, "{status} was sent again");
                    assert_eq!(
                        (sent[0].0.as_str(), &sent[0].1["model"]),
                        (url, &json!(wire))
                    );
                    let text = json!({"dictation":"This is a test."}).to_string();
                    if model == "luna" {
                        assert_eq!(sent[0].1["input"], json!(text));
                        let format = &sent[0].1["text"]["format"];
                        assert_eq!(
                            (&format["type"], &format["strict"]),
                            (&json!("json_schema"), &json!(true))
                        );
                        assert_eq!(format["schema"]["required"], json!(["dictation"]));
                    } else {
                        let messages = sent[0].1["messages"].as_array().unwrap();
                        assert_eq!(messages.last().unwrap()["content"], json!(text));
                    }
                    let whole = sent[0].1.to_string();
                    assert!(whole.contains("Language: English."));
                    // A check with another shape than a correction would prove nothing about it.
                    let system = preview(model, Language::English, Instructions::Low).unwrap();
                    let system = &json!(system)["system"];
                    let user = json!({"role":"user","content":text});
                    let key = format!("fixture-{}", address.account());
                    let bearer = ("authorization", format!("Bearer {key}"));
                    let kind = ("content-type", "application/json".to_owned());
                    let (body, headers) = match model {
                        "gpt" => (
                            json!({
                                "model":wire, "stream":false, "max_completion_tokens":512,
                                "messages":[{"role":"system","content":system},user],
                                "reasoning_effort":"low", "include_reasoning":false,
                                "response_format":{"type":"json_schema","json_schema":{
                                    "name":"dictation", "strict":true, "schema":schema
                                }}
                            }),
                            vec![bearer, kind],
                        ),
                        "haiku" => (
                            json!({
                                "model":wire, "stream":false, "max_tokens":256,
                                "system":system, "messages":[user],
                                "thinking":{"type":"disabled"},
                                "output_config":{"effort":"low","format":{
                                    "type":"json_schema", "schema":schema
                                }}
                            }),
                            vec![
                                ("anthropic-version", "2026-10-21".to_owned()),
                                kind,
                                ("x-api-key", key),
                            ],
                        ),
                        _ => (
                            json!({
                                "model":wire, "stream":false, "max_output_tokens":144,
                                "instructions":system, "input":text,
                                "reasoning":{"effort":"none"}, "store":false,
                                "service_tier":"default",
                                "text":{"format":{
                                    "type":"json_schema", "name":"dictation", "strict":true,
                                    "schema":schema
                                }}
                            }),
                            vec![bearer, kind],
                        ),
                    };
                    assert!(sent[0].1 == body, "{model} body");
                    let mut found: Vec<_> = sent[0]
                        .2
                        .iter()
                        .map(|(name, value)| (name.as_str(), value.to_str().unwrap().to_owned()))
                        .collect();
                    found.sort();
                    assert!(found == headers, "{model} headers");
                }
                assert!(polish.ready().is_none());
                let status_now = json!(polish.request(crate::services::polish::Action::Read, ""));
                assert!(status_now["Ok"]["hosted"].is_null());
                // The answer is about correction. Transcription and SQLite keep what they had.
                assert_eq!(desktop.settings(), before);
                assert!(!checked.to_string().contains("private"));
                assert!(!checked.to_string().contains("fixture-"));
                rows += 1;
            }
        }
        // Three models, one of them with either Groq key, and eight answers.
        assert_eq!(rows, 32);
    }

    // Keep: a rate limit or an empty account says nothing about the key, so the last answer stands.
    // The same holds for a 402 and for a 404 from Groq.
    #[test]
    fn a_limited_correction_check_keeps_the_last_answer_and_the_speech_status() {
        let mut rows = 0;
        for (provider, model, address, unpaid) in [
            ("groq", "gpt", KeyAddress::GroqSpeech, "check_failed"),
            ("anthropic", "haiku", KeyAddress::Anthropic, "check_limited"),
            ("openai", "luna", KeyAddress::OpenAi, "check_failed"),
        ] {
            let groq = provider == "groq";
            let missing = if groq { "unchecked" } else { "denied" };
            let after_limit = [(200, "confirmed"), (401, "denied"), (404, missing)];
            let after_404 = [(200, "confirmed"), (401, "denied")];
            let after_404 = after_404.into_iter().filter(|_| groq);
            for (status, access, next, error) in after_limit
                .map(|(status, access)| (status, access, 429, "check_limited"))
                .into_iter()
                .chain(after_limit.map(|(status, access)| (status, access, 402, unpaid)))
                .chain(after_404.map(|(status, access)| (status, access, 404, "check_failed")))
            {
                let case = format!("{model}, {next} after {status}");
                let desktop = Desktop::new();
                let sent = desktop.answer_each(vec![status, next]);
                let window = desktop.window("dashboard");
                let app = &desktop.app;
                let engine = app.state::<Arc<LocalModels>>().engine.clone();
                let service = app.state::<CredentialService>();
                fixture_saved(&service, &app.state::<EchoStorage>(), &engine, address);
                let before = desktop.settings();
                let press = || {
                    let current = call(&window, GET, json!({})).unwrap();
                    let generation = &row(&current, provider)["generation"];
                    let body = json!({"provider":provider,"modelId":model,"generation":generation});
                    call(&window, CHECK, body).unwrap()
                };
                assert_eq!(row(&press(), provider)["access"], access, "{case}");
                let checked = press();
                assert_eq!(checked["errorCode"], error, "{case}");
                assert_eq!(row(&checked, provider)["access"], access, "{case}");
                assert_eq!(sent.lock().unwrap().len(), 2, "{case} was sent again");
                assert_eq!(desktop.settings(), before, "{case}");
                assert!(app.state::<Polish>().ready().is_none());
                assert!(!checked.to_string().contains("private"));
                rows += 1;
            }
        }
        assert_eq!(rows, 3 * 3 * 2 + 2);
    }

    const CORRECTIONS: [(&str, HostedModel, KeyAddress); 3] = [
        ("groq", HostedModel::Gpt, KeyAddress::GroqSpeech),
        ("anthropic", HostedModel::Haiku, KeyAddress::Anthropic),
        ("openai", HostedModel::Luna, KeyAddress::OpenAi),
    ];

    /// What a check left of the correction that was in use.
    struct Checked {
        /// The error code and the access result that the check returned.
        answer: [Value; 2],
        /// The permission before and after the check.
        grants: [Value; 2],
        /// Whether the next dictation takes the handle from before the check.
        same_handle: bool,
        /// How many requests the next final text sent through that handle.
        requests: usize,
    }

    /// Allows `model`, presses Check key, lets the provider answer it with `status` and then
    /// corrects one final text with the handle from before the check.
    fn check_in_use(
        desktop: &Desktop,
        (provider, model, address): (&str, HostedModel, KeyAddress),
        status: u16,
    ) -> Checked {
        let sent = desktop.answer(status);
        let window = desktop.window("dashboard");
        let app = &desktop.app;
        let engine = app.state::<Arc<LocalModels>>().engine.clone();
        let (service, db) = (app.state::<CredentialService>(), app.state::<EchoStorage>());
        let polish = app.state::<Polish>();
        let key = fixture_saved(&service, &db, &engine, address);
        let before = json!(polish.request(Read, "").unwrap());
        let generation = before["generation"].as_str().unwrap();
        polish
            .use_hosted(&service, &db, model, generation, key)
            .unwrap();
        let grant = desktop.permission();
        assert_eq!(grant["modelId"], json!(model));
        let ready = polish.ready().unwrap();
        desktop.store.reset_calls();

        let current = call(&window, GET, json!({})).unwrap();
        let generation = &row(&current, provider)["generation"];
        let body = json!({"provider":provider,"modelId":model,"generation":generation});
        let checked = call(&window, CHECK, body).unwrap();
        assert_eq!(sent.lock().unwrap().len(), 1, "{model:?} {status}");
        assert_eq!(desktop.store.read_accounts(), [address.account()]);
        sent.lock().unwrap().clear();
        desktop.store.reset_calls();
        let after = desktop.permission();
        let next = polish.ready();
        let same_handle = next.is_some_and(|next| Arc::ptr_eq(&next, &ready));
        let markers = Arc::new(initialized(&desktop.dir.path().join("db")));
        let job = Dispatch {
            markers: Some(markers),
            ..Dispatch::fixture()
        };
        let text = "we visit North Studio every week";
        let next = ready.correct_for(text, vec![], Some("en"), job);
        // The fake provider never writes an edit, so only what was sent counts.
        assert!(tauri::async_runtime::block_on(next).is_none());
        let requests = sent.lock().unwrap().len();
        assert_eq!(requests, desktop.store.read_accounts().len());
        Checked {
            answer: [
                checked["errorCode"].clone(),
                row(&checked, provider)["access"].clone(),
            ],
            grants: [grant, after],
            same_handle,
            requests,
        }
    }

    // Keep: a check that learned nothing against the key may not turn the correction off behind
    // the user's back. The same permission and the same handle serve the next dictation.
    #[test]
    fn a_check_that_does_not_refuse_the_key_keeps_the_correction_in_use() {
        let mut rows = 0;
        for correction in CORRECTIONS {
            // Groq refuses a model with 403, so its 404 says nothing about the key.
            let groq = (correction.1 == HostedModel::Gpt).then_some(404);
            for status in [200, 400, 402, 429, 500].into_iter().chain(groq) {
                let case = format!("{:?} after {status}", correction.1);
                let checked = check_in_use(&Desktop::new(), correction, status);
                let [before, after] = checked.grants;
                assert_eq!(before, after, "{case}");
                assert!(checked.same_handle, "{case}");
                assert_eq!(checked.requests, 1, "{case}");
                let answer = match (status, correction.1) {
                    (200, _) => [Value::Null, json!("confirmed")],
                    (429, _) | (402, HostedModel::Haiku) => {
                        [json!("check_limited"), json!("unchecked")]
                    }
                    _ => [json!("check_failed"), json!("unchecked")],
                };
                assert_eq!(checked.answer, answer, "{case}");
                rows += 1;
            }
        }
        assert_eq!(rows, 16);
    }

    // Keep: when the provider refuses the key for the model in use, the permission ends with the
    // check. The next final text stays on this computer.
    #[test]
    fn a_check_that_refuses_the_key_ends_the_correction_in_use() {
        let mut rows = 0;
        for correction in CORRECTIONS {
            // OpenAI documents 404 as "model not found". Anthropic says it can mean no access.
            let missing = (correction.1 != HostedModel::Gpt).then_some(404);
            for status in [401, 403].into_iter().chain(missing) {
                let case = format!("{:?} after {status}", correction.1);
                let desktop = Desktop::new();
                let checked = check_in_use(&desktop, correction, status);
                assert!(checked.grants[1].is_null(), "{case}");
                assert!(desktop.app.state::<Polish>().ready().is_none(), "{case}");
                assert_eq!(checked.requests, 0, "{case}");
                rows += 1;
            }
        }
        assert_eq!(rows, 8);
    }

    // Keep: a check that dies while it reads the key must not hold every later key operation.
    #[test]
    fn a_correction_check_that_panics_reading_the_key_releases_the_operation() {
        let desktop = Desktop::new();
        let sent = desktop.answer(200);
        let window = desktop.window("dashboard");
        desktop.put(KeyAddress::Anthropic, "synthetic");
        let inspected = inspect(&window, "anthropic");
        let generation = &row(&inspected, "anthropic")["generation"];
        let body = json!({"provider":"anthropic","modelId":"haiku","generation":generation});
        desktop.store.pause_after_read(|| panic!("fixture"));
        let checked = call(&window, CHECK, body);
        let after = call(&window, GET, json!({})).unwrap();
        assert_eq!(after["operation"], Value::Null);
        assert_eq!(checked.unwrap()["errorCode"], "io_failed");
        assert!(sent.lock().unwrap().is_empty());
        assert_eq!(inspect(&window, "openai")["errorCode"], Value::Null);
    }

    // Keep: without a choice of Groq item, or without a key, there is nothing to check.
    #[test]
    fn a_correction_check_without_a_chosen_saved_key_sends_nothing() {
        for (provider, model) in [("groq", "gpt"), ("anthropic", "haiku"), ("openai", "luna")] {
            let desktop = Desktop::new();
            let sent = desktop.answer(200);
            let window = desktop.window("dashboard");
            if provider == "groq" {
                desktop.put(KeyAddress::GroqSpeech, "synthetic");
                assert_eq!(row(&inspect(&window, "groq"), "groq")["saved"], true);
            }
            let current = call(&window, GET, json!({})).unwrap();
            let generation = &row(&current, provider)["generation"];
            let body = json!({"provider":provider,"modelId":model,"generation":generation});
            desktop.store.reset_calls();
            let checked = call(&window, CHECK, body).unwrap();
            assert_eq!(checked["errorCode"], "missing_key");
            assert!(sent.lock().unwrap().is_empty() && desktop.store.calls().is_empty());
        }
    }
}
