//! End-to-end runs of `ch -p` against the `calc-py` fixture repo with a scripted model:
//! read → edit → run the tests → done.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use ch_cli::Cli;
use ch_kernel::{ContentBlock, ModelRequest, Plugin};
use ch_provider_scripted::{ScriptedPlugin, load_script};
use clap::Parser;
use serde_json::Value;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn script_path() -> PathBuf {
    repo_root().join("tests/fixtures/calc-py.script.json")
}

/// Copies the fixture into a fresh temp dir and returns (guard, workspace path).
fn fixture() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("calc-py");
    std::fs::create_dir_all(&ws).unwrap();
    for name in ["calc.py", "test_calc.py", "CH.md"] {
        std::fs::copy(
            repo_root().join("tests/fixtures/calc-py").join(name),
            ws.join(name),
        )
        .unwrap();
    }
    (dir, ws)
}

fn has_python() -> bool {
    Command::new("python3")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn common_args(ws: &Path) -> Vec<String> {
    [
        "--cwd",
        ws.to_str().unwrap(),
        "--permission-mode",
        "accept-edits",
        "--allow",
        "bash:python3 *",
        "--set",
        "model.provider=scripted",
        "--set",
        "plugins.enable=[\"provider-scripted\"]",
        "--set",
        "plugins.project-instructions.environment=false",
        "--set",
        "plugins.project-instructions.user_file=\"\"",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

#[test]
fn binary_fixes_the_fixture_repo() {
    if !has_python() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let (dir, ws) = fixture();
    let home = dir.path().join("home");
    let mut args = vec!["-p".to_string(), "fix the failing test".into()];
    args.extend(common_args(&ws));
    args.extend([
        "--output-format".into(),
        "json".into(),
        "--set".into(),
        format!(
            "plugins.provider-scripted.script=\"{}\"",
            script_path().display()
        ),
    ]);
    let out = Command::new(env!("CARGO_BIN_EXE_ch"))
        .args(&args)
        .env("CH_HOME", &home)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "exit {:?}\nstdout: {stdout}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );

    let result: Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(result["reason"], "done", "{result}");
    assert_eq!(result["steps"], 4);
    assert!(
        result["final_text"]
            .as_str()
            .unwrap()
            .contains("tests pass")
    );

    // The bug is fixed and the fixture's own tests pass.
    let calc = std::fs::read_to_string(ws.join("calc.py")).unwrap();
    assert!(calc.contains("return a + b"), "{calc}");
    let tests = Command::new("python3")
        .args(["-m", "unittest", "-q"])
        .current_dir(&ws)
        .output()
        .unwrap();
    assert!(tests.status.success());

    // The session was saved.
    let sessions: Vec<_> = walk(&home.join("sessions"))
        .into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == "jsonl"))
        .collect();
    assert_eq!(sessions.len(), 1, "{sessions:?}");
}

#[test]
fn edits_are_denied_without_permission_in_print_mode() {
    let (dir, ws) = fixture();
    let home = dir.path().join("home");
    let mut args = vec!["-p".to_string(), "fix it".into()];
    // Default permission mode ("ask") with the default auto-deny approver.
    args.extend(common_args(&ws).into_iter().skip(4));
    args.extend([
        "--cwd".into(),
        ws.to_str().unwrap().into(),
        "--output-format".into(),
        "stream-json".into(),
        "--set".into(),
        format!(
            "plugins.provider-scripted.script=\"{}\"",
            script_path().display()
        ),
    ]);
    let out = Command::new(env!("CARGO_BIN_EXE_ch"))
        .args(&args)
        .env("CH_HOME", &home)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let events: Vec<Value> = stdout
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let edit_end = events
        .iter()
        .find(|e| e["type"] == "tool_call_end" && e["name"] == "edit_file")
        .expect("edit_file call");
    assert_eq!(edit_end["is_error"], true);
    assert!(
        edit_end["content"].as_str().unwrap().contains("--allow"),
        "{edit_end}"
    );
    let calc = std::fs::read_to_string(ws.join("calc.py")).unwrap();
    assert!(calc.contains("return a - b"), "the file must be untouched");
}

/// On macOS `ps -wwE` shows any same-user process's starting environment, so `ch`
/// re-executes itself with its environment in a socket. A command the model runs reads
/// `ch`'s entry (its parent, `$PPID`) and finds neither the API key nor an ordinary
/// variable there, while its own environment still has the ordinary one, and not the
/// hand-off's variable. The environment is larger than a pipe holds (64 KiB).
#[cfg(target_os = "macos")]
#[test]
fn ps_shows_none_of_the_environment_on_macos() {
    let (dir, ws) = fixture();
    let home = dir.path().join("home");
    let pid = std::process::id();
    let key = format!("sk-ant-e2e-key-{pid}");
    let plain = format!("plain-e2e-value-{pid}");
    let script = dir.path().join("ps.script.json");
    let big = "x".repeat(100_000);
    let command = "ps -wwE -o command= -p $PPID > ps.txt; printf %s \"$CH_E2E_PLAIN\" > plain.txt; \
                   printf %s \"${CH_ENV_FD-unset}\" > fd.txt; printf %s \"${#CH_E2E_BIG}\" > big.txt";
    let steps = serde_json::json!([
        {"tool_calls": [{"name": "bash", "input": {"command": command}}]},
        {"text": "done"}
    ]);
    std::fs::write(&script, steps.to_string()).unwrap();
    let mut args = vec!["-p".to_string(), "look".into()];
    // Without its `--permission-mode` and `--allow`.
    args.extend(common_args(&ws).into_iter().skip(6));
    args.extend([
        "--cwd".into(),
        ws.to_str().unwrap().into(),
        "--permission-mode".into(),
        "bypass".into(),
        "--set".into(),
        format!("plugins.provider-scripted.script=\"{}\"", script.display()),
    ]);
    let out = Command::new(env!("CARGO_BIN_EXE_ch"))
        .args(&args)
        .env("CH_HOME", &home)
        .env("ANTHROPIC_API_KEY", &key)
        .env("CH_E2E_PLAIN", &plain)
        .env("CH_E2E_BIG", &big)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "exit {:?}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    let ps = std::fs::read_to_string(ws.join("ps.txt")).unwrap();
    // `ps` did print the environment: the handoff's own variable is in it.
    assert!(ps.contains("CH_ENV_FD="), "{ps}");
    assert!(!ps.contains(&key), "{ps}");
    assert!(!ps.contains(&plain), "{ps}");
    let read = |name: &str| std::fs::read_to_string(ws.join(name)).unwrap();
    assert_eq!(read("plain.txt"), plain);
    assert_eq!(read("fd.txt"), "unset");
    assert_eq!(read("big.txt"), "100000");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains("couldn't hide"), "{stderr}");
}

