//! Project-scoped MCP over stdio. Read context in process. Mutations use
//! the normal CLI for shared ownership, cleanup and exit semantics.
use crate::*;
use std::io::{BufRead, Read, Write};

const PROTOCOL: &str = "2025-11-25";
const LIMIT: u64 = 1024 * 1024;
const TOOLS: &[(&str, &str)] = &[
    (
        "prepare",
        "Check project requirements and reuse matching local dependencies. Pass check=true for diagnostics only.",
    ),
    (
        "context",
        "Read project commands, runtime, missing dependencies and warnings without executing the project.",
    ),
    (
        "test",
        "Run native tests with compact JSON output. Choose a test path, failed, changed or all.",
    ),
    (
        "check",
        "Request a path from the current local web session without returning the page body.",
    ),
    (
        "capacity",
        "Read global task capacity and aggregate memory without listing other projects.",
    ),
    (
        "snapshot",
        "Save a managed database checkpoint for this session, replacing its previous checkpoint.",
    ),
    (
        "restore",
        "Overwrite this session's managed database from the last snapshot. Requires confirm=true.",
    ),
    (
        "reset",
        "Overwrite this session's managed database with the initial state. Requires confirm=true.",
    ),
    (
        "cancel",
        "Request cancellation of the current agent's task from another client.",
    ),
    (
        "inspect",
        "Detect this project's runtimes and services without executing code.",
    ),
    (
        "plan",
        "Resolve the project recipe and list packages that need installation.",
    ),
    (
        "up",
        "Start or reuse this project's environment and return its URL and session ID.",
    ),
    (
        "status",
        "List this project's sessions without extending their lifetime.",
    ),
    (
        "metrics",
        "Inspect this project’s live processes, memory and CPU time without waking it.",
    ),
    (
        "run",
        "Run a bounded command in this trusted project. Supply argv, for example [\"php\",\"-v\"]. Returns stdout, stderr and exit_code.",
    ),
    (
        "logs",
        "Read recent session logs with configured secrets redacted.",
    ),
    (
        "down",
        "Stop this project's environment and remove its temporary data.",
    ),
];

fn tools() -> Vec<Value> {
    TOOLS.iter().map(|(name,description)|{
        let mut schema=json!({"type":"object","properties":{},"additionalProperties":false});
        match *name {
            "run"=>{schema["properties"]=json!({"argv":{"type":"array","minItems":1,"items":{"type":"string"}},"timeout":{"type":"integer","minimum":1,"maximum":86400}});schema["required"]=json!(["argv"]);},
            "prepare"=>schema["properties"]=json!({"check":{"type":"boolean"},"only":{"type":"string","enum":["php","node"]}}),
            "test"=>schema["properties"]=json!({"runner":{"type":"string","enum":["phpunit","pest","pytest","vitest"]},"path":{"type":"string"},"selection":{"type":"string","enum":["all","failed","changed"]},"timeout":{"type":"integer","minimum":1,"maximum":86400},"strict_coverage":{"type":"boolean"}}),
            "check"=>schema["properties"]=json!({"path":{"type":"string"}}),
            "restore"|"reset"=>{schema["properties"]=json!({"confirm":{"type":"boolean","const":true}});schema["required"]=json!(["confirm"]);},
            _=>()
        }
        json!({"name":name,"description":description,"inputSchema":schema})
    }).collect()
}

fn arguments(name: &str, args: &serde_json::Map<String, Value>) -> Option<Vec<String>> {
    let mut out = vec![];
    let mut count = 0;
    if matches!(name, "run" | "test")
        && let Some(n) = args.get("timeout")
    {
        let n = n.as_u64()?;
        if !(1..=86400).contains(&n) {
            return None;
        }
        out.extend(["--timeout".into(), n.to_string()]);
        count += 1;
    }
    match name {
        "run" => {
            let argv: Vec<String> = serde_json::from_value(args.get("argv")?.clone()).ok()?;
            if argv.first().is_none_or(String::is_empty) {
                return None;
            }
            out.extend(["--json".into(), "--".into()]);
            out.extend(argv);
            count += 1;
        }
        "prepare" => {
            if let Some(only) = args.get("only") {
                let scope = only.as_str()?;
                if !matches!(scope, "php" | "node") {
                    return None;
                }
                out.extend(["--only".into(), scope.into()]);
                count += 1;
            }
            if let Some(check) = args.get("check") {
                if check.as_bool()? {
                    out.push("--check".into());
                }
                count += 1;
            }
        }
        "test" | "check" => {
            if name == "test"
                && let Some(strict) = args.get("strict_coverage")
            {
                if strict.as_bool()? {
                    out.push("--strict-coverage".into());
                }
                count += 1;
            }
            if name == "test"
                && let Some(s) = args.get("runner")
            {
                let runner = s.as_str()?;
                if !matches!(runner, "phpunit" | "pest" | "pytest" | "vitest") {
                    return None;
                }
                out.extend(["--runner".into(), runner.into()]);
                count += 1;
            }
            if name == "test"
                && let Some(sel) = args.get("selection")
            {
                match sel.as_str()? {
                    "all" => (),
                    v @ ("failed" | "changed") if !args.contains_key("path") => {
                        out.push(format!("--{v}"))
                    }
                    _ => return None,
                }
                count += 1;
            }
            if let Some(path) = args.get("path") {
                let path = path.as_str()?;
                if path.is_empty() {
                    return None;
                }
                out.extend(["--".into(), path.into()]);
                count += 1;
            }
        }
        "restore" | "reset" => {
            if args.get("confirm")?.as_bool()? {
                count += 1;
            } else {
                return None;
            }
        }
        _ => (),
    }
    (args.len() == count).then_some(out)
}

