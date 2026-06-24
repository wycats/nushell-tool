use crate::store::ResultStore;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const DEFAULT_ROW_LIMIT: usize = 100;
const DEFAULT_BYTE_LIMIT: usize = 65_536;
const DEFAULT_TIMEOUT_MS: u64 = 30_000;

#[derive(Clone, Debug)]
pub struct NuRunner {
    nu_path: String,
    workspace_root: PathBuf,
    store: ResultStore,
}

#[derive(Debug, Deserialize)]
pub struct NuRunInput {
    pub script: String,
    #[serde(default)]
    pub args: Map<String, Value>,
    pub cwd: Option<PathBuf>,
    pub cwd_source: Option<CwdSource>,
    pub timeout_ms: Option<u64>,
    pub row_limit: Option<usize>,
    pub byte_limit: Option<usize>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CwdSource {
    ToolArgument,
    CodexSandboxState,
    ServerStartupCwd,
}

impl CwdSource {
    fn as_str(self) -> &'static str {
        match self {
            Self::ToolArgument => "tool_argument",
            Self::CodexSandboxState => "codex_sandbox_state",
            Self::ServerStartupCwd => "server_startup_cwd",
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct NuPageInput {
    pub result_id: String,
    pub offset: Option<usize>,
    pub limit: Option<usize>,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct EffectiveLimits {
    pub row_limit: usize,
    pub byte_limit: usize,
}

#[derive(Debug)]
struct ProcessResult {
    exit_code: Option<i32>,
    stdout: String,
    stderr: String,
    timed_out: bool,
    duration_ms: u128,
}

struct ResultProvenance {
    cwd: PathBuf,
    cwd_source: CwdSource,
}

impl NuRunner {
    pub fn new() -> Self {
        Self {
            nu_path: std::env::var("NU_MCP_NU_PATH").unwrap_or_else(|_| "nu".to_string()),
            workspace_root: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            store: ResultStore::default(),
        }
    }

    pub fn with_store(store: ResultStore) -> Self {
        Self {
            store,
            ..Self::new()
        }
    }

    pub fn run(&self, input: NuRunInput) -> Value {
        let started = Instant::now();
        let limits = normalize_limits(input.row_limit, input.byte_limit);
        let (cwd, cwd_source) = self.resolve_cwd(input.cwd, input.cwd_source);
        let timeout = Duration::from_millis(input.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS).max(1));

        if input.script.trim().is_empty() {
            return failure(
                "eval_error",
                "script must not be empty",
                &cwd,
                cwd_source,
                started.elapsed().as_millis(),
                limits,
                FailureExtras::default(),
            );
        }

        match self.run_inner(
            &input.script,
            &input.args,
            &cwd,
            cwd_source,
            timeout,
            limits,
        ) {
            Ok(result) => result,
            Err(error) => failure(
                "internal_error",
                &error.to_string(),
                &cwd,
                cwd_source,
                started.elapsed().as_millis(),
                limits,
                FailureExtras::default(),
            ),
        }
    }

    pub fn page(&self, input: NuPageInput) -> Value {
        let started = Instant::now();
        let stored = match self.store.get(&input.result_id) {
            Ok(Some(stored)) => stored,
            Ok(None) => {
                return failure_without_provenance(
                    "not_found",
                    &format!("result_id not found or expired: {}", input.result_id),
                    started.elapsed().as_millis(),
                    normalize_limits(None, None),
                    FailureExtras::default(),
                );
            }
            Err(error) => {
                return failure_without_provenance(
                    "internal_error",
                    &error.to_string(),
                    started.elapsed().as_millis(),
                    normalize_limits(None, None),
                    FailureExtras::default(),
                );
            }
        };

        let limit = input.limit.unwrap_or(DEFAULT_ROW_LIMIT).max(1);
        let offset = input.offset.unwrap_or(0);
        let limits = page_limits(&stored.value, limit);
        let (output, result_id) =
            self.shape_output(&stored.value, limits, offset, Some(&input.result_id), None);

        json!({
            "ok": true,
            "result_id": result_id,
            "cwd": stored.cwd,
            "cwd_source": stored.cwd_source,
            "duration_ms": started.elapsed().as_millis(),
            "limits": limits,
            "output": output
        })
    }

    pub fn version(&self) -> Value {
        let proc = run_nu_process(
            &self.nu_path,
            &["--version"],
            &self.workspace_root,
            Duration::from_secs(5),
            &[],
        );

        let nu_version = proc
            .map(|result| result.stdout.trim().to_string())
            .unwrap_or_else(|error| format!("unavailable: {error}"));

        json!({
            "nu_path": self.nu_path,
            "nu_version": nu_version,
            "platform": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "server_startup_cwd": self.workspace_root,
            "server_version": env!("CARGO_PKG_VERSION")
        })
    }

    fn resolve_cwd(
        &self,
        cwd: Option<PathBuf>,
        cwd_source: Option<CwdSource>,
    ) -> (PathBuf, CwdSource) {
        match cwd {
            Some(cwd) => (cwd, cwd_source.unwrap_or(CwdSource::ToolArgument)),
            None => (self.workspace_root.clone(), CwdSource::ServerStartupCwd),
        }
    }

    fn run_inner(
        &self,
        script: &str,
        args: &Map<String, Value>,
        cwd: &PathBuf,
        cwd_source: CwdSource,
        timeout: Duration,
        limits: EffectiveLimits,
    ) -> io::Result<Value> {
        let tempdir = tempfile::Builder::new()
            .prefix("nushell-mcp-tool-")
            .tempdir()?;
        let args_path = tempdir.path().join("args.json");
        let wrapper_path = tempdir.path().join("run.nu");

        fs::write(&args_path, serde_json::to_vec(args)?)?;
        fs::write(&wrapper_path, build_wrapper(script))?;

        let args_path_value = args_path.to_string_lossy().to_string();
        let proc = run_nu_process(
            &self.nu_path,
            &[
                "--no-config-file",
                "--no-history",
                wrapper_path.to_string_lossy().as_ref(),
            ],
            cwd,
            timeout,
            &[("NU_MCP_ARGS_PATH", args_path_value.as_str())],
        )?;

        if proc.timed_out {
            return Ok(failure(
                "timeout",
                &format!("nu execution exceeded {}ms", timeout.as_millis()),
                cwd,
                cwd_source,
                proc.duration_ms,
                limits,
                FailureExtras {
                    stdout_preview: preview(&proc.stdout, limits.byte_limit),
                    stderr_preview: preview(&proc.stderr, limits.byte_limit),
                    ..FailureExtras::default()
                },
            ));
        }

        if proc.exit_code != Some(0) {
            return Ok(failure(
                classify_nu_failure(&proc.stderr),
                first_line(&proc.stderr)
                    .unwrap_or("nu execution failed")
                    .trim(),
                cwd,
                cwd_source,
                proc.duration_ms,
                limits,
                FailureExtras {
                    exit_code: proc.exit_code,
                    stdout_preview: preview(&proc.stdout, limits.byte_limit),
                    stderr_preview: preview(&proc.stderr, limits.byte_limit),
                },
            ));
        }

        let value: Value = match parse_nu_json(&proc.stdout) {
            Ok(value) => value,
            Err(message) => {
                return Ok(failure(
                    "serialization_error",
                    &message,
                    cwd,
                    cwd_source,
                    proc.duration_ms,
                    limits,
                    FailureExtras {
                        stdout_preview: preview(&proc.stdout, limits.byte_limit),
                        stderr_preview: preview(&proc.stderr, limits.byte_limit),
                        ..FailureExtras::default()
                    },
                ));
            }
        };

        if let Some(native_exit) = detect_native_exit(&value) {
            return Ok(failure(
                "native_exit",
                &format!("native command exited with code {}", native_exit.exit_code),
                cwd,
                cwd_source,
                proc.duration_ms,
                limits,
                FailureExtras {
                    exit_code: Some(native_exit.exit_code),
                    stdout_preview: preview(native_exit.stdout, limits.byte_limit),
                    stderr_preview: preview(native_exit.stderr, limits.byte_limit),
                },
            ));
        }

        let provenance = ResultProvenance {
            cwd: cwd.clone(),
            cwd_source,
        };
        let (output, result_id) = self.shape_output(&value, limits, 0, None, Some(&provenance));
        Ok(json!({
            "ok": true,
            "result_id": result_id,
            "cwd": cwd,
            "cwd_source": cwd_source,
            "duration_ms": proc.duration_ms,
            "limits": limits,
            "output": output
        }))
    }

    fn shape_output(
        &self,
        value: &Value,
        limits: EffectiveLimits,
        offset: usize,
        existing_result_id: Option<&str>,
        provenance: Option<&ResultProvenance>,
    ) -> (Value, Option<String>) {
        match value {
            Value::Array(items) => {
                self.shape_list(items, limits, offset, existing_result_id, provenance)
            }
            Value::String(text) => {
                self.shape_text(text, limits, offset, existing_result_id, provenance)
            }
            Value::Object(_) => {
                self.shape_record(value, limits, offset, existing_result_id, provenance)
            }
            _ => (json!({ "kind": "scalar", "value": value }), None),
        }
    }

    fn shape_list(
        &self,
        items: &[Value],
        limits: EffectiveLimits,
        offset: usize,
        existing_result_id: Option<&str>,
        provenance: Option<&ResultProvenance>,
    ) -> (Value, Option<String>) {
        let end = offset.saturating_add(limits.row_limit).min(items.len());
        let rows = if offset >= items.len() {
            vec![]
        } else {
            items[offset..end].to_vec()
        };
        let has_more = end < items.len();
        let result_id = if has_more {
            existing_result_id.map(str::to_string).or_else(|| {
                let provenance = provenance.expect("new pageable result requires provenance");
                self.store
                    .put(
                        &Value::Array(items.to_vec()),
                        &provenance.cwd,
                        provenance.cwd_source.as_str(),
                    )
                    .expect("failed to store pageable result")
                    .into()
            })
        } else {
            existing_result_id.map(str::to_string)
        };

        let mut output = if is_table(items) {
            json!({
                "kind": "table",
                "columns": table_columns(items),
                "rows": rows,
                "page": {
                    "offset": offset,
                    "limit": limits.row_limit,
                    "returned": rows.len(),
                    "has_more": has_more
                }
            })
        } else {
            json!({
                "kind": "list",
                "items": rows,
                "page": {
                    "offset": offset,
                    "limit": limits.row_limit,
                    "returned": rows.len(),
                    "has_more": has_more
                }
            })
        };

        if has_more {
            if let Some(result_id) = &result_id {
                output["next_page"] = next_page(result_id, end, limits.row_limit);
            }
        }

        (output, result_id)
    }

    fn shape_text(
        &self,
        text: &str,
        limits: EffectiveLimits,
        offset: usize,
        existing_result_id: Option<&str>,
        provenance: Option<&ResultProvenance>,
    ) -> (Value, Option<String>) {
        let byte_length = text.len();
        let truncated = offset.saturating_add(limits.byte_limit) < byte_length;

        if offset == 0 && !truncated {
            return (
                json!({
                    "kind": "text",
                    "value": text,
                    "truncated": false,
                    "byte_length": byte_length
                }),
                None,
            );
        }

        let result_id = existing_result_id.map(str::to_string).or_else(|| {
            let provenance = provenance.expect("new pageable result requires provenance");
            self.store
                .put(
                    &Value::String(text.to_string()),
                    &provenance.cwd,
                    provenance.cwd_source.as_str(),
                )
                .expect("failed to store pageable result")
                .into()
        });
        let mut output = json!({
            "kind": "text",
            "preview": slice_utf8_by_bytes(text, offset, limits.byte_limit),
            "truncated": truncated,
            "byte_length": byte_length
        });

        if truncated {
            if let Some(result_id) = &result_id {
                output["next_page"] =
                    next_page(result_id, offset + limits.byte_limit, limits.byte_limit);
            }
        }

        (output, result_id)
    }

    fn shape_record(
        &self,
        value: &Value,
        limits: EffectiveLimits,
        offset: usize,
        existing_result_id: Option<&str>,
        provenance: Option<&ResultProvenance>,
    ) -> (Value, Option<String>) {
        let encoded = serde_json::to_string(value).expect("serde_json::Value should serialize");
        if encoded.len() <= limits.byte_limit && offset == 0 {
            return (
                json!({
                    "kind": "record",
                    "value": value
                }),
                None,
            );
        }

        let result_id = existing_result_id.map(str::to_string).or_else(|| {
            let provenance = provenance.expect("new pageable result requires provenance");
            self.store
                .put(value, &provenance.cwd, provenance.cwd_source.as_str())
                .expect("failed to store pageable result")
                .into()
        });
        let truncated = offset.saturating_add(limits.byte_limit) < encoded.len();
        let mut output = json!({
            "kind": "json",
            "preview": slice_utf8_by_bytes(&encoded, offset, limits.byte_limit),
            "truncated": truncated,
            "byte_length": encoded.len()
        });

        if truncated {
            if let Some(result_id) = &result_id {
                output["next_page"] =
                    next_page(result_id, offset + limits.byte_limit, limits.byte_limit);
            }
        }

        (output, result_id)
    }
}

impl Default for NuRunner {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Default)]
struct FailureExtras {
    exit_code: Option<i32>,
    stdout_preview: Option<String>,
    stderr_preview: Option<String>,
}

struct NativeExit<'a> {
    exit_code: i32,
    stdout: &'a str,
    stderr: &'a str,
}

fn build_wrapper(script: &str) -> String {
    [
        "let args = (open $env.NU_MCP_ARGS_PATH)",
        "let __nu_mcp_output = do {",
        script,
        "}",
        "$__nu_mcp_output | to json --raw",
    ]
    .join("\n")
}

fn run_nu_process(
    nu_path: &str,
    args: &[&str],
    cwd: &PathBuf,
    timeout: Duration,
    envs: &[(&str, &str)],
) -> io::Result<ProcessResult> {
    let started = Instant::now();
    let mut command = Command::new(nu_path);
    command
        .args(args)
        .current_dir(cwd)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    for (key, value) in envs {
        command.env(key, value);
    }

    let mut child = command.spawn()?;
    let mut timed_out = false;

    loop {
        if child.try_wait()?.is_some() {
            break;
        }

        if started.elapsed() >= timeout {
            timed_out = true;
            let _ = child.kill();
            break;
        }

        thread::sleep(Duration::from_millis(10));
    }

    let output = child.wait_with_output()?;
    Ok(ProcessResult {
        exit_code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        timed_out,
        duration_ms: started.elapsed().as_millis(),
    })
}

fn parse_nu_json(stdout: &str) -> Result<Value, String> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Ok(Value::Null);
    }

    serde_json::from_str(trimmed).map_err(|error| format!("nu output was not valid JSON: {error}"))
}

