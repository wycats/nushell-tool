use anyhow::{Context, Result, anyhow, bail, ensure};
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PLUGIN_NAME: &str = "nushell-mcp-tool";
const MCP_SERVER_NAME: &str = "nushell";
const SERVER_BINARY_NAME: &str = "nushell-mcp-tool";
const CODEX_SANDBOX_STATE_META_CAPABILITY: &str = "codex/sandbox-state-meta";

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("smoke-mcp") => {
            ensure_no_extra_args(args)?;
            smoke_mcp()
        }
        Some("install-codex-plugin") => {
            ensure_no_extra_args(args)?;
            let install = install_codex_plugin()?;
            print_install_summary(&install);
            Ok(())
        }
        Some("smoke-codex-plugin") => {
            ensure_no_extra_args(args)?;
            smoke_codex_plugin()
        }
        Some("install-local") => {
            ensure_no_extra_args(args)?;
            install_local_command().map(|_| ())
        }
        Some("smoke-local") => {
            ensure_no_extra_args(args)?;
            smoke_local()
        }
        Some("__serve-mcp") => {
            ensure_no_extra_args(args)?;
            serve_mcp()
        }
        Some(command) => bail!("unknown xtask command: {command}"),
        None => {
            eprintln!(
                "usage: cargo run -p xtask -- <smoke-mcp|install-codex-plugin|smoke-codex-plugin|install-local|smoke-local>"
            );
            Ok(())
        }
    }
}

fn smoke_mcp() -> Result<()> {
    let repo_root = repo_root();
    let server_path = std::env::current_exe().context("failed to resolve current xtask binary")?;
    let args = vec!["__serve-mcp".to_string()];
    let client = McpClient::spawn(&server_path, &args, &repo_root)?;
    let smoke = exercise_mcp(client, &repo_root)?;

    println!("smoke-mcp ok");
    println!("  server: {}", command_display(&server_path, &args));
    println!("  tools: {}", smoke.tool_names.join(", "));
    println!("  cwd_source: codex_sandbox_state");
    println!("  cwd: {}", repo_root.display());
    println!("  nu_version: {}", smoke.nu_version);

    Ok(())
}

fn install_codex_plugin_command() -> Result<PluginInstall> {
    let install = install_codex_plugin()?;
    print_install_summary(&install);
    Ok(install)
}

fn smoke_codex_plugin() -> Result<()> {
    let repo_root = repo_root();
    let install = install_codex_plugin_command()?;
    let launch = plugin_mcp_launch(&install)?;
    let client = McpClient::spawn(&launch.command, &launch.args, &launch.cwd)?;
    let smoke = exercise_mcp(client, &repo_root)?;

    println!("smoke-codex-plugin ok");
    println!("  plugin: {}", install.plugin_root.display());
    println!("  mcp_config: {}", install.mcp_config_path.display());
    println!(
        "  server: {}",
        command_display(&launch.command, &launch.args)
    );
    println!("  process_cwd: {}", launch.cwd.display());
    println!("  tools: {}", smoke.tool_names.join(", "));
    println!("  cwd_source: codex_sandbox_state");
    println!("  cwd: {}", repo_root.display());
    println!("  nu_version: {}", smoke.nu_version);

    Ok(())
}

fn install_local_command() -> Result<LocalInstall> {
    let install = install_local()?;
    print_local_install_summary(&install);
    Ok(install)
}

fn smoke_local() -> Result<()> {
    let repo_root = repo_root();
    let local = install_local_command()?;
    let launch = plugin_mcp_launch(&local.install)?;
    let client = McpClient::spawn(&launch.command, &launch.args, &launch.cwd)?;
    let smoke = exercise_mcp(client, &repo_root)?;

    println!("smoke-local ok");
    println!("  plugin: {}", local.install.plugin_root.display());
    println!("  mcp_config: {}", local.install.mcp_config_path.display());
    println!(
        "  server: {}",
        command_display(&launch.command, &launch.args)
    );
    println!("  process_cwd: {}", launch.cwd.display());
    println!("  tools: {}", smoke.tool_names.join(", "));
    println!("  cwd_source: codex_sandbox_state");
    println!("  cwd: {}", repo_root.display());
    println!("  nu_version: {}", smoke.nu_version);

    Ok(())
}

