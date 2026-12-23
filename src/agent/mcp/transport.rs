//! The input thread can cancel a pending or running query while a single SQL
//! worker owns the database and serializes all responses. No unbounded queue.
use super::*;
use crate::CancellationToken;
use std::collections::HashMap;
use std::sync::{mpsc, Mutex};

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
                        let response = protocol.handle(self, job.message);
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
}
