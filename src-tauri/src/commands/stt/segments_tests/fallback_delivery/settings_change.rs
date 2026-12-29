//! What a change of the saved fallback does to a dictation whose local run failed.
use super::*;
use crate::commands::storage::settings::update_settings_with;
use crate::storage::LOCAL_MODEL;

/// Saves the way the dashboard does. Only the app-wide publication and the probe for the bundled
/// helper are left out.
async fn save(f: &Fixture, dashboard: &tauri::WebviewWindow<MockRuntime>, patch: &Value) {
    let revision = f
        .app
        .state::<EchoStorage>()
        .read_settings()
        .unwrap()
        .revision;
    update_settings_with(
        revision,
        serde_json::from_value(patch.clone()).unwrap(),
        None,
        dashboard.clone(),
        || true,
        |_, _| Ok(()),
    )
    .await
    .unwrap();
}

// Keep: a changed or cleared fallback drops the failed recording at once and refuses its retry.
// The overlay hears of the new epoch, which ends its offer. Another setting does none of this.
#[test]
fn changing_or_clearing_the_fallback_drops_the_recording_that_waits_for_its_retry() {
    tauri::async_runtime::block_on(async {
        for patch in [
            json!({"hostedFallback": {"model": LOCAL_MODEL}}),
            json!({"hostedFallback": null}),
        ] {
            let f = Fixture::installed(chosen(), |_| {});
            f.app.manage(f.helper.open() as Open);
            let dictations = f.app.state::<CaptureDictations>();
            *dictations.test_deadlines.lock().unwrap() = Some(TestDeadlines::default());
            *f.helper.fail_run.lock().unwrap() = Some(0);
            let (request, result) = f.dictate("first").await;
            let offer = result.unwrap_err().recovery.expect("a retry");
            assert!(offer.fallback);
            let dashboard =
                tauri::WebviewWindowBuilder::new(&f.app, "dashboard", Default::default())
                    .build()
                    .unwrap();
            let epochs = Arc::<Mutex<Vec<_>>>::default();
            let told = epochs.clone();
            f.overlay.listen("echo-destination-epoch", move |event| {
                told.lock().unwrap().push(event.payload().to_owned());
            });
            save(&f, &dashboard, &json!({"debugLoggingEnabled": true})).await;
            assert_eq!((f.kept(), epochs.lock().unwrap().len()), (1, 0), "{patch}");

            save(&f, &dashboard, &patch).await;
            let kept = f.kept();
            let retry = f.retry(&request, &offer.token, false).await;
            assert_eq!(
                (kept, retry.err().map(|error| error.code)),
                (0, Some(SttJobErrorCode::InvalidJob)),
                "{patch}"
            );
            assert_eq!(*epochs.lock().unwrap(), ["1"], "{patch}");
            assert_eq!((f.helper.counts(), f.history()), ((1, 1, 0), 0), "{patch}");
            assert_eq!(f.server.keys().len(), 1, "{patch}");
        }
    });
}

// Keep: the mode of Scribe v3 and that of Nova-3 decide where the next recording goes, so a change
// drops the recording that waits for its retry, whichever Hosted model failed.
#[test]
fn changing_the_scribe_mode_drops_the_recording_that_waits_for_its_retry() {
    changing_a_mode_drops_the_recording_that_waits_for_its_retry("scribeMode");
}

#[test]
fn changing_the_deepgram_mode_drops_the_recording_that_waits_for_its_retry() {
    changing_a_mode_drops_the_recording_that_waits_for_its_retry("deepgramMode");
}

fn changing_a_mode_drops_the_recording_that_waits_for_its_retry(key: &str) {
    tauri::async_runtime::block_on(async {
        for (before, after) in [("regular", "live"), ("live", "regular")] {
            let f = Fixture::installed(chosen(), |_| {});
            f.app.manage(f.helper.open() as Open);
            f.patch(json!({ key: before }));
            let dictations = f.app.state::<CaptureDictations>();
            *dictations.test_deadlines.lock().unwrap() = Some(TestDeadlines::default());
            *f.helper.fail_run.lock().unwrap() = Some(0);
            let (request, result) = f.dictate("first").await;
            let offer = result.unwrap_err().recovery.expect("a retry");
            let dashboard =
                tauri::WebviewWindowBuilder::new(&f.app, "dashboard", Default::default())
                    .build()
                    .unwrap();
            save(&f, &dashboard, &json!({ key: before })).await;
            assert_eq!(f.kept(), 1, "{before}");
            save(&f, &dashboard, &json!({ key: after })).await;
            let kept = f.kept();
            let retry = f.retry(&request, &offer.token, false).await;
            assert_eq!(
                (kept, retry.err().map(|error| error.code)),
                (0, Some(SttJobErrorCode::InvalidJob)),
                "{after}"
            );
            assert_eq!((f.helper.counts(), f.history()), ((1, 1, 0), 0));
        }
    });
}
