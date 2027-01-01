//! Routing and the middleware chain.
//!
//! Gatel defines priority at compile time. Salvo runs the corresponding
//! Router tree, including middleware and terminals. The linear resolver is
//! also the reference for spellings whose segment boundaries differ.

mod filesystem;
mod forwarded;
mod resolve;
mod router;
use std::net::IpAddr;
use std::sync::Arc;

pub use filesystem::FilePredicate;
use gatel_model::ResourceId;
use gatel_observe::metrics::{Listener as ListenerMetrics, Route as RouteMetrics};
use gatel_plan::{HeaderLookup, HostMatch, MatchContext, Matcher, MethodMatch, PathMatch};
use gatel_plugin_runtime::RequestMatch;
use router::Target;
use salvo_core::http::{Request, Response, StatusCode};
use salvo_core::{Depot, FlowCtrl, Handler, async_trait};

/// One route, with its chain already built into handlers.
pub struct PreparedRoute {
    pub id: ResourceId,
    pub execution: gatel_plugin_runtime::ExecutionIdentity,
    pub path: PathMatch,
    pub methods: MethodMatch,
    pub matchers: Vec<Matcher>,
    pub filesystem: Option<FilePredicate>,
    /// Middleware in execution order, with the terminal last. Built once per
    /// generation; a request never assembles a chain.
    pub chain: Vec<Arc<dyn Handler>>,
    pub terminal_name: &'static str,
    /// Resolved once, during prepare. The request path holds this handle and
    /// has no way to name a different one.
    pub metrics: Arc<RouteMetrics>,
}

impl std::fmt::Debug for PreparedRoute {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedRoute")
            .field("id", &self.id.name())
            .field("path", &self.path.describe())
            .field("methods", &self.methods.describe())
            .field("chain", &self.chain.len())
            .finish()
    }
}

pub struct PreparedSite {
    pub fallback_execution: gatel_plugin_runtime::ExecutionIdentity,
    pub id: ResourceId,
    pub host: HostMatch,
    pub routes: Vec<PreparedRoute>,
    /// The site's own directives, plus a terminal that writes the 404, for a
    /// request that reached this site and matched none of its routes.
    ///
    /// A site-wide `access-log` should see a request to an unknown path — those
    /// are the ones worth seeing — and a site-wide `error-pages` should be able
    /// to cover its own not-found.
    pub fallback: Vec<Arc<dyn Handler>>,
}

impl PreparedSite {
    fn identity(&self, route: Option<&PreparedRoute>) -> Arc<RequestMatch> {
        Arc::new(RequestMatch {
            site: self.id.name().to_owned(),
            route: route.map(|route| route.id.name().to_owned()),
            execution: route.map_or(self.fallback_execution, |route| route.execution),
        })
    }
}

impl std::fmt::Debug for PreparedSite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedSite")
            .field("id", &self.id.name())
            .field("host", &self.host.describe())
            .field("routes", &self.routes)
            .field("fallback", &self.fallback.len())
            .finish()
    }
}

/// The route table for one listener, most specific first.
#[derive(Debug)]
pub struct Dispatcher {
    pub sites: Vec<PreparedSite>,
    /// Whether this listener terminates TLS, which `match tls=` reads.
    pub tls: bool,
    /// Networks whose forwarding headers are believed.
    pub trusted_proxies: Vec<(IpAddr, u8)>,
    /// The largest request body anything behind this listener will read.
    pub max_body: u64,
    /// Outstanding ACME challenges, answered before anything else looks at the
    /// request.
    pub challenges: Arc<gatel_tls::Challenges>,
    pub metrics: Arc<ListenerMetrics>,
}

/// Why a request did not reach a terminal, so the two cases can be told apart
/// in a log instead of both showing as 404.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoRoute {
    /// No site claims this host.
    UnknownHost,
    /// The site exists but no route matched.
    NoMatch,
}

/// What routing found when it did not find a route.
///
/// The site is carried out, because a request that reached a site is still that
/// site's: its directives should see it even though none of its routes claimed
/// it.
#[derive(Debug)]
pub enum NoMatch<'a> {
    /// The bounded file worker pool could not admit a required probe.
    Unavailable,
    Misdirected,
    /// The URI cannot have an unambiguous decoded routing identity.
    InvalidPath,
    /// No site claims this host, so no site's directives apply.
    Host,
    /// This site claims the host, but none of its routes matched.
    Site(&'a PreparedSite),
}

#[derive(Clone)]
pub(crate) struct TlsSite(pub Arc<gatel_model::ResourceId>);

struct SalvoHeaders<'a>(&'a Request);

impl HeaderLookup for SalvoHeaders<'_> {
    fn get(&self, name: &str) -> Option<&str> {
        self.0.headers().get(name).and_then(|value| value.to_str().ok())
    }

    fn cookie(&self, name: &str) -> Option<&str> {
        // A client may split the cookie list across fields. As with a
        // single field, the first pair with the requested name wins.
        self.0
            .headers()
            .get_all("cookie")
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|field| field.split(';'))
            .find_map(|pair| {
                let (key, value) = pair.split_once('=')?;
                (key.trim() == name).then_some(value.trim())
            })
    }
}

