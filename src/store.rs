use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

const DEFAULT_TTL: Duration = Duration::from_secs(15 * 60);

#[derive(Clone, Debug)]
pub struct ResultStore {
    root: PathBuf,
    ttl: Duration,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct StoredResult {
    created_at_ms: u128,
    pub value: Value,
    pub cwd: PathBuf,
    pub cwd_source: String,
}

#[derive(Debug, Deserialize)]
struct LegacyStoredResult {
    created_at_ms: u128,
    value: Value,
}

impl ResultStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            ttl: DEFAULT_TTL,
        }
    }

    pub fn default_temp() -> Self {
        Self::new(std::env::temp_dir().join("nushell-mcp-tool-results"))
    }

    pub fn put(&self, value: &Value, cwd: &Path, cwd_source: &str) -> io::Result<String> {
        self.cleanup();
        fs::create_dir_all(&self.root)?;

        let result_id = format!("run_{}", Uuid::new_v4());
        let stored = StoredResult {
            created_at_ms: now_ms(),
            value: value.clone(),
            cwd: cwd.to_path_buf(),
            cwd_source: cwd_source.to_string(),
        };
        fs::write(self.path_for(&result_id), serde_json::to_vec(&stored)?)?;

        Ok(result_id)
    }

    pub fn get(&self, result_id: &str) -> io::Result<Option<StoredResult>> {
        if !is_valid_result_id(result_id) {
            return Ok(None);
        }

        let path = self.path_for(result_id);
        let raw = match fs::read(&path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };

        let stored: StoredResult = match serde_json::from_slice(&raw) {
            Ok(stored) => stored,
            Err(error) => {
                if let Ok(legacy) = serde_json::from_slice::<LegacyStoredResult>(&raw) {
                    let _ = legacy.created_at_ms;
                    let _ = legacy.value;
                    let _ = fs::remove_file(path);
                    return Ok(None);
                }

                return Err(io::Error::new(io::ErrorKind::InvalidData, error));
            }
        };
        if now_ms().saturating_sub(stored.created_at_ms) > self.ttl.as_millis() {
            let _ = fs::remove_file(path);
            return Ok(None);
        }

        Ok(Some(stored))
    }

    fn path_for(&self, result_id: &str) -> PathBuf {
        self.root.join(format!("{result_id}.json"))
    }

    fn cleanup(&self) {
        let Ok(entries) = fs::read_dir(&self.root) else {
            return;
        };

        let now = SystemTime::now();
        for entry in entries.flatten() {
            let path = entry.path();
            if !is_json_file(&path) {
                continue;
            }

            let expired = entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .map(|modified| now.duration_since(modified).unwrap_or_default() > self.ttl)
                .unwrap_or(true);

            if expired {
                let _ = fs::remove_file(path);
            }
        }
    }
}

impl Default for ResultStore {
    fn default() -> Self {
        Self::default_temp()
    }
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

fn is_valid_result_id(result_id: &str) -> bool {
    let Some(uuid) = result_id.strip_prefix("run_") else {
        return false;
    };

    uuid.len() == 36
        && uuid
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
}

fn is_json_file(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension == "json")
}