fn install_codex_plugin() -> Result<PluginInstall> {
    let repo_root = repo_root();
    let plugin_root = plugin_root(&repo_root);
    let bin_dir = plugin_root.join("bin");
    let binary_path = bin_dir.join(generated_server_binary_file_name());
    let mcp_config_path = plugin_root.join(".mcp.json");

    ensure!(
        plugin_root.join(".codex-plugin/plugin.json").is_file(),
        "plugin manifest is missing at {}",
        plugin_root.join(".codex-plugin/plugin.json").display()
    );

    run_cargo(&["build", "-p", SERVER_BINARY_NAME], &repo_root)?;

    let target_dir = cargo_target_dir(&repo_root)?;
    let built_binary = target_dir.join("debug").join(server_binary_file_name());
    ensure!(
        built_binary.is_file(),
        "expected built server binary at {}",
        built_binary.display()
    );

    fs::create_dir_all(&bin_dir)
        .with_context(|| format!("failed to create {}", bin_dir.display()))?;
    fs::copy(&built_binary, &binary_path).with_context(|| {
        format!(
            "failed to copy {} to {}",
            built_binary.display(),
            binary_path.display()
        )
    })?;
    cleanup_old_plugin_binaries(&bin_dir, &binary_path);
    write_generated_mcp_config(&mcp_config_path, &binary_path)?;

    Ok(PluginInstall {
        plugin_root,
        binary_path,
        mcp_config_path,
    })
}

fn install_local() -> Result<LocalInstall> {
    let source = install_codex_plugin()?;
    let repo_root = repo_root();
    let metadata = local_plugin_metadata(&repo_root)?;
    let codex_home = codex_home()?;
    let installed_root = codex_home
        .join("plugins")
        .join("cache")
        .join(&metadata.marketplace_name)
        .join(&metadata.plugin_name)
        .join(&metadata.plugin_version);
    let installed_bin_dir = installed_root.join("bin");
    let installed_binary_path = installed_bin_dir.join(
        source
            .binary_path
            .file_name()
            .ok_or_else(|| anyhow!("source plugin binary path had no file name"))?,
    );
    let installed_mcp_config_path = installed_root.join(".mcp.json");

    copy_dir_contents(
        &source.plugin_root.join(".codex-plugin"),
        &installed_root.join(".codex-plugin"),
    )?;
    copy_dir_contents(
        &source.plugin_root.join("skills"),
        &installed_root.join("skills"),
    )?;
    fs::create_dir_all(&installed_bin_dir)
        .with_context(|| format!("failed to create {}", installed_bin_dir.display()))?;
    fs::copy(&source.binary_path, &installed_binary_path).with_context(|| {
        format!(
            "failed to copy {} to {}",
            source.binary_path.display(),
            installed_binary_path.display()
        )
    })?;
    cleanup_old_plugin_binaries(&installed_bin_dir, &installed_binary_path);
    write_generated_mcp_config(&installed_mcp_config_path, &installed_binary_path)?;

    let plugin_id = format!("{}@{}", metadata.plugin_name, metadata.marketplace_name);
    let config_status = codex_plugin_config_status(&codex_home, &plugin_id)?;

    Ok(LocalInstall {
        source,
        install: PluginInstall {
            plugin_root: installed_root,
            binary_path: installed_binary_path,
            mcp_config_path: installed_mcp_config_path,
        },
        plugin_id,
        codex_home,
        config_status,
    })
}

fn write_generated_mcp_config(config_path: &Path, binary_path: &Path) -> Result<()> {
    let config = json!({
        "mcpServers": {
            MCP_SERVER_NAME: {
                "command": binary_path.to_string_lossy(),
                "args": [],
                "cwd": ".",
                "startup_timeout_sec": 60,
                "tool_timeout_sec": 900
            }
        }
    });
    let encoded = format!("{}\n", serde_json::to_string_pretty(&config)?);
    fs::write(config_path, encoded)
        .with_context(|| format!("failed to write {}", config_path.display()))
}

