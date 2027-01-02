//! Bounded JSON admin endpoints for upstream inspection and runtime drain control.
use bytes::Bytes;
use gatel_engine::{App, DrainError};
use http::{Request, Response, StatusCode, header};
use http_body::Body;
use http_body_util::Full;

use super::{method_not_allowed, read_bounded_body, reply, single};

pub(super) const MAX_JSON_BODY: usize = 16 * 1024;
const MAX_JSON_FRAMES: usize = 1024;

pub(super) fn list(app: &App) -> Response<Full<Bytes>> {
    let upstreams: Vec<serde_json::Value> = app
        .upstreams_status()
        .into_iter()
        .map(|upstream| {
            let endpoints: Vec<serde_json::Value> = upstream
                .endpoints
                .into_iter()
                .map(|endpoint| {
                    serde_json::json!({
                        "id": endpoint.id,
                        "health": endpoint.health,
                        "eligible": endpoint.eligible,
                        "ejected": endpoint.ejected,
                        "in_flight": endpoint.in_flight,
                        "weight": endpoint.weight,
                    })
                })
                .collect();
            serde_json::json!({
                "name": upstream.name,
                "ready": upstream.ready,
                "in_flight": upstream.in_flight,
                "active_health": upstream.active_health,
                "passive_health": upstream.passive_health,
                "endpoints": endpoints,
            })
        })
        .collect();
    json_reply(serde_json::json!({
        "schema_version": 1,
        "upstreams": upstreams,
    }))
}

pub(super) async fn mutate<B>(app: &App, request: Request<B>, drain: bool) -> Response<Full<Bytes>>
where
    B: Body<Data = Bytes> + Unpin,
{
    if request.method() != http::Method::POST {
        return method_not_allowed("POST");
    }
    let headers = request.headers();
    if !single(headers, header::CONTENT_TYPE).is_some_and(is_json_content_type)
        || headers.contains_key(header::CONTENT_ENCODING)
    {
        return reply(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "expected unencoded application/json",
        );
    }
    let body = match read_bounded_body(request, MAX_JSON_BODY, MAX_JSON_FRAMES).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let (upstream, endpoint) = match parse_target(&body) {
        Ok(target) => target,
        Err(message) => return reply(StatusCode::BAD_REQUEST, message),
    };
    let outcome = if drain {
        app.drain_endpoint(&upstream, &endpoint)
    } else {
        app.undrain_endpoint(&upstream, &endpoint)
    };
    match outcome {
        Ok(status) => json_reply(serde_json::json!({
            "schema_version": 1,
            "upstream": status.upstream,
            "endpoint": status.endpoint,
            "health": status.health,
            "changed": status.changed,
            "in_flight": status.in_flight,
        })),
        Err(DrainError::UpstreamNotFound) => reply(StatusCode::NOT_FOUND, "upstream not found"),
        Err(DrainError::EndpointNotFound) => reply(StatusCode::NOT_FOUND, "endpoint not found"),
        Err(DrainError::Closed) => reply(StatusCode::SERVICE_UNAVAILABLE, "admin unavailable"),
    }
}

fn is_json_content_type(value: &str) -> bool {
    match value.split_once(';') {
        None => value.trim().eq_ignore_ascii_case("application/json"),
        Some((media, rest)) => {
            media.trim().eq_ignore_ascii_case("application/json")
                && rest.split_once('=').is_some_and(|(key, val)| {
                    key.trim().eq_ignore_ascii_case("charset")
                        && val.trim().trim_matches('"').eq_ignore_ascii_case("utf-8")
                })
        }
    }
}

fn parse_target(body: &[u8]) -> Result<(String, String), &'static str> {
    let value: serde_json::Value = serde_json::from_slice(body).map_err(|_| "invalid JSON request body")?;
    let Some(object) = value.as_object() else {
        return Err("expected JSON object");
    };
    for key in object.keys() {
        if !matches!(key.as_str(), "upstream" | "endpoint") {
            return Err("unknown request field");
        }
    }
    let Some(upstream) = object.get("upstream").and_then(serde_json::Value::as_str) else {
        return Err("missing string field `upstream`");
    };
    let Some(endpoint) = object.get("endpoint").and_then(serde_json::Value::as_str) else {
        return Err("missing string field `endpoint`");
    };
    if top_level_colons(body) != 2 {
        return Err("duplicate request field");
    }
    if upstream.is_empty() || endpoint.is_empty() {
        return Err("upstream and endpoint must not be empty");
    }
    Ok((upstream.to_owned(), endpoint.to_owned()))
}

fn top_level_colons(bytes: &[u8]) -> usize {
    let mut in_string = false;
    let mut escaped = false;
    let mut colons = 0;
    for &byte in bytes {
        if escaped {
            escaped = false;
            continue;
        }
        if in_string {
            match byte {
                b'\\' => escaped = true,
                b'"' => in_string = false,
                _ => {}
            }
        } else if byte == b'"' {
            in_string = true;
        } else if byte == b':' {
            colons += 1;
        }
    }
    colons
}

fn json_reply(body: serde_json::Value) -> Response<Full<Bytes>> {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::CONNECTION, "close")
        .body(Full::new(Bytes::from(body.to_string())))
        .unwrap()
}

#[cfg(test)]
#[path = "upstreams_tests.rs"]
mod tests;
