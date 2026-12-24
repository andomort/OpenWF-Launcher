//! Tiny, event-only runtime log for launcher lifecycle and failure evidence.
//!
//! This is deliberately not a general-purpose application log. Only startup,
//! job transitions, selected command failures, panics, and frontend errors are
//! appended. Byte/tick progress belongs in job views, not on disk.

use std::collections::VecDeque;
use std::io;
use std::panic;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Once, OnceLock};
use std::time::{Duration, Instant};

use chrono::{SecondsFormat, Utc};
use serde::Deserialize;
use tauri::State;

use crate::layout::LauncherLayout;
use crate::log_rotation::RotatingLog;
use crate::paths::LauncherRootSource;
use crate::session_service::{AppPaths, SessionCommandError};

pub const LAUNCHER_LOG_MAX_BYTES: u64 = 1024 * 1024;
pub const LAUNCHER_LOG_MAX_ROTATIONS: usize = 2;
pub const MAX_FRONTEND_EVENT_BYTES: usize = 2048;
const MAX_EVENT_BYTES: usize = 8192;
const MAX_FIELD_BYTES: usize = 2048;
const FRONTEND_RATE_LIMIT: usize = 12;
const FRONTEND_RATE_WINDOW: Duration = Duration::from_secs(10);

const SENSITIVE_ASSIGNMENT_WORDS: [&str; 11] = [
    "autologin_password",
    "autologin_email",
    "authorization",
    "password",
    "passwd",
    "secret",
    "token",
    "api_key",
    "apikey",
    "cookie",
    "email",
];

pub fn launcher_log_path(root: &Path) -> PathBuf {
    LauncherLayout::new(root).launcher_log_file()
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FrontendErrorReport {
    kind: String,
    message: String,
    #[serde(default)]
    stack: Option<String>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    line: Option<u32>,
    #[serde(default)]
    column: Option<u32>,
}

#[derive(Debug, Default)]
struct Sink {
    active: Option<RotatingLog>,
    frontend_events: VecDeque<Instant>,
}

/// One process-wide event sink bound to the live launcher root.
#[derive(Debug)]
pub struct LauncherLog {
    paths: Arc<AppPaths>,
    sink: Mutex<Sink>,
}

impl LauncherLog {
    pub fn new(paths: Arc<AppPaths>) -> Self {
        Self {
            paths,
            sink: Mutex::new(Sink::default()),
        }
    }

    fn lock_sink(&self, nonblocking: bool) -> io::Result<std::sync::MutexGuard<'_, Sink>> {
        if nonblocking {
            return self.sink.try_lock().map_err(|_| {
                io::Error::new(io::ErrorKind::WouldBlock, "launcher runtime log is busy")
            });
        }
        Ok(self
            .sink
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()))
    }

    pub fn record(&self, level: &str, event: &str, fields: &[(&str, &str)]) -> io::Result<()> {
        self.write(level, event, fields, MAX_EVENT_BYTES, false, false)
    }

    fn record_nonblocking(
        &self,
        level: &str,
        event: &str,
        fields: &[(&str, &str)],
    ) -> io::Result<()> {
        self.write(level, event, fields, MAX_EVENT_BYTES, false, true)
    }

    fn write(
        &self,
        level: &str,
        event: &str,
        fields: &[(&str, &str)],
        max_bytes: usize,
        rate_limit_frontend: bool,
        nonblocking: bool,
    ) -> io::Result<()> {
        // First-run setup is intentionally silent on disk. This check happens
        // before locking or creating any folder, and is re-read on every event.
        if self.paths.needs_setup() {
            return Ok(());
        }
        let mut sink = self.lock_sink(nonblocking)?;
        let now = Instant::now();
        if rate_limit_frontend {
            while sink
                .frontend_events
                .front()
                .is_some_and(|started| now.duration_since(*started) >= FRONTEND_RATE_WINDOW)
            {
                sink.frontend_events.pop_front();
            }
            if sink.frontend_events.len() >= FRONTEND_RATE_LIMIT {
                return Ok(());
            }
        }
        let line = format_event(level, event, fields, max_bytes);
        if sink.active.is_none() {
            let path = launcher_log_path(&self.paths.root());
            sink.active = Some(RotatingLog::with_limits(
                &path,
                LAUNCHER_LOG_MAX_BYTES,
                LAUNCHER_LOG_MAX_ROTATIONS,
            )?);
        }
        if rate_limit_frontend {
            sink.frontend_events.push_back(now);
        }
        let active = sink
            .active
            .as_mut()
            .ok_or_else(|| io::Error::other("launcher runtime log is unavailable"))?;
        active.write_line(&line)
    }

    pub fn startup(&self, source: LauncherRootSource) -> io::Result<()> {
        let root = self.paths.root().to_string_lossy().into_owned();
        let operating_system = crate::diagnostics::os_version();
        let elevated = if crate::paths::is_process_elevated() {
            "yes"
        } else {
            "no"
        };
        let source_label = serde_json::to_value(source)
            .ok()
            .and_then(|value| value.as_str().map(str::to_owned))
            .unwrap_or_else(|| format!("{source:?}"));
        self.record(
            "INFO",
            "startup",
            &[
                ("version", env!("CARGO_PKG_VERSION")),
                ("os", operating_system.as_str()),
                ("root_source", source_label.as_str()),
                ("root", root.as_str()),
                ("elevated", elevated),
            ],
        )
    }

    pub fn frontend_error(&self, report: &FrontendErrorReport) -> io::Result<()> {
        if self.paths.needs_setup() {
            return Ok(());
        }
        let kind = clipped_redacted(&report.kind, 48);
        let message = clipped_redacted(&report.message, 512);
        let stack = clipped_redacted(report.stack.as_deref().unwrap_or(""), 1150);
        let source = clipped_redacted(report.source.as_deref().unwrap_or(""), 160);
        let line = report
            .line
            .map(|value| value.to_string())
            .unwrap_or_default();
        let column = report
            .column
            .map(|value| value.to_string())
            .unwrap_or_default();
        self.write(
            "ERROR",
            "frontend.error",
            &[
                ("kind", kind.as_str()),
                ("message", message.as_str()),
                ("stack", stack.as_str()),
                ("source", source.as_str()),
                ("line", line.as_str()),
                ("column", column.as_str()),
            ],
            MAX_FRONTEND_EVENT_BYTES,
            true,
            false,
        )
    }
}

