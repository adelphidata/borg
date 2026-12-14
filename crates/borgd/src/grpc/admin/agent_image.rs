//! `Admin.GetAgentImage` / `SetAgentImage` / `ClearAgentImage` — the picture
//! the apps show beside the agent's name. The checks and the storage are
//! `cortex::agent_image`; this is the RPC edge.

use super::*;
use protocols::admin::{AgentImage, AgentImageUpload};

/// The image counts as one of the owner's own preferences, like the agent's
/// name: a hosted Borg lets the owner change it for as long as the `user.`
/// family stays theirs.
const HOSTED_KEY: &str = "user.agent_image";

pub(super) async fn get_agent_image() -> Result<Response<AgentImage>, TStatus> {
    let db = Database::open()
        .await
        .map_err(map_internal("open database"))?;
    let png = cortex::agent_image::load(&db)
        .await
        .map_err(map_internal("read agent image"))?
        .unwrap_or_default();
    Ok(Response::new(AgentImage { png }))
}

pub(super) async fn set_agent_image(
    req: Request<AgentImageUpload>,
) -> Result<Response<AgentImage>, TStatus> {
    refuse_hosted_owner_write(hosted_surface()?.as_ref(), HOSTED_KEY)?;
    let data = req.into_inner().data;
    // A full decode and a resize: off the RPC worker.
    let png = tokio::task::spawn_blocking(move || cortex::agent_image::normalize(&data))
        .await
        .map_err(map_internal("check agent image"))?
        .map_err(|refused| TStatus::invalid_argument(refused.to_string()))?;
    let db = Database::open()
        .await
        .map_err(map_internal("open database"))?;
    cortex::agent_image::store(&db, &png)
        .await
        .map_err(map_internal("save agent image"))?;
    Ok(Response::new(AgentImage { png }))
}

pub(super) async fn clear_agent_image() -> Result<Response<Empty>, TStatus> {
    refuse_hosted_owner_write(hosted_surface()?.as_ref(), HOSTED_KEY)?;
    let db = Database::open()
        .await
        .map_err(map_internal("open database"))?;
    cortex::agent_image::clear(&db)
        .await
        .map_err(map_internal("clear agent image"))?;
    Ok(Response::new(Empty {}))
}
