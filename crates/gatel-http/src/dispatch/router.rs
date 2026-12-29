//! Lower the already sorted plan into Salvo routes. Keep each site's
//! not-found chain inside its branch so a miss never falls into another site.

use salvo_core::Router;
use salvo_core::routing::MethodFilter;

use super::*;

const TAIL: &str = "{**gatel_tail}";

#[derive(Clone, Copy)]
pub(super) enum Target {
    Site(usize, Option<usize>),
    Unknown,
}

pub(super) struct Enter {
    dispatcher: Arc<Dispatcher>,
    pub(super) target: Target,
    pub(super) identity: Option<Arc<RequestMatch>>,
}

impl Dispatcher {
    /// Build the listener's Salvo router once for this generation.
    pub fn into_router(self) -> Result<Router, String> {
        let dispatcher = Arc::new(self);
        let mut root = Router::new();
        for (i, site) in dispatcher.sites.iter().enumerate() {
            let mut branch = match &site.host {
                HostMatch::Any => Router::new(),
                HostMatch::Exact(host) => Router::with_host(host.clone()),
                HostMatch::Suffix(_) => {
                    let host = site.host.clone();
                    Router::with_filter_fn(move |req, _| {
                        cache_authority(req).is_ok_and(|candidate| host.matches(candidate))
                    })
                }
            };
            for (j, route) in site.routes.iter().enumerate() {
                let path = path_router(&route.path)?;
                branch.routers_mut().push(route_node(&dispatcher, i, j, path)?);
            }
            branch.routers_mut().push(bind(
                Router::with_path(TAIL),
                &dispatcher,
                Target::Site(i, None),
                &site.identity(None),
                &site.fallback,
            )?);
            root.routers_mut().push(branch);
            if site.host == HostMatch::Any {
                return Ok(root);
            }
        }
        Ok(root.push(Router::with_path(TAIL).goal(Enter {
            dispatcher,
            target: Target::Unknown,
            identity: None,
        })))
    }
}

fn route_node(dispatcher: &Arc<Dispatcher>, i: usize, j: usize, mut path: Router) -> Result<Router, String> {
    let site = &dispatcher.sites[i];
    let route = &site.routes[j];
    if !route.matchers.is_empty() {
        let owner = Arc::clone(dispatcher);
        path = path.filter_fn(move |req, _| {
            let _ = cache_authority(req);
            let host = peek_cached_host(req).unwrap_or_default();
            let headers = SalvoHeaders(req);
            let context = MatchContext {
                host,
                method: req.method().as_str(),
                path: req.uri().path(),
                query: req.uri().query(),
                headers: &headers,
                client_ip: owner.client_ip(req),
                tls: owner.tls,
            };
            owner.sites[i].routes[j]
                .matchers
                .iter()
                .all(|m| m.matches(&context))
        });
    }
    let target = Target::Site(i, Some(j));
    let identity = site.identity(Some(route));
    let bind = |router: Router| {
        let router = match &route.filesystem {
            Some(filter) => router.filter(filter.clone()),
            None => router,
        };
        bind(router, dispatcher, target, &identity, &route.chain)
    };
    let node = match &route.methods {
        MethodMatch::Any => bind(path)?,
        MethodMatch::Only(methods) => {
            // Register HEAD at GET's rank, ahead of less specific
            // routes and the site's method-independent 404.
            let mut add = |method| -> Result<(), String> {
                path.routers_mut()
                    .push(bind(Router::with_filter(MethodFilter::new(method)))?);
                Ok(())
            };
            for method in methods {
                add(http::Method::from_bytes(method.as_bytes()).map_err(|e| e.to_string())?)?;
            }
            if methods.iter().any(|m| m == "GET") && !methods.iter().any(|m| m == "HEAD") {
                add(http::Method::HEAD)?;
            }
            path
        }
    };

    Ok(node)
}

fn bind(
    mut router: Router,
    dispatcher: &Arc<Dispatcher>,
    target: Target,
    identity: &Arc<RequestMatch>,
    chain: &[Arc<dyn Handler>],
) -> Result<Router, String> {
    let (goal, hoops) = chain.split_last().ok_or("missing terminal in prepared route")?;
    router = router.hoop(Enter {
        dispatcher: Arc::clone(dispatcher),
        target,
        identity: Some(Arc::clone(identity)),
    });
    router.hoops_mut().extend(hoops.iter().cloned());
    router.goal = Some(Arc::clone(goal));
    Ok(router)
}

fn path_router(pattern: &PathMatch) -> Result<Router, String> {
    let (literal, suffix) = match pattern {
        PathMatch::Template(template) => {
            let filter = gatel_plugin_runtime::path_filter(template.filter.as_ref())
                .ok_or("route template has no Salvo path filter")?;
            return Ok(Router::with_filter(filter.clone()));
        }
        PathMatch::Exact(path) if path == "/" => return Ok(Router::new()),
        PathMatch::Exact(path) => (path.as_str(), ""),
        PathMatch::Prefix(path) if path.ends_with('/') => (path.as_str(), TAIL),
        PathMatch::Prefix(_) => return Ok(predicate_path(pattern.clone())),
    };
    // Salvo interprets braces as captures and skips blanks in templates.
    // Keep literal KDL paths literal. Limit recursive trie depth for long paths.
    if literal.contains(['{', '}', ' ']) || literal.split('/').count() > 128 {
        return Ok(predicate_path(pattern.clone()));
    }
    Router::try_with_path(format!("{literal}{suffix}"))
}

fn predicate_path(pattern: PathMatch) -> Router {
    Router::with_filter_fn(move |req, _| {
        gatel_plan::routing_path(req.uri().path()).is_some_and(|path| pattern.matches(&path))
    })
    .path(TAIL)
}

pub(super) fn needs_canonical_request(request: &Request) -> bool {
    let raw = request.uri().path();
    // A decoded separator splits a segment for gateway access control,
    // but stays inside a Salvo path parameter. Never rewrite the wire URI.
    if raw == "*"
        || (raw.contains('%')
            && raw
                .as_bytes()
                .windows(3)
                .any(|s| s.eq_ignore_ascii_case(b"%2f") || s.eq_ignore_ascii_case(b"%5c")))
    {
        return true;
    }
    // Authority validation trims optional whitespace on a header.
    if request.headers().get(http::header::HOST).is_some_and(|value| {
        value.as_bytes().first().is_some_and(u8::is_ascii_whitespace)
            || value.as_bytes().last().is_some_and(u8::is_ascii_whitespace)
    }) {
        return true;
    }
    false
}

impl Enter {
    fn needs_canonical_lookup(&self, request: &Request) -> bool {
        if needs_canonical_request(request) {
            return true;
        }
        let raw = request.uri().path();
        // Salvo ignores the trailing slash. If the winning literal differs,
        // a distinct exact route or a prefix can still be the correct winner.
        if let Target::Site(i, Some(j)) = self.target
            && let PathMatch::Exact(expected) = &self.dispatcher.sites[i].routes[j].path
            && expected != raw
        {
            return gatel_plan::routing_path(raw).as_deref() != Some(expected.as_str());
        }
        false
    }
}

#[async_trait]
impl Handler for Enter {
    async fn handle(&self, req: &mut Request, depot: &mut Depot, res: &mut Response, ctrl: &mut FlowCtrl) {
        if self.needs_canonical_lookup(req) {
            ctrl.skip_rest();
            self.dispatcher.dispatch(req, depot, res, None).await;
        } else {
            self.dispatcher
                .dispatch(req, depot, res, Some((self, ctrl)))
                .await;
        }
    }
}