static PROCESS_LOG: OnceLock<LauncherLog> = OnceLock::new();

/// Bind the process-wide sink once. Repeated calls keep the first live root.
pub fn install_for_paths(paths: Arc<AppPaths>) -> &'static LauncherLog {
    PROCESS_LOG.get_or_init(|| LauncherLog::new(paths))
}

pub(crate) fn process_log() -> Option<&'static LauncherLog> {
    PROCESS_LOG.get()
}

pub(crate) fn record_process(level: &str, event: &str, fields: &[(&str, &str)]) {
    if let Some(log) = PROCESS_LOG.get() {
        let _ = log.record(level, event, fields);
    }
}

fn record_process_nonblocking(level: &str, event: &str, fields: &[(&str, &str)]) {
    if let Some(log) = PROCESS_LOG.get() {
        // A panic inside the logger itself must not deadlock the panic hook.
        let _ = log.record_nonblocking(level, event, fields);
    }
}

pub(crate) fn record_startup(source: LauncherRootSource) {
    if let Some(log) = PROCESS_LOG.get() {
        let _ = log.startup(source);
    }
}

pub(crate) fn record_command_failure(
    command: &str,
    error: &SessionCommandError,
    context: &[(&str, &str)],
) {
    let retryable = if error.retryable { "true" } else { "false" };
    let requires_elevation = if error.requires_elevation {
        "true"
    } else {
        "false"
    };
    let detail = error.detail.as_deref().unwrap_or("");
    let mut fields = Vec::with_capacity(context.len() + 7);
    fields.push(("command", command));
    fields.extend_from_slice(context);
    fields.push(("error.code", error.code.as_str()));
    fields.push(("error.message", error.message.as_str()));
    fields.push(("error.detail", detail));
    fields.push(("error.retryable", retryable));
    fields.push(("error.requires_elevation", requires_elevation));
    record_process("ERROR", "command.failed", &fields);
}

pub(crate) fn record_game_early_exit(instance_id: &str, exit_code: Option<i32>, uptime_ms: u128) {
    let exit_code = exit_code
        .map(|value| value.to_string())
        .unwrap_or_else(|| "unknown".to_owned());
    let uptime = uptime_ms.to_string();
    record_process(
        "WARN",
        "game.early_exit",
        &[
            ("instance_id", instance_id),
            ("exit_code", exit_code.as_str()),
            ("uptime_ms", uptime.as_str()),
        ],
    );
}

