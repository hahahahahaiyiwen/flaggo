use std::io;

use async_compression::tokio::bufread::GzipDecoder;
use axum::{
    Router,
    body::Body,
    extract::State,
    http::{
        HeaderMap, HeaderValue, StatusCode,
        header::{CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, RETRY_AFTER},
    },
    response::Response,
    routing::post,
};
use flaggo_otlp_codec::decode_export_request;
use flaggo_raw_otlp_inbox::{
    DEFAULT_OTLP_PROFILE_VERSION, NewRawOtlpBatch, OtlpAuthorizationEnvelope, OtlpSignal,
    OtlpTransportCompression, OtlpWireEncoding, RawOtlpInboxError,
};
use flaggo_service_hosting::{Access, Operation, RequestAdmission, SecurityError};
use futures_util::StreamExt;
use mime::Mime;
use opentelemetry::global;
use opentelemetry_http::HeaderExtractor;
use prost::Message;
use serde_json::json;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio_util::io::StreamReader;
use tracing::{Instrument as _, Span};
use tracing_opentelemetry::OpenTelemetrySpanExt as _;

use crate::{AppState, INSTRUMENTATION_SCOPE};

const INVALID_ARGUMENT: i32 = 3;
const RESOURCE_EXHAUSTED: i32 = 8;
const UNAVAILABLE: i32 = 14;

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/logs", post(ingest_logs))
        .route("/v1/metrics", post(ingest_metrics))
        .route("/v1/traces", post(ingest_traces))
}

async fn ingest_logs(State(state): State<AppState>, headers: HeaderMap, body: Body) -> Response {
    ingest(OtlpSignal::Logs, state, headers, body).await
}

async fn ingest_metrics(State(state): State<AppState>, headers: HeaderMap, body: Body) -> Response {
    ingest(OtlpSignal::Metrics, state, headers, body).await
}

async fn ingest_traces(State(state): State<AppState>, headers: HeaderMap, body: Body) -> Response {
    ingest(OtlpSignal::Traces, state, headers, body).await
}

async fn ingest(signal: OtlpSignal, state: AppState, headers: HeaderMap, body: Body) -> Response {
    let span = tracing::info_span!(
        target: INSTRUMENTATION_SCOPE,
        "flaggo.otlp.append",
        flaggo.operation.name = "otlp.append",
        flaggo.operation.outcome = tracing::field::Empty,
        flaggo.failure.category = tracing::field::Empty,
        flaggo.otlp.signal = signal.as_str(),
        flaggo.otlp.encoding = tracing::field::Empty,
        flaggo.otlp.compression = tracing::field::Empty,
    );
    let parent = global::get_text_map_propagator(|propagator| {
        propagator.extract(&HeaderExtractor(&headers))
    });
    if let Err(error) = span.set_parent(parent) {
        tracing::debug!(
            target: INSTRUMENTATION_SCOPE,
            error = %error,
            "OTLP request trace parent was not attached"
        );
    }
    async {
        let Some(limits) = state.receiver.ingress else {
            return ingest_with_span(signal, state, &headers, body, None).await;
        };
        let deadline = tokio::time::Instant::now() + limits.request_timeout;
        match tokio::time::timeout_at(
            deadline,
            ingest_with_span(signal, state.clone(), &headers, body, Some(deadline)),
        )
        .await
        {
            Ok(response) => response,
            Err(_) => deadline_response(&state, signal, &headers),
        }
    }
    .instrument(span)
    .await
}

async fn ingest_with_span(
    signal: OtlpSignal,
    state: AppState,
    headers: &HeaderMap,
    body: Body,
    deadline: Option<tokio::time::Instant>,
) -> Response {
    let expired = || deadline.is_some_and(|end| tokio::time::Instant::now() >= end);
    let timeout = || deadline_response(&state, signal, headers);
    // A provider can return Ready after the deadline within a single poll.
    // Choose the terminal response before recording any rejection telemetry.
    let reject = |encoding: &str, compression: &str, outcome: &str, category: &str, size, error| {
        if expired() {
            timeout()
        } else {
            reject_request(
                &state,
                signal,
                encoding,
                compression,
                outcome,
                category,
                size,
                error,
            )
        }
    };
    let ingress = state.receiver.ingress;
    let pre_auth = ingress.is_some_and(|limits| limits.before_authentication);
    let acquire = || {
        state
            .permits
            .as_ref()
            .map(|p| p.clone().try_acquire_owned())
            .transpose()
    };
    let capacity_error = |encoding| {
        OtlpHttpError::new(
            StatusCode::TOO_MANY_REQUESTS,
            RESOURCE_EXHAUSTED,
            "OTLP receiver concurrency limit reached.",
            encoding,
        )
    };
    let mut permit = None;
    if pre_auth {
        permit = match acquire() {
            Ok(value) => value,
            Err(_) => {
                let encoding = request_wire_encoding(headers).ok();
                return reject(
                    encoding.map_or("unknown", |v| v.as_str()),
                    "unknown",
                    "capacity_exhausted",
                    "capacity",
                    None,
                    capacity_error(encoding.unwrap_or(OtlpWireEncoding::ProtobufJson)),
                );
            }
        };
    }
    let (principal, credential_limits) = match state.security.authenticate_otlp(headers).await {
        Ok(resolved) => resolved,
        Err(error) => {
            let error = security_error(
                error,
                request_wire_encoding(headers).unwrap_or(OtlpWireEncoding::ProtobufJson),
            );
            let (outcome, category) = error.security_dimensions();
            return reject("unknown", "unknown", outcome, category, None, error);
        }
    };
    if expired() {
        return timeout();
    }
    let wire_encoding = match request_wire_encoding(headers) {
        Ok(value) => value,
        Err(error) => {
            return reject("unknown", "unknown", "invalid", "validation", None, error);
        }
    };
    Span::current().record("flaggo.otlp.encoding", wire_encoding.as_str());
    let transport_compression = match request_compression(headers, wire_encoding) {
        Ok(value) => value,
        Err(error) => {
            return reject(
                wire_encoding.as_str(),
                "unknown",
                "invalid",
                "validation",
                None,
                error,
            );
        }
    };
    Span::current().record("flaggo.otlp.compression", transport_compression.as_str());
    let reject_body = |status, code, message, outcome, category| {
        reject(
            wire_encoding.as_str(),
            transport_compression.as_str(),
            outcome,
            category,
            None,
            OtlpHttpError::new(status, code, message, wire_encoding),
        )
    };
    if !pre_auth {
        permit = match acquire() {
            Ok(value) => value,
            Err(_) => {
                return reject(
                    wire_encoding.as_str(),
                    transport_compression.as_str(),
                    "capacity_exhausted",
                    "capacity",
                    None,
                    capacity_error(wire_encoding),
                );
            }
        };
    }
    let wire_limit = ingress
        .map(|limits| limits.maximum_wire_bytes)
        .into_iter()
        .chain(credential_limits.maximum_wire_bytes)
        .min();
    let decompressed_limit = credential_limits
        .maximum_decompressed_bytes
        .unwrap_or(usize::MAX)
        .min(state.receiver.maximum_decompressed_request_bytes());
    // Content-Length is only an early rejection hint. Always count actual bytes as well.
    if (pre_auth || credential_limits != Default::default())
        && let Some(length) = headers
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok())
        && (wire_limit.is_some_and(|limit| length > limit as u64)
            || (transport_compression == OtlpTransportCompression::Identity
                && length > decompressed_limit as u64))
    {
        return reject_body(
            StatusCode::PAYLOAD_TOO_LARGE,
            RESOURCE_EXHAUSTED,
            "OTLP request body exceeds the configured size limit.",
            "invalid",
            "validation",
        );
    }
    let read = read_decompressed_body(body, transport_compression, decompressed_limit, wire_limit);
    let payload = match read.await {
        Err(BodyReadError::WireTooLarge) => {
            return reject_body(
                StatusCode::PAYLOAD_TOO_LARGE,
                RESOURCE_EXHAUSTED,
                "OTLP request body exceeds the configured wire-size limit.",
                "invalid",
                "validation",
            );
        }
        Ok(value) => value,
        Err(BodyReadError::TooLarge) => {
            return reject(
                wire_encoding.as_str(),
                transport_compression.as_str(),
                "invalid",
                "validation",
                None,
                OtlpHttpError::new(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    RESOURCE_EXHAUSTED,
                    "OTLP request body exceeds the configured decompressed-size limit.",
                    wire_encoding,
                ),
            );
        }
        Err(BodyReadError::Invalid) => {
            return reject(
                wire_encoding.as_str(),
                transport_compression.as_str(),
                "invalid",
                "validation",
                None,
                OtlpHttpError::new(
                    StatusCode::BAD_REQUEST,
                    INVALID_ARGUMENT,
                    "OTLP request body or compression is invalid.",
                    wire_encoding,
                ),
            );
        }
    };
    let payload_size = u64::try_from(payload.len()).unwrap_or(u64::MAX);
    if expired() {
        return timeout();
    }
    let decode = move || {
        let scopes = decode_export_request(signal, wire_encoding, &payload)
            .map_err(|_| "Request body is not a valid export request for this OTLP signal.")
            .and_then(|request| {
                request.resource_scopes().map_err(
                    |_| "Every OTLP Resource must declare a valid, unambiguous Flaggo scope.",
                )
            });
        (payload, scopes)
    };
    // A timed-out/disconnected request cannot release a still-running parser's permit.
    let (payload, scopes, _permit) = if let Some(permit) = permit {
        match tokio::task::spawn_blocking(move || {
            let (payload, scopes) = decode();
            (payload, scopes, Some(permit))
        })
        .await
        {
            Ok(result) => result,
            Err(error) => {
                tracing::error!(%error, "OTLP decoder worker failed");
                return reject_body(
                    StatusCode::SERVICE_UNAVAILABLE,
                    UNAVAILABLE,
                    "OTLP decoder unavailable.",
                    "unavailable",
                    "internal",
                );
            }
        }
    } else {
        let (payload, scopes) = decode();
        (payload, scopes, None)
    };
    if expired() {
        return timeout();
    }
    let scopes = match scopes {
        Ok(scopes) => scopes,
        Err(message) => {
            return reject(
                wire_encoding.as_str(),
                transport_compression.as_str(),
                "invalid",
                "validation",
                Some(payload_size),
                OtlpHttpError::new(
                    StatusCode::BAD_REQUEST,
                    INVALID_ARGUMENT,
                    message,
                    wire_encoding,
                ),
            );
        }
    };
    for scope in &scopes {
        if expired() {
            return timeout();
        }
        let error = match state
            .security
            .authorize(&principal, scope, None, Operation::IngestOtlp)
            .await
        {
            Ok(Access::Allowed) => continue,
            Ok(Access::Hidden) => OtlpHttpError::new(
                StatusCode::NOT_FOUND,
                5,
                "Resource not found.",
                wire_encoding,
            ),
            Ok(Access::Forbidden) => OtlpHttpError::new(
                StatusCode::FORBIDDEN,
                7,
                "Operation forbidden.",
                wire_encoding,
            ),
            Err(error) => security_error(error, wire_encoding),
        };
        let (outcome, category) = error.security_dimensions();
        return reject(
            wire_encoding.as_str(),
            transport_compression.as_str(),
            outcome,
            category,
            Some(payload_size),
            error,
        );
    }
    let authorization = match OtlpAuthorizationEnvelope::new(principal.subject.clone(), scopes) {
        Ok(envelope) => envelope,
        Err(error) => {
            tracing::error!(%error, "Identity provider returned an invalid OTLP producer");
            return reject(
                wire_encoding.as_str(),
                transport_compression.as_str(),
                "unavailable",
                "dependency",
                Some(payload_size),
                OtlpHttpError::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    UNAVAILABLE,
                    "Authorization unavailable.",
                    wire_encoding,
                ),
            );
        }
    };

    if expired() {
        return timeout();
    }
    let admission_error = match state
        .security
        .admit_authorized_otlp(&principal, authorization.scopes())
        .await
    {
        Ok(RequestAdmission::Accepted) => None,
        Ok(RequestAdmission::Limited {
            retry_after_seconds,
        }) => Some((
            "capacity_exhausted",
            "capacity",
            OtlpHttpError::new(
                StatusCode::TOO_MANY_REQUESTS,
                RESOURCE_EXHAUSTED,
                "The authorized request quota is exhausted.",
                wire_encoding,
            )
            .retry_after_seconds(retry_after_seconds),
        )),
        Err(error) => {
            tracing::error!(%error, "OTLP request admission failed");
            Some((
                "unavailable",
                "dependency",
                OtlpHttpError::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    UNAVAILABLE,
                    "The request admission authority is unavailable.",
                    wire_encoding,
                ),
            ))
        }
    };
    if let Some((outcome, category, error)) = admission_error {
        return reject(
            wire_encoding.as_str(),
            transport_compression.as_str(),
            outcome,
            category,
            Some(payload_size),
            error,
        );
    }

    let profile_version = DEFAULT_OTLP_PROFILE_VERSION
        .parse()
        .expect("built-in OTLP profile version must be valid");
    let batch = NewRawOtlpBatch::new(
        signal,
        wire_encoding,
        transport_compression,
        profile_version,
        payload,
        authorization,
    );
    if expired() {
        return timeout();
    }
    let appended = state.inbox.append(batch).await;
    if expired() {
        return timeout();
    }
    match appended {
        Ok(_) => {
            Span::current().record("flaggo.operation.outcome", "success");
            state.observability.record_request(
                signal.as_str(),
                wire_encoding.as_str(),
                transport_compression.as_str(),
                "success",
                None,
                Some(payload_size),
            );
            success_response(wire_encoding)
        }
        Err(RawOtlpInboxError::AuthorizationHidden) => reject(
            wire_encoding.as_str(),
            transport_compression.as_str(),
            "invalid",
            "not_found",
            Some(payload_size),
            OtlpHttpError::new(
                StatusCode::NOT_FOUND,
                5,
                "Resource not found.",
                wire_encoding,
            ),
        ),
        Err(RawOtlpInboxError::AdmissionLimited {
            retry_after_seconds,
        }) => reject(
            wire_encoding.as_str(),
            transport_compression.as_str(),
            "capacity_exhausted",
            "capacity",
            Some(payload_size),
            OtlpHttpError::new(
                StatusCode::TOO_MANY_REQUESTS,
                RESOURCE_EXHAUSTED,
                "The authorized request quota is exhausted.",
                wire_encoding,
            )
            .retry_after_seconds(retry_after_seconds),
        ),
        Err(RawOtlpInboxError::PayloadTooLarge) => reject(
            wire_encoding.as_str(),
            transport_compression.as_str(),
            "invalid",
            "validation",
            Some(payload_size),
            OtlpHttpError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                RESOURCE_EXHAUSTED,
                "OTLP batch exceeds the per-request admission limit.",
                wire_encoding,
            ),
        ),
        Err(RawOtlpInboxError::CapacityExceeded { .. }) => reject(
            wire_encoding.as_str(),
            transport_compression.as_str(),
            "capacity_exhausted",
            "capacity",
            Some(payload_size),
            OtlpHttpError::new(
                StatusCode::TOO_MANY_REQUESTS,
                RESOURCE_EXHAUSTED,
                "Raw OTLP inbox capacity is exhausted.",
                wire_encoding,
            )
            .retry_after(),
        ),
        Err(RawOtlpInboxError::ResourceCapacityExceeded { .. }) => reject(
            wire_encoding.as_str(),
            transport_compression.as_str(),
            "capacity_exhausted",
            "capacity",
            Some(payload_size),
            OtlpHttpError::new(
                StatusCode::TOO_MANY_REQUESTS,
                RESOURCE_EXHAUSTED,
                "Raw OTLP inbox capacity is exhausted.",
                wire_encoding,
            ),
        ),
        Err(_) => reject(
            wire_encoding.as_str(),
            transport_compression.as_str(),
            "unavailable",
            "dependency",
            Some(payload_size),
            OtlpHttpError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                UNAVAILABLE,
                "Raw OTLP inbox is unavailable.",
                wire_encoding,
            )
            .retry_after(),
        ),
    }
}

