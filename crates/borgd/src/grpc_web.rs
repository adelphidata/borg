//! The browser-facing subset of the daemon's gRPC services.
//!
//! `gateway::webui` mounts this router at `/grpc` and gates it on a client
//! token. The services are the same structs already serving the unix socket and
//! the mTLS TCP port — cloning them costs nothing and keeps one implementation
//! behind all three transports.

use axum::Router;
use tonic::service::Routes;
use tonic_web::GrpcWebLayer;
use tower::Layer as _;

use crate::grpc::Services;

/// Wraps the UI-reachable services for gRPC-Web and returns them as an axum
/// router.
///
/// Two services are deliberately left off, so this is a subset of the UDS/TCP
/// routers rather than a violation of their "register everywhere" invariant:
///
/// * `Capability` is a bidirectional stream. gRPC-Web cannot carry one, and it
///   is an agent-to-agent channel rather than a UI surface.
/// * `Pki` bootstraps device pairing before a client has credentials. A browser
///   reaching this mount has already presented a token, so pairing over it
///   would be circular — pairing stays on the socket transports.
///
/// A hosted Borg (`hosted`) also refuses every method not in [`HOSTED_ALLOWED`].
pub fn build_grpc_web_router(services: &Services, hosted: bool) -> Router {
    // Wrapping each service (rather than layering the finished router) keeps
    // `NamedService` intact, which is what `Routes` uses to build the paths.
    let web = GrpcWebLayer::new();

    let router = Routes::new(web.layer(services.status.clone()))
        .add_service(web.layer(services.admin.clone()))
        .add_service(web.layer(services.session.clone()))
        .add_service(web.layer(services.telemetry.clone()))
        .add_service(web.layer(services.voice.clone()))
        .add_service(web.layer(services.meetings.clone()))
        .add_service(web.layer(services.artifacts.clone()))
        .into_axum_router();
    if hosted {
        router.layer(axum::middleware::from_fn(hosted_method_gate))
    } else {
        router
    }
}

