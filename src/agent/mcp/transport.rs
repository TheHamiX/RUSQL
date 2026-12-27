//! The input thread can cancel a pending or running query while a single SQL
//! worker owns the database and serializes all responses. No unbounded queue.
use super::*;
use crate::CancellationToken;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Mutex};

#[derive(Default)]
struct ElicitResponses {
    waiting: HashMap<String, mpsc::Sender<Json>>,
    early: HashMap<String, Json>,
}

#[derive(Default)]
struct InFlight {
    // JSON-encoded IDs distinguish integer 1 from string "1".
    pending: HashMap<String, bool>,
    running: Option<String>,
}
impl InFlight {
    fn cancel(&mut self, id: &Json, token: &CancellationToken) {
        let key = render_compact(id);
        if let Some(cancelled) = self.pending.get_mut(&key) {
            *cancelled = true;
            if self.running.as_ref() == Some(&key) {
                token.cancel();
            }
        }
    }
    fn begin(&mut self, key: &Option<String>, token: &CancellationToken) -> bool {
        if let Some(id) = key {
            if self.pending.get(id).copied() == Some(true) {
                self.pending.remove(id);
                return false;
            }
        }
        self.running = key.clone();
        token.reset();
        true
    }
    fn finish(&mut self, key: &Option<String>) -> bool {
        self.running = None;
        !key.as_ref()
            .and_then(|k| self.pending.remove(k))
            .unwrap_or(false)
    }
}
struct Job {
    key: Option<String>,
    message: Reply<Json>,
}

impl Session {
    /// Serve local MCP tools. Use one session per trusted client. The worker
    /// serializes SQL and the reader watches for cancellation notifications.
    pub fn serve_mcp(
        &mut self,
        mut input: impl BufRead,
        mut output: impl Write + Send,
    ) -> io::Result<()> {
        let token = self.interrupt.clone();
        let state = Mutex::new(InFlight::default());
        let responses = Mutex::new(ElicitResponses::default());
        let result = std::thread::scope(|scope| {
            let (tx, rx) = mpsc::sync_channel::<Job>(8);
            let worker = std::thread::Builder::new()
                .name("rusql-mcp".into())
                .stack_size(8 * 1024 * 1024)
                .spawn_scoped(scope, || -> io::Result<()> {
                    let rx = rx;
                    let mut protocol = Protocol::default();
                    for job in rx {
                        if !state.lock().expect("request state").begin(&job.key, &token) {
                            continue;
                        }
                        let started_with_preview =
                            matches!(&self.source, Source::Writer(w) if w.has_preview());
                        let response = if let Some(response) = elicit_commit(
                            self,
                            &protocol,
                            &job.message,
                            &responses,
                            &mut output,
                        )? {
                            Some(response)
                        } else {
                            protocol.handle(self, job.message)
                        };
                        if !state.lock().expect("request state").finish(&job.key) {
                            // Cancelled previews have no delivered handle. Never
                            // abandon a transaction created by an earlier request.
                            if !started_with_preview {
                                self.disconnect()?;
                            }
                            continue;
                        }
                        if let Some(response) = response {
                            writeln!(output, "{response}")?;
                            output.flush()?;
                        }
                    }
                    Ok(())
                })?;
            let mut buf = Vec::new();
            while let Some(mut message) = read_message(&mut input, &mut buf)? {
                let mut key = None;
                if let Ok(Json::Object(ref response)) = message {
                    if get(response, "method").is_none()
                        && get(response, "id").is_some_and(valid_id)
                        && (get(response, "result").is_some() || get(response, "error").is_some())
                    {
                        let key = render_compact(get(response, "id").expect("checked id"));
                        let value = match &message {
                            Ok(value) => value.clone(),
                            Err(_) => unreachable!("matched Ok above"),
                        };
                        let mut pending = responses.lock().expect("elicitation state");
                        if let Some(tx) = pending.waiting.remove(&key) {
                            let _ = tx.send(value);
                        } else if pending.early.len() < 32 {
                            pending.early.insert(key, value);
                        }
                        continue;
                    }
                }
                if let Ok(Json::Object(ref mut request)) = message {
                    if get(request, "id").is_none()
                        && matches!(get(request,"jsonrpc"),Some(Json::String(v)) if v=="2.0")
                        && text(request, "method").ok() == Some("notifications/cancelled")
                    {
                        if let Some(Json::Object(params)) = get(request, "params") {
                            if let Some(id) = get(params, "requestId").filter(|v| valid_id(v)) {
                                state.lock().expect("request state").cancel(id, &token);
                            }
                        }
                        continue;
                    }
                    if let Some(id) = get(request, "id").filter(|v| valid_id(v)) {
                        let k = render_compact(id);
                        let mut live = state.lock().expect("request state");
                        if let std::collections::hash_map::Entry::Vacant(entry) =
                            live.pending.entry(k.clone())
                        {
                            entry.insert(false);
                            key = Some(k);
                        } else {
                            message = Err(invalid("duplicate in-flight request id"));
                        }
                    }
                }
                if tx.send(Job { key, message }).is_err() {
                    break;
                }
            }
            drop(tx);
            worker
                .join()
                .map_err(|_| io::Error::other("MCP worker stopped"))?
        });
        self.disconnect()?;
        result
    }

