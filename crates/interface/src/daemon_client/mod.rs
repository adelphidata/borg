//! gRPC client for `borgd`.
//!
//! Wraps a tonic UDS channel and exposes ergonomic methods that match the
//! shape of the in-process Agent API the TUI / REPL / CLI subcommands expect:
//! `connect()`, `open_session()`, `send_message()`, `stream_events()`,
//! `respond_to_prompt()`, `cancel()`, plus admin RPCs (`poke`, `heal`,
//! settings I/O, list_sessions, get_session).
//!
//! Auto-spawn convenience: `connect_or_spawn` launches a
//! fresh `borgd` if no socket is present at the expected path (dev
//! workflow). Production deployments should run `borgd` as a supervised
//! service and connect via `connect` which errors cleanly
//! when the socket is missing.

mod connect;
mod event_stream;

pub use connect::{connect, connect_default, default_socket_path, keychain, SOCKET_POLL_INTERVAL};
pub use event_stream::{
    forward_event_stream, rpc_error_text, spawn_event_adapter, watch_external_turns, TurnWatch,
    DAEMON_CONNECTION_LOST,
};

use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use protocols::admin::admin_client::AdminClient;
use protocols::admin::{
    ActivityLogQuery, ActivityLogText, AddCredentialRequest, AddProviderRequest,
    AgentList as PbAgentList, AgentListRequest, AgentRef as PbAgentRef, AgentSnapshotList,
    AgentSnapshotRefRequest, AgentTreeEvent as PbAgentTreeEvent, AmbientStatus, ApiKeyList,
    ApiKeyRef, ApiKeyValue, ApprovalGreetingRequest, ApprovedSenderList, ApprovedSenderRef,
    BrowserManageRequest, BrowserManageResponse, ClientTokenRef, CreateWebhookRequest,
    CreateWebhookResponse, CredentialEntry, CredentialList, DaemonStatus,
    DoctorSquelchClearRequest, DoctorSquelchSetRequest, DreamReport, Empty as AdminEmpty,
    ExportSessionRequest, ExportSessionResponse, GetScheduledTaskRunsRequest, GoalDetail,
    GoalEvent as PbGoalEvent, GoalMutation, GoalRef, HandoffFailRequest,
    HandoffRequest as AdminHandoffRequest, HandoffStatusReply, HealReport,
    HeartbeatEvent as PbHeartbeatEvent, IssueClientTokenRequest, IssueClientTokenResponse,
    ListCredentialsRequest, ListSessionsRequest, LogActivityRequest, MonthlyTokenTotal,
    MonthlyTotalCost, OnboardingState, PairingApproval, PairingFilter, PairingRequestList,
    PluginInstallRequest, PluginInstallResponse, ReloadRequest, ReloadResponse,
    RemoveCredentialRequest, RemoveProviderRequest, ResetCredentialsRequest, RevokedClientToken,
    ScheduledTask, ScheduledTaskCreate, ScheduledTaskDetail, ScheduledTaskList, ScheduledTaskRef,
    ScheduledTaskRunList, ScheduledTaskUpdate, SessionArchiveMutation, SessionDetail, SessionList,
    SessionRef, SetCredentialPriorityRequest, SetCredentialPriorityResponse,
    SetCredentialStrategyRequest, SetSubprocessPinnedRequest, SettingKey, SettingMutation,
    SettingsSnapshot, SkillDetail, SkillPinnedMutation, SubprocessSnapshot, Subscription,
    SubscriptionEvent, SubscriptionEventList, SubscriptionEventsRequest, SubscriptionList,
    SubscriptionRef, SubscriptionStatusRequest, TriggerHeartbeatRequest, TunnelStatusReply,
    WarningList, WebhookRef,
};
use protocols::pki::pki_client::PkiClient;
use protocols::pki::{
    CertLifecycleResponse, PairedDeviceList, PkiEmpty, RenewCertRequest, RenewCertResponse,
    RevokeDeviceRequest, StartPairingRequest, StartPairingResponse, VerifyAuditResponse,
};
use protocols::session::session_client::SessionClient;
use protocols::session::{
    acp_client_message, acp_fs_request, acp_fs_response, acp_server_message, AcpCancel,
    AcpClientMessage, AcpFsCapabilities, AcpFsError, AcpFsResponse, AcpReadTextFileResponse,
    AcpServerMessage, AcpStartTurn, AcpWriteTextFileResponse, AgentEvent,
    AppendAssistantMessageRequest, AutoSaveRequest, CancelRequest, ClearRequest, CloseRequest,
    CompactRequest, CompactResponse, ContextBreakdown, ExecShellRequest, ExecShellResponse,
    ForkRequest, ForkResponse, LoadSessionRequest, LoadSessionResponse, NewSessionRequest,
    NewSessionResponse, OpenRequest, OpenResponse, PromptResponse, RewindRequest, RewindResponse,
    RollbackRequest, RollbackResponse, SendRequest, SessionState, SessionStateRequest,
    SteerRequest, StreamRequest, UndoRequest, UndoResponse,
};
use protocols::status::status_client::StatusClient;
use protocols::status::{
    BondEventList, BondStateProto, Empty as StatusEmpty, EvolutionEventList, EvolutionStateProto,
    Int64Cursor, StatusText, StatusTextRequest, UsageRequest, Vitals, VitalsEventList, XpSnapshot,
};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::transport::Channel;
use tonic::Streaming;

#[allow(unused_imports)]
pub use connect::connect_or_spawn;

/// Turn a unary-RPC `tonic::Status` into an `anyhow::Error` that preserves
/// both the daemon's specific message AND the gRPC code. This is the single
/// error path for every [`rpc_wrappers!`]-generated method.
/// `.context("… failed")?` would chain the Status inside anyhow but its
/// outer `Display` — what the TUI footer shows — drops both. Without this,
/// users see "Admin.SetGoal{Replace} failed" with no clue the daemon
/// actually said "no active session — start a turn first" and no way to
/// tell `FailedPrecondition` (terminal, user-visible) from `Unavailable`
/// (transient, retry).
fn rpc_err(op: &'static str, status: tonic::Status) -> anyhow::Error {
    let code = status.code();
    let msg = status.message();
    if msg.is_empty() {
        anyhow!("{op} failed ({code:?})")
    } else {
        anyhow!("{op} failed ({code:?}): {msg}")
    }
}

/// Largest unary reply the client will decode. Mirrors the daemon's own
/// inbound limit (`MAX_INBOUND_TURN_BYTES`, applied in `borgd::grpc`) so a
/// message the daemon accepts on one side it can also hand back on the
/// other; the node client (`@borg/client/node`) carries the same number.
pub const MAX_REPLY_BYTES: usize = cortex::session_types::MAX_INBOUND_TURN_BYTES;

/// Lightweight handle wrapping a tonic channel + the four primary clients.
#[derive(Clone, Debug)]
pub struct DaemonClient {
    session: SessionClient<Channel>,
    admin: AdminClient<Channel>,
    status: StatusClient<Channel>,
    pki: PkiClient<Channel>,
}

#[async_trait]
pub trait AcpFsClient: Clone + Send + Sync + 'static {
    async fn read_text_file(&self, path: &str) -> Result<String>;
    async fn write_text_file(&self, path: &str, content: &str) -> Result<()>;
    fn capabilities(&self) -> AcpFsCapabilities;
}

