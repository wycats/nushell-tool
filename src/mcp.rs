use crate::runner::{NuPageInput, NuRunInput, NuRunner};
use rmcp::{
    ServerHandler, ServiceExt, handler::server::wrapper::Parameters, model::CallToolResult,
    schemars, tool, tool_handler, tool_router, transport::stdio,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::path::PathBuf;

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
    /// Working directory for this call. Defaults to the server workspace root.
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
    fn nu_run(&self, Parameters(params): Parameters<NuRunParams>) -> CallToolResult {
        structured(self.runner.run(params.into()))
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
    fn nu_scope(&self, Parameters(params): Parameters<NuScopeParams>) -> CallToolResult {
        structured(self.runner.run(params.into()))
    }
}

#[tool_handler(
    name = "nushell-mcp-tool",
    version = "0.1.0",
    instructions = "Use nu_run for call-scoped Nushell execution. Pass caller data only in args and access it as $args inside the script. Use nu_page when a result includes next_page."
)]
impl ServerHandler for NushellMcpServer {}

pub async fn serve_stdio() -> anyhow::Result<()> {
    let service = NushellMcpServer::new().serve(stdio()).await?;
    service.waiting().await?;
    Ok(())
}

fn structured(envelope: Value) -> CallToolResult {
    CallToolResult::structured(envelope)
}

impl From<NuRunParams> for NuRunInput {
    fn from(params: NuRunParams) -> Self {
        Self {
            script: params.script,
            args: params.args,
            cwd: params.cwd.map(PathBuf::from),
            timeout_ms: params.timeout_ms,
            row_limit: params.row_limit,
            byte_limit: params.byte_limit,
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

impl From<NuScopeParams> for NuRunInput {
    fn from(params: NuScopeParams) -> Self {
        let find = params.find.unwrap_or_default();
        let limit = params.limit.unwrap_or(25).max(1);
        let script = if find.is_empty() {
            "scope commands | first $args.limit"
        } else {
            "scope commands | where name =~ $args.find or description =~ $args.find | first $args.limit"
        };

        let mut args = Map::new();
        args.insert("find".to_string(), Value::String(find));
        args.insert("limit".to_string(), json!(limit));

        Self {
            script: script.to_string(),
            args,
            cwd: None,
            timeout_ms: None,
            row_limit: Some(limit),
            byte_limit: None,
        }
    }
}
