<!-- exo:1 ulid:01kvr6dtjdzhhyfz36ebsp0bbn -->

# RFC 00001: Agent-Oriented Nushell MCP Execution Contract

## Summary

This RFC defines a v1 MCP contract for evaluating Nushell programs with structured inputs, explicit execution options, classified failures, and bounded, page-addressable outputs.

The server invokes a configured `nu` executable directly as a subprocess. Nushell is the execution language because its native commands produce typed values, its pipelines operate on records and tables, its command metadata is inspectable, and its built-ins are designed to behave consistently across platforms.

The v1 contract is call-scoped: every `nu_run` request carries the script, argument record, working directory, timeout, and output limits needed to understand that execution. The server may retain result data and execution provenance for pagination, but it does not rely on hidden REPL state for correctness.

## Motivation

Shell-style agent tools usually expose a single command string. That makes the agent solve several unrelated problems at once: constructing a shell program, escaping user data, selecting platform-specific commands, parsing text back into structure, and diagnosing failures from partial stdout/stderr fragments.

This project uses Nushell to move common repository and data-inspection workflows away from ad hoc text processing. The MCP interface should make structured Nu pipelines the normal way to inspect files, query process state, read JSON/TOML/YAML/CSV data, and shape output for the model.

## Problem Classes

The design is aimed at recurring failure modes in bash-family tools:

- **Command construction hazards**: code, data, quoting, globbing, interpolation, and redirection are all mixed into one shell string.
- **Text pipeline fragility**: agents reach for `grep`, `sed`, `head`, `tail`, and `jq` to recover structure that was discarded too early.
- **Output and error capture ambiguity**: stdout, stderr, native exit status, shell exit status, and tool truncation are often collapsed into an opaque text blob.
- **Timeout and process lifecycle ambiguity**: long-running commands, cancellation, child processes, and background work can leave unclear execution state.
- **Hidden execution state**: persisted cwd, environment, variables, aliases, or history can make later commands depend on invisible prior calls.
- **Cross-platform shell drift**: common shell fragments differ across Bash, PowerShell, cmd, Git Bash, WSL, macOS, and Linux.
- **Weak command discovery**: traditional shells do not expose rich, structured command signatures to the agent at the tool boundary.

## Prior Art: Nushell MCP

Nushell 0.113.1 includes an MCP server exposed by `nu --mcp`. Its current surface demonstrates several useful ideas for agent execution:

- Nushell can be exposed directly through MCP as an evaluation environment.
- Native Nu commands already provide structured values and command metadata.
- Agent instructions can steer models toward `list_commands`, `command_help`, structured pipelines, stdout/stderr separation, and result history.
- Nu diagnostics can be formatted as machine-readable NUON with error codes, labels, spans, line numbers, and columns.

This RFC defines this project's v1 contract around explicit request fields and MCP-native response structure: structured arguments, per-call execution options, classified result envelopes, and page-addressable output.

## Goals

- Execute Nushell scripts through an MCP tool that accepts structured request fields rather than one interpolated shell string.
- Bind caller-provided data as a canonical `$args` record inside the Nu script.
- Return MCP-native structured result content for ordinary successful executions.
- Bound returned output by rows and bytes while providing an explicit pagination path for additional data.
- Preserve enough failure structure for an agent to distinguish syntax/parse errors, Nu evaluation errors, native command exits, timeouts, output serialization failures, and internal server failures.
- Expose command discovery and help in a form that encourages Nu-native structured commands before external text utilities.
- Keep v1 behavior reproducible by default: no hidden REPL state, implicit cwd drift, or ambient result history required for correctness.

## Non-Goals

- Reimplement Nushell parsing or evaluation inside the MCP server.
- Embed Nushell as a Rust library in v1.
- Provide automatic named variables such as `$file` or `$pattern` for arguments.
- Replace purpose-built MCP tools for domains that need stronger semantics than command execution.
- Claim sandboxing beyond the explicit cwd, timeout, subprocess, and output controls implemented by the server.

## V1 Tool Surface

### `nu_run`

`nu_run` evaluates a Nu script in a configured workspace context.

Required input:

- `script`: Nu source code to evaluate.

Optional input:

- `args`: JSON-compatible record exposed to the script as `$args`; defaults to `{}`.
- `cwd`: working directory for the subprocess. Explicit `cwd` wins. If omitted under Codex, the server uses `_meta["codex/sandbox-state-meta"].sandboxCwd` when Codex supplies it. If no host cwd metadata is available, the server falls back to its startup cwd and reports that fallback in `cwd_source`.
- `timeout_ms`: maximum synchronous execution time for the call.
- `row_limit`: maximum table/list rows returned in the first response; default `100`.
- `byte_limit`: maximum scalar/text bytes returned inline; default `65536`.

Argument values must not be interpolated into `script`. The server constructs execution so that `$args` is populated from an out-of-band serialized payload before the caller's script runs.

Codex workspace context is a host integration, not part of portable MCP. The server advertises the Codex experimental capability `codex/sandbox-state-meta` so Codex can attach per-tool-call sandbox metadata. The v1 server reads only `sandboxCwd` from that metadata and uses it as the default `cwd` when the caller did not provide `cwd`.

This host metadata is available on MCP tool calls. The v1 execution contract therefore exposes workspace-sensitive behavior through tools, not MCP resources.

Example:

```json
{
  "script": "open $args.file | lines | where $it =~ $args.pattern",
  "args": {
    "file": "src/main.rs",
    "pattern": "MCP"
  }
}
```

The script accesses values as `$args.file` and `$args.pattern`. If local names improve readability, the script may bind them explicitly:

```nu
let file = $args.file
let pattern = $args.pattern
open $file | lines | where $it =~ $pattern
```

