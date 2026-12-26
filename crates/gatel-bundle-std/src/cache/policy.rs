//! What may be stored, what may be served, and for how long.
//!
//! Separated from the storage because this is the half that has to be right.
//! A cache that is merely slow is a performance problem; a cache that serves
//! one person's response to another is an incident, and every rule here exists
//! to keep the second from happening. It is therefore written to refuse when
//! it is unsure: not caching is always safe, and every branch that cannot
//! decide returns "no".

use std::time::Duration;

use salvo_core::http::{Request, Response, StatusCode};

use super::control::Control;

/// Statuses a response may be stored under.
///
/// The heuristically cacheable set from RFC 9110, minus the ones that would be
/// wrong or useless here: 206 needs range bookkeeping this does not do, and
/// 304 is an answer about a cache entry rather than one to store.
const CACHEABLE: &[u16] = &[200, 203, 204, 300, 301, 308, 404, 405, 410, 414, 501];

/// Why a request or a response is not cached.
///
/// Carried into the `Cache-Status` header, because "why did this not cache"
/// is the question every cache leaves people asking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// Not a method whose answer can be reused.
    Method,
    /// The client asked for it not to be.
    ClientSaidNo,
    /// The response is not one of the statuses worth storing.
    Status,
    /// The response said `no-store`, `private` or `no-cache`.
    ResponseSaidNo,
    /// The response carries a `Set-Cookie`.
    ///
    /// A shared cache handing one person's cookie to the next is the worst
    /// thing a cache can do, and no header combination is worth the risk of
    /// getting the exception wrong.
    SetsACookie,
    /// The request was authorised, and the response did not say it may still
    /// be shared.
    Authorised,
    /// `Vary: *` means the response depends on something not in the request.
    VariesOnEverything,
    /// Nothing said how long it is good for.
    NoFreshness,
    /// Bigger than one entry is allowed to be.
    TooLarge,
}

impl Refusal {
    /// The `fwd-status`-style token for `Cache-Status`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Refusal::Method => "method",
            Refusal::ClientSaidNo => "request-no-store",
            Refusal::Status => "status",
            Refusal::ResponseSaidNo => "response-no-store",
            Refusal::SetsACookie => "set-cookie",
            Refusal::Authorised => "authorized",
            Refusal::VariesOnEverything => "vary-star",
            Refusal::NoFreshness => "no-freshness",
            Refusal::TooLarge => "too-large",
        }
    }
}

/// Snapshot of the request controls needed for admission and reuse. Parsing
/// and numeric conversion are complete before the cache shard is locked.
pub(super) struct RequestPolicy {
    pub only_if_cached: bool,
    pub cacheable: Result<(), Refusal>,
    pub may_serve: bool,
    max_age: Option<Duration>,
    min_fresh: Duration,
}

impl RequestPolicy {
    pub fn parse(request: &Request) -> Self {
        let parsed = Control::parse(request.headers());
        let valid = parsed.is_ok();
        let control = parsed.unwrap_or_default();
        let cacheable = if !matches!(*request.method(), http::Method::GET | http::Method::HEAD) {
            Err(Refusal::Method)
        } else if !valid || control.no_store {
            Err(Refusal::ClientSaidNo)
        } else {
            Ok(())
        };
        Self {
            only_if_cached: control.only_if_cached,
            cacheable,
            may_serve: cacheable.is_ok() && !control.no_cache && control.max_age != Some(0),
            max_age: control.max_age.map(Duration::from_secs),
            min_fresh: Duration::from_secs(control.min_fresh.unwrap_or_default()),
        }
    }

    /// Request freshness constraints apply to total age, including origin age.
    pub fn accepts(&self, entry: &super::store::Entry) -> bool {
        let age = entry.current_age();
        self.max_age.is_none_or(|max| age <= max) && age.saturating_add(self.min_fresh) < entry.ttl
    }
}

