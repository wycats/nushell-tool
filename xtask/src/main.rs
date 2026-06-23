use anyhow::{Context, Result, anyhow, bail, ensure};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("smoke-mcp") => {
            ensure_no_extra_args(args)?;
            smoke_mcp()
        }
        Some("__serve-mcp") => {
            ensure_no_extra_args(args)?;
            serve_mcp()
        }
        Some(command) => bail!("unknown xtask command: {command}"),
        None => {
            eprintln!("usage: cargo run -p xtask -- smoke-mcp");
            Ok(())
        }
    }
}

fn smoke_mcp() -> Result<()> {
    let repo_root = repo_root();
    let server_path = std::env::current_exe().context("failed to resolve current xtask binary")?;

    let mut client = McpClient::spawn(&server_path, &repo_root)?;
    let initialize = client.request(
        "initialize",
        json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {
                "name": "nushell-mcp-tool-xtask",
                "version": env!("CARGO_PKG_VERSION")
            }
        }),
    )?;
    require_experimental_capability(&initialize, "codex/sandbox-state-meta")?;
    client.notify("notifications/initialized", json!({}))?;

    let tools = client.request("tools/list", json!({}))?;
    let tool_names = tool_names(&tools)?;
    for expected in ["nu_page", "nu_run", "nu_scope", "nu_version"] {
        ensure!(
            tool_names.iter().any(|name| name == expected),
            "tools/list did not include {expected}; saw {}",
            tool_names.join(", ")
        );
    }

    let version = structured_tool_result(&client.call_tool("nu_version", json!({}), None)?)?;
    let nu_version = version
        .get("nu_version")
        .and_then(Value::as_str)
        .unwrap_or("unavailable");

    let metadata = json!({
        "codex/sandbox-state-meta": {
            "sandboxCwd": repo_root.to_string_lossy()
        }
    });
    let run = structured_tool_result(&client.call_tool(
        "nu_run",
        json!({
            "script": "{marker: $args.marker, pwd: (pwd)}",
            "args": {
                "marker": "metadata-smoke"
            },
            "timeout_ms": 5_000
        }),
        Some(metadata.clone()),
    )?)?;
    ensure!(
        run.get("ok") == Some(&Value::Bool(true)),
        "nu_run failed: {run}"
    );
    ensure!(
        run.get("cwd_source").and_then(Value::as_str) == Some("codex_sandbox_state"),
        "nu_run did not use Codex sandbox cwd metadata: {run}"
    );
    require_same_path(
        run.get("cwd").and_then(Value::as_str),
        &repo_root,
        "nu_run cwd",
    )?;
    ensure!(
        run.pointer("/output/value/marker").and_then(Value::as_str) == Some("metadata-smoke"),
        "nu_run did not preserve structured args: {run}"
    );
    require_same_path(
        run.pointer("/output/value/pwd").and_then(Value::as_str),
        &repo_root,
        "nu_run pwd",
    )?;

    let first_page = structured_tool_result(&client.call_tool(
        "nu_run",
        json!({
            "script": "1..5 | each { |n| {n: $n, label: $\"row-($n)\"} }",
            "row_limit": 2,
            "timeout_ms": 5_000
        }),
        Some(metadata.clone()),
    )?)?;
    ensure!(
        first_page.pointer("/output/kind").and_then(Value::as_str) == Some("table"),
        "paginated nu_run did not return a table: {first_page}"
    );
    ensure!(
        first_page
            .pointer("/output/rows")
            .and_then(Value::as_array)
            .is_some_and(|rows| rows.len() == 2),
        "first page did not contain two rows: {first_page}"
    );
    let next_page_arguments = first_page
        .pointer("/output/next_page/arguments")
        .cloned()
        .ok_or_else(|| {
            anyhow!("first page did not include a nu_page continuation: {first_page}")
        })?;
    let second_page =
        structured_tool_result(&client.call_tool("nu_page", next_page_arguments, None)?)?;
    ensure!(
        second_page
            .pointer("/output/rows")
            .and_then(Value::as_array)
            .is_some_and(|rows| rows.len() == 2),
        "second page did not contain two rows: {second_page}"
    );
    ensure!(
        second_page
            .pointer("/output/page/offset")
            .and_then(Value::as_u64)
            == Some(2),
        "second page did not start at offset 2: {second_page}"
    );

    let scope = structured_tool_result(&client.call_tool(
        "nu_scope",
        json!({
            "find": "^open$",
            "limit": 1
        }),
        Some(metadata),
    )?)?;
    ensure!(
        scope.get("ok") == Some(&Value::Bool(true)),
        "nu_scope failed: {scope}"
    );
    ensure!(
        scope.pointer("/output/rows/0/name").and_then(Value::as_str) == Some("open"),
        "nu_scope did not return command metadata for open: {scope}"
    );

    client.shutdown()?;

    println!("smoke-mcp ok");
    println!("  server: {} __serve-mcp", server_path.display());
    println!("  tools: {}", tool_names.join(", "));
    println!("  cwd_source: codex_sandbox_state");
    println!("  cwd: {}", repo_root.display());
    println!("  nu_version: {nu_version}");

    Ok(())
}

fn serve_mcp() -> Result<()> {
    tokio::runtime::Runtime::new()?.block_on(nushell_mcp_tool::mcp::serve_stdio())
}