    /// Serve MCP JSON-RPC over HTTP POST `/mcp` on a local listener. Each
    /// request returns one JSON-RPC response (or 202 for notifications).
    pub fn serve_mcp_http(&mut self, listener: std::net::TcpListener) -> io::Result<()> {
        let mut protocol = Protocol::default();
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            if let Err(error) = serve_http_request(&mut stream, self, &mut protocol) {
                let _ = write_http(&mut stream, "400 Bad Request", &error.to_string());
            }
        }
        Ok(())
    }
}

fn serve_http_request(
    stream: &mut std::net::TcpStream,
    session: &mut Session,
    protocol: &mut Protocol,
) -> io::Result<()> {
    use std::io::Read;
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            return Ok(());
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break position;
        }
        if buffer.len() > 64 * 1024 {
            return write_http(
                stream,
                "431 Request Header Fields Too Large",
                "headers too large",
            );
        }
    };
    let head = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
    let mut request_line = head.lines().next().unwrap_or("").split_whitespace();
    let method = request_line.next().unwrap_or("").to_string();
    let path = request_line.next().unwrap_or("/").to_string();
    if method == "OPTIONS" {
        return write_http(stream, "204 No Content", "");
    }
    if method == "GET" && (path == "/" || path == "/mcp") {
        return write_http(
            stream,
            "200 OK",
            "{\"name\":\"rusql\",\"transport\":\"mcp-http\"}",
        );
    }
    if method != "POST" || (path != "/mcp" && path != "/") {
        return write_http(stream, "404 Not Found", "not found");
    }
    let mut content_length = 0usize;
    for line in head.lines().skip(1) {
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap_or(0);
            }
        }
    }
    if content_length > 1024 * 1024 {
        return write_http(stream, "413 Payload Too Large", "request too large");
    }
    let mut body = buffer[header_end + 4..].to_vec();
    while body.len() < content_length {
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    body.truncate(content_length);
    let mut bytes = body.as_slice();
    let mut line_buffer = Vec::new();
    let message = match read_message(&mut bytes, &mut line_buffer) {
        Ok(Some(message)) => message,
        Ok(None) => return write_http(stream, "400 Bad Request", "empty body"),
        Err(error) => return write_http(stream, "400 Bad Request", &error.to_string()),
    };
    let response = protocol.handle(session, message);
    match response {
        Some(response) => {
            let response = response.lines().last().unwrap_or("");
            write_http(stream, "200 OK", response)
        }
        None => write_http(stream, "202 Accepted", ""),
    }
}

fn write_http(stream: &mut std::net::TcpStream, status: &str, body: &str) -> io::Result<()> {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes())?;
    stream.flush()
}

fn elicitation_approved(response: &Json) -> bool {
    let Json::Object(fields) = response else {
        return false;
    };
    let Some(Json::Object(result)) = get(fields, "result") else {
        return false;
    };
    if !matches!(get(result, "action"), Some(Json::String(action)) if action == "accept") {
        return false;
    }
    match get(result, "content") {
        Some(Json::Object(content)) => match get(content, "approve") {
            Some(Json::Bool(value)) => *value,
            _ => true,
        },
        _ => true,
    }
}