fn plugin_mcp_launch(install: &PluginInstall) -> Result<McpLaunch> {
    let config_text = fs::read_to_string(&install.mcp_config_path)
        .with_context(|| format!("failed to read {}", install.mcp_config_path.display()))?;
    let config: Value = serde_json::from_str(&config_text).with_context(|| {
        format!(
            "generated MCP config was not valid JSON: {}",
            install.mcp_config_path.display()
        )
    })?;
    let server = config
        .pointer(&format!("/mcpServers/{MCP_SERVER_NAME}"))
        .and_then(Value::as_object)
        .ok_or_else(|| {
            anyhow!("generated MCP config did not include mcpServers.{MCP_SERVER_NAME}: {config}")
        })?;
    let command = server
        .get("command")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .ok_or_else(|| anyhow!("generated MCP config did not include a command: {config}"))?;
    ensure!(
        command == install.binary_path,
        "generated MCP config command mismatch: expected {}, got {}",
        install.binary_path.display(),
        command.display()
    );
    let args = server
        .get("args")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .map(|item| {
                    item.as_str()
                        .map(str::to_string)
                        .ok_or_else(|| anyhow!("MCP server arg was not a string: {item}"))
                })
                .collect::<Result<Vec<_>>>()
        })
        .transpose()?
        .unwrap_or_default();
    let cwd = server
        .get("cwd")
        .and_then(Value::as_str)
        .map(|cwd| resolve_config_cwd(&install.plugin_root, cwd))
        .unwrap_or_else(|| install.plugin_root.clone());

    Ok(McpLaunch { command, args, cwd })
}