/// The methods a hosted Borg's owner may call from the browser: using the
/// agent, its sessions, memory, skills, schedules and goals, and changing the
/// settings the organization left open. Everything else is refused, and
/// [`HOSTED_REFUSED`] names on purpose what the browser surface carries but a
/// hosted Borg must not: a shell, the host's files, its own shutdown,
/// credentials and keys, MCP servers, plugins, pairing, webhooks, client
/// tokens, tunnels, device handoff, the local browser and recording.
///
/// A method in neither list is refused too, and a test fails until it is
/// placed in one: a new RPC is never reachable on a hosted Borg by default.
pub const HOSTED_ALLOWED: &[&str] = &[
    "borg.admin.v1.Admin/Poke",
    "borg.admin.v1.Admin/TriggerHeartbeat",
    "borg.admin.v1.Admin/Heal",
    "borg.admin.v1.Admin/Dream",
    "borg.admin.v1.Admin/GetSettings",
    "borg.admin.v1.Admin/SetSetting",
    "borg.admin.v1.Admin/UnsetSetting",
    "borg.admin.v1.Admin/GetAgentImage",
    "borg.admin.v1.Admin/SetAgentImage",
    "borg.admin.v1.Admin/ClearAgentImage",
    "borg.admin.v1.Admin/ListSessions",
    "borg.admin.v1.Admin/GetSession",
    "borg.admin.v1.Admin/SetSessionArchived",
    "borg.admin.v1.Admin/SetSessionPinned",
    "borg.admin.v1.Admin/SetSessionTitle",
    "borg.admin.v1.Admin/SubscribeSessionActivity",
    "borg.admin.v1.Admin/ListScheduledTasks",
    "borg.admin.v1.Admin/CreateScheduledTask",
    "borg.admin.v1.Admin/UpdateScheduledTask",
    "borg.admin.v1.Admin/DeleteScheduledTask",
    "borg.admin.v1.Admin/PauseScheduledTask",
    "borg.admin.v1.Admin/ResumeScheduledTask",
    "borg.admin.v1.Admin/RunScheduledTaskNow",
    "borg.admin.v1.Admin/GetScheduledTaskRuns",
    "borg.admin.v1.Admin/GetScheduledTaskDetail",
    "borg.admin.v1.Admin/ExportSession",
    "borg.admin.v1.Admin/GetAmbientStatus",
    "borg.admin.v1.Admin/GetPersistentWarnings",
    "borg.admin.v1.Admin/ListSkills",
    "borg.admin.v1.Admin/ListSkillCatalog",
    "borg.admin.v1.Admin/GetSkill",
    "borg.admin.v1.Admin/PutSkill",
    "borg.admin.v1.Admin/DeleteSkill",
    "borg.admin.v1.Admin/SetSkillEnabled",
    "borg.admin.v1.Admin/SetSkillPinned",
    "borg.admin.v1.Admin/SetSkillSecret",
    "borg.admin.v1.Admin/ListMcpServers",
    // Read-only, and empty with channels off; the Connections page lists them.
    "borg.admin.v1.Admin/ListPairingRequests",
    "borg.admin.v1.Admin/ListApprovedSenders",
    "borg.admin.v1.Admin/GetDaemonStatus",
    "borg.admin.v1.Admin/SubscribeHeartbeatEvents",
    "borg.admin.v1.Admin/LogActivity",
    "borg.admin.v1.Admin/GetActivityLogText",
    "borg.admin.v1.Admin/GetOnboardingState",
    "borg.admin.v1.Admin/SetOnboardingComplete",
    "borg.admin.v1.Admin/GetSetupStatus",
    "borg.admin.v1.Admin/GetMonthlyTokenTotal",
    "borg.admin.v1.Admin/GetMonthlyTotalCost",
    "borg.admin.v1.Admin/ListApiCalls",
    "borg.admin.v1.Admin/DoctorSquelchSet",
    "borg.admin.v1.Admin/DoctorSquelchClear",
    "borg.admin.v1.Admin/GetGoal",
    "borg.admin.v1.Admin/SetGoal",
    "borg.admin.v1.Admin/ClearGoal",
    "borg.admin.v1.Admin/PauseGoalOnInterrupt",
    "borg.admin.v1.Admin/SubscribeGoalEvents",
    "borg.admin.v1.Admin/MutateGoalGates",
    "borg.admin.v1.Admin/MutateSessionHeartbeat",
    // One model call over the conversation so far, with no tools.
    "borg.admin.v1.Admin/AskAside",
    "borg.admin.v1.Admin/GetSubprocesses",
    "borg.admin.v1.Admin/SetSubprocessPinned",
    "borg.admin.v1.Admin/Reload",
    "borg.admin.v1.Admin/ListAgents",
    "borg.admin.v1.Admin/KillAgent",
    "borg.admin.v1.Admin/KillAgentSubtree",
    "borg.admin.v1.Admin/PauseAgent",
    "borg.admin.v1.Admin/ResumeAgent",
    "borg.admin.v1.Admin/SubscribeAgentTreeEvents",
    "borg.admin.v1.Admin/ListAgentSnapshots",
    "borg.admin.v1.Admin/GetAgentSnapshot",
    "borg.admin.v1.Admin/ListSubscriptionPresets",
    "borg.admin.v1.Admin/ListSubscriptions",
    "borg.admin.v1.Admin/GetSubscription",
    "borg.admin.v1.Admin/ListSubscriptionEvents",
    "borg.admin.v1.Admin/SubscribeSubscriptionActivity",
    "borg.session.v1.Session/Open",
    "borg.session.v1.Session/Send",
    "borg.session.v1.Session/Stream",
    "borg.session.v1.Session/Cancel",
    "borg.session.v1.Session/Close",
    "borg.session.v1.Session/RespondToPrompt",
    "borg.session.v1.Session/GetState",
    "borg.session.v1.Session/GetContextBreakdown",
    "borg.session.v1.Session/Compact",
    "borg.session.v1.Session/ClearHistory",
    "borg.session.v1.Session/Undo",
    "borg.session.v1.Session/Rollback",
    "borg.session.v1.Session/RewindToNthUserMessage",
    "borg.session.v1.Session/AutoSave",
    "borg.session.v1.Session/NewSession",
    "borg.session.v1.Session/LoadSession",
    "borg.session.v1.Session/Fork",
    "borg.session.v1.Session/Steer",
    "borg.session.v1.Session/AppendAssistantMessage",
    "borg.status.v1.Status/GetVitals",
    "borg.status.v1.Status/GetPosture",
    "borg.status.v1.Status/GetBudget",
    "borg.status.v1.Status/GetHeartbeat",
    "borg.status.v1.Status/GetEvolution",
    "borg.status.v1.Status/GetBondState",
    "borg.status.v1.Status/GetBondEventsSince",
    "borg.status.v1.Status/GetEvolutionEventsSince",
    "borg.status.v1.Status/GetVitalsEventsSince",
    "borg.status.v1.Status/GetXp",
    "borg.status.v1.Status/GetStatusOverviewText",
    "borg.status.v1.Status/GetEvolutionText",
    "borg.status.v1.Status/GetXpText",
    "borg.status.v1.Status/GetArchetypeScoresText",
    "borg.status.v1.Status/GetEvolutionHistoryText",
    "borg.status.v1.Status/GetUsageText",
    "borg.telemetry.v1.Telemetry/StreamCostEvents",
    "borg.voice.v1.Voice/GetVoiceCatalog",
    "borg.voice.v1.Voice/Transcribe",
    "borg.voice.v1.Voice/Synthesize",
    "borg.meetings.v1.Meetings/GetMeetingsStatus",
    "borg.meetings.v1.Meetings/ListMeetings",
    "borg.meetings.v1.Meetings/GetMeeting",
    "borg.meetings.v1.Meetings/UpdateNotes",
    "borg.meetings.v1.Meetings/StopMeeting",
    "borg.meetings.v1.Meetings/DeleteMeeting",
    "borg.meetings.v1.Meetings/MarkMeetingRead",
    "borg.meetings.v1.Meetings/ListUpcomingEvents",
    "borg.meetings.v1.Meetings/SubscribeMeetingEvents",
    "borg.artifacts.v1.Artifacts/ListArtifacts",
    "borg.artifacts.v1.Artifacts/GetArtifact",
    "borg.artifacts.v1.Artifacts/GetArtifactContent",
    "borg.artifacts.v1.Artifacts/DeleteArtifact",
    "borg.artifacts.v1.Artifacts/GetDecisionCatalog",
    // Says that a hosted Borg makes no links, so the apps offer none.
    "borg.artifacts.v1.Artifacts/GetShareReach",
    "borg.artifacts.v1.Artifacts/ExportArtifact",
    // A file leaves a hosted Borg too, and the owner is warned before it
    // does.
    "borg.artifacts.v1.Artifacts/CheckShare",
];

