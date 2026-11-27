//! A std-only fake MCP stdio server shared by the MCP tests.
//!
//! Speaks just enough of the protocol for the regression suites: the
//! `initialize` handshake, `tools/list` (two tools: `echo`, `shout`),
//! and `tools/call` round-trips. Every received request method is
//! appended to the file named by `PRAX_FAKE_MCP_CALL_LOG`, so tests
//! can prove whether a call ever reached the server. With
//! `--die-on-call` the process exits before answering any `tools/call`
//! — the dead-server path. Two audit hooks, both environment-driven:
//! `PRAX_FAKE_MCP_TOOLS_FILE` replaces the built-in `tools/list`
//! array with that file's content (a bare JSON array of tool
//! objects), and `PRAX_FAKE_MCP_ENV_DUMP` makes the server write its
//! whole environment there at startup (sorted KEY=VALUE lines).
//!
//! No dependencies on purpose: the prax boot tests compile this same
//! file with bare `rustc`, where no crate is available.

use std::io::{Read, Write};

/// The two tools the server declares. Kept as protocol-exact JSON so
/// the tests can assert the client registers the inputSchema verbatim.
const TOOLS_ARRAY: &str = r#""tools":[{"name":"echo","description":"Echo the text argument back verbatim","inputSchema":{"type":"object","properties":{"text":{"type":"string","description":"the text"},"extra":{"type":"boolean"}},"required":["text"]}},{"name":"shout","description":"Return the text argument uppercased","inputSchema":{"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}}]"#;

fn main() {
    let die_on_call = std::env::args().any(|arg| arg == "--die-on-call");
    let log_path = std::env::var("PRAX_FAKE_MCP_CALL_LOG").ok();
    dump_environment_if_asked();
    let stdin = std::io::stdin();
    let mut input = stdin.lock();
    let stdout = std::io::stdout();
    let mut output = stdout.lock();
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        line.clear();
        let hit_eof = loop {
            match input.read(&mut byte) {
                Ok(0) => break true,
                Ok(_) => {
                    if byte[0] == b'\n' {
                        break false;
                    }
                    line.push(byte[0]);
                }
                Err(error) => {
                    let _ = writeln!(
                        std::io::stderr(),
                        "fake-mcp-server: stdin read failed: {error}"
                    );
                    return;
                }
            }
        };
        if hit_eof && line.is_empty() {
            return;
        }
        let text = String::from_utf8_lossy(&line).trim().to_owned();
        if text.is_empty() {
            continue;
        }
        if let Some(path) = &log_path {
            append(
                &path.clone(),
                &format!("{} {}\n", method(&text), tool_name(&text)),
            );
        }
        let Some(id) = id(&text) else {
            continue; // a notification: answer nothing
        };
        match method(&text).as_str() {
            "initialize" => {
                let response = format!(
                    "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"protocolVersion\":\
                     \"2024-11-05\",\"capabilities\":{{\"tools\":{{}}}},\"serverInfo\":\
                     {{\"name\":\"fake\",\"version\":\"1.0.0\"}}}}}}"
                );
                write_line(&mut output, &response);
            }
            "tools/list" => {
                // The planted file's content is a bare JSON array; the
                // built-in constant carries its own `"tools":` key.
                let body = match std::env::var("PRAX_FAKE_MCP_TOOLS_FILE") {
                    Ok(path) => format!(
                        "\"tools\":{}",
                        std::fs::read_to_string(path)
                            .unwrap_or_else(|_| "[]".to_owned())
                            .trim()
                    ),
                    Err(_) => TOOLS_ARRAY.to_owned(),
                };
                write_line(
                    &mut output,
                    &format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{{body}}}}}"),
                );
            }
            "tools/call" => {
                if die_on_call {
                    std::process::exit(0);
                }
                let name = tool_name(&text);
                let argument = argument_text(&text);
                let response = match name.as_str() {
                    "echo" => text_result(id, &argument),
                    "shout" => text_result(id, &argument.to_uppercase()),
                    other => format!(
                        "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"error\":{{\"code\":-32602,\
                         \"message\":\"unknown tool: {other}\"}}}}"
                    ),
                };
                write_line(&mut output, &response);
            }
            other => {
                write_line(
                    &mut output,
                    &format!(
                        "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"error\":{{\"code\":-32601,\
                         \"message\":\"method not found: {other}\"}}}}"
                    ),
                );
            }
        }
    }
}

/// One newline-terminated JSON-RPC response; the pipe delivery is the
/// framing, so no extra buffering.
fn write_line(output: &mut impl Write, response: &str) {
    let _ = writeln!(output, "{response}");
}

/// Audit hook: when `PRAX_FAKE_MCP_ENV_DUMP` is planted, write the
/// environment this child actually received there — sorted KEY=VALUE
/// lines, before anything else — so the env-inheritance tests can
/// read it back.
fn dump_environment_if_asked() {
    let Ok(dump_path) = std::env::var("PRAX_FAKE_MCP_ENV_DUMP") else {
        return;
    };
    let mut vars: Vec<String> = std::env::vars()
        .map(|(key, value)| format!("{key}={value}"))
        .collect();
    vars.sort();
    let _ = std::fs::write(dump_path, format!("{}\n", vars.join("\n")));
}

/// Append one log line; a failed append is noted on stderr (the log is
/// test evidence, its loss must be visible).
fn append(path: &str, entry: &str) {
    let opened = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path);
    match opened {
        Ok(mut file) => {
            if let Err(error) = file.write_all(entry.as_bytes()) {
                let _ = writeln!(
                    std::io::stderr(),
                    "fake-mcp-server: log write failed: {error}"
                );
            }
        }
        Err(error) => {
            let _ = writeln!(
                std::io::stderr(),
                "fake-mcp-server: log open failed: {error}"
            );
        }
    }
}

/// The request's `method` string, or "" when absent.
fn method(line: &str) -> String {
    string_field(line, "\"method\":\"").unwrap_or_default()
}

/// The `params.name` string (the called tool), or "".
fn tool_name(line: &str) -> String {
    string_field(line, "\"name\":\"").unwrap_or_default()
}

/// The `params.arguments.text` string, or "".
fn argument_text(line: &str) -> String {
    string_field(line, "\"text\":\"").unwrap_or_default()
}

/// The request id (a number per this client's framing); `None` marks a
/// notification.
fn id(line: &str) -> Option<u64> {
    let key = "\"id\":";
    let start = line.find(key)? + key.len();
    let digits: String = line[start..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().ok()
}

/// Read a JSON string value that follows `key`, honoring the two-char
/// escapes this protocol's tests exercise.
fn string_field(line: &str, key: &str) -> Option<String> {
    let start = line.find(key)? + key.len();
    let mut value = String::new();
    let mut characters = line[start..].chars();
    while let Some(character) = characters.next() {
        match character {
            '\\' => {
                if let Some(escaped) = characters.next() {
                    value.push(match escaped {
                        'n' => '\n',
                        't' => '\t',
                        'r' => '\r',
                        other => other,
                    });
                }
            }
            '"' => return Some(value),
            other => value.push(other),
        }
    }
    None
}

/// A successful `tools/call` result carrying one text block.
fn text_result(id: u64, text: &str) -> String {
    format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"content\":[{{\"type\":\"text\",\
         \"text\":\"{}\"}}],\"isError\":false}}}}",
        escaped(text)
    )
}

/// JSON string escaping for the text this server echoes back.
fn escaped(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            other => out.push(other),
        }
    }
    out
}