/// A token an MCP server's entry reads is hidden from the model's commands, and
/// `keep_env` gives it back. The server (`/usr/bin/true`) fails its handshake; reading
/// its entry is what matters.
#[test]
fn an_mcp_token_is_hidden_from_commands_unless_kept() {
    let token = format!("mcp-e2e-token-{}", std::process::id());
    let seen = |keep: bool| {
        let (dir, ws) = fixture();
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let mut config = "[[mcp_servers]]\nname = \"tok\"\ncommand = \"/usr/bin/true\"\n\
                          env = { T = \"${CH_E2E_MCP_TOKEN}\" }\n"
            .to_string();
        if keep {
            config.push_str("[plugins.executor-local]\nkeep_env = [\"CH_E2E_MCP_TOKEN\"]\n");
        }
        std::fs::write(home.join("config.toml"), config).unwrap();
        let script = dir.path().join("tok.script.json");
        let command = "printf %s \"${CH_E2E_MCP_TOKEN-unset}\" > tok.txt";
        let steps = serde_json::json!([
            {"tool_calls": [{"name": "bash", "input": {"command": command}}]},
            {"text": "done"}
        ]);
        std::fs::write(&script, steps.to_string()).unwrap();
        let mut args = vec!["-p".to_string(), "look".into()];
        // Without its `--permission-mode` and `--allow`.
        args.extend(common_args(&ws).into_iter().skip(6));
        args.extend([
            "--cwd".into(),
            ws.to_str().unwrap().into(),
            "--permission-mode".into(),
            "bypass".into(),
            "--set".into(),
            format!("plugins.provider-scripted.script=\"{}\"", script.display()),
        ]);
        let out = Command::new(env!("CARGO_BIN_EXE_ch"))
            .args(&args)
            .env("CH_HOME", &home)
            .env("CH_E2E_MCP_TOKEN", &token)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "exit {:?}\nstderr: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
        std::fs::read_to_string(ws.join("tok.txt")).unwrap()
    };
    assert_eq!(seen(false), "unset");
    assert_eq!(seen(true), token);
}