fn deadline_response(state: &AppState, signal: OtlpSignal, headers: &HeaderMap) -> Response {
    let known_encoding = request_wire_encoding(headers).ok();
    let response_encoding = known_encoding.unwrap_or(OtlpWireEncoding::ProtobufJson);
    let compression =
        request_compression(headers, response_encoding).map_or("unknown", |v| v.as_str());
    reject_request(
        state,
        signal,
        known_encoding.map_or("unknown", |v| v.as_str()),
        compression,
        "unavailable",
        "timeout",
        None,
        OtlpHttpError::new(
            StatusCode::GATEWAY_TIMEOUT,
            4,
            "OTLP request deadline exceeded; append was not acknowledged.",
            response_encoding,
        ),
    )
}

#[allow(clippy::too_many_arguments)]
fn reject_request(
    state: &AppState,
    signal: OtlpSignal,
    encoding: &str,
    compression: &str,
    outcome: &str,
    failure_category: &str,
    payload_size: Option<u64>,
    error: OtlpHttpError,
) -> Response {
    let span = Span::current();
    span.record("flaggo.otlp.encoding", encoding);
    span.record("flaggo.otlp.compression", compression);
    span.record("flaggo.operation.outcome", outcome);
    span.record("flaggo.failure.category", failure_category);
    state.observability.record_request(
        signal.as_str(),
        encoding,
        compression,
        outcome,
        Some(failure_category),
        payload_size,
    );
    tracing::event!(
        target: INSTRUMENTATION_SCOPE,
        tracing::Level::WARN,
        {
            "event.name" = "flaggo.otlp.request.rejected",
            "flaggo.operation.outcome" = outcome,
            "flaggo.failure.category" = failure_category,
            "flaggo.otlp.signal" = signal.as_str(),
            "flaggo.otlp.encoding" = encoding,
            "flaggo.otlp.compression" = compression,
        },
        "OTLP request rejected"
    );
    error.into_response()
}

fn request_wire_encoding(headers: &HeaderMap) -> Result<OtlpWireEncoding, OtlpHttpError> {
    let mut values = headers.get_all(CONTENT_TYPE).iter();
    let Some(value) = values.next() else {
        return Err(unsupported_media_type());
    };
    if values.next().is_some() {
        return Err(unsupported_media_type());
    }
    let value = value.to_str().map_err(|_| unsupported_media_type())?;
    let parsed = value
        .parse::<Mime>()
        .map_err(|_| unsupported_media_type())?;
    let encoding = if parsed.type_() == mime::APPLICATION && parsed.subtype() == mime::JSON {
        OtlpWireEncoding::ProtobufJson
    } else if parsed.type_() == mime::APPLICATION && parsed.subtype().as_str() == "x-protobuf" {
        OtlpWireEncoding::Protobuf
    } else {
        return Err(unsupported_media_type());
    };
    let parameters_are_valid = parsed.params().all(|(name, value)| {
        encoding == OtlpWireEncoding::ProtobufJson && name == mime::CHARSET && value == mime::UTF_8
    });
    if !parameters_are_valid {
        return Err(unsupported_media_type());
    }
    Ok(encoding)
}

fn request_compression(
    headers: &HeaderMap,
    response_encoding: OtlpWireEncoding,
) -> Result<OtlpTransportCompression, OtlpHttpError> {
    let mut values = headers.get_all(CONTENT_ENCODING).iter();
    let Some(value) = values.next() else {
        return Ok(OtlpTransportCompression::Identity);
    };
    if values.next().is_some() {
        return Err(unsupported_content_encoding(response_encoding));
    }
    let value = value
        .to_str()
        .map_err(|_| unsupported_content_encoding(response_encoding))?;
    if value.eq_ignore_ascii_case("identity") {
        Ok(OtlpTransportCompression::Identity)
    } else if value.eq_ignore_ascii_case("gzip") {
        Ok(OtlpTransportCompression::Gzip)
    } else {
        Err(unsupported_content_encoding(response_encoding))
    }
}

async fn read_decompressed_body(
    body: Body,
    compression: OtlpTransportCompression,
    maximum_bytes: usize,
    mut wire_remaining: Option<usize>,
) -> Result<Vec<u8>, BodyReadError> {
    let stream = body.into_data_stream().map(move |item| {
        let chunk = item.map_err(io::Error::other)?;
        if let Some(remaining) = &mut wire_remaining {
            *remaining = remaining
                .checked_sub(chunk.len())
                .ok_or(io::ErrorKind::FileTooLarge)?;
        }
        Ok::<_, io::Error>(chunk)
    });
    let reader = StreamReader::new(stream);
    match compression {
        OtlpTransportCompression::Identity => read_limited(reader, maximum_bytes).await,
        OtlpTransportCompression::Gzip => {
            let mut decoder = GzipDecoder::new(reader);
            decoder.multiple_members(true);
            read_limited(decoder, maximum_bytes).await
        }
    }
}

async fn read_limited(
    reader: impl AsyncRead + Unpin,
    maximum_bytes: usize,
) -> Result<Vec<u8>, BodyReadError> {
    let read_limit =
        u64::try_from(maximum_bytes).expect("configured request limit must fit u64") + 1;
    let mut reader = reader.take(read_limit);
    let mut payload = Vec::with_capacity(maximum_bytes.min(64 * 1024));
    reader.read_to_end(&mut payload).await.map_err(|error| {
        if error.kind() == io::ErrorKind::FileTooLarge {
            BodyReadError::WireTooLarge
        } else {
            BodyReadError::Invalid
        }
    })?;
    if payload.len() > maximum_bytes {
        return Err(BodyReadError::TooLarge);
    }
    Ok(payload)
}

fn security_error(error: SecurityError, encoding: OtlpWireEncoding) -> OtlpHttpError {
    match error {
        SecurityError::Unauthenticated { challenge } => {
            let mut error = OtlpHttpError::new(
                StatusCode::UNAUTHORIZED,
                16,
                "Authentication required.",
                encoding,
            );
            error.challenge = Some(challenge);
            error
        }
        SecurityError::Unavailable(detail) => {
            tracing::error!(%detail, "OTLP authorization authority unavailable");
            OtlpHttpError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                UNAVAILABLE,
                "Authorization unavailable.",
                encoding,
            )
        }
    }
}

fn success_response(encoding: OtlpWireEncoding) -> Response {
    let body = match encoding {
        OtlpWireEncoding::Protobuf => Vec::new(),
        OtlpWireEncoding::ProtobufJson => b"{}".to_vec(),
    };
    response(StatusCode::OK, encoding, body, None)
}

fn unsupported_media_type() -> OtlpHttpError {
    OtlpHttpError::new(
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
        INVALID_ARGUMENT,
        "Content-Type must be application/json or application/x-protobuf.",
        OtlpWireEncoding::ProtobufJson,
    )
}

fn unsupported_content_encoding(response_encoding: OtlpWireEncoding) -> OtlpHttpError {
    OtlpHttpError::new(
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
        INVALID_ARGUMENT,
        "Content-Encoding must be identity, gzip, or omitted.",
        response_encoding,
    )
}

fn response(
    status: StatusCode,
    encoding: OtlpWireEncoding,
    body: Vec<u8>,
    retry_after: Option<std::num::NonZeroU32>,
) -> Response {
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static(encoding.media_type()),
    );
    if let Some(seconds) = retry_after {
        response
            .headers_mut()
            .insert(RETRY_AFTER, HeaderValue::from(seconds.get()));
    }
    response
}

struct OtlpHttpError {
    challenge: Option<HeaderValue>,
    status: StatusCode,
    rpc_code: i32,
    message: &'static str,
    response_encoding: OtlpWireEncoding,
    retry_after: Option<std::num::NonZeroU32>,
}

impl OtlpHttpError {
    fn security_dimensions(&self) -> (&'static str, &'static str) {
        match self.status {
            StatusCode::SERVICE_UNAVAILABLE => ("unavailable", "dependency"),
            StatusCode::NOT_FOUND => ("invalid", "not_found"),
            _ => ("invalid", "validation"),
        }
    }

