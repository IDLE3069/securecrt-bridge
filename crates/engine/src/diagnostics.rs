//! Local lifecycle diagnostics. Never log entry descriptors or terminal contents.
use std::{io::Write, sync::Mutex};

static LOG_LOCK: Mutex<()> = Mutex::new(());

// Do not format the whole error chain: it can contain paths, payloads and
// localized messages from the host. Keep only known structured details.
pub fn summary(error: &anyhow::Error) -> String {
    if let Some(phase) = error.downcast_ref::<scb_core::http::RequestPhase>() {
        return match error.downcast_ref::<std::io::Error>() {
            Some(io) => format!("{phase}: I/O {:?}", io.kind()),
            None => phase.to_string(),
        };
    }
    if let Some(call) = error.downcast_ref::<crate::dispatch::CallFailure>() {
        call.to_string()
    } else if let Some(com) = error.downcast_ref::<windows::core::Error>() {
        format!("HRESULT=0x{:08X}", com.code().0)
    } else if let Some(io) = error.downcast_ref::<std::io::Error>() {
        format!("I/O {:?}", io.kind())
    } else if let Some(json) = error.downcast_ref::<serde_json::Error>() {
        format!(
            "JSON {:?} at {}:{}",
            json.classify(),
            json.line(),
            json.column()
        )
    } else {
        "operation failed".into()
    }
}

fn log_path() -> std::path::PathBuf {
    #[cfg(test)]
    {
        static DIRECTORY: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
        DIRECTORY
            .get_or_init(|| {
                let path = std::env::temp_dir().join(format!(
                    "scb-engine-tests-{}-{}",
                    std::process::id(),
                    scb_core::id()
                ));
                std::fs::create_dir_all(&path).unwrap();
                path
            })
            .join("diagnostics.log")
    }
    #[cfg(not(test))]
    {
        scb_core::data_dir().join("diagnostics.log")
    }
}

pub fn write(message: &str) {
    let Ok(_lock) = LOG_LOCK.lock() else { return };
    let path = log_path();
    // Keep the previous segment instead of deleting the only evidence.
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 256 * 1024) {
        let previous = path.with_extension("log.1");
        let _ = std::fs::remove_file(&previous);
        let _ = std::fs::rename(&path, previous);
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(
            file,
            "{} pid={} version={} {}",
            scb_core::now_ms(),
            std::process::id(),
            scb_core::VERSION,
            message.replace(['\r', '\n'], " ")
        );
    }
}

#[cfg(test)]
pub fn read() -> String {
    std::fs::read_to_string(log_path()).unwrap()
}

pub struct Trace(pub String);
impl Trace {
    pub fn new() -> Self {
        Self(scb_core::id())
    }
    pub fn event(&self, stage: &str, detail: &str) {
        write(&format!("engine={} stage={} {}", self.0, stage, detail));
    }
    pub fn checked<T>(
        &self,
        stage: &str,
        result: windows::core::Result<T>,
    ) -> windows::core::Result<T> {
        result.inspect_err(|error| {
            self.event(stage, &format!("failed: HRESULT=0x{:08X}", error.code().0))
        })
    }
}
