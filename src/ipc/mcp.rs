//! `jetl --mcp`: a Model Context Protocol server over stdio (newline-delimited JSON-RPC 2.0).
//! The `query` tool hands its requests to an injected answer function, which `run` binds to
//! [`crate::query::cli::answer`], so MCP, `--query` and the daemon share one path. Stdout
//! carries only frames.

use std::io::{BufRead, Write};

use serde_json::{Value, json};

use super::write_frame;
use crate::query::cli::{Reply, Settings, answer, resolve_root};

/// Protocol versions the server accepts; `[0]` is the default.
const PROTOCOLS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];

const QUERY_DESCRIPTION: &str = "Read code by symbol: outline PATH, body NAME or PATH:LINE, defs NAME, refs NAME, grep [PATH] REGEX; git: status, diff [PATH]; one request per item (docs/AGENT_QUERY.md).";

const GATES_DESCRIPTION: &str = "Run the repo's gate chain (.jetl/gates.toml); a repeat on an unchanged tree answers from cache.";

const BAD_REQUESTS: &str = "query needs \"requests\": a non-empty array of strings";

/// Serves MCP on stdin and stdout; `args` are the arguments after `--mcp`. Returns the exit code.
pub fn run(args: &[String]) -> i32 {
    if !args.is_empty() {
        eprintln!("jetl --mcp: usage: jetl --mcp");
        return 2;
    }
    let root = match resolve_root(None) {
        Ok(r) => r,
        Err(m) => {
            eprintln!("jetl --mcp: {m}");
            return 2;
        }
    };
    let settings = Settings::load();
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut input = stdin.lock();
    let mut out = stdout.lock();
    serve_mcp(&mut input, &mut out, &mut |l| answer(&root, l, &settings));
    0
}

/// Reads one JSON-RPC message per line from `input` until EOF, writing one line per reply.
pub fn serve_mcp(input: &mut dyn BufRead, mut out: &mut dyn Write, answer: &mut dyn FnMut(&[String]) -> Reply) {
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match input.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        if buf.trim_ascii().is_empty() {
            continue;
        }
        let reply = match serde_json::from_slice::<Value>(&buf) {
            Err(_) => Some(error_reply(Value::Null, -32700, "parse error")),
            Ok(Value::Object(msg)) => handle(&msg, answer),
            Ok(_) => Some(error_reply(Value::Null, -32600, "invalid request")),
        };
        if let Some(reply) = reply
            && write_frame(&mut out, &reply).is_err()
        {
            return;
        }
    }
}