fn detect_native_exit(value: &Value) -> Option<NativeExit<'_>> {
    let object = value.as_object()?;
    let exit_code = object.get("exit_code")?.as_i64()?;
    if exit_code == 0 {
        return None;
    }

    Some(NativeExit {
        exit_code: exit_code as i32,
        stdout: object.get("stdout").and_then(Value::as_str).unwrap_or(""),
        stderr: object.get("stderr").and_then(Value::as_str).unwrap_or(""),
    })
}

fn normalize_limits(row_limit: Option<usize>, byte_limit: Option<usize>) -> EffectiveLimits {
    EffectiveLimits {
        row_limit: row_limit.unwrap_or(DEFAULT_ROW_LIMIT).max(1),
        byte_limit: byte_limit.unwrap_or(DEFAULT_BYTE_LIMIT).max(1),
    }
}

fn page_limits(value: &Value, limit: usize) -> EffectiveLimits {
    match value {
        Value::Array(_) => EffectiveLimits {
            row_limit: limit,
            byte_limit: DEFAULT_BYTE_LIMIT,
        },
        Value::String(_) | Value::Object(_) => EffectiveLimits {
            row_limit: DEFAULT_ROW_LIMIT,
            byte_limit: limit,
        },
        _ => normalize_limits(None, None),
    }
}

