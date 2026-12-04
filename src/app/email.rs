//! Where an app that sends email posts each message: `POST /email/send`, with the token
//! of its `OXPLOY_EMAIL_TOKEN` as `Authorization: Bearer <token>` and a JSON body:
//!
//! ```json
//! {"to": "ana@gmail.com", "subject": "Your booking", "text": "…", "html": "<p>…</p>"}
//! ```
//!
//! `to` and `cc` take an address or a list of them; `text`, `html` or both are the
//! message; `reply_to` and `from_name` are optional, the name falling back to the
//! mailbox's display name. It answers `202` with how many people it goes to once
//! queued, and the addresses it skipped as the suppression list holds them, `400` with
//! why when the body is wrong, `401` for an unknown token, `422` when every address is
//! on the suppression list, `429` with `Retry-After` when the app sent to as many people
//! as it may this hour, and `503` when the mail server cannot send it now. See
//! [`app_email`](crate::features::app_email).

use std::time::Duration;

use serde_json::json;
use topcoat::{
    Result,
    context::Cx,
    router::{
        HeaderValue, StatusCode,
        content::Json,
        header::{AUTHORIZATION, RETRY_AFTER, WWW_AUTHENTICATE},
        request::{Bytes, headers},
        response::{IntoResponse, Response},
        route,
    },
};

use crate::db::db;
use crate::features::app_email::{self, AppEmail, Message, Refusal, Skipped};
use crate::features::mail_server::sender::Sender;
use crate::features::mcp::bearer;

/// How long a request without a valid token waits before the answer, to slow down
/// guessing.
const FAILED_TOKEN_DELAY: Duration = Duration::from_secs(1);

/// Sends the message an app posts, as the mailbox it sends as.
#[route(POST "./send")]
async fn send(cx: &Cx, body: Bytes) -> Result<Response> {
    let token = headers(cx)
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(bearer)
        .map(str::to_owned);
    let sending = match token {
        Some(token) if !token.is_empty() => AppEmail::by_token(&db(cx), &token).await?,
        _ => None,
    };
    let Some(sending) = sending else {
        tokio::time::sleep(FAILED_TOKEN_DELAY).await;
        return (
            StatusCode::UNAUTHORIZED,
            [(WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"))],
            Json(json!({ "error": "Unknown token: send the app's OXPLOY_EMAIL_TOKEN as Authorization: Bearer <token>" })),
        )
            .into_response(cx);
    };
    let message: Message = match serde_json::from_slice(&body) {
        Ok(message) => message,
        Err(error) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": format!("The body is not a message: {error}") })),
            )
                .into_response(cx);
        }
    };
    match app_email::send(&db(cx), Sender::get(cx), &sending, &message).await? {
        Ok(queued) => (
            StatusCode::ACCEPTED,
            Json(json!({ "queued": queued.people, "skipped": skipped(&queued.skipped) })),
        )
            .into_response(cx),
        Err(Refusal::Suppressed(all)) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({
                "error": "Every address is on the suppression list: each did not exist when last written to",
                "skipped": skipped(&all),
            })),
        )
            .into_response(cx),
        Err(Refusal::Invalid(problem)) => {
            (StatusCode::BAD_REQUEST, Json(json!({ "error": problem }))).into_response(cx)
        }
        Err(Refusal::TooMany { retry_after }) => (
            StatusCode::TOO_MANY_REQUESTS,
            [(RETRY_AFTER, HeaderValue::from(retry_after))],
            Json(json!({
                "error": format!("The app sent to as many people as it may this hour; it may send again in {retry_after} seconds"),
                "retry_after": retry_after,
            })),
        )
            .into_response(cx),
        Err(Refusal::Unavailable(problem)) => {
            (StatusCode::SERVICE_UNAVAILABLE, Json(json!({ "error": problem }))).into_response(cx)
        }
    }
}

/// The addresses a message skipped, each with what its server answered, as JSON.
fn skipped(skipped: &[Skipped]) -> serde_json::Value {
    skipped
        .iter()
        .map(|skipped| json!({ "address": skipped.address, "reason": skipped.reason }))
        .collect()
}
