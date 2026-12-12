use std::{fs, process::{Command, Stdio}};

use forge::mcp::{McpClient, McpServerConfig, rea_preset};

const FAKE_SERVER: &str = r#"
let buf = '';
process.stdin.setEncoding('utf8');
process.stdin.on('data', (d) => {
  buf += d;
  let i;
  while ((i = buf.indexOf('\n')) >= 0) {
    const line = buf.slice(0, i);
    buf = buf.slice(i + 1);
    if (!line.trim()) continue;
    const m = JSON.parse(line);
    if (m.id === undefined) continue;
    let result;
    if (m.method === 'initialize') {
      result = { protocolVersion: '2024-11-05', capabilities: { tools: {} }, serverInfo: { name: 'fake', version: '1' } };
    } else if (m.method === 'tools/list') {
      result = { tools: [{ name: 'echo', description: 'Echo text back', inputSchema: { type: 'object', properties: { text: { type: 'string' } }, required: ['text'] } }] };
    } else if (m.method === 'tools/call') {
      result = { content: [{ type: 'text', text: 'echo:' + m.params.arguments.text }] };
    } else {
      result = {};
    }
    console.log(JSON.stringify({ jsonrpc: '2.0', id: m.id, result }));
  }
});
"#;

#[tokio::test]
#[ignore = "spawns a fake local MCP server over node stdio"]
async fn mcp_client_lists_and_calls_tools_on_fake_server() {
    let node_ok = Command::new("node")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if !node_ok {
        eprintln!("node not found; skipping fake MCP server test");
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let script = directory.path().join("fake-server.mjs");
    fs::write(&script, FAKE_SERVER).unwrap();
    let config = McpServerConfig {
        name: "fake".to_owned(),
        command: "node".to_owned(),
        args: vec![script.to_string_lossy().into_owned()],
        env: Vec::new(),
    };
    let mut client = McpClient::connect(&config, directory.path()).await.unwrap();
    let tools = client.list_tools().await.unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "echo");
    assert_eq!(tools[0].server, "fake");
    let text = client
        .call_tool("echo", serde_json::json!({"text": "hello-mcp"}))
        .await
        .unwrap();
    assert_eq!(text, "echo:hello-mcp");
    client.shutdown().await;
}

#[tokio::test]
#[ignore = "live REA MCP probe: set FORGE_TEST_REA_MCP=1 (downloads rea-agents via npx on first run)"]
async fn rea_mcp_server_lists_tools() {
    if std::env::var("FORGE_TEST_REA_MCP").is_err() {
        eprintln!("FORGE_TEST_REA_MCP not set; skipping live REA probe");
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    // REA requires Node 22/24/26-family runtimes; prefer a keg-only
    // node@24 install when present so the default node (e.g. 25) is not
    // disturbed.
    let mut config = rea_preset();
    let node24_bin = std::path::Path::new("/opt/homebrew/opt/node@24/bin");
    let npx24 = node24_bin.join("npx");
    if npx24.exists() {
        config.command = npx24.to_string_lossy().into_owned();
        let path_env = std::env::var("PATH").unwrap_or_default();
        config.env.push((
            "PATH".to_owned(),
            format!("{}:{path_env}", node24_bin.display()),
        ));
    }
    let tools = forge::mcp::probe_list_tools(&config, directory.path())
        .await
        .expect("REA MCP server should initialize and list tools");
    assert!(!tools.is_empty(), "REA reported no tools");
    eprintln!(
        "REA MCP tools ({}): {}",
        tools.len(),
        tools
            .iter()
            .take(8)
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    );
}