/// Methods the browser surface carries that a hosted Borg refuses. Listed so
/// that every method is a decision, not an omission.
pub const HOSTED_REFUSED: &[&str] = &[
    // A hosted Borg serves no share links: who may open what is its
    // front's question.
    "borg.artifacts.v1.Artifacts/CreateShare",
    "borg.artifacts.v1.Artifacts/ListShares",
    "borg.artifacts.v1.Artifacts/RevokeShare",
    "borg.admin.v1.Admin/Shutdown",
    "borg.admin.v1.Admin/InstallSkillTool",
    "borg.admin.v1.Admin/PutMcpServer",
    "borg.admin.v1.Admin/RemoveMcpServer",
    "borg.admin.v1.Admin/TestMcpServer",
    "borg.admin.v1.Admin/ApprovePairing",
    "borg.admin.v1.Admin/RevokeApprovedSender",
    "borg.admin.v1.Admin/SendApprovalGreeting",
    "borg.admin.v1.Admin/PluginInstall",
    "borg.admin.v1.Admin/GetApiKey",
    "borg.admin.v1.Admin/SetApiKey",
    "borg.admin.v1.Admin/UnsetApiKey",
    "borg.admin.v1.Admin/ListApiKeys",
    "borg.admin.v1.Admin/AddProvider",
    "borg.admin.v1.Admin/RemoveProvider",
    "borg.admin.v1.Admin/CreateWebhook",
    "borg.admin.v1.Admin/RevokeWebhook",
    "borg.admin.v1.Admin/IssueClientToken",
    "borg.admin.v1.Admin/RevokeClientToken",
    "borg.admin.v1.Admin/ListCredentials",
    "borg.admin.v1.Admin/AddCredential",
    "borg.admin.v1.Admin/RemoveCredential",
    "borg.admin.v1.Admin/ResetCredentials",
    "borg.admin.v1.Admin/SetCredentialStrategy",
    "borg.admin.v1.Admin/SetCredentialPriority",
    "borg.admin.v1.Admin/PairCredential",
    "borg.admin.v1.Admin/TunnelStart",
    "borg.admin.v1.Admin/TunnelStop",
    "borg.admin.v1.Admin/TunnelStatus",
    "borg.admin.v1.Admin/RequestHandoff",
    "borg.admin.v1.Admin/ClaimHandoff",
    "borg.admin.v1.Admin/CompleteHandoff",
    "borg.admin.v1.Admin/FailHandoff",
    "borg.admin.v1.Admin/GetHandoffStatus",
    "borg.admin.v1.Admin/BrowserManage",
    "borg.admin.v1.Admin/CreateSubscription",
    "borg.admin.v1.Admin/UpdateSubscription",
    "borg.admin.v1.Admin/DeleteSubscription",
    "borg.admin.v1.Admin/SetSubscriptionStatus",
    "borg.admin.v1.Admin/RevealSubscriptionKey",
    "borg.admin.v1.Admin/RotateSubscriptionKey",
    "borg.admin.v1.Admin/TestSubscription",
    "borg.session.v1.Session/AcpTurn",
    "borg.session.v1.Session/ExecShell",
    "borg.session.v1.Session/ListPaths",
    "borg.meetings.v1.Meetings/StartMeeting",
    "borg.meetings.v1.Meetings/PushAudio",
    "borg.meetings.v1.Meetings/ResumeMeeting",
    "borg.meetings.v1.Meetings/ConnectCalendar",
    "borg.meetings.v1.Meetings/DisconnectCalendar",
];

