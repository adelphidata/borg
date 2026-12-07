//! Session gRPC service.
//!
//! Wires the Session proto onto a [`SessionRegistry`] of live
//! [`SessionHost`]s. Construction is injection-
//! based: the daemon decides how to build a backend (real `Agent` or test
//! stub) and hands the registry + factory to this service.

use crate::session::{convert, SessionHost, SessionRegistry};
use async_trait::async_trait;
use cortex::conversation::RewindTarget;
use futures_util::{Stream, StreamExt};
use protocols::session::{
    acp_client_message, acp_fs_request, acp_fs_response, acp_server_message,
    session_server::Session, AcpClientMessage, AcpFsCapabilities, AcpFsError, AcpFsRequest,
    AcpFsResponse, AcpReadTextFileRequest, AcpReadTextFileResponse, AcpServerMessage,
    AcpWriteTextFileRequest, AcpWriteTextFileResponse, AgentEvent, AppendAssistantMessageRequest,
    AutoSaveRequest, CancelRequest, CancelResponse, ClearRequest, CloseRequest, CloseResponse,
    CompactRequest, CompactResponse, ContextBreakdown, ContextComponent, Empty, ExecShellRequest,
    ExecShellResponse, ForkRequest, ForkResponse, InlineDocument, ListPathsRequest,
    LoadSessionRequest, LoadSessionResponse, NewSessionRequest, NewSessionResponse, OpenRequest,
    OpenResponse, PathEntry, PathList, PromptResponse, RewindRequest, RewindResponse,
    RollbackRequest, RollbackResponse, SendRequest, SessionState, SessionStateRequest,
    SteerRequest, StreamRequest, UndoPoint, UndoRequest, UndoResponse,
};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot, Mutex};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status as TStatus, Streaming};
use uuid::Uuid;

/// Factory: given an optional `resume_id`, build a fresh [`SessionHost`].
/// Boxed-future signature (instead of `async fn` in trait) keeps the trait
/// object-safe so the daemon can swap implementations at runtime.
pub trait SessionFactory: Send + Sync + 'static {
    /// Construct a new session host. May return an error if the underlying
    /// agent failed to initialize (bad config, missing API key, etc.).
    ///
    /// Async because constructing an `Agent` now opens the SQLite handle and
    /// hooks via the libsql async layer. Returned future borrows `self` so the
    /// implementor can stash references without cloning.
    fn open<'a>(
        &'a self,
        resume_id: Option<&'a str>,
        execution_context: Option<cortex::execution_context::ExecutionContext>,
    ) -> Pin<Box<dyn Future<Output = Result<SessionHost, anyhow::Error>> + Send + 'a>>;
}

/// Where the client asked the session to work, or `None` when it left the
/// choice to the daemon. `Err` is the reason a named folder cannot be used.
///
/// Any workspace field makes a confined session, whatever the value of
/// `enforce_workspace_root`: clients that send one have always been
/// confined, and an older client must not lose that. `working_dir` is the
/// unconfined form and only counts when no workspace field is set.
fn requested_context(
    req: &OpenRequest,
) -> Result<Option<cortex::execution_context::ExecutionContext>, String> {
    use cortex::execution_context::ExecutionContext;
    use std::path::{Path, PathBuf};

    if !req.workspace_cwd.is_empty() || !req.workspace_root.is_empty() || req.enforce_workspace_root
    {
        let workspace_cwd = PathBuf::from(&req.workspace_cwd);
        let workspace_root = if req.workspace_root.is_empty() {
            workspace_cwd.clone()
        } else {
            PathBuf::from(&req.workspace_root)
        };
        return ExecutionContext::for_workspace(workspace_cwd, workspace_root)
            .map(Some)
            .map_err(|e| format!("invalid workspace context: {e}"));
    }
    if req.working_dir.is_empty() {
        return Ok(None);
    }
    let dir = Path::new(&req.working_dir);
    if dir.is_absolute() && !dir.is_dir() {
        // The client is somewhere this daemon cannot work: another machine's
        // path over a forwarded socket, or a folder it may not enter. The
        // session opens as one that named no folder, and the answer to
        // `Open` says where that is.
        tracing::warn!(
            "the client's folder {} is not a folder here; the session gets the default",
            dir.display()
        );
        return Ok(None);
    }
    ExecutionContext::unrestricted_in(dir)
        .map(Some)
        .map_err(|e| format!("invalid working folder: {e:#}"))
}

/// The answer to `Open` for `host`: the folder is the one the host works in,
/// which for a session that was still live is not the one the request named.
fn opened(host: &SessionHost) -> OpenResponse {
    OpenResponse {
        session_id: host.id().to_string(),
        last_event_seq: host.last_event_seq(),
        working_dir: host
            .working_dir()
            .map(|dir| dir.to_string_lossy().into_owned())
            .unwrap_or_default(),
    }
}

/// Type alias for the boxed server-stream future returned by Send/Stream.
pub type EventStream = Pin<Box<dyn Stream<Item = Result<AgentEvent, TStatus>> + Send + 'static>>;
/// Type alias for the boxed ACP bidi server-stream.
pub type AcpEventStream =
    Pin<Box<dyn Stream<Item = Result<AcpServerMessage, TStatus>> + Send + 'static>>;

