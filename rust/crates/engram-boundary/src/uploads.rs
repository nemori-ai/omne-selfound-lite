//! Uploads in parts, on the content endpoint.
//!
//! A media object too large for one `PUT /content/<digest>` is sent in
//! parts:
//!
//! - `POST /content/uploads` with `{"digest", "size"}` begins an upload, or
//!   goes on with the one begun earlier for the same digest and size. The
//!   answer names the upload, the size of a part, and the parts received.
//! - `PUT /content/uploads/<id>/parts/<n>` sends part `n`, counted from 0:
//!   bytes `n * part_bytes` up to the next part, the last part being what
//!   remains. A part sent again with the same bytes changes nothing.
//! - `POST /content/uploads/<id>/complete` stores the object under its
//!   digest once every part is there and the whole hashes to it.
//! - `DELETE /content/uploads/<id>` gives the upload up.
//!
//! Nothing of an upload can be read through `GET /content/<digest>`, or
//! registered with `media_write`, before it is completed. Authentication
//! and tenancy are the endpoint's: a write grant, the tenant of the token.

use std::collections::HashMap;

use axum::Router;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, post, put};
use engram_contract::{
    Error, ErrorCode, UploadBeginRequest, UploadBeginResult, UploadBeginResultUploadId,
};
use engram_data::ports::{Begun, ContentError, Upload, UploadId};

use crate::content::{
    ContentState, authenticated, declared_length, error_response, may_upload, under_maintenance,
};

/// The largest body a request to begin an upload may carry: a digest and a
/// size.
const BEGIN_BODY_BYTES: usize = 4096;

/// How many missing parts a refusal lists by number; it always says how
/// many there are.
const MISSING_LISTED: usize = 64;

pub(crate) fn routes() -> Router<ContentState> {
    Router::new()
        .route("/content/uploads", post(begin))
        .route("/content/uploads/{upload}/parts/{part}", put(put_part))
        .route("/content/uploads/{upload}/complete", post(complete))
        .route("/content/uploads/{upload}", delete(abort))
}

/// The answer to a store's refusal, with the status a caller can act on.
fn refusal(error: ContentError) -> Response {
    let (status, code, message) = match error {
        ContentError::TooLarge { limit } => (
            StatusCode::PAYLOAD_TOO_LARGE,
            ErrorCode::MediaTooLarge,
            format!("the object is over the {limit} byte limit"),
        ),
        ContentError::UploadNotFound => (
            StatusCode::NOT_FOUND,
            ErrorCode::UploadNotFound,
            "no upload in progress goes by this id; begin it again".to_owned(),
        ),
        ContentError::UploadCompleted => (
            StatusCode::CONFLICT,
            ErrorCode::InvalidRequest,
            "the upload is complete and its bytes are stored".to_owned(),
        ),
        ContentError::UploadIncomplete { missing } => return incomplete(&missing),
        ContentError::PartRefused(detail) => {
            (StatusCode::BAD_REQUEST, ErrorCode::InvalidRequest, detail)
        }
        ContentError::Corrupt(detail) => {
            (StatusCode::BAD_REQUEST, ErrorCode::ContentCorrupt, detail)
        }
        other @ (ContentError::Io(_) | ContentError::Missing | ContentError::InvalidRange(_)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            ErrorCode::Internal,
            format!("{other:?}"),
        ),
    };
    error_response(status, code, message)
}

/// The refusal of a completion that came before every part: which parts
/// are still to be sent.
fn incomplete(missing: &[u64]) -> Response {
    let listed: Vec<String> = missing
        .iter()
        .take(MISSING_LISTED)
        .map(u64::to_string)
        .collect();
    let body = Error {
        code: ErrorCode::UploadIncomplete,
        message: format!(
            "{} part(s) have not been received; send them and complete again",
            missing.len()
        ),
        details: HashMap::from([
            ("missing".to_owned(), listed.join(",")),
            ("missing_count".to_owned(), missing.len().to_string()),
        ]),
    };
    let payload = serde_json::json!({ "error": body });
    (StatusCode::CONFLICT, axum::Json(payload)).into_response()
}

fn unauthorized(error: &crate::BoundaryError) -> Response {
    let error = error.to_error();
    error_response(StatusCode::UNAUTHORIZED, error.code, error.message)
}

