//! gRPC service implementations.

pub mod admin;
pub mod artifacts;
pub mod capability;
pub mod meetings;
pub mod recordings;
pub mod session;
pub mod status;
pub mod telemetry;
pub mod voice;

use crate::cost_events::CostEventBus;
use crate::goal_bus::GoalEventBus;
use crate::heartbeat::HeartbeatBus;
use crate::heartbeat::HeartbeatTrigger;
use crate::session::{DaemonSessionExecutor, SessionRegistry};
use crate::tunnel_supervisor::TunnelSupervisor;
use protocols::admin::admin_server::AdminServer;
use protocols::artifacts::artifacts_server::ArtifactsServer;
use protocols::capability::capability_server::CapabilityServer;
use protocols::meetings::meetings_server::MeetingsServer;
use protocols::session::session_server::SessionServer;
use protocols::status::status_server::StatusServer;
use protocols::telemetry::telemetry_server::TelemetryServer;
use protocols::voice::voice_server::VoiceServer;
use std::sync::Arc;

/// Bundle of all service servers exposed by borgd.
pub struct Services {
    /// Status read-only RPCs.
    pub status: StatusServer<status::StatusSvc>,
    /// Admin lifecycle + data-access RPCs.
    pub admin: AdminServer<admin::AdminSvc>,
    /// Session interaction (Open/Send/Stream/Cancel/Close/RespondToPrompt).
    pub session: SessionServer<session::SessionSvc>,
    /// Capability bidi-stream for client-offered capabilities.
    pub capability: CapabilityServer<capability::CapabilitySvc>,
    /// Daemon-wide telemetry streams.
    pub telemetry: TelemetryServer<telemetry::TelemetrySvc>,
    /// Voice and phone provider catalog plus transcription.
    pub voice: VoiceServer<voice::VoiceSvc>,
    /// Meeting notes: audio in, transcripts, summaries, the calendar.
    pub meetings: MeetingsServer<meetings::MeetingsSvc>,
    /// Views Borg made for the person: list, read a version, remove.
    pub artifacts: ArtifactsServer<artifacts::ArtifactsSvc>,
}

fn meetings_server(
    handles: crate::meetings::MeetingsHandles,
) -> MeetingsServer<meetings::MeetingsSvc> {
    MeetingsServer::new(meetings::MeetingsSvc::new(handles))
        .max_decoding_message_size(meetings::MAX_CHUNK_BYTES)
}

fn voice_server() -> VoiceServer<voice::VoiceSvc> {
    VoiceServer::new(voice::VoiceSvc).max_decoding_message_size(voice::MAX_RECORDING_BYTES)
}

/// Construct the service bundle. The session factory governs how new
/// sessions get their backend (real Agent in prod, stub in tests).
pub fn build_services(
    registry: SessionRegistry,
    factory: Arc<dyn session::SessionFactory>,
    capability_router: Arc<capability::CapabilityRouter>,
    cost_event_bus: CostEventBus,
) -> Services {
    Services {
        status: StatusServer::new(status::StatusSvc::new()),
        admin: AdminServer::new(admin::AdminSvc::new(registry.clone())),
        session: SessionServer::new(session::SessionSvc::new(registry, factory))
            .max_decoding_message_size(cortex::session_types::MAX_INBOUND_TURN_BYTES),
        capability: CapabilityServer::new(capability::CapabilitySvc::new(capability_router)),
        telemetry: TelemetryServer::new(telemetry::TelemetrySvc::new(cost_event_bus)),
        voice: voice_server(),
        meetings: meetings_server(crate::meetings::MeetingsHandles::detached()),
        artifacts: ArtifactsServer::new(artifacts::ArtifactsSvc),
    }
}