/// Upper bound on a single ACP fs round-trip. The bridge holds the agent's
/// async Mutex while it waits for the IDE — without a deadline a slow or
/// hung client stalls the whole session indefinitely.
const ACP_FS_CALLBACK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// The user's message with any attached documents rendered ahead of it.
///
/// The content model has no document part, so a document reaches the model as
/// text — labelled with its filename and inside the untrusted-content boundary,
/// because a file arrives *through* the user rather than *from* them.
///
/// Composed here rather than inside the backend so a file Borg cannot read is
/// refused as the answer to `Send`. The web client checks the same thing before
/// it uploads; that check is a courtesy, and this one is the boundary — any
/// other caller reaches the same daemon.
#[allow(clippy::result_large_err)]
fn compose_turn_text(text: String, documents: Vec<InlineDocument>) -> Result<String, TStatus> {
    if documents.is_empty() {
        return Ok(text);
    }
    let mut parts = Vec::with_capacity(documents.len() + 1);
    for document in documents {
        let document = cortex::session_types::InlineDocument {
            filename: document.filename,
            mime_type: document.mime_type,
            content: document.content,
        };
        parts.push(
            document
                .to_text_part()
                .map_err(|e| TStatus::invalid_argument(e.to_string()))?,
        );
    }
    // The user's own words go last, so the instruction reads against the
    // material rather than ahead of it.
    parts.push(text);
    Ok(parts.join("\n\n"))
}

/// Read the gRPC `grpc-timeout` header off an inbound request and convert it
/// into an absolute wall-clock deadline. Returns `None` when the client did
/// not set a deadline OR the header is malformed (treat malformed as absent
/// rather than aborting the call — the watcher is a best-effort observability
/// improvement, not a security boundary). Logs at WARN when a header was
/// present but unparseable so future tickets can disambiguate "client sent
/// no deadline" from "we ignored garbage".
fn parse_grpc_deadline<T>(req: &Request<T>) -> Option<std::time::Instant> {
    let header = req.metadata().get("grpc-timeout")?;
    let raw = match header.to_str() {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(error = %e, "grpc-timeout header is not valid UTF-8; ignoring");
            return None;
        }
    };
    match parse_grpc_timeout(raw) {
        Some(timeout) => Some(std::time::Instant::now() + timeout),
        None => {
            tracing::warn!(raw, "grpc-timeout header malformed; ignoring");
            None
        }
    }
}

/// Parse a gRPC timeout header value (`<num><unit>`, e.g. `120S`, `100m`).
/// Units per https://grpc.io/docs/guides/wire-format-protocol/: H, M, S, m,
/// u, n. Returns `None` for malformed input or for values that overflow `u64`
/// nanoseconds. Rejects non-ASCII input — `split_at` operates on byte
/// indices, so a multibyte trailing codepoint (e.g. `"120Ω"`) would otherwise
/// panic mid-codepoint on attacker-supplied metadata.
fn parse_grpc_timeout(s: &str) -> Option<std::time::Duration> {
    if !s.is_ascii() || s.len() < 2 {
        return None;
    }
    let (num_str, unit) = s.split_at(s.len() - 1);
    let n: u64 = num_str.parse().ok()?;
    let nanos = match unit {
        "H" => n.checked_mul(3_600_000_000_000)?,
        "M" => n.checked_mul(60_000_000_000)?,
        "S" => n.checked_mul(1_000_000_000)?,
        "m" => n.checked_mul(1_000_000)?,
        "u" => n.checked_mul(1_000)?,
        "n" => n,
        _ => return None,
    };
    Some(std::time::Duration::from_nanos(nanos))
}

type AcpFsResponseSender = oneshot::Sender<Result<AcpFsResponse, String>>;
type PendingAcpFsRequests = Arc<Mutex<std::collections::HashMap<String, AcpFsResponseSender>>>;

struct GrpcAcpTextFileBridge {
    fs_tx: mpsc::Sender<Result<AcpServerMessage, TStatus>>,
    pending: PendingAcpFsRequests,
    capabilities: AcpFsCapabilities,
}

impl GrpcAcpTextFileBridge {
    async fn request(&self, request: AcpFsRequest) -> Result<AcpFsResponse, String> {
        let (tx, rx) = oneshot::channel();
        let request_id = request.request_id.clone();
        {
            let mut pending = self.pending.lock().await;
            pending.insert(request_id.clone(), tx);
        }
        if let Err(e) = self
            .fs_tx
            .send(Ok(AcpServerMessage {
                kind: Some(acp_server_message::Kind::FsRequest(request)),
            }))
            .await
        {
            let mut pending = self.pending.lock().await;
            pending.remove(&request_id);
            return Err(format!("failed to send ACP fs request to client: {e}"));
        }
        // Bound the wait so a hung IDE can't pin the agent's lock indefinitely.
        // On timeout we proactively evict our pending entry so the inbound
        // task doesn't accumulate orphaned senders for the lifetime of the
        // session (A8).
        match tokio::time::timeout(ACP_FS_CALLBACK_TIMEOUT, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => {
                self.pending.lock().await.remove(&request_id);
                Err("ACP fs client disconnected before replying".to_string())
            }
            Err(_) => {
                self.pending.lock().await.remove(&request_id);
                Err(format!(
                    "ACP fs client did not reply within {}s",
                    ACP_FS_CALLBACK_TIMEOUT.as_secs()
                ))
            }
        }
    }
}

impl cortex::execution_context::TextFileBridge for GrpcAcpTextFileBridge {
    fn supports_read_text_file(&self) -> bool {
        self.capabilities.read_text_file
    }

    fn supports_write_text_file(&self) -> bool {
        self.capabilities.write_text_file
    }

