//! The standard directive bundle.
//!
//! Each directive here is three small pieces: a struct with
//! `#[derive(FromNode)]` for its configuration, a `DirectiveConfig` impl that
//! says how it hashes and what handler it becomes, and a `Directive` impl
//! carrying its metadata. Nothing in a directive decides its own position in
//! the chain — the phase in its metadata does.

#![forbid(unsafe_code)]

#[cfg(feature = "core")]
pub mod access_log;
#[cfg(feature = "auth")]
pub mod basic_auth;
#[cfg(feature = "core")]
pub mod body_limit;
#[cfg(feature = "cache")]
pub mod cache;
#[cfg(feature = "core")]
pub mod cors;
#[cfg(feature = "compress")]
pub mod encode;
#[cfg(feature = "compress")]
mod encode_metadata;
#[cfg(any(feature = "files", feature = "compress"))]
mod encoding_accept;
#[cfg(feature = "core")]
pub mod error_pages;
#[cfg(feature = "files")]
mod file_body;
#[cfg(feature = "files")]
mod file_encoding;
#[cfg(feature = "files")]
mod file_jobs;
#[cfg(feature = "files")]
mod file_listing;
#[cfg(feature = "files")]
mod file_metadata;
#[cfg(feature = "files")]
use gatel_plugin_runtime::file_path;
#[cfg(feature = "files")]
pub mod file_server;
#[cfg(feature = "core")]
pub mod force_https;
#[cfg(feature = "auth")]
pub mod forward_auth;
#[cfg(feature = "core")]
pub mod headers;
#[cfg(feature = "core")]
pub mod ip_filter;
#[cfg(any(feature = "core", feature = "files"))]
mod local_redirect;
#[cfg(feature = "core")]
pub mod observe;
#[cfg(any(feature = "files", feature = "cache"))]
mod preconditions;
#[cfg(feature = "files")]
pub mod ranges;
#[cfg(feature = "ratelimit")]
pub mod rate_limit;
#[cfg(feature = "core")]
pub mod redirect;
#[cfg(feature = "core")]
pub mod request_id;
#[cfg(feature = "core")]
pub mod respond;
#[cfg(feature = "core")]
pub mod rewrite;
#[cfg(all(
    test,
    any(feature = "core", feature = "files", feature = "auth", feature = "ratelimit")
))]
pub(crate) mod testing;
#[cfg(feature = "core")]
pub mod timeout;
#[cfg(feature = "core")]
pub mod trailing_slash;
#[cfg(any(feature = "core", feature = "files", feature = "compress", feature = "cache"))]
mod vary;

use gatel_plugin_runtime::Bundle;

/// Mark this response as one the gateway produced rather than one a backend
/// answered with.
///
/// `error-pages` reads it, and so does anything else that has to tell "we
/// refused this" from "the thing behind us said no". Every refusal in this
/// crate sets it; forgetting to costs a custom error page, not correctness.
pub fn generated(depot: &mut salvo_core::Depot) {
    depot.insert_typed(gatel_plugin_runtime::ResponseOrigin::Gateway);
}

#[cfg(any(feature = "core", feature = "cache"))]
#[derive(Debug, Clone, Copy)]
pub(crate) struct RequestDeadline(pub tokio::time::Instant);

#[cfg(feature = "core")]
pub(crate) fn tighten_deadline(depot: &mut salvo_core::Depot, candidate: tokio::time::Instant) {
    let effective = depot
        .get_typed::<RequestDeadline>()
        .ok()
        .map_or(candidate, |existing| existing.0.min(candidate));
    depot.insert_typed(RequestDeadline(effective));
}

#[cfg(feature = "cache")]
pub(crate) fn remaining_budget(depot: &salvo_core::Depot) -> Option<std::time::Duration> {
    depot
        .get_typed::<RequestDeadline>()
        .ok()
        .map(|deadline| deadline.0.saturating_duration_since(tokio::time::Instant::now()))
}