/// How long a response may be reused, or why it may not be stored.
///
/// `default_ttl` is what the configuration says to do with a response that
/// gives no freshness of its own. `None` means "then do not store it", which
/// is the default and is what nginx does without `proxy_cache_valid`.
pub fn freshness(
    request: &Request,
    response: &Response,
    default_ttl: Option<Duration>,
) -> Result<Duration, Refusal> {
    let status = response.status_code.unwrap_or(StatusCode::OK).as_u16();
    if !CACHEABLE.contains(&status) {
        return Err(Refusal::Status);
    }

    let headers = response.headers();
    let control = Control::parse(headers).map_err(|_| Refusal::ResponseSaidNo)?;

    if control.no_store || control.private || control.no_cache {
        return Err(Refusal::ResponseSaidNo);
    }
    if headers.contains_key(http::header::SET_COOKIE) {
        return Err(Refusal::SetsACookie);
    }
    if crate::vary::names(headers).iter().any(|name| name == "*") {
        return Err(Refusal::VariesOnEverything);
    }

    // A response to an authorised request is private unless it says otherwise.
    // RFC 9111 allows a few more directives here; `public` and `s-maxage` are
    // the two that unambiguously mean "a shared cache may keep this".
    if request.headers().contains_key(http::header::AUTHORIZATION)
        && !control.public
        && control.s_maxage.is_none()
    {
        return Err(Refusal::Authorised);
    }

    // A shared cache prefers `s-maxage`, then `max-age`, then `Expires`.
    if let Some(seconds) = control.s_maxage.or(control.max_age) {
        return if seconds == 0 {
            Err(Refusal::NoFreshness)
        } else {
            Ok(Duration::from_secs(seconds))
        };
    }
    // An invalid Expires value means the response is already stale. Only
    // an absent field allows a fallback lifetime (RFC 9111 section 5.3).
    if response.headers().contains_key(http::header::EXPIRES) {
        return expires_in(response)
            .filter(|lifetime| !lifetime.is_zero())
            .ok_or(Refusal::NoFreshness);
    }

    default_ttl.ok_or(Refusal::NoFreshness)
}

/// `Expires` against `Date`, which is how long the origin says it has left.
///
/// Both are read from the response rather than using the local clock, so a
/// gateway whose clock is off by a minute does not shorten or extend every
/// lifetime by a minute.
fn expires_in(response: &Response) -> Option<Duration> {
    let headers = response.headers();
    let mut values = headers.get_all(http::header::EXPIRES).iter();
    let expires = http_date(values.next()?.to_str().ok()?)?;
    if values.next().is_some() {
        return None;
    }
    let date = header(headers, http::header::DATE)
        .and_then(http_date)
        .unwrap_or_else(now_seconds);
    Some(Duration::from_secs(expires.saturating_sub(date)))
}

/// The header names a stored entry has to match on, from `Vary`.
///
/// Lower-cased and sorted, so two responses that name the same headers in a
/// different order produce the same key.
pub fn vary_on(response: &Response) -> Vec<String> {
    crate::vary::names(response.headers())
}

fn header(headers: &http::HeaderMap, name: http::HeaderName) -> Option<&str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

fn now_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or(0)
}

