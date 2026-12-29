//! Flat dashboard intent only. Do not let serde reflect hostile payloads.
use super::window_authorization::require_dashboard;
use crate::providers::keys::KeyProvider;
use crate::services::{
    credentials::CredentialService,
    polish::{
        self, Action, Envelope, HostedModel, Instructions, Language, LiveConsent, ModelId, Polish,
        PromptPreview,
    },
};
use crate::storage::{
    EchoStorage, LocalModel, PersistedSettings, PolishPreferences, Strength, TranscriptionSource,
    MAX_REVISION,
};
use serde_json::Value;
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

fn fields<'a>(body: &'a InvokeBody, keys: &[&str]) -> Result<&'a Value, &'static str> {
    let InvokeBody::Json(data) = body else {
        return Err("invalid_request");
    };
    if data
        .as_object()
        .is_none_or(|map| map.len() != keys.len() || keys.iter().any(|k| !map.contains_key(*k)))
    {
        return Err("invalid_request");
    }
    Ok(data)
}

fn string(value: &Value, max: usize) -> Result<&str, &'static str> {
    value
        .as_str()
        .filter(|s| s.len() <= max)
        .ok_or("invalid_request")
}

fn optional(value: &Value, max: usize) -> Result<Option<String>, &'static str> {
    if value.is_null() {
        Ok(None)
    } else {
        Ok(Some(string(value, max)?.to_owned()))
    }
}

fn preferences(data: &Value, revision: u64) -> Result<PolishPreferences, &'static str> {
    let prefs = PolishPreferences {
        revision,
        strength: Strength::parse(string(&data["strength"], 6)?).ok_or("invalid_request")?,
        custom: optional(&data["custom"], polish::custom_capacity())?,
    };
    prefs.validate().map_err(|_| "invalid_request")?;
    Ok(prefs)
}

#[tauri::command]
pub async fn get_polish_preferences<R: Runtime>(
    window: WebviewWindow<R>,
    payload: Request<'_>,
) -> Result<PolishPreferences, String> {
    require_dashboard(&window)?;
    fields(payload.body(), &[])?;
    tauri::async_runtime::spawn_blocking(move || window.state::<EchoStorage>().polish_preferences())
        .await
        .map_err(|_| "io_failed")?
        .map_err(|_| "io_failed".into())
}

#[tauri::command]
pub async fn save_polish_preferences<R: Runtime>(
    window: WebviewWindow<R>,
    payload: Request<'_>,
) -> Result<PolishPreferences, String> {
    require_dashboard(&window)?;
    let data = fields(
        payload.body(),
        &[
            "expectedRevision",
            "generation",
            "strength",
            "custom",
            "confirmedGrantId",
        ],
    )?;
    let revision = data["expectedRevision"]
        .as_u64()
        .filter(|r| *r < MAX_REVISION)
        .ok_or("invalid_request")?;
    let next = preferences(data, revision)?;
    let generation = uuid(data, "generation")?;
    let grant = (!data["confirmedGrantId"].is_null())
        .then(|| uuid(data, "confirmedGrantId"))
        .transpose()?;
    tauri::async_runtime::spawn_blocking(move || {
        window.state::<Polish>().save_preferences(
            &window.state::<EchoStorage>(),
            next,
            &generation,
            grant.as_deref(),
        )
    })
    .await
    .map_err(|_| "io_failed")?
    .map_err(Into::into)
}