fn failure(
    kind: &str,
    message: &str,
    cwd: &PathBuf,
    cwd_source: CwdSource,
    duration_ms: u128,
    limits: EffectiveLimits,
    extras: FailureExtras,
) -> Value {
    let mut value = json!({
        "ok": false,
        "kind": kind,
        "message": message,
        "cwd": cwd,
        "cwd_source": cwd_source,
        "duration_ms": duration_ms,
        "limits": limits
    });

    add_failure_extras(&mut value, extras);
    value
}

fn failure_without_provenance(
    kind: &str,
    message: &str,
    duration_ms: u128,
    limits: EffectiveLimits,
    extras: FailureExtras,
) -> Value {
    let mut value = json!({
        "ok": false,
        "kind": kind,
        "message": message,
        "duration_ms": duration_ms,
        "limits": limits
    });

    add_failure_extras(&mut value, extras);
    value
}

fn add_failure_extras(value: &mut Value, extras: FailureExtras) {
    if let Some(exit_code) = extras.exit_code {
        value["exit_code"] = json!(exit_code);
    }
    if let Some(stdout_preview) = extras.stdout_preview {
        value["stdout_preview"] = json!(stdout_preview);
    }
    if let Some(stderr_preview) = extras.stderr_preview {
        value["stderr_preview"] = json!(stderr_preview);
    }
}