/// Refuse a gRPC-Web call to a method a hosted Borg does not offer, as
/// gRPC `PERMISSION_DENIED` in a trailers-only response.
async fn hosted_method_gate(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let method = request.uri().path().trim_start_matches('/');
    if HOSTED_ALLOWED.contains(&method) {
        return next.run(request).await;
    }
    tracing::info!(method, "hosted: refused a browser call");
    use axum::response::IntoResponse as _;
    (
        axum::http::StatusCode::OK,
        [
            ("content-type", "application/grpc-web+proto"),
            ("grpc-status", "7"),
            (
                "grpc-message",
                "not available on a Borg your organization runs for you",
            ),
        ],
    )
        .into_response()
}

#[cfg(test)]
mod hosted_tests {
    use super::{HOSTED_ALLOWED, HOSTED_REFUSED};

    /// Every method of every service on this mount, from the protos.
    fn web_methods() -> Vec<String> {
        let protos = [
            include_str!("../../protocols/proto/admin.proto"),
            include_str!("../../protocols/proto/session.proto"),
            include_str!("../../protocols/proto/status.proto"),
            include_str!("../../protocols/proto/telemetry.proto"),
            include_str!("../../protocols/proto/voice.proto"),
            include_str!("../../protocols/proto/meetings.proto"),
            include_str!("../../protocols/proto/artifacts.proto"),
        ];
        let mut out = Vec::new();
        for proto in protos {
            let mut package = "";
            let mut service = "";
            for line in proto.lines().map(str::trim) {
                if let Some(rest) = line.strip_prefix("package ") {
                    package = rest.trim_end_matches(';').trim();
                } else if let Some(rest) = line.strip_prefix("service ") {
                    service = rest.split_whitespace().next().unwrap_or_default();
                } else if let Some(rest) = line.strip_prefix("rpc ") {
                    let method = rest.split('(').next().unwrap_or_default().trim();
                    out.push(format!("{package}.{service}/{method}"));
                }
            }
        }
        out
    }

    /// A new RPC must be placed in one list before it can ship: unclassified,
    /// it would be refused on a hosted Borg, which is safe but would break
    /// the web UI unnoticed.
    #[test]
    fn every_browser_method_is_either_allowed_or_refused_on_a_hosted_borg() {
        let methods = web_methods();
        assert!(methods.len() > 150, "parsed only {} methods", methods.len());
        for method in &methods {
            let allowed = HOSTED_ALLOWED.contains(&method.as_str());
            let refused = HOSTED_REFUSED.contains(&method.as_str());
            assert!(
                allowed ^ refused,
                "{method}: allowed={allowed} refused={refused}"
            );
        }
        for listed in HOSTED_ALLOWED.iter().chain(HOSTED_REFUSED) {
            assert!(
                methods.iter().any(|m| m == listed),
                "{listed} is not a method"
            );
        }
    }

    /// The gate itself, not the lists: a refused method never reaches the
    /// service and answers PERMISSION_DENIED; an allowed one goes through.
    #[tokio::test]
    async fn the_gate_stops_the_shell_and_the_hosts_controls_and_passes_the_rest() {
        use tower::ServiceExt as _;
        let router = axum::Router::new()
            .fallback(|| async { "reached" })
            .layer(axum::middleware::from_fn(super::hosted_method_gate));
        let call = |method: &str| {
            let request = axum::http::Request::post(format!("/{method}"))
                .body(axum::body::Body::empty())
                .unwrap();
            let router = router.clone();
            async move {
                let response = router.oneshot(request).await.unwrap();
                let status = response
                    .headers()
                    .get("grpc-status")
                    .map(|v| v.to_str().unwrap().to_owned());
                let body = axum::body::to_bytes(response.into_body(), 1024)
                    .await
                    .unwrap();
                (status, body)
            }
        };
        for method in [
            "borg.session.v1.Session/ExecShell",
            "borg.session.v1.Session/ListPaths",
            "borg.admin.v1.Admin/Shutdown",
            "borg.admin.v1.Admin/PutMcpServer",
            "borg.admin.v1.Admin/IssueClientToken",
            "borg.admin.v1.Admin/GetApiKey",
            "borg.admin.v1.Admin/PluginInstall",
            "borg.admin.v1.Admin/NoSuchMethod",
        ] {
            let (status, body) = call(method).await;
            assert_eq!(status.as_deref(), Some("7"), "{method}");
            assert!(body.is_empty(), "{method} reached the service");
        }
        let allowed = HOSTED_ALLOWED[0];
        let (status, body) = call(allowed).await;
        assert_eq!(status, None, "{allowed}");
        assert_eq!(&body[..], b"reached", "{allowed}");
    }
}