    fn read_text_file(&self, path: &std::path::Path) -> anyhow::Result<String> {
        if !self.supports_read_text_file() {
            anyhow::bail!("ACP client did not advertise fs.read_text_file");
        }
        let request = AcpFsRequest {
            request_id: Uuid::new_v4().to_string(),
            kind: Some(acp_fs_request::Kind::ReadTextFile(AcpReadTextFileRequest {
                path: path.to_string_lossy().to_string(),
            })),
        };
        let response = tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(self.request(request))
        })
        .map_err(anyhow::Error::msg)?;
        match response.kind {
            Some(acp_fs_response::Kind::ReadTextFile(AcpReadTextFileResponse { content })) => {
                Ok(content)
            }
            Some(acp_fs_response::Kind::Error(AcpFsError { message })) => anyhow::bail!(message),
            _ => anyhow::bail!("ACP fs client returned wrong response kind for read_text_file"),
        }
    }

    fn write_text_file(&self, path: &std::path::Path, content: &str) -> anyhow::Result<()> {
        if !self.supports_write_text_file() {
            anyhow::bail!("ACP client did not advertise fs.write_text_file");
        }
        let request = AcpFsRequest {
            request_id: Uuid::new_v4().to_string(),
            kind: Some(acp_fs_request::Kind::WriteTextFile(
                AcpWriteTextFileRequest {
                    path: path.to_string_lossy().to_string(),
                    content: content.to_string(),
                },
            )),
        };
        let response = tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(self.request(request))
        })
        .map_err(anyhow::Error::msg)?;
        match response.kind {
            Some(acp_fs_response::Kind::WriteTextFile(AcpWriteTextFileResponse {})) => Ok(()),
            Some(acp_fs_response::Kind::Error(AcpFsError { message })) => anyhow::bail!(message),
            _ => anyhow::bail!("ACP fs client returned wrong response kind for write_text_file"),
        }
    }
}

/// Session service implementation.
pub struct SessionSvc {
    registry: SessionRegistry,
    factory: Arc<dyn SessionFactory>,
    /// Refuse new turns while the emergency stop (`borg pause`) is engaged.
    /// Off by default so transport tests never read a settings DB.
    pause_gate: bool,
}

impl SessionSvc {
    /// Construct a new Session service against `registry` using `factory` for
    /// new session creation.
    pub fn new(registry: SessionRegistry, factory: Arc<dyn SessionFactory>) -> Self {
        Self {
            registry,
            factory,
            pause_gate: false,
        }
    }

    /// Refuse `Send` and `AcpTurn` while `borg pause` is engaged, the same
    /// stop the session executor applies to gateway turns. Without it the
    /// TUI, `borg ask`, desktop, and web kept running new turns while paused.
    pub fn with_emergency_pause_gate(mut self) -> Self {
        self.pause_gate = true;
        self
    }

    async fn paused_notice(&self) -> Option<String> {
        if !self.pause_gate {
            return None;
        }
        crate::session::executor::emergency_pause_notice().await
    }

    #[allow(clippy::result_large_err)]
    fn host_or_err(&self, id: &str) -> Result<SessionHost, TStatus> {
        self.registry
            .get(id)
            .ok_or_else(|| TStatus::not_found(format!("session `{id}` not found")))
    }
}

#[async_trait]
impl Session for SessionSvc {
    type SendStream = EventStream;
    type StreamStream = EventStream;
    type AcpTurnStream = AcpEventStream;

    async fn open(&self, req: Request<OpenRequest>) -> Result<Response<OpenResponse>, TStatus> {
        let req = req.into_inner();
        let resume = (!req.resume_id.is_empty()).then_some(req.resume_id.as_str());
        let execution_context = requested_context(&req).map_err(TStatus::invalid_argument)?;

        // If resuming and the host is still live, just hand back its cursor.
        if let Some(id) = resume {
            if let Some(host) = self.registry.get(id) {
                return Ok(Response::new(opened(&host)));
            }
        }

        let host = self
            .factory
            .open(resume, execution_context)
            .await
            .map_err(|e| TStatus::internal(format!("session open failed: {e}")))?;
        let response = opened(&host);
        self.registry.insert(host);
        Ok(Response::new(response))
    }