/// Install the process panic hook exactly once. Release builds keep Cargo's
/// standard unwind profile, so this runs before the previous hook unwinds the
/// panicking thread.
pub fn install_panic_hook() {
    static PANIC_HOOK: Once = Once::new();
    PANIC_HOOK.call_once(|| {
        let previous = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            let payload = info.payload();
            let message = if let Some(value) = payload.downcast_ref::<&str>() {
                (*value).to_owned()
            } else if let Some(value) = payload.downcast_ref::<String>() {
                value.clone()
            } else {
                "non-string panic payload".to_owned()
            };
            let location = info
                .location()
                .map(|location| {
                    format!(
                        "{}:{}:{}",
                        location.file(),
                        location.line(),
                        location.column()
                    )
                })
                .unwrap_or_else(|| "unknown".to_owned());
            record_process_nonblocking(
                "ERROR",
                "rust.panic",
                &[
                    ("panic.message", message.as_str()),
                    ("panic.location", location.as_str()),
                ],
            );
            previous(info);
        }));
    });
}

#[tauri::command]
pub fn log_frontend_error(
    report: FrontendErrorReport,
    paths: State<'_, Arc<AppPaths>>,
) -> Result<(), SessionCommandError> {
    if paths.needs_setup() {
        return Ok(());
    }
    if let Some(log) = PROCESS_LOG.get() {
        // Frontend recovery must never fail because optional logging failed.
        let _ = log.frontend_error(&report);
    }
    Ok(())
}

fn clean_token(value: &str) -> String {
    value
        .chars()
        .take(64)
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-') {
                character
            } else {
                '_'
            }
        })
        .collect()
}

fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    const SUFFIX: &str = "...[truncated]";
    if max_bytes <= SUFFIX.len() {
        return SUFFIX[..max_bytes].to_owned();
    }
    let mut end = max_bytes - SUFFIX.len();
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut output = String::with_capacity(end + SUFFIX.len());
    output.push_str(&text[..end]);
    output.push_str(SUFFIX);
    output
}

fn clipped_redacted(value: &str, max_bytes: usize) -> String {
    let bounded = truncate_utf8(value, max_bytes.saturating_mul(2).max(128));
    let redacted = redact_sensitive_values(&bounded);
    truncate_utf8(&redacted, max_bytes)
}

fn format_event(level: &str, event: &str, fields: &[(&str, &str)], max_bytes: usize) -> String {
    let mut line = format!(
        "{} level={} event={}",
        Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        clean_token(level),
        clean_token(event)
    );
    for (key, value) in fields {
        let key = clean_token(key);
        let value = clipped_redacted(value, MAX_FIELD_BYTES);
        let quoted = serde_json::to_string(&value).unwrap_or_else(|_| "\"\"".to_owned());
        line.push(' ');
        line.push_str(&key);
        line.push('=');
        line.push_str(&quoted);
    }
    truncate_utf8(&line, max_bytes)
}

fn is_sensitive_word_at(input: &str, lower: &str, index: usize) -> Option<usize> {
    if index > 0 && input.as_bytes()[index - 1].is_ascii_alphanumeric() {
        return None;
    }
    for word in SENSITIVE_ASSIGNMENT_WORDS {
        if lower[index..].starts_with(word) {
            let end = index + word.len();
            let next = input.as_bytes().get(end).copied().unwrap_or(0);
            if next.is_ascii_alphanumeric() || next == b'_' {
                return None;
            }
            return Some(end);
        }
    }
    None
}

fn sensitive_assignment_range(input: &str, lower: &str, index: usize) -> Option<(usize, usize)> {
    let key_end = is_sensitive_word_at(input, lower, index)?;
    let bytes = input.as_bytes();
    let mut cursor = key_end;
    while bytes
        .get(cursor)
        .is_some_and(|byte| byte.is_ascii_whitespace())
    {
        cursor += 1;
    }
    if !matches!(bytes.get(cursor).copied(), Some(b':' | b'=')) {
        return None;
    }
    cursor += 1;
    while bytes
        .get(cursor)
        .is_some_and(|byte| byte.is_ascii_whitespace())
    {
        cursor += 1;
    }
    if cursor >= bytes.len() {
        return None;
    }
    let (value_start, value_end) = if matches!(bytes[cursor], b'"' | b'\'') {
        let quote = bytes[cursor];
        let start = cursor + 1;
        let mut end = start;
        while end < bytes.len() && bytes[end] != quote && !matches!(bytes[end], b'\r' | b'\n') {
            end += 1;
        }
        (start, end)
    } else {
        let start = cursor;
        let mut end = start;
        while end < bytes.len() {
            let byte = bytes[end];
            if byte.is_ascii_whitespace()
                || matches!(byte, b',' | b';' | b')' | b'}' | b']' | b'&' | b'"' | b'\'')
            {
                break;
            }
            end += 1;
        }
        (start, end)
    };
    if value_end <= value_start || input[value_start..].starts_with("[REDACTED") {
        return None;
    }
    Some((value_start, value_end))
}

