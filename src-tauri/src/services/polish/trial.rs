use super::{cases::Case, Outcome, Status};

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Grade {
    Useful,
    Harmful,
    Untouched,
    UnjudgedEdit,
    Skipped,
    Timeout,
    Failed,
}

pub(super) fn grade(case: &Case, original: &str, result: &Outcome<'_>) -> Grade {
    match &result.status {
        Status::Unchanged => Grade::Untouched,
        Status::Accepted => match result.text.as_deref() {
            Some(text) if text == original => Grade::Untouched,
            Some(text) if case.acceptable(text) => Grade::Useful,
            Some(text) if text == case.harmful => Grade::Harmful,
            _ => Grade::UnjudgedEdit,
        },
        Status::Skipped(_) | Status::Revoked | Status::Cancelled => Grade::Skipped,
        Status::Timeout => Grade::Timeout,
        Status::WatchFailed | Status::Failed | Status::Malformed | Status::ResponseFraming => {
            Grade::Failed
        }
    }
}

#[cfg(unix)]
mod local {
    use super::*;
    use crate::services::polish::{
        cases::CASES,
        correct,
        selection::{
            experiment::{Access, Selection},
            Route,
        },
        wire, Cancellation,
    };
    use std::{os::unix::fs::FileTypeExt, path::PathBuf, time::Instant};

    // Startup and artifact verification belong to the isolated runner.
    #[test]
    #[ignore = "requires a separately verified offline ONIVO v2 Unix socket"]
    fn trial_onivo() {
        let path = std::env::var_os("ECHO_POLISH_SOCKET").expect("set ECHO_POLISH_SOCKET");
        tauri::async_runtime::block_on(async {
            let path = PathBuf::from(path);
            assert!(
                path.is_absolute()
                    && path
                        .symlink_metadata()
                        .is_ok_and(|m| m.file_type().is_socket())
            );
            let client = wire::client(&path).expect("local client");
            let selection = Selection(Some(Route::Onivo.id().into()));
            let mut access = Access::default();
            access.local_ready = true;
            let cancel = Cancellation::default();
            let run = async |case: &Case| {
                let input = case.input();
                let start = Instant::now();
                let result = correct(&input, &selection, &access, &cancel, async |route, body| {
                    assert_eq!(route, Route::Onivo);
                    wire::send(client.clone(), body).await
                })
                .await;
                let elapsed = start.elapsed();
                (grade(case, &input.text, &result), elapsed)
            };
            let start = Instant::now();
            tokio::time::timeout(std::time::Duration::from_secs(45), wire::warmup(&client))
                .await
                .unwrap()
                .unwrap();
            println!("warmup {:?}", start.elapsed());

            let mut timings = Vec::new();
            let mut grades = Vec::new();
            for case in CASES {
                let (grade, time) = run(case).await;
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
                UnjudgedEdit,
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

// Measure candidates beyond the production target cap without enabling them.
impl super::Local {
    pub(crate) fn serialized_bytes(
        &self,
        text: &str,
        language: super::Language,
        previous: Option<&str>,
    ) -> usize {
        super::wire::serialize(self.0.route, text, language, previous).len()
    }
}
