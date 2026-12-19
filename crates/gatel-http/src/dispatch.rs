//! Routing and the middleware chain.
//!
//! Routing decisions belong to Gatel, not to Salvo's router: the ordering rules
//! are part of the configuration contract, they are decided once at compile
//! time, and `gatel explain` must be able to print the same table the request
//! path walks. Salvo supplies `Request`, `Response`, `Handler` and `FlowCtrl`;
//! this module supplies the route table.

use std::net::IpAddr;
use std::sync::Arc;

use gatel_model::ResourceId;
use gatel_observe::metrics::{Listener as ListenerMetrics, Route as RouteMetrics};
use gatel_plan::{HeaderLookup, HostMatch, MatchContext, Matcher, MethodMatch, PathMatch};
use salvo_core::http::{Request, Response, StatusCode};
use salvo_core::{Depot, FlowCtrl, Handler, async_trait};

/// One route, with its chain already built into handlers.
pub struct PreparedRoute {
    pub id: ResourceId,
    pub execution: gatel_plan::ExecutionIdentity,
    pub path: PathMatch,
    pub methods: MethodMatch,
    pub matchers: Vec<Matcher>,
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

impl PreparedRoute {
    fn accepts(&self, context: &MatchContext<'_>) -> bool {
        self.path.matches(context.path)
            && self.methods.matches(context.method)
            && self.matchers.iter().all(|matcher| matcher.matches(context))
    }
}

pub struct PreparedSite {
    pub fallback_execution: gatel_plan::ExecutionIdentity,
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
    /// The URI cannot have an unambiguous decoded routing identity.
    InvalidPath,
    /// No site claims this host, so no site's directives apply.
    Host,
    /// This site claims the host, but none of its routes matched.
    Site(&'a PreparedSite),
}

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
    /// The site and route that claim a request, or why none did.
    pub fn resolve<'a>(
        &'a self,
        request: &Request,
    ) -> Result<(&'a PreparedSite, &'a PreparedRoute), NoMatch<'a>> {
        self.resolve_with_client_ip(request, self.client_ip(request), &request_host(request), &[])
    }

    fn resolve_with_client_ip<'a>(
        &'a self,
        request: &Request,
        client_ip: Option<IpAddr>,
        host: &str,
        indexes: &[Option<RouteIndex>],
    ) -> Result<(&'a PreparedSite, &'a PreparedRoute), NoMatch<'a>> {
        let method = request.method().as_str();
        let uri = request.uri();
        let path = gatel_plan::routing_path(uri.path()).ok_or(NoMatch::InvalidPath)?;
        let query = uri.query();

        let headers = SalvoHeaders(request);
        let context = MatchContext {
            host,
            method,
            path: &path,
            query,
            headers: &headers,
            client_ip,
            tls: self.tls,
        };

        let (position, site) = self
            .sites
            .iter()
            .enumerate()
            .find(|(_, site)| site.host.matches(host))
            .ok_or(NoMatch::Host)?;
        let route = match indexes.get(position).and_then(Option::as_ref) {
            Some(index) => index.find(&site.routes, &context),
            None => site.routes.iter().find(|route| route.accepts(&context)),
        }
        .ok_or(NoMatch::Site(site))?;
        Ok((site, route))
    }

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
    validated_host(request).unwrap_or_default()
}

fn validated_host(request: &Request) -> Result<String, &'static str> {
    Ok(crate::proxy::validate_request_authority(request)?
        .map(|a| {
            a.host()
                .trim_start_matches('[')
                .trim_end_matches(']')
                .to_ascii_lowercase()
        })
        .unwrap_or_default())
}

#[derive(Default)]
struct RouteIndex {
    exact: std::collections::HashMap<String, Vec<usize>>,
    prefixes: Vec<usize>,
}

impl RouteIndex {
    fn build(site: &PreparedSite) -> Option<Self> {
        if site.routes.len() < 32 || !site.routes.iter().any(|r| matches!(r.path, PathMatch::Exact(_))) {
            return None;
        }
        let mut index = Self::default();
        for (i, route) in site.routes.iter().enumerate() {
            match &route.path {
                PathMatch::Exact(path) => index.exact.entry(path.clone()).or_default().push(i),
                PathMatch::Prefix(_) => index.prefixes.push(i),
            }
        }
        Some(index)
    }

    fn find<'a>(&self, routes: &'a [PreparedRoute], context: &MatchContext<'_>) -> Option<&'a PreparedRoute> {
        let mut exact = self
            .exact
            .get(context.path)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let mut prefixes = self.prefixes.as_slice();
        // Merge sorted positions so method and matcher failures still fall through.
        while !exact.is_empty() || !prefixes.is_empty() {
            let next = if prefixes.is_empty() || (!exact.is_empty() && exact[0] < prefixes[0]) {
                &mut exact
            } else {
                &mut prefixes
            };
            let route = &routes[next[0]];
            *next = &next[1..];
            if route.accepts(context) {
                return Some(route);
            }
        }
        None
    }
}

// Keep public Dispatcher construction unchanged. The prepared service owns
// both the immutable route tables and the matching generation's indexes.
struct Indexed {
    dispatcher: Dispatcher,
    indexes: Vec<Option<RouteIndex>>,
}

#[async_trait]
impl Handler for Indexed {
    async fn handle(
        &self,
        request: &mut Request,
        depot: &mut Depot,
        response: &mut Response,
        _ctrl: &mut FlowCtrl,
    ) {
        self.dispatcher
            .dispatch(request, depot, response, &self.indexes)
            .await;
    }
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
}

impl Dispatcher {
    fn select_chain<'a>(
        &'a self,
        request: &mut Request,
        depot: &mut Depot,
        response: &mut Response,
        context: &mut gatel_plan::RequestContext,
        indexes: &[Option<RouteIndex>],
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

