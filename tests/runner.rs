use nushell_mcp_tool::runner::{CwdSource, NuPageInput, NuRunInput, NuRunner};
use nushell_mcp_tool::store::ResultStore;
use serde_json::{Map, Value, json};
use std::fs;
use std::time::{SystemTime, UNIX_EPOCH};
use tempfile::TempDir;

fn runner() -> (NuRunner, TempDir) {
    let tempdir = tempfile::Builder::new()
        .prefix("nushell-mcp-tool-test-")
        .tempdir()
        .expect("create tempdir");
    let store = ResultStore::new(tempdir.path().join("results"));
    (NuRunner::with_store(store), tempdir)
}

fn run_input(script: &str) -> NuRunInput {
    NuRunInput {
        script: script.to_string(),
        args: Map::new(),
        cwd: None,
        cwd_source: None,
        timeout_ms: None,
        row_limit: None,
        byte_limit: None,
    }
}

#[test]
fn binds_structured_arguments_through_canonical_args() {
    let (runner, _tempdir) = runner();
    let mut input = run_input("{path: $args.path, pattern: $args.pattern, quote: $args.quote}");
    input.args.insert(
        "path".to_string(),
        json!("docs/rfcs/stage-1/file with spaces.md"),
    );
    input
        .args
        .insert("pattern".to_string(), json!("MCP|Nu.*shell"));
    input.args.insert(
        "quote".to_string(),
        json!("a 'single' and \"double\" quote"),
    );

    let result = runner.run(input);

    assert_eq!(result["ok"], true);
    assert_eq!(result["output"]["kind"], "record");
    assert_eq!(
        result["output"]["value"]["path"],
        "docs/rfcs/stage-1/file with spaces.md"
    );
    assert_eq!(result["output"]["value"]["pattern"], "MCP|Nu.*shell");
    assert_eq!(
        result["output"]["value"]["quote"],
        "a 'single' and \"double\" quote"
    );
}

#[test]
fn reports_cwd_source_from_runner_input() {
    let (runner, _tempdir) = runner();
    let mut input = run_input("'ok'");
    input.cwd = Some(std::env::current_dir().expect("current dir"));
    input.cwd_source = Some(CwdSource::CodexSandboxState);

    let result = runner.run(input);

    assert_eq!(result["ok"], true);
    assert_eq!(result["cwd_source"], "codex_sandbox_state");
}

#[test]
fn returns_bounded_table_output_with_explicit_continuation() {
    let (runner, _tempdir) = runner();
    let mut input = run_input("1..5 | each { |n| {n: $n, label: $\"row-($n)\"} }");
    let cwd = std::env::current_dir().expect("current dir");
    input.cwd = Some(cwd.clone());
    input.cwd_source = Some(CwdSource::CodexSandboxState);
    input.row_limit = Some(2);

    let result = runner.run(input);

    assert_eq!(result["ok"], true);
    assert_eq!(result["output"]["kind"], "table");
    assert!(result["result_id"].as_str().is_some());
    assert_eq!(result["output"]["rows"].as_array().unwrap().len(), 2);
    assert_eq!(result["output"]["page"]["has_more"], true);
    assert_eq!(result["output"]["next_page"]["arguments"]["offset"], 2);

    let page = runner.page(NuPageInput {
        result_id: result["result_id"].as_str().unwrap().to_string(),
        offset: Some(2),
        limit: Some(2),
    });

    assert_eq!(page["ok"], true);
    assert_eq!(page["output"]["kind"], "table");
    assert_eq!(page["output"]["rows"].as_array().unwrap().len(), 2);
    assert_eq!(page["output"]["page"]["offset"], 2);
    assert_eq!(page["limits"]["row_limit"], 2);
    assert_eq!(page["limits"]["byte_limit"], 65_536);
    assert_eq!(page["cwd"], json!(cwd));
    assert_eq!(page["cwd_source"], "codex_sandbox_state");
}

#[test]
fn truncates_scalar_text_by_byte_limit_and_pages_it() {
    let (runner, _tempdir) = runner();
    let mut input = run_input("'abcdef'");
    let cwd = std::env::current_dir().expect("current dir");
    input.cwd = Some(cwd.clone());
    input.cwd_source = Some(CwdSource::ToolArgument);
    input.byte_limit = Some(3);

    let result = runner.run(input);

    assert_eq!(result["ok"], true);
    assert_eq!(result["output"]["kind"], "text");
    assert!(result["result_id"].as_str().is_some());
    assert_eq!(result["output"]["preview"], "abc");
    assert_eq!(result["output"]["truncated"], true);
    assert_eq!(result["output"]["next_page"]["arguments"]["offset"], 3);

    let page = runner.page(NuPageInput {
        result_id: result["result_id"].as_str().unwrap().to_string(),
        offset: Some(3),
        limit: Some(2),
    });

    assert_eq!(page["ok"], true);
    assert_eq!(page["output"]["kind"], "text");
    assert_eq!(page["output"]["preview"], "de");
    assert_eq!(page["limits"]["row_limit"], 100);
    assert_eq!(page["limits"]["byte_limit"], 2);
    assert_eq!(page["cwd"], json!(cwd));
    assert_eq!(page["cwd_source"], "tool_argument");
}

