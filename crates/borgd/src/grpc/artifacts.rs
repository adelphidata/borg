//! `Artifacts` gRPC service: every surface lists, reads and removes
//! artifacts through here. Making and changing one is the agent's work, done
//! with its `artifact` tool.
//!
//! Thin by design: each RPC opens the database, calls `cortex::artifacts`,
//! and maps the result to the wire.

use cortex::artifacts::share::{self, NewShare};
use cortex::artifacts::{self, checks, requests, store};
use cortex::config::Config;
use cortex::db::{ArtifactRow, ArtifactShareRow, Database};
use protocols::artifacts::artifacts_server::Artifacts;
use protocols::artifacts::{
    Artifact, ArtifactContent, ArtifactContentRequest, ArtifactExport, ArtifactId, ArtifactList,
    ArtifactSummary, ArtifactVersion, CreateShareRequest, DecisionCatalog, DecisionProvider, Empty,
    ListArtifactsRequest, Share, ShareChecks, ShareCreated, ShareFinding, ShareId, ShareList,
    ShareReach,
};
use tonic::{Request, Response, Status as TStatus};

/// Default and ceiling for `ListArtifacts.limit`.
const DEFAULT_PAGE: u32 = 50;
const MAX_PAGE: u32 = 200;

/// The service.
#[derive(Default)]
pub struct ArtifactsSvc;

fn internal(what: &str, e: impl std::fmt::Display) -> TStatus {
    tracing::warn!(error = %e, "artifacts: {what} failed");
    TStatus::internal(format!("could not {what}"))
}

fn not_found() -> TStatus {
    TStatus::not_found("no such artifact")
}

/// The decision models a person can pick, and whether the one the settings
/// name can be asked. Split out of the RPC so a test can give it settings.
pub async fn decision_catalog(config: &Config) -> DecisionCatalog {
    let problem = cortex::decision::problem(config).await;
    DecisionCatalog {
        providers: cortex::decision::providers()
            .map(|row| DecisionProvider {
                id: row.info.id.to_owned(),
                label: row.info.label.to_owned(),
                needs_key: row.info.needs_key(),
                key_url: row.info.key_url.to_owned(),
                default_model: row.info.default_model.to_owned(),
                has_key: row.api_key(config).is_some(),
                key_label: row.info.key_name(),
                key_id: row.key_id.to_owned(),
                needs_base_url: row.needs_base_url,
            })
            .collect(),
        ready: config.decision.enabled() && problem.is_empty(),
        problem,
    }
}

/// Whether links can be made here, and where they would start. Split out of
/// the RPC so a test can give it settings.
///
/// A hosted Borg makes none: it serves no share links, and who may open
/// what is the question of whatever fronts it.
pub fn share_reach(config: &Config, hosted: bool) -> ShareReach {
    let reach = share::reach(config);
    ShareReach {
        links_offered: !hosted,
        enabled: config.artifacts.sharing_enabled && !hosted,
        public: reach.public,
        base_url: reach.base,
        default_expiry_days: i32::try_from(config.artifacts.share_default_expiry_days)
            .unwrap_or(i32::MAX),
        can_export: gateway::webui::viewer().is_some(),
        max_expiry_days: i32::try_from(share::MAX_EXPIRY_DAYS).unwrap_or(i32::MAX),
        requests_offered: !hosted && requests::offered(config),
        requests_possible: !hosted && cortex::decision::set_up(config),
    }
}

fn is_hosted() -> bool {
    matches!(cortex::managed::hosted(), Ok(Some(_)))
}

/// A link for the apps. `opens`: it is not taken back, has not run out, and
/// the version it shows is still kept.
fn to_share(row: &ArtifactShareRow, opens: bool) -> Share {
    Share {
        id: row.id.clone(),
        artifact_id: row.artifact_id.clone(),
        version: row.version.unwrap_or(0),
        created_at: row.created_at,
        expires_at: row.expires_at.unwrap_or(0),
        revoked_at: row.revoked_at.unwrap_or(0),
        last_opened_at: row.last_opened_at.unwrap_or(0),
        open_count: row.open_count,
        live: opens,
        has_password: row.password_hash.is_some(),
        allow_requests: row.allow_requests,
    }
}

async fn settings() -> Result<Config, TStatus> {
    Config::load_from_db()
        .await
        .map_err(|e| internal("read the settings", e))
}

/// One version of an artifact as text, with its kind and the title it had.
async fn version_text(
    db: &Database,
    id: &str,
    version: i64,
) -> Result<(artifacts::Kind, String, String), TStatus> {
    let root = store::dir().map_err(|e| internal("find the artifacts", e))?;
    let wanted = (version > 0).then_some(version);
    let saved = artifacts::saved(db, &root, id, wanted)
        .await
        .map_err(|e| internal("read the artifact", e))?
        .ok_or_else(not_found)?;
    let content = String::from_utf8(saved.content).map_err(|e| internal("read the artifact", e))?;
    Ok((saved.kind, saved.title, content))
}