fn exercise_mcp(mut client: McpClient, repo_root: &Path) -> Result<SmokeResult> {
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
    require_experimental_capability(&initialize, CODEX_SANDBOX_STATE_META_CAPABILITY)?;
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
        .unwrap_or("unavailable")
        .to_string();

    let metadata = json!({
        CODEX_SANDBOX_STATE_META_CAPABILITY: {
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
        repo_root,
        "nu_run cwd",
    )?;
    ensure!(
        run.pointer("/output/value/marker").and_then(Value::as_str) == Some("metadata-smoke"),
        "nu_run did not preserve structured args: {run}"
    );
    require_same_path(
        run.pointer("/output/value/pwd").and_then(Value::as_str),
        repo_root,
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
    require_same_path(
        second_page.get("cwd").and_then(Value::as_str),
        repo_root,
        "nu_page cwd",
    )?;
    ensure!(
        second_page.get("cwd_source").and_then(Value::as_str) == Some("codex_sandbox_state"),
        "nu_page did not preserve original Codex sandbox cwd source: {second_page}"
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

    Ok(SmokeResult {
        tool_names,
        nu_version,
    })
}

fn serve_mcp() -> Result<()> {
    tokio::runtime::Runtime::new()?.block_on(nushell_mcp_tool::mcp::serve_stdio())
}

fn run_cargo(args: &[&str], cwd: &Path) -> Result<()> {
    let status = Command::new(cargo())
        .args(args)
        .current_dir(cwd)
        .status()
        .with_context(|| format!("failed to run cargo {}", args.join(" ")))?;
    ensure!(
        status.success(),
        "cargo {} failed with status {status}",
        args.join(" ")
    );
    Ok(())
}

fn cargo_target_dir(repo_root: &Path) -> Result<PathBuf> {
    let output = Command::new(cargo())
        .args(["metadata", "--format-version", "1", "--no-deps"])
        .current_dir(repo_root)
        .output()
        .context("failed to run cargo metadata")?;
    ensure!(
        output.status.success(),
        "cargo metadata failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let metadata: Value =
        serde_json::from_slice(&output.stdout).context("cargo metadata output was not JSON")?;
    metadata
        .get("target_directory")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .ok_or_else(|| anyhow!("cargo metadata did not include target_directory"))
}

fn cargo() -> String {
    std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string())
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

fn local_plugin_metadata(repo_root: &Path) -> Result<LocalPluginMetadata> {
    let marketplace_path = repo_root.join(".agents/plugins/marketplace.json");
    let marketplace_text = fs::read_to_string(&marketplace_path)
        .with_context(|| format!("failed to read {}", marketplace_path.display()))?;
    let marketplace: Value = serde_json::from_str(&marketplace_text).with_context(|| {
        format!(
            "marketplace JSON was invalid: {}",
            marketplace_path.display()
        )
    })?;
    let marketplace_name = required_string(&marketplace, "/name", &marketplace_path)?;

    let plugin_manifest_path = plugin_root(repo_root).join(".codex-plugin/plugin.json");
    let plugin_manifest_text = fs::read_to_string(&plugin_manifest_path)
        .with_context(|| format!("failed to read {}", plugin_manifest_path.display()))?;
    let plugin_manifest: Value =
        serde_json::from_str(&plugin_manifest_text).with_context(|| {
            format!(
                "plugin manifest JSON was invalid: {}",
                plugin_manifest_path.display()
            )
        })?;
    let plugin_name = required_string(&plugin_manifest, "/name", &plugin_manifest_path)?;
    let plugin_version = required_string(&plugin_manifest, "/version", &plugin_manifest_path)?;

    Ok(LocalPluginMetadata {
        marketplace_name,
        plugin_name,
        plugin_version,
    })
}

fn required_string(value: &Value, pointer: &str, source: &Path) -> Result<String> {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string)
        .ok_or_else(|| anyhow!("{} did not include a string at {pointer}", source.display()))
}

fn codex_home() -> Result<PathBuf> {
    if let Some(home) = non_empty_env_path("CODEX_HOME") {
        return Ok(home);
    }

    let home = if cfg!(windows) {
        non_empty_env_path("USERPROFILE").or_else(|| non_empty_env_path("HOME"))
    } else {
        non_empty_env_path("HOME")
    };

    home.map(|home| home.join(".codex"))
        .ok_or_else(|| anyhow!("could not resolve Codex home from CODEX_HOME or user home"))
}

fn non_empty_env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn codex_plugin_config_status(codex_home: &Path, plugin_id: &str) -> Result<CodexConfigStatus> {
    let config_path = codex_home.join("config.toml");
    let config = match fs::read_to_string(&config_path) {
        Ok(config) => config,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(CodexConfigStatus::ConfigMissing);
        }
        Err(error) => {
            return Err(error).with_context(|| format!("failed to read {}", config_path.display()));
        }
    };

    let header = format!("[plugins.\"{plugin_id}\"]");
    let mut in_section = false;
    for line in config.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            if in_section {
                break;
            }
            in_section = trimmed == header;
            continue;
        }
        if in_section && trimmed == "enabled = true" {
            return Ok(CodexConfigStatus::Enabled);
        }
        if in_section && trimmed.starts_with("enabled") {
            return Ok(CodexConfigStatus::Present);
        }
    }

    if in_section {
        Ok(CodexConfigStatus::Present)
    } else {
        Ok(CodexConfigStatus::Missing)
    }
}

fn copy_dir_contents(source: &Path, destination: &Path) -> Result<()> {
    ensure!(
        source.is_dir(),
        "expected source directory at {}",
        source.display()
    );
    fs::create_dir_all(destination)
        .with_context(|| format!("failed to create {}", destination.display()))?;

    for entry in fs::read_dir(source)
        .with_context(|| format!("failed to read directory {}", source.display()))?
    {
        let entry = entry?;
        let source_path = entry.path();
        let destination_path = destination.join(entry.file_name());
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            copy_dir_contents(&source_path, &destination_path)?;
        } else if file_type.is_file() {
            fs::copy(&source_path, &destination_path).with_context(|| {
                format!(
                    "failed to copy {} to {}",
                    source_path.display(),
                    destination_path.display()
                )
            })?;
        }
    }

    Ok(())
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask manifest has a parent directory")
        .to_path_buf()
}

