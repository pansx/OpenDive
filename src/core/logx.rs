use std::fs::OpenOptions;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

static LOG_FILE: OnceLock<Mutex<Option<std::fs::File>>> = OnceLock::new();
static LOG_PATH: OnceLock<String> = OnceLock::new();
static LOG_TO_STDERR: AtomicBool = AtomicBool::new(false);

pub fn set_log_to_stderr(enabled: bool) {
    LOG_TO_STDERR.store(enabled, Ordering::Relaxed);
}

pub fn init(path: Option<&str>) {
    let resolved = path
        .map(|s| s.to_string())
        .or_else(|| {
            std::env::current_exe().ok().and_then(|p| {
                p.parent()
                    .map(|dir| dir.join("opendive.log").to_string_lossy().to_string())
            })
        })
        .unwrap_or_else(|| "opendive.log".to_string());

    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&resolved)
        .ok();
    let _ = LOG_PATH.set(resolved);
    let _ = LOG_FILE.set(Mutex::new(file));
}

pub fn log_path() -> &'static str {
    LOG_PATH.get().map(|s| s.as_str()).unwrap_or("opendive.log")
}

fn redact_prefix(input: &str, prefix: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find(prefix) {
        out.push_str(&rest[..pos + prefix.len()]);
        let after = &rest[pos + prefix.len()..];
        let end = after
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | '}' | ']'))
            .unwrap_or(after.len());
        out.push_str("[REDACTED]");
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

fn redact(msg: &str) -> String {
    let step1 = redact_prefix(msg, "Bearer ");
    redact_prefix(&step1, "odk_")
}

pub fn info(tag: &str, msg: &str) {
    emit("INFO", tag, msg);
}

pub fn warn(tag: &str, msg: &str) {
    emit("WARN", tag, msg);
}

pub fn error(tag: &str, msg: &str) {
    emit("ERR ", tag, msg);
}

fn emit(level: &str, tag: &str, msg: &str) {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let h = (secs / 3600) % 24;
    let m = (secs / 60) % 60;
    let s = secs % 60;
    let clean = redact(msg);
    let line = format!(
        "[{:02}:{:02}:{:02} UTC] [{}] [{}] {}",
        h, m, s, level, tag, clean
    );
    if LOG_TO_STDERR.load(Ordering::Relaxed) {
        let _ = writeln!(std::io::stderr(), "{}", line);
    } else {
        let _ = writeln!(std::io::stdout(), "{}", line);
    }
    if let Some(lock) = LOG_FILE.get() {
        if let Ok(mut guard) = lock.lock() {
            if let Some(f) = guard.as_mut() {
                let _ = writeln!(f, "{}", line);
                let _ = f.flush();
            }
        }
    }
}