        let Ok(host) = validated_host(request) else {
            self.metrics.unmatched_requests.increment();
            depot.insert("gatel.generated", true);
            response.status_code(StatusCode::BAD_REQUEST);
            let _ = response.write_body("400 invalid or conflicting host authority\n");
            return None;
        };

        // Before routing, because the limit belongs to the listener rather than
        // to whichever route happens to claim the request, and because a client
        // that declared too much should be told so without reading a byte.
        gatel_plan::RequestBodyLimit::install(depot, self.max_body);
        if let crate::body::Declared::TooLarge(declared) = crate::body::limit(request, self.max_body) {
            self.metrics.unmatched_requests.increment();
            response.status_code(StatusCode::PAYLOAD_TOO_LARGE);
            depot.insert("gatel.generated", true);
            let _ = response.write_body(format!(
                "413 request body of {declared} bytes is larger than the {} byte limit
",
                self.max_body
            ));
            return None;
        }

        // No route means no series to attribute a request to, and a path is
        // not a label, so an unmatched request is counted on the listener.
        let (chain, measure) = match self.resolve_with_client_ip(request, context.client_ip, &host, indexes) {
            Err(NoMatch::InvalidPath) => {
                self.metrics.unmatched_requests.increment();
                depot.insert("gatel.generated", true);
                response.status_code(StatusCode::BAD_REQUEST);
                let _ = response.write_body("400 invalid request path\n");
                return None;
            }
            Ok((site, route)) => {
                context.matched = Some(gatel_plan::RequestMatch {
                    site: site.id.name().to_owned(),
                    route: Some(route.id.name().to_owned()),
                    execution: route.execution,
                });
                (
                    route.chain.as_slice(),
                    Some(crate::measure::Measure::start(Arc::clone(&route.metrics))),
                )
            }
            Err(NoMatch::Site(site)) => {
                self.metrics.unmatched_requests.increment();
                context.matched = Some(gatel_plan::RequestMatch {
                    site: site.id.name().to_owned(),
                    route: None,
                    execution: site.fallback_execution,
                });
                (site.fallback.as_slice(), None)
            }
            Err(NoMatch::Host) => {
                // No site claimed the host, so no site's directives apply and
                // there is nothing to run.
                self.metrics.unmatched_requests.increment();
                depot.insert("gatel.generated", true);
                write_not_found(response, NoRoute::UnknownHost);
                return None;
            }
        };
        Some(Selected { chain, measure })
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
        self.dispatch(request, depot, response, &[]).await;
    }
}

impl Dispatcher {
    pub(crate) fn indexed(self) -> impl Handler {
        let indexes = self.sites.iter().map(RouteIndex::build).collect();
        Indexed {
            dispatcher: self,
            indexes,
        }
    }

    async fn dispatch(
        &self,
        request: &mut Request,
        depot: &mut Depot,
        response: &mut Response,
        indexes: &[Option<RouteIndex>],
    ) {
        let mut context = gatel_plan::RequestContext::new(self.client_ip(request), self.tls);
        let selected = self.select_chain(request, depot, response, &mut context, indexes);
        // Even host misses and early responses carry the same listener facts.
        context.install(depot);
        let Some(Selected { chain, measure }) = selected else {
            return;
        };
        // A fresh flow for the route's own chain: middleware sees exactly the
        // handlers this route declared, in the order the compiler fixed.
        if let [terminal] = chain {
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
        depot.insert("gatel.generated", true);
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
            execution: gatel_plan::ExecutionIdentity(gatel_model::Hasher::new().finish()),
            id: ResourceId::new(ResourceKind::Route, id),
            path: PathMatch::parse(path).unwrap(),
            methods,
            matchers,
            chain: Vec::new(),
            terminal_name: "respond",
            metrics: Arc::new(RouteMetrics::default()),
        }
    }

    fn site(host: &str, routes: Vec<PreparedRoute>) -> PreparedSite {
        PreparedSite {
            fallback_execution: gatel_plan::ExecutionIdentity(gatel_model::Hasher::new().finish()),
            id: ResourceId::new(ResourceKind::Site, host),
            host: HostMatch::parse(host).unwrap(),
            routes,
            fallback: Vec::new(),
        }
    }

    #[test]
    fn index_agrees_with_linear_lookup_on_fallbacks_and_encoded_paths() {
        let mut routes = (0..40)
            .map(|n| route(&format!("id{n}"), &format!("/r{n}"), MethodMatch::Any, vec![]))
            .collect::<Vec<_>>();
        routes.push(route(
            "post",
            "/api/x",
            MethodMatch::parse(&["POST".into()]).unwrap(),
            vec![],
        ));
        routes.push(route("prefix", "/api/*", MethodMatch::Any, vec![]));
        routes.push(route("later", "/api/x", MethodMatch::Any, vec![]));
        let d = dispatcher(vec![site("example.com", routes)]);
        let indexes = [RouteIndex::build(&d.sites[0])];
        assert!(indexes[0].is_some());
        for path in ["/r0", "/r39", "/api/x", "/api/%78", "/api", "/miss"] {
            for method in ["POST", "GET"] {
                let req = request("example.com", method, path);
                let lookup = |idx: &[Option<RouteIndex>]| {
                    d.resolve_with_client_ip(&req, None, "example.com", idx)
                        .ok()
                        .map(|(_, r)| r.id.name().to_owned())
                };
                assert_eq!(lookup(&indexes), lookup(&[]));
            }
        }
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
            d.dispatch(&mut req, &mut depot, &mut res, &[]).await;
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
        assert!(gatel_plan::RequestContext::get(&depot).is_none());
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
            let context = gatel_plan::RequestContext::get(&depot).unwrap();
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