    const fn new(
        status: StatusCode,
        rpc_code: i32,
        message: &'static str,
        response_encoding: OtlpWireEncoding,
    ) -> Self {
        Self {
            challenge: None,
            status,
            rpc_code,
            message,
            response_encoding,
            retry_after: None,
        }
    }

    const fn retry_after(mut self) -> Self {
        self.retry_after = std::num::NonZeroU32::new(1);
        self
    }

    const fn retry_after_seconds(mut self, seconds: std::num::NonZeroU32) -> Self {
        self.retry_after = Some(seconds);
        self
    }

    fn into_response(self) -> Response {
        let body = match self.response_encoding {
            OtlpWireEncoding::Protobuf => RpcStatus {
                code: self.rpc_code,
                message: self.message.to_owned(),
            }
            .encode_to_vec(),
            OtlpWireEncoding::ProtobufJson => serde_json::to_vec(&json!({
                "code": self.rpc_code,
                "message": self.message
            }))
            .expect("static google.rpc.Status JSON must serialize"),
        };
        let mut response = response(self.status, self.response_encoding, body, self.retry_after);
        if let Some(challenge) = self.challenge {
            response
                .headers_mut()
                .insert(axum::http::header::WWW_AUTHENTICATE, challenge);
        }
        response
    }
}

#[derive(Clone, PartialEq, Message)]
struct RpcStatus {
    #[prost(int32, tag = "1")]
    code: i32,
    #[prost(string, tag = "2")]
    message: String,
}

enum BodyReadError {
    WireTooLarge,
    TooLarge,
    Invalid,
}

