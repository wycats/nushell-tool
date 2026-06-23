use crate::runner::{CwdSource, NuPageInput, NuRunInput, NuRunner};
use rmcp::{
    ServerHandler, ServiceExt,
    handler::server::wrapper::Parameters,
    model::{CallToolResult, Implementation, JsonObject, Meta, ServerCapabilities, ServerInfo},
    schemars, tool, tool_handler, tool_router,
    transport::stdio,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;

const CODEX_SANDBOX_STATE_META_CAPABILITY: &str = "codex/sandbox-state-meta";
const CODEX_SANDBOX_CWD_FIELD: &str = "sandboxCwd";
const INSTRUCTIONS: &str = "Use nu_run for call-scoped Nushell execution. Pass caller data only in args and access it as $args inside the script. If cwd is omitted under Codex, the server uses Codex sandbox metadata as the working directory. Use nu_page when a result includes next_page.";

#[derive(Clone, Debug)]
pub struct NushellMcpServer {
    runner: NuRunner,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct NuRunParams {
    /// Nushell source code to evaluate.
    script: String,
    /// JSON-compatible caller data exposed inside the script as `$args`.
    #[serde(default)]
    args: Map<String, Value>,
    /// Working directory for this call. Defaults to Codex sandbox metadata when available, then the server startup cwd.
    cwd: Option<String>,
    /// Maximum execution time in milliseconds.
    #[schemars(range(min = 1))]
    timeout_ms: Option<u64>,
    /// Maximum table/list rows returned in the first response.
    #[schemars(range(min = 1))]
    row_limit: Option<usize>,
    /// Maximum scalar/text bytes returned inline.
    #[schemars(range(min = 1))]
    byte_limit: Option<usize>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct NuPageParams {
    /// Opaque result handle returned by `nu_run`.
    result_id: String,
    /// Row or byte offset to read from.
    offset: Option<usize>,
    /// Maximum rows or bytes to return.
    #[schemars(range(min = 1))]
    limit: Option<usize>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct NuScopeParams {
    /// Optional regex filter matched against command name or description.
    find: Option<String>,
    /// Maximum command records to return.
    #[schemars(range(min = 1))]
    limit: Option<usize>,
}

impl NushellMcpServer {
    pub fn new() -> Self {
        Self {
            runner: NuRunner::new(),
        }
    }
}

impl Default for NushellMcpServer {
    fn default() -> Self {
        Self::new()
    }
}

#[tool_router]
impl NushellMcpServer {
    #[tool(
        description = "Evaluate a call-scoped Nushell script with canonical $args binding and bounded structured output."
    )]
    fn nu_run(&self, Parameters(params): Parameters<NuRunParams>, meta: Meta) -> CallToolResult {
        structured(self.runner.run(params.into_input(&meta)))
    }

    #[tool(
        description = "Fetch a page from a prior nu_run result using its explicit result_id handle."
    )]
    fn nu_page(&self, Parameters(params): Parameters<NuPageParams>) -> CallToolResult {
        structured(self.runner.page(params.into()))
    }

    #[tool(
        description = "Report the configured Nushell executable, Nu version, platform, and server version."
    )]
    fn nu_version(&self) -> CallToolResult {
        structured(self.runner.version())
    }

    #[tool(
        description = "Return structured Nushell command metadata from `scope commands`, optionally filtered by name/description."
    )]
    fn nu_scope(
        &self,
        Parameters(params): Parameters<NuScopeParams>,
        meta: Meta,
    ) -> CallToolResult {
        structured(self.runner.run(params.into_input(&meta)))
    }
}