#[test]
fn missing_page_result_omits_execution_provenance() {
    let (runner, _tempdir) = runner();

    let page = runner.page(NuPageInput {
        result_id: "run_00000000-0000-0000-0000-000000000000".to_string(),
        offset: None,
        limit: None,
    });

    assert_eq!(page["ok"], false);
    assert_eq!(page["kind"], "not_found");
    assert!(page.get("cwd").is_none());
    assert!(page.get("cwd_source").is_none());
}

#[test]
fn legacy_page_result_without_provenance_is_unavailable() {
    let tempdir = tempfile::Builder::new()
        .prefix("nushell-mcp-tool-legacy-test-")
        .tempdir()
        .expect("create tempdir");
    let store_root = tempdir.path().join("results");
    fs::create_dir_all(&store_root).expect("create store root");
    let result_id = "run_11111111-1111-1111-1111-111111111111";
    fs::write(
        store_root.join(format!("{result_id}.json")),
        serde_json::to_vec(&json!({
            "created_at_ms": now_ms(),
            "value": [{"n": 1}, {"n": 2}]
        }))
        .expect("serialize legacy result"),
    )
    .expect("write legacy result");
    let runner = NuRunner::with_store(ResultStore::new(store_root));

    let page = runner.page(NuPageInput {
        result_id: result_id.to_string(),
        offset: Some(0),
        limit: Some(1),
    });

    assert_eq!(page["ok"], false);
    assert_eq!(page["kind"], "not_found");
    assert!(page.get("cwd").is_none());
    assert!(page.get("cwd_source").is_none());
}

#[test]
fn classifies_parse_errors() {
    let (runner, _tempdir) = runner();
    let result = runner.run(run_input("let x = [1, 2"));

    assert_eq!(result["ok"], false);
    assert_eq!(result["kind"], "parse_error");
    assert!(
        result["stderr_preview"]
            .as_str()
            .unwrap_or_default()
            .contains("nu::parser")
    );
}

#[test]
fn classifies_evaluation_errors() {
    let (runner, _tempdir) = runner();
    let result = runner.run(run_input("error make {msg: 'boom'}"));

    assert_eq!(result["ok"], false);
    assert_eq!(result["kind"], "eval_error");
    assert!(
        result["stderr_preview"]
            .as_str()
            .unwrap_or_default()
            .contains("boom")
    );
}

#[test]
fn classifies_timeouts() {
    let (runner, _tempdir) = runner();
    let mut input = run_input("sleep 200ms; 'done'");
    input.timeout_ms = Some(50);

    let result = runner.run(input);

    assert_eq!(result["ok"], false);
    assert_eq!(result["kind"], "timeout");
}

#[test]
fn classifies_captured_native_exits() {
    let (runner, _tempdir) = runner();
    let command = if cfg!(windows) {
        r#"^cmd /c "echo stdout && echo stderr 1>&2 && exit 7" | complete"#
    } else {
        r#"^sh -c 'printf stdout; printf stderr >&2; exit 7' | complete"#
    };

    let result = runner.run(run_input(command));

    assert_eq!(result["ok"], false);
    assert_eq!(result["kind"], "native_exit");
    assert_eq!(result["exit_code"], 7);
    assert!(
        result["stdout_preview"]
            .as_str()
            .unwrap_or_default()
            .contains("stdout")
    );
    assert!(
        result["stderr_preview"]
            .as_str()
            .unwrap_or_default()
            .contains("stderr")
    );
}

#[test]
fn reports_nushell_version_metadata() {
    let (runner, _tempdir) = runner();
    let version = runner.version();

    assert_eq!(version["platform"], std::env::consts::OS);
    assert!(version["nu_version"].as_str().is_some());
}

#[test]
fn lists_rfc_files_and_reads_the_rfc_with_args() {
    let (runner, _tempdir) = runner();
    let mut list_input = run_input("glob docs/rfcs/**/*.md | sort");
    list_input.row_limit = Some(20);
    let list = runner.run(list_input);
    assert_eq!(list["ok"], true);
    assert_eq!(list["output"]["kind"], "list");

    let mut read_input = run_input("open --raw $args.file | lines | first 3");
    read_input.args.insert(
        "file".to_string(),
        json!("docs/rfcs/stage-1/00001-agent-oriented-nushell-mcp-execution-contract.md"),
    );
    let head = runner.run(read_input);
    assert_eq!(head["ok"], true);
    assert_eq!(
        head["output"]["items"][2],
        "# RFC 00001: Agent-Oriented Nushell MCP Execution Contract"
    );
}

#[test]
fn queries_nu_command_metadata() {
    let (runner, _tempdir) = runner();
    let mut input = run_input(
        "scope commands | where name == $args.name | select name category type description | first",
    );
    input.args.insert("name".to_string(), json!("open"));

    let result = runner.run(input);

    assert_eq!(result["ok"], true);
    assert_eq!(result["output"]["kind"], "record");
    assert_eq!(result["output"]["value"]["name"], "open");
}

fn _assert_json_value(_: &Value) {}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock should be after unix epoch")
        .as_millis()
}