fn preview(body: &InvokeBody) -> Result<PromptPreview, &'static str> {
    let data = fields(
        body,
        &[
            "modelId",
            "strength",
            "custom",
            "transcriptionSource",
            "localModel",
            "languageMode",
            "language",
            "favoriteLanguages",
            "appleSpeechLocale",
        ],
    )?;
    let favorites = data["favoriteLanguages"]
        .as_array()
        .filter(|ids| ids.len() <= 10)
        .ok_or("invalid_request")?;
    let mut settings = PersistedSettings {
        transcription_source: string(&data["transcriptionSource"], 6)?
            .to_owned()
            .try_into()
            .map_err(|_| "invalid_request")?,
        local_model: string(&data["localModel"], 32)?
            .to_owned()
            .try_into()
            .map_err(|_| "invalid_request")?,
        language_mode: string(&data["languageMode"], 9)?
            .to_owned()
            .try_into()
            .map_err(|_| "invalid_request")?,
        language: optional(&data["language"], 35)?,
        favorite_languages: favorites
            .iter()
            .map(|v| string(v, 2).map(str::to_owned))
            .collect::<Result<_, _>>()?,
        apple_speech_locale: optional(&data["appleSpeechLocale"], 128)?,
        ..Default::default()
    };
    settings.validate().map_err(|_| "invalid_request")?;
    if settings.language.as_deref() != data["language"].as_str() {
        return Err("invalid_request");
    }
    let apple = settings.transcription_source == TranscriptionSource::Local
        && settings.local_model == LocalModel::AppleSpeech;
    let context =
        super::stt::settings::language_context(&settings).map_err(|_| "invalid_request")?;
    let language = Language::resolve(
        &context,
        if apple {
            settings.apple_speech_locale.as_deref()
        } else {
            None
        },
    );
    let instructions = Instructions::selected(preferences(data, 0)?).ok_or("invalid_request")?;
    polish::preview(string(&data["modelId"], 16)?, language, instructions).ok_or("invalid_request")
}

#[tauri::command]
pub fn preview_polish_prompt<R: Runtime>(
    window: WebviewWindow<R>,
    payload: Request<'_>,
) -> Result<PromptPreview, String> {
    require_dashboard(&window)?;
    preview(payload.body()).map_err(Into::into)
}

/// The intent to use a hosted model, and what the user allowed beyond the final text. Drafts need
/// their timing and their own consent together. Any other shape is refused, so nobody who asks for
/// drafts gets a permission for the final text alone instead.
fn hosted_consent(body: &InvokeBody) -> Result<(&Value, Option<LiveConsent>), &'static str> {
    const FINAL: [&str; 5] = [
        "modelId",
        "provider",
        "generation",
        "credentialGeneration",
        "consent",
    ];
    if let Ok(data) = fields(body, &FINAL) {
        return match data["consent"] == true {
            true => Ok((data, None)),
            false => Err("invalid_request"),
        };
    }
    let data = fields(body, &[&FINAL[..], &["timing", "draftConsent"]].concat())?;
    let consent = LiveConsent {
        final_text: data["consent"] == true,
        drafts: data["draftConsent"] == true,
    };
    if data["timing"] != "live" || !consent.final_text || !consent.drafts {
        return Err("invalid_request");
    }
    Ok((data, Some(consent)))
}