fn invoke(cli: &Cli, root: &Path, name: &str, argv: Vec<String>) -> Result<Value> {
    // No project code or shell commands run here. Never cache the answer
    // between calls. Use the CLI error path to preserve structured diagnostics.
    if name == "context"
        && root.is_dir()
        && let Ok(mut body) = agent::context(&home()?, root, cli, &cli.owner())
    {
        body["ok"] = json!(true);
        body["version"] = json!(1);
        ensure!(
            serde_json::to_vec(&body)?.len() < LIMIT as usize,
            "OUTPUT_LIMIT: Limit command output to 1 MiB"
        );
        return Ok(body);
    }
    let mut command = Command::new(std::env::current_exe()?);
    command.current_dir(root).stdin(Stdio::null());
    if cli.restricted {
        command.arg("--restricted");
    }
    if let Some(agent) = &cli.agent {
        command.arg("--agent").arg(agent);
    }
    if matches!(name, "up" | "plan" | "run" | "test" | "context" | "prepare") {
        if let Some(version) = &cli.elasticsearch {
            command.arg("--elasticsearch").arg(version);
        }
        if let Some(spec) = &cli.spec {
            command.arg("--spec").arg(Path::new(spec).canonicalize()?);
        }
        if let Some(backend) = &cli.backend {
            command.arg("--backend").arg(backend);
        }
        if let Some(timeout) = cli.idle_timeout {
            command.arg("--idle-timeout").arg(timeout.to_string());
        }
    }
    command.arg(name);
    if name == "metrics" {
        command.arg("--project");
    }
    command.args(argv);
    let output = command.output()?;
    let bytes = if output.stdout.is_empty() {
        &output.stderr
    } else {
        &output.stdout
    };
    ensure!(
        bytes.len() as u64 <= LIMIT,
        "OUTPUT_LIMIT: Limit command output to 1 MiB"
    );
    let mut body: Value = serde_json::from_slice(bytes).context("No JSON returned by Esfumo")?;
    if let Some(sessions) = body.get_mut("sessions").and_then(Value::as_array_mut) {
        sessions.retain(|s| s["root"] == strpath(root));
    }
    Ok(body)
}

fn error(code: i32, message: &str) -> Value {
    json!({"code":code,"message":message})
}

fn dispatch(cli: &Cli, root: &Path, initialized: &mut bool, msg: &Value) -> Result<Value, Value> {
    let params = &msg["params"];
    match msg["method"].as_str().unwrap_or("") {
        "initialize" => {
            let requested = params["protocolVersion"]
                .as_str()
                .ok_or_else(|| error(-32602, "Missing protocolVersion"))?;
            let protocol = match requested {
                "2024-11-05" | "2025-03-26" | "2025-06-18" | PROTOCOL => requested,
                _ => PROTOCOL,
            };
            *initialized = true;
            Ok(
                json!({"protocolVersion":protocol,"capabilities":{"tools":{}},"serverInfo":{"name":"esfumo","version":env!("CARGO_PKG_VERSION")}}),
            )
        }
        "ping" => Ok(json!({})),
        _ if !*initialized => Err(error(-32002, "Initialize first")),
        "tools/list" => Ok(json!({"tools":tools()})),
        "tools/call" => {
            let invalid = || error(-32602, "Invalid tool name or arguments");
            let name = params["name"]
                .as_str()
                .filter(|n| TOOLS.iter().any(|(t, _)| t == n))
                .ok_or_else(invalid)?;
            let empty = json!({});
            let args = params
                .get("arguments")
                .unwrap_or(&empty)
                .as_object()
                .ok_or_else(invalid)?;
            let argv = arguments(name, args).ok_or_else(invalid)?;
            let body = invoke(cli, root, name, argv)
                .unwrap_or_else(|e| json!({"ok":false,"error":{"message":e.to_string()}}));
            Ok(
                json!({"isError":body["ok"]!=true,"content":[{"type":"text","text":body.to_string()}],"structuredContent":body}),
            )
        }
        _ => Err(error(-32601, "Method not found")),
    }
}

pub fn serve(cli: &Cli, root: &Path) -> Result<()> {
    ensure!(
        cli.spec.as_deref() != Some("-") && cli.session.is_none(),
        "INVALID_ARGUMENT: MCP uses stdio and a fixed project. Use -C and a recipe file."
    );
    let mut input = std::io::stdin().lock();
    let mut output = std::io::stdout().lock();
    let mut initialized = false;
    let mut line = Vec::new();
    loop {
        line.clear();
        if input
            .by_ref()
            .take(LIMIT + 1)
            .read_until(b'\n', &mut line)?
            == 0
        {
            break;
        }
        let mut response = json!({"jsonrpc":"2.0","id":null});
        if line.len() as u64 > LIMIT {
            if !line.ends_with(b"\n") {
                input.skip_until(b'\n')?;
            }
            response["error"] = error(-32600, "Message too large");
        } else {
            match serde_json::from_slice::<Value>(&line) {
                Err(_) => response["error"] = error(-32700, "Parse error"),
                Ok(v) if v["jsonrpc"] != "2.0" || !v["method"].is_string() => {
                    response["error"] = error(-32600, "Invalid request")
                }
                Ok(v) if v.get("id").is_none() => continue,
                Ok(v) if !v["id"].is_string() && !v["id"].is_number() => {
                    response["error"] = error(-32600, "Invalid request ID")
                }
                Ok(v) => {
                    response["id"] = v["id"].clone();
                    match dispatch(cli, root, &mut initialized, &v) {
                        Ok(data) => response["result"] = data,
                        Err(err) => response["error"] = err,
                    }
                }
            }
        }
        writeln!(output, "{response}")?;
        output.flush()?;
    }
    Ok(())
}