/// Bounded HTTP-date parsing, including the obsolete HTTP wire formats.
fn http_date(text: &str) -> Option<u64> {
    httpdate::parse_http_date(text)
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(method: http::Method, headers: &[(&str, &str)]) -> Request {
        let mut request = Request::default();
        *request.method_mut() = method;
        for (name, value) in headers {
            request.headers_mut().insert(
                http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                http::HeaderValue::from_str(value).unwrap(),
            );
        }
        request
    }

    fn response(status: u16, headers: &[(&str, &str)]) -> Response {
        let mut response = Response::new();
        response.status_code(StatusCode::from_u16(status).unwrap());
        for (name, value) in headers {
            response.headers_mut().insert(
                http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                http::HeaderValue::from_str(value).unwrap(),
            );
        }
        response
    }

    fn plain() -> Request {
        request(http::Method::GET, &[])
    }

    #[test]
    fn only_methods_whose_answer_can_be_reused() {
        assert!(
            RequestPolicy::parse(&request(http::Method::GET, &[]))
                .cacheable
                .is_ok()
        );
        assert!(
            RequestPolicy::parse(&request(http::Method::HEAD, &[]))
                .cacheable
                .is_ok()
        );
        for method in [http::Method::POST, http::Method::PUT, http::Method::DELETE] {
            assert_eq!(
                RequestPolicy::parse(&request(method, &[])).cacheable,
                Err(Refusal::Method)
            );
        }
    }

    #[test]
    fn a_response_that_says_how_long_is_stored_for_that_long() {
        let fresh = freshness(
            &plain(),
            &response(200, &[("cache-control", "max-age=300")]),
            None,
        );
        assert_eq!(fresh, Ok(Duration::from_secs(300)));
    }

    #[test]
    fn a_shared_cache_prefers_s_maxage() {
        // It exists precisely to tell a shared cache something different from
        // what a browser is told.
        let fresh = freshness(
            &plain(),
            &response(200, &[("cache-control", "max-age=60, s-maxage=600")]),
            None,
        );
        assert_eq!(fresh, Ok(Duration::from_secs(600)));
    }

    #[test]
    fn a_response_that_says_nothing_is_not_stored_unless_told() {
        assert_eq!(
            freshness(&plain(), &response(200, &[]), None),
            Err(Refusal::NoFreshness)
        );
        assert_eq!(
            freshness(&plain(), &response(200, &[]), Some(Duration::from_secs(30))),
            Ok(Duration::from_secs(30))
        );
    }

    #[test]
    fn a_response_that_says_no_is_never_stored_however_it_says_it() {
        for said in ["no-store", "private", "no-cache", "public, no-store"] {
            assert_eq!(
                freshness(
                    &plain(),
                    &response(200, &[("cache-control", said)]),
                    Some(Duration::from_secs(60)),
                ),
                Err(Refusal::ResponseSaidNo),
                "{said}"
            );
        }
    }

    #[test]
    fn a_response_that_sets_a_cookie_is_never_stored() {
        // The worst thing a shared cache can do is hand one person's session
        // to the next, and no header combination is worth the risk of getting
        // the exception wrong.
        assert_eq!(
            freshness(
                &plain(),
                &response(
                    200,
                    &[("cache-control", "public, max-age=600"), ("set-cookie", "s=1")]
                ),
                None,
            ),
            Err(Refusal::SetsACookie)
        );
    }

    #[test]
    fn an_authorised_request_is_private_unless_the_response_says_otherwise() {
        let authorised = request(http::Method::GET, &[("authorization", "Bearer x")]);
        assert_eq!(
            freshness(
                &authorised,
                &response(200, &[("cache-control", "max-age=600")]),
                None
            ),
            Err(Refusal::Authorised)
        );
        // `public` and `s-maxage` are the two that unambiguously permit it.
        assert!(
            freshness(
                &authorised,
                &response(200, &[("cache-control", "public, max-age=600")]),
                None
            )
            .is_ok()
        );
        assert!(
            freshness(
                &authorised,
                &response(200, &[("cache-control", "s-maxage=600")]),
                None
            )
            .is_ok()
        );
    }

    #[test]
    fn vary_star_means_nothing_can_be_matched_on() {
        assert_eq!(
            freshness(
                &plain(),
                &response(200, &[("cache-control", "max-age=600"), ("vary", "*")]),
                None
            ),
            Err(Refusal::VariesOnEverything)
        );
    }

    #[test]
    fn a_status_that_is_not_worth_keeping_is_not_kept() {
        for status in [201, 206, 302, 304, 500, 502, 503] {
            assert_eq!(
                freshness(
                    &plain(),
                    &response(status, &[("cache-control", "max-age=600")]),
                    None
                ),
                Err(Refusal::Status),
                "{status}"
            );
        }
    }

    #[test]
    fn max_age_zero_is_not_freshness() {
        assert_eq!(
            freshness(
                &plain(),
                &response(200, &[("cache-control", "max-age=0")]),
                Some(Duration::from_secs(60))
            ),
            Err(Refusal::NoFreshness),
            "a response saying it is already stale must not be revived by a default"
        );
    }

    #[test]
    fn default_ttl_does_not_revive_invalid_or_ambiguous_expires() {
        let default = Some(Duration::from_secs(60));
        for expires in ["0", "invalid", ""] {
            let res = response(200, &[("expires", expires)]);
            assert_eq!(freshness(&plain(), &res, default), Err(Refusal::NoFreshness));
        }
        let mut res = response(200, &[("date", "Sun, 06 Nov 1994 08:49:37 GMT")]);
        assert_eq!(freshness(&plain(), &res, default), Ok(Duration::from_secs(60)));
        let future = http::HeaderValue::from_static("Sun, 06 Nov 1994 09:49:37 GMT");
        res.headers_mut().append("expires", future.clone());
        assert_eq!(freshness(&plain(), &res, default), Ok(Duration::from_secs(3600)));
        res.headers_mut().append("expires", future);
        assert_eq!(freshness(&plain(), &res, default), Err(Refusal::NoFreshness));
        res.headers_mut()
            .insert("cache-control", "max-age=10".parse().unwrap());
        assert_eq!(freshness(&plain(), &res, default), Ok(Duration::from_secs(10)));
    }

    #[test]
    fn expires_is_measured_against_the_responses_own_date() {
        // Against `Date` rather than the local clock, so a gateway whose clock
        // is a minute out does not shorten every lifetime by a minute.
        let fresh = freshness(
            &plain(),
            &response(
                200,
                &[
                    ("date", "Sun, 06 Nov 1994 08:49:37 GMT"),
                    ("expires", "Sun, 06 Nov 1994 09:49:37 GMT"),
                ],
            ),
            None,
        );
        assert_eq!(fresh, Ok(Duration::from_secs(3600)));
    }

    #[test]
    fn an_expires_in_the_past_is_not_freshness() {
        assert_eq!(
            freshness(
                &plain(),
                &response(
                    200,
                    &[
                        ("date", "Sun, 06 Nov 1994 08:49:37 GMT"),
                        ("expires", "Sun, 06 Nov 1994 08:49:37 GMT"),
                    ],
                ),
                None,
            ),
            Err(Refusal::NoFreshness)
        );
    }

    #[test]
    fn a_client_can_refuse_the_cache() {
        assert_eq!(
            RequestPolicy::parse(&request(http::Method::GET, &[("cache-control", "no-store")])).cacheable,
            Err(Refusal::ClientSaidNo)
        );
        assert!(
            !RequestPolicy::parse(&request(http::Method::GET, &[("cache-control", "no-cache")])).may_serve
        );
        assert!(RequestPolicy::parse(&plain()).may_serve);
    }

    #[test]
    fn vary_names_are_normalised_so_one_order_is_one_key() {
        assert_eq!(
            vary_on(&response(200, &[("vary", "Accept-Encoding, Accept")])),
            vec!["accept".to_string(), "accept-encoding".to_string()]
        );
        assert!(vary_on(&response(200, &[])).is_empty());
    }

    #[test]
    fn http_dates_parse_or_are_ignored() {
        assert_eq!(http_date("Thu, 01 Jan 1970 00:00:00 GMT"), Some(0));
        assert_eq!(http_date("Sun, 06 Nov 1994 08:49:37 GMT"), Some(784111777));
        // A leap year, which an off-by-one in the month table would get wrong.
        assert_eq!(http_date("Tue, 29 Feb 2000 00:00:00 GMT"), Some(951782400));
        // The obsolete forms are not parsed, and must not be half-parsed.
        assert_eq!(http_date("Sunday, 06-Nov-94 08:49:37 GMT"), Some(784111777));
        assert_eq!(http_date("nonsense"), None);
        assert_eq!(http_date("Sun, 06 Nov 18446744073709551615 08:49:37 GMT"), None);
        assert_eq!(http_date("Sun, 32 Nov 1994 08:49:37 GMT"), None);
    }
}