async fn db() -> Result<Database, TStatus> {
    Database::open()
        .await
        .map_err(|e| internal("open the database", e))
}

/// An id as a caller sent it, when it has the shape of one of ours. Anything
/// else names nothing, and is never looked up.
fn known_shape(id: &str) -> Result<&str, TStatus> {
    let id = id.trim();
    if store::is_id(id) {
        Ok(id)
    } else {
        Err(not_found())
    }
}

fn to_summary(row: &ArtifactRow) -> ArtifactSummary {
    ArtifactSummary {
        id: row.id.clone(),
        session_id: row.session_id.clone(),
        kind: row.kind.clone(),
        title: row.title.clone(),
        version: row.version,
        created_at: row.created_at,
        updated_at: row.updated_at,
    }
}

#[tonic::async_trait]
impl Artifacts for ArtifactsSvc {
    async fn list_artifacts(
        &self,
        req: Request<ListArtifactsRequest>,
    ) -> Result<Response<ArtifactList>, TStatus> {
        let req = req.into_inner();
        let limit = u32::try_from(req.limit)
            .ok()
            .filter(|n| *n > 0)
            .unwrap_or(DEFAULT_PAGE)
            .min(MAX_PAGE);
        let session = Some(req.session_id.trim()).filter(|s| !s.is_empty());
        let rows = db()
            .await?
            .list_artifacts(session, limit)
            .await
            .map_err(|e| internal("list artifacts", e))?;
        Ok(Response::new(ArtifactList {
            artifacts: rows.iter().map(to_summary).collect(),
        }))
    }

    async fn get_artifact(&self, req: Request<ArtifactId>) -> Result<Response<Artifact>, TStatus> {
        let req = req.into_inner();
        let id = known_shape(&req.id)?;
        let db = db().await?;
        let row = db
            .get_artifact(id)
            .await
            .map_err(|e| internal("read the artifact", e))?
            .ok_or_else(not_found)?;
        let versions = db
            .list_artifact_versions(id)
            .await
            .map_err(|e| internal("read the versions", e))?;
        Ok(Response::new(Artifact {
            summary: Some(to_summary(&row)),
            versions: versions
                .into_iter()
                .map(|v| ArtifactVersion {
                    version: v.version,
                    title: v.title,
                    bytes: v.bytes,
                    created_at: v.created_at,
                })
                .collect(),
        }))
    }

    async fn get_artifact_content(
        &self,
        req: Request<ArtifactContentRequest>,
    ) -> Result<Response<ArtifactContent>, TStatus> {
        let req = req.into_inner();
        let id = known_shape(&req.id)?;
        let db = db().await?;
        let root = store::dir().map_err(|e| internal("find the artifacts", e))?;
        let wanted = (req.version > 0).then_some(req.version);
        let (row, version, bytes) = artifacts::content(&db, &root, id, wanted)
            .await
            .map_err(|e| internal("read the artifact", e))?
            .ok_or_else(not_found)?;
        // The title of an old version is the one it was made under.
        let title = if version == row.version {
            row.title
        } else {
            db.list_artifact_versions(id)
                .await
                .map_err(|e| internal("read the versions", e))?
                .into_iter()
                .find(|v| v.version == version)
                .map_or(row.title, |v| v.title)
        };
        let content = String::from_utf8(bytes).map_err(|e| internal("read the artifact", e))?;
        // A page is shown under the policy of the moment, not of the day it
        // was made: a host the owner allows or takes away counts at once.
        let policy = if row.kind == artifacts::Kind::Page.as_str() {
            let config = Config::load_from_db()
                .await
                .map_err(|e| internal("read the settings", e))?;
            artifacts::page::policy(&config.artifacts.page_allowed_hosts)
        } else {
            String::new()
        };
        Ok(Response::new(ArtifactContent {
            id: row.id,
            version,
            kind: row.kind,
            title,
            content,
            policy,
        }))
    }

    async fn delete_artifact(&self, req: Request<ArtifactId>) -> Result<Response<Empty>, TStatus> {
        let req = req.into_inner();
        let id = known_shape(&req.id)?;
        let db = db().await?;
        let root = store::dir().map_err(|e| internal("find the artifacts", e))?;
        if artifacts::delete(&db, &root, id)
            .await
            .map_err(|e| internal("delete the artifact", e))?
        {
            Ok(Response::new(Empty {}))
        } else {
            Err(not_found())
        }
    }

