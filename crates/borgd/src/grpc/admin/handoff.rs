//! Session-handoff RPC bodies for the admin service (`super::AdminSvc`).

use super::*;

pub(super) async fn request_handoff(
    req: Request<HandoffRequest>,
) -> Result<Response<Empty>, TStatus> {
    let req = req.into_inner();
    async {
        let db = Database::open().await?;
        // Empty session_id means "the most recently active session" —
        // same convention `/goal` uses so operators don't have to look
        // up an id to operate on their current session.
        let session_id = match resolve_goal_session_id(&db, &req.session_id).await? {
            Some(id) => id,
            None => anyhow::bail!("no session to hand off — start one first"),
        };
        db.request_handoff(&session_id, &req.target_platform).await
    }
    .await
    .map_err(|e: anyhow::Error| {
        TStatus::failed_precondition(format!("request_handoff failed: {e}"))
    })?;
    Ok(Response::new(Empty {}))
}

pub(super) async fn claim_handoff(
    req: Request<HandoffClaimRequest>,
) -> Result<Response<HandoffClaimResponse>, TStatus> {
    let req = req.into_inner();
    let claimed = async {
        let db = Database::open().await?;
        db.claim_handoff_for_platform(&req.platform).await
    }
    .await
    .map_err(map_internal("claim_handoff"))?;
    Ok(Response::new(HandoffClaimResponse {
        session_id: claimed.clone().unwrap_or_default(),
        claimed: claimed.is_some(),
    }))
}

pub(super) async fn complete_handoff(req: Request<SessionRef>) -> Result<Response<Empty>, TStatus> {
    let id = req.into_inner().id;
    async {
        let db = Database::open().await?;
        db.complete_handoff(&id).await
    }
    .await
    .map_err(|e: anyhow::Error| {
        TStatus::failed_precondition(format!("complete_handoff failed: {e}"))
    })?;
    Ok(Response::new(Empty {}))
}

pub(super) async fn fail_handoff(
    req: Request<HandoffFailRequest>,
) -> Result<Response<Empty>, TStatus> {
    let req = req.into_inner();
    async {
        let db = Database::open().await?;
        // Empty session_id resolves the way `request_handoff` does, so a
        // client that could not name its live session (`/handoff cancel`)
        // cancels the handoff it just requested.
        let session_id = match resolve_goal_session_id(&db, &req.session_id).await? {
            Some(id) => id,
            None => anyhow::bail!("no session exists, so it is not in a failable handoff state"),
        };
        db.fail_handoff(&session_id, &req.reason).await
    }
    .await
    .map_err(|e: anyhow::Error| {
        TStatus::failed_precondition(format!("fail_handoff failed: {e}"))
    })?;
    Ok(Response::new(Empty {}))
}

pub(super) async fn get_handoff_status(
    req: Request<SessionRef>,
) -> Result<Response<HandoffStatusReply>, TStatus> {
    let id = req.into_inner().id;
    let status = async {
        let db = Database::open().await?;
        let session_id = resolve_goal_session_id(&db, &id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("no session to inspect"))?;
        db.handoff_status(&session_id).await
    }
    .await
    .map_err(map_internal("get_handoff_status"))?;
    Ok(Response::new(HandoffStatusReply {
        state: status
            .state
            .map(|s| s.as_str().to_string())
            .unwrap_or_default(),
        target_platform: status.target.unwrap_or_default(),
        error: status.error.unwrap_or_default(),
        requested_at_unix: status.requested_at.unwrap_or(0),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `/handoff cancel` sends an empty id when the TUI could not name its
    /// live session, as `/handoff <platform>` does; the cancel has to reach
    /// the handoff that request made, not report there is none.
    #[tokio::test]
    async fn an_unnamed_cancel_drops_the_handoff_an_unnamed_request_made() {
        let _home = crate::test_env::IsolatedHome::new();
        let db = Database::open().await.unwrap();
        db.upsert_session("s1", 1, 1, 0, "m", "t").await.unwrap();

        request_handoff(Request::new(HandoffRequest {
            session_id: String::new(),
            target_platform: "telegarm".into(),
        }))
        .await
        .unwrap();
        fail_handoff(Request::new(HandoffFailRequest {
            session_id: String::new(),
            reason: "cancelled".into(),
        }))
        .await
        .unwrap();

        let status = db.handoff_status("s1").await.unwrap();
        assert_eq!(
            status.state.map(|s| s.as_str().to_string()).as_deref(),
            Some("failed"),
            "{status:?}"
        );
        assert_eq!(status.error.as_deref(), Some("cancelled"));
    }
}