impl Dispatcher {
    /// The address to attribute the request to.
    ///
    /// A forwarding header is only believed when the immediate peer is a
    /// configured trusted proxy; otherwise any client could choose its own
    /// address and defeat every ip-based decision. All `X-Forwarded-For` header
    /// fields are walked from right to left, skipping trusted proxy hops so
    /// neither multi-header injection nor multi-hop proxy chains can spoof the
    /// client IP.
    pub fn client_ip(&self, request: &Request) -> Option<IpAddr> {
        let peer = peer_ip(request)?;
        if !is_trusted(peer, &self.trusted_proxies) {
            return Some(peer);
        }
        if !request.headers().contains_key("x-forwarded-for") {
            if request.headers().contains_key("forwarded") {
                return Some(forwarded::client_ip(
                    request.headers(),
                    peer,
                    &self.trusted_proxies,
                ));
            }
            return Some(peer);
        }
        let mut last_trusted = peer;
        for header in request.headers().get_all("x-forwarded-for").iter().rev() {
            let Ok(text) = header.to_str() else {
                return Some(last_trusted);
            };
            for entry in text.rsplit(',') {
                let trimmed = entry.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(parsed) = trimmed.parse::<IpAddr>() else {
                    return Some(last_trusted);
                };
                let canonical = parsed.to_canonical();
                if is_trusted(canonical, &self.trusted_proxies) {
                    last_trusted = canonical;
                    continue;
                }
                return Some(canonical);
            }
        }
        Some(last_trusted)
    }
}

/// Whether an address is one the configuration lets speak for somebody else.
///
/// Shared with the accept loop, which asks the same question about a PROXY
/// header before there is a request to ask it about.
pub fn is_trusted(address: IpAddr, trusted: &[(IpAddr, u8)]) -> bool {
    let canonical = address.to_canonical();
    trusted
        .iter()
        .any(|(network, prefix)| gatel_plan::ip_in_network(canonical, *network, *prefix))
}

fn peer_ip(request: &Request) -> Option<IpAddr> {
    request
        .remote_addr()
        .clone()
        .into_std()
        .map(|address| address.ip().to_canonical())
}

/// The host a request is for: the `Host` header, or the authority for
/// HTTP/2, lowercased and without the port.
pub fn request_host(request: &Request) -> String {
    if let Some(cached) = request.extensions().get::<crate::proxy::ValidatedAuthority>() {
        return cached.host_str().map(str::to_ascii_lowercase).unwrap_or_default();
    }
    crate::proxy::validate_request_authority(request.uri(), request.headers())
        .ok()
        .flatten()
        .map(|a| {
            a.host()
                .trim_start_matches('[')
                .trim_end_matches(']')
                .to_ascii_lowercase()
        })
        .unwrap_or_default()
}

pub(super) fn cache_authority(request: &mut Request) -> Result<&str, &'static str> {
    if request
        .extensions()
        .get::<crate::proxy::ValidatedAuthority>()
        .is_none()
    {
        let parsed = crate::proxy::validate_request_authority(request.uri(), request.headers());
        request
            .extensions_mut()
            .insert(crate::proxy::ValidatedAuthority(parsed));
    }
    peek_cached_host(request)
}

pub(super) fn peek_cached_host(request: &Request) -> Result<&str, &'static str> {
    request
        .extensions()
        .get::<crate::proxy::ValidatedAuthority>()
        .expect("validated authority cached on request")
        .host_str()
}

/// What Gatel answers when no route claimed the request.
///
/// Deliberately not Salvo's default catcher page: the body of a 404 is part of
/// what a gateway promises, and must not change with a dependency.
pub fn write_not_found(response: &mut Response, reason: NoRoute) {
    response.status_code(StatusCode::NOT_FOUND);
    let _ = response.write_body(match reason {
        NoRoute::UnknownHost => "404 no site is configured for this host\n",
        NoRoute::NoMatch => "404 no route matched\n",
    });
}

struct Selected<'a> {
    chain: &'a [Arc<dyn Handler>],
    measure: Option<crate::measure::Measure>,
    is_proxy: bool,
}