fn plugin_root(repo_root: &Path) -> PathBuf {
    repo_root.join("plugins").join(PLUGIN_NAME)
}

fn server_binary_file_name() -> String {
    format!("{SERVER_BINARY_NAME}{}", std::env::consts::EXE_SUFFIX)
}

fn generated_server_binary_file_name() -> String {
    format!(
        "{SERVER_BINARY_NAME}-{}{}",
        current_unix_millis(),
        std::env::consts::EXE_SUFFIX
    )
}

fn current_unix_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

fn cleanup_old_plugin_binaries(bin_dir: &Path, current_binary: &Path) {
    let Ok(entries) = fs::read_dir(bin_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path == current_binary || !path.is_file() {
            continue;
        }
        if path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .is_some_and(|stem| stem.starts_with(SERVER_BINARY_NAME))
        {
            let _ = fs::remove_file(path);
        }
    }
}

fn resolve_config_cwd(plugin_root: &Path, cwd: &str) -> PathBuf {
    let cwd = PathBuf::from(cwd);
    if cwd.is_absolute() {
        cwd
    } else {
        plugin_root.join(cwd)
    }
}

fn print_install_summary(install: &PluginInstall) {
    println!("install-codex-plugin ok");
    println!("  plugin: {}", install.plugin_root.display());
    println!("  binary: {}", install.binary_path.display());
    println!("  mcp_config: {}", install.mcp_config_path.display());
}

fn print_local_install_summary(install: &LocalInstall) {
    println!("install-local ok");
    println!("  source_plugin: {}", install.source.plugin_root.display());
    println!(
        "  installed_plugin: {}",
        install.install.plugin_root.display()
    );
    println!("  binary: {}", install.install.binary_path.display());
    println!(
        "  mcp_config: {}",
        install.install.mcp_config_path.display()
    );
    println!("  codex_home: {}", install.codex_home.display());
    println!("  plugin_id: {}", install.plugin_id);
    println!("  config: {}", install.config_status);
    println!(
        "  restart: currently running MCP server processes continue using their startup binary until Codex starts the plugin again"
    );
}

fn command_display(command: &Path, args: &[String]) -> String {
    if args.is_empty() {
        command.display().to_string()
    } else {
        format!("{} {}", command.display(), args.join(" "))
    }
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

struct PluginInstall {
    plugin_root: PathBuf,
    binary_path: PathBuf,
    mcp_config_path: PathBuf,
}

struct LocalInstall {
    source: PluginInstall,
    install: PluginInstall,
    plugin_id: String,
    codex_home: PathBuf,
    config_status: CodexConfigStatus,
}

struct LocalPluginMetadata {
    marketplace_name: String,
    plugin_name: String,
    plugin_version: String,
}

enum CodexConfigStatus {
    Enabled,
    Present,
    Missing,
    ConfigMissing,
}

impl std::fmt::Display for CodexConfigStatus {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Enabled => formatter.write_str("enabled"),
            Self::Present => formatter.write_str("plugin entry present"),
            Self::Missing => formatter.write_str("plugin entry missing"),
            Self::ConfigMissing => formatter.write_str("config.toml missing"),
        }
    }
}

struct McpLaunch {
    command: PathBuf,
    args: Vec<String>,
    cwd: PathBuf,
}

struct SmokeResult {
    tool_names: Vec<String>,
    nu_version: String,
}

struct McpClient {
    child: Child,
    stdin: ChildStdin,
    responses: Receiver<Result<Value, String>>,
    next_id: u64,
}

impl McpClient {
    fn spawn(command: &Path, args: &[String], cwd: &Path) -> Result<Self> {
        let mut child = Command::new(command)
            .args(args)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .with_context(|| {
                format!(
                    "failed to spawn {} from {}",
                    command_display(command, args),
                    cwd.display()
                )
            })?;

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