/// Extras the daemon binary wires into the Admin service. All optional for
/// tests; production sets all four.
pub struct AdminExtras {
    /// Bus that `Admin.SubscribeHeartbeatEvents` reads from.
    pub heartbeat_bus: Option<HeartbeatBus>,
    /// Executor used by `Admin.SendApprovalGreeting`.
    pub executor: Option<Arc<DaemonSessionExecutor>>,
    /// Channel Admin RPCs signal to trigger an immediate heartbeat.
    pub heartbeat_trigger_tx: Option<tokio::sync::mpsc::Sender<HeartbeatTrigger>>,
    /// Broadcaster `Admin.Shutdown` fires.
    pub shutdown_tx: Option<tokio::sync::broadcast::Sender<()>>,
    /// Config watcher notifier for immediate post-setting reloads.
    pub config_notify_tx: Option<tokio::sync::mpsc::Sender<cortex::config::Config>>,
    /// Daemon-wide subprocess registry — Admin RPCs (`GetSubprocesses`,
    /// `SetSubprocessPinned`) and `Admin.Heal` use this when set.
    pub process_registry: Option<cortex::process_registry::ProcessRegistry>,
    /// Bus that `Admin.SubscribeGoalEvents` reads from and the goal RPC
    /// handlers publish into. Production wires this through the
    /// orchestrator so the agent loop and the RPC handlers share one bus.
    pub goal_bus: Option<GoalEventBus>,
    /// Daemon-side owner of the optional public-internet tunnel. The
    /// `TunnelStart`/`Stop`/`Status` RPCs are unwired without it.
    pub tunnel_supervisor: Option<TunnelSupervisor>,
    /// Bus that `Admin.SubscribeSubscriptionActivity` reads from; the
    /// subscription dispatcher publishes into it.
    pub subscription_bus: Option<crate::subscriptions::SubscriptionBus>,
    /// The meetings bus and worker queues; detached handles without it.
    pub meetings: Option<crate::meetings::MeetingsHandles>,
}

/// Like [`build_services`] but additionally wires Admin extras (heartbeat
/// bus, approval-greeting executor, heartbeat-trigger + shutdown senders).
pub fn build_services_with_extras(
    registry: SessionRegistry,
    factory: Arc<dyn session::SessionFactory>,
    capability_router: Arc<capability::CapabilityRouter>,
    cost_event_bus: CostEventBus,
    extras: AdminExtras,
) -> Services {
    let mut admin_svc = admin::AdminSvc::new(registry.clone());
    if let Some(bus) = extras.heartbeat_bus {
        admin_svc = admin_svc.with_heartbeat_bus(bus);
    }
    if let Some(executor) = extras.executor {
        admin_svc = admin_svc.with_executor(executor);
    }
    if let Some(tx) = extras.heartbeat_trigger_tx {
        admin_svc = admin_svc.with_heartbeat_trigger_sender(tx);
    }
    if let Some(tx) = extras.shutdown_tx {
        admin_svc = admin_svc.with_shutdown_sender(tx);
    }
    if let Some(tx) = extras.config_notify_tx {
        admin_svc = admin_svc.with_config_notify_sender(tx);
    }
    if let Some(reg) = extras.process_registry {
        admin_svc = admin_svc.with_process_registry(reg);
    }
    if let Some(bus) = extras.goal_bus {
        admin_svc = admin_svc.with_goal_bus(bus);
    }
    if let Some(bus) = extras.subscription_bus {
        admin_svc = admin_svc.with_subscription_bus(bus);
    }
    if let Some(sup) = extras.tunnel_supervisor {
        admin_svc = admin_svc.with_tunnel_supervisor(sup);
    }
    let meetings_handles = extras
        .meetings
        .unwrap_or_else(crate::meetings::MeetingsHandles::detached);
    Services {
        status: StatusServer::new(status::StatusSvc::new()),
        admin: AdminServer::new(admin_svc),
        session: SessionServer::new(
            session::SessionSvc::new(registry, factory).with_emergency_pause_gate(),
        )
        .max_decoding_message_size(cortex::session_types::MAX_INBOUND_TURN_BYTES),
        capability: CapabilityServer::new(capability::CapabilitySvc::new(capability_router)),
        telemetry: TelemetryServer::new(telemetry::TelemetrySvc::new(cost_event_bus)),
        voice: voice_server(),
        meetings: meetings_server(meetings_handles),
        artifacts: ArtifactsServer::new(artifacts::ArtifactsSvc),
    }
}
