//! The content endpoint.
//!
//! Bytes travel here rather than through MCP's JSON: `PUT /content/<digest>`
//! stores bytes that hash to the digest, `GET /content/<digest>` serves them,
//! optionally as a `Range` slice. Authentication and tenancy are the same as
//! the MCP face: the tenant comes from the bearer token. An object too large
//! for one `PUT` is sent in parts under `/content/uploads` (see `uploads`).

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::put;
use engram_contract::{Digest, Error, ErrorCode};
use engram_data::authorize::{Caller, may_write_media};
use engram_data::keys::DEFAULT_DOMAIN;
use engram_data::ports::{ContentError, ContentStore, LogStore, StateStore};
use engram_data::scope::ReadScope;

use crate::{BoundaryError, Principal, Tokens};

#[derive(Clone)]
pub struct ContentState {
    pub tokens: Tokens,
    pub content: Arc<dyn ContentStore>,
    /// The tenants' current state, where the grants and the media items are
    /// that decide who may fetch and upload bytes.
    pub states: Arc<dyn StateStore>,
    /// The tenants' logs, where a maintenance mark stands.
    pub log: Arc<dyn LogStore>,
    /// The largest body one whole `PUT` may carry, and the largest range
    /// one `GET` answers with.
    pub max_bytes: u64,
}

// The store is a trait object with no Debug of its own.
impl std::fmt::Debug for ContentState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ContentState")
            .field("tokens", &self.tokens)
            .field("max_bytes", &self.max_bytes)
            .finish_non_exhaustive()
    }
}

pub fn content_router(state: ContentState) -> Router {
    Router::new()
        .route("/content/{digest}", put(put_content).get(get_content))
        .merge(crate::uploads::routes())
        .with_state(state)
}

pub(crate) fn error_response(
    status: StatusCode,
    code: ErrorCode,
    message: impl Into<String>,
) -> Response {
    let body = Error {
        code,
        message: message.into(),
        details: std::collections::HashMap::new(),
    };
    let payload = serde_json::json!({ "error": body });
    (status, axum::Json(payload)).into_response()
}

/// Who a request comes from, when it carries a credential in force.
pub(crate) fn authenticated(
    tokens: &Tokens,
    headers: &HeaderMap,
) -> Result<Principal, BoundaryError> {
    tokens.authenticate(headers)
}

fn caller(principal: &Principal) -> Caller {
    Caller {
        identity: principal.identity.clone(),
        initial: principal.initial.clone(),
    }
}

/// Refuse a request while the tenant's log carries a maintenance mark: the
/// answer names the reason the mark was put on. `None` when it stands under
/// none.
pub(crate) async fn under_maintenance(
    state: &ContentState,
    principal: &Principal,
) -> Option<Response> {
    match state.log.maintenance(&principal.tenant).await {
        Ok(None) => None,
        Ok(Some(reason)) => Some(error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            ErrorCode::Maintenance,
            reason,
        )),
        Err(error) => Some(error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            ErrorCode::Maintenance,
            format!("the maintenance mark cannot be read: {error:?}"),
        )),
    }
}

fn unreadable(error: &impl std::fmt::Debug) -> Response {
    error_response(
        StatusCode::SERVICE_UNAVAILABLE,
        ErrorCode::Maintenance,
        format!("the current state cannot be read: {error:?}"),
    )
}

/// Refuse an upload by someone who may write no media item anywhere: the
/// bytes are of use only to a `media_write`, which the writer judges at
/// its path.
pub(crate) async fn may_upload(
    state: &ContentState,
    principal: &Principal,
) -> Result<(), Response> {
    let view = state
        .states
        .view(&principal.tenant)
        .await
        .map_err(|error| unreadable(&error))?;
    match may_write_media(view.as_ref(), &caller(principal)).await {
        Ok(true) => Ok(()),
        Ok(false) => Err(error_response(
            StatusCode::UNAUTHORIZED,
            ErrorCode::NoGrant,
            "the caller may write no media item, so it uploads no bytes",
        )),
        Err(error) => Err(unreadable(&error)),
    }
}