/// Before handling a commit over stdio, ask an elicitation-capable client to
/// approve the pending preview. Returns Ok(Some(response)) when the client
/// declined and the worker should answer directly; Ok(None) lets the normal
/// protocol path proceed.
fn elicit_commit<W: Write>(
    session: &mut Session,
    protocol: &Protocol,
    message: &Reply<Json>,
    responses: &Mutex<ElicitResponses>,
    output: &mut W,
) -> io::Result<Option<String>> {
    let Ok(Json::Object(request)) = message else {
        return Ok(None);
    };
    if text(request, "method").ok() != Some("tools/call") || !protocol.client_elicit() {
        return Ok(None);
    }
    let Some(Json::Object(params)) = get(request, "params") else {
        return Ok(None);
    };
    if text(params, "name").ok() != Some("rusql_commit") {
        return Ok(None);
    }
    let Some(Json::Object(arguments)) = get(params, "arguments") else {
        return Ok(None);
    };
    let Some(Json::String(preview_id)) = get(arguments, "preview_id") else {
        return Ok(None);
    };
    let Some((pending_id, affected)) = session.pending_preview_summary() else {
        return Ok(None);
    };
    if &pending_id != preview_id {
        return Ok(None);
    }
    static NEXT_ELICIT: AtomicU64 = AtomicU64::new(1);
    let server_id = format!(
        "rusql-elicit-{}",
        NEXT_ELICIT.fetch_add(1, Ordering::Relaxed)
    );
    let prompt = format!(
        "Approve committing {affected} staged row(s) from preview {preview_id}?"
    );
    let request_json = object([
        ("jsonrpc", string("2.0")),
        ("id", Json::String(server_id.clone())),
        ("method", string("elicitation/create")),
        (
            "params",
            object([
                ("message", string(prompt)),
                (
                    "requestedSchema",
                    object([
                        ("type", string("object")),
                        (
                            "properties",
                            object([(
                                "approve",
                                object([
                                    ("type", string("boolean")),
                                    ("title", string("Approve commit")),
                                ]),
                            )]),
                        ),
                        ("required", Json::Array(vec![string("approve")])),
                    ]),
                ),
            ]),
        ),
    ]);
    let (sender, receiver) = mpsc::channel();
    let early = {
        let mut state = responses.lock().expect("elicitation state");
        if let Some(response) = state.early.remove(&server_id) {
            Some(response)
        } else {
            state.waiting.insert(server_id.clone(), sender);
            None
        }
    };
    writeln!(output, "{}", render_compact(&request_json))?;
    output.flush()?;
    let response = match early {
        Some(response) => response,
        None => match receiver.recv_timeout(std::time::Duration::from_secs(60)) {
            Ok(response) => response,
            Err(_) => {
                responses
                    .lock()
                    .expect("elicitation state")
                    .waiting
                    .remove(&server_id);
                Json::Null
            }
        },
    };
    if elicitation_approved(&response) {
        return Ok(None);
    }
    let _ = session.handle(&format!(
        "{{\"op\":\"discard\",\"preview_id\":\"{preview_id}\"}}"
    ));
    let reason = if response == Json::Null {
        "client did not approve the commit"
    } else {
        "client declined the commit"
    };
    let modern = get(params, "_meta")
        .and_then(|meta| fields(meta).ok())
        .is_some_and(|meta| get(meta, super::VERSION).is_some());
    let mut result = vec![
        ("isError".into(), Json::Bool(true)),
        (
            "content".into(),
            Json::Array(vec![object([
                ("type", string("text")),
                ("text", string(reason)),
            ])]),
        ),
        (
            "structuredContent".into(),
            object([(
                "error",
                object([
                    ("code", string("approval_denied")),
                    ("message", string(reason)),
                ]),
            )]),
        ),
    ];
    if modern {
        result.push(("resultType".into(), string("complete")));
        result.push((
            "_meta".into(),
            object([("io.modelcontextprotocol/serverInfo", info())]),
        ));
    }
    Ok(Some(response(
        get(request, "id").cloned(),
        Ok(Json::Object(result)),
    )))
}
