use std::cmp::Ordering;
use std::sync::Arc;

use gatel_model::Hasher;
use gatel_plugin_api::{PathCompiler, PathPart, PathPattern};

#[derive(Debug, Clone)]
pub struct Template {
    source: String,
    prefix: String,
    parts: Vec<PathPart>,
    ranks: Vec<u8>,
    pub filter: Arc<dyn PathPattern>,
}

impl PartialEq for Template {
    fn eq(&self, other: &Self) -> bool {
        self.source == other.source
    }
}
impl Eq for Template {}

/// The path a route claims.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathMatch {
    Exact(String),
    /// From `/api/*`. Stores `/api/`, and also matches the bare `/api`.
    Prefix(String),
    Template(Arc<Template>),
}

impl PathMatch {
    /// Parse a literal or legacy prefix without a runtime. Use
    /// [`crate::Registry::parse_path`] for the full configuration syntax.
    pub fn parse(raw: &str) -> Result<Self, String> {
        Self::parse_with(raw, None)
    }

    pub(crate) fn parse_with(raw: &str, compiler: Option<PathCompiler>) -> Result<Self, String> {
        if !raw.starts_with('/') {
            return Err(format!("`{raw}` must start with `/`"));
        }
        if raw.contains(['{', '}']) {
            let parse = compiler.ok_or("path templates require a runtime route compiler")?;
            let filter = parse(raw)?;
            let parts = filter.parts();
            if parts.len() > 128 {
                return Err("a path template exceeds 128 segments".into());
            }
            let mut prefix = String::from("/");
            let mut ranks = Vec::new();
            for part in &parts {
                if let PathPart::Literal(text) = part {
                    if matches!(text.as_str(), "." | "..") || text.contains(['?', '#', '*', '\\']) {
                        return Err(format!("invalid literal segment in path template `{raw}`"));
                    }
                    if ranks.is_empty() {
                        prefix.push_str(text);
                        prefix.push('/');
                        continue;
                    }
                }
                ranks.push(match part {
                    PathPart::Literal(_) => 5,
                    PathPart::Constrained => 4,
                    PathPart::Parameter => 3,
                    PathPart::NonEmptyTail => 1,
                    PathPart::Optional => 2,
                    PathPart::Tail => 0,
                });
            }
            if ranks.is_empty() {
                return Ok(Self::Exact(if prefix == "/" {
                    prefix
                } else {
                    prefix[..prefix.len() - 1].to_string()
                }));
            }
            return Ok(Self::Template(Arc::new(Template {
                source: raw.to_owned(),
                prefix,
                ranks,
                parts,
                filter,
            })));
        }
        if raw.contains('?') || raw.contains('#') {
            return Err(format!("`{raw}` must not contain a query or fragment"));
        }
        let prefix = raw.ends_with('*');
        let pattern = raw.strip_suffix('*').unwrap_or(raw);
        if pattern.contains('*') {
            return Err(format!("`{raw}` may only use `*` at the end"));
        }
        let canonical = crate::routing_path(pattern)
            .ok_or_else(|| format!("`{raw}` contains invalid path escaping or control characters"))?;
        if prefix {
            Ok(PathMatch::Prefix(canonical.into_owned()))
        } else {
            Ok(PathMatch::Exact(canonical.into_owned()))
        }
    }

    pub fn matches(&self, path: &str) -> bool {
        match self {
            PathMatch::Template(t) => path.starts_with('/') && t.filter.matches_decoded(path),
            PathMatch::Exact(expected) => path == expected,
            PathMatch::Prefix(prefix) => {
                if path.starts_with(prefix) {
                    return true;
                }
                // `/api/*` should also answer `/api`, which is what an operator
                // means and what every other proxy does.
                prefix.strip_suffix('/').is_some_and(|bare| path == bare)
            }
        }
    }

    /// Higher wins: exact beats any prefix, longer prefix beats shorter.
    pub fn specificity(&self) -> (u8, usize) {
        match self {
            PathMatch::Exact(path) => (1, path.len()),
            PathMatch::Prefix(prefix) => (0, prefix.len()),
            PathMatch::Template(t) => (0, t.prefix.len()),
        }
    }

    fn ranks(&self) -> &[u8] {
        match self {
            Self::Template(t) => &t.ranks,
            Self::Prefix(_) => &[0],
            Self::Exact(_) => &[],
        }
    }

    pub(crate) fn compare(&self, other: &Self) -> Ordering {
        self.specificity().cmp(&other.specificity()).then_with(|| {
            // A completed path beats an additional empty wildcard.
            let a = self.ranks();
            let b = other.ranks();
            let shared = a.len().min(b.len());
            a[..shared].cmp(&b[..shared]).then_with(|| b.len().cmp(&a.len()))
        })
    }

    // Compare only equal-rank candidates under the same literal prefix.
    // A differing literal segment proves disjointness even after a parameter.
    pub(crate) fn group(&self) -> (bool, &str, &[u8]) {
        let base = match self {
            Self::Template(t) => &t.prefix,
            Self::Prefix(path) | Self::Exact(path) => path,
        };
        (matches!(self, Self::Exact(_)), base, self.ranks())
    }

    pub(crate) fn disjoint(&self, other: &Self) -> bool {
        matches!((self, other), (Self::Template(a), Self::Template(b)) if
            a.parts.iter().zip(&b.parts).any(|(a,b)| matches!((a,b),
                (PathPart::Literal(x), PathPart::Literal(y)) if x != y)))
    }

    pub(crate) fn same_pattern(&self, other: &Self) -> bool {
        if self == other {
            return true;
        }
        match (self, other) {
            (Self::Template(a), Self::Template(b)) => {
                a.parts == b.parts && !a.parts.contains(&PathPart::Constrained)
            }
            (Self::Prefix(_), Self::Template(_)) | (Self::Template(_), Self::Prefix(_)) => {
                self.group() == other.group()
            }
            _ => false,
        }
    }

    pub fn describe(&self) -> String {
        match self {
            PathMatch::Template(t) => t.source.clone(),
            PathMatch::Exact(path) => escape_path_pattern(path),
            PathMatch::Prefix(prefix) => format!("{}*", escape_path_pattern(prefix)),
        }
    }

    pub fn hash_into(&self, hasher: &mut Hasher) {
        match self {
            Self::Template(t) => {
                hasher.update_str("template");
                hasher.update_str(&t.source);
            }
            Self::Exact(path) => {
                hasher.update_str("exact");
                hasher.update_str(path);
            }
            Self::Prefix(path) => {
                hasher.update_str("prefix");
                hasher.update_str(path);
            }
        }
    }
}

// Keep descriptions parseable and unambiguous: they also contribute to derived
// route identities. A literal encoded star must not become a prefix pattern.
fn escape_path_pattern(path: &str) -> String {
    path.replace('%', "%25")
        .replace('*', "%2A")
        .replace('?', "%3F")
        .replace('#', "%23")
        .replace('{', "%7B")
        .replace('}', "%7D")
}