async fn begin(State(state): State<ContentState>, headers: HeaderMap, body: Body) -> Response {
    let principal = match authenticated(&state.tokens, &headers) {
        Ok(principal) => principal,
        Err(error) => return unauthorized(&error),
    };
    if let Some(refused) = under_maintenance(&state, &principal).await {
        return refused;
    }
    if let Err(refused) = may_upload(&state, &principal).await {
        return refused;
    }
    let invalid =
        |detail: String| error_response(StatusCode::BAD_REQUEST, ErrorCode::InvalidRequest, detail);
    let Ok(body) = axum::body::to_bytes(body, BEGIN_BODY_BYTES).await else {
        return invalid(format!(
            "the request is over {BEGIN_BODY_BYTES} bytes; it carries a digest and a size"
        ));
    };
    let request: UploadBeginRequest = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(error) => return invalid(format!("the request is not a digest and a size: {error}")),
    };
    let begun = state
        .content
        .begin_upload(&principal.tenant, &request.digest, request.size)
        .await;
    let result = match begun {
        Ok(Begun::Exists) => UploadBeginResult::Exists,
        Ok(Begun::InProgress(upload)) => match in_progress(upload, request.size) {
            Ok(result) => result,
            Err(response) => return response,
        },
        Err(error) => return refusal(error),
    };
    (StatusCode::OK, axum::Json(result)).into_response()
}

/// An upload in progress as the wire says it.
fn in_progress(upload: Upload, size: u64) -> Result<UploadBeginResult, Response> {
    let internal = |what: &str| {
        error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            ErrorCode::Internal,
            format!("the store began an upload {what}"),
        )
    };
    let part_bytes =
        std::num::NonZeroU64::new(upload.part_bytes).ok_or_else(|| internal("with empty parts"))?;
    let upload_id = UploadBeginResultUploadId::try_from(upload.id.as_str().to_owned())
        .map_err(|_| internal("without a name"))?;
    Ok(UploadBeginResult::InProgress {
        part_bytes,
        parts: size.div_ceil(part_bytes.get()),
        received: upload.received,
        upload_id,
    })
}

async fn put_part(
    State(state): State<ContentState>,
    Path((upload, part)): Path<(String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let principal = match authenticated(&state.tokens, &headers) {
        Ok(principal) => principal,
        Err(error) => return unauthorized(&error),
    };
    if let Some(refused) = under_maintenance(&state, &principal).await {
        return refused;
    }
    if let Err(refused) = may_upload(&state, &principal).await {
        return refused;
    }
    let Ok(part) = part.parse::<u64>() else {
        return error_response(
            StatusCode::BAD_REQUEST,
            ErrorCode::InvalidRequest,
            format!("`{part}` is not a part number"),
        );
    };
    let id = UploadId::new(upload);
    // The upload says how long a part is, so no more than a part is read.
    let part_bytes = match state.content.upload(&principal.tenant, &id).await {
        Ok(upload) => upload.part_bytes,
        Err(error) => return refusal(error),
    };
    let too_long = || {
        error_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            ErrorCode::InvalidRequest,
            format!("a part is at most {part_bytes} bytes, or it did not arrive whole"),
        )
    };
    if declared_length(&headers).is_some_and(|length| length > part_bytes) {
        return too_long();
    }
    let ceiling = usize::try_from(part_bytes).unwrap_or(usize::MAX);
    let Ok(bytes) = axum::body::to_bytes(body, ceiling).await else {
        return too_long();
    };
    match state
        .content
        .put_part(&principal.tenant, &id, part, &bytes)
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => refusal(error),
    }
}

async fn complete(
    State(state): State<ContentState>,
    Path(upload): Path<String>,
    headers: HeaderMap,
) -> Response {
    let principal = match authenticated(&state.tokens, &headers) {
        Ok(principal) => principal,
        Err(error) => return unauthorized(&error),
    };
    if let Some(refused) = under_maintenance(&state, &principal).await {
        return refused;
    }
    if let Err(refused) = may_upload(&state, &principal).await {
        return refused;
    }
    let id = UploadId::new(upload);
    match state.content.complete_upload(&principal.tenant, &id).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => refusal(error),
    }
}

async fn abort(
    State(state): State<ContentState>,
    Path(upload): Path<String>,
    headers: HeaderMap,
) -> Response {
    let principal = match authenticated(&state.tokens, &headers) {
        Ok(principal) => principal,
        Err(error) => return unauthorized(&error),
    };
    if let Some(refused) = under_maintenance(&state, &principal).await {
        return refused;
    }
    if let Err(refused) = may_upload(&state, &principal).await {
        return refused;
    }
    let id = UploadId::new(upload);
    match state.content.abort_upload(&principal.tenant, &id).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => refusal(error),
    }
}
