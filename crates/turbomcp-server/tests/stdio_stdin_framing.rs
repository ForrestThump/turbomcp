//! A handler response must never swallow a half-read line.
//!
//! Tokio's `read_line` buffers the partial line inside the future and consumes
//! the bytes from the reader. The transport loop used to read its input with
//! `read_line` inside a `tokio::select!`, so a handler response that won the
//! `select!` dropped the pending read, and the half-read message was destroyed
//! with it. The next line then started in the middle of a JSON-RPC message and
//! the server answered with a parse error (`-32700`) instead of the response
//! the client asked for. Every `AsyncBufRead` is affected, so the TCP and Unix
//! line transports had the same hole as stdio.
//!
//! The test drives a real server over a real pipe: the parent writes a
//! request in two parts while a slow tool call is in flight, and waits for
//! that tool call's response before it writes the rest of the line. The
//! server must still answer the request.

use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, ChildStdout, Command};

/// Set on the child process to turn this test binary into the MCP server.
const SERVER_MODE: &str = "TURBOMCP_TEST_STDIO_SERVER";

/// How long the tool call in the server takes.
const SLOW_TOOL: Duration = Duration::from_millis(1200);

/// The server side: an MCP server that reads `tokio::io::stdin()`.
///
/// The parent runs this same binary with [`SERVER_MODE`] set; without it the
/// test does nothing.
#[test]
fn stdio_server_side() {
    if std::env::var(SERVER_MODE).is_err() {
        return;
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let handler = SlowHandler;
        turbomcp_server::transport::stdio::run(&handler)
            .await
            .expect("stdio transport");
    });
}

#[tokio::test]
async fn a_handler_response_does_not_swallow_a_half_read_stdin_line() {
    let mut child = Command::new(std::env::current_exe().expect("test binary path"))
        .args(["--exact", "stdio_server_side", "--test-threads=1"])
        .env(SERVER_MODE, "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn the stdio server");

    let mut stdin: ChildStdin = child.stdin.take().expect("stdin");
    let stdout: ChildStdout = child.stdout.take().expect("stdout");
    let mut reader = BufReader::new(stdout);

    // The handshake.
    let init = json!({
        "jsonrpc": "2.0",
        "id": 0,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "clientInfo": { "name": "framing-test", "version": "1.0.0" },
            "capabilities": {}
        }
    });
    write_line(&mut stdin, &init).await;
    let init_response = read_response(&mut reader).await;
    assert_eq!(init_response["id"], 0, "unexpected init response");

    // A tool call that is still running when the next request arrives.
    let slow = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": "slow", "arguments": {} }
    });
    write_line(&mut stdin, &slow).await;

    // The next request, written in two parts. The first part has no newline,
    // so the transport is still waiting for the rest of the line.
    let ping = json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" });
    let ping_line = format!("{ping}\n");
    let (head, tail) = ping_line.split_at(8);
    stdin.write_all(head.as_bytes()).await.expect("write head");
    stdin.flush().await.expect("flush head");

    // The tool call finishes while the transport waits for the rest of the
    // line. Its response must not cancel the read.
    let tool_response = read_response(&mut reader).await;
    assert_eq!(tool_response["id"], 1, "unexpected tool response");

    stdin.write_all(tail.as_bytes()).await.expect("write tail");
    stdin.flush().await.expect("flush tail");

    // The server answers the request that was split.
    let ping_response = read_response(&mut reader).await;
    child.kill().await.expect("kill the server");
    child.wait().await.expect("wait for the server");

    for response in [&tool_response, &ping_response] {
        assert!(
            response.get("error").is_none(),
            "the server reported an error for a request it received whole: {response}"
        );
    }
    assert_eq!(ping_response["id"], 2, "unexpected ping response");
}

/// Write one JSON-RPC message as a line.
async fn write_line(stdin: &mut ChildStdin, message: &Value) {
    let line = format!("{message}\n");
    stdin.write_all(line.as_bytes()).await.expect("write line");
    stdin.flush().await.expect("flush line");
}

/// Read the next JSON-RPC message, skipping the test harness' own output.
async fn read_response(reader: &mut BufReader<ChildStdout>) -> Value {
    read_response_timeout(reader)
        .await
        .expect("a JSON-RPC response")
}

/// Read the next JSON-RPC message, skipping the test harness' own output.
///
/// The harness prints `test <name> ... ` on the same stdout as the protocol,
/// so a line can hold harness text around one JSON value.
async fn read_response_timeout(reader: &mut BufReader<ChildStdout>) -> Option<Value> {
    let mut line = String::new();
    loop {
        line.clear();
        let read = tokio::time::timeout(Duration::from_secs(10), reader.read_line(&mut line))
            .await
            .ok()?;
        if read.is_err() {
            return None;
        }
        if let Some(value) = first_json_value(&line) {
            return Some(value);
        }
    }
}

/// The first JSON value in `text`, if there is one.
fn first_json_value(text: &str) -> Option<Value> {
    let start = text.find('{')?;
    let mut stream = serde_json::Deserializer::from_str(&text[start..]).into_iter::<Value>();
    stream.next()?.ok()
}

/// A server whose tool call takes long enough for a response to arrive while
/// the transport is reading the next line.
#[derive(Clone)]
struct SlowHandler;

impl turbomcp_core::handler::McpHandler for SlowHandler {
    fn server_info(&self) -> turbomcp_types::ServerInfo {
        turbomcp_types::ServerInfo::new("framing-test", "1.0.0")
    }

    fn list_tools(&self) -> Vec<turbomcp_types::Tool> {
        vec![turbomcp_types::Tool::new("slow", "A slow tool")]
    }

    fn list_resources(&self) -> Vec<turbomcp_types::Resource> {
        vec![]
    }

    fn list_prompts(&self) -> Vec<turbomcp_types::Prompt> {
        vec![]
    }

    async fn call_tool<'a>(
        &'a self,
        _name: &'a str,
        _args: Value,
        _ctx: &'a turbomcp_core::context::RequestContext,
    ) -> turbomcp_core::error::McpResult<turbomcp_types::ToolResult> {
        tokio::time::sleep(SLOW_TOOL).await;
        Ok(turbomcp_types::ToolResult::text("slow"))
    }

    async fn read_resource<'a>(
        &'a self,
        uri: &'a str,
        _ctx: &'a turbomcp_core::context::RequestContext,
    ) -> turbomcp_core::error::McpResult<turbomcp_types::ResourceResult> {
        Err(turbomcp_core::error::McpError::resource_not_found(uri))
    }

    async fn get_prompt<'a>(
        &'a self,
        name: &'a str,
        _args: Option<Value>,
        _ctx: &'a turbomcp_core::context::RequestContext,
    ) -> turbomcp_core::error::McpResult<turbomcp_types::PromptResult> {
        Err(turbomcp_core::error::McpError::prompt_not_found(name))
    }
}
