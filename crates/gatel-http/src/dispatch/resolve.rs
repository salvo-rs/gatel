//! Normal requests use Salvo's selection. Canonical lookups use the same
//! compiled filters and preserve captures without changing the wire URI.
use salvo_core::routing::PathParams;

use super::*;

type Selection<'a> = Result<(&'a PreparedSite, &'a PreparedRoute), NoMatch<'a>>;

impl Dispatcher {
    fn checked_site<'a>(
        &'a self,
        request: &Request,
        host: &str,
        target: Option<Target>,
    ) -> Result<&'a PreparedSite, NoMatch<'a>> {
        let site = match target {
            Some(Target::Site(index, _)) => &self.sites[index],
            Some(Target::Unknown) => return Err(NoMatch::Host),
            None => self
                .sites
                .iter()
                .find(|site| site.host.matches(host))
                .ok_or(NoMatch::Host)?,
        };
        // A client cannot handshake with a public SNI and request a site
        // requiring a client certificate via Host or :authority.
        if let Some(selected) = request.extensions().get::<TlsSite>()
            && selected.0.as_ref() != &site.id
        {
            return Err(NoMatch::Misdirected);
        }
        Ok(site)
    }

    pub(super) fn selected_route<'a>(
        &'a self,
        request: &Request,
        host: &str,
        target: Target,
    ) -> Selection<'a> {
        gatel_plan::routing_path(request.uri().path()).ok_or(NoMatch::InvalidPath)?;
        let site = self.checked_site(request, host, Some(target))?;
        if request.extensions().get::<filesystem::Unavailable>().is_some() {
            return Err(NoMatch::Unavailable);
        }
        match target {
            Target::Site(_, Some(i)) => Ok((site, &site.routes[i])),
            _ => Err(NoMatch::Site(site)),
        }
    }

    /// The site and route that claim a request, or why none did.
    /// This reference lookup probes configured filesystem predicates synchronously.
    pub fn resolve<'a>(&'a self, request: &Request) -> Selection<'a> {
        let parsed;
        let host = if let Some(cached) = request.extensions().get::<crate::proxy::ValidatedAuthority>() {
            cached.host_str().unwrap_or_default()
        } else {
            parsed = crate::proxy::validate_request_authority(request.uri(), request.headers())
                .ok()
                .flatten();
            parsed
                .as_ref()
                .map_or("", |a| a.host().trim_start_matches('[').trim_end_matches(']'))
        };
        let path = gatel_plan::routing_path(request.uri().path()).ok_or(NoMatch::InvalidPath)?;
        let site = self.checked_site(request, host, None)?;
        let ip = self.client_ip(request);
        let mut routes = site.routes.iter();
        while let Some((route, _)) = self.next_candidate(&mut routes, request, ip, host, &path) {
            if route
                .filesystem
                .as_ref()
                .is_none_or(|f| f.probe(request.uri().path()))
            {
                return Ok((site, route));
            }
        }
        Err(NoMatch::Site(site))
    }

    #[cold]
    pub(super) async fn canonical_route<'a>(
        &'a self,
        request: &mut Request,
        ip: Option<IpAddr>,
        host: &str,
    ) -> Selection<'a> {
        // A rejected wire match must never leak its captures into a fallback.
        *request.params_mut() = PathParams::default();
        let path = gatel_plan::routing_path(request.uri().path())
            .ok_or(NoMatch::InvalidPath)?
            .into_owned();
        let site = self.checked_site(request, host, None)?;
        let mut routes = site.routes.iter();
        while let Some((route, params)) = self.next_candidate(&mut routes, request, ip, host, &path) {
            if let Some(file) = &route.filesystem
                && !file
                    .check(request.uri().path().to_owned())
                    .await
                    .map_err(|_| NoMatch::Unavailable)?
            {
                continue;
            }
            *request.params_mut() = params;
            return Ok((site, route));
        }
        Err(NoMatch::Site(site))
    }

    fn next_candidate<'a>(
        &self,
        routes: &mut std::slice::Iter<'a, PreparedRoute>,
        request: &Request,
        client_ip: Option<IpAddr>,
        host: &str,
        path: &str,
    ) -> Option<(&'a PreparedRoute, PathParams)> {
        // OPTIONS * has no URL path to capture.
        if !path.starts_with('/') {
            return None;
        }
        let headers = SalvoHeaders(request);
        let context = MatchContext {
            host,
            method: request.method().as_str(),
            path,
            query: request.uri().query(),
            headers: &headers,
            client_ip,
            tls: self.tls,
        };
        routes.find_map(|route| {
            if !route.methods.matches(context.method) {
                return None;
            }
            let params = match &route.path {
                PathMatch::Template(t) => {
                    gatel_plugin_runtime::path_filter(t.filter.as_ref())?.capture_decoded(path)?
                }
                pattern if pattern.matches(path) => PathParams::default(),
                _ => return None,
            };
            route
                .matchers
                .iter()
                .all(|m| m.matches(&context))
                .then_some((route, params))
        })
    }
}
