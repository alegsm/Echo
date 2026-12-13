//! Native hotkey availability and probe records under the Debug log setting.

use std::sync::atomic::Ordering;
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::microphone_diagnostic_event::{
    write_record, DiagnosticControl, RUN_ID, SEQUENCE, STARTED_AT,
};

static CONTROL: LazyLock<DiagnosticControl> = LazyLock::new(DiagnosticControl::default);

/// Follows the committed `debugLoggingEnabled` revision, as the capture actor does.
pub fn apply(revision: u64, enabled: bool) {
    CONTROL.apply(revision, enabled);
}

/// Writes one record when Debug log is on. Callers pass closed values only.
// Only the Windows hook supervisor records hotkey events.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn record(event: &'static str, field: &'static str, value: &'static str) {
    if let Some(record) = hotkey_record(&CONTROL, event, field, value) {
        write_record(log::Level::Info, record);
    }
}

fn hotkey_record(
    control: &DiagnosticControl,
    event: &'static str,
    field: &'static str,
    value: &'static str,
) -> Option<serde_json::Value> {
    control.token()?;
    Some(serde_json::json!({
        "timeUnixMs": SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis(),
        "monotonicMs": STARTED_AT.elapsed().as_millis(),
        "sequence": SEQUENCE.fetch_add(1, Ordering::Relaxed) + 1,
        "runId": RUN_ID.as_str(),
        "surface": "native",
        "version": env!("CARGO_PKG_VERSION"),
        "gitCommit": option_env!("ECHO_GIT_COMMIT").unwrap_or("unavailable"),
        "area": "hotkey",
        "event": event,
        "fields": { field: value },
    }))
}

#[cfg(test)]
mod tests {
    use super::{hotkey_record, DiagnosticControl};

    // Keep: Debug log off writes no hotkey record; on, a record holds only its closed value.
    #[test]
    fn hotkey_records_follow_the_committed_debug_log_setting() {
        let control = DiagnosticControl::default();
        assert!(hotkey_record(&control, "hook_probe", "outcome", "no_callback").is_none());
        control.apply(1, true);
        let record = hotkey_record(&control, "hook_probe", "outcome", "no_callback").unwrap();
        assert_eq!(record["surface"], "native");
        assert_eq!(record["area"], "hotkey");
        assert_eq!(record["event"], "hook_probe");
        assert_eq!(
            record["fields"],
            serde_json::json!({"outcome": "no_callback"})
        );
        control.apply(2, false);
        assert!(hotkey_record(&control, "hook_available", "reason", "installed").is_none());
    }
}