/// The host the client asked for, port and all, or `None` if it did not say.
///
/// One function because there is one answer, and three directives were each
/// reaching for it slightly differently — which is how a cache key and a
/// redirect end up disagreeing about what site a request was for.
///
/// The URI comes first on purpose. HTTP/2 carries the authority there, and a
/// client may send a `host` header as well; when both are present the standard
/// says the authority is the one that counts.
pub fn authority(request: &salvo_core::http::Request) -> Option<&str> {
    if let Some(authority) = request.uri().authority() {
        return Some(authority.as_str());
    }
    request
        .headers()
        .get(salvo_core::http::header::HOST)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// Every directive this crate provides.
pub fn bundle() -> Bundle {
    let bundle = Bundle::new("std", "1");
    #[cfg(feature = "core")]
    let bundle = bundle
        .with(respond::Respond)
        .with(redirect::Redirect)
        .with(headers::Headers)
        .with(access_log::AccessLog)
        .with(request_id::RequestId)
        .with(ip_filter::IpFilter)
        .with(rewrite::Rewrite)
        .with(cors::Cors)
        .with(error_pages::ErrorPages)
        .with(force_https::ForceHttps)
        .with(trailing_slash::TrailingSlash)
        .with(timeout::Timeout)
        .with(body_limit::BodyLimit)
        .with(observe::Metrics)
        .with(observe::Health);
    #[cfg(feature = "auth")]
    let bundle = bundle.with(basic_auth::BasicAuth).with(forward_auth::ForwardAuth);
    #[cfg(feature = "files")]
    let bundle = bundle.with(file_server::FileServerDirective);
    #[cfg(feature = "cache")]
    let bundle = bundle.with(cache::Cache);
    #[cfg(feature = "compress")]
    let bundle = bundle.with(encode::Encode);
    #[cfg(feature = "ratelimit")]
    let bundle = bundle.with(rate_limit::RateLimit);
    bundle
}

#[cfg(test)]
mod tests {
    use gatel_plan::{Registry, Role};

    use super::*;

    #[test]
    fn the_bundle_builds_and_claims_distinct_names() {
        let registry = Registry::builder().bundle(bundle()).build().unwrap();
        let names: Vec<&str> = registry.names().collect();
        assert_eq!(
            names.as_slice(),
            &[
                #[cfg(feature = "core")]
                "access-log",
                #[cfg(feature = "auth")]
                "basic-auth",
                #[cfg(feature = "core")]
                "body-limit",
                #[cfg(feature = "cache")]
                "cache",
                #[cfg(feature = "core")]
                "cors",
                #[cfg(feature = "compress")]
                "encode",
                #[cfg(feature = "core")]
                "error-pages",
                #[cfg(feature = "files")]
                "file-server",
                #[cfg(feature = "core")]
                "force-https",
                #[cfg(feature = "auth")]
                "forward-auth",
                #[cfg(feature = "core")]
                "headers",
                #[cfg(feature = "core")]
                "health",
                #[cfg(feature = "core")]
                "ip-filter",
                #[cfg(feature = "core")]
                "metrics",
                #[cfg(feature = "ratelimit")]
                "rate-limit",
                #[cfg(feature = "core")]
                "redirect",
                #[cfg(feature = "core")]
                "request-id",
                #[cfg(feature = "core")]
                "respond",
                #[cfg(feature = "core")]
                "rewrite",
                #[cfg(feature = "core")]
                "timeout",
                #[cfg(feature = "core")]
                "trailing-slash"
            ] as &[&str]
        );
    }

    #[test]
    fn exactly_the_answering_directives_are_terminals() {
        let registry = Registry::builder().bundle(bundle()).build().unwrap();
        let terminals: Vec<&str> = registry
            .names()
            .filter(|name| registry.get(name).unwrap().meta().role == Role::Terminal)
            .collect();
        assert_eq!(
            terminals.as_slice(),
            &[
                #[cfg(feature = "files")]
                "file-server",
                #[cfg(feature = "core")]
                "health",
                #[cfg(feature = "core")]
                "metrics",
                #[cfg(feature = "core")]
                "redirect",
                #[cfg(feature = "core")]
                "respond"
            ] as &[&str]
        );
    }

    #[test]
    fn only_observation_may_fail_open() {
        let registry = Registry::builder().bundle(bundle()).build().unwrap();
        let open: Vec<&str> = registry
            .names()
            .filter(|name| {
                registry.get(name).unwrap().meta().failure_policy == gatel_plugin_runtime::FailurePolicy::Open
            })
            .collect();
        assert_eq!(
            open.as_slice(),
            if cfg!(feature = "core") {
                &["access-log"][..]
            } else {
                &[]
            }
        );
    }

    #[test]
    fn the_authority_in_the_uri_wins_over_a_host_header() {
        // HTTP/2 puts it in the URI and may carry a `host` header as well.
        // Reading the header first would let the two disagree, and a cache key
        // and a redirect would then be about different sites.
        let mut request = salvo_core::http::Request::default();
        *request.uri_mut() = "https://real.example/path".parse().unwrap();
        request.headers_mut().insert(
            salvo_core::http::header::HOST,
            salvo_core::http::HeaderValue::from_static("other.example"),
        );
        assert_eq!(authority(&request), Some("real.example"));
    }

    #[test]
    fn without_a_uri_authority_the_host_header_answers() {
        let mut request = salvo_core::http::Request::default();
        *request.uri_mut() = "/path".parse().unwrap();
        request.headers_mut().insert(
            salvo_core::http::header::HOST,
            salvo_core::http::HeaderValue::from_static("  example.com:8443  "),
        );
        assert_eq!(authority(&request), Some("example.com:8443"));
    }

    #[test]
    fn a_request_that_names_no_host_says_so() {
        // Rather than answering with an empty string, which every caller would
        // then have to recognise as "none" on its own.
        let request = salvo_core::http::Request::default();
        assert_eq!(authority(&request), None);
    }
}