#[tool_handler]
impl ServerHandler for NushellMcpServer {
    fn get_info(&self) -> ServerInfo {
        let mut capabilities = ServerCapabilities::builder().enable_tools().build();
        capabilities.experimental = Some(BTreeMap::from([(
            CODEX_SANDBOX_STATE_META_CAPABILITY.to_string(),
            JsonObject::new(),
        )]));

        ServerInfo::new(capabilities)
            .with_server_info(Implementation::new(
                "nushell-mcp-tool",
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(INSTRUCTIONS)
    }
}

pub async fn serve_stdio() -> anyhow::Result<()> {
    let service = NushellMcpServer::new().serve(stdio()).await?;
    service.waiting().await?;
    Ok(())
}

fn structured(envelope: Value) -> CallToolResult {
    CallToolResult::structured(envelope)
}

impl NuRunParams {
    fn into_input(self, meta: &Meta) -> NuRunInput {
        let (cwd, cwd_source) = resolve_cwd(self.cwd.map(PathBuf::from), meta);
        NuRunInput {
            script: self.script,
            args: self.args,
            cwd,
            cwd_source,
            timeout_ms: self.timeout_ms,
            row_limit: self.row_limit,
            byte_limit: self.byte_limit,
        }
    }
}

impl From<NuPageParams> for NuPageInput {
    fn from(params: NuPageParams) -> Self {
        Self {
            result_id: params.result_id,
            offset: params.offset,
            limit: params.limit,
        }
    }
}

impl NuScopeParams {
    fn into_input(self, meta: &Meta) -> NuRunInput {
        let find = self.find.unwrap_or_default();
        let limit = self.limit.unwrap_or(25).max(1);
        let (cwd, cwd_source) = resolve_cwd(None, meta);
        let script = if find.is_empty() {
            "scope commands | first $args.limit"
        } else {
            "scope commands | where name =~ $args.find or description =~ $args.find | first $args.limit"
        };

        let mut args = Map::new();
        args.insert("find".to_string(), Value::String(find));
        args.insert("limit".to_string(), json!(limit));

        NuRunInput {
            script: script.to_string(),
            args,
            cwd,
            cwd_source,
            timeout_ms: None,
            row_limit: Some(limit),
            byte_limit: None,
        }
    }
}

fn resolve_cwd(cwd: Option<PathBuf>, meta: &Meta) -> (Option<PathBuf>, Option<CwdSource>) {
    if cwd.is_some() {
        return (cwd, Some(CwdSource::ToolArgument));
    }

    match codex_sandbox_cwd(meta) {
        Some(cwd) => (Some(cwd), Some(CwdSource::CodexSandboxState)),
        None => (None, None),
    }
}

fn codex_sandbox_cwd(meta: &Meta) -> Option<PathBuf> {
    let sandbox_state = meta.0.get(CODEX_SANDBOX_STATE_META_CAPABILITY)?;
    let cwd = sandbox_state
        .get(CODEX_SANDBOX_CWD_FIELD)
        .or_else(|| sandbox_state.get("sandbox_cwd"))?
        .as_str()?;
    parse_host_cwd(cwd)
}

fn parse_host_cwd(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    if trimmed.starts_with("file://") {
        return parse_file_uri_cwd(trimmed);
    }

    let path = PathBuf::from(trimmed);
    path.is_absolute().then_some(path)
}

fn parse_file_uri_cwd(uri: &str) -> Option<PathBuf> {
    let body = uri.strip_prefix("file://")?;
    let path_text = if cfg!(windows) {
        windows_file_uri_path(body)
    } else {
        body
    };
    let decoded = percent_decode_utf8(path_text)?;
    let path = PathBuf::from(decoded);
    path.is_absolute().then_some(path)
}

fn windows_file_uri_path(body: &str) -> &str {
    if let Some(rest) = body.strip_prefix('/') {
        if rest.as_bytes().get(1) == Some(&b':') {
            return rest;
        }
    }

    body
}

fn percent_decode_utf8(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;

    while index < bytes.len() {
        match bytes[index] {
            b'%' => {
                let high = hex_value(*bytes.get(index + 1)?)?;
                let low = hex_value(*bytes.get(index + 2)?)?;
                decoded.push((high << 4) | low);
                index += 3;
            }
            byte => {
                decoded.push(byte);
                index += 1;
            }
        }
    }

    String::from_utf8(decoded).ok()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta_with_sandbox_cwd(cwd: Value) -> Meta {
        let mut meta = Map::new();
        meta.insert(
            CODEX_SANDBOX_STATE_META_CAPABILITY.to_string(),
            json!({ CODEX_SANDBOX_CWD_FIELD: cwd }),
        );
        Meta(meta)
    }

    #[test]
    fn resolves_explicit_cwd_before_codex_metadata() {
        let explicit = std::env::current_dir().expect("current dir");
        let meta = meta_with_sandbox_cwd(json!("/metadata/workspace"));

        let (cwd, source) = resolve_cwd(Some(explicit.clone()), &meta);

        assert_eq!(cwd, Some(explicit));
        assert_eq!(source, Some(CwdSource::ToolArgument));
    }

    #[test]
    fn advertises_codex_sandbox_state_meta_capability() {
        let info = NushellMcpServer::new().get_info();

        assert!(
            info.capabilities.experimental.as_ref().is_some_and(
                |experimental| experimental.contains_key(CODEX_SANDBOX_STATE_META_CAPABILITY)
            )
        );
    }

    #[test]
    fn resolves_codex_sandbox_cwd_file_uri() {
        let (expected, uri) = if cfg!(windows) {
            (
                PathBuf::from("C:/workspace with spaces"),
                "file:///C:/workspace%20with%20spaces",
            )
        } else {
            (
                PathBuf::from("/tmp/workspace with spaces"),
                "file:///tmp/workspace%20with%20spaces",
            )
        };
        let meta = meta_with_sandbox_cwd(json!(uri));

        let (cwd, source) = resolve_cwd(None, &meta);

        assert_eq!(cwd.as_deref(), Some(expected.as_path()));
        assert_eq!(source, Some(CwdSource::CodexSandboxState));
    }

    #[test]
    fn ignores_relative_codex_sandbox_cwd() {
        let meta = meta_with_sandbox_cwd(json!("relative/workspace"));

        let (cwd, source) = resolve_cwd(None, &meta);

        assert_eq!(cwd, None);
        assert_eq!(source, None);
    }
}