    async fn get_decision_catalog(
        &self,
        _req: Request<Empty>,
    ) -> Result<Response<DecisionCatalog>, TStatus> {
        let config = Config::load_from_db()
            .await
            .map_err(|e| internal("read the settings", e))?;
        Ok(Response::new(decision_catalog(&config).await))
    }

    async fn get_share_reach(&self, _req: Request<Empty>) -> Result<Response<ShareReach>, TStatus> {
        Ok(Response::new(share_reach(&settings().await?, is_hosted())))
    }

    async fn check_share(
        &self,
        req: Request<ArtifactContentRequest>,
    ) -> Result<Response<ShareChecks>, TStatus> {
        let req = req.into_inner();
        let id = known_shape(&req.id)?;
        let db = db().await?;
        let (kind, title, content) = version_text(&db, id, req.version).await?;
        let config = settings().await?;
        let findings = checks::before_sharing(&db, &config, kind, &title, &content)
            .await
            .into_iter()
            .map(|finding| ShareFinding {
                kind: finding.kind.to_owned(),
                text: finding.text,
            })
            .collect();
        Ok(Response::new(ShareChecks { findings }))
    }

    async fn create_share(
        &self,
        req: Request<CreateShareRequest>,
    ) -> Result<Response<ShareCreated>, TStatus> {
        let req = req.into_inner();
        let id = known_shape(&req.artifact_id)?;
        let config = settings().await?;
        if !share_reach(&config, is_hosted()).enabled {
            return Err(TStatus::failed_precondition(
                "Sharing by link is off. Turn it on in Settings, under Views.",
            ));
        }
        if req.version < 0 || req.expires_in_days < 0 {
            return Err(TStatus::invalid_argument(
                "a version and a number of days cannot be less than zero",
            ));
        }
        let new = NewShare {
            version: (req.version > 0).then_some(req.version),
            expires_in_days: u32::try_from(req.expires_in_days)
                .ok()
                .filter(|days| *days > 0),
            password: Some(req.password).filter(|password| !password.is_empty()),
            allow_requests: req.allow_requests,
        };
        let db = db().await?;
        let root = store::dir().map_err(|e| internal("find the artifacts", e))?;
        let now = chrono::Utc::now().timestamp();
        let made = share::create(&db, &root, id, &new, now)
            .await
            .map_err(|e| internal("make the link", e))?
            .map_err(|refused| match refused {
                share::Refused::NoArtifact | share::Refused::NoVersion => {
                    TStatus::not_found(refused.to_string())
                }
                share::Refused::TooLong | share::Refused::PasswordTooLong => {
                    TStatus::invalid_argument(refused.to_string())
                }
                share::Refused::TooMany => TStatus::resource_exhausted(refused.to_string()),
            })?;
        Ok(Response::new(ShareCreated {
            url: share::link(&share::reach(&config), &made.token),
            // It was made a moment ago for a version that is kept.
            share: Some(to_share(&made.share, true)),
        }))
    }

    async fn list_shares(&self, req: Request<ArtifactId>) -> Result<Response<ShareList>, TStatus> {
        let req = req.into_inner();
        let id = known_shape(&req.id)?;
        let now = chrono::Utc::now().timestamp();
        let links = share::listed(&db().await?, id, now)
            .await
            .map_err(|e| internal("list the links", e))?;
        Ok(Response::new(ShareList {
            shares: links
                .iter()
                .map(|link| to_share(&link.share, link.opens))
                .collect(),
        }))
    }

    async fn revoke_share(&self, req: Request<ShareId>) -> Result<Response<Empty>, TStatus> {
        let req = req.into_inner();
        // A link's id has the shape of an artifact's.
        let id = known_shape(&req.id).map_err(|_| TStatus::not_found("no such link"))?;
        let now = chrono::Utc::now().timestamp();
        // Taking back a link that is already taken back is done: the person
        // asked for a link that opens nothing, and it opens nothing.
        db().await?
            .revoke_artifact_share(id, now)
            .await
            .map_err(|e| internal("take the link back", e))?;
        Ok(Response::new(Empty {}))
    }

    async fn export_artifact(
        &self,
        req: Request<ArtifactContentRequest>,
    ) -> Result<Response<ArtifactExport>, TStatus> {
        let req = req.into_inner();
        let id = known_shape(&req.id)?;
        let db = db().await?;
        let (kind, title, content) = version_text(&db, id, req.version).await?;
        let config = settings().await?;
        let file = gateway::artifacts::export(
            kind,
            &title,
            &content,
            &config.artifacts.page_allowed_hosts,
        )
        .ok_or_else(|| {
            TStatus::failed_precondition(
                "This build of Borg has no web app in it, so it cannot write a file.",
            )
        })?;
        Ok(Response::new(ArtifactExport {
            file_name: artifacts::document::file_name(&title),
            html: file.html,
        }))
    }
}
