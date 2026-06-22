<!-- exo:1 ulid:01kvr6dtjdzhhyfz36ebsp0bbn -->

# RFC 1: Nushell MCP Tool Vision

## Summary

Build an MCP server that offers an agent-oriented Nushell execution surface. The tool should preserve the useful spirit of bash-family command tools: fast local inspection, lightweight scripting, and direct access to the project workspace. It should improve on their failure modes by making structure, argument binding, help, output limits, and error reporting first-class parts of the protocol.

## Motivation

Bash-style tools are powerful but brittle for agents. They force the model to interleave program logic, shell syntax, quoting, text parsing, and error handling in one string. That leads to escaping hazards, fragile `grep | head | tail | jq` pipelines, opaque failures, and platform-specific behavior.

Nushell gives us a better substrate: structured values, table-aware pipelines, rich command metadata, cross-platform built-ins, and native escape hatches when needed. The MCP tool should make those strengths overt so agents naturally choose Nu-native operations before falling back to text-oriented shells.

## Goals

- Provide a `nu_run` style tool that executes Nushell scripts in a selected workspace with bounded output and structured results.
- Bind non-trivial arguments through placeholder variables instead of shell interpolation, so agents can focus on the Nu pipeline and avoid quoting hazards.
- Return actionable failure objects that distinguish parse errors, runtime errors, native process exits, timeouts, and output truncation.
- Prefer structured Nushell output over text blobs, while still preserving stdout/stderr previews for native commands and diagnostics.
- Expose Nushell help, signatures, command discovery, and version/platform information as first-class MCP tools.
- Encourage cross-platform Nu-native commands for filesystem, JSON/TOML/YAML/CSV, process, and text workflows.
- Preserve explicit native-command escape hatches for tools like `git`, while making those boundaries visible in result metadata.

## Non-Goals

- Reimplement Nushell parsing, evaluation, or command semantics inside the MCP server.
- Replace purpose-built MCP tools for domains that need stronger semantics than shell execution.
- Promise sandboxing beyond the workspace and process controls the server explicitly implements.
- Hide native-command execution behind Nu syntax; leaving the structured world should be observable.

## Proposed Tool Surface

- `nu_run`: execute a Nu script with a working directory, timeout, output limits, and a JSON-compatible argument object bound into the Nu environment.
- `nu_help`: search or read help for Nushell commands and language features.
- `nu_signature`: return structured signature data for a command when available.
- `nu_scope`: list visible commands/modules/plugins for the configured Nu runtime.
- `nu_version`: report Nu version, platform, feature hints, and server/runtime paths.

The initial implementation can start with `nu_run` and `nu_help`, then add richer metadata tools as the runtime contract stabilizes.

## Execution Model

The server accepts a Nu script plus structured arguments. Arguments become Nu variables or a dedicated `$args` record without string interpolation. A command such as:

```nu
open $file | lines | where $it =~ $pattern | first $limit
```

is invoked with JSON arguments such as:

```json
{file:src/main.rs,pattern:MCP,limit:20}
```

The server is responsible for passing values safely, enforcing timeout/output limits, and serializing results back to MCP. The agent remains responsible for writing valid Nushell.

## Failure Model

Failures should be returned as structured envelopes, not just `exit code + stderr`:

- `parse_error`: Nushell could not parse the script.
- `runtime_error`: Nushell parsed the script but failed during evaluation.
- `native_exit`: a native command returned a non-zero exit.
- `timeout`: server-enforced runtime limit expired.
- `output_limit`: execution succeeded or partially succeeded but exceeded configured output limits.
- `serialization_error`: Nu produced data the server could not faithfully serialize under the requested mode.

Each failure should include a concise message, exit code when meaningful, stderr/stdout previews, truncation metadata, and span information when Nushell exposes it.

## Output Model

The preferred result is structured JSON derived from Nushell values. Text output remains available for native commands and diagnostics. The server should support explicit output modes such as `structured`, `text`, `both`, and `none`, plus row and byte limits that report truncation rather than silently dropping data.

## Planning Direction

1. Bootstrap a minimal MCP server and prove `nu_run` against local repo-inspection workflows.
2. Implement safe placeholder binding for JSON-compatible arguments.
3. Add structured result envelopes and failure classification.
4. Add help/signature/scope/version tools.
5. Dogfood the tool for this project in preference to PowerShell/bash-style tools where Nu is a good fit.
6. Harden cross-platform behavior on Windows, macOS, and Linux.

## Open Questions

- Should bound arguments appear as individual variables, as a single `$args` record, or both?
- Should `nu_run` execute through `nu --stdin`, a generated temporary script, or another transport to preserve spans and avoid command-line limits?
- How should the server distinguish Nushell structured output from native command text streams in mixed pipelines?
- What workspace boundary model is appropriate for an MCP shell-like tool that is intended to be useful but less failure-prone?
- Which implementation language best fits the MCP server: TypeScript for MCP ecosystem velocity, Rust for process/control rigor, or a small hybrid?

## Acceptance Criteria for the First Usable Slice

- An MCP client can call `nu_run` with a script, cwd, timeout, output limits, and structured args.
- Simple Nu-native filesystem and structured-data queries return JSON-compatible structured results.
- Invalid Nu syntax and non-zero native exits produce distinguishable error envelopes.
- Large outputs are capped with explicit truncation metadata.
- The server exposes enough help/version information for an agent to discover Nu command usage without web search.