impl Dispatcher {
    async fn select_chain<'a>(
        &'a self,
        request: &mut Request,
        depot: &mut Depot,
        response: &mut Response,
        context: &mut gatel_plugin_runtime::RequestContext,
        entry: Option<&router::Enter>,
    ) -> Option<Selected<'a>> {
        // Before routing, and before every guard. A certificate authority
        // asking for a challenge is not a visitor: `force-https` must not
        // redirect it, a rate limit must not refuse it, and no route needs to
        // exist for it. It is answered here or nowhere.
        if let Some(answer) = self.challenges.answer_for_path(request.uri().path()) {
            response.headers_mut().insert(
                http::header::CONTENT_TYPE,
                http::HeaderValue::from_static("application/octet-stream"),
            );
            let _ = response.write_body(answer);
            return None;
        }

        if cache_authority(request).is_err() {
            self.metrics.unmatched_requests.increment();
            depot.insert_typed(gatel_plugin_runtime::ResponseOrigin::Gateway);
            response.status_code(StatusCode::BAD_REQUEST);
            let _ = response.write_body("400 invalid or conflicting host authority\n");
            return None;
        }

        // Before routing, because the limit belongs to the listener rather than
        // to whichever route happens to claim the request, and because a client
        // that declared too much should be told so without reading a byte.
        gatel_plugin_runtime::RequestBodyLimit::install(depot, self.max_body);
        if let crate::body::Declared::TooLarge(declared) = crate::body::limit(request, self.max_body) {
            self.metrics.unmatched_requests.increment();
            response.status_code(StatusCode::PAYLOAD_TOO_LARGE);
            depot.insert_typed(gatel_plugin_runtime::ResponseOrigin::Gateway);
            let _ = response.write_body(format!(
                "413 request body of {declared} bytes is larger than the {} byte limit\n",
                self.max_body
            ));
            return None;
        }

        // No route means no series to attribute a request to, and a path is
        // not a label, so an unmatched request is counted on the listener.
        let target = entry.map(|e| e.target);
        let identity = entry.and_then(|e| e.identity.clone());
        let result = match target {
            Some(target) => {
                let host = peek_cached_host(request).unwrap_or_default();
                self.selected_route(request, host, target)
            }
            None => {
                let authority = request
                    .extensions()
                    .get::<crate::proxy::ValidatedAuthority>()
                    .and_then(|cached| cached.0.as_ref().ok().cloned().flatten());
                let host = authority
                    .as_ref()
                    .map_or("", |a| a.host().trim_start_matches('[').trim_end_matches(']'));
                self.canonical_route(request, context.client_ip, host).await
            }
        };
        let (chain, measure, is_proxy) = match result {
            Err(NoMatch::Unavailable) => {
                self.metrics.unmatched_requests.increment();
                depot.insert_typed(gatel_plugin_runtime::ResponseOrigin::Gateway);
                response.status_code(StatusCode::SERVICE_UNAVAILABLE);
                return None;
            }
            Err(NoMatch::Misdirected) => {
                self.metrics.unmatched_requests.increment();
                depot.insert_typed(gatel_plugin_runtime::ResponseOrigin::Gateway);
                response.status_code(StatusCode::MISDIRECTED_REQUEST);
                return None;
            }
            Err(NoMatch::InvalidPath) => {
                self.metrics.unmatched_requests.increment();
                depot.insert_typed(gatel_plugin_runtime::ResponseOrigin::Gateway);
                response.status_code(StatusCode::BAD_REQUEST);
                let _ = response.write_body("400 invalid request path\n");
                return None;
            }
            Ok((site, route)) => {
                context.matched = Some(identity.unwrap_or_else(|| site.identity(Some(route))));
                (
                    route.chain.as_slice(),
                    Some(crate::measure::Measure::start(Arc::clone(&route.metrics))),
                    route.terminal_name == "proxy",
                )
            }
            Err(NoMatch::Site(site)) => {
                self.metrics.unmatched_requests.increment();
                context.matched = Some(identity.unwrap_or_else(|| site.identity(None)));
                (site.fallback.as_slice(), None, false)
            }
            Err(NoMatch::Host) => {
                // No site claimed the host, so no site's directives apply and
                // there is nothing to run.
                self.metrics.unmatched_requests.increment();
                depot.insert_typed(gatel_plugin_runtime::ResponseOrigin::Gateway);
                write_not_found(response, NoRoute::UnknownHost);
                return None;
            }
        };
        Some(Selected {
            chain,
            measure,
            is_proxy,
        })
    }
}

#[async_trait]
impl Handler for Dispatcher {
    async fn handle(
        &self,
        request: &mut Request,
        depot: &mut Depot,
        response: &mut Response,
        _ctrl: &mut FlowCtrl,
    ) {
        self.dispatch(request, depot, response, None).await;
    }
}

impl Dispatcher {
    async fn dispatch(
        &self,
        request: &mut Request,
        depot: &mut Depot,
        response: &mut Response,
        matched: Option<(&router::Enter, &mut FlowCtrl)>,
    ) {
        let entry = matched.as_ref().map(|(which, _)| *which);
        let mut context = gatel_plugin_runtime::RequestContext::new(self.client_ip(request), self.tls);
        let selected = self
            .select_chain(request, depot, response, &mut context, entry)
            .await;
        // Even host misses and early responses carry the same listener facts.
        context.install(depot);
        let Some(Selected {
            chain,
            measure,
            is_proxy,
        }) = selected
        else {
            if let Some((_, ctrl)) = matched {
                ctrl.skip_rest();
            }
            return;
        };
        if is_proxy {
            crate::proxy::sanitize_ingress_headers(request);
        }
        if let Some((_, ctrl)) = matched {
            // The middleware and goal already belong to this Salvo flow.
            ctrl.call_next(request, depot, response).await;
        } else if let [terminal] = chain {
            // With no middleware the terminal has no successors. Initialize
            // the same per-request catcher state without allocating a Vec or
            // incrementing the terminal's shared reference count.
            let mut flow = FlowCtrl::new(Vec::new());
            flow.call_next(request, depot, response).await;
            terminal.handle(request, depot, response, &mut flow).await;
        } else {
            let mut flow = FlowCtrl::new(chain.to_vec());
            flow.call_next(request, depot, response).await;
        }
        // Outermost, so what is counted is the body that actually goes out.
        if let Some(measure) = measure {
            crate::measure::observe(response, measure);
        }
    }
}

/// The terminal of a site's fallback chain.
///
/// A handler rather than a branch in the dispatcher, so the site's directives
/// wrap it the way they wrap a real terminal — which is what makes a site-wide
/// access log see the request and a site-wide error page cover the answer.
pub struct NotFound;