/// Generates the thin `DaemonClient` unary-RPC wrapper methods from a compact
/// table. Each row expands to a `pub async fn` that calls one tonic stub
/// method, awaits it, and either decodes or discards the reply.
///
/// Row grammar:
///
/// ```text
/// /// doc comment(s), attached verbatim to the generated method
/// <stub> fn <name>(<arg>: <Ty>, …) [-> <ReplyTy>] = <rpc>("<Op>", <request expr>)[.<field>];
/// ```
///
/// - `<stub>` is a `DaemonClient` field: `admin`, `session`, `status`, `pki`.
/// - `<rpc>` is the tonic stub method invoked with `<request expr>` (which
///   may reference the row's args).
/// - `"<Op>"` is the mandatory operation name using the PascalCase RPC name
///   (e.g. `"Admin.TunnelStart"`). Every error goes through [`rpc_err`], so
///   what users see is `"<Op> failed (<Code>): <daemon message>"` — the
///   daemon's Status message and gRPC code are always preserved.
/// - With `-> ReplyTy` the wrapper returns `Ok(reply.into_inner())`; without
///   it the reply is discarded and `Ok(())` returned. A trailing `.<field>`
///   projects one field out of the decoded reply (the row's `ReplyTy` is
///   then the field's type, e.g. `-> bool = …(…).removed`).
/// - `Streaming<T>` reply types work as plain `-> ReplyTy` rows: tonic's
///   server-streaming stubs return `Response<Streaming<T>>`, so
///   `into_inner()` yields the stream.
macro_rules! rpc_wrappers {
    // Internal: reply-returning wrapper (optional one-field projection).
    (@method
        $(#[$doc:meta])*
        $stub:ident fn $name:ident ( $($arg:ident : $argty:ty),* ) ( $reply:ty )
            = $rpc:ident ( $op:literal, $req:expr ) $(. $proj:ident)?;
    ) => {
        $(#[$doc])*
        pub async fn $name(&mut self $(, $arg: $argty)*) -> Result<$reply> {
            Ok(self
                .$stub
                .$rpc($req)
                .await
                .map_err(|status| rpc_err($op, status))?
                .into_inner()
                $(.$proj)?)
        }
    };
    // Internal: reply-discarding wrapper.
    (@method
        $(#[$doc:meta])*
        $stub:ident fn $name:ident ( $($arg:ident : $argty:ty),* ) ( )
            = $rpc:ident ( $op:literal, $req:expr );
    ) => {
        $(#[$doc])*
        pub async fn $name(&mut self $(, $arg: $argty)*) -> Result<()> {
            self.$stub
                .$rpc($req)
                .await
                .map_err(|status| rpc_err($op, status))?;
            Ok(())
        }
    };
    // Entry point: one impl block from the whole table.
    (
        $(
            $(#[$doc:meta])*
            $stub:ident fn $name:ident ( $($arg:ident : $argty:ty),* $(,)? ) $(-> $reply:ty)?
                = $rpc:ident ( $op:literal, $req:expr ) $(. $proj:ident)?;
        )*
    ) => {
        impl DaemonClient {
            $(
                rpc_wrappers!(@method
                    $(#[$doc])*
                    $stub fn $name ( $($arg : $argty),* ) ( $($reply)? )
                        = $rpc ( $op, $req ) $(. $proj)?;
                );
            )*
        }
    };
}

impl DaemonClient {
    /// Construct a client whose channel is lazily connected (and will fail
    /// every RPC). Test-only — used by TUI unit tests that build an `App`
    /// without spawning a real daemon.
    ///
    /// Internally enters a process-wide tokio runtime context so it works
    /// from sync `#[test]` fns; tonic's `connect_lazy` spawns reactor tasks
    /// at construction time.
    ///
    /// Gated to test builds so production binaries cannot accidentally
    /// instantiate a permanently-disconnected client.
    #[doc(hidden)]
    #[cfg(any(test, feature = "test-helpers"))]
    pub fn lazy_for_tests() -> Self {
        use std::sync::OnceLock;
        static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
        let rt = RT.get_or_init(|| {
            match tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => panic!("lazy_for_tests: failed to build tokio runtime: {e}"),
            }
        });
        let _guard = rt.enter();
        let channel = tonic::transport::Endpoint::from_static("http://127.0.0.1:1").connect_lazy();
        Self::from_channel(channel)
    }

    /// Wrap an already-connected channel.
    ///
    /// Every client raises tonic's 4 MiB default decode limit to
    /// [`MAX_REPLY_BYTES`]: a `GetSession` of a long conversation or a
    /// session export is one unary reply carrying the whole lineage, and the
    /// default turned it into `RESOURCE_EXHAUSTED` once ~100 tool results had
    /// accumulated.
    pub fn from_channel(channel: Channel) -> Self {
        Self {
            session: SessionClient::new(channel.clone()).max_decoding_message_size(MAX_REPLY_BYTES),
            admin: AdminClient::new(channel.clone()).max_decoding_message_size(MAX_REPLY_BYTES),
            status: StatusClient::new(channel.clone()).max_decoding_message_size(MAX_REPLY_BYTES),
            pki: PkiClient::new(channel).max_decoding_message_size(MAX_REPLY_BYTES),
        }
    }

    /// The conversation a session host is showing right now (it changes on
    /// `/new`, `/resume` and `/fork`). Goal, session-heartbeat and handoff
    /// rows are keyed by it. Sent empty, the daemon falls back to the most
    /// recently updated session, which may be another window's or a
    /// `borg ask` run's — so empty is returned only when the host is unknown
    /// or the lookup fails, and the failure is logged.
    pub async fn live_session_id(&mut self, host_session_id: &str) -> String {
        if host_session_id.is_empty() {
            return String::new();
        }
        match self.get_state(host_session_id).await {
            Ok(state) => state.agent_session_id,
            Err(e) => {
                tracing::warn!(error = %e, "could not resolve the live session; daemon will pick the latest");
                String::new()
            }
        }
    }

    /// If the daemon reports the calling client's mTLS cert is inside the
    /// 14-day silent-renewal window, mint a fresh cert and rotate the
    /// keychain-stored PEMs in place. Returns `Ok(true)` if a renewal
    /// happened, `Ok(false)` if no renewal was needed (no cert yet, daemon
    /// reports nothing to renew, or the channel is unauthenticated /
    /// unimplemented — e.g., bootstrap pairing UDS or in-process tests
    /// without mTLS).
    ///
    /// The daemon enforces that the request fingerprint matches the
    /// connection's `Principal` — so callers MUST invoke this on a
    /// channel established with the keychain-stored client cert; passing
    /// the keychain cert's fingerprint while connected with a different
    /// identity is rejected as `permission_denied` by the server.
    ///
    /// **Keychain rotation order** is key-then-cert: a crash between the
    /// two writes leaves the *old* cert paired with the *new* key, which
    /// fails cleanly at next handshake (the daemon will offer renewal
    /// again). The reverse order (cert-first) would brick the client,
    /// because the daemon revokes the old fingerprint as part of the
    /// successful `renew_cert` RPC.
    ///
    /// Errors when a renewal was attempted and failed mid-flight; callers
    /// in fire-and-forget contexts should `tracing::warn!` and continue
    /// rather than abort the user-visible operation.
    pub async fn ensure_cert_fresh<K: identity::KekStore>(&mut self, kek: &K) -> Result<bool> {
        // Pre-pairing connections (bootstrap UDS) have no cert yet — nothing
        // to renew. Skip BEFORE calling the daemon so we don't surface a
        // misleading "no client cert in keychain" error during pairing.
        // `KekStore::get` returns `NotFound` (not `Ok(None)`) for absent
        // accounts; treat that as the pre-pairing case.
        let cert_pem = match kek.get(crate::commands::device_pair::CLIENT_CERT_KEY_ACCOUNT) {
            Ok(pem) => pem,
            Err(identity::PkiError::NotFound(_)) => return Ok(false),
            Err(e) => return Err(anyhow!("read current client cert from keychain: {e}")),
        };

        // Call the underlying tonic stub so we can inspect the gRPC
        // `Status::code()` rather than the anyhow-wrapped form returned by
        // [`Self::get_cert_lifecycle`]. Distinguish "this channel can't
        // tell us" (unauthenticated / unimplemented / permission denied)
        // from real failures — the former is silently a no-op; the latter
        // must surface so the caller can `tracing::warn!`.
        let lifecycle = match self.pki.get_cert_lifecycle(PkiEmpty {}).await {
            Ok(resp) => resp.into_inner(),
            Err(status) => {
                use tonic::Code;
                return match status.code() {
                    Code::Unimplemented | Code::Unauthenticated | Code::PermissionDenied => {
                        Ok(false)
                    }
                    _ => Err(anyhow!("get_cert_lifecycle: {status}")),
                };
            }
        };
        if !lifecycle.renewal_due || lifecycle.not_after == 0 {
            return Ok(false);
        }
        let fp =
            identity::fingerprint_of_pem(&cert_pem).context("compute current cert fingerprint")?;
        let resp = self
            .renew_cert(&fp)
            .await
            .context("daemon renew_cert RPC")?;
        // Key first, then cert — see doc comment for the failure-mode
        // rationale. Anything that survives a key-only crash is recoverable.
        kek.put(
            crate::commands::device_pair::CLIENT_KEY_KEY_ACCOUNT,
            resp.new_key_pkcs8_pem.as_bytes(),
        )
        .context("rotate client key in keychain")?;
        kek.put(
            crate::commands::device_pair::CLIENT_CERT_KEY_ACCOUNT,
            resp.new_cert_pem.as_bytes(),
        )
        .context("rotate client cert in keychain")?;
        Ok(true)
    }

    /// Open a fresh session (or resume the named one if `resume_id` is set).
    /// Returns `(session_id, last_event_seq)`.
    pub async fn open_session(&mut self, resume_id: Option<&str>) -> Result<(String, u64)> {
        self.open_session_with_workspace(resume_id, None, None, false)
            .await
    }

    /// Open a session with an optional explicit workspace context.
    pub async fn open_session_with_workspace(
        &mut self,
        resume_id: Option<&str>,
        workspace_cwd: Option<&std::path::Path>,
        workspace_root: Option<&std::path::Path>,
        enforce_workspace_root: bool,
    ) -> Result<(String, u64)> {
        let opened = self
            .open_with(OpenRequest {
                resume_id: resume_id.unwrap_or_default().to_string(),
                workspace_cwd: workspace_cwd
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_default(),
                workspace_root: workspace_root
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_default(),
                enforce_workspace_root,
                working_dir: String::new(),
            })
            .await?;
        Ok((opened.session_id, opened.last_event_seq))
    }

    /// Open a session for a command run in a terminal.
    ///
    /// `worktree` is the `--worktree` directory, and the session is confined
    /// to it. Without one the session works, unconfined, in the directory the
    /// command was run from: `borgd` is a long-lived process with a directory
    /// of its own, and the person at the terminal means the one they are in.
    pub async fn open_cli_session(
        &mut self,
        resume_id: Option<&str>,
        worktree: Option<&std::path::Path>,
    ) -> Result<CliSession> {
        let here = match std::env::current_dir() {
            Ok(dir) => Some(dir),
            Err(e) => {
                tracing::warn!(
                    "the current directory is unreadable, so the session gets none: {e}"
                );
                None
            }
        };
        let opened = self
            .open_with(cli_open_request(resume_id, worktree, here.as_deref()))
            .await?;
        Ok(CliSession {
            works_elsewhere: works_elsewhere(&opened.working_dir, worktree.or(here.as_deref())),
            id: opened.session_id,
            last_event_seq: opened.last_event_seq,
        })
    }

    async fn open_with(&mut self, request: OpenRequest) -> Result<OpenResponse> {
        Ok(self
            .session
            .open(request)
            .await
            .context("Session.Open failed")?
            .into_inner())
    }

    /// Send a user message and stream the resulting `AgentEvent`s for this
    /// turn. The stream closes after `TurnComplete` or `Error`.
    pub async fn send_message(
        &mut self,
        session_id: &str,
        text: &str,
    ) -> Result<Streaming<AgentEvent>> {
        self.send_message_with_images(session_id, text, Vec::new())
            .await
    }

    /// Send a multimodal message (text + inline images).
    pub async fn send_message_with_images(
        &mut self,
        session_id: &str,
        text: &str,
        images: Vec<protocols::session::InlineImage>,
    ) -> Result<Streaming<AgentEvent>> {
        let stream = self
            .session
            .send(SendRequest {
                session_id: session_id.to_string(),
                text: text.to_string(),
                images,
                // The TUI attaches files by path, which `fs_read` already
                // handles — inline documents are a web/desktop affordance.
                documents: Vec::new(),
                resume_interrupted: false,
            })
            .await
            .context("Session.Send failed")?
            .into_inner();
        Ok(stream)
    }

    /// Resume the turn that was cut short, with no new user message. Streams
    /// back exactly like [`Self::send_message`].
    pub async fn resume_interrupted_turn(
        &mut self,
        session_id: &str,
    ) -> Result<Streaming<AgentEvent>> {
        let stream = self
            .session
            .send(SendRequest {
                session_id: session_id.to_string(),
                text: String::new(),
                images: Vec::new(),
                documents: Vec::new(),
                resume_interrupted: true,
            })
            .await
            .context("Session.Send (resume) failed")?
            .into_inner();
        Ok(stream)
    }

    /// Send an ACP-backed prompt and service daemon fs callbacks over the
    /// same bidi turn stream.
    pub async fn send_acp_prompt<F: AcpFsClient>(
        &mut self,
        session_id: &str,
        text: &str,
        images: Vec<protocols::session::InlineImage>,
        fs_client: F,
    ) -> Result<mpsc::Receiver<cortex::agent::AgentEvent>> {
        let (client_tx, client_rx) = mpsc::channel::<AcpClientMessage>(32);
        // Pre-load StartTurn into the channel BEFORE opening the bidi stream.
        // The daemon-side `acp_turn` handler awaits the first inbound message
        // before returning a Response — and `acp_turn(rx).await` on the
        // client side doesn't resolve until that Response arrives. Sending
        // StartTurn after the await would deadlock both sides; with the
        // channel pre-loaded, tonic forwards the message as soon as the
        // request body opens and the server unblocks immediately.
        client_tx
            .send(AcpClientMessage {
                kind: Some(acp_client_message::Kind::StartTurn(AcpStartTurn {
                    session_id: session_id.to_string(),
                    text: text.to_string(),
                    images,
                    fs_capabilities: Some(fs_client.capabilities()),
                })),
            })
            .await
            .map_err(|e| anyhow!("failed to queue ACP start_turn: {e}"))?;
        let mut stream = self
            .session
            .acp_turn(ReceiverStream::new(client_rx))
            .await
            .context("Session.AcpTurn failed")?
            .into_inner();

        let (event_tx, event_rx) = mpsc::channel::<cortex::agent::AgentEvent>(256);
        let daemon_client = self.clone();
        let session_id_owned = session_id.to_string();
        tokio::spawn(async move {
            loop {
                match stream.message().await {
                    Ok(Some(AcpServerMessage {
                        kind: Some(acp_server_message::Kind::AgentEvent(pb)),
                    })) => {
                        if let Some(core) = crate::daemon_client::event_stream::convert_pb_event(
                            pb,
                            &daemon_client,
                            &session_id_owned,
                            &event_tx,
                        ) {
                            if event_tx.send(core).await.is_err() {
                                break;
                            }
                        }
                    }
                    Ok(Some(AcpServerMessage {
                        kind: Some(acp_server_message::Kind::FsRequest(request)),
                    })) => {
                        let response = match request.kind {
                            Some(acp_fs_request::Kind::ReadTextFile(read)) => {
                                match fs_client.read_text_file(&read.path).await {
                                    Ok(content) => AcpFsResponse {
                                        request_id: request.request_id,
                                        kind: Some(acp_fs_response::Kind::ReadTextFile(
                                            AcpReadTextFileResponse { content },
                                        )),
                                    },
                                    Err(e) => AcpFsResponse {
                                        request_id: request.request_id,
                                        kind: Some(acp_fs_response::Kind::Error(AcpFsError {
                                            message: e.to_string(),
                                        })),
                                    },
                                }
                            }
                            Some(acp_fs_request::Kind::WriteTextFile(write)) => {
                                match fs_client.write_text_file(&write.path, &write.content).await {
                                    Ok(()) => AcpFsResponse {
                                        request_id: request.request_id,
                                        kind: Some(acp_fs_response::Kind::WriteTextFile(
                                            AcpWriteTextFileResponse {},
                                        )),
                                    },
                                    Err(e) => AcpFsResponse {
                                        request_id: request.request_id,
                                        kind: Some(acp_fs_response::Kind::Error(AcpFsError {
                                            message: e.to_string(),
                                        })),
                                    },
                                }
                            }
                            None => AcpFsResponse {
                                request_id: request.request_id,
                                kind: Some(acp_fs_response::Kind::Error(AcpFsError {
                                    message: "missing ACP fs request kind".to_string(),
                                })),
                            },
                        };
                        if client_tx
                            .send(AcpClientMessage {
                                kind: Some(acp_client_message::Kind::FsResponse(response)),
                            })
                            .await
                            .is_err()
                        {
                            // Renderer may already be gone as we tear down; drop is safe.
                            let _ = event_tx
                                .send(cortex::agent::AgentEvent::Error(
                                    "ACP turn stream closed while sending fs response".into(),
                                ))
                                .await;
                            break;
                        }
                    }
                    Ok(Some(AcpServerMessage { kind: None })) => {}
                    Ok(None) => break,
                    Err(e) => {
                        let _ = event_tx
                            .send(cortex::agent::AgentEvent::Error(
                                event_stream::turn_stream_error_text(&e),
                            ))
                            .await;
                        break;
                    }
                }
            }
        });
        Ok(event_rx)
    }

    /// Send ACP cancellation on a live bidi turn stream.
    pub async fn send_acp_cancel(
        tx: &mpsc::Sender<AcpClientMessage>,
        session_id: &str,
    ) -> Result<()> {
        tx.send(AcpClientMessage {
            kind: Some(acp_client_message::Kind::Cancel(AcpCancel {
                session_id: session_id.to_string(),
            })),
        })
        .await
        .map_err(|e| anyhow!("failed to send ACP cancel: {e}"))
    }

    /// Subscribe to a session's event stream from `since_event_seq` (use 0 to
    /// replay everything still in the daemon's ring buffer). Long-lived
    /// stream — terminates only on disconnect or session close.
    pub async fn stream_events(
        &mut self,
        session_id: &str,
        since_event_seq: u64,
    ) -> Result<Streaming<AgentEvent>> {
        let stream = self
            .session
            .stream(StreamRequest {
                session_id: session_id.to_string(),
                since_event_seq,
            })
            .await
            .context("Session.Stream failed")?
            .into_inner();
        Ok(stream)
    }
}

rpc_wrappers! {
    // ── PKI ────────────────────────────────────────────────────────────────

    /// Mint a fresh pairing code on the daemon. Returns the plaintext code
    /// and its expiry. The code is shown to the operator and used by a
    /// separate `borg pair <code>` invocation that drives the SPAKE2 exchange
    /// over the bootstrap UDS.
    pki fn start_pairing(device_label: &str) -> StartPairingResponse =
        start_pairing("Pki.StartPairing", StartPairingRequest {
            device_label: device_label.to_string(),
        });

    pki fn revoke_device(fingerprint: &str, reason: &str) =
        revoke_device("Pki.RevokeDevice", RevokeDeviceRequest {
            fingerprint: fingerprint.to_string(),
            reason: reason.to_string(),
        });

    pki fn list_paired_devices() -> PairedDeviceList =
        list_paired_devices("Pki.ListPairedDevices", PkiEmpty {});

    pki fn verify_audit_chain() -> VerifyAuditResponse =
        verify_audit_chain("Pki.VerifyAuditChain", PkiEmpty {});

    /// Ask the daemon whether the calling client's mTLS cert is within the
    /// 14-day silent-renewal window. Cheap call (single indexed lookup).
    /// [`Self::ensure_cert_fresh`] deliberately bypasses this wrapper and
    /// calls the raw stub — it needs the untouched `Status::code()`.
    pki fn get_cert_lifecycle() -> CertLifecycleResponse =
        get_cert_lifecycle("Pki.GetCertLifecycle", PkiEmpty {});

    /// Ask the daemon to mint a fresh client cert for `fingerprint` (must
    /// match the connection's principal — daemon enforces). Returned PEM
    /// is the caller's responsibility to persist into the OS keychain.
    pki fn renew_cert(fingerprint: &str) -> RenewCertResponse =
        renew_cert("Pki.RenewCert", RenewCertRequest {
            fingerprint: fingerprint.to_string(),
        });

    // ── Session lifecycle ──────────────────────────────────────────────────

    /// Cancel the in-flight turn for `session_id`. No-op if the session is
    /// idle.
    session fn cancel(session_id: &str) =
        cancel("Session.Cancel", CancelRequest {
            session_id: session_id.to_string(),
        });

    /// Close a session. Returns `Err` if the id is unknown.
    session fn close_session(session_id: &str) =
        close("Session.Close", CloseRequest {
            session_id: session_id.to_string(),
        });

    /// Reply to a `ShellConfirmation` or `UserInputRequest`. The `value` is
    /// `"true"`/`"false"` (or `"yes"`/`"no"`) for confirmations, free-form
    /// text for user-input requests.
    session fn respond_to_prompt(session_id: &str, prompt_id: &str, value: &str) =
        respond_to_prompt("Session.RespondToPrompt", PromptResponse {
            session_id: session_id.to_string(),
            prompt_id: prompt_id.to_string(),
            value: value.to_string(),
        });

    // ── Goals ──────────────────────────────────────────────────────────────

    /// Read the goal for `session_id`. Empty `session_id` resolves to the
    /// most-recently-active session (matches the TUI's "current session"
    /// semantics). Returns the wire `GoalDetail`; callers check `present`
    /// before reading other fields.
    admin fn get_goal(session_id: &str) -> GoalDetail =
        get_goal("Admin.GetGoal", GoalRef {
            session_id: session_id.to_string(),
        });

    /// Create a brand-new goal. Fails when one already exists.
    admin fn set_goal_create(
        session_id: &str,
        objective: &str,
        token_budget: Option<i64>,
    ) -> GoalDetail = set_goal("Admin.SetGoal{Create}", GoalMutation {
        session_id: session_id.to_string(),
        op: protocols::admin::goal_mutation::Op::Create as i32,
        objective: objective.to_string(),
        token_budget_present: token_budget.is_some(),
        token_budget: token_budget.unwrap_or(0),
        status: String::new(),
    });

    /// Create or replace the goal. Regenerates `goal_id` and resets
    /// accounting on replace.
    admin fn set_goal_replace(
        session_id: &str,
        objective: &str,
        token_budget: Option<i64>,
    ) -> GoalDetail = set_goal("Admin.SetGoal{Replace}", GoalMutation {
        session_id: session_id.to_string(),
        op: protocols::admin::goal_mutation::Op::Replace as i32,
        objective: objective.to_string(),
        token_budget_present: token_budget.is_some(),
        token_budget: token_budget.unwrap_or(0),
        status: String::new(),
    });

    /// Change goal status. Accepted values: `active` (resume), `paused`,
    /// `complete`. Daemon rejects illegal transitions.
    admin fn set_goal_status(session_id: &str, status: &str) -> GoalDetail =
        set_goal("Admin.SetGoal{SetStatus}", GoalMutation {
            session_id: session_id.to_string(),
            op: protocols::admin::goal_mutation::Op::SetStatus as i32,
            objective: String::new(),
            token_budget_present: false,
            token_budget: 0,
            status: status.to_string(),
        });

    /// Change the token budget of the existing goal in place. Preserves the
    /// objective, `goal_id`, and accumulated accounting (unlike Replace).
    /// `None` clears the budget (unbounded). Fails if no goal is set.
    admin fn set_goal_budget(session_id: &str, token_budget: Option<i64>) -> GoalDetail =
        set_goal("Admin.SetGoal{SetBudget}", GoalMutation {
            session_id: session_id.to_string(),
            op: protocols::admin::goal_mutation::Op::SetBudget as i32,
            objective: String::new(),
            token_budget_present: token_budget.is_some(),
            token_budget: token_budget.unwrap_or(0),
            status: String::new(),
        });

    /// Manage the goal's quality gates. Every op returns the full post-mutation
    /// gate list plus a short report line the caller echoes to the user.
    admin fn mutate_goal_gates(
        session_id: &str,
        op: i32,
        command: &str,
        ordinal: i64,
    ) -> protocols::admin::GoalGateList =
        mutate_goal_gates("Admin.MutateGoalGates", protocols::admin::GoalGateMutation {
            session_id: session_id.to_string(),
            op,
            command: command.to_string(),
            ordinal,
        });

    /// Manage this session's recurring heartbeat prompt. Every op returns the
    /// post-mutation state plus a short report line the caller echoes.
    admin fn mutate_session_heartbeat(
        session_id: &str,
        op: i32,
        prompt: &str,
        interval_secs: i64,
    ) -> protocols::admin::SessionHeartbeatDetail =
        mutate_session_heartbeat("Admin.MutateSessionHeartbeat", protocols::admin::SessionHeartbeatMutation {
            session_id: session_id.to_string(),
            op,
            prompt: prompt.to_string(),
            interval_secs,
        });

    /// Delete the goal row. No-op when none exists.
    admin fn clear_goal(session_id: &str) =
        clear_goal("Admin.ClearGoal", GoalRef {
            session_id: session_id.to_string(),
        });

    /// Flip an Active goal to Paused — wired to `/cancel` so an in-flight
    /// turn aborted by the operator also pauses the Ralph loop. Returns
    /// `present=false` on the detail when there was nothing to pause
    /// (matches the no-op semantics on the server side).
    admin fn pause_goal_on_interrupt(session_id: &str) -> GoalDetail =
        pause_goal_on_interrupt("Admin.PauseGoalOnInterrupt", GoalRef {
            session_id: session_id.to_string(),
        });

    // ── Event subscriptions (server-streaming) ─────────────────────────────

    /// Subscribe to goal lifecycle events. Caller drains the stream;
    /// dropping it cleans up the daemon-side subscriber.
    admin fn subscribe_goal_events() -> Streaming<PbGoalEvent> =
        subscribe_goal_events("Admin.SubscribeGoalEvents", AdminEmpty {});

    /// Subscribe to tree-lifecycle events. Caller drains the stream;
    /// dropping it cleans up the daemon-side subscriber.
    admin fn subscribe_agent_tree_events(session_id: &str) -> Streaming<PbAgentTreeEvent> =
        subscribe_agent_tree_events("Admin.SubscribeAgentTreeEvents", SessionRef {
            id: session_id.to_string(),
        });

    /// Subscribe to heartbeat lifecycle events. Caller drains the stream;
    /// dropping it cleans up the daemon-side subscriber.
    admin fn subscribe_heartbeat_events() -> Streaming<PbHeartbeatEvent> =
        subscribe_heartbeat_events("Admin.SubscribeHeartbeatEvents", AdminEmpty {});

    // ── Admin ──────────────────────────────────────────────────────────────

    /// Trigger an immediate heartbeat. Bypasses quiet hours per the in-process
    /// `/poke` semantics.
    admin fn poke() = poke("Admin.Poke", AdminEmpty {});

    /// Trigger a specific heartbeat source on the daemon.
    admin fn trigger_heartbeat(source: &str, bypass_quiet_hours: bool) =
        trigger_heartbeat("Admin.TriggerHeartbeat", TriggerHeartbeatRequest {
            source: source.to_string(),
            bypass_quiet_hours,
        });

    /// Start (or restart) the daemon's public-internet tunnel using the
    /// `tunnel.*` settings. Returns the post-apply snapshot, with the
    /// public URL when the start succeeded and `error` populated otherwise.
    admin fn tunnel_start() -> TunnelStatusReply =
        tunnel_start("Admin.TunnelStart", AdminEmpty {});

    /// Stop the daemon's tunnel. Idempotent — no error when no tunnel runs.
    admin fn tunnel_stop() = tunnel_stop("Admin.TunnelStop", AdminEmpty {});

    /// Manage the browser CDP attach setting. `action` is one of
    /// `"connect"`, `"disconnect"`, `"status"`; `url` is only honored for
    /// `"connect"` and may be empty to use the default.
    admin fn browser_manage(action: &str, url: Option<&str>) -> BrowserManageResponse =
        browser_manage("Admin.BrowserManage", BrowserManageRequest {
            action: action.to_string(),
            url: url.unwrap_or("").to_string(),
        });

    /// Snapshot of the daemon's tunnel state.
    admin fn tunnel_status() -> TunnelStatusReply =
        tunnel_status("Admin.TunnelStatus", AdminEmpty {});

    /// Run a daily-maintenance sweep on the daemon. Same code path as the
    /// nightly scheduled task and the in-process `/heal`.
    admin fn heal() -> HealReport = heal("Admin.Heal", AdminEmpty {});

    /// Hot-reload MCP servers and/or user skills on the daemon without restart.
    /// `target` selects the subsystem; `0`/`Unspecified` means everything.
    admin fn reload(target: i32) -> ReloadResponse =
        reload("Admin.Reload", ReloadRequest { target });

    /// Run memory consolidation on the daemon.
    admin fn dream() -> DreamReport = dream("Admin.Dream", AdminEmpty {});

    /// Get every setting (db + default).
    admin fn get_settings() -> SettingsSnapshot =
        get_settings("Admin.GetSettings", AdminEmpty {});

    /// Set a setting value (validated and persisted to the daemon's DB).
    admin fn set_setting(key: &str, value: &str) =
        set_setting("Admin.SetSetting", SettingMutation {
            key: key.to_string(),
            value: value.to_string(),
        });

    /// Remove a setting override (revert to default).
    admin fn unset_setting(key: &str) =
        unset_setting("Admin.UnsetSetting", SettingKey {
            key: key.to_string(),
        });

    /// List recent sessions. Live sessions are tagged `(live)` in the title.
    /// Archived sessions are excluded; `borg sessions list --archived` reads
    /// the database directly.
    admin fn list_sessions() -> SessionList =
        list_sessions("Admin.ListSessions", ListSessionsRequest::default());

    /// Fetch a single session's transcript.
    admin fn get_session(id: &str) -> SessionDetail =
        get_session("Admin.GetSession", SessionRef { id: id.to_string() });

    /// Archive (soft-hide) a session, or restore it. Never deletes — an
    /// archived row is still reachable via `borg sessions list --archived`.
    admin fn set_session_archived(id: &str, archived: bool) =
        set_session_archived("Admin.SetSessionArchived", SessionArchiveMutation {
            id: id.to_string(),
            archived,
        });

    // ── Session-state RPCs ────────────

    /// Snapshot of agent state for the given session_id.
    session fn get_state(session_id: &str) -> SessionState =
        get_state("Session.GetState", SessionStateRequest {
            session_id: session_id.to_string(),
        });

    /// Component-level context-window usage for the given session.
    session fn get_context_breakdown(session_id: &str) -> ContextBreakdown =
        get_context_breakdown("Session.GetContextBreakdown", SessionStateRequest {
            session_id: session_id.to_string(),
        });

    /// Compact the agent's history.
    session fn compact(session_id: &str) -> CompactResponse =
        compact("Session.Compact", CompactRequest {
            session_id: session_id.to_string(),
        });

    /// Wipe history.
    session fn clear_history(session_id: &str) =
        clear_history("Session.ClearHistory", ClearRequest {
            session_id: session_id.to_string(),
        });

    /// Drop the most recent assistant turn.
    session fn undo(session_id: &str) -> UndoResponse =
        undo("Session.Undo", UndoRequest {
            session_id: session_id.to_string(),
        });

    /// Put the workspace's files back to an undo point, or list the points.
    session fn rollback(session_id: &str, point: u32, list_only: bool) -> RollbackResponse =
        rollback("Session.Rollback", RollbackRequest {
            session_id: session_id.to_string(),
            point,
            list_only,
        });

    /// Rewind to the user message typed as `text`, passing over
    /// `same_text_after` newer messages with the same text.
    session fn rewind(session_id: &str, text: &str, same_text_after: u64) -> RewindResponse =
        rewind_to_nth_user_message("Session.RewindToNthUserMessage", RewindRequest {
            session_id: session_id.to_string(),
            n: 0,
            text: text.to_string(),
            same_text_after,
        });

    /// Persist the agent's current state.
    session fn auto_save(session_id: &str) =
        auto_save("Session.AutoSave", AutoSaveRequest {
            session_id: session_id.to_string(),
        });

    /// Start a fresh agent session inside the existing host.
    session fn new_agent_session(session_id: &str) -> NewSessionResponse =
        new_session("Session.NewSession", NewSessionRequest {
            session_id: session_id.to_string(),
        });

    /// Load an existing agent session by id inside the existing host.
    session fn load_agent_session(session_id: &str, agent_session_id: &str) -> LoadSessionResponse =
        load_session("Session.LoadSession", LoadSessionRequest {
            session_id: session_id.to_string(),
            agent_session_id: agent_session_id.to_string(),
        });

    /// Push a steer message into the in-flight turn.
    session fn steer(session_id: &str, text: &str) =
        steer("Session.Steer", SteerRequest {
            session_id: session_id.to_string(),
            text: text.to_string(),
        });

    /// Mirror a system-injected assistant message (e.g. a heartbeat the
    /// daemon streamed to this TUI) into the active session's history,
    /// so the next user reply has the message in context.
    session fn append_assistant_message(session_id: &str, content: &str) =
        append_assistant_message("Session.AppendAssistantMessage", AppendAssistantMessageRequest {
            session_id: session_id.to_string(),
            content: content.to_string(),
        });

    /// Run a `!cmd` shell-mode command in the session. Executed daemon-side
    /// so it inherits the same policy + sandbox + env-scrubbing path as the
    /// `run_shell` tool rather than spawning a bare process in the TUI.
    session fn exec_shell(session_id: &str, command: &str, timeout_ms: u64) -> ExecShellResponse =
        exec_shell("Session.ExecShell", ExecShellRequest {
            session_id: session_id.to_string(),
            command: command.to_string(),
            timeout_ms,
        });

    /// Fork the active agent session at its last message. Daemon-side
    /// execution — the TUI must NOT open a SQLite writer to do this itself,
    /// since `borgd` is the single DB writer (avoids split-brain).
    session fn fork_session(session_id: &str) -> ForkResponse =
        fork("Session.Fork", ForkRequest {
            session_id: session_id.to_string(),
        });

    // ── Subscriptions ─────────────────────────────────────────────────────

    /// List subscriptions.
    admin fn list_subscriptions() -> SubscriptionList =
        list_subscriptions("Admin.ListSubscriptions", AdminEmpty {});

    /// Turn a subscription on or off. Turning it on clears a storm pause.
    admin fn set_subscription_status(id: &str, active: bool) -> Subscription =
        set_subscription_status("Admin.SetSubscriptionStatus", SubscriptionStatusRequest {
            id: id.to_string(),
            active,
        });

    /// The latest events of one subscription, newest first.
    admin fn list_subscription_events(id: &str, limit: u32) -> SubscriptionEventList =
        list_subscription_events("Admin.ListSubscriptionEvents", SubscriptionEventsRequest {
            id: id.to_string(),
            limit,
        });

    /// Queue the source's sample event as a test run.
    admin fn test_subscription(id: &str) -> SubscriptionEvent =
        test_subscription("Admin.TestSubscription", SubscriptionRef {
            id: id.to_string(),
        });

    // ── Scheduled tasks ───────────────────────────────────────────────────

    /// List all scheduled tasks.
    admin fn list_scheduled_tasks() -> ScheduledTaskList =
        list_scheduled_tasks("Admin.ListScheduledTasks", AdminEmpty {});

    admin fn create_scheduled_task(spec: ScheduledTaskCreate) -> ScheduledTask =
        create_scheduled_task("Admin.CreateScheduledTask", spec);

    /// Delete a scheduled task by id.
    admin fn delete_scheduled_task(id: &str) =
        delete_scheduled_task("Admin.DeleteScheduledTask", ScheduledTaskRef {
            id: id.to_string(),
        });

    /// Pause a scheduled task.
    admin fn pause_scheduled_task(id: &str) =
        pause_scheduled_task("Admin.PauseScheduledTask", ScheduledTaskRef {
            id: id.to_string(),
        });

    /// Resume a paused scheduled task.
    admin fn resume_scheduled_task(id: &str) =
        resume_scheduled_task("Admin.ResumeScheduledTask", ScheduledTaskRef {
            id: id.to_string(),
        });

    /// Queue a scheduled task for immediate execution.
    admin fn run_scheduled_task_now(id: &str) =
        run_scheduled_task_now("Admin.RunScheduledTaskNow", ScheduledTaskRef {
            id: id.to_string(),
        });

    /// Fetch the most recent run history for a scheduled task.
    admin fn get_scheduled_task_runs(id: &str, limit: u32) -> ScheduledTaskRunList =
        get_scheduled_task_runs("Admin.GetScheduledTaskRuns", GetScheduledTaskRunsRequest {
            id: id.to_string(),
            limit,
        });

    /// Detailed view of a scheduled task: full row + last run summary.
    admin fn get_scheduled_task_detail(id: &str) -> ScheduledTaskDetail =
        get_scheduled_task_detail("Admin.GetScheduledTaskDetail", ScheduledTaskRef {
            id: id.to_string(),
        });

    /// Render a session via the daemon's export pipeline. `no_redact` opts
    /// out of the default fail-closed secret redaction.
    admin fn export_session(session_id: &str, format: &str, no_redact: bool) -> ExportSessionResponse =
        export_session("Admin.ExportSession", ExportSessionRequest {
            session_id: session_id.to_string(),
            format: format.to_string(),
            no_redact,
        });

    // ── Pairing ───────────────────────────────────────────────────────────

    /// List pairing requests, optionally filtered by channel.
    admin fn list_pairing_requests(channel: Option<&str>) -> PairingRequestList =
        list_pairing_requests("Admin.ListPairingRequests", PairingFilter {
            channel_name: channel.unwrap_or("").to_string(),
        });

    /// Mark `session_id` as pending handoff to `target_platform`. The
    /// destination gateway picks the row up on its next claim sweep.
    admin fn request_handoff(session_id: &str, target_platform: &str) =
        request_handoff("Admin.RequestHandoff", AdminHandoffRequest {
            session_id: session_id.to_string(),
            target_platform: target_platform.to_string(),
        });

    /// Mark a running handoff as completed.
    admin fn complete_handoff(session_id: &str) =
        complete_handoff("Admin.CompleteHandoff", SessionRef {
            id: session_id.to_string(),
        });

    /// Mark a pending/running handoff as failed with a human-readable reason.
    admin fn fail_handoff(session_id: &str, reason: &str) =
        fail_handoff("Admin.FailHandoff", HandoffFailRequest {
            session_id: session_id.to_string(),
            reason: reason.to_string(),
        });

    /// Fetch the current handoff status for a session.
    admin fn get_handoff_status(session_id: &str) -> HandoffStatusReply =
        get_handoff_status("Admin.GetHandoffStatus", SessionRef {
            id: session_id.to_string(),
        });

    /// Approve a pairing request by code.
    admin fn approve_pairing(channel: &str, code: &str) =
        approve_pairing("Admin.ApprovePairing", PairingApproval {
            channel_name: channel.to_string(),
            code: code.to_string(),
        });

    /// List approved senders, optionally filtered by channel.
    admin fn list_approved_senders(channel: Option<&str>) -> ApprovedSenderList =
        list_approved_senders("Admin.ListApprovedSenders", PairingFilter {
            channel_name: channel.unwrap_or("").to_string(),
        });

    /// Revoke an approved sender.
    admin fn revoke_approved_sender(channel: &str, sender_id: &str) =
        revoke_approved_sender("Admin.RevokeApprovedSender", ApprovedSenderRef {
            channel_name: channel.to_string(),
            sender_id: sender_id.to_string(),
        });

    /// Update a scheduled task. Empty-string fields are left unchanged
    /// (mirrors `cortex::db::UpdateTask`'s `Option<&str>` semantics).
    admin fn update_scheduled_task(spec: ScheduledTaskUpdate) -> ScheduledTask =
        update_scheduled_task("Admin.UpdateScheduledTask", spec);

    /// Ambient status (the `class:` line in the TUI header).
    admin fn get_ambient_status() -> AmbientStatus =
        get_ambient_status("Admin.GetAmbientStatus", AdminEmpty {});

    /// Snapshot of running + recently-finished subprocesses tracked by the
    /// daemon's `ProcessRegistry`. Empty when the daemon has no registry
    /// wired (older daemon builds, test harnesses without the registry).
    admin fn get_subprocesses() -> SubprocessSnapshot =
        get_subprocesses("Admin.GetSubprocesses", AdminEmpty {});

    /// Toggle the auto-reap pin on a specific subprocess entry. Pinning a
    /// running workload exempts it from the daily maintenance sweep's
    /// 24h auto-kill and downgrades its doctor surface.
    admin fn set_subprocess_pinned(id: u64, pinned: bool) =
        set_subprocess_pinned("Admin.SetSubprocessPinned", SetSubprocessPinnedRequest {
            id,
            pinned,
        });

    /// Latest doctor-run persistent warnings.
    admin fn get_persistent_warnings() -> WarningList =
        get_persistent_warnings("Admin.GetPersistentWarnings", AdminEmpty {});

    // ── Status ────────────────────────────────────────────────────────────

    /// Vitals snapshot — already decay-applied, with optional drift_notice.
    status fn get_vitals() -> Vitals = get_vitals("Status.GetVitals", StatusEmpty {});

    /// Evolution state snapshot (replay-derived).
    status fn get_evolution() -> EvolutionStateProto =
        get_evolution("Status.GetEvolution", StatusEmpty {});

    /// Bond state snapshot.
    status fn get_bond_state() -> BondStateProto =
        get_bond_state("Status.GetBondState", StatusEmpty {});

    /// Bond events since a unix timestamp (DESC).
    status fn get_bond_events_since(since_unix: i64) -> BondEventList =
        get_bond_events_since("Status.GetBondEventsSince", Int64Cursor { since_unix });

    /// Evolution events since a unix timestamp (DESC).
    status fn get_evolution_events_since(since_unix: i64) -> EvolutionEventList =
        get_evolution_events_since("Status.GetEvolutionEventsSince", Int64Cursor { since_unix });

    /// Vitals events since a unix timestamp (DESC).
    status fn get_vitals_events_since(since_unix: i64) -> VitalsEventList =
        get_vitals_events_since("Status.GetVitalsEventsSince", Int64Cursor { since_unix });

    /// Pre-rendered text for the status popup's Overview tab. `card_width` is
    /// the popup's inner width (passed verbatim to the daemon's evolution-card
    /// formatter); pass 0 for a sane default.
    status fn get_status_overview_text(card_width: u32) -> StatusText =
        get_status_overview_text("Status.GetStatusOverviewText", StatusTextRequest { card_width });

    /// Pre-rendered `/evolution` text for the status popup's Evolution tab.
    status fn get_evolution_text() -> StatusText =
        get_evolution_text("Status.GetEvolutionText", StatusEmpty {});

    /// Pre-rendered `/xp` text for the status popup's XP tab.
    status fn get_xp_text() -> StatusText =
        get_xp_text("Status.GetXpText", StatusEmpty {});

    /// Pre-rendered archetype-scores text for the status popup.
    status fn get_archetype_scores_text() -> StatusText =
        get_archetype_scores_text("Status.GetArchetypeScoresText", StatusEmpty {});

    /// Pre-rendered evolution-history text for the status popup.
    status fn get_evolution_history_text() -> StatusText =
        get_evolution_history_text("Status.GetEvolutionHistoryText", StatusEmpty {});

    /// Pre-rendered `/usage` text for the usage popup. `days = 0`
    /// asks the daemon to use its default window (30); the daemon clamps
    /// large values to 365 — the cli does not validate.
    status fn get_usage_text(days: u32) -> StatusText =
        get_usage_text("Status.GetUsageText", UsageRequest { days });

    /// XP snapshot (`/xp` data).
    status fn get_xp() -> XpSnapshot = get_xp("Status.GetXp", StatusEmpty {});

    /// Ask the daemon to shut down gracefully. Returns once the daemon has
    /// acknowledged the request — the daemon's drain loop runs in the
    /// background. Subsequent `borg` invocations re-spawn the daemon.
    admin fn shutdown() = shutdown("Admin.Shutdown", AdminEmpty {});

    /// Generate + deliver a personalized greeting for a newly approved sender.
    admin fn send_approval_greeting(channel: &str, sender_id: &str) =
        send_approval_greeting("Admin.SendApprovalGreeting", ApprovalGreetingRequest {
            channel: channel.to_string(),
            sender_id: sender_id.to_string(),
        });

    // -- Sub-agent control (`/agents`) --------------------------------------

    /// List sub-agents owned by `session_id`. Empty `session_id` resolves to
    /// the most-recently active session daemon-side.
    admin fn list_agents(session_id: &str) -> PbAgentList =
        list_agents("Admin.ListAgents", AgentListRequest {
            session_id: session_id.to_string(),
        });

    /// Kill a single sub-agent.
    admin fn kill_agent(agent_id: &str) =
        kill_agent("Admin.KillAgent", PbAgentRef {
            agent_id: agent_id.to_string(),
        });

    /// Kill an agent and every descendant in its subtree.
    admin fn kill_agent_subtree(agent_id: &str) =
        kill_agent_subtree("Admin.KillAgentSubtree", PbAgentRef {
            agent_id: agent_id.to_string(),
        });

    /// Pause an agent at its next iteration boundary.
    admin fn pause_agent(agent_id: &str) =
        pause_agent("Admin.PauseAgent", PbAgentRef {
            agent_id: agent_id.to_string(),
        });

    /// Resume a paused agent.
    admin fn resume_agent(agent_id: &str) =
        resume_agent("Admin.ResumeAgent", PbAgentRef {
            agent_id: agent_id.to_string(),
        });

    /// List persisted spawn-tree snapshots for a session.
    admin fn list_agent_snapshots(session_id: &str) -> AgentSnapshotList =
        list_agent_snapshots("Admin.ListAgentSnapshots", SessionRef {
            id: session_id.to_string(),
        });

    /// Fetch the agents captured in one persisted snapshot.
    admin fn get_agent_snapshot(session_id: &str, turn_id: &str) -> PbAgentList =
        get_agent_snapshot("Admin.GetAgentSnapshot", AgentSnapshotRefRequest {
            session_id: session_id.to_string(),
            turn_id: turn_id.to_string(),
        });

    /// Append a row to `activity_log` via the daemon (avoids opening the DB
    /// from the cli).
    admin fn log_activity(level: &str, source: &str, message: &str) =
        log_activity("Admin.LogActivity", LogActivityRequest {
            level: level.to_string(),
            source: source.to_string(),
            message: message.to_string(),
        });

    /// Pre-rendered activity-log tail. `min_level` accepts the same level
    /// strings as `cortex::db::query_activity` (`"error"`, `"warn"`,
    /// `"info"`, `"debug"`, `"all"`); empty falls back to `"info"`.
    admin fn get_activity_log_text(count: u32, min_level: &str, category: &str) -> ActivityLogText =
        get_activity_log_text("Admin.GetActivityLogText", ActivityLogQuery {
            count,
            min_level: min_level.to_string(),
            category: category.to_string(),
        });

    /// Persist plugin install metadata + file hashes in a single round-trip.
    admin fn plugin_install(req: PluginInstallRequest) -> PluginInstallResponse =
        plugin_install("Admin.PluginInstall", req);

    // ── API key routing ──────────────────────────────────────────────────

    /// Fetch the routing metadata for a provider's API key. Returns an
    /// `ApiKeyValue` whose `body` is one of `literal`/`keychain`/`unset`.
    /// The cli does the keychain lookup locally — the daemon only stores
    /// the routing.
    admin fn get_api_key(provider: &str) -> ApiKeyValue =
        get_api_key("Admin.GetApiKey", ApiKeyRef {
            provider: provider.to_string(),
        });

    /// Persist API-key routing metadata for `provider`. The body must be a
    /// `literal` or `keychain` ref — `unset` is rejected here; use
    /// [`unset_api_key`](Self::unset_api_key) to clear.
    admin fn set_api_key(value: ApiKeyValue) =
        set_api_key("Admin.SetApiKey", value);

    /// Clear the stored routing metadata for `provider`. The cli is
    /// responsible for deleting any companion keychain entry.
    admin fn unset_api_key(provider: &str) =
        unset_api_key("Admin.UnsetApiKey", ApiKeyRef {
            provider: provider.to_string(),
        });

    /// List every provider with routing metadata stored, with the backend
    /// kind ("literal" or "keychain") so the cli can render which backend
    /// is in use without leaking the secret.
    admin fn list_api_keys() -> ApiKeyList =
        list_api_keys("Admin.ListApiKeys", AdminEmpty {});

    // ── Onboarding ───────────────────────────────────────────────────────

    /// Read the `onboarded` sentinel from the daemon's settings table.
    admin fn get_onboarding_state() -> OnboardingState =
        get_onboarding_state("Admin.GetOnboardingState", AdminEmpty {});

    /// Provider catalog, current choice, and locally detected credentials.
    admin fn get_setup_status() -> protocols::admin::SetupStatus =
        get_setup_status("Admin.GetSetupStatus", AdminEmpty {});

    /// Mark first-run onboarding complete (`onboarded=true` in settings).
    admin fn set_onboarding_complete() =
        set_onboarding_complete("Admin.SetOnboardingComplete", AdminEmpty {});

    /// Monthly token total across `token_usage` rows in the current calendar
    /// month (UTC). Used by the TUI `/usage` view.
    admin fn get_monthly_token_total() -> MonthlyTokenTotal =
        get_monthly_token_total("Admin.GetMonthlyTokenTotal", AdminEmpty {});

    /// Monthly cost total. `present=false` means there are no rows this
    /// month — caller should hide the line rather than render `$0.00`.
    admin fn get_monthly_total_cost() -> MonthlyTotalCost =
        get_monthly_total_cost("Admin.GetMonthlyTotalCost", AdminEmpty {});

    /// Daemon-wide status snapshot.
    admin fn get_daemon_status() -> DaemonStatus =
        get_daemon_status("Admin.GetDaemonStatus", AdminEmpty {});

    // ── Provider / webhook / client-token writes ──────────────────────────

    /// Insert a BYO provider row. Reads stay on `Database::open_readonly`.
    admin fn add_provider(
        id: &str,
        display_name: &str,
        base_url: &str,
        api_key_env: Option<&str>,
        category: &str,
    ) = add_provider("Admin.AddProvider", AddProviderRequest {
        id: id.to_string(),
        display_name: display_name.to_string(),
        base_url: base_url.to_string(),
        api_key_env: api_key_env.unwrap_or("").to_string(),
        category: category.to_string(),
    });

    /// Remove a BYO provider row by id. Idempotent — succeeds even if the id
    /// is already absent.
    admin fn remove_provider(id: &str) =
        remove_provider("Admin.RemoveProvider", RemoveProviderRequest {
            id: id.to_string(),
        });

    /// Create a webhook definition; returns the raw HMAC secret bytes —
    /// the caller is responsible for printing the hex once and discarding.
    admin fn create_webhook(
        name: &str,
        sender_path: &str,
        thread_path: Option<&str>,
        body_path: &str,
    ) -> CreateWebhookResponse = create_webhook("Admin.CreateWebhook", CreateWebhookRequest {
        name: name.to_string(),
        sender_path: sender_path.to_string(),
        thread_path: thread_path.unwrap_or("").to_string(),
        body_path: body_path.to_string(),
    });

    /// Mark a webhook revoked. Idempotent.
    admin fn revoke_webhook(name: &str) =
        revoke_webhook("Admin.RevokeWebhook", WebhookRef {
            name: name.to_string(),
        });

    /// Issue a bearer client token; the plaintext is returned exactly once.
    admin fn issue_client_token(label: &str, scopes: &str) -> IssueClientTokenResponse =
        issue_client_token("Admin.IssueClientToken", IssueClientTokenRequest {
            label: label.to_string(),
            scopes: scopes.to_string(),
        });

    /// Pin or unpin one of the user's own skills; the agent does not change
    /// a pinned skill.
    admin fn set_skill_pinned(name: &str, pinned: bool) -> SkillDetail =
        set_skill_pinned("Admin.SetSkillPinned", SkillPinnedMutation {
            name: name.to_string(),
            pinned,
        });

    /// Revoke a bearer token by label.
    admin fn revoke_client_token(label: &str) -> RevokedClientToken =
        revoke_client_token("Admin.RevokeClientToken", ClientTokenRef {
            label: label.to_string(),
        });

    /// Squelch a doctor finding `(category, name)` until `expires_at_unix`.
    /// Re-squelching an existing pair refreshes the timestamps + reason.
    admin fn doctor_squelch_set(
        category: &str,
        name: &str,
        expires_at_unix: i64,
        reason: Option<&str>,
    ) = doctor_squelch_set("Admin.DoctorSquelchSet", DoctorSquelchSetRequest {
        category: category.to_string(),
        name: name.to_string(),
        expires_at_unix,
        reason: reason.unwrap_or("").to_string(),
    });

    /// Drop a previously-set doctor squelch. Returns whether a row was
    /// removed (`false` = no active squelch existed for this pair).
    admin fn doctor_squelch_clear(category: &str, name: &str) -> bool =
        doctor_squelch_clear("Admin.DoctorSquelchClear", DoctorSquelchClearRequest {
            category: category.to_string(),
            name: name.to_string(),
        }).removed;

    // ── Credential pool ────────────────────────────────────────────────

    /// List credential pools. `provider` empty = all configured providers.
    admin fn list_credentials(provider: Option<&str>) -> CredentialList =
        list_credentials("Admin.ListCredentials", ListCredentialsRequest {
            provider: provider.unwrap_or("").to_string(),
        });

    /// Add a credential to a pool. Returns the persisted entry with its
    /// fingerprint (plaintext key is not echoed back).
    admin fn add_credential(provider: &str, key: &str, label: Option<&str>) -> CredentialEntry =
        add_credential("Admin.AddCredential", AddCredentialRequest {
            provider: provider.to_string(),
            key: key.to_string(),
            label: label.unwrap_or("").to_string(),
        });

    /// Remove a credential (soft-delete + write suppression row).
    admin fn remove_credential(provider: &str, target: &str) -> CredentialEntry =
        remove_credential("Admin.RemoveCredential", RemoveCredentialRequest {
            provider: provider.to_string(),
            target: target.to_string(),
        });

    /// Change the selection strategy.
    admin fn set_credential_strategy(provider: &str, strategy: &str) =
        set_credential_strategy("Admin.SetCredentialStrategy", SetCredentialStrategyRequest {
            provider: provider.to_string(),
            strategy: strategy.to_string(),
        });

    /// Clear cooled credentials. `target` = `None` clears every cooldown in
    /// the pool; `Some` clears exactly that entry (index / label / id prefix)
    /// and leaves its siblings alone. Returns the count cleared (does not
    /// touch removed entries).
    admin fn reset_credentials(provider: &str, target: Option<&str>) -> u64 =
        reset_credentials("Admin.ResetCredentials", ResetCredentialsRequest {
            provider: provider.to_string(),
            target: target.unwrap_or("").to_string(),
        }).cleared;

    /// Move a credential to a 1-based position in the pool's priority order.
    /// Returns the active strategy plus the live entries in their new order.
    admin fn set_credential_priority(provider: &str, target: &str, position: u32) -> SetCredentialPriorityResponse =
        set_credential_priority("Admin.SetCredentialPriority", SetCredentialPriorityRequest {
            provider: provider.to_string(),
            target: target.to_string(),
            position,
        });

    /// Pair an OAuth credential. Runs the discoverer for `kind` against the
    /// daemon's home directory and seeds whatever it finds. Returns one entry
    /// per detected account (empty if the on-disk store is missing).
    admin fn pair_credential(kind: &str) -> Vec<CredentialEntry> =
        pair_credential("Admin.PairCredential", protocols::admin::PairCredentialRequest {
            kind: kind.to_string(),
        }).entries;
}

/// The session a terminal command was given.
pub struct CliSession {
    pub id: String,
    pub last_event_seq: u64,
    /// The folder the session works in, when it is not the one the command
    /// asked for. A conversation that is still open in the daemon keeps the
    /// folder it has, and a daemon that cannot use the command's folder
    /// (another machine's path over a forwarded socket) falls back to its
    /// default.
    pub works_elsewhere: Option<std::path::PathBuf>,
}

impl CliSession {
    /// What to tell the person at the terminal when the session does not
    /// work in the folder they are in.
    pub fn elsewhere_notice(&self) -> Option<String> {
        let dir = self.works_elsewhere.as_ref()?;
        Some(format!(
            "Working in {}, not in the folder borg was started in.",
            dir.display()
        ))
    }
}

/// The folder the daemon `reported` for a session, when it is not the one
/// the command `asked` for. A daemon that reports none predates the field,
/// and is taken at the command's word.
fn works_elsewhere(reported: &str, asked: Option<&std::path::Path>) -> Option<std::path::PathBuf> {
    if reported.is_empty() {
        return None;
    }
    let resolved = |dir: &std::path::Path| dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    let reported = std::path::PathBuf::from(reported);
    let same = asked.is_some_and(|asked| resolved(asked) == resolved(&reported));
    (!same).then_some(reported)
}

/// The `Session.Open` request of a terminal command: confined to `worktree`
/// when there is one, else working in `here` (the directory the command was
/// run from) with no confinement.
fn cli_open_request(
    resume_id: Option<&str>,
    worktree: Option<&std::path::Path>,
    here: Option<&std::path::Path>,
) -> OpenRequest {
    let text = |dir: Option<&std::path::Path>| {
        dir.map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    OpenRequest {
        resume_id: resume_id.unwrap_or_default().to_string(),
        workspace_cwd: text(worktree),
        workspace_root: String::new(),
        enforce_workspace_root: false,
        working_dir: match worktree {
            Some(_) => String::new(),
            None => text(here),
        },
    }
}

#[cfg(test)]
mod cli_open_request_tests {
    use super::{cli_open_request, works_elsewhere, CliSession};
    use std::path::Path;

    /// A terminal session works where the command was run; `--worktree`
    /// replaces that with a confined workspace and never sends both.
    #[test]
    fn a_terminal_session_works_where_it_was_run_unless_it_has_a_worktree() {
        let here = Path::new("/home/u/project");
        let tree = Path::new("/home/u/.borg-worktrees/fix");

        let plain = cli_open_request(Some("s1"), None, Some(here));
        assert_eq!(plain.resume_id, "s1");
        assert_eq!(plain.working_dir, "/home/u/project");
        assert_eq!(plain.workspace_cwd, "");

        let confined = cli_open_request(None, Some(tree), Some(here));
        assert_eq!(confined.workspace_cwd, "/home/u/.borg-worktrees/fix");
        assert_eq!(confined.working_dir, "");
        assert_eq!(confined.resume_id, "");

        let nowhere = cli_open_request(None, None, None);
        assert_eq!(nowhere.working_dir, "");
        assert_eq!(nowhere.workspace_cwd, "");
    }

    /// The daemon says where the session works. The person is told only
    /// when that is not where they are: a conversation still open elsewhere,
    /// or a folder the daemon cannot use.
    #[cfg(unix)]
    #[test]
    fn a_session_that_works_somewhere_else_is_reported() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path().canonicalize().expect("canonicalize");
        let here = base.join("here");
        let other = base.join("other");
        std::fs::create_dir_all(&here).expect("mkdir");
        std::fs::create_dir_all(&other).expect("mkdir");
        std::os::unix::fs::symlink(&here, base.join("link")).expect("symlink");
        let text = |dir: &Path| dir.to_string_lossy().into_owned();

        assert_eq!(works_elsewhere(&text(&here), Some(&here)), None);
        // One folder under two names is one folder.
        assert_eq!(
            works_elsewhere(&text(&here), Some(&base.join("link"))),
            None
        );
        // A daemon that does not say is taken at the command's word.
        assert_eq!(works_elsewhere("", Some(&here)), None);
        assert_eq!(
            works_elsewhere(&text(&other), Some(&here)),
            Some(other.clone())
        );
        assert_eq!(works_elsewhere(&text(&other), None), Some(other.clone()));

        let session = |works_elsewhere| CliSession {
            id: "s".to_string(),
            last_event_seq: 0,
            works_elsewhere,
        };
        assert_eq!(session(None).elsewhere_notice(), None);
        assert_eq!(
            session(Some(other.clone())).elsewhere_notice(),
            Some(format!(
                "Working in {}, not in the folder borg was started in.",
                other.display()
            ))
        );
    }
}

#[cfg(test)]
mod live_session_tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use borgd::grpc::session::{SessionFactory, SessionSvc};
    use borgd::session::backend::{InlineImage, SessionBackend, SessionStateSnapshot};
    use borgd::session::{SessionHost, SessionRegistry};
    use protocols::session::session_server::SessionServer;
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    use super::DaemonClient;

    /// A host showing a conversation other than its own id — as after
    /// `/new` or `/resume`, where the host stays and the conversation moves.
    /// `title_len` sizes the snapshot's title so a `GetState` reply can be
    /// made larger than tonic's default 4 MiB decode limit.
    struct Host {
        title_len: usize,
    }
    #[async_trait]
    impl SessionBackend for Host {
        async fn run_turn(
            &self,
            _text: String,
            _images: Vec<InlineImage>,
            _event_tx: mpsc::Sender<cortex::agent::AgentEvent>,
            _cancel: CancellationToken,
            _bridge: Option<Arc<dyn cortex::execution_context::TextFileBridge>>,
        ) {
        }
        fn session_id(&self) -> &str {
            "host-1"
        }
        fn snapshot_state(&self) -> anyhow::Result<SessionStateSnapshot> {
            Ok(SessionStateSnapshot {
                agent_session_id: "conv-2".into(),
                title: "t".repeat(self.title_len),
                message_count: 0,
                user_message_count: 0,
                token_estimate: 0,
                llm_provider: String::new(),
                llm_model: String::new(),
                collab_mode: String::new(),
            })
        }
    }

    struct NoOpen;
    impl SessionFactory for NoOpen {
        fn open<'a>(
            &'a self,
            _resume_id: Option<&'a str>,
            _ctx: Option<cortex::execution_context::ExecutionContext>,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = anyhow::Result<SessionHost>> + Send + 'a>,
        > {
            Box::pin(async { anyhow::bail!("not used") })
        }
    }

    /// Serve the real `Session` service over an in-process duplex pipe and
    /// return a connected channel. One connection per server.
    async fn serve_session(title_len: usize) -> tonic::transport::Channel {
        let registry = SessionRegistry::new();
        registry.insert(SessionHost::new(Arc::new(Host { title_len })));
        let svc = SessionSvc::new(registry, Arc::new(NoOpen));
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(SessionServer::new(svc))
                .serve_with_incoming(tokio_stream::once(Ok::<_, std::io::Error>(server_io))),
        );
        let mut client_io = Some(client_io);
        tonic::transport::Endpoint::from_static("http://in-process")
            .connect_with_connector(tower::service_fn(move |_| {
                let io = client_io.take();
                async move {
                    io.map(hyper_util::rt::TokioIo::new)
                        .ok_or_else(|| std::io::Error::other("one connection only"))
                }
            }))
            .await
            .unwrap()
    }

    /// `/goal`, `/heartbeat` and `/handoff` used to send an empty session
    /// id, and the daemon then picked the most recently updated session —
    /// another window's conversation, or a `borg ask` run's.
    #[tokio::test]
    async fn live_session_id_names_the_hosts_current_conversation() {
        let mut c = DaemonClient::from_channel(serve_session(0).await);

        assert_eq!(c.live_session_id("host-1").await, "conv-2");
        // Unknown host or no host: empty, so the daemon's own fallback applies.
        assert_eq!(c.live_session_id("no-such-host").await, "");
        assert_eq!(c.live_session_id("").await, "");
    }

    /// A long conversation's `GetSession`, an export, `borg sessions show`
    /// and the ACP session load all come back as one unary reply. With
    /// tonic's 4 MiB default the daemon's answer was refused on the client
    /// as RESOURCE_EXHAUSTED once ~100 large tool results had accumulated.
    #[tokio::test]
    async fn client_decodes_a_reply_larger_than_tonics_default_limit() {
        // Over the 4 MiB default, under our ceiling.
        let title_len = 5 * 1024 * 1024;
        assert!(title_len < super::MAX_REPLY_BYTES);

        let mut c = DaemonClient::from_channel(serve_session(title_len).await);
        let state = c
            .get_state("host-1")
            .await
            .expect("a 5 MiB reply must decode through DaemonClient");
        assert_eq!(state.title.len(), title_len);

        // Negative control: the same reply through a client left at tonic's
        // default is refused — which is what proves the limit above is what
        // makes the first call succeed.
        let mut bare =
            protocols::session::session_client::SessionClient::new(serve_session(title_len).await);
        let err = bare
            .get_state(protocols::session::SessionStateRequest {
                session_id: "host-1".into(),
            })
            .await
            .expect_err("tonic's default limit must refuse a 5 MiB reply");
        assert_eq!(err.code(), tonic::Code::OutOfRange, "{err}");
    }
}

#[cfg(test)]
mod rpc_err_tests {
    use super::rpc_err;

    #[test]
    fn preserves_daemon_message_for_user_visibility() {
        // The bug we're guarding against: `.context("Admin.SetGoal{Replace}
        // failed")?` chained the tonic Status inside anyhow but only the
        // outer label rendered in the TUI footer. Users saw the opaque
        // "Admin.SetGoal{Replace} failed" instead of the actual reason.
        // `rpc_err` is the single error path for every `rpc_wrappers!` row,
        // so this guarantee holds for all generated wrappers.
        let status =
            tonic::Status::failed_precondition("set_goal: no active session — start a turn first");
        let err = rpc_err("Admin.SetGoal{Replace}", status);
        let display = format!("{err}");
        assert!(
            display.contains("Admin.SetGoal{Replace}"),
            "must keep the operation label, got: {display}"
        );
        assert!(
            display.contains("no active session"),
            "must include the daemon's specific message, got: {display}"
        );
        assert!(
            display.contains("FailedPrecondition"),
            "must include the gRPC code so callers can distinguish \
             transient vs terminal failures, got: {display}"
        );
    }

    #[test]
    fn includes_code_when_message_empty() {
        let status = tonic::Status::new(tonic::Code::Unavailable, "");
        let err = rpc_err("Admin.GetGoal", status);
        let display = format!("{err}");
        assert!(display.contains("Admin.GetGoal"));
        assert!(
            display.contains("Unavailable"),
            "must include the code, got: {display}"
        );
    }

    /// Guard: every `rpc_wrappers!` arm must route errors through `rpc_err`
    /// — no arm may quietly reintroduce `.context(…)`, which drops the
    /// daemon's Status message and gRPC code from the user-visible Display.
    /// Source-grep is the only way to express this invariant (macro arms
    /// have no type-level surface); scoped to the macro definition only.
    #[test]
    fn all_generated_wrappers_use_rpc_err() {
        let src = include_str!("mod.rs");
        let macro_body = src
            .split("macro_rules! rpc_wrappers")
            .nth(1)
            .and_then(|rest| rest.split("impl DaemonClient").next())
            .expect("rpc_wrappers! macro definition present in mod.rs");
        assert!(
            !macro_body.contains(".context("),
            "rpc_wrappers! arms must not use .context() — it hides the \
             daemon's Status message and code; route through rpc_err instead"
        );
        assert_eq!(
            macro_body.matches("rpc_err(").count(),
            2,
            "both rpc_wrappers! arms (reply + unit) must map errors \
             through rpc_err"
        );
    }
}
