//! A minimal HTTP/1.1 mock gateway: raw `TcpListener`, one scripted
//! response per connection, every request captured for assertions.
//!
//! The client sends `Connection: close`-friendly traffic — each canned
//! response carries `Connection: close`, so one request consumes one
//! script entry and one captured record, in order.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::Mutex;

use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::net::TcpStream;

/// One request the mock captured.
#[derive(Debug, Clone)]
pub(crate) struct CapturedRequest {
    /// The request method.
    pub(crate) method: String,
    /// The request target, path plus query.
    pub(crate) target: String,
    /// The `Authorization` header value, when presented.
    pub(crate) authorization: Option<String>,
    /// The raw request body.
    pub(crate) body: String,
}

/// One scripted response.
pub(crate) struct ScriptedResponse {
    /// The HTTP status line code.
    pub(crate) status: u16,
    /// The `Content-Type` header.
    pub(crate) content_type: String,
    /// The body, written whole under a `Content-Length`.
    pub(crate) body: String,
    /// When set, the body is written in these pieces (with pauses) —
    /// how the SSE split-frame test asks the TCP layer for separate
    /// segments.
    pub(crate) write_parts: Option<Vec<String>>,
}

impl ScriptedResponse {
    /// A JSON response.
    pub(crate) fn json(status: u16, body: impl Into<String>) -> Self {
        Self {
            status,
            content_type: "application/json".to_owned(),
            body: body.into(),
            write_parts: None,
        }
    }

    /// An SSE response, delivered as one write.
    pub(crate) fn sse(body: impl Into<String>) -> Self {
        Self {
            status: 200,
            content_type: "text/event-stream".to_owned(),
            body: body.into(),
            write_parts: None,
        }
    }

    /// An SSE response whose body is written piecewise, separated by
    /// pauses so the TCP layer delivers separate reads.
    pub(crate) fn sse_chunked(parts: Vec<String>) -> Self {
        Self {
            status: 200,
            content_type: "text/event-stream".to_owned(),
            body: parts.concat(),
            write_parts: Some(parts),
        }
    }
}

/// A mock gateway on an ephemeral loopback port.
pub(crate) struct MockGateway {
    /// The address to point [`prax_gateway_client::GatewayClient`] at.
    pub(crate) addr: SocketAddr,
    /// The captured requests, in connection order.
    requests: Arc<Mutex<Vec<CapturedRequest>>>,
}

impl MockGateway {
    /// Start the mock with a script: the nth connection gets the nth
    /// script entry. When the script is exhausted, no new connection is
    /// answered.
    pub(crate) async fn start(script: Vec<ScriptedResponse>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("loopback bind on an ephemeral port");
        let addr = listener.local_addr().expect("bound listener has an addr");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let mut script = std::collections::VecDeque::from(script);
        let captured = Arc::clone(&requests);
        tokio::spawn(async move {
            while let Some(response) = script.pop_front() {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let captured = Arc::clone(&captured);
                tokio::spawn(serve(stream, response, captured));
            }
        });
        Self { addr, requests }
    }

    /// The base URL for the client.
    #[must_use]
    pub(crate) fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// The captured requests so far.
    pub(crate) fn requests(&self) -> Vec<CapturedRequest> {
        self.requests.lock().expect("capture log lock").clone()
    }
}

async fn serve(
    mut stream: TcpStream,
    response: ScriptedResponse,
    log: Arc<Mutex<Vec<CapturedRequest>>>,
) {
    // Read the head, then any content-length body, before answering.
    let mut buffered = Vec::new();
    let mut chunk = [0_u8; 2048];
    loop {
        if buffered.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
        let read = stream
            .read(&mut chunk)
            .await
            .expect("mock reads a loopback request");
        if read == 0 {
            break;
        }
        buffered.extend_from_slice(&chunk[..read]);
    }
    let head = String::from_utf8_lossy(&buffered).into_owned();
    let (head, mut body) = match head.split_once("\r\n\r\n") {
        Some((head, body)) => (head.to_owned(), body.to_owned()),
        None => (head, String::new()),
    };
    let content_length = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if name.trim().eq_ignore_ascii_case("content-length") {
                value.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .unwrap_or(0);
    while body.len() < content_length {
        let read = stream
            .read(&mut chunk)
            .await
            .expect("mock reads a loopback request body");
        if read == 0 {
            break;
        }
        body.push_str(&String::from_utf8_lossy(&chunk[..read]));
    }

    let mut lines = head.lines();
    let request_line = lines.next().unwrap_or_default();
    let mut fields = request_line.split_whitespace();
    let method = fields.next().unwrap_or_default().to_owned();
    let target = fields.next().unwrap_or_default().to_owned();
    let authorization = lines
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if name.trim().eq_ignore_ascii_case("authorization") {
                Some(value.trim().to_owned())
            } else {
                None
            }
        })
        .map(|value| value.trim().to_owned());
    log.lock().expect("capture log lock").push(CapturedRequest {
        method,
        target,
        authorization,
        body,
    });

    let reason = match response.status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        _ => "Error",
    };
    let head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        response.status,
        reason,
        response.content_type,
        response.body.len()
    );
    stream
        .write_all(head.as_bytes())
        .await
        .expect("mock writes the response head");
    match response.write_parts {
        Some(parts) => {
            for part in parts {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                stream
                    .write_all(part.as_bytes())
                    .await
                    .expect("mock writes an SSE part");
            }
        }
        None => {
            stream
                .write_all(response.body.as_bytes())
                .await
                .expect("mock writes the response body");
        }
    }
    // The Connection: close header plus the drop end the response.
    let _ = stream.shutdown().await;
}