#[cfg(test)]
mod tests {
    use std::{
        io::{self, Write},
        num::{NonZeroU16, NonZeroU64},
        path::Path,
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use async_trait::async_trait;
    use axum::{
        Router,
        body::{Body, to_bytes},
        http::{
            Request, StatusCode,
            header::{CONTENT_ENCODING, CONTENT_TYPE, RETRY_AFTER},
        },
    };
    use flaggo_raw_otlp_inbox::{
        DEFAULT_OTLP_PROFILE_VERSION, InboxAppendReceipt, InboxBatchId, InboxCapacityResource,
        InboxClock, NewRawOtlpBatch, OtlpSignal, OtlpTransportCompression, OtlpWireEncoding,
        PayloadSha256, RawOtlpInbox, RawOtlpInboxBacklog, RawOtlpInboxBatch, RawOtlpInboxError,
        RawOtlpInboxHealth, RawOtlpInboxLimits, SqliteRawOtlpInbox, SystemInboxClock,
    };
    use flate2::{Compression, write::GzEncoder};
    use opentelemetry_proto::tonic::{
        collector::{
            logs::v1::ExportLogsServiceRequest, metrics::v1::ExportMetricsServiceRequest,
            trace::v1::ExportTraceServiceRequest,
        },
        logs::v1::ResourceLogs,
        metrics::v1::ResourceMetrics,
        trace::v1::ResourceSpans,
    };
    use prost::Message;
    use serde_json::Value;
    use tokio::sync::Notify;
    use tower::ServiceExt;

    use super::RpcStatus;
    use crate::{OtlpReceiverConfig, router};

    #[derive(Clone, Copy)]
    enum AppendBehavior {
        Success,
        Hidden,
        Limited,
        TooLarge,
        Capacity,
        ResourceCapacity(InboxCapacityResource),
        Unavailable,
    }

    struct TestInbox {
        append_calls: AtomicUsize,
        append_behavior: AppendBehavior,
        append_started: Notify,
        batches: Mutex<Vec<NewRawOtlpBatch>>,
        durable: Option<SqliteRawOtlpInbox>,
        block_append: bool,
        release_append: Notify,
    }

    impl TestInbox {
        fn new(append_behavior: AppendBehavior) -> Arc<Self> {
            Arc::new(Self {
                append_calls: AtomicUsize::new(0),
                append_behavior,
                append_started: Notify::new(),
                batches: Mutex::new(Vec::new()),
                durable: None,
                block_append: false,
                release_append: Notify::new(),
            })
        }

        fn blocking() -> Arc<Self> {
            Arc::new(Self {
                append_calls: AtomicUsize::new(0),
                append_behavior: AppendBehavior::Success,
                append_started: Notify::new(),
                batches: Mutex::new(Vec::new()),
                durable: None,
                block_append: true,
                release_append: Notify::new(),
            })
        }

        fn batches(&self) -> Vec<NewRawOtlpBatch> {
            self.batches.lock().expect("recorded batches lock").clone()
        }
    }

    #[async_trait]
    impl RawOtlpInbox for TestInbox {
        async fn append(
            &self,
            batch: NewRawOtlpBatch,
        ) -> Result<InboxAppendReceipt, RawOtlpInboxError> {
            self.append_calls.fetch_add(1, Ordering::SeqCst);
            self.append_started.notify_one();
            if self.block_append {
                self.release_append.notified().await;
            }
            match self.append_behavior {
                AppendBehavior::Hidden => return Err(RawOtlpInboxError::AuthorizationHidden),
                AppendBehavior::Limited => {
                    return Err(RawOtlpInboxError::AdmissionLimited {
                        retry_after_seconds: std::num::NonZeroU32::new(23).unwrap(),
                    });
                }
                AppendBehavior::TooLarge => return Err(RawOtlpInboxError::PayloadTooLarge),
                AppendBehavior::Capacity => {
                    return Err(RawOtlpInboxError::CapacityExceeded {
                        retained_payload_bytes: 10,
                        incoming_payload_bytes: batch.payload.len() as u64,
                        max_retained_payload_bytes: 10,
                    });
                }
                AppendBehavior::ResourceCapacity(resource) => {
                    return Err(RawOtlpInboxError::ResourceCapacityExceeded {
                        resource,
                        retained: 123_456,
                        incoming: 7_891,
                        maximum: 123_999,
                    });
                }
                AppendBehavior::Unavailable => {
                    return Err(RawOtlpInboxError::Unavailable {
                        source: Box::new(io::Error::other("simulated storage failure")),
                    });
                }
                AppendBehavior::Success => {}
            }

            let payload_length = batch.payload.len() as u64;
            if let Some(inbox) = &self.durable {
                let receipt = inbox.append(batch).await?;
                if receipt.inbox_batch_id.get() == 1 {
                    self.release_append.notified().await;
                }
                return Ok(receipt);
            }
            let mut batches = self.batches.lock().expect("recorded batches lock");
            batches.push(batch);
            let batch_id =
                NonZeroU64::new(batches.len() as u64).expect("recorded batch ID is nonzero");
            Ok(InboxAppendReceipt {
                inbox_batch_id: InboxBatchId::new(batch_id),
                received_at: SystemInboxClock.now(),
                payload_length,
                payload_sha256: PayloadSha256::new([0; 32]),
            })
        }

        async fn read_after(
            &self,
            _after: Option<InboxBatchId>,
            _limit: NonZeroU16,
        ) -> Result<Vec<RawOtlpInboxBatch>, RawOtlpInboxError> {
            Err(RawOtlpInboxError::CorruptData(
                "test inbox does not implement replay".to_owned(),
            ))
        }

        async fn inspect(&self) -> Result<RawOtlpInboxHealth, RawOtlpInboxError> {
            Ok(RawOtlpInboxHealth {
                retained_batch_count: self.batches().len() as u64,
                retained_payload_bytes: 0,
                oldest_retained_at: None,
                newest_retained_at: None,
                earliest_replay_at: None,
                expired_batch_count: 0,
                expired_payload_bytes: 0,
            })
        }

        async fn inspect_after(
            &self,
            _after: Option<InboxBatchId>,
        ) -> Result<RawOtlpInboxBacklog, RawOtlpInboxError> {
            Err(RawOtlpInboxError::CorruptData(
                "test inbox does not implement backlog inspection".to_owned(),
            ))
        }
    }

    #[tokio::test]
    async fn accepts_json_and_protobuf_for_all_three_signals() {
        let inbox = TestInbox::new(AppendBehavior::Success);
        let cases = [
            SignalCase {
                path: "/v1/logs",
                signal: OtlpSignal::Logs,
                json: logs_json(),
                protobuf: ExportLogsServiceRequest {
                    resource_logs: vec![ResourceLogs {
                        resource: Some(test_resource()),
                        ..Default::default()
                    }],
                }
                .encode_to_vec(),
            },
            SignalCase {
                path: "/v1/metrics",
                signal: OtlpSignal::Metrics,
                json: metrics_json(),
                protobuf: ExportMetricsServiceRequest {
                    resource_metrics: vec![ResourceMetrics {
                        resource: Some(test_resource()),
                        ..Default::default()
                    }],
                }
                .encode_to_vec(),
            },
            SignalCase {
                path: "/v1/traces",
                signal: OtlpSignal::Traces,
                json: traces_json(),
                protobuf: ExportTraceServiceRequest {
                    resource_spans: vec![ResourceSpans {
                        resource: Some(test_resource()),
                        ..Default::default()
                    }],
                }
                .encode_to_vec(),
            },
        ];

        for case in &cases {
            let response = send(
                inbox.clone(),
                OtlpReceiverConfig::default(),
                case.path,
                Some("application/json; charset=utf-8"),
                None,
                case.json.to_vec(),
            )
            .await;
            assert_success(response, OtlpWireEncoding::ProtobufJson).await;
            let recorded = inbox.batches().pop().expect("recorded JSON batch");
            assert_batch(
                &recorded,
                case.signal,
                OtlpWireEncoding::ProtobufJson,
                OtlpTransportCompression::Identity,
                case.json,
            );

            let response = send(
                inbox.clone(),
                OtlpReceiverConfig::default(),
                case.path,
                Some("application/x-protobuf"),
                Some("identity"),
                case.protobuf.clone(),
            )
            .await;
            assert_success(response, OtlpWireEncoding::Protobuf).await;
            let recorded = inbox.batches().pop().expect("recorded protobuf batch");
            assert_batch(
                &recorded,
                case.signal,
                OtlpWireEncoding::Protobuf,
                OtlpTransportCompression::Identity,
                &case.protobuf,
            );
        }
    }

    #[tokio::test]
    async fn accepts_empty_export_messages() {
        let inbox = TestInbox::new(AppendBehavior::Success);
        for path in ["/v1/logs", "/v1/metrics", "/v1/traces"] {
            let response = send(
                inbox.clone(),
                OtlpReceiverConfig::default(),
                path,
                Some("application/json"),
                None,
                b"{}".to_vec(),
            )
            .await;
            assert_success(response, OtlpWireEncoding::ProtobufJson).await;

            let response = send(
                inbox.clone(),
                OtlpReceiverConfig::default(),
                path,
                Some("application/x-protobuf"),
                None,
                Vec::new(),
            )
            .await;
            assert_success(response, OtlpWireEncoding::Protobuf).await;
        }
        assert_eq!(inbox.batches().len(), 6);
    }

    #[tokio::test]
    async fn accepts_original_protobuf_field_names_for_every_signal() {
        let inbox = TestInbox::new(AppendBehavior::Success);
        let cases = [
            (
                "/v1/logs",
                OtlpSignal::Logs,
                br#"{"resource_logs":[{"scope_logs":[{"log_records":[{"time_unix_nano":"1","body":{"string_value":"hello"}}]}]}]}"#
                    .as_slice(),
            ),
            (
                "/v1/metrics",
                OtlpSignal::Metrics,
                br#"{"resource_metrics":[{"scope_metrics":[{"metrics":[{"name":"load","gauge":{"data_points":[{"time_unix_nano":"1","as_int":"2"}]}}]}]}]}"#
                    .as_slice(),
            ),
            (
                "/v1/traces",
                OtlpSignal::Traces,
                br#"{"resource_spans":[{"scope_spans":[{"spans":[{"name":"work","start_time_unix_nano":"1","end_time_unix_nano":"2"}]}]}]}"#
                    .as_slice(),
            ),
        ];

        for (path, signal, payload) in cases {
            let mut value: Value = serde_json::from_slice(payload).unwrap();
            value.as_object_mut().unwrap().values_mut().next().unwrap()[0]["resource"] =
                serde_json::to_value(test_resource()).unwrap();
            let payload = serde_json::to_vec(&value).unwrap();
            let response = send(
                inbox.clone(),
                OtlpReceiverConfig::default(),
                path,
                Some("application/json"),
                None,
                payload.to_vec(),
            )
            .await;
            assert_success(response, OtlpWireEncoding::ProtobufJson).await;
            let recorded = inbox.batches().pop().expect("recorded JSON batch");
            assert_batch(
                &recorded,
                signal,
                OtlpWireEncoding::ProtobufJson,
                OtlpTransportCompression::Identity,
                &payload,
            );
        }
    }

    #[tokio::test]
    async fn rejects_ambiguous_protobuf_json_before_acknowledgement() {
        let inbox = TestInbox::new(AppendBehavior::Success);
        let cases = [
            (
                "/v1/logs",
                br#"{"resourceLogs":[],"resourceLogs":[]}"#.as_slice(),
            ),
            (
                "/v1/logs",
                br#"{"resourceLogs":[{"scopeLogs":[],"scope_logs":[]}]}"#.as_slice(),
            ),
            (
                "/v1/metrics",
                br#"{"resourceMetrics":[{"scopeMetrics":[{"metrics":[{"name":"load","gauge":{"dataPoints":[{"asInt":"1","asDouble":2.0}]}}]}]}]}"#
                    .as_slice(),
            ),
        ];

        for (path, payload) in cases {
            let response = send(
                inbox.clone(),
                OtlpReceiverConfig::default(),
                path,
                Some("application/json"),
                None,
                payload.to_vec(),
            )
            .await;
            assert_otlp_status(
                response,
                StatusCode::BAD_REQUEST,
                3,
                OtlpWireEncoding::ProtobufJson,
            )
            .await;
        }
        assert!(inbox.batches().is_empty());
    }

    #[tokio::test]
    async fn decompresses_gzip_before_validation_and_persistence() {
        let inbox = TestInbox::new(AppendBehavior::Success);
        let payload = logs_json();

        let response = send(
            inbox.clone(),
            OtlpReceiverConfig::default(),
            "/v1/logs",
            Some("application/json"),
            Some("GZip"),
            gzip(payload),
        )
        .await;

        assert_success(response, OtlpWireEncoding::ProtobufJson).await;
        let recorded = inbox.batches().pop().expect("recorded gzip batch");
        assert_batch(
            &recorded,
            OtlpSignal::Logs,
            OtlpWireEncoding::ProtobufJson,
            OtlpTransportCompression::Gzip,
            payload,
        );
    }

    #[tokio::test]
    async fn stores_mixed_authority_resources_as_one_opaque_batch() {
        let inbox = TestInbox::new(AppendBehavior::Success);
        let payload = mixed_authority_logs_json();

        let response = send(
            inbox.clone(),
            OtlpReceiverConfig::default(),
            "/v1/logs",
            Some("application/json"),
            None,
            payload.to_vec(),
        )
        .await;

        assert_success(response, OtlpWireEncoding::ProtobufJson).await;
        let batches = inbox.batches();
        assert_eq!(batches.len(), 1);
        assert_batch(
            &batches[0],
            OtlpSignal::Logs,
            OtlpWireEncoding::ProtobufJson,
            OtlpTransportCompression::Identity,
            payload,
        );
    }

    #[tokio::test]
    async fn persists_accepted_request_through_sqlite_inbox_contract() {
        let directory = tempfile::tempdir().expect("temporary inbox directory");
        let database_url = sqlite_url(&directory.path().join("inbox.db"));
        let inbox = Arc::new(
            SqliteRawOtlpInbox::connect(&database_url, RawOtlpInboxLimits::default())
                .await
                .expect("SQLite inbox"),
        );
        let payload = metrics_json();
        let response = router(
            inbox.clone(),
            OtlpReceiverConfig::default(),
            RawOtlpInboxLimits::default(),
            Arc::new(flaggo_service_hosting::TrustedLocal),
        )
        .oneshot(request(
            "/v1/metrics",
            Some("application/json"),
            Some("gzip"),
            gzip(payload),
        ))
        .await
        .expect("receiver response");

        assert_success(response, OtlpWireEncoding::ProtobufJson).await;
        let batches = inbox
            .read_after(None, NonZeroU16::new(1).expect("nonzero replay limit"))
            .await
            .expect("inbox replay");
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].signal, OtlpSignal::Metrics);
        assert_eq!(batches[0].wire_encoding, OtlpWireEncoding::ProtobufJson);
        assert_eq!(
            batches[0].transport_compression,
            OtlpTransportCompression::Gzip
        );
        assert_eq!(batches[0].payload, payload);
        inbox.close().await;
    }

    #[tokio::test]
    async fn enforces_limit_after_decompression() {
        let accepted_inbox = TestInbox::new(AppendBehavior::Success);
        let accepted_payload = logs_json();
        let response = send(
            accepted_inbox.clone(),
            OtlpReceiverConfig::new(accepted_payload.len()).expect("receiver limit"),
            "/v1/logs",
            Some("application/json"),
            None,
            accepted_payload.to_vec(),
        )
        .await;
        assert_success(response, OtlpWireEncoding::ProtobufJson).await;
        assert_eq!(accepted_inbox.batches().len(), 1);

        let rejected_inbox = TestInbox::new(AppendBehavior::Success);
        let response = send(
            rejected_inbox.clone(),
            OtlpReceiverConfig::new(16).expect("receiver limit"),
            "/v1/logs",
            Some("application/json"),
            Some("gzip"),
            gzip(&[b' '; 128]),
        )
        .await;

        assert_otlp_status(
            response,
            StatusCode::PAYLOAD_TOO_LARGE,
            8,
            OtlpWireEncoding::ProtobufJson,
        )
        .await;
        assert!(rejected_inbox.batches().is_empty());
    }

    #[tokio::test]
    async fn rejects_unsupported_transport_and_signal_payloads() {
        let inbox = TestInbox::new(AppendBehavior::Success);
        let cases = [
            (
                "/v1/logs",
                None,
                None,
                logs_json().to_vec(),
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                OtlpWireEncoding::ProtobufJson,
            ),
            (
                "/v1/logs",
                Some("text/plain"),
                None,
                logs_json().to_vec(),
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                OtlpWireEncoding::ProtobufJson,
            ),
            (
                "/v1/logs",
                Some("application/json"),
                Some("br"),
                logs_json().to_vec(),
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                OtlpWireEncoding::ProtobufJson,
            ),
            (
                "/v1/logs",
                Some("application/json"),
                None,
                br#"{"resourceMetrics":[]}"#.to_vec(),
                StatusCode::BAD_REQUEST,
                OtlpWireEncoding::ProtobufJson,
            ),
            (
                "/v1/logs",
                Some("application/x-protobuf"),
                None,
                vec![0xff],
                StatusCode::BAD_REQUEST,
                OtlpWireEncoding::Protobuf,
            ),
            (
                "/v1/logs",
                Some("application/json"),
                Some("gzip"),
                b"not-gzip".to_vec(),
                StatusCode::BAD_REQUEST,
                OtlpWireEncoding::ProtobufJson,
            ),
        ];

        for (path, content_type, content_encoding, body, expected_status, expected_encoding) in
            cases
        {
            let response = send(
                inbox.clone(),
                OtlpReceiverConfig::default(),
                path,
                content_type,
                content_encoding,
                body,
            )
            .await;
            assert_otlp_status(response, expected_status, 3, expected_encoding).await;
        }
        assert!(inbox.batches().is_empty());
    }

    #[tokio::test]
    async fn maps_capacity_and_storage_failures_to_retryable_otlp_statuses() {
        let capacity = TestInbox::new(AppendBehavior::Capacity);
        let response = send(
            capacity.clone(),
            OtlpReceiverConfig::default(),
            "/v1/logs",
            Some("application/x-protobuf"),
            None,
            ExportLogsServiceRequest::default().encode_to_vec(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.headers()[CONTENT_TYPE], "application/x-protobuf");
        assert_eq!(response.headers()[RETRY_AFTER], "1");
        let status = RpcStatus::decode(response_bytes(response).await.as_slice())
            .expect("protobuf google.rpc.Status");
        assert_eq!(status.code, 8);
        assert!(capacity.batches().is_empty());

        let unavailable = TestInbox::new(AppendBehavior::Unavailable);
        let response = send(
            unavailable.clone(),
            OtlpReceiverConfig::default(),
            "/v1/logs",
            Some("application/json"),
            None,
            br#"{"resourceLogs":[]}"#.to_vec(),
        )
        .await;
        assert_eq!(response.headers()[RETRY_AFTER], "1");
        assert_otlp_status(
            response,
            StatusCode::SERVICE_UNAVAILABLE,
            14,
            OtlpWireEncoding::ProtobufJson,
        )
        .await;
        assert!(unavailable.batches().is_empty());
    }

    #[tokio::test]
    async fn maps_row_and_metadata_exhaustion_without_leaking_counts_or_inventing_retry_delay() {
        for resource in [
            InboxCapacityResource::Rows,
            InboxCapacityResource::MetadataBytes,
        ] {
            for path in ["/v1/logs", "/v1/metrics", "/v1/traces"] {
                for encoding in [OtlpWireEncoding::ProtobufJson, OtlpWireEncoding::Protobuf] {
                    for empty in [true, false] {
                        let inbox = TestInbox::new(AppendBehavior::ResourceCapacity(resource));
                        let security = Arc::new(MeteredSecurity::new(1, 1));
                        let app = crate::router_with_private_health(
                            inbox.clone(),
                            OtlpReceiverConfig::default(),
                            security.clone(),
                        );
                        let payload = if !empty {
                            admission_payload(path, encoding)
                        } else if encoding == OtlpWireEncoding::ProtobufJson {
                            b"{}".to_vec()
                        } else {
                            vec![]
                        };
                        let response = app
                            .oneshot(authenticated_request(path, encoding, payload))
                            .await
                            .unwrap();
                        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
                        assert_eq!(response.headers()[CONTENT_TYPE], encoding.media_type());
                        assert!(!response.headers().contains_key(RETRY_AFTER));
                        let body = response_bytes(response).await;
                        if encoding == OtlpWireEncoding::Protobuf {
                            assert_eq!(
                                RpcStatus::decode(body.as_slice()).unwrap(),
                                RpcStatus {
                                    code: 8,
                                    message: "Raw OTLP inbox capacity is exhausted.".into(),
                                }
                            );
                        } else {
                            assert_eq!(
                                serde_json::from_slice::<Value>(&body).unwrap(),
                                serde_json::json!({
                                    "code": 8, "message": "Raw OTLP inbox capacity is exhausted.",
                                })
                            );
                        }
                        assert_eq!(inbox.append_calls.load(Ordering::SeqCst), 1);
                        assert!(
                            inbox.batches().is_empty(),
                            "capacity rejection must not persist a batch"
                        );
                        assert_eq!(security.admitted_scopes.lock().unwrap().len(), 1);
                        let remaining = u32::from(empty);
                        assert!(
                            security
                                .quotas
                                .lock()
                                .unwrap()
                                .values()
                                .all(|quota| *quota == remaining),
                            "empty batches are uncharged; accepted nonempty attempts are not refunded"
                        );
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn atomic_admission_errors_preserve_native_encoding_and_only_temporary_retry() {
        for encoding in [OtlpWireEncoding::Protobuf, OtlpWireEncoding::ProtobufJson] {
            for (behavior, status, code, retry) in [
                (AppendBehavior::Hidden, StatusCode::NOT_FOUND, 5, None),
                (
                    AppendBehavior::Limited,
                    StatusCode::TOO_MANY_REQUESTS,
                    8,
                    Some("23"),
                ),
                (
                    AppendBehavior::TooLarge,
                    StatusCode::PAYLOAD_TOO_LARGE,
                    8,
                    None,
                ),
            ] {
                let inbox = TestInbox::new(behavior);
                let response = send(
                    inbox.clone(),
                    OtlpReceiverConfig::default(),
                    "/v1/logs",
                    Some(encoding.media_type()),
                    None,
                    admission_payload("/v1/logs", encoding),
                )
                .await;
                assert_eq!(
                    response
                        .headers()
                        .get(RETRY_AFTER)
                        .map(|h| h.to_str().unwrap()),
                    retry
                );
                assert_otlp_status(response, status, code, encoding).await;
                assert!(inbox.batches().is_empty());
            }
        }
    }

    #[tokio::test]
    async fn bounded_ingress_counts_wire_chunks_and_expires_stalled_reads() {
        use axum::body::Bytes;
        let inbox = TestInbox::new(AppendBehavior::Success);
        let bytes = gzip(b"{}");
        let config = OtlpReceiverConfig::default()
            .with_ingress_limits(bytes.len(), std::time::Duration::from_secs(2), 1)
            .unwrap();
        let app = test_router(inbox.clone(), config);
        for extra in [false, true] {
            let mut chunks = vec![
                Bytes::copy_from_slice(&bytes[..1]),
                Bytes::copy_from_slice(&bytes[1..]),
            ];
            if extra {
                chunks.push(Bytes::from_static(b"x"));
            }
            let mut req = request("/v1/logs", Some("application/json"), Some("gzip"), vec![]);
            *req.body_mut() = Body::from_stream(futures_util::stream::iter(
                chunks.into_iter().map(Ok::<_, io::Error>),
            ));
            let response = app.clone().oneshot(req).await.unwrap();
            if extra {
                assert_otlp_status(
                    response,
                    StatusCode::PAYLOAD_TOO_LARGE,
                    8,
                    OtlpWireEncoding::ProtobufJson,
                )
                .await;
            } else {
                assert_success(response, OtlpWireEncoding::ProtobufJson).await;
            }
        }
        let config = OtlpReceiverConfig::default()
            .with_ingress_limits(1, std::time::Duration::from_millis(20), 1)
            .unwrap();
        let app = test_router(inbox.clone(), config);
        let mut req = request("/v1/traces", Some("application/x-protobuf"), None, vec![]);
        *req.body_mut() =
            Body::from_stream(futures_util::stream::pending::<Result<Bytes, io::Error>>());
        assert_otlp_status(
            app.clone().oneshot(req).await.unwrap(),
            StatusCode::GATEWAY_TIMEOUT,
            4,
            OtlpWireEncoding::Protobuf,
        )
        .await;
        assert_success(
            app.oneshot(request(
                "/v1/traces",
                Some("application/x-protobuf"),
                None,
                vec![],
            ))
            .await
            .unwrap(),
            OtlpWireEncoding::Protobuf,
        )
        .await;
        assert_eq!(inbox.append_calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn authentication_precedes_body_poll_and_wire_rejection() {
        let inbox = TestInbox::new(AppendBehavior::Success);
        let config = OtlpReceiverConfig::default()
            .with_ingress_limits(1, std::time::Duration::from_secs(2), 1)
            .unwrap();
        let app = crate::router_with_private_health(
            inbox.clone(),
            config,
            Arc::new(ScopeSecurity(super::Access::Allowed)),
        );
        let req = Request::post("/v1/logs")
            .header(CONTENT_TYPE, "application/x-protobuf")
            .header("content-length", "1024")
            .body(Body::from_stream(futures_util::stream::poll_fn(
                |_| -> std::task::Poll<Option<Result<axum::body::Bytes, io::Error>>> {
                    panic!("unauthenticated body was polled")
                },
            )))
            .unwrap();
        assert_otlp_status(
            app.oneshot(req).await.unwrap(),
            StatusCode::UNAUTHORIZED,
            16,
            OtlpWireEncoding::Protobuf,
        )
        .await;
        assert_eq!(inbox.append_calls.load(Ordering::SeqCst), 0);
    }

    fn unpolled_body() -> Body {
        Body::from_stream(futures_util::stream::poll_fn(
            |_| -> std::task::Poll<Option<Result<axum::body::Bytes, io::Error>>> {
                panic!("body must not be polled")
            },
        ))
    }

    #[tokio::test]
    async fn pre_auth_permit_bounds_credential_resolution_without_polling_body() {
        let inbox = TestInbox::new(AppendBehavior::Success);
        let mut security = MeteredSecurity::new(1, 1);
        security.stall_auth = true;
        let security = Arc::new(security);
        let app = crate::router_with_private_health(
            inbox.clone(),
            OtlpReceiverConfig::default()
                .with_pre_auth_ingress_limits(1, std::time::Duration::from_secs(5), 1)
                .unwrap(),
            security.clone(),
        );
        let req = || {
            Request::post("/v1/logs")
                .header(CONTENT_TYPE, "application/x-protobuf")
                .header("content-length", "1024")
                .body(unpolled_body())
                .unwrap()
        };
        let first = tokio::spawn(app.clone().oneshot(req()));
        security.auth_started.notified().await;
        assert_otlp_status(
            app.oneshot(req()).await.unwrap(),
            StatusCode::TOO_MANY_REQUESTS,
            8,
            OtlpWireEncoding::Protobuf,
        )
        .await;
        assert_eq!(security.auth_calls.load(Ordering::SeqCst), 1);
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());
        assert_eq!(inbox.append_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn credential_limits_precede_decode_scope_and_charge_and_never_raise_listener_caps() {
        use flaggo_service_hosting::OtlpBodyLimits;
        for (caps, global_wire, global_plain, coding, payload) in [
            (
                OtlpBodyLimits {
                    maximum_wire_bytes: Some(2),
                    maximum_decompressed_bytes: None,
                },
                1000,
                1000,
                None,
                b"bad".to_vec(),
            ),
            (
                OtlpBodyLimits {
                    maximum_wire_bytes: None,
                    maximum_decompressed_bytes: Some(2),
                },
                1000,
                1000,
                Some("gzip"),
                gzip(b"bad"),
            ),
            (
                OtlpBodyLimits {
                    maximum_wire_bytes: Some(999),
                    maximum_decompressed_bytes: None,
                },
                2,
                1000,
                None,
                b"bad".to_vec(),
            ),
            (
                OtlpBodyLimits {
                    maximum_wire_bytes: None,
                    maximum_decompressed_bytes: Some(999),
                },
                1000,
                2,
                Some("gzip"),
                gzip(b"bad"),
            ),
        ] {
            let mut auth = MeteredSecurity::new(1, 1);
            auth.body_limits = caps;
            let auth = Arc::new(auth);
            let inbox = TestInbox::new(AppendBehavior::Success);
            let app = crate::router_with_private_health(
                inbox.clone(),
                OtlpReceiverConfig::new(global_plain)
                    .unwrap()
                    .with_pre_auth_ingress_limits(global_wire, std::time::Duration::from_secs(2), 1)
                    .unwrap(),
                auth.clone(),
            );
            let mut req =
                authenticated_request("/v1/logs", OtlpWireEncoding::ProtobufJson, payload);
            if let Some(coding) = coding {
                req.headers_mut()
                    .insert(CONTENT_ENCODING, coding.parse().unwrap());
            }
            let response = app.clone().oneshot(req).await.unwrap();
            assert!(!response.headers().contains_key(RETRY_AFTER));
            assert_otlp_status(
                response,
                StatusCode::PAYLOAD_TOO_LARGE,
                8,
                OtlpWireEncoding::ProtobufJson,
            )
            .await;
            let req = |authenticated| {
                let mut req = Request::post("/v1/logs")
                    .header(CONTENT_TYPE, "application/json")
                    .header("content-length", "2000");
                if authenticated {
                    req = req.header("authorization", "Bearer test-key");
                }
                req.body(unpolled_body()).unwrap()
            };
            assert_otlp_status(
                app.clone().oneshot(req(false)).await.unwrap(),
                StatusCode::UNAUTHORIZED,
                16,
                OtlpWireEncoding::ProtobufJson,
            )
            .await;
            assert_otlp_status(
                app.clone().oneshot(req(true)).await.unwrap(),
                StatusCode::PAYLOAD_TOO_LARGE,
                8,
                OtlpWireEncoding::ProtobufJson,
            )
            .await;
            assert_eq!(auth.auth_calls.load(Ordering::SeqCst), 3);
            assert!(auth.events.lock().unwrap().is_empty());
            assert_eq!(inbox.append_calls.load(Ordering::SeqCst), 0);
            let mut exact =
                authenticated_request("/v1/logs", OtlpWireEncoding::ProtobufJson, b"{}".to_vec());
            if coding == Some("gzip") {
                exact
                    .headers_mut()
                    .insert(CONTENT_ENCODING, "gzip".parse().unwrap());
                *exact.body_mut() = Body::from(gzip(b"{}"));
            }
            assert_success(
                app.oneshot(exact).await.unwrap(),
                OtlpWireEncoding::ProtobufJson,
            )
            .await;
            assert_eq!(inbox.append_calls.load(Ordering::SeqCst), 1);
        }
    }

    #[tokio::test]
    async fn deadline_includes_durable_append_without_acknowledging() {
        let directory = tempfile::tempdir().unwrap();
        let url = sqlite_url(&directory.path().join("inbox.db"));
        let durable = SqliteRawOtlpInbox::connect(&url, RawOtlpInboxLimits::default())
            .await
            .unwrap();
        let mut inbox = TestInbox::new(AppendBehavior::Success);
        Arc::get_mut(&mut inbox).unwrap().durable = Some(durable.clone());
        let config = OtlpReceiverConfig::default()
            .with_ingress_limits(64, std::time::Duration::from_millis(500), 1)
            .unwrap();
        let response = send(
            inbox.clone(),
            config,
            "/v1/logs",
            Some("application/json"),
            None,
            b"{}".to_vec(),
        )
        .await;
        assert_eq!(inbox.append_calls.load(Ordering::SeqCst), 1);
        assert_otlp_status(
            response,
            StatusCode::GATEWAY_TIMEOUT,
            4,
            OtlpWireEncoding::ProtobufJson,
        )
        .await;
        assert_eq!(durable.inspect().await.unwrap().retained_batch_count, 1);
        let retry = send(
            inbox.clone(),
            config,
            "/v1/logs",
            Some("application/json"),
            None,
            b"{}".to_vec(),
        )
        .await;
        assert_success(retry, OtlpWireEncoding::ProtobufJson).await;
        let rows = durable
            .read_after(None, NonZeroU16::new(2).unwrap())
            .await
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].payload, rows[1].payload);
        assert_ne!(rows[0].inbox_batch_id, rows[1].inbox_batch_id);
        durable.close().await;
    }

    #[test]
    fn deadline_does_not_release_an_outstanding_decode_permit() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let (release, wait) = std::sync::mpsc::channel::<()>();
            let (started, ready) = tokio::sync::oneshot::channel();
            let worker = tokio::task::spawn_blocking(move || {
                started.send(()).unwrap();
                let _ = wait.recv();
            });
            ready.await.unwrap();
            let inbox = TestInbox::new(AppendBehavior::Success);
            let app = test_router(
                inbox.clone(),
                OtlpReceiverConfig::default()
                    .with_ingress_limits(64, std::time::Duration::from_millis(100), 1)
                    .unwrap(),
            );
            let req = || request("/v1/logs", Some("application/json"), None, b"{}".to_vec());
            assert_eq!(
                app.clone().oneshot(req()).await.unwrap().status(),
                StatusCode::GATEWAY_TIMEOUT
            );
            assert_eq!(
                app.clone().oneshot(req()).await.unwrap().status(),
                StatusCode::TOO_MANY_REQUESTS
            );
            release.send(()).unwrap();
            worker.await.unwrap();
            // A fence on the single blocking worker waits for the abandoned parser.
            tokio::task::spawn_blocking(|| ()).await.unwrap();
            assert_eq!(inbox.append_calls.load(Ordering::SeqCst), 0);
            assert_eq!(app.oneshot(req()).await.unwrap().status(), StatusCode::OK);
        });
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn exports_one_terminal_outcome_for_each_rejection() {
        use crate::capture::{Collector, string};
        use opentelemetry_proto::tonic::{
            common::v1::KeyValue,
            metrics::v1::{metric, number_data_point},
        };
        const CHILD: &str = "FLAGGO_TEST_OTLP_EXPORT_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let obs = flaggo_service_observability::ServiceObservability::initialize(
                crate::SERVICE_NAME,
                crate::INSTRUMENTATION_SCOPE,
                env!("CARGO_PKG_VERSION"),
            )
            .unwrap();
            for (inbox, status) in [
                (TestInbox::new(AppendBehavior::Hidden), 404),
                (TestInbox::new(AppendBehavior::Limited), 429),
                (TestInbox::blocking(), 504),
            ] {
                let response = send(
                    inbox,
                    OtlpReceiverConfig::default()
                        .with_ingress_limits(64, std::time::Duration::from_millis(300), 1)
                        .unwrap(),
                    "/v1/logs",
                    Some("application/json"),
                    None,
                    b"{}".to_vec(),
                )
                .await;
                assert_eq!(response.status().as_u16(), status);
            }
            let mut auth = MeteredSecurity::new(1, 1);
            auth.stall_auth = true;
            let app = router(
                TestInbox::new(AppendBehavior::Success),
                OtlpReceiverConfig::default()
                    .with_ingress_limits(64, std::time::Duration::from_millis(10), 1)
                    .unwrap(),
                RawOtlpInboxLimits::default(),
                Arc::new(auth),
            );
            let response = app
                .oneshot(request("/v1/logs", None, None, vec![]))
                .await
                .unwrap();
            assert_otlp_status(
                response,
                StatusCode::GATEWAY_TIMEOUT,
                4,
                OtlpWireEncoding::ProtobufJson,
            )
            .await;
            tokio::task::spawn_blocking(move || obs.shutdown())
                .await
                .unwrap()
                .unwrap();
            return;
        }
        // Isolate process-global exporters from parallel router tests.
        let collector = Collector::start().await;
        let endpoint = collector.endpoint.clone();
        let child = tokio::task::spawn_blocking(move || {
            std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "receiver::tests::exports_one_terminal_outcome_for_each_rejection",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env_remove("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT")
                .env_remove("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT")
                .env_remove("OTEL_EXPORTER_OTLP_METRICS_ENDPOINT")
                .env("OTEL_EXPORTER_OTLP_ENDPOINT", endpoint)
                .env("OTEL_METRIC_EXPORT_INTERVAL", "60000")
                .env("RUST_LOG", "info")
                .output()
                .unwrap()
        })
        .await
        .unwrap();
        assert!(
            child.status.success(),
            "{} {}",
            String::from_utf8_lossy(&child.stdout),
            String::from_utf8_lossy(&child.stderr)
        );
        {
            let capture = collector.received.lock().unwrap();
            let dimensions = |attrs: &[KeyValue]| {
                for (key, value) in [
                    ("flaggo.otlp.signal", "logs"),
                    ("flaggo.otlp.compression", "identity"),
                ] {
                    assert_eq!(string(attrs, key).as_deref(), Some(value));
                }
                (
                    string(attrs, "flaggo.operation.outcome").unwrap(),
                    string(attrs, "flaggo.failure.category").unwrap(),
                    string(attrs, "flaggo.otlp.encoding").unwrap(),
                )
            };
            let spans = capture
                .traces
                .iter()
                .flat_map(|x| &x.resource_spans)
                .flat_map(|x| &x.scope_spans)
                .flat_map(|x| &x.spans)
                .filter(|s| s.name == "flaggo.otlp.append")
                .map(|s| dimensions(&s.attributes))
                .collect::<Vec<_>>();
            let logs = capture
                .logs
                .iter()
                .flat_map(|x| &x.resource_logs)
                .flat_map(|x| &x.scope_logs)
                .flat_map(|x| &x.log_records)
                .filter(|r| {
                    string(&r.attributes, "event.name").as_deref()
                        == Some("flaggo.otlp.request.rejected")
                })
                .map(|r| dimensions(&r.attributes))
                .collect();
            let points = capture
                .metrics
                .iter()
                .flat_map(|x| &x.resource_metrics)
                .flat_map(|x| &x.scope_metrics)
                .flat_map(|x| &x.metrics)
                .filter(|m| m.name == "flaggo.otlp.requests")
                .flat_map(|m| {
                    let Some(metric::Data::Sum(sum)) = &m.data else {
                        panic!("expected request counter")
                    };
                    &sum.data_points
                })
                .map(|p| {
                    assert_eq!(p.value, Some(number_data_point::Value::AsInt(1)));
                    dimensions(&p.attributes)
                })
                .collect();
            for mut actual in [spans, logs, points] {
                actual.sort();
                assert_eq!(
                    actual,
                    [
                        (
                            "capacity_exhausted".into(),
                            "capacity".into(),
                            "protobuf-json".into()
                        ),
                        ("invalid".into(), "not_found".into(), "protobuf-json".into()),
                        (
                            "unavailable".into(),
                            "timeout".into(),
                            "protobuf-json".into()
                        ),
                        ("unavailable".into(), "timeout".into(), "unknown".into())
                    ]
                );
            }
        }
        collector.close().await;
    }

    #[tokio::test]
    async fn does_not_acknowledge_before_inbox_append_completes() {
        let inbox = TestInbox::blocking();
        let app = test_router(
            inbox.clone(),
            OtlpReceiverConfig::default()
                .with_ingress_limits(64, std::time::Duration::from_secs(1), 1)
                .unwrap(),
        );
        let concurrent = app.clone();
        let request = request(
            "/v1/logs",
            Some("application/json"),
            None,
            br#"{"resourceLogs":[]}"#.to_vec(),
        );
        let response_task =
            tokio::spawn(async move { app.oneshot(request).await.expect("receiver response") });

        inbox.append_started.notified().await;
        let overflow = Request::post("/v1/logs")
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from_stream(futures_util::stream::poll_fn(
                |_| -> std::task::Poll<Option<Result<axum::body::Bytes, io::Error>>> {
                    panic!("saturated receiver must not poll the body")
                },
            )))
            .unwrap();
        assert_otlp_status(
            concurrent.oneshot(overflow).await.unwrap(),
            StatusCode::TOO_MANY_REQUESTS,
            8,
            OtlpWireEncoding::ProtobufJson,
        )
        .await;
        tokio::task::yield_now().await;
        assert!(!response_task.is_finished());
        inbox.release_append.notify_one();
        let response = response_task.await.expect("receiver task");
        assert_success(response, OtlpWireEncoding::ProtobufJson).await;
    }

    struct SignalCase {
        path: &'static str,
        signal: OtlpSignal,
        json: &'static [u8],
        protobuf: Vec<u8>,
    }

    fn test_router(inbox: Arc<TestInbox>, config: OtlpReceiverConfig) -> Router {
        router(
            inbox,
            config,
            RawOtlpInboxLimits::default(),
            Arc::new(flaggo_service_hosting::TrustedLocal),
        )
    }

    async fn send(
        inbox: Arc<TestInbox>,
        config: OtlpReceiverConfig,
        path: &str,
        content_type: Option<&str>,
        content_encoding: Option<&str>,
        body: Vec<u8>,
    ) -> axum::response::Response {
        test_router(inbox, config)
            .oneshot(request(path, content_type, content_encoding, body))
            .await
            .expect("receiver response")
    }

    fn request(
        path: &str,
        content_type: Option<&str>,
        content_encoding: Option<&str>,
        body: Vec<u8>,
    ) -> Request<Body> {
        let mut builder = Request::builder().method("POST").uri(path);
        if let Some(value) = content_type {
            builder = builder.header(CONTENT_TYPE, value);
        }
        if let Some(value) = content_encoding {
            builder = builder.header(CONTENT_ENCODING, value);
        }
        builder.body(Body::from(body)).expect("valid request")
    }

    async fn assert_success(response: axum::response::Response, encoding: OtlpWireEncoding) {
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[CONTENT_TYPE], encoding.media_type());
        let body = response_bytes(response).await;
        match encoding {
            OtlpWireEncoding::Protobuf => assert!(body.is_empty()),
            OtlpWireEncoding::ProtobufJson => assert_eq!(body.as_slice(), b"{}"),
        }
    }

    async fn assert_otlp_status(
        response: axum::response::Response,
        expected_status: StatusCode,
        expected_code: i32,
        expected_encoding: OtlpWireEncoding,
    ) {
        assert_eq!(response.status(), expected_status);
        assert_eq!(
            response.headers()[CONTENT_TYPE],
            expected_encoding.media_type()
        );
        let body = response_bytes(response).await;
        match expected_encoding {
            OtlpWireEncoding::Protobuf => {
                let status =
                    RpcStatus::decode(body.as_slice()).expect("protobuf google.rpc.Status");
                assert_eq!(status.code, expected_code);
                assert!(!status.message.is_empty());
            }
            OtlpWireEncoding::ProtobufJson => {
                let body: Value = serde_json::from_slice(&body).expect("JSON status");
                assert_eq!(body["code"], i64::from(expected_code));
                assert!(
                    body["message"]
                        .as_str()
                        .is_some_and(|value| !value.is_empty())
                );
            }
        }
    }

    async fn response_bytes(response: axum::response::Response) -> Vec<u8> {
        to_bytes(response.into_body(), 1024 * 1024)
            .await
            .expect("bounded response body")
            .to_vec()
    }

    fn assert_batch(
        batch: &NewRawOtlpBatch,
        signal: OtlpSignal,
        wire_encoding: OtlpWireEncoding,
        compression: OtlpTransportCompression,
        payload: &[u8],
    ) {
        assert_eq!(batch.signal, signal);
        assert_eq!(batch.wire_encoding, wire_encoding);
        assert_eq!(batch.transport_compression, compression);
        assert_eq!(
            batch.otlp_profile_version.as_str(),
            DEFAULT_OTLP_PROFILE_VERSION
        );
        assert_eq!(batch.payload, payload);
    }

    fn gzip(payload: &[u8]) -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(payload).expect("gzip input");
        encoder.finish().expect("gzip payload")
    }

    fn sqlite_url(path: &Path) -> String {
        format!("sqlite://{}", path.to_string_lossy().replace('\\', "/"))
    }

    fn logs_json() -> &'static [u8] {
        br#"{"resourceLogs":[{"resource":{"attributes":[{"key":"flaggo.tenant","value":{"stringValue":"local"}},{"key":"flaggo.application","value":{"stringValue":"test"}},{"key":"flaggo.environment","value":{"stringValue":"test"}}]},"scopeLogs":[{"logRecords":[{"timeUnixNano":"1770000000000000000","body":{"stringValue":"hello"},"attributes":[{"key":"bytes","value":{"bytesValue":"AQID"}}]}]}]}]}"#
    }

    fn mixed_authority_logs_json() -> &'static [u8] {
        br#"{"resourceLogs":[{"resource":{"attributes":[{"key":"flaggo.tenant","value":{"stringValue":"tenant-a"}},{"key":"flaggo.application","value":{"stringValue":"worker-a"}},{"key":"flaggo.environment","value":{"stringValue":"production"}}]},"scopeLogs":[{"scope":{"name":"worker-a.app"},"logRecords":[{"body":{"stringValue":"observation-a"}}]}]},{"resource":{"attributes":[{"key":"flaggo.tenant","value":{"stringValue":"tenant-b"}},{"key":"flaggo.application","value":{"stringValue":"worker-b"}},{"key":"flaggo.environment","value":{"stringValue":"staging"}}]},"scopeLogs":[{"scope":{"name":"worker-b.app"},"logRecords":[{"body":{"stringValue":"observation-b"}}]}]}]}"#
    }

    fn metrics_json() -> &'static [u8] {
        br#"{"resourceMetrics":[{"resource":{"attributes":[{"key":"flaggo.tenant","value":{"stringValue":"local"}},{"key":"flaggo.application","value":{"stringValue":"test"}},{"key":"flaggo.environment","value":{"stringValue":"test"}}]},"scopeMetrics":[{"metrics":[{"name":"test.metric","gauge":{"dataPoints":[{"timeUnixNano":"1770000000000000000","asDouble":0.5}]}}]}]}]}"#
    }

    fn traces_json() -> &'static [u8] {
        br#"{"resourceSpans":[{"resource":{"attributes":[{"key":"flaggo.tenant","value":{"stringValue":"local"}},{"key":"flaggo.application","value":{"stringValue":"test"}},{"key":"flaggo.environment","value":{"stringValue":"test"}}]},"scopeSpans":[{"spans":[{"traceId":"5b8efff798038103d269b633813fc60c","spanId":"eee19b7ec3c1b174","name":"test.span","startTimeUnixNano":"1770000000000000000","endTimeUnixNano":"1770000001000000000"}]}]}]}"#
    }

    fn test_resource() -> opentelemetry_proto::tonic::resource::v1::Resource {
        let value: Value = serde_json::from_slice(logs_json()).unwrap();
        serde_json::from_value(value["resourceLogs"][0]["resource"].clone()).unwrap()
    }

    #[tokio::test]
    async fn dispatches_every_published_otlp_fixture_through_authorized_ingress() {
        use base64::Engine as _;
        let fixtures = [
            include_str!("../../../contracts/fixtures/otlp/01-logs-json.json"),
            include_str!("../../../contracts/fixtures/otlp/02-metrics-json.json"),
            include_str!("../../../contracts/fixtures/otlp/03-traces-json.json"),
            include_str!("../../../contracts/fixtures/otlp/04-logs-protobuf-gzip.json"),
        ];
        let inbox = TestInbox::new(AppendBehavior::Success);
        for fixture in fixtures {
            let fixture: Value = serde_json::from_str(fixture).unwrap();
            assert_eq!(fixture["otlpProfileVersion"], DEFAULT_OTLP_PROFILE_VERSION);
            let request = &fixture["request"];
            let payload = if let Some(encoded) = request["bodyBase64"].as_str() {
                base64::engine::general_purpose::STANDARD
                    .decode(encoded)
                    .unwrap()
            } else {
                serde_json::to_vec(&request["body"]).unwrap()
            };
            let response = send(
                inbox.clone(),
                OtlpReceiverConfig::default(),
                request["path"].as_str().unwrap(),
                request["headers"]["Content-Type"].as_str(),
                request["headers"]["Content-Encoding"].as_str(),
                payload,
            )
            .await;
            assert_eq!(
                response.status().as_u16(),
                fixture["expected"]["status"].as_u64().unwrap() as u16
            );
            let stored = inbox.batches().pop().unwrap();
            assert_eq!(stored.authorization.scopes().len(), 1);
            super::decode_export_request(stored.signal, stored.wire_encoding, &stored.payload)
                .unwrap()
                .verify_authorization(&stored.authorization)
                .unwrap();
        }
        assert_eq!(inbox.batches().len(), 4);
    }

    struct ScopeSecurity(super::Access);

    struct MeteredSecurity {
        auth_calls: AtomicUsize,
        auth_started: Notify,
        body_limits: flaggo_service_hosting::OtlpBodyLimits,
        quotas: Mutex<std::collections::BTreeMap<String, u32>>,
        events: Mutex<Vec<&'static str>>,
        admitted_scopes: Mutex<Vec<Vec<flaggo_contract::ResourceScope>>>,
        access: super::Access,
        unavailable: bool,
        authorization_unavailable: bool,
        stall_auth: bool,
        slow_first_scope: bool,
        slow_admission: bool,
    }

    impl MeteredSecurity {
        fn new(a: u32, b: u32) -> Self {
            Self {
                auth_calls: AtomicUsize::new(0),
                auth_started: Notify::new(),
                body_limits: Default::default(),
                quotas: Mutex::new([("tenant-a".into(), a), ("tenant-b".into(), b)].into()),
                events: Mutex::new(vec![]),
                admitted_scopes: Mutex::new(vec![]),
                access: super::Access::Allowed,
                unavailable: false,
                authorization_unavailable: false,
                stall_auth: false,
                slow_first_scope: false,
                slow_admission: false,
            }
        }
    }

    #[async_trait]
    impl flaggo_service_hosting::RequestSecurity for MeteredSecurity {
        async fn authenticate_otlp(
            &self,
            headers: &axum::http::HeaderMap,
        ) -> Result<
            (
                flaggo_service_hosting::Principal,
                flaggo_service_hosting::OtlpBodyLimits,
            ),
            super::SecurityError,
        > {
            Ok((self.authenticate(headers).await?, self.body_limits))
        }

        async fn authenticate(
            &self,
            headers: &axum::http::HeaderMap,
        ) -> Result<flaggo_service_hosting::Principal, super::SecurityError> {
            self.auth_calls.fetch_add(1, Ordering::SeqCst);
            self.auth_started.notify_one();
            if self.stall_auth {
                std::future::pending::<()>().await;
            }
            flaggo_service_hosting::RequestSecurity::authenticate(
                &ScopeSecurity(self.access),
                headers,
            )
            .await
        }

        async fn authorize(
            &self,
            principal: &flaggo_service_hosting::Principal,
            scope: &flaggo_contract::ResourceScope,
            name: Option<&str>,
            operation: super::Operation,
        ) -> Result<super::Access, super::SecurityError> {
            self.events.lock().unwrap().push("authorize");
            if self.slow_first_scope && scope.tenant == "tenant-a" {
                std::thread::sleep(std::time::Duration::from_millis(300));
            }
            if self.authorization_unavailable {
                return Err(super::SecurityError::Unavailable(
                    "private authority detail".into(),
                ));
            }
            flaggo_service_hosting::RequestSecurity::authorize(
                &ScopeSecurity(self.access),
                principal,
                scope,
                name,
                operation,
            )
            .await
        }

        async fn admit_authorized(
            &self,
            _: &flaggo_service_hosting::Principal,
            _: &flaggo_contract::ResourceScope,
            _: Option<&str>,
            _: super::Operation,
        ) -> Result<super::RequestAdmission, flaggo_service_hosting::RequestAdmissionError>
        {
            panic!("OTLP must use only the batch admission callback")
        }

        async fn admit_authorized_otlp(
            &self,
            principal: &flaggo_service_hosting::Principal,
            scopes: &[flaggo_contract::ResourceScope],
        ) -> Result<super::RequestAdmission, flaggo_service_hosting::RequestAdmissionError>
        {
            assert_eq!(principal.subject, "producer-a");
            self.events.lock().unwrap().push("admit");
            if self.slow_admission {
                // Simulate a provider returning Ready in a poll that crossed the deadline.
                std::thread::sleep(std::time::Duration::from_millis(300));
            }
            self.admitted_scopes.lock().unwrap().push(scopes.to_vec());
            if self.unavailable {
                return Err(flaggo_service_hosting::RequestAdmissionError::Unavailable);
            }
            let tenants: std::collections::BTreeSet<_> =
                scopes.iter().map(|scope| &scope.tenant).collect();
            let mut quotas = self.quotas.lock().unwrap();
            if tenants.iter().any(|tenant| quotas[*tenant] == 0) {
                return Ok(super::RequestAdmission::Limited {
                    retry_after_seconds: std::num::NonZeroU32::new(17).unwrap(),
                });
            }
            for tenant in tenants {
                *quotas.get_mut(tenant).unwrap() -= 1;
            }
            Ok(super::RequestAdmission::Accepted)
        }
    }

    #[tokio::test]
    async fn deadline_after_first_allowed_scope_prevents_second_lookup() {
        let mut security = MeteredSecurity::new(1, 1);
        security.slow_first_scope = true;
        let security = Arc::new(security);
        let inbox = TestInbox::new(AppendBehavior::Success);
        let app = crate::router_with_private_health(
            inbox.clone(),
            OtlpReceiverConfig::default()
                .with_pre_auth_ingress_limits(1 << 16, std::time::Duration::from_millis(200), 1)
                .unwrap(),
            security.clone(),
        );
        let response = app
            .oneshot(authenticated_request(
                "/v1/logs",
                OtlpWireEncoding::ProtobufJson,
                mixed_authority_logs_json().to_vec(),
            ))
            .await
            .unwrap();
        assert_otlp_status(
            response,
            StatusCode::GATEWAY_TIMEOUT,
            4,
            OtlpWireEncoding::ProtobufJson,
        )
        .await;
        assert_eq!(*security.events.lock().unwrap(), ["authorize"]);
        assert_eq!(inbox.append_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn deadline_wins_over_ready_late_quota_or_unavailable_rejection() {
        for unavailable in [false, true] {
            let mut auth = MeteredSecurity::new(0, 0);
            auth.unavailable = unavailable;
            auth.slow_admission = true;
            let auth = Arc::new(auth);
            let inbox = TestInbox::new(AppendBehavior::Success);
            let app = router(
                inbox.clone(),
                OtlpReceiverConfig::default()
                    .with_ingress_limits(1 << 16, std::time::Duration::from_millis(200), 1)
                    .unwrap(),
                RawOtlpInboxLimits::default(),
                auth.clone(),
            );
            let response = app
                .oneshot(authenticated_request(
                    "/v1/logs",
                    OtlpWireEncoding::ProtobufJson,
                    mixed_authority_logs_json().to_vec(),
                ))
                .await
                .unwrap();
            assert_otlp_status(
                response,
                StatusCode::GATEWAY_TIMEOUT,
                4,
                OtlpWireEncoding::ProtobufJson,
            )
            .await;
            assert!(auth.events.lock().unwrap().contains(&"admit"));
            assert_eq!(inbox.append_calls.load(Ordering::SeqCst), 0);
        }
    }

    fn authenticated_request(
        path: &str,
        encoding: OtlpWireEncoding,
        payload: Vec<u8>,
    ) -> Request<Body> {
        let mut input = request(path, Some(encoding.media_type()), None, payload);
        input.headers_mut().insert(
            "authorization",
            axum::http::HeaderValue::from_static("Bearer test-key"),
        );
        input
    }

    fn admission_payload(path: &str, encoding: OtlpWireEncoding) -> Vec<u8> {
        let original: Value = serde_json::from_slice(mixed_authority_logs_json()).unwrap();
        let a = original["resourceLogs"][0]["resource"].clone();
        let b = original["resourceLogs"][1]["resource"].clone();
        let mut second_a = a.clone();
        for attribute in second_a["attributes"].as_array_mut().unwrap() {
            if attribute["key"] == "flaggo.application" {
                attribute["value"]["stringValue"] = Value::String("another-app".into());
            }
        }
        let field = match path {
            "/v1/logs" => "resourceLogs",
            "/v1/metrics" => "resourceMetrics",
            _ => "resourceSpans",
        };
        let value = serde_json::json!({field: [
            {"resource": a}, {"resource": second_a}, {"resource": b}, {"resource": a}
        ]});
        if encoding == OtlpWireEncoding::ProtobufJson {
            serde_json::to_vec(&value).unwrap()
        } else {
            match path {
                "/v1/logs" => serde_json::from_value::<ExportLogsServiceRequest>(value)
                    .unwrap()
                    .encode_to_vec(),
                "/v1/metrics" => serde_json::from_value::<ExportMetricsServiceRequest>(value)
                    .unwrap()
                    .encode_to_vec(),
                _ => serde_json::from_value::<ExportTraceServiceRequest>(value)
                    .unwrap()
                    .encode_to_vec(),
            }
        }
    }

    #[tokio::test]
    async fn admits_one_atomic_batch_after_all_scopes_and_charges_distinct_tenants() {
        for path in ["/v1/logs", "/v1/metrics", "/v1/traces"] {
            for encoding in [OtlpWireEncoding::ProtobufJson, OtlpWireEncoding::Protobuf] {
                let inbox = TestInbox::new(AppendBehavior::Success);
                let security = Arc::new(MeteredSecurity::new(2, 1));
                let app = crate::router_with_private_health(
                    inbox.clone(),
                    OtlpReceiverConfig::default(),
                    security.clone(),
                );
                let payload = admission_payload(path, encoding);
                let response = app
                    .clone()
                    .oneshot(authenticated_request(path, encoding, payload.clone()))
                    .await
                    .unwrap();
                assert_success(response, encoding).await;
                assert_eq!(
                    *security.events.lock().unwrap(),
                    ["authorize", "authorize", "authorize", "admit"]
                );
                assert_eq!(security.admitted_scopes.lock().unwrap()[0].len(), 3);
                assert_eq!(security.quotas.lock().unwrap()["tenant-a"], 1);
                assert_eq!(security.quotas.lock().unwrap()["tenant-b"], 0);
                assert_eq!(inbox.batches().len(), 1);
                assert_eq!(inbox.batches()[0].payload, payload);
                let response = app
                    .oneshot(authenticated_request(path, encoding, payload))
                    .await
                    .unwrap();
                assert_eq!(response.headers()[RETRY_AFTER], "17");
                assert_otlp_status(response, StatusCode::TOO_MANY_REQUESTS, 8, encoding).await;
                assert_eq!(
                    security.quotas.lock().unwrap()["tenant-a"],
                    1,
                    "no partial charge"
                );
                assert_eq!(security.admitted_scopes.lock().unwrap().len(), 2);
                assert_eq!(inbox.append_calls.load(Ordering::SeqCst), 1);
            }
        }
    }

    #[tokio::test]
    async fn empty_batches_have_no_invented_tenant_or_charge() {
        let inbox = TestInbox::new(AppendBehavior::Success);
        let security = Arc::new(MeteredSecurity::new(0, 0));
        let app = crate::router_with_private_health(
            inbox.clone(),
            OtlpReceiverConfig::default(),
            security.clone(),
        );
        for path in ["/v1/logs", "/v1/metrics", "/v1/traces"] {
            for encoding in [OtlpWireEncoding::ProtobufJson, OtlpWireEncoding::Protobuf] {
                let payload = if encoding == OtlpWireEncoding::ProtobufJson {
                    b"{}".to_vec()
                } else {
                    vec![]
                };
                assert_success(
                    app.clone()
                        .oneshot(authenticated_request(path, encoding, payload))
                        .await
                        .unwrap(),
                    encoding,
                )
                .await;
            }
        }
        assert_eq!(*security.events.lock().unwrap(), vec!["admit"; 6]);
        assert!(
            security
                .admitted_scopes
                .lock()
                .unwrap()
                .iter()
                .all(Vec::is_empty)
        );
        assert!(
            security
                .quotas
                .lock()
                .unwrap()
                .values()
                .all(|quota| *quota == 0)
        );
        assert_eq!(inbox.append_calls.load(Ordering::SeqCst), 6);
    }

    #[tokio::test]
    async fn admission_unavailability_is_sanitized_and_never_appends() {
        for encoding in [OtlpWireEncoding::ProtobufJson, OtlpWireEncoding::Protobuf] {
            let inbox = TestInbox::new(AppendBehavior::Success);
            let mut security = MeteredSecurity::new(1, 1);
            security.unavailable = true;
            let security = Arc::new(security);
            let app = crate::router_with_private_health(
                inbox.clone(),
                OtlpReceiverConfig::default(),
                security.clone(),
            );
            let response = app
                .oneshot(authenticated_request(
                    "/v1/logs",
                    encoding,
                    admission_payload("/v1/logs", encoding),
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(response.headers()[CONTENT_TYPE], encoding.media_type());
            assert!(!response.headers().contains_key(RETRY_AFTER));
            let body = to_bytes(response.into_body(), 4096).await.unwrap();
            let status = if encoding == OtlpWireEncoding::Protobuf {
                RpcStatus::decode(body).unwrap()
            } else {
                let value: Value = serde_json::from_slice(&body).unwrap();
                RpcStatus {
                    code: value["code"].as_i64().unwrap() as i32,
                    message: value["message"].as_str().unwrap().into(),
                }
            };
            assert_eq!(status.code, 14);
            assert_eq!(
                status.message,
                "The request admission authority is unavailable."
            );
            assert_eq!(inbox.append_calls.load(Ordering::SeqCst), 0);
            assert_eq!(security.quotas.lock().unwrap()["tenant-a"], 1);
        }
    }

    #[tokio::test]
    async fn validation_and_authorization_failures_never_admit_or_append() {
        for case in [
            "authentication",
            "hidden",
            "forbidden",
            "dependency",
            "scope",
            "body",
            "size",
        ] {
            let inbox = TestInbox::new(AppendBehavior::Success);
            let mut security = MeteredSecurity::new(1, 1);
            security.access = match case {
                "hidden" => super::Access::Hidden,
                "forbidden" => super::Access::Forbidden,
                _ => super::Access::Allowed,
            };
            security.authorization_unavailable = case == "dependency";
            let security = Arc::new(security);
            let config = if case == "size" {
                OtlpReceiverConfig::new(2).unwrap()
            } else {
                OtlpReceiverConfig::default()
            };
            let app = crate::router_with_private_health(inbox.clone(), config, security.clone());
            let mut payload = admission_payload("/v1/logs", OtlpWireEncoding::ProtobufJson);
            if case == "scope" {
                let mut value: Value = serde_json::from_slice(&payload).unwrap();
                value["resourceLogs"][2]["resource"] = serde_json::json!({});
                payload = serde_json::to_vec(&value).unwrap();
            } else if case == "body" {
                payload = b"{".to_vec();
            }
            let mut input =
                authenticated_request("/v1/logs", OtlpWireEncoding::ProtobufJson, payload);
            if case == "authentication" {
                input.headers_mut().remove("authorization");
            }
            let response = app.oneshot(input).await.unwrap();
            let expected = match case {
                "authentication" => StatusCode::UNAUTHORIZED,
                "hidden" => StatusCode::NOT_FOUND,
                "forbidden" => StatusCode::FORBIDDEN,
                "dependency" => StatusCode::SERVICE_UNAVAILABLE,
                "size" => StatusCode::PAYLOAD_TOO_LARGE,
                _ => StatusCode::BAD_REQUEST,
            };
            assert_eq!(response.status(), expected, "{case}");
            assert!(!response.headers().contains_key(RETRY_AFTER));
            assert!(
                security.admitted_scopes.lock().unwrap().is_empty(),
                "{case}"
            );
            if matches!(case, "authentication" | "scope" | "body" | "size") {
                assert!(security.events.lock().unwrap().is_empty(), "{case}");
            }
            assert_eq!(inbox.append_calls.load(Ordering::SeqCst), 0, "{case}");
            assert!(
                security
                    .quotas
                    .lock()
                    .unwrap()
                    .values()
                    .all(|quota| *quota == 1)
            );
        }
    }

    #[tokio::test]
    async fn accepted_attempts_are_not_refunded_after_append_failure_or_cancellation() {
        for behavior in [AppendBehavior::Capacity, AppendBehavior::Unavailable] {
            let inbox = TestInbox::new(behavior);
            let security = Arc::new(MeteredSecurity::new(2, 2));
            let app = crate::router_with_private_health(
                inbox.clone(),
                OtlpReceiverConfig::default(),
                security.clone(),
            );
            for remaining in [1, 0] {
                let response = app
                    .clone()
                    .oneshot(authenticated_request(
                        "/v1/logs",
                        OtlpWireEncoding::ProtobufJson,
                        mixed_authority_logs_json().to_vec(),
                    ))
                    .await
                    .unwrap();
                assert_eq!(
                    response.status(),
                    match behavior {
                        AppendBehavior::Capacity => StatusCode::TOO_MANY_REQUESTS,
                        _ => StatusCode::SERVICE_UNAVAILABLE,
                    }
                );
                assert_eq!(security.quotas.lock().unwrap()["tenant-a"], remaining);
                assert_eq!(security.quotas.lock().unwrap()["tenant-b"], remaining);
            }
            assert_eq!(inbox.append_calls.load(Ordering::SeqCst), 2);
        }
        let inbox = TestInbox::blocking();
        let security = Arc::new(MeteredSecurity::new(1, 1));
        let app = crate::router_with_private_health(
            inbox.clone(),
            OtlpReceiverConfig::default(),
            security.clone(),
        );
        let pending = tokio::spawn(app.oneshot(authenticated_request(
            "/v1/logs",
            OtlpWireEncoding::ProtobufJson,
            mixed_authority_logs_json().to_vec(),
        )));
        inbox.append_started.notified().await;
        assert!(!pending.is_finished(), "no acknowledgement before append");
        pending.abort();
        assert!(pending.await.unwrap_err().is_cancelled());
        assert!(
            security
                .quotas
                .lock()
                .unwrap()
                .values()
                .all(|quota| *quota == 0)
        );
        assert!(inbox.batches().is_empty());
    }

    #[async_trait]
    impl flaggo_service_hosting::RequestSecurity for ScopeSecurity {
        async fn authenticate(
            &self,
            headers: &axum::http::HeaderMap,
        ) -> Result<flaggo_service_hosting::Principal, super::SecurityError> {
            if headers
                .get("authorization")
                .is_some_and(|value| value == "Bearer test-key")
            {
                Ok(flaggo_service_hosting::Principal {
                    subject: "producer-a".into(),
                })
            } else {
                Err(super::SecurityError::Unauthenticated {
                    challenge: axum::http::HeaderValue::from_static("Bearer"),
                })
            }
        }

        async fn authorize(
            &self,
            _: &flaggo_service_hosting::Principal,
            scope: &flaggo_contract::ResourceScope,
            name: Option<&str>,
            operation: super::Operation,
        ) -> Result<super::Access, super::SecurityError> {
            assert_eq!(operation, super::Operation::IngestOtlp);
            assert!(name.is_none());
            Ok(if scope.tenant == "tenant-a" {
                super::Access::Allowed
            } else {
                self.0
            })
        }
    }

    #[tokio::test]
    async fn authenticates_and_authorizes_every_resource_before_atomic_append() {
        use super::Access;
        for (access, expected) in [
            (Access::Hidden, StatusCode::NOT_FOUND),
            (Access::Forbidden, StatusCode::FORBIDDEN),
            (Access::Allowed, StatusCode::OK),
        ] {
            let inbox = TestInbox::new(AppendBehavior::Success);
            let app = router(
                inbox.clone(),
                OtlpReceiverConfig::default(),
                RawOtlpInboxLimits::default(),
                Arc::new(ScopeSecurity(access)),
            );
            let response = app
                .clone()
                .oneshot(request(
                    "/v1/logs",
                    Some("application/json"),
                    None,
                    mixed_authority_logs_json().to_vec(),
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
            assert_eq!(response.headers()["www-authenticate"], "Bearer");
            assert!(inbox.batches().is_empty());

            let mut input = request(
                "/v1/logs",
                Some("application/json"),
                Some("gzip"),
                gzip(mixed_authority_logs_json()),
            );
            input.headers_mut().insert(
                "authorization",
                axum::http::HeaderValue::from_static("Bearer test-key"),
            );
            let response = app.oneshot(input).await.unwrap();
            assert_eq!(response.status(), expected);
            let batches = inbox.batches();
            if access == Access::Allowed {
                assert_eq!(batches.len(), 1);
                assert_eq!(batches[0].payload, mixed_authority_logs_json());
                assert_eq!(batches[0].authorization.producer(), "producer-a");
                assert_eq!(batches[0].authorization.scopes().len(), 2);
            } else {
                assert!(
                    batches.is_empty(),
                    "A forbidden Resource must reject the entire batch"
                );
            }
        }
    }

    #[tokio::test]
    async fn missing_or_ambiguous_scope_rejects_the_entire_batch() {
        let inbox = TestInbox::new(AppendBehavior::Success);
        for mutation in ["missing", "duplicate", "non-string"] {
            let mut value: Value = serde_json::from_slice(mixed_authority_logs_json()).unwrap();
            let attributes = value["resourceLogs"][1]["resource"]["attributes"]
                .as_array_mut()
                .unwrap();
            match mutation {
                "missing" => {
                    attributes.remove(0);
                }
                "duplicate" => attributes.push(attributes[0].clone()),
                _ => attributes[0]["value"] = serde_json::json!({"intValue":"1"}),
            }
            let response = send(
                inbox.clone(),
                OtlpReceiverConfig::default(),
                "/v1/logs",
                Some("application/json"),
                None,
                serde_json::to_vec(&value).unwrap(),
            )
            .await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert!(inbox.batches().is_empty());
        }
    }
}