/// Snapshot of what the model is sent: the assembled system prompt, the tools, and the
/// shape of every request. Changes to prompts or plugins show up here for review.
#[tokio::test]
async fn assembled_prompts_snapshot() {
    let (_dir, ws) = fixture();
    let home = ws.parent().unwrap().join("home");
    let scripted = ScriptedPlugin::from_steps(load_script(&script_path()).unwrap());
    let provider = scripted.provider().unwrap();
    let mut plugins: Vec<Arc<dyn Plugin>> = ch_cli::builtin_plugins()
        .into_iter()
        .filter(|p| p.manifest().id != "provider-scripted")
        .collect();
    plugins.push(Arc::new(scripted));

    let mut args = vec!["ch".to_string(), "-p".into(), "fix the failing test".into()];
    args.extend(common_args(&ws));
    if !has_python() {
        // Keep the run deterministic without python: the bash step then fails, which
        // the snapshot would show, so skip the snapshot entirely.
        eprintln!("skipping: python3 not available");
        return;
    }
    let cli = Cli::try_parse_from(args).unwrap();
    let code = ch_cli::run_with(cli, plugins, home, ch_cli::Stdin::None)
        .await
        .unwrap();
    assert_eq!(code, 0);

    let requests = provider.requests();
    assert_eq!(requests.len(), 4);
    let ws_str = ws.canonicalize().unwrap().to_string_lossy().to_string();
    let text = describe(&requests)
        .replace(&ws_str, "[WS]")
        .replace(&ws.to_string_lossy().to_string(), "[WS]");
    insta::assert_snapshot!(text);
}

fn describe(requests: &[ModelRequest]) -> String {
    let first = &requests[0];
    let mut out = String::new();
    out.push_str(&format!("model: {}\n", first.model));
    out.push_str(&format!(
        "tools: {}\n",
        first
            .tools
            .iter()
            .map(|t| format!("{}{}", t.name, if t.read_only { " (ro)" } else { "" }))
            .collect::<Vec<_>>()
            .join(", ")
    ));
    for (i, block) in first.system.iter().enumerate() {
        out.push_str(&format!("\n===== system block {i} =====\n{block}\n"));
    }
    for (i, req) in requests.iter().enumerate() {
        out.push_str(&format!("\n===== request {i} messages =====\n"));
        for m in &req.messages {
            let blocks: Vec<String> = m
                .content
                .iter()
                .map(|b| match b {
                    ContentBlock::Text { text } => format!("text({})", first_line(text)),
                    ContentBlock::Thinking { .. } => "thinking".into(),
                    ContentBlock::RedactedThinking { .. } => "redacted_thinking".into(),
                    ContentBlock::ToolUse { name, input, .. } => {
                        format!("tool_use({name} {input})")
                    }
                    ContentBlock::ToolResult {
                        content, is_error, ..
                    } => format!(
                        "tool_result({}{})",
                        if *is_error { "error: " } else { "" },
                        first_line(content)
                    ),
                    ContentBlock::ToolsChanged { added, removed } => {
                        format!("tools_changed(+{} -{})", added.join(","), removed.join(","))
                    }
                })
                .collect();
            out.push_str(&format!("{:?}: {}\n", m.role, blocks.join(" | ")));
        }
    }
    out
}

fn first_line(s: &str) -> String {
    let line = s.lines().next().unwrap_or("");
    let mut l: String = line.chars().take(70).collect();
    if s.lines().count() > 1 || line.chars().count() > 70 {
        l.push('…');
    }
    l
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(walk(&p));
            } else {
                out.push(p);
            }
        }
    }
    out
}