fn redact_assignments(input: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let mut output = String::with_capacity(input.len() + 16);
    let mut copied_until = 0;
    let mut index = 0;
    while index < input.len() {
        if let Some((start, end)) = sensitive_assignment_range(input, &lower, index) {
            output.push_str(&input[copied_until..start]);
            output.push_str("[REDACTED]");
            copied_until = end;
            index = end;
            continue;
        }
        let Some(character) = input[index..].chars().next() else {
            break;
        };
        index += character.len_utf8();
    }
    output.push_str(&input[copied_until..]);
    output
}

fn bearer_token_range(input: &str, lower: &str, index: usize) -> Option<(usize, usize)> {
    const WORD: &str = "bearer";
    if !lower[index..].starts_with(WORD) {
        return None;
    }
    if index > 0 && input.as_bytes()[index - 1].is_ascii_alphanumeric() {
        return None;
    }
    let bytes = input.as_bytes();
    let mut cursor = index + WORD.len();
    let next = bytes.get(cursor).copied().unwrap_or(0);
    if !next.is_ascii_whitespace() {
        return None;
    }
    while bytes
        .get(cursor)
        .is_some_and(|byte| byte.is_ascii_whitespace())
    {
        cursor += 1;
    }
    let start = cursor;
    while cursor < bytes.len() {
        let byte = bytes[cursor];
        if byte.is_ascii_whitespace()
            || matches!(byte, b',' | b';' | b')' | b'}' | b']' | b'&' | b'"' | b'\'')
        {
            break;
        }
        cursor += 1;
    }
    if cursor <= start || input[start..].starts_with("[REDACTED") {
        return None;
    }
    Some((start, cursor))
}

fn redact_bearer_tokens(input: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let mut output = String::with_capacity(input.len() + 16);
    let mut copied_until = 0;
    let mut index = 0;
    while index < input.len() {
        if let Some((start, end)) = bearer_token_range(input, &lower, index) {
            output.push_str(&input[copied_until..start]);
            output.push_str("[REDACTED]");
            copied_until = end;
            index = end;
            continue;
        }
        let Some(character) = input[index..].chars().next() else {
            break;
        };
        index += character.len_utf8();
    }
    output.push_str(&input[copied_until..]);
    output
}

fn is_email_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(byte, b'.' | b'_' | b'%' | b'+' | b'-' | b'@' | b'!' | b'#')
}

fn redact_email_tokens(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut output = String::with_capacity(input.len() + 16);
    let mut copied_until = 0;
    let mut index = 0;
    while index < bytes.len() {
        if !is_email_token_byte(bytes[index]) {
            index += 1;
            continue;
        }
        let start = index;
        while index < bytes.len() && is_email_token_byte(bytes[index]) {
            index += 1;
        }
        let token = &input[start..index];
        let Some(at) = token.find('@') else {
            continue;
        };
        let domain = &token[at + 1..];
        if at > 0 && domain.contains('.') && !domain.ends_with('.') {
            output.push_str(&input[copied_until..start]);
            output.push_str("[REDACTED_EMAIL]");
            copied_until = index;
        }
    }
    output.push_str(&input[copied_until..]);
    output
}

/// Redact common credential assignments, bearer values, and email tokens.
/// The output still contains the field name so diagnostics can see why the
/// original value was removed while the value itself is not persisted.
pub(crate) fn redact_sensitive_values(input: &str) -> String {
    let bearer_free = redact_bearer_tokens(input);
    let assignment_free = redact_assignments(&bearer_free);
    redact_email_tokens(&assignment_free)
}

#[cfg(test)]
mod tests {
    use super::{
        FRONTEND_RATE_LIMIT, LAUNCHER_LOG_MAX_BYTES, LauncherLog, MAX_FRONTEND_EVENT_BYTES,
        launcher_log_path, redact_sensitive_values,
    };
    use crate::session_service::AppPaths;
    use std::fs;
    use std::sync::Arc;
    use tempfile::tempdir;

