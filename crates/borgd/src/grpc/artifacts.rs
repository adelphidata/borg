//! `Artifacts` gRPC service: every surface lists, reads and removes
//! artifacts through here. Making and changing one is the agent's work, done
//! with its `artifact` tool.
//!
//! Thin by design: each RPC opens the database, calls `cortex::artifacts`,
//! and maps the result to the wire.

use cortex::artifacts::{self, store};
use cortex::config::Config;
use cortex::db::{ArtifactRow, Database};
use protocols::artifacts::artifacts_server::Artifacts;
use protocols::artifacts::{
    Artifact, ArtifactContent, ArtifactContentRequest, ArtifactId, ArtifactList, ArtifactSummary,
    ArtifactVersion, DecisionCatalog, DecisionProvider, Empty, ListArtifactsRequest,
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
}