#[async_trait]
impl Handler for NotFound {
    async fn handle(
        &self,
        _request: &mut Request,
        depot: &mut Depot,
        response: &mut Response,
        _ctrl: &mut FlowCtrl,
    ) {
        depot.insert_typed(gatel_plugin_runtime::ResponseOrigin::Gateway);
        write_not_found(response, NoRoute::NoMatch);
    }
}

#[cfg(test)]
mod tests {
    use gatel_model::ResourceKind;
    use salvo_core::http::header::HeaderValue;

    use super::*;

    fn request(host: &str, method: &str, path: &str) -> Request {
        let mut request = Request::default();
        *request.method_mut() = method.parse().unwrap();
        *request.uri_mut() = path.parse().unwrap();
        request
            .headers_mut()
            .insert(http::header::HOST, HeaderValue::from_str(host).unwrap());
        request
    }

    fn route(id: &str, path: &str, methods: MethodMatch, matchers: Vec<Matcher>) -> PreparedRoute {
        PreparedRoute {
            execution: gatel_plugin_runtime::ExecutionIdentity(gatel_model::Hasher::new().finish()),
            id: ResourceId::new(ResourceKind::Route, id),
            path: gatel_plan::Registry::builder()
                .bundle(gatel_bundle_std::bundle())
                .build()
                .unwrap()
                .parse_path(path)
                .unwrap(),
            methods,
            matchers,
            filesystem: None,
            chain: Vec::new(),
            terminal_name: "respond",
            metrics: Arc::new(RouteMetrics::default()),
        }
    }

    fn site(host: &str, routes: Vec<PreparedRoute>) -> PreparedSite {
        PreparedSite {
            fallback_execution: gatel_plugin_runtime::ExecutionIdentity(gatel_model::Hasher::new().finish()),
            id: ResourceId::new(ResourceKind::Site, host),
            host: HostMatch::parse(host).unwrap(),
            routes,
            fallback: Vec::new(),
        }
    }

    type Capture = Arc<std::sync::OnceLock<Arc<RequestMatch>>>;
    struct Mark;
    #[async_trait]
    impl Handler for Mark {
        async fn handle(
            &self,
            req: &mut Request,
            depot: &mut Depot,
            res: &mut Response,
            ctrl: &mut FlowCtrl,
        ) {
            assert!(!ctrl.has_next());
            let ctx = gatel_plugin_runtime::RequestContext::get(depot).unwrap();
            let matched = ctx.matched.as_ref().unwrap();
            if let Some(capture) = req.extensions().get::<Capture>() {
                capture.set(Arc::clone(matched)).unwrap();
            }
            for name in ["id", "stale"] {
                if let Some(value) = req.params().get(name) {
                    res.headers_mut().insert(name, value.parse().unwrap());
                }
            }
            let mark = format!("{}:{}", matched.site, matched.route.as_deref().unwrap_or("miss"));
            res.headers_mut().insert("x-gatel-test", mark.parse().unwrap());
            res.headers_mut()
                .insert("x-test-uri", req.uri().to_string().parse().unwrap());
        }
    }

    fn service(mut sites: Vec<PreparedSite>) -> salvo_core::Service {
        for site in &mut sites {
            site.fallback.push(Arc::new(Mark));
            for route in &mut site.routes {
                route.chain.push(Arc::new(Mark));
            }
        }
        salvo_core::Service::new(dispatcher(sites).into_router().unwrap())
    }

    #[tokio::test]
    async fn canonical_lookup_replaces_wire_captures_and_preserves_percent_literals() {
        let service = service(vec![site(
            "*",
            vec![
                route(
                    "item",
                    "/api/{id}",
                    MethodMatch::parse(&["GET".into()]).unwrap(),
                    vec![],
                ),
                route("other", "/{stale}", MethodMatch::Any, vec![]),
            ],
        )]);
        for (method, path, id) in [
            ("GET", "/api/42", "42"),
            ("HEAD", "/api/42", "42"),
            ("GET", "/api%2F42", "42"),
            ("GET", "/api/%252F", "%2F"),
            ("GET", "/api%2F%252F", "%2F"),
        ] {
            let res = service.handle(request("local", method, path)).await;
            assert_eq!(res.headers()["id"], id, "{path}");
            assert!(!res.headers().contains_key("stale"));
            assert_eq!(res.headers()["x-test-uri"], path);
        }
        let options = service.handle(request("local", "OPTIONS", "*")).await;
        assert_eq!(options.headers()["x-gatel-test"], "*:miss");
        let res = service.handle(request("local", "POST", "/api%2F42")).await;
        assert!(!res.headers().contains_key("stale"));
        assert!(!res.headers().contains_key("id"));
    }

    #[tokio::test]
    async fn canonical_wildcard_preserves_decoded_segments_and_encodes_each_once() {
        let dispatcher = dispatcher(vec![site(
            "*",
            vec![route("files", "/files/{**rest}", MethodMatch::Any, vec![])],
        )]);
        let uri = "/files%2F%252F/a%20b/%E7%8C%AB/";
        let mut req = request("local", "GET", uri);
        assert!(dispatcher.canonical_route(&mut req, None, "local").await.is_ok());
        assert_eq!(req.uri().path(), uri);
        assert_eq!(
            req.params().tail_segments().unwrap().collect::<Vec<_>>(),
            ["%2F", "a b", "猫", ""]
        );
        assert_eq!(
            req.params().tail_raw_segments().unwrap().collect::<Vec<_>>(),
            ["%252F", "a%20b", "%E7%8C%AB", ""]
        );
    }