    #[test]
    fn runtime_log_keeps_one_mebibyte_files_and_only_two_rotations() {
        let temp = tempdir().unwrap();
        let paths = Arc::new(AppPaths::new(temp.path().to_path_buf(), false));
        let log = LauncherLog::new(paths);
        let payload = "x".repeat(1000);
        for index in 0..3400 {
            let message = format!("rotation-{index:04}-{payload}");
            log.record("INFO", "test.rotation", &[("message", message.as_str())])
                .unwrap();
        }
        let path = launcher_log_path(temp.path());
        let active_length = fs::metadata(&path).unwrap().len();
        assert!(
            active_length <= LAUNCHER_LOG_MAX_BYTES,
            "active log was {active_length} bytes"
        );
        for generation in 1..=2 {
            let rotated = path.with_file_name(format!("launcher.log.{generation}"));
            let length = fs::metadata(&rotated).unwrap().len();
            assert!(
                length <= LAUNCHER_LOG_MAX_BYTES,
                "{rotated:?} was {length} bytes"
            );
        }
        assert!(!path.with_file_name("launcher.log.3").exists());
        let active = fs::read_to_string(&path).unwrap();
        assert!(active.contains("rotation-3399-"));
    }

    #[test]
    fn needs_setup_guard_writes_nothing_until_a_root_is_activated() {
        let temp = tempdir().unwrap();
        let pending = temp.path().join("pending-root");
        let active = temp.path().join("active-root");
        let paths = Arc::new(AppPaths::new(pending.clone(), true));
        let log = LauncherLog::new(Arc::clone(&paths));
        log.startup(crate::paths::LauncherRootSource::Unconfigured)
            .unwrap();
        log.record("ERROR", "test.guarded", &[("reason", "setup pending")])
            .unwrap();
        log.frontend_error(&super::FrontendErrorReport {
            kind: "test".to_owned(),
            message: "must not write".to_owned(),
            stack: None,
            source: None,
            line: None,
            column: None,
        })
        .unwrap();
        assert!(
            !pending.exists(),
            "setup must not create its suggested root"
        );
        assert_eq!(
            fs::read_dir(temp.path()).unwrap().count(),
            0,
            "no log files or folders may be written while setup is pending"
        );

        assert!(paths.activate_initial_root(active.clone()));
        log.record("INFO", "test.configured", &[("ready", "yes")])
            .unwrap();
        let contents = fs::read_to_string(launcher_log_path(&active)).unwrap();
        assert!(contents.contains("event=test.configured"));
        assert!(!pending.exists());
    }

    #[test]
    fn frontend_events_are_bounded_single_line_redacted_and_rate_limited() {
        let temp = tempdir().unwrap();
        let paths = Arc::new(AppPaths::new(temp.path().to_path_buf(), false));
        let log = LauncherLog::new(paths);
        for index in 0..(FRONTEND_RATE_LIMIT + 4) {
            log.frontend_error(&super::FrontendErrorReport {
                kind: "unhandledRejection".to_owned(),
                message: format!(
                    "Request {index} failed: Authorization: Bearer top-secret-{index} password=hunter2 player@example.com"
                ),
                stack: Some(format!("Error: boom\n    at render (app.js:1)\n{}", "y".repeat(4000))),
                source: Some("app.js".to_owned()),
                line: Some(12),
                column: Some(3),
            })
            .unwrap();
        }
        let contents = fs::read_to_string(launcher_log_path(temp.path())).unwrap();
        assert_eq!(
            contents.matches("event=frontend.error").count(),
            FRONTEND_RATE_LIMIT
        );
        for line in contents.lines() {
            assert!(
                line.len() <= MAX_FRONTEND_EVENT_BYTES,
                "frontend event exceeded cap: {} bytes",
                line.len()
            );
        }
        for secret in ["top-secret-", "hunter2", "player@example.com"] {
            assert!(!contents.contains(secret), "frontend log leaked {secret}");
        }
        assert!(contents.contains("event=frontend.error"));
        assert!(contents.contains("...[truncated]"));
    }

    #[test]
    fn redaction_removes_credentials_but_keeps_actionable_context() {
        let redacted = redact_sensitive_values(
            "Authorization: Bearer abc.def password=hunter2 token=xyz email=player@example.com api_key=key123 normal-context",
        );
        for secret in ["abc.def", "hunter2", "xyz", "player@example.com", "key123"] {
            assert!(!redacted.contains(secret), "leaked {secret}: {redacted}");
        }
        assert!(redacted.contains("normal-context"));
        assert!(redacted.contains("[REDACTED]"));
    }
}
