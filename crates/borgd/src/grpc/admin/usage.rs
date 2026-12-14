//! Usage RPC bodies for the admin service (`super::AdminSvc`).

use super::*;
use protocols::admin::ApiCall;

/// Calls per page when the client names no size.
const DEFAULT_PAGE: u32 = 100;

pub(super) async fn list_api_calls(
    req: Request<ListApiCallsRequest>,
) -> Result<Response<ListApiCallsResponse>, TStatus> {
    let req = req.into_inner();
    let limit = if req.limit == 0 {
        DEFAULT_PAGE
    } else {
        req.limit
    };
    let before = (req.before_id > 0).then_some(req.before_id);
    let (rows, has_more) = async {
        let db = Database::open().await?;
        db.list_api_calls(&req.query, before, limit).await
    }
    .await
    .map_err(|e: anyhow::Error| {
        tracing::warn!(error = %e, "list_api_calls failed");
        TStatus::internal("Borg could not read its call history. Try again in a moment.")
    })?;
    let calls = rows
        .into_iter()
        .map(|row| ApiCall {
            id: row.id,
            timestamp_unix: row.timestamp,
            provider: row.provider,
            model: row.model,
            prompt_tokens: row.prompt_tokens,
            completion_tokens: row.completion_tokens,
            cached_input_tokens: row.cached_input_tokens,
            cache_creation_tokens: row.cache_creation_tokens,
            cost_usd: row.cost_usd.unwrap_or(0.0),
            cost_present: row.cost_usd.is_some(),
            session_id: row.session_id,
            session_title: row.session_title,
            response_id: row.response_id,
            request_id: row.request_id,
            duration_ms: row.duration_ms.unwrap_or(0),
            duration_present: row.duration_ms.is_some(),
        })
        .collect();
    Ok(Response::new(ListApiCallsResponse { calls, has_more }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortex::db::NewApiCall;

    async fn list(query: &str, before_id: i64, limit: u32) -> ListApiCallsResponse {
        list_api_calls(Request::new(ListApiCallsRequest {
            query: query.into(),
            before_id,
            limit,
        }))
        .await
        .unwrap()
        .into_inner()
    }

    /// An unpriced call or one with no recorded duration must read as
    /// unknown on the wire, not as a free or instant one; and paging walks
    /// back from the newest call.
    #[tokio::test]
    async fn calls_page_newest_first_and_keep_unknown_apart_from_zero() {
        let _home = crate::test_env::IsolatedHome::new();
        let db = Database::open().await.unwrap();
        db.upsert_session("s1", 1, 1, 0, "m", "Trip").await.unwrap();
        db.log_api_call(&NewApiCall {
            provider: "anthropic",
            model: "claude-sonnet-4",
            prompt_tokens: 10,
            cost_usd: Some(0.0),
            session_id: Some("s1"),
            request_id: Some("req_1"),
            duration_ms: Some(0),
            ..NewApiCall::default()
        })
        .await
        .unwrap();
        db.log_api_call(&NewApiCall {
            provider: "openai",
            model: "gpt-4o",
            ..NewApiCall::default()
        })
        .await
        .unwrap();

        let first = list("", 0, 1).await;
        assert!(first.has_more);
        let newest = &first.calls[0];
        assert_eq!(newest.model, "gpt-4o");
        assert!(!newest.cost_present && !newest.duration_present);

        let second = list("", newest.id, 0).await;
        assert!(!second.has_more);
        let older = &second.calls[0];
        assert_eq!(older.model, "claude-sonnet-4");
        assert!(older.cost_present && older.duration_present);
        assert_eq!(
            (older.session_title.as_str(), older.request_id.as_str()),
            ("Trip", "req_1")
        );

        assert_eq!(list("trip", 0, 0).await.calls.len(), 1);
    }
}