    async fn send(&self, req: Request<SendRequest>) -> Result<Response<Self::SendStream>, TStatus> {
        // Capture the gRPC client's wall-clock deadline (if any) BEFORE consuming
        // the request. The deadline arrives in the `grpc-timeout` header
        // (https://grpc.io/docs/guides/wire-format-protocol/) which we parse
        // off `req.metadata()`.
        let deadline = parse_grpc_deadline(&req);
        let req = req.into_inner();
        // The session is resolved first so a `Send` to a session that is gone
        // reports that, rather than complaining about an attachment nobody can
        // deliver either way. Composition still happens before the turn starts,
        // so an unreadable attachment is an answer to `Send` rather than an
        // error part-way through a reply.
        let host = self.host_or_err(&req.session_id)?;
        // A resume carries no new user content by definition; anything attached
        // to it would be silently dropped, so refuse instead.
        if req.resume_interrupted
            && !(req.text.is_empty() && req.images.is_empty() && req.documents.is_empty())
        {
            return Err(TStatus::invalid_argument(
                "a resume carries no new message; send the text as an ordinary turn instead",
            ));
        }
        let resume = req.resume_interrupted;
        let text = compose_turn_text(req.text, req.documents)?;
        if let Some(notice) = self.paused_notice().await {
            tracing::info!(
                session_id = %req.session_id,
                "turn rejected: emergency pause engaged (`borg resume` to continue)"
            );
            let refused = Ok(AgentEvent {
                event_seq: 0,
                kind: Some(protocols::session::agent_event::Kind::Error(
                    protocols::session::ErrorEvent { message: notice },
                )),
            });
            return Ok(Response::new(Box::pin(tokio_stream::iter([refused]))));
        }

        // Subscribe BEFORE starting the turn so we can't miss the first event.
        // `start_turn` returns the baseline seq sampled atomically *after*
        // the prior forwarder finished draining — see `SessionHost::start_turn`
        // for why that matters. We then forward only events with seq strictly
        // above that baseline, which is what `Send` semantically promises
        // ("events for THIS turn").
        let mut rx = host.subscribe();
        let images = req
            .images
            .into_iter()
            .map(|i| crate::session::backend::InlineImage {
                mime_type: i.mime_type,
                data: i.data,
                filename: (!i.filename.is_empty()).then_some(i.filename),
            })
            .collect();
        let (_cancel, baseline_seq) = if resume {
            host.start_resume_turn(deadline).await
        } else {
            host.start_turn(text, images, None, deadline).await
        };

        let (tx, out_rx) = mpsc::channel::<Result<AgentEvent, TStatus>>(64);
        tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(evt) => {
                        if evt.event_seq <= baseline_seq {
                            continue;
                        }
                        let terminal = convert::is_terminal(&evt);
                        if tx.send(Ok(evt)).await.is_err() {
                            break;
                        }
                        if terminal {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        // Should be rare given 256-deep broadcast — log and
                        // continue. Lossy delivery here is preferable to
                        // bringing down the stream.
                        tracing::warn!(skipped = n, "session.send subscriber lagged");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
        Ok(Response::new(Box::pin(ReceiverStream::new(out_rx))))
    }

    async fn acp_turn(
        &self,
        req: Request<Streaming<AcpClientMessage>>,
    ) -> Result<Response<Self::AcpTurnStream>, TStatus> {
        let mut inbound = req.into_inner();
        let first = inbound
            .next()
            .await
            .ok_or_else(|| TStatus::invalid_argument("client closed before AcpStartTurn"))?
            .map_err(|e| TStatus::internal(format!("acp turn inbound error: {e}")))?;
        let start = match first.kind {
            Some(acp_client_message::Kind::StartTurn(start)) => start,
            _ => {
                return Err(TStatus::invalid_argument(
                    "first ACP turn message must be start_turn",
                ))
            }
        };

        let host = self.host_or_err(&start.session_id)?;
        if let Some(notice) = self.paused_notice().await {
            return Err(TStatus::failed_precondition(notice));
        }
        let (tx, out_rx) = mpsc::channel::<Result<AcpServerMessage, TStatus>>(64);
        let pending: PendingAcpFsRequests = Arc::new(Mutex::new(std::collections::HashMap::new()));

        let bridge = if start
            .fs_capabilities
            .as_ref()
            .is_some_and(|caps| caps.read_text_file || caps.write_text_file)
        {
            Some(Arc::new(GrpcAcpTextFileBridge {
                fs_tx: tx.clone(),
                pending: pending.clone(),
                capabilities: start.fs_capabilities.unwrap_or(AcpFsCapabilities {
                    read_text_file: false,
                    write_text_file: false,
                }),
            })
                as Arc<dyn cortex::execution_context::TextFileBridge>)
        } else {
            None
        };

        let mut rx = host.subscribe();
        let images = start
            .images
            .into_iter()
            .map(|i| crate::session::backend::InlineImage {
                mime_type: i.mime_type,
                data: i.data,
                filename: (!i.filename.is_empty()).then_some(i.filename),
            })
            .collect();
        // ACP turns ride a streaming inbound and don't carry a single
        // request-level `grpc-timeout` header the way unary `Send` does — the
        // ACP client batches its own per-message timing. Pass `None` for the
        // turn deadline; ACP cancellation flows through `acp_client_message`
        // explicit cancel frames instead.
        let (_cancel, baseline_seq) = host.start_turn(start.text, images, bridge, None).await;

        let host_for_inbound = host.clone();
        let pending_for_inbound = pending.clone();
        tokio::spawn(async move {
            while let Some(msg) = inbound.next().await {
                match msg {
                    Ok(AcpClientMessage {
                        kind: Some(acp_client_message::Kind::FsResponse(response)),
                    }) => {
                        let tx = {
                            let mut pending = pending_for_inbound.lock().await;
                            pending.remove(&response.request_id)
                        };
                        if let Some(tx) = tx {
                            let _ = tx.send(Ok(response));
                        } else {
                            tracing::warn!(request_id = %response.request_id, "unknown ACP fs response");
                        }
                    }
                    Ok(AcpClientMessage {
                        kind: Some(acp_client_message::Kind::Cancel(cancel)),
                    }) => {
                        if cancel.session_id == host_for_inbound.id() {
                            host_for_inbound.cancel_turn().await;
                        }
                    }
                    Ok(AcpClientMessage {
                        kind: Some(acp_client_message::Kind::StartTurn(_)),
                    }) => {
                        tracing::warn!("received duplicate ACP start_turn on live stream");
                    }
                    Ok(AcpClientMessage { kind: None }) => {}
                    Err(e) => {
                        tracing::warn!(error = %e, "ACP inbound stream failed");
                        host_for_inbound.cancel_turn().await;
                        break;
                    }
                }
            }
            let pending = {
                let mut pending = pending_for_inbound.lock().await;
                std::mem::take(&mut *pending)
            };
            // Failing every pending waiter here is what stops an fs request from
            // hanging forever when the client disconnects mid-turn.
            for (_id, tx) in pending {
                let _ = tx.send(Err("ACP fs stream closed before client replied".to_string()));
            }
        });

        tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(evt) => {
                        if evt.event_seq <= baseline_seq {
                            continue;
                        }
                        let terminal = convert::is_terminal(&evt);
                        if tx
                            .send(Ok(AcpServerMessage {
                                kind: Some(acp_server_message::Kind::AgentEvent(evt)),
                            }))
                            .await
                            .is_err()
                        {
                            break;
                        }
                        if terminal {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!(skipped = n, "session.acp_turn subscriber lagged");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });

        Ok(Response::new(Box::pin(ReceiverStream::new(out_rx))))
    }

    async fn stream(
        &self,
        req: Request<StreamRequest>,
    ) -> Result<Response<Self::StreamStream>, TStatus> {
        let req = req.into_inner();
        let host = self.host_or_err(&req.session_id)?;
        let since = req.since_event_seq;

        // Subscribe FIRST so events emitted between the replay snapshot and
        // the subscribe call aren't lost — we de-dupe on the consumer side.
        let mut rx = host.subscribe();
        let backlog = host.replay_since(since);
        let last_replayed = backlog.last().map(|e| e.event_seq).unwrap_or(since);

        let (tx, out_rx) = mpsc::channel::<Result<AgentEvent, TStatus>>(64);
        tokio::spawn(async move {
            for evt in backlog {
                if tx.send(Ok(evt)).await.is_err() {
                    return;
                }
            }
            let mut high_water = last_replayed;
            loop {
                match rx.recv().await {
                    Ok(evt) => {
                        if evt.event_seq <= high_water {
                            continue;
                        }
                        high_water = evt.event_seq;
                        if tx.send(Ok(evt)).await.is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!(skipped = n, "session.stream subscriber lagged");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
        Ok(Response::new(Box::pin(ReceiverStream::new(out_rx))))
    }

    async fn cancel(
        &self,
        req: Request<CancelRequest>,
    ) -> Result<Response<CancelResponse>, TStatus> {
        let host = self.host_or_err(&req.into_inner().session_id)?;
        host.cancel_turn().await;
        Ok(Response::new(CancelResponse {}))
    }

    async fn close(&self, req: Request<CloseRequest>) -> Result<Response<CloseResponse>, TStatus> {
        let id = req.into_inner().session_id;
        let Some(host) = self.registry.remove_host(&id) else {
            return Err(TStatus::not_found(format!("session `{id}` not found")));
        };
        host.close().await;
        Ok(Response::new(CloseResponse {}))
    }

    async fn respond_to_prompt(
        &self,
        req: Request<PromptResponse>,
    ) -> Result<Response<Empty>, TStatus> {
        let req = req.into_inner();
        let host = self.host_or_err(&req.session_id)?;
        host.respond_to_prompt(&req.prompt_id, &req.value)
            .map_err(|e| TStatus::failed_precondition(e.to_string()))?;
        Ok(Response::new(Empty {}))
    }

    async fn get_state(
        &self,
        req: Request<SessionStateRequest>,
    ) -> Result<Response<SessionState>, TStatus> {
        let req = req.into_inner();
        let host = self.host_or_err(&req.session_id)?;
        let snap = host
            .snapshot_state()
            .map_err(|e| TStatus::internal(format!("snapshot_state: {e}")))?;
        // A heartbeat conversation is named the way the conversation lists
        // name it; its own title is its first message, the tick prompt.
        let title = match crate::heartbeat::heartbeat_session_title(&req.session_id) {
            Some(heartbeat) => heartbeat.to_string(),
            None => match cortex::db::Database::open_readonly().await {
                Ok(db) => stored_title(&db, &snap.agent_session_id, snap.title).await,
                Err(e) => {
                    tracing::debug!("get_state: no database for the stored title: {e}");
                    snap.title
                }
            },
        };
        Ok(Response::new(SessionState {
            session_id: req.session_id,
            agent_session_id: snap.agent_session_id,
            title,
            message_count: snap.message_count,
            user_message_count: snap.user_message_count,
            token_estimate: snap.token_estimate,
            llm_provider: snap.llm_provider,
            llm_model: snap.llm_model,
            collab_mode: snap.collab_mode,
            turn_in_flight: host.is_busy(),
        }))
    }

    async fn get_context_breakdown(
        &self,
        req: Request<SessionStateRequest>,
    ) -> Result<Response<ContextBreakdown>, TStatus> {
        let host = self.host_or_err(&req.into_inner().session_id)?;
        let breakdown = host.context_breakdown().await.map_err(|e| {
            let msg = format!("context_breakdown: {e}");
            if e.to_string().contains("not supported by this backend") {
                TStatus::unimplemented(msg)
            } else {
                TStatus::internal(msg)
            }
        })?;
        Ok(Response::new(ContextBreakdown {
            context_window: breakdown.context_window as u64,
            components: breakdown
                .components
                .into_iter()
                .map(|c| ContextComponent {
                    label: c.label,
                    tokens: c.tokens as u64,
                    detail: c.detail,
                })
                .collect(),
        }))
    }

    async fn compact(
        &self,
        req: Request<CompactRequest>,
    ) -> Result<Response<CompactResponse>, TStatus> {
        let host = self.host_or_err(&req.into_inner().session_id)?;
        let (before, after) = host
            .compact()
            .await
            .map_err(|e| TStatus::internal(format!("{e:#}")))?;
        Ok(Response::new(CompactResponse {
            before_tokens: before as u64,
            after_tokens: after as u64,
        }))
    }

    async fn clear_history(&self, req: Request<ClearRequest>) -> Result<Response<Empty>, TStatus> {
        let host = self.host_or_err(&req.into_inner().session_id)?;
        host.clear_history()
            .map_err(|e| TStatus::internal(format!("clear_history: {e}")))?;
        Ok(Response::new(Empty {}))
    }

    async fn undo(&self, req: Request<UndoRequest>) -> Result<Response<UndoResponse>, TStatus> {
        let host = self.host_or_err(&req.into_inner().session_id)?;
        let removed = host
            .undo()
            .map_err(|e| TStatus::internal(format!("undo: {e}")))?;
        Ok(Response::new(UndoResponse {
            removed: removed as u64,
        }))
    }

    async fn rollback(
        &self,
        req: Request<RollbackRequest>,
    ) -> Result<Response<RollbackResponse>, TStatus> {
        let req = req.into_inner();
        let host = self.host_or_err(&req.session_id)?;
        let request = crate::session::backend::RollbackRequest::from_wire(req.point, req.list_only);
        let reply = host
            .rollback(request)
            .await
            .map_err(|e| TStatus::internal(format!("{e:#}")))?;
        Ok(Response::new(RollbackResponse {
            report: reply.report,
            changed: reply.changed,
            points: reply
                .points
                .into_iter()
                .map(|point| UndoPoint {
                    number: point.number,
                    created_at: point.created_at,
                    prompt: point.prompt.unwrap_or_default(),
                    before_rollback: point.before_rollback,
                    differing_files: u32::try_from(point.differing_files).unwrap_or(u32::MAX),
                    turn_undone: point.turn_undone,
                })
                .collect(),
        }))
    }

    async fn rewind_to_nth_user_message(
        &self,
        req: Request<RewindRequest>,
    ) -> Result<Response<RewindResponse>, TStatus> {
        let req = req.into_inner();
        let host = self.host_or_err(&req.session_id)?;
        let target = if req.text.is_empty() {
            RewindTarget::Nth(req.n as usize)
        } else {
            RewindTarget::Typed {
                text: &req.text,
                same_text_after: req.same_text_after as usize,
            }
        };
        let removed = host
            .rewind(target)
            .map_err(|e| TStatus::internal(format!("rewind: {e}")))?;
        let refused = if removed == 0 {
            "That message is not in this conversation's saved history, so nothing was rewound."
                .to_string()
        } else {
            String::new()
        };
        Ok(Response::new(RewindResponse {
            removed: removed as u64,
            refused,
        }))
    }

    async fn auto_save(&self, req: Request<AutoSaveRequest>) -> Result<Response<Empty>, TStatus> {
        let host = self.host_or_err(&req.into_inner().session_id)?;
        host.auto_save()
            .map_err(|e| TStatus::internal(format!("auto_save: {e}")))?;
        Ok(Response::new(Empty {}))
    }

    async fn new_session(
        &self,
        req: Request<NewSessionRequest>,
    ) -> Result<Response<NewSessionResponse>, TStatus> {
        let host = self.host_or_err(&req.into_inner().session_id)?;
        let id = host
            .new_agent_session()
            .await
            .map_err(|e| TStatus::internal(format!("new_session: {e}")))?;
        Ok(Response::new(NewSessionResponse {
            agent_session_id: id,
        }))
    }

    async fn load_session(
        &self,
        req: Request<LoadSessionRequest>,
    ) -> Result<Response<LoadSessionResponse>, TStatus> {
        let req = req.into_inner();
        let host = self.host_or_err(&req.session_id)?;
        let count = host
            .load_agent_session(&req.agent_session_id)
            .map_err(|e| TStatus::not_found(format!("load_session: {e}")))?;
        Ok(Response::new(LoadSessionResponse {
            agent_session_id: req.agent_session_id,
            message_count: count,
        }))
    }

    async fn steer(&self, req: Request<SteerRequest>) -> Result<Response<Empty>, TStatus> {
        let req = req.into_inner();
        let host = self.host_or_err(&req.session_id)?;
        // Only "the turn is over" is a precondition the client can act on by
        // sending the text as a turn of its own; anything else is a failure
        // it must report, not resend.
        host.steer(&req.text).map_err(|e| {
            use cortex::agent::steer::SteerRefused;
            match e.downcast_ref::<SteerRefused>() {
                Some(SteerRefused::TurnEnded) => {
                    TStatus::failed_precondition(format!("steer: {e}"))
                }
                _ => TStatus::unavailable(format!("steer: {e}")),
            }
        })?;
        Ok(Response::new(Empty {}))
    }

    async fn exec_shell(
        &self,
        req: Request<ExecShellRequest>,
    ) -> Result<Response<ExecShellResponse>, TStatus> {
        let req = req.into_inner();
        let command = req.command.trim();
        if command.is_empty() {
            return Err(TStatus::invalid_argument("command must not be empty"));
        }
        // Same bound as the assistant-message mirror: a shell command past
        // this is a runaway caller, not a command.
        const MAX_COMMAND_BYTES: usize = 64 * 1024;
        if command.len() > MAX_COMMAND_BYTES {
            return Err(TStatus::invalid_argument(format!(
                "command is {} bytes; cap is {MAX_COMMAND_BYTES}",
                command.len()
            )));
        }
        // `ui.shell_mode_enabled` and the default timeout are enforced in the
        // backend, which is where the session's resolved `Config` lives —
        // gating there rather than here keeps the RPC from being a way around
        // the client-side toggle.
        let host = self.host_or_err(&req.session_id)?;
        let outcome = host
            .exec_shell(command, req.timeout_ms)
            .await
            .map_err(|e| TStatus::internal(format!("exec_shell: {e}")))?;
        Ok(Response::new(ExecShellResponse {
            output: outcome.output,
            exit_code: outcome.exit_code,
            denied: outcome.denied,
        }))
    }

    async fn list_paths(
        &self,
        req: Request<ListPathsRequest>,
    ) -> Result<Response<PathList>, TStatus> {
        let req = req.into_inner();
        // A prefix past this is not something anyone typed into a composer.
        const MAX_PREFIX_BYTES: usize = 4096;
        if req.prefix.len() > MAX_PREFIX_BYTES {
            return Err(TStatus::invalid_argument(format!(
                "prefix is {} bytes; cap is {MAX_PREFIX_BYTES}",
                req.prefix.len()
            )));
        }
        // Workspace containment and the blocklist are enforced in the backend,
        // against the session's own resolved `Config` — the same reason
        // `exec_shell` gates there and not here.
        let host = self.host_or_err(&req.session_id)?;
        let limit = if req.limit == 0 {
            cortex::tool_handlers::MAX_PATH_SUGGESTIONS
        } else {
            req.limit as usize
        };
        let paths = host
            .list_paths(&req.prefix, limit)
            .await
            .map_err(|e| TStatus::internal(format!("list_paths: {e}")))?;
        Ok(Response::new(PathList {
            paths: paths
                .into_iter()
                .map(|p| PathEntry {
                    path: p.path,
                    is_dir: p.is_dir,
                })
                .collect(),
        }))
    }

    async fn append_assistant_message(
        &self,
        req: Request<AppendAssistantMessageRequest>,
    ) -> Result<Response<Empty>, TStatus> {
        let req = req.into_inner();
        if req.content.trim().is_empty() {
            return Err(TStatus::invalid_argument("content must not be empty"));
        }
        // Heartbeats top out around a few hundred bytes; anything past 64KB
        // is either a runaway sender or something that should have been
        // chunked. Cheap upper bound — keeps a buggy caller from filling
        // a session's history with a single mirror call.
        const MAX_APPEND_BYTES: usize = 64 * 1024;
        if req.content.len() > MAX_APPEND_BYTES {
            return Err(TStatus::invalid_argument(format!(
                "content is {} bytes; cap is {MAX_APPEND_BYTES}",
                req.content.len()
            )));
        }
        let host = self.host_or_err(&req.session_id)?;
        host.append_assistant_message(&req.content)
            .await
            .map_err(|e| TStatus::internal(format!("append_assistant_message: {e}")))?;
        Ok(Response::new(Empty {}))
    }

    async fn fork(&self, req: Request<ForkRequest>) -> Result<Response<ForkResponse>, TStatus> {
        let host = self.host_or_err(&req.into_inner().session_id)?;
        let outcome = host.fork().await.map_err(|e| {
            // "session has no messages" is a precondition failure, not internal.
            let msg = e.to_string();
            if msg.contains("no messages") {
                TStatus::failed_precondition(msg)
            } else {
                TStatus::internal(format!("fork: {msg}"))
            }
        })?;
        Ok(Response::new(ForkResponse {
            forked_agent_session_id: outcome.forked_agent_session_id,
            title: outcome.title,
            message_count: outcome.message_count,
        }))
    }
}

#[cfg(test)]
mod compose_turn_text_tests {
    use super::{compose_turn_text, InlineDocument};

    fn doc(filename: &str, content: &[u8]) -> InlineDocument {
        InlineDocument {
            filename: filename.to_string(),
            mime_type: "text/plain".to_string(),
            content: content.to_vec(),
        }
    }

    #[test]
    fn a_turn_with_no_documents_is_the_text_untouched() {
        assert_eq!(compose_turn_text("hello".into(), vec![]).unwrap(), "hello");
    }

    #[test]
    fn puts_the_material_before_the_instruction_that_acts_on_it() {
        let composed =
            compose_turn_text("summarise this".into(), vec![doc("log.txt", b"boom")]).unwrap();
        assert!(composed.starts_with("<untrusted_content"), "{composed}");
        assert!(composed.ends_with("summarise this"), "{composed}");
        assert!(composed.contains("boom"), "{composed}");
    }

    #[test]
    fn labels_each_document_so_the_agent_can_tell_them_apart() {
        let composed = compose_turn_text(
            "compare".into(),
            vec![doc("before.txt", b"one"), doc("after.txt", b"two")],
        )
        .unwrap();
        assert!(composed.contains(r#"source="before.txt""#), "{composed}");
        assert!(composed.contains(r#"source="after.txt""#), "{composed}");
    }

    #[test]
    fn refuses_the_turn_rather_than_failing_part_way_through_a_reply() {
        // The whole point of composing here: an unreadable file is the answer
        // to `Send`, not an error the user sees after the agent starts talking.
        let err =
            compose_turn_text("read this".into(), vec![doc("a.pdf", b"\xff\xfe\x00")]).unwrap_err();
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
        assert!(err.message().contains("a.pdf"), "{}", err.message());
    }

    #[test]
    fn one_bad_document_refuses_the_whole_turn() {
        // Sending the readable half would look like it worked while quietly
        // dropping what the user asked about.
        let err = compose_turn_text(
            "read these".into(),
            vec![doc("good.md", b"# fine"), doc("bad.bin", b"\xff\xfe")],
        )
        .unwrap_err();
        assert!(err.message().contains("bad.bin"), "{}", err.message());
    }
}

#[cfg(test)]
mod parse_grpc_timeout_tests {
    use super::parse_grpc_timeout;
    use std::time::Duration;

    #[test]
    fn parses_each_unit_per_grpc_wire_format() {
        // Real failure mode: a unit-table typo (e.g. swapping "S" and "m")
        // would silently produce a deadline 1000x off — the watcher would
        // either fire instantly on every Send or never fire at all. Cover
        // each unit explicitly rather than testing a few representative ones.
        let cases: &[(&str, Duration)] = &[
            ("1H", Duration::from_secs(3600)),
            ("2M", Duration::from_secs(120)),
            ("120S", Duration::from_secs(120)),
            ("100m", Duration::from_millis(100)),
            ("500u", Duration::from_micros(500)),
            ("750n", Duration::from_nanos(750)),
        ];
        for (raw, expected) in cases {
            assert_eq!(
                parse_grpc_timeout(raw),
                Some(*expected),
                "parse_grpc_timeout({raw:?}) mismatch"
            );
        }
    }

    #[test]
    fn rejects_malformed_or_unknown_unit() {
        // Treat malformed as absent (None) rather than aborting — see
        // parse_grpc_deadline doc. A regression that returned a default
        // duration here would silently apply a wrong deadline.
        for raw in &["", "S", "120", "120X", "abcS", "1.5S", "-1S"] {
            assert_eq!(
                parse_grpc_timeout(raw),
                None,
                "parse_grpc_timeout({raw:?}) should be None"
            );
        }
    }

    #[test]
    fn overflow_returns_none() {
        // u64 nanoseconds caps around ~584 years; an attacker-supplied huge
        // hour count must not panic or wrap.
        assert_eq!(parse_grpc_timeout("99999999H"), None);
    }

    #[test]
    fn non_ascii_input_does_not_panic_on_codepoint_boundary() {
        // Real failure mode: `split_at(s.len() - 1)` works on byte indices.
        // A multibyte trailing codepoint (e.g. `Ω` is 2 UTF-8 bytes) would
        // panic mid-codepoint without an `is_ascii()` guard. Untrusted gRPC
        // metadata can contain arbitrary UTF-8 — a per-request panic is a
        // remotely triggerable DoS surface.
        for raw in &["120Ω", "Ω120", "S\u{1F600}", "120\u{1F600}", "🚀"] {
            assert_eq!(
                parse_grpc_timeout(raw),
                None,
                "parse_grpc_timeout({raw:?}) must reject non-ASCII without panicking"
            );
        }
    }
}

/// The title the session lists show for `agent_session_id`, else `live`.
///
/// A rename and the background titler write the stored row only, so the live
/// agent keeps the title it started with; answering from it would put a
/// heading over the conversation that no list shows.
async fn stored_title(db: &cortex::db::Database, agent_session_id: &str, live: String) -> String {
    if agent_session_id.is_empty() {
        return live;
    }
    match db.session_by_id(agent_session_id).await {
        Ok(Some(row)) if !row.title.trim().is_empty() => row.title,
        Ok(_) => live,
        Err(e) => {
            tracing::warn!("get_state: reading the stored title of {agent_session_id} failed: {e}");
            live
        }
    }
}

#[cfg(test)]
mod stored_title_tests {
    use super::stored_title;

    #[tokio::test]
    async fn a_renamed_conversation_answers_with_its_new_title() {
        let db = cortex::db::Database::test_db().await;
        db.upsert_session("s1", 1, 10, 0, "m", "First message")
            .await
            .unwrap();
        db.update_session_title("s1", "Pelican chat").await.unwrap();

        assert_eq!(
            stored_title(&db, "s1", "First message".into()).await,
            "Pelican chat"
        );
    }

    #[tokio::test]
    async fn the_live_title_stands_in_until_a_row_has_one() {
        let db = cortex::db::Database::test_db().await;
        db.upsert_session("blank", 1, 10, 0, "m", "").await.unwrap();

        assert_eq!(stored_title(&db, "blank", "Live".into()).await, "Live");
        assert_eq!(stored_title(&db, "unknown", "Live".into()).await, "Live");
        assert_eq!(stored_title(&db, "", "Live".into()).await, "Live");
    }
}

#[cfg(test)]
mod requested_context_tests {
    use super::*;

    fn open(working_dir: &str, workspace_cwd: &str) -> OpenRequest {
        OpenRequest {
            working_dir: working_dir.to_string(),
            workspace_cwd: workspace_cwd.to_string(),
            ..Default::default()
        }
    }

    /// A working folder is where the session works, with nothing fenced off;
    /// a workspace is a fence, and wins when a client sends both.
    #[test]
    fn a_working_folder_is_unconfined_and_a_workspace_is_confined() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().canonicalize().expect("canonicalize");
        let dir_str = dir.to_string_lossy().into_owned();

        let ctx = requested_context(&open(&dir_str, ""))
            .expect("a folder that exists")
            .expect("a context");
        assert_eq!(ctx.workspace_cwd(), dir);
        assert!(!ctx.enforce_workspace_root());

        let ctx = requested_context(&open(&dir_str, &dir_str))
            .expect("a workspace that exists")
            .expect("a context");
        assert!(
            ctx.enforce_workspace_root(),
            "the workspace must still confine"
        );

        assert!(requested_context(&open("", ""))
            .expect("nothing asked")
            .is_none());
    }

    /// A client's folder that is not a folder on this machine — the client
    /// is on another one, or the daemon may not enter it — is no reason to
    /// refuse the session: it opens as one that named none. A path that is
    /// not absolute is a client fault, and is refused by name.
    #[test]
    fn a_folder_this_machine_does_not_have_falls_back_and_a_relative_one_is_refused() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let file = tmp.path().join("notes.txt");
        std::fs::write(&file, "x").expect("seed");
        let missing = tmp.path().join("gone");

        for elsewhere in [&missing, &file] {
            let context = requested_context(&open(&elsewhere.to_string_lossy(), ""))
                .expect("not a reason to refuse the session");
            assert!(context.is_none(), "{}", elsewhere.display());
        }

        let refused = requested_context(&open("relative/dir", "")).expect_err("must be refused");
        assert_eq!(
            refused,
            "invalid working folder: relative/dir is not an absolute path"
        );
    }
}