fn handle(msg: &serde_json::Map<String, Value>, answer: &mut dyn FnMut(&[String]) -> Reply) -> Option<Value> {
    let method = msg.get("method")?.as_str()?;
    let id = msg.get("id")?.clone();
    let params = msg.get("params").unwrap_or(&Value::Null);
    let result = match method {
        "initialize" => {
            let asked = params["protocolVersion"].as_str().unwrap_or_default();
            let version = PROTOCOLS.iter().find(|p| **p == asked).unwrap_or(&PROTOCOLS[0]);
            Ok(json!({
                "protocolVersion": version,
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "jetl", "version": env!("CARGO_PKG_VERSION")},
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({"tools": tools()})),
        "tools/call" => call_tool(params, answer),
        _ => Err((-32601, format!("method not found: {method}"))),
    };
    Some(match result {
        Ok(r) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
        Err((code, message)) => error_reply(id, code, &message),
    })
}

fn error_reply(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

/// The `tools` array: one object per tool.
fn tools() -> Value {
    json!([
        {
            "name": "query",
            "description": QUERY_DESCRIPTION,
            "inputSchema": {
                "type": "object",
                "properties": {"requests": {"type": "array", "items": {"type": "string"}}},
                "required": ["requests"],
            },
        },
        {
            "name": "gates",
            "description": GATES_DESCRIPTION,
            "inputSchema": {"type": "object", "properties": {}},
        },
    ])
}

/// One arm per tool.
fn call_tool(params: &Value, answer: &mut dyn FnMut(&[String]) -> Reply) -> Result<Value, (i64, String)> {
    match params["name"].as_str().unwrap_or_default() {
        "query" => {
            let bad = || (-32602, BAD_REQUESTS.to_string());
            let items = params["arguments"]["requests"].as_array().ok_or_else(bad)?;
            let mut lines = Vec::new();
            for item in items {
                let s = item.as_str().ok_or_else(bad)?;
                if !s.trim().is_empty() {
                    lines.push(s.to_string());
                }
            }
            if lines.is_empty() {
                return Err(bad());
            }
            Ok(tool_result(&answer(&lines)))
        }
        "gates" => Ok(tool_result(&answer(&["gates".to_string()]))),
        other => Err((-32602, format!("unknown tool: {other}"))),
    }
}

fn tool_result(reply: &Reply) -> Value {
    let text = if reply.code == 0 { reply.out.clone() } else { format!("{}{}", reply.out, reply.err) };
    json!({"content": [{"type": "text", "text": text}], "isError": reply.code != 0})
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::path::PathBuf;

    use super::*;
    use crate::query::cli::headless;

    fn drive(frames: &[&str], answer: &mut dyn FnMut(&[String]) -> Reply) -> Vec<Value> {
        let mut input = Cursor::new(frames.join("\n").into_bytes());
        let mut out = Vec::new();
        serve_mcp(&mut input, &mut out, answer);
        String::from_utf8(out).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect()
    }

    fn never(_: &[String]) -> Reply {
        panic!("answer must not be called");
    }

    fn call(id: u32, args: &str) -> String {
        format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"query","arguments":{args}}}}}"#)
    }

    #[test]
    fn initialize_list_and_call() {
        let mut seen: Vec<Vec<String>> = Vec::new();
        let frames = [
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}"#.to_string(),
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#.to_string(),
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#.to_string(),
            call(3, r#"{"requests":["outline a.rs","  "]}"#),
        ];
        let frames: Vec<&str> = frames.iter().map(String::as_str).collect();
        let outs = drive(&frames, &mut |l| {
            seen.push(l.to_vec());
            Reply { out: "# outline a.rs\nfn a\n".into(), err: String::new(), code: 0 }
        });
        assert_eq!(outs.len(), 3);
        assert_eq!(outs.iter().map(|o| o["id"].as_u64().unwrap()).collect::<Vec<_>>(), [1, 2, 3]);
        assert_eq!(outs[0]["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(outs[0]["result"]["serverInfo"]["name"], "jetl");
        assert_eq!(outs[0]["result"]["capabilities"]["tools"], json!({}));
        let tool = &outs[1]["result"]["tools"][0];
        assert_eq!(tool["name"], "query");
        assert_eq!(tool["inputSchema"]["required"], json!(["requests"]));
        assert_eq!(tool["description"], QUERY_DESCRIPTION);
        assert_eq!(outs[1]["result"]["tools"].as_array().unwrap().len(), 2);
        assert_eq!(outs[1]["result"]["tools"][1]["name"], "gates");
        assert_eq!(outs[1]["result"]["tools"][1]["description"], GATES_DESCRIPTION);
        assert_eq!(outs[2]["result"]["content"][0]["text"], "# outline a.rs\nfn a\n");
        assert_eq!(outs[2]["result"]["isError"], false);
        assert_eq!(seen, [vec!["outline a.rs".to_string()]]);
    }

    #[test]
    fn gates_tool_asks_for_gates() {
        let a = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"gates"}}"#;
        let b = r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"gates","arguments":{}}}"#;
        let mut seen: Vec<Vec<String>> = Vec::new();
        let outs = drive(&[a, b], &mut |l| {
            seen.push(l.to_vec());
            Reply { out: "# gates\n".into(), err: String::new(), code: 0 }
        });
        assert_eq!(seen, [vec!["gates".to_string()], vec!["gates".to_string()]]);
        for o in &outs {
            assert_eq!(o["result"]["isError"], false);
            assert_eq!(o["result"]["content"][0]["text"], "# gates\n");
        }
    }

    #[test]
    fn errors_and_fallbacks() {
        let frames = [
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"1999-01-01"}}"#.to_string(),
            r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#.to_string(),
            r#"{"jsonrpc":"2.0","id":3,"method":"resources/list"}"#.to_string(),
            "{oops".to_string(),
            "[1]".to_string(),
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"nope"}}"#.to_string(),
            call(5, "{}"),
            call(6, r#"{"requests":["a",1]}"#),
            call(7, r#"{"requests":[]}"#),
            "   ".to_string(),
            r#"{"jsonrpc":"2.0","id":8,"result":{}}"#.to_string(),
            r#"{"jsonrpc":"2.0","id":"x","method":"ping"}"#.to_string(),
        ];
        let frames: Vec<&str> = frames.iter().map(String::as_str).collect();
        let outs = drive(&frames, &mut never);
        assert_eq!(outs.len(), 10);
        assert_eq!(outs[0]["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(outs[1]["result"], json!({}));
        assert_eq!(outs[2]["error"]["code"], -32601);
        assert_eq!(outs[3]["error"]["code"], -32700);
        assert_eq!(outs[3]["id"], Value::Null);
        assert_eq!(outs[4]["error"]["code"], -32600);
        assert_eq!(outs[4]["id"], Value::Null);
        assert_eq!(outs[5]["error"]["code"], -32602);
        assert_eq!(outs[5]["error"]["message"], "unknown tool: nope");
        for o in &outs[6..9] {
            assert_eq!(o["error"]["code"], -32602);
        }
        assert_eq!(outs[9]["id"], "x");
        assert_eq!(outs[9]["result"], json!({}));
    }

    #[test]
    fn failed_reply_sets_is_error() {
        let frames = [call(1, r#"{"requests":["body zz"]}"#)];
        let frames: Vec<&str> = frames.iter().map(String::as_str).collect();
        let outs = drive(&frames, &mut |_| Reply { out: "a\n".into(), err: "jetl --query: bad\n".into(), code: 2 });
        assert_eq!(outs.len(), 1);
        assert!(outs[0].get("error").is_none());
        assert_eq!(outs[0]["result"]["content"][0]["text"], "a\njetl --query: bad\n");
        assert_eq!(outs[0]["result"]["isError"], true);
    }

    #[test]
    fn query_text_equals_headless() {
        let dir = std::env::temp_dir().join(format!("jetl-mcp-headless-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let root: PathBuf = std::fs::canonicalize(&dir).unwrap();
        std::fs::write(root.join("a.rs"), "fn alpha() {}\nfn beta() { alpha(); }\n").unwrap();
        let settings = Settings { show_hidden: false, show_ignored: false, cache_dir: None };
        let lines: Vec<String> = ["outline a.rs", "refs alpha", "body beta"].map(String::from).to_vec();
        let frames = [call(1, r#"{"requests":["outline a.rs","refs alpha","body beta"]}"#)];
        let frames: Vec<&str> = frames.iter().map(String::as_str).collect();
        let outs = drive(&frames, &mut |l| headless(&root, l, &settings));
        let want = headless(&root, &lines, &settings).out;
        assert!(!want.is_empty());
        assert_eq!(outs[0]["result"]["content"][0]["text"], want.as_str());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn eof_ends_quietly() {
        assert!(drive(&[], &mut never).is_empty());
    }
}