#[tauri::command]
pub async fn use_hosted_polish<R: Runtime>(
    window: WebviewWindow<R>,
    payload: Request<'_>,
) -> Result<Envelope, String> {
    require_dashboard(&window)?;
    let (data, live) = hosted_consent(payload.body())?;
    let field = |key: &str| string(&data[key], 16);
    let model: HostedModel =
        serde_json::from_value(field("modelId")?.into()).map_err(|_| "invalid_request")?;
    let provider: KeyProvider =
        serde_json::from_value(field("provider")?.into()).map_err(|_| "invalid_request")?;
    if model.provider() != provider {
        return Err("invalid_request".into());
    }
    let generation = uuid(data, "generation")?;
    let credential = uuid(data, "credentialGeneration")?;
    let polish = window.state::<Polish>();
    let credentials = window.state::<CredentialService>();
    let storage = window.state::<EchoStorage>();
    match live {
        Some(consent) => {
            let proof = (&*generation, credential);
            polish.use_hosted_live(&credentials, &storage, model, proof, consent)
        }
        None => polish.use_hosted(&credentials, &storage, model, &generation, credential),
    }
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

    fn projection() -> Value {
        json!({"modelId":"onivo","strength":"low","custom":null,
            "transcriptionSource":"local","localModel":"parakeet-v3-q8-0",
            "languageMode":"fixed","language":"es","favoriteLanguages":["en","es"],
            "appleSpeechLocale":"en-US"})
    }

    #[test]
    fn projected_language_and_eligibility_need_no_managed_services() {
        let mut data = projection();
        let show = |data: &Value| json!(preview(&InvokeBody::Json(data.clone())).unwrap());
        let spanish = show(&data);
        assert_eq!(spanish["language"], "spanish");
        assert!(spanish["system"].as_str().unwrap().contains("Spanish."));
        data["modelId"] = json!("s1");
        assert_eq!(show(&data)["eligible"], false);
        data["localModel"] = json!("apple-speech");
        assert_eq!(show(&data)["language"], "unsupported");
        data["language"] = Value::Null;
        data["languageMode"] = json!("automatic");
        let english = show(&data);
        assert_eq!(english["language"], "english");
        assert_eq!(english["eligible"], true);
        data["transcriptionSource"] = json!("hosted");
        assert_eq!(show(&data)["language"], "automatic");
        assert_eq!(show(&data)["eligible"], false);
        data["languageMode"] = json!("dynamic");
        assert_eq!(show(&data)["eligible"], false);
        data["modelId"] = json!("haiku");
        assert_eq!(show(&data)["language"], "bilingual");
        data["favoriteLanguages"] = json!(["fr", "en"]);
        assert_eq!(show(&data)["eligible"], false);
    }

    #[test]
    fn polish_acl_rejects_overlay_and_untrusted_arguments_before_access() {
        let temp = tempfile::tempdir().unwrap();
        use crate::services::credentials::{polish::fixture_saved, tests::CountingStore};
        let store = CountingStore::default();
        let service = CredentialService::new(store.clone());
        let db = crate::storage::test_support::initialized(&temp.path().join("db"));
        let gate = Arc::<crate::services::local_engine::Supervisor>::default();
        let observer = gate.clone();
        let (publication, events) = std::sync::mpsc::channel();
        let polish = Polish::new(
            temp.path().canonicalize().unwrap(),
            Arc::clone(&gate),
            move |status| {
                // Attempt a competing setup at the point the renderer sees the generation.
                publication
                    .send((json!(status), observer.reserve_polish_setup().is_err()))
                    .unwrap();
            },
        );
        service.polish.bind(&polish);
        let address = crate::providers::keys::KeyAddress::GroqLegacy;
        let credential = fixture_saved(&service, &db, &gate, address);
        let openai = crate::providers::keys::KeyAddress::OpenAi;
        let openai = fixture_saved(&service, &db, &gate, openai);
        store.reset_calls();
        let app = mock_builder()
            .manage(db)
            .manage(polish)
            .manage(service)
            .invoke_handler(tauri::generate_handler![
                get_polish_preferences,
                save_polish_preferences,
                preview_polish_prompt,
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
            let invoke_from = |window: &WebviewWindow<_>, cmd: &str, body: InvokeBody| {
                get_ipc_response(
                    window,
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
            let invoke = |cmd: &str, body| invoke_from(&window, cmd, body);
            for cmd in [
                "get_polish_preferences",
                "save_polish_preferences",
                "preview_polish_prompt",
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
                let show = |v| invoke("preview_polish_prompt", InvokeBody::Json(v));
                let shown = show(projection()).unwrap();
                assert_eq!(shown["userTemplate"], r#"{"dictation":"<dictation>"}"#);
                for (field, bad) in [
                    ("custom", json!("x".repeat(1024))),
                    ("modelId", json!("off")),
                    ("strength", json!("LOW")),
                    ("language", json!(" es ")),
                    ("languageMode", json!("automatic")),
                    ("appleSpeechLocale", json!("en_XX")),
                    ("localModel", json!("other")),
                    ("transcriptionSource", json!("remote")),
                    ("favoriteLanguages", json!(vec!["en"; 11])),
                    ("favoriteLanguages", json!(["en", "en"])),
                    ("favoriteLanguages", json!([{"en":null}])),
                    ("previous", json!("private-sentinel")),
                ] {
                    let mut data = projection();
                    data[field] = bad;
                    assert_eq!(show(data), Err(json!("invalid_request")));
                }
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
                    "provider":"groq", "modelId":"gpt", "consent":true});
                for (key, value) in [
                    ("consent", json!(false)),
                    ("consent", json!("true")),
                    ("source", json!("dedicated")),
                    ("provider", json!("anthropic")),
                    ("modelId", json!("qwen")),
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
                // Both ids fit the length limit, so only the parser can refuse the wire id.
                for (id, error) in [
                    ("claude-haiku-5-5", "invalid_request"),
                    ("haiku", "stale_generation"),
                ] {
                    let mut request = intent.clone();
                    request["provider"] = json!("anthropic");
                    request["modelId"] = json!(id);
                    assert_eq!(use_hosted(request), Err(json!(error)));
                }
                for (provider, id) in [("openai", "gpt-6-luna"), ("groq", "luna")] {
                    let mut request = intent.clone();
                    request["provider"] = json!(provider);
                    request["modelId"] = json!(id);
                    assert_eq!(use_hosted(request), Err(json!("invalid_request")));
                }
                let mut bad = intent.clone();
                bad.as_object_mut().unwrap().remove("consent");
                assert_eq!(use_hosted(bad), Err(json!("invalid_request")));
                let mut wrong = intent.clone();
                wrong["modelId"] = json!("haiku");
                assert_eq!(use_hosted(wrong), Err(json!("invalid_request")));
                let get = || invoke("get_polish_preferences", InvokeBody::Json(json!({}))).unwrap();
                let save = |body| invoke("save_polish_preferences", InvokeBody::Json(body));
                let defaults = json!({"revision":0,"strength":"low","custom":null});
                assert_eq!(get(), defaults);
                let mut change = json!({"expectedRevision":0,"generation":first["generation"],
                    "strength":"custom","custom":"private-sentinel","confirmedGrantId":null});
                for (key, value) in [
                    ("expectedRevision", json!(-1)),
                    ("expectedRevision", json!(1.5)),
                    ("confirmedGrantId", json!("invalid")),
                    ("strength", json!({"low":null})),
                    ("custom", Value::Null),
                    ("custom", json!("   ")),
                    ("custom", json!("x".repeat(8000))),
                    ("custom", json!("\\".repeat(polish::custom_capacity()))),
                    ("unknown", Value::Null),
                ] {
                    let mut bad = change.clone();
                    bad[key] = value;
                    assert_eq!(save(bad), Err(json!("invalid_request")));
                }
                let busy = gate.reserve_polish_setup().unwrap();
                assert_eq!(use_hosted(intent.clone()), Err(json!("busy")));
                assert_eq!(save(change.clone()), Err(json!("busy")));
                drop(busy);
                assert_eq!(get(), defaults);
                // Save wins. The earlier Allow proof cannot activate these instructions.
                let saved = save(change.clone()).unwrap();
                assert_eq!(
                    saved,
                    json!({"revision":1,"strength":"custom","custom":"private-sentinel"})
                );
                assert_eq!(use_hosted(intent.clone()), Err(json!("stale_generation")));
                let after = read();
                assert_eq!(events.try_iter().last(), Some((after.clone(), true)));
                assert!(!after.to_string().contains("private-sentinel"));
                change["generation"] = after["generation"].clone();
                assert_eq!(save(change.clone()), Err(json!("revision_conflict")));
                change["expectedRevision"] = json!(1);
                change["custom"] = json!("second-sentinel");
                let mut intent = intent;
                intent["generation"] = after["generation"].clone();
                // Activation wins. Old, missing and mismatched confirmations all fail.
                let active = use_hosted(intent.clone()).unwrap();
                assert_eq!(use_hosted(intent), Err(json!("stale_generation")));
                assert_eq!(save(change.clone()), Err(json!("stale_generation")));
                change["generation"] = active["generation"].clone();
                assert_eq!(save(change.clone()), Err(json!("stale_generation")));
                change["confirmedGrantId"] = first["generation"].clone();
                assert_eq!(save(change.clone()), Err(json!("stale_generation")));
                assert_eq!(get(), saved);
                assert_eq!(active, read());
                assert!(active["selectedModelId"].is_null() && active["activeModelId"].is_null());
                assert_ne!(
                    active["models"]["onivo"]["generation"],
                    first["models"]["onivo"]["generation"]
                );
                let grant = &active["hosted"]["grantId"];
                assert_eq!(
                    active["hosted"],
                    json!({"modelId":"gpt", "provider":"groq",
                    "credentialGeneration":credential,"active":true,"drafts":false,
                    "grantId":grant})
                );
                change["confirmedGrantId"] = grant.clone();
                let confirmed = save(change.clone()).unwrap();
                assert_eq!(
                    confirmed,
                    json!({"revision":2,"strength":"custom","custom":"second-sentinel"})
                );
                assert_eq!(save(change), Err(json!("stale_generation")));
                let active = read();
                assert_eq!(active["hosted"]["grantId"], *grant);
                assert_eq!(events.try_iter().last(), Some((active.clone(), true)));
                assert!(!active.to_string().contains("sentinel"));
                assert_eq!(get(), confirmed);
                // Every proof is current, so only the shape or the window refuses these. A request
                // for drafts needs exactly the two fields of `live` below, and any other one leaves
                // the model in use as it is.
                let held = app.state::<Polish>().ready().unwrap();
                let again = json!({"generation":active["generation"], "provider":"groq",
                    "modelId":"gpt", "credentialGeneration":credential, "consent":true});
                for (key, value) in [
                    ("timing", json!("live")),
                    ("live", json!(true)),
                    ("drafts", json!(true)),
                    ("draftConsent", json!(true)),
                    ("consent", json!({"final":true, "drafts":true})),
                    ("consent", json!(["final", "drafts"])),
                    ("consent", json!("live")),
                    ("consent", json!(false)),
                    ("provider", json!("openai")),
                    ("modelId", json!("luna")),
                ] {
                    let mut wider = again.clone();
                    wider[key] = value.clone();
                    assert_eq!(use_hosted(wider), Err(json!("invalid_request")), "{key}");
                    // The same in place of the ordinary consent.
                    let mut other = again.clone();
                    other.as_object_mut().unwrap().remove("consent");
                    other[key] = value;
                    assert_eq!(use_hosted(other), Err(json!("invalid_request")), "{key}");
                }
                let mut live = again.clone();
                live["timing"] = json!("live");
                live["draftConsent"] = json!(true);
                for (key, value) in [
                    ("timing", json!("final")),
                    ("timing", json!("LIVE")),
                    ("timing", json!(["live"])),
                    ("timing", json!(true)),
                    ("timing", Value::Null),
                    ("draftConsent", json!(false)),
                    ("draftConsent", json!("true")),
                    ("draftConsent", json!(1)),
                    ("draftConsent", json!({"drafts":true})),
                    ("draftConsent", Value::Null),
                    ("consent", json!(false)),
                    ("consent", json!("true")),
                    ("consent", json!({"final":true, "drafts":true})),
                    ("consent", Value::Null),
                    ("drafts", json!(true)),
                    ("provider", json!("openai")),
                    ("modelId", json!("luna")),
                    ("generation", json!("00000000-0000-0000-0000-000000000000")),
                    (
                        "credentialGeneration",
                        json!("00000000-0000-4000-8000-00000000000A"),
                    ),
                ] {
                    let mut mixed = live.clone();
                    mixed[key] = value;
                    assert_eq!(use_hosted(mixed), Err(json!("invalid_request")), "{key}");
                }
                for key in live.as_object().unwrap().keys() {
                    let mut short = live.clone();
                    short.as_object_mut().unwrap().remove(key);
                    assert_eq!(use_hosted(short), Err(json!("invalid_request")), "{key}");
                    // Another field in its place, so only its name is wrong.
                    let mut other = live.clone();
                    other.as_object_mut().unwrap().remove(key);
                    other["drafts"] = json!(true);
                    assert_eq!(use_hosted(other), Err(json!("invalid_request")), "{key}");
                }
                let mut stale = live.clone();
                stale["generation"] = first["generation"].clone();
                assert_eq!(use_hosted(stale), Err(json!("stale_generation")));
                let overlay = app.get_webview_window("overlay").unwrap();
                for body in [again, live.clone()] {
                    let refused =
                        invoke_from(&overlay, "use_hosted_polish", InvokeBody::Json(body));
                    assert!(refused.unwrap_err().to_string().contains("not allowed"));
                }
                assert_eq!(read(), active);
                assert!(events.try_iter().next().is_none());
                assert!(Arc::ptr_eq(&app.state::<Polish>().ready().unwrap(), &held));
                let capture = gate.admit(None).unwrap();
                // A recording is running, so the model cannot change under it. Every proof is
                // current: the same kind of request succeeds below, after the recording.
                let switch = json!({"generation":active["generation"], "provider":"openai",
                    "modelId":"luna", "credentialGeneration":openai, "consent":true});
                assert_eq!(use_hosted(switch), Err(json!("busy")));
                assert_eq!(use_hosted(live), Err(json!("busy")));
                assert_eq!(read(), active);
                let ready = app.state::<Polish>().ready().unwrap();
                assert!(Arc::ptr_eq(&ready, &held));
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
                // Both keys are saved. Luna starts only with the OpenAI key's own generation.
                let mut luna = json!({"generation":read()["generation"], "provider":"openai",
                    "modelId":"luna", "credentialGeneration":credential, "consent":true});
                assert_eq!(use_hosted(luna.clone()), Err(json!("stale_generation")));
                assert_eq!(read()["hosted"], Value::Null);
                luna["credentialGeneration"] = json!(openai);
                let active = use_hosted(luna.clone()).unwrap();
                assert_eq!(active["hosted"]["modelId"], "luna");
                assert_eq!(active["hosted"]["provider"], "openai");
                let gets_drafts = || app.state::<Polish>().ready().unwrap().gets_drafts();
                // The status says what the model may get, and so does what recordings hold.
                assert_eq!(active["hosted"]["drafts"], false);
                assert!(!gets_drafts());
                luna["generation"] = active["generation"].clone();
                let mut live = luna.clone();
                live["timing"] = json!("live");
                live["draftConsent"] = json!(true);
                let wider = use_hosted(live.clone()).unwrap();
                let grant = &wider["hosted"]["grantId"];
                assert_ne!(*grant, active["hosted"]["grantId"]);
                assert_eq!(
                    wider["hosted"],
                    json!({"modelId":"luna", "provider":"openai", "credentialGeneration":openai,
                        "active":true, "drafts":true, "grantId":grant})
                );
                assert!(gets_drafts());
                assert_eq!(use_hosted(live), Err(json!("stale_generation")));
                assert_eq!(read(), wider);
                let off = json!({"generation":wider["generation"]});
                let off = invoke("turn_off_polish", InvokeBody::Json(off)).unwrap();
                assert_eq!(off["hosted"]["active"], false);
                assert_eq!(off["hosted"]["drafts"], true);
                luna["generation"] = off["generation"].clone();
                let narrower = use_hosted(luna).unwrap();
                assert_eq!(narrower["hosted"]["drafts"], false);
                assert!(!gets_drafts());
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