/// Whether the caller may fetch the bytes of `digest`: it reads a current
/// media item that has them, or it reads every path of the domain. Bytes
/// it may not fetch are answered as bytes that are not stored.
async fn may_fetch(
    state: &ContentState,
    principal: &Principal,
    digest: &Digest,
) -> Result<bool, Response> {
    let view = state
        .states
        .view(&principal.tenant)
        .await
        .map_err(|error| unreadable(&error))?;
    // Bytes belong to no one domain: the scope looks at each holder in its own.
    let scope = ReadScope::of(view.as_ref(), &caller(principal), DEFAULT_DOMAIN)
        .await
        .map_err(|error| unreadable(&error))?;
    scope
        .sees_media(view.as_ref(), digest.as_str())
        .await
        .map_err(|error| unreadable(&error))
}

async fn put_content(
    State(state): State<ContentState>,
    Path(digest): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let principal = match authenticated(&state.tokens, &headers) {
        Ok(principal) => principal,
        Err(error) => {
            return error_response(
                StatusCode::UNAUTHORIZED,
                error.to_error().code,
                error.to_error().message,
            );
        }
    };
    if let Some(refused) = under_maintenance(&state, &principal).await {
        return refused;
    }
    if let Err(refused) = may_upload(&state, &principal).await {
        return refused;
    }
    let digest = match Digest::try_from(digest) {
        Ok(digest) => digest,
        Err(error) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                ErrorCode::InvalidRequest,
                error.to_string(),
            );
        }
    };
    let too_large = || {
        error_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            ErrorCode::MediaTooLarge,
            format!(
                "the body is over the {} byte limit of one PUT; a larger object is sent in \
                 parts: POST /content/uploads with its digest and size, PUT each part to \
                 /content/uploads/<upload_id>/parts/<n>, then POST \
                 /content/uploads/<upload_id>/complete",
                state.max_bytes
            ),
        )
    };
    // A body that says it is too long is refused before any of it is read:
    // a sender that waits to be told to go on never sends it.
    if declared_length(&headers).is_some_and(|length| length > state.max_bytes) {
        return too_large();
    }
    // Read with a ceiling of our own so an oversized body is a named refusal
    // rather than the framework's generic limit error.
    let Ok(body) =
        axum::body::to_bytes(body, usize::try_from(state.max_bytes).unwrap_or(usize::MAX)).await
    else {
        return too_large();
    };
    let existed = match state.content.size(&principal.tenant, &digest).await {
        Ok(size) => size.is_some(),
        Err(error) => {
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                ErrorCode::Internal,
                format!("{error:?}"),
            );
        }
    };
    match state.content.put(&principal.tenant, &digest, &body).await {
        Ok(()) => (if existed {
            StatusCode::OK
        } else {
            StatusCode::CREATED
        },)
            .into_response(),
        Err(ContentError::Corrupt(detail)) => {
            error_response(StatusCode::BAD_REQUEST, ErrorCode::ContentCorrupt, detail)
        }
        Err(error) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            ErrorCode::Internal,
            format!("{error:?}"),
        ),
    }
}

/// The length a request says its body has, when it says one.
pub(crate) fn declared_length(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(header::CONTENT_LENGTH)?
        .to_str()
        .ok()?
        .parse()
        .ok()
}

/// A fetch admitted: who asks, the digest, and the size of its stored
/// bytes. Bytes the caller may not fetch are answered as bytes that are
/// not stored. Whether the bytes opened are the ones sealed is settled by
/// the chunks the range covers, each bound to the digest and the length:
/// checking the whole run here would open every chunk on every read.
async fn admit_fetch(
    state: &ContentState,
    headers: &HeaderMap,
    digest: String,
) -> Result<(Principal, Digest, u64), Response> {
    let principal = authenticated(&state.tokens, headers).map_err(|error| {
        error_response(
            StatusCode::UNAUTHORIZED,
            error.to_error().code,
            error.to_error().message,
        )
    })?;
    if let Some(refused) = under_maintenance(state, &principal).await {
        return Err(refused);
    }
    let digest = Digest::try_from(digest).map_err(|error| {
        error_response(
            StatusCode::BAD_REQUEST,
            ErrorCode::InvalidRequest,
            error.to_string(),
        )
    })?;
    let fetched = if may_fetch(state, &principal, &digest).await? {
        state.content.size(&principal.tenant, &digest).await
    } else {
        Ok(None)
    };
    let size = match fetched {
        Ok(Some(size)) => size,
        Ok(None) => {
            return Err(error_response(
                StatusCode::NOT_FOUND,
                ErrorCode::ContentMissing,
                "the digest has no bytes",
            ));
        }
        Err(error) => {
            return Err(error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                ErrorCode::Internal,
                format!("{error:?}"),
            ));
        }
    };
    Ok((principal, digest, size))
}