    #[tokio::test]
    async fn unavailable_probe_never_falls_through_to_an_unconditional_route() {
        let budget = gatel_plugin_runtime::blocking::Budget::new(Default::default()).unwrap();
        let mut guarded = route(
            "guarded",
            "/api/{name}",
            MethodMatch::Any,
            vec![Matcher::Filesystem {
                root: ".".into(),
                directory: false,
            }],
        );
        guarded.filesystem = FilePredicate::prepare(
            &mut guarded.matchers,
            std::path::Path::new("."),
            &budget.executor(),
        )
        .unwrap();
        budget.close();
        let service = service(vec![site(
            "*",
            vec![guarded, route("fallback", "/*", MethodMatch::Any, vec![])],
        )]);
        for path in ["/api/file", "/api%2ffile"] {
            let res = service.handle(request("local", "GET", path)).await;
            assert_eq!(res.status_code, Some(StatusCode::SERVICE_UNAVAILABLE));
            assert!(!res.headers().contains_key("x-gatel-test"));
        }
    }

    #[tokio::test]
    async fn salvo_reuses_the_route_identity_across_methods_and_requests() {
        let service = service(vec![site(
            "*",
            vec![route(
                "read",
                "/read",
                MethodMatch::parse(&["GET".into()]).unwrap(),
                vec![],
            )],
        )]);
        let identity = async |method, path| {
            let capture = Capture::default();
            let mut req = request("local", method, path);
            req.extensions_mut().insert(Arc::clone(&capture));
            service.handle(req).await;
            capture.get().unwrap().clone()
        };
        let read = identity("GET", "/read").await;
        assert!(Arc::ptr_eq(&read, &identity("HEAD", "/read").await));
        let miss = identity("GET", "/other").await;
        assert!(!Arc::ptr_eq(&read, &miss));
        assert!(Arc::ptr_eq(&miss, &identity("POST", "/read").await));
    }

    #[tokio::test]
    async fn conditional_exact_paths_preserve_method_and_prefix_fallbacks() {
        let predicate = Matcher::Header {
            name: "x-flag".into(),
            value: None,
        };
        struct Around;
        #[async_trait]
        impl Handler for Around {
            async fn handle(
                &self,
                req: &mut Request,
                depot: &mut Depot,
                res: &mut Response,
                ctrl: &mut FlowCtrl,
            ) {
                assert!(ctrl.has_next());
                assert!(gatel_plugin_runtime::RequestContext::get(depot).is_some());
                ctrl.call_next(req, depot, res).await;
                assert_eq!(res.status_code, Some(StatusCode::OK));
                res.headers_mut()
                    .insert("x-around", HeaderValue::from_static("ran"));
            }
        }
        let mut configured = site(
            "a.test",
            vec![
                route(
                    "first",
                    "/one",
                    MethodMatch::parse(&["GET".into()]).unwrap(),
                    vec![predicate.clone()],
                ),
                route("second", "/one", MethodMatch::Any, vec![]),
                route("sibling", "/two", MethodMatch::Any, vec![]),
                route("prefix", "/*", MethodMatch::Any, vec![]),
            ],
        );
        configured.routes[0].chain.push(Arc::new(Around));
        let service = service(vec![configured]);
        assert!(matches!(
            service.router_compilation(),
            salvo_core::routing::RouterCompilation::Partial {
                indexed_hosts: 1,
                indexed_paths: 3,
                ..
            }
        ));
        for (method, path, flag, expected) in [
            ("GET", "/one", true, "first"),
            ("HEAD", "/one", true, "first"),
            ("GET", "/one", false, "second"),
            ("POST", "/one", true, "second"),
            ("GET", "/one/", true, "prefix"),
            ("GET", "/two", true, "sibling"),
        ] {
            let mut req = request("a.test", method, path);
            if flag {
                req.headers_mut().insert("x-flag", HeaderValue::from_static("1"));
            }
            let res = service.handle(req).await;
            assert_eq!(res.headers()["x-gatel-test"], format!("a.test:{expected}"));
            assert_eq!(res.headers().contains_key("x-around"), expected == "first");
        }
    }

    #[tokio::test]
    async fn single_exact_site_checks_the_authority_before_the_entire_chain() {
        let service = service(vec![site(
            "a.test",
            vec![route("one", "/one", MethodMatch::Any, vec![])],
        )]);
        assert!(matches!(
            service.router_compilation(),
            salvo_core::routing::RouterCompilation::Full { hosts: 1, .. }
        ));
        for path in ["/one", "/else", "/%6fne", "/one%2fextra"] {
            let response = service.handle(request("foreign.test", "GET", path)).await;
            assert_eq!(response.status_code, Some(StatusCode::NOT_FOUND));
            assert!(!response.headers().contains_key("x-gatel-test"));
        }
        let valid = service.handle(request("A.TEST:80", "GET", "/one")).await;
        assert_eq!(valid.headers()["x-gatel-test"], "a.test:one");
        let mut conflicting = request("a.test", "GET", "/one");
        *conflicting.uri_mut() = "http://foreign.test/one".parse().unwrap();
        let invalid = service.handle(conflicting).await;
        assert_eq!(invalid.status_code, Some(StatusCode::BAD_REQUEST));
        assert!(!invalid.headers().contains_key("x-gatel-test"));
    }