fn classify_nu_failure(stderr: &str) -> &'static str {
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("nu::parser") || lower.contains("nu::compile") || lower.contains("parse") {
        "parse_error"
    } else {
        "eval_error"
    }
}

fn preview(value: &str, byte_limit: usize) -> Option<String> {
    if value.is_empty() {
        None
    } else {
        Some(slice_utf8_by_bytes(value, 0, byte_limit))
    }
}

fn first_line(value: &str) -> Option<&str> {
    value.trim().lines().next()
}

fn is_table(items: &[Value]) -> bool {
    !items.is_empty() && items.iter().all(Value::is_object)
}

fn table_columns(items: &[Value]) -> Vec<String> {
    let mut columns = BTreeSet::new();
    for item in items {
        if let Some(object) = item.as_object() {
            columns.extend(object.keys().cloned());
        }
    }
    columns.into_iter().collect()
}

fn next_page(result_id: &str, offset: usize, limit: usize) -> Value {
    json!({
        "tool": "nu_page",
        "arguments": {
            "result_id": result_id,
            "offset": offset,
            "limit": limit
        }
    })
}

fn slice_utf8_by_bytes(value: &str, offset: usize, limit: usize) -> String {
    if limit == 0 || offset >= value.len() {
        return String::new();
    }

    let mut start = offset.min(value.len());
    while start < value.len() && !value.is_char_boundary(start) {
        start += 1;
    }

    let mut end = start.saturating_add(limit).min(value.len());
    while end > start && !value.is_char_boundary(end) {
        end -= 1;
    }

    value[start..end].to_string()
}