### `nu_page`

`nu_page` retrieves additional rows or bytes from a prior `nu_run` result.

Required input:

- `result_id`: opaque result handle returned by `nu_run`.

Optional input:

- `offset`: row or byte offset to read from.
- `limit`: maximum rows or bytes to return.

Successful `nu_page` responses report the `cwd` and `cwd_source` from the `nu_run` result that produced the retained data. `nu_page` pages stored result data; it does not execute Nu code and does not re-resolve the workspace cwd.

Missing or expired `result_id` responses report the lookup failure without inventing original execution provenance.

Pagination state is result-scoped. It is not a general REPL history and does not imply that variables, cwd, aliases, or environment mutations persist across `nu_run` calls.

### Discovery Tools

The server should expose Nu command discovery separately from execution:

- `nu_help`: return help for a command or language feature.
- `nu_signature`: return structured command signature data when available.
- `nu_scope`: list visible commands, modules, and plugins.
- `nu_version`: report the Nu executable path, Nu version, platform, and server version.

## Execution Model

For v1, the server spawns `nu` as a subprocess for each `nu_run` call. Each call gets its own resolved cwd, argument record, timeout, and output limits.

The subprocess wrapper is responsible for:

- loading `$args` without interpolating argument values into source code,
- evaluating the caller's script,
- serializing the final Nu value into a server-readable representation,
- preserving stderr and process exit information for diagnostics,
- enforcing timeout and output-retention policy.

The server is responsible for translating the subprocess result into the MCP response envelope. A successful Nu evaluation can still produce output that is truncated, paginated, or not serializable under the requested response mode; those conditions must be explicit in the response.

When output is retained for pagination, the retained result record includes the serialized output value, original `cwd`, original `cwd_source`, and creation/expiry metadata. The `result_id` identifies that stored result record, not a mutable session.

## Output Model

`nu_run` returns a structured envelope with execution metadata and one output description.

Common response fields:

- `ok`: boolean success marker.
- `result_id`: opaque handle for pagination when retained output exists.
- `cwd`: effective working directory.
- `cwd_source`: why that cwd was selected; one of `tool_argument`, `codex_sandbox_state`, or `server_startup_cwd`.
- `duration_ms`: measured execution duration.
- `limits`: effective row and byte limits used for the response.
- `output`: structured description of the returned value.

For table/list output, the first response returns a bounded page:

```json
{
  "ok": true,
  "result_id": "run_01...",
  "output": {
    "kind": "table",
    "columns": ["name", "type", "size"],
    "rows": [],
    "page": {
      "offset": 0,
      "limit": 100,
      "returned": 100,
      "has_more": true
    },
    "next_page": {
      "tool": "nu_page",
      "arguments": {
        "result_id": "run_01...",
        "offset": 100,
        "limit": 100
      }
    }
  }
}
```

For scalar or text output, the response returns the value inline when it fits under `byte_limit`. If the value exceeds the limit, the response includes a preview, truncation metadata, and a continuation handle when retained output can be paged.

The model should never have to infer whether output was truncated. The response must say what was returned, what was retained, and how to request the next page when more data is available.

Successful `nu_page` responses use the same output shape for the requested slice and return the original `cwd` and `cwd_source` from the retained result record.

## Failure Model

Failures use structured envelopes rather than only stderr text.

Failure kinds:

- `parse_error`: Nu could not parse the script.
- `eval_error`: Nu parsed the script but failed during evaluation.
- `native_exit`: captured native command output reports a non-zero exit status.
- `timeout`: the server-enforced timeout expired.
- `serialization_error`: Nu produced a value the server could not faithfully serialize into the requested response structure.
- `internal_error`: the server failed outside the user's Nu program.

Failure responses should include:

- `kind`: failure kind.
- `message`: concise human-readable summary.
- `exit_code`: process or native command exit code when known.
- `stderr_preview`: bounded stderr text when available.
- `stdout_preview`: bounded stdout text when useful for diagnosis.
- `span`/`labels`: Nu diagnostic span information when available.
- `limits`: effective truncation limits applied to previews.

Native process exits are easiest to classify when the Nu program captures them as structured data, for example with `complete`. The v1 contract should preserve such records without merging stdout and stderr unless the script explicitly asks for interleaving.

## Design Defaults

- `$args` is the only automatic argument binding surface.
- `nu_run` is call-scoped by default.
- Pagination is result-scoped, explicit, and handle-based.
- Direct `nu` subprocess invocation is the v1 implementation path.
- Named sessions, automatic named variables, and direct Nu library integration remain future options to evaluate through dogfooding.

## Acceptance Criteria for the First Usable Slice

- `nu_run` accepts `script`, `args`, `cwd`, `timeout_ms`, `row_limit`, and `byte_limit`.
- The script can read all caller-provided data through `$args` without shell interpolation.
- Omitted `cwd` uses Codex `sandboxCwd` metadata when available and reports the selected `cwd_source`.
- Table/list output returns a bounded first page and an actionable `nu_page` continuation when more data exists.
- Successful `nu_page` responses preserve the original `nu_run` `cwd` and `cwd_source`.
- Scalar/text output reports truncation explicitly when byte limits are exceeded.
- Parse errors, evaluation errors, timeouts, serialization failures, and captured native exits produce distinguishable failure envelopes.
- The server exposes at least one command-discovery/help path sufficient for an agent to choose Nu-native commands for common filesystem and structured-data tasks.
- `cargo run -p xtask -- smoke-mcp` validates the MCP stdio surface, advertised tools, Codex `sandboxCwd` metadata handling, `nu_run`, `nu_page`, and `nu_scope` against the local `nu` executable.