    #[tokio::test]
    async fn salvo_service_keeps_site_ownership_and_plan_order() {
        let canary = Matcher::Header {
            name: "x-canary".into(),
            value: None,
        };
        let service = service(vec![
            site(
                "a.b.test",
                vec![
                    route("canary", "/api/x", MethodMatch::Any, vec![canary]),
                    route(
                        "read",
                        "/api/x",
                        MethodMatch::parse(&["GET".into()]).unwrap(),
                        vec![],
                    ),
                    route(
                        "write",
                        "/api/x",
                        MethodMatch::parse(&["POST".into(), "PUT".into()]).unwrap(),
                        vec![],
                    ),
                    route("api", "/api/*", MethodMatch::Any, vec![]),
                    route("literal", "/%7Bid%7D", MethodMatch::Any, vec![]),
                    route("partial", "/assets*", MethodMatch::Any, vec![]),
                ],
            ),
            site("*.b.test", vec![]),
            site("*.test", vec![]),
            site("*", vec![route("public", "/*", MethodMatch::Any, vec![])]),
        ]);
        for (host, method, path, expected) in [
            ("A.b.test:8080", "GET", "/api/x", "a.b.test:read"),
            ("a.b.test", "HEAD", "/api/x", "a.b.test:read"),
            ("a.b.test", "POST", "/api/x", "a.b.test:write"),
            ("a.b.test", "PUT", "/api/x", "a.b.test:write"),
            ("a.b.test", "DELETE", "/api/x", "a.b.test:api"),
            ("a.b.test", "GET", "/api", "a.b.test:api"),
            ("a.b.test", "GET", "/assets.js", "a.b.test:partial"),
            ("a.b.test", "GET", "/%7Bid%7D", "a.b.test:literal"),
            ("a.b.test", "GET", "/other", "a.b.test:miss"),
            ("x.y.b.test", "GET", "/api/x", "*.b.test:miss"),
            ("b.test", "GET", "/api/x", "*.test:miss"),
            ("test", "GET", "/api/x", "*:public"),
        ] {
            let res = service.handle(request(host, method, path)).await;
            assert_eq!(res.headers()["x-gatel-test"], expected, "{host} {method} {path}");
        }
        let mut req = request("a.b.test", "GET", "/api/x");
        req.headers_mut()
            .insert("x-canary", HeaderValue::from_static("1"));
        assert_eq!(
            service.handle(req).await.headers()["x-gatel-test"],
            "a.b.test:canary"
        );
    }

    #[tokio::test]
    async fn salvo_path_tree_preserves_wire_uri_and_gateway_boundaries() {
        let service = service(vec![site(
            "*",
            vec![
                route("root", "/", MethodMatch::Any, vec![]),
                route("slash", "/private/", MethodMatch::Any, vec![]),
                route("bare", "/private", MethodMatch::Any, vec![]),
                route(
                    "read",
                    "/private/file",
                    MethodMatch::parse(&["GET".into()]).unwrap(),
                    vec![],
                ),
                route("guard", "/private/*", MethodMatch::Any, vec![]),
                route("public", "/*", MethodMatch::Any, vec![]),
            ],
        )]);
        for (method, path, expected) in [
            ("GET", "/", "*:root"),
            ("GET", "/private", "*:bare"),
            ("GET", "/private/", "*:slash"),
            ("GET", "/private/.", "*:slash"),
            ("GET", "/private/file/", "*:guard"),
            ("GET", "/private%2ffile?x=y", "*:read"),
            ("GET", "/private%5Cfile", "*:read"),
            ("GET", "/private%252Ffile", "*:public"),
            ("GET", "/other/%2e%2e/private/file", "*:read"),
            ("HEAD", "/private/file", "*:read"),
            ("POST", "/private/file", "*:guard"),
            ("OPTIONS", "*", "*:miss"),
        ] {
            let res = service.handle(request("local", method, path)).await;
            assert_eq!(res.headers()["x-gatel-test"], expected, "{method} {path}");
            assert_eq!(res.headers()["x-test-uri"], path);
        }
        let bad = service.handle(request("local", "GET", "/private%ZZ")).await;
        assert_eq!(bad.status_code, Some(StatusCode::BAD_REQUEST));
        assert!(!bad.headers().contains_key("x-gatel-test"));
    }

    fn dispatcher(sites: Vec<PreparedSite>) -> Dispatcher {
        Dispatcher {
            sites,
            tls: false,
            trusted_proxies: Vec::new(),
            max_body: u64::MAX,
            challenges: gatel_tls::Challenges::new(),
            metrics: Arc::new(ListenerMetrics::default()),
        }
    }

    #[tokio::test]
    async fn borrowed_terminal_receives_an_exhausted_flow_with_the_original_catcher_state() {
        struct Terminal;
        #[async_trait]
        impl Handler for Terminal {
            async fn handle(
                &self,
                req: &mut Request,
                depot: &mut Depot,
                res: &mut Response,
                ctrl: &mut FlowCtrl,
            ) {
                assert!(!ctrl.has_next());
                assert_eq!(ctrl.is_catching(), res.is_stamped());
                assert!(!ctrl.call_next(req, depot, res).await);
                depot.insert("terminal-ran", true);
            }
        }
        let mut only = route("only", "/", MethodMatch::Any, vec![]);
        only.chain.push(Arc::new(Terminal));
        let d = dispatcher(vec![site("example.com", vec![only])]);
        for status in [StatusCode::OK, StatusCode::NOT_FOUND] {
            let mut req = request("example.com", "GET", "/");
            let mut depot = Depot::new();
            let mut res = Response::new();
            res.status_code(status);
            d.dispatch(&mut req, &mut depot, &mut res, None).await;
            assert!(depot.get::<bool>("terminal-ran").copied().unwrap());
        }
    }

