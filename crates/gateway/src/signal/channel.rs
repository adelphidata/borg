//! `NativeChannel` implementation for Signal.
//!
//! Signal has no webhook: messages arrive over the signal-cli daemon's event
//! stream (`sse.rs`). The channel exists so a Signal reply goes through the
//! same delivery path as every other native reply, and so the drain loop can
//! find a sender for a queued Signal reply.

use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use axum::http::HeaderMap;
use tokio::sync::RwLock;

use crate::channel::channel_trait::{NativeChannel, WebhookContext, WebhookOutcome};
use crate::health::ChannelHealthRegistry;

use super::api::SignalClient;

/// Where a Signal reply goes, as stored in the delivery queue.
#[derive(serde::Serialize, serde::Deserialize)]
struct SignalResponseContext {
    /// The sender of the inbound message.
    recipient: String,
    /// Set when the inbound message came from a group: the reply goes there.
    group_id: Option<String>,
}

/// Signal native channel implementation.
pub struct SignalChannel {
    /// Shared signal-cli daemon client.
    pub client: Arc<SignalClient>,
}

impl SignalChannel {
    /// The response context for a reply to `recipient`, or to the group the
    /// message came from.
    pub(crate) fn response_context(recipient: &str, group_id: Option<&str>) -> serde_json::Value {
        serde_json::json!({ "recipient": recipient, "group_id": group_id })
    }
}

#[async_trait]
impl NativeChannel for SignalChannel {
    fn names(&self) -> Vec<&str> {
        vec!["signal"]
    }

    fn takes_webhooks(&self) -> bool {
        false
    }

    async fn handle_webhook(
        &self,
        _headers: &HeaderMap,
        _body: &str,
        _ctx: &WebhookContext<'_>,
    ) -> Result<WebhookOutcome> {
        // Nothing can prove such a request came from Signal, so none is
        // accepted.
        anyhow::bail!("Signal takes no webhooks; messages arrive over the daemon's event stream")
    }

    async fn send_response(
        &self,
        response_text: &str,
        response_context: &serde_json::Value,
        health: &Arc<RwLock<ChannelHealthRegistry>>,
    ) -> Result<()> {
        let ctx: SignalResponseContext = serde_json::from_value(response_context.clone())?;
        let sent = match ctx.group_id.as_deref() {
            Some(group_id) => {
                self.client
                    .send_group_message(group_id, response_text)
                    .await
            }
            None => {
                self.client
                    .send_message(&ctx.recipient, response_text)
                    .await
            }
        };
        match sent {
            Ok(()) => {
                health.write().await.record_outbound("signal");
                Ok(())
            }
            Err(e) => {
                health.write().await.record_error("signal", &e.to_string());
                Err(e)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{body_partial_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn channel(server: &MockServer) -> SignalChannel {
        SignalChannel {
            client: Arc::new(SignalClient::new(&server.uri(), "+15550001111").expect("client")),
        }
    }

    fn rpc_ok() -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "jsonrpc": "2.0", "result": {"timestamp": 1}, "id": 1
        }))
    }

    /// A direct message is answered to its sender and a group message to the
    /// group. The wrong target sends a private answer to a whole group.
    #[tokio::test]
    async fn a_reply_goes_to_the_sender_or_to_the_group_it_came_from() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/rpc"))
            .and(body_partial_json(serde_json::json!({
                "method": "send",
                "params": {"recipient": ["+15552223333"], "message": "direct answer"},
            })))
            .respond_with(rpc_ok())
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/v1/rpc"))
            .and(body_partial_json(serde_json::json!({
                "method": "send",
                "params": {"groupId": "group-abc", "message": "group answer"},
            })))
            .respond_with(rpc_ok())
            .expect(1)
            .mount(&server)
            .await;
        let health = Arc::new(RwLock::new(ChannelHealthRegistry::new()));
        let channel = channel(&server);

        channel
            .send_response(
                "direct answer",
                &SignalChannel::response_context("+15552223333", None),
                &health,
            )
            .await
            .expect("direct send");
        channel
            .send_response(
                "group answer",
                &SignalChannel::response_context("+15552223333", Some("group-abc")),
                &health,
            )
            .await
            .expect("group send");

        let group_request = server
            .received_requests()
            .await
            .expect("recorded")
            .into_iter()
            .map(|r| serde_json::from_slice::<serde_json::Value>(&r.body).expect("json"))
            .find(|body| body["params"]["message"] == "group answer")
            .expect("group request");
        assert!(
            group_request["params"].get("recipient").is_none(),
            "a group reply must not also name the sender: {group_request}"
        );
    }

    /// A send the daemon refuses is an error, so the queued reply is tried
    /// again and not marked as delivered.
    #[tokio::test]
    async fn a_refused_send_is_an_error() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/rpc"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let health = Arc::new(RwLock::new(ChannelHealthRegistry::new()));

        let result = channel(&server)
            .send_response(
                "answer",
                &SignalChannel::response_context("+15552223333", None),
                &health,
            )
            .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn a_webhook_request_is_refused() {
        let server = MockServer::start().await;
        let health = Arc::new(RwLock::new(ChannelHealthRegistry::new()));
        let config = cortex::config::Config::default();
        let ctx = WebhookContext {
            config: &config,
            health: &health,
        };
        let outcome = channel(&server)
            .handle_webhook(&HeaderMap::new(), r#"{"text":"forged"}"#, &ctx)
            .await;
        assert!(
            outcome.is_err(),
            "a forged request must not become a message"
        );
    }
}