fn ensure_no_extra_args(args: impl Iterator<Item = String>) -> Result<()> {
    let extra: Vec<_> = args.collect();
    ensure!(
        extra.is_empty(),
        "unexpected extra arguments: {}",
        extra.join(" ")
    );
    Ok(())
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask manifest has a parent directory")
        .to_path_buf()
}

fn require_experimental_capability(response: &Value, capability: &str) -> Result<()> {
    ensure_no_json_rpc_error(response)?;
    ensure!(
        response
            .pointer("/result/capabilities/experimental")
            .and_then(Value::as_object)
            .is_some_and(|experimental| experimental.contains_key(capability)),
        "initialize response did not advertise experimental capability {capability}: {response}"
    );
    Ok(())
}

fn tool_names(response: &Value) -> Result<Vec<String>> {
    ensure_no_json_rpc_error(response)?;
    let tools = response
        .pointer("/result/tools")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("tools/list response did not include tools: {response}"))?;

    Ok(tools
        .iter()
        .filter_map(|tool| tool.get("name").and_then(Value::as_str))
        .map(str::to_string)
        .collect())
}

fn structured_tool_result(response: &Value) -> Result<Value> {
    ensure_no_json_rpc_error(response)?;
    if let Some(value) = response.pointer("/result/structuredContent") {
        return Ok(value.clone());
    }

    let text = response
        .pointer("/result/content/0/text")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("tool response did not include structured content: {response}"))?;
    serde_json::from_str(text).context("tool text content was not valid JSON")
}

fn ensure_no_json_rpc_error(response: &Value) -> Result<()> {
    if let Some(error) = response.get("error") {
        bail!("JSON-RPC error response: {error}");
    }
    Ok(())
}

fn require_same_path(actual: Option<&str>, expected: &Path, label: &str) -> Result<()> {
    let actual = actual.ok_or_else(|| anyhow!("{label} was missing"))?;
    let actual = normalize_path(Path::new(actual));
    let expected = normalize_path(expected);
    ensure!(
        actual == expected,
        "{label} mismatch: expected {}, got {}",
        expected.display(),
        actual.display()
    );
    Ok(())
}

fn normalize_path(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

struct McpClient {
    child: Child,
    stdin: ChildStdin,
    responses: Receiver<Result<Value, String>>,
    next_id: u64,
}

impl McpClient {
    fn spawn(server_path: &Path, cwd: &Path) -> Result<Self> {
        let mut child = Command::new(server_path)
            .arg("__serve-mcp")
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .with_context(|| format!("failed to spawn {}", server_path.display()))?;

        let stdin = child.stdin.take().context("server stdin was not piped")?;
        let stdout = child.stdout.take().context("server stdout was not piped")?;
        let responses = spawn_stdout_reader(stdout);

        Ok(Self {
            child,
            stdin,
            responses,
            next_id: 1,
        })
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        write_message(
            &mut self.stdin,
            &json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": method,
                "params": params
            }),
        )?;

        let response = self
            .responses
            .recv_timeout(Duration::from_secs(10))
            .with_context(|| format!("timed out waiting for response to {method}"))?
            .map_err(|error| anyhow!("failed to read response for {method}: {error}"))?;
        ensure!(
            response.get("id").and_then(Value::as_u64) == Some(id),
            "response id mismatch for {method}: {response}"
        );
        Ok(response)
    }

    fn notify(&mut self, method: &str, params: Value) -> Result<()> {
        write_message(
            &mut self.stdin,
            &json!({
                "jsonrpc": "2.0",
                "method": method,
                "params": params
            }),
        )
    }

    fn call_tool(&mut self, name: &str, arguments: Value, meta: Option<Value>) -> Result<Value> {
        let mut params = json!({
            "name": name,
            "arguments": arguments
        });
        if let Some(meta) = meta {
            params["_meta"] = meta;
        }
        self.request("tools/call", params)
    }

    fn shutdown(mut self) -> Result<()> {
        let _ = self.request("shutdown", json!({}));
        let _ = self.notify("notifications/exit", json!({}));
        drop(self.stdin);

        let started = Instant::now();
        loop {
            if self.child.try_wait()?.is_some() {
                return Ok(());
            }

            if started.elapsed() > Duration::from_secs(2) {
                self.child.kill()?;
                let _ = self.child.wait();
                return Ok(());
            }

            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

fn write_message(writer: &mut impl Write, value: &Value) -> Result<()> {
    serde_json::to_writer(&mut *writer, value)?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    Ok(())
}

fn spawn_stdout_reader(stdout: ChildStdout) -> Receiver<Result<Value, String>> {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        loop {
            match read_message(&mut reader) {
                Ok(response) => {
                    if sender.send(Ok(response)).is_err() {
                        break;
                    }
                }
                Err(error) => {
                    let _ = sender.send(Err(error.to_string()));
                    break;
                }
            }
        }
    });
    receiver
}

fn read_message(reader: &mut impl BufRead) -> Result<Value> {
    let mut line = String::new();
    let bytes = reader.read_line(&mut line)?;
    ensure!(bytes != 0, "server closed stdout before sending a response");
    serde_json::from_str(line.trim_end()).context("MCP response line was not valid JSON")
}