    #[tokio::test]
    async fn dispatch_installs_listener_facts_and_only_the_current_match() {
        let dispatcher = dispatcher(vec![site(
            "example.com",
            vec![route("hit", "/hit", MethodMatch::Any, vec![])],
        )]);
        let mut depot = Depot::new();
        assert!(gatel_plugin_runtime::RequestContext::get(&depot).is_none());
        for (host, path, expected) in [
            ("example.com", "/hit", Some(("example.com", Some("hit")))),
            ("example.com", "/missing", Some(("example.com", None))),
            ("other.test", "/hit", None),
        ] {
            let mut req = request(host, "GET", path);
            let peer = "198.51.100.5:1234".parse::<std::net::SocketAddr>().unwrap();
            *req.remote_addr_mut() = peer.into();
            let client_ip = Some(peer.ip());
            dispatcher
                .handle(
                    &mut req,
                    &mut depot,
                    &mut Response::new(),
                    &mut FlowCtrl::new(Vec::new()),
                )
                .await;
            let context = gatel_plugin_runtime::RequestContext::get(&depot).unwrap();
            assert_eq!(context.client_ip, client_ip);
            assert_eq!(context.scheme(), "http");
            assert_eq!(
                context
                    .matched
                    .as_ref()
                    .map(|m| (m.site.as_str(), m.route.as_deref())),
                expected
            );
        }
    }

    #[test]
    fn the_first_matching_route_wins_because_the_table_is_pre_sorted() {
        let dispatcher = dispatcher(vec![site(
            "*",
            vec![
                route("exact", "/api/health", MethodMatch::Any, vec![]),
                route("prefix", "/api/*", MethodMatch::Any, vec![]),
                route("catch-all", "/*", MethodMatch::Any, vec![]),
            ],
        )]);
        let resolved = |path: &str| {
            dispatcher
                .resolve(&request("example.com", "GET", path))
                .unwrap()
                .1
                .id
                .name()
                .to_string()
        };
        assert_eq!(resolved("/api/health"), "exact");
        assert_eq!(resolved("/api/users"), "prefix");
        assert_eq!(resolved("/other"), "catch-all");
    }

    #[test]
    fn an_unclaimed_host_is_told_apart_from_an_unmatched_path() {
        let dispatcher = dispatcher(vec![site(
            "example.com",
            vec![route("only", "/", MethodMatch::Any, vec![])],
        )]);
        assert!(matches!(
            dispatcher.resolve(&request("other.com", "GET", "/")),
            Err(NoMatch::Host)
        ));
        // The site still claimed the host, so its directives still apply.
        assert!(matches!(
            dispatcher.resolve(&request("example.com", "GET", "/missing")),
            Err(NoMatch::Site(_))
        ));
    }

    #[test]
    fn a_host_header_with_a_port_still_matches() {
        let dispatcher = dispatcher(vec![site(
            "example.com",
            vec![route("r", "/", MethodMatch::Any, vec![])],
        )]);
        assert!(
            dispatcher
                .resolve(&request("Example.com:8443", "GET", "/"))
                .is_ok()
        );
    }

    #[test]
    fn method_narrows_a_route_without_hiding_the_next_one() {
        let dispatcher = dispatcher(vec![site(
            "*",
            vec![
                route(
                    "writes",
                    "/api/*",
                    MethodMatch::parse(&["POST".into()]).unwrap(),
                    vec![],
                ),
                route(
                    "reads",
                    "/api/*",
                    MethodMatch::parse(&["GET".into()]).unwrap(),
                    vec![],
                ),
            ],
        )]);
        assert_eq!(
            dispatcher
                .resolve(&request("h", "POST", "/api/x"))
                .unwrap()
                .1
                .id
                .name(),
            "writes"
        );
        assert_eq!(
            dispatcher
                .resolve(&request("h", "GET", "/api/x"))
                .unwrap()
                .1
                .id
                .name(),
            "reads"
        );
        assert!(matches!(
            dispatcher.resolve(&request("h", "DELETE", "/api/x")),
            Err(NoMatch::Site(_))
        ));
    }

    #[test]
    fn a_matcher_narrows_two_otherwise_identical_routes() {
        let dispatcher = dispatcher(vec![site(
            "*",
            vec![
                route(
                    "canary",
                    "/api/*",
                    MethodMatch::Any,
                    vec![Matcher::Header {
                        name: "x-canary".into(),
                        value: Some("1".into()),
                    }],
                ),
                route("stable", "/api/*", MethodMatch::Any, vec![]),
            ],
        )]);
        assert_eq!(
            dispatcher
                .resolve(&request("h", "GET", "/api/x"))
                .unwrap()
                .1
                .id
                .name(),
            "stable"
        );

        let mut tagged = request("h", "GET", "/api/x");
        tagged
            .headers_mut()
            .insert("x-canary", HeaderValue::from_static("1"));
        assert_eq!(dispatcher.resolve(&tagged).unwrap().1.id.name(), "canary");
    }

