//! Preconditions against a fresh selected representation, never stale metadata.
use std::time::SystemTime;

use http::{HeaderMap, header};

use super::store::Entry;
use crate::preconditions::{single_date, tag, visit_tags};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Decision {
    Body,
    NotModified,
    Forward,
}

/// Parse client validators once, before looking up the representation.
/// Entity tags borrow the original header bytes.
pub(super) enum Condition<'a> {
    Unconditional,
    Forward,
    NoneMatch { wildcard: bool, tags: Vec<&'a [u8]> },
    ModifiedSince(Option<SystemTime>),
}

impl<'a> Condition<'a> {
    pub fn parse(headers: &'a HeaderMap) -> Self {
        if [
            header::IF_MATCH,
            header::IF_UNMODIFIED_SINCE,
            header::RANGE,
            header::IF_RANGE,
        ]
        .iter()
        .any(|name| headers.contains_key(name))
        {
            return Self::Forward;
        }
        if headers.contains_key(header::IF_NONE_MATCH) {
            let mut tags = Vec::new();
            return match visit_tags(headers, header::IF_NONE_MATCH, |_, opaque| tags.push(opaque)) {
                Some(wildcard) => Self::NoneMatch { wildcard, tags },
                None => Self::Forward,
            };
        }
        if headers.contains_key(header::IF_MODIFIED_SINCE) {
            return Self::ModifiedSince(single_date(headers, header::IF_MODIFIED_SINCE));
        }
        Self::Unconditional
    }

    pub fn evaluate(&self, entry: &Entry) -> Decision {
        match self {
            Self::Unconditional => Decision::Body,
            Self::Forward => Decision::Forward,
            _ if entry.status != 200 => Decision::Forward,
            Self::NoneMatch { wildcard, tags } => {
                let mut values = entry.headers.get_all(header::ETAG).iter();
                // Ambiguous or malformed origin validators cannot support
                // either a local 304 or an unconditional cached response.
                let matches = match values.next() {
                    None => false,
                    Some(value) => {
                        let Some((_, opaque)) = tag(value.as_bytes()) else {
                            return Decision::Forward;
                        };
                        if values.next().is_some() {
                            return Decision::Forward;
                        }
                        tags.contains(&opaque)
                    }
                };
                if *wildcard || matches {
                    Decision::NotModified
                } else {
                    Decision::Body
                }
            }
            Self::ModifiedSince(since) => {
                if let (Some(since), Some(modified)) =
                    (since, single_date(&entry.headers, header::LAST_MODIFIED))
                    && modified <= *since
                {
                    Decision::NotModified
                } else {
                    Decision::Body
                }
            }
        }
    }
}