async fn get_content(
    State(state): State<ContentState>,
    Path(digest): Path<String>,
    headers: HeaderMap,
) -> Response {
    let (principal, digest, size) = match admit_fetch(&state, &headers, digest).await {
        Ok(admitted) => admitted,
        Err(refusal) => return refusal,
    };

    let Selection {
        start,
        end,
        status,
        content_range,
    } = match select(&headers, size) {
        Ok(selection) => selection,
        Err(refusal) => return refusal,
    };
    let length = if size == 0 { 0 } else { end - start + 1 };
    if length > state.max_bytes {
        return error_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            ErrorCode::RangeTooLarge,
            format!(
                "the range is {length} bytes; the limit is {}",
                state.max_bytes
            ),
        );
    }
    let bytes = if size == 0 {
        Vec::new()
    } else {
        match state
            .content
            .read_range(&principal.tenant, &digest, start, end)
            .await
        {
            Ok(bytes) => bytes,
            Err(ContentError::Missing) => {
                return error_response(
                    StatusCode::NOT_FOUND,
                    ErrorCode::ContentMissing,
                    "the digest has no bytes",
                );
            }
            Err(ContentError::Corrupt(detail)) => {
                return error_response(StatusCode::CONFLICT, ErrorCode::ContentCorrupt, detail);
            }
            Err(error) => {
                return error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    ErrorCode::Internal,
                    format!("{error:?}"),
                );
            }
        }
    };
    let mut response = (status, bytes).into_response();
    if let Some(content_range) = content_range
        && let Ok(value) = content_range.parse()
    {
        response.headers_mut().insert(header::CONTENT_RANGE, value);
    }
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/octet-stream"),
    );
    response
}

/// The bytes one GET answers with, and how the answer is labelled.
struct Selection {
    start: u64,
    end: u64,
    status: StatusCode,
    content_range: Option<String>,
}

/// Choose what a request asks for from a `size`-byte object: all of it
/// without a Range header, the named bytes with one. An empty object has no
/// byte to name, so both ends are 0 and the caller reads nothing.
fn select(headers: &HeaderMap, size: u64) -> Result<Selection, Response> {
    let requested = headers
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok())
        .map(parse_range);
    match requested {
        None => Ok(Selection {
            start: 0,
            end: size.saturating_sub(1),
            status: StatusCode::OK,
            content_range: None,
        }),
        Some(None) => Err(error_response(
            StatusCode::RANGE_NOT_SATISFIABLE,
            ErrorCode::RangeInvalid,
            "the Range header is not `bytes=start-end`",
        )),
        Some(Some((start, end))) => {
            if start > end || end >= size {
                return Err(error_response(
                    StatusCode::RANGE_NOT_SATISFIABLE,
                    ErrorCode::RangeInvalid,
                    format!("bytes {start}-{end} are outside a {size}-byte object"),
                ));
            }
            Ok(Selection {
                start,
                end,
                status: StatusCode::PARTIAL_CONTENT,
                content_range: Some(format!("bytes {start}-{end}/{size}")),
            })
        }
    }
}

/// Parse `bytes=start-end`. A suffix or open-ended range is refused: the
/// consumer of this face is a program, not a download manager.
fn parse_range(value: &str) -> Option<(u64, u64)> {
    let spec = value.strip_prefix("bytes=")?;
    let (start, end) = spec.split_once('-')?;
    Some((start.trim().parse().ok()?, end.trim().parse().ok()?))
}