    #[test]
    fn cookie_matches_are_independent_of_field_boundaries() {
        let dispatcher = dispatcher(vec![site(
            "*",
            vec![route(
                "beta",
                "/",
                MethodMatch::Any,
                vec![Matcher::Cookie {
                    name: "flight".into(),
                    value: Some("beta".into()),
                }],
            )],
        )]);
        for fields in [
            &["a=1; flight=beta; b=2"][..],
            &["a=1", "flight=beta; b=2"],
            &["a=1", "flight=beta", "flight=other"],
        ] {
            let mut request = request("h", "GET", "/");
            for field in fields {
                request
                    .headers_mut()
                    .append("cookie", HeaderValue::from_static(field));
            }
            assert!(dispatcher.resolve(&request).is_ok(), "{fields:?}");
        }
    }

    #[test]
    fn empty_cookie_values_are_distinct_from_missing_cookies() {
        let mut request = request("h", "GET", "/");
        request
            .headers_mut()
            .append("cookie", HeaderValue::from_static("empty="));
        request
            .headers_mut()
            .append("cookie", HeaderValue::from_static("empty=second; token=x=y"));
        let headers = SalvoHeaders(&request);
        assert_eq!(headers.cookie("empty"), Some(""));
        assert_eq!(headers.cookie("token"), Some("x=y"));
        assert_eq!(headers.cookie("missing"), None);
    }

    #[test]
    fn a_forwarding_header_is_ignored_unless_the_peer_is_trusted() {
        let mut request = request("h", "GET", "/");
        request
            .headers_mut()
            .insert("x-forwarded-for", HeaderValue::from_static("203.0.113.9"));
        *request.remote_addr_mut() = "198.51.100.5:1234"
            .parse::<std::net::SocketAddr>()
            .unwrap()
            .into();

        let untrusting = dispatcher(vec![]);
        assert_eq!(
            untrusting.client_ip(&request),
            Some("198.51.100.5".parse().unwrap())
        );

        let trusting = Dispatcher {
            max_body: u64::MAX,
            challenges: gatel_tls::Challenges::new(),
            metrics: Arc::new(ListenerMetrics::default()),
            sites: vec![],
            tls: false,
            trusted_proxies: vec![("198.51.100.0".parse().unwrap(), 24)],
        };
        assert_eq!(trusting.client_ip(&request), Some("203.0.113.9".parse().unwrap()));
    }

    #[test]
    fn a_trusted_proxy_that_sends_no_header_falls_back_to_the_peer() {
        let mut request = request("h", "GET", "/");
        *request.remote_addr_mut() = "198.51.100.5:1234"
            .parse::<std::net::SocketAddr>()
            .unwrap()
            .into();
        let trusting = Dispatcher {
            max_body: u64::MAX,
            challenges: gatel_tls::Challenges::new(),
            metrics: Arc::new(ListenerMetrics::default()),
            sites: vec![],
            tls: false,
            trusted_proxies: vec![("198.51.100.0".parse().unwrap(), 24)],
        };
        assert_eq!(
            trusting.client_ip(&request),
            Some("198.51.100.5".parse().unwrap())
        );
    }

    #[test]
    fn the_last_forwarded_hop_is_the_one_believed() {
        // Everything to the left was written by someone we do not control.
        let mut request = request("h", "GET", "/");
        request.headers_mut().insert(
            "x-forwarded-for",
            HeaderValue::from_static("1.2.3.4, 203.0.113.9"),
        );
        *request.remote_addr_mut() = "198.51.100.5:1234"
            .parse::<std::net::SocketAddr>()
            .unwrap()
            .into();
        let trusting = Dispatcher {
            max_body: u64::MAX,
            challenges: gatel_tls::Challenges::new(),
            metrics: Arc::new(ListenerMetrics::default()),
            sites: vec![],
            tls: false,
            trusted_proxies: vec![("198.51.100.0".parse().unwrap(), 24)],
        };
        assert_eq!(trusting.client_ip(&request), Some("203.0.113.9".parse().unwrap()));
    }

    #[test]
    fn multiple_forwarded_headers_and_multi_hop_trusted_proxies_cannot_be_spoofed() {
        let mut request = request("h", "GET", "/");
        // Client injected its own first X-Forwarded-For header; trusted edge LB
        // appended a second header line with client + CDN hop.
        request
            .headers_mut()
            .append("x-forwarded-for", HeaderValue::from_static("1.2.3.4"));
        request.headers_mut().append(
            "x-forwarded-for",
            HeaderValue::from_static("203.0.113.9, 192.0.2.10"),
        );
        // Dual-stack IPv4-mapped IPv6 peer address `[::ffff:198.51.100.5]:1234`.
        *request.remote_addr_mut() = "[::ffff:198.51.100.5]:1234"
            .parse::<std::net::SocketAddr>()
            .unwrap()
            .into();
        let trusting = Dispatcher {
            max_body: u64::MAX,
            challenges: gatel_tls::Challenges::new(),
            metrics: Arc::new(ListenerMetrics::default()),
            sites: vec![],
            tls: false,
            trusted_proxies: vec![
                ("198.51.100.0".parse().unwrap(), 24),
                ("192.0.2.0".parse().unwrap(), 24),
            ],
        };
        assert_eq!(
            trusting.client_ip(&request),
            Some("203.0.113.9".parse().unwrap()),
            "must read last header first, skip trusted CDN hop, and match dual-stack IPv4 CIDR"
        );
    }
}
