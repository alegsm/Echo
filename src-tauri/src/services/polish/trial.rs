use super::{cases::Case, Outcome, Status};

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Grade {
    Useful,
    Harmful,
    Untouched,
    CorrectlyRefused,
    ValidRefused,
    UnjudgedEdit,
    UnjudgedRefusal,
    Skipped,
    Timeout,
    Failed,
}

pub(super) fn grade(case: &Case, original: &str, result: &Outcome<'_>) -> Grade {
    match &result.status {
        Status::Accepted => match result.text.as_deref() {
            Some(text) if text == original => Grade::Untouched,
            Some(text) if case.acceptable(text) => Grade::Useful,
            Some(text) if text == case.harmful => Grade::Harmful,
            _ => Grade::UnjudgedEdit,
        },
        Status::Refused(text) if case.acceptable(text) => Grade::ValidRefused,
        Status::Refused(text) if text == case.harmful => Grade::CorrectlyRefused,
        Status::Refused(_) => Grade::UnjudgedRefusal,
        Status::Skipped | Status::Cancelled => Grade::Skipped,
        Status::Timeout => Grade::Timeout,
        Status::Failed => Grade::Failed,
    }
}

#[cfg(unix)]
mod local {
    use super::*;
    use crate::services::polish::{
        cases::CASES,
        correct,
        selection::{Access, Route, Selection},
        wire, Cancellation,
    };
    use std::{os::unix::fs::FileTypeExt, path::PathBuf, time::Instant};

    struct Onivo(reqwest::Client);

    impl Onivo {
        fn new(path: PathBuf) -> Self {
            assert!(
                path.is_absolute()
                    && path
                        .symlink_metadata()
                        .is_ok_and(|m| m.file_type().is_socket())
            );
            Self(
                reqwest::Client::builder()
                    .unix_socket(path)
                    .no_proxy()
                    .redirect(reqwest::redirect::Policy::none())
                    .retry(reqwest::retry::never())
                    .no_gzip()
                    .no_brotli()
                    .no_deflate()
                    .no_zstd()
                    .build()
                    .expect("local client"),
            )
        }

        async fn send(&self, route: Route, body: Vec<u8>) -> Result<Vec<u8>, ()> {
            if route != Route::Onivo {
                return Err(());
            }
            let mut response = self
                .0
                .post("http://localhost/v1/chat/completions")
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body)
                .send()
                .await
                .map_err(|_| ())?;
            if response.status() != reqwest::StatusCode::OK {
                return Err(());
            }
            wire::bounded(async || response.chunk().await.map_err(|_| ())).await
        }
    }

    // Startup and artifact verification belong to the isolated runner.
    #[test]
    #[ignore = "requires a separately verified offline ONIVO v2 Unix socket"]
    fn trial_onivo() {
        let path = std::env::var_os("ECHO_POLISH_SOCKET").expect("set ECHO_POLISH_SOCKET");
        tauri::async_runtime::block_on(async {
            let client = Onivo::new(path.into());
            let selection = Selection(Some(Route::Onivo.id().into()));
            let mut access = Access::default();
            access.local_ready = true;
            let cancel = Cancellation::default();
            let run = async |case: &Case| {
                let input = case.input();
                let start = Instant::now();
                let result = correct(&input, &selection, &access, &cancel, async |route, body| {
                    client.send(route, body).await
                })
                .await;
                let elapsed = start.elapsed();
                (grade(case, &input.text, &result), elapsed)
            };
            let (grade, time) = run(&CASES[0]).await;
            println!("warmup {grade:?} {time:?}");

            let mut timings = Vec::new();
            let mut grades = Vec::new();
            for case in CASES {
                let (grade, time) = run(case).await;
                println!("{} {grade:?} {time:?}", case.id);
                if grade != Grade::Skipped {
                    timings.push(time);
                }
                grades.push(grade);
            }
            use Grade::*;
            for kind in [
                Useful,
                Harmful,
                Untouched,
                CorrectlyRefused,
                ValidRefused,
                UnjudgedEdit,
                UnjudgedRefusal,
                Skipped,
                Timeout,
                Failed,
            ] {
                println!("{kind:?}={}", grades.iter().filter(|g| **g == kind).count());
            }
            timings.sort_unstable();
            let n = timings.len();
            if n > 0 {
                let median = (timings[(n - 1) / 2] + timings[n / 2]) / 2;
                let p90 = timings[(9 * n).div_ceil(10) - 1];
                println!("warm n={n} median={median:?} target=300ms p90={p90:?} target=600ms");
            }
            assert!(
                grades
                    .iter()
                    .any(|g| !matches!(g, Skipped | Timeout | Failed)),
                "no completed assistant response"
            );
        });
    }
}
