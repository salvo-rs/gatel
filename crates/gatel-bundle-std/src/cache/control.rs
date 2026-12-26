//! Conservative Cache-Control parsing across all field lines.
use std::borrow::Cow;
use std::collections::HashSet;

use http::header::CACHE_CONTROL;
use http::{HeaderMap, HeaderName};

/// Only these directives affect cache policy. Extension names are kept
/// during parsing for duplicate detection, then discarded.
#[derive(Default, Debug)]
pub(super) struct Control {
    pub only_if_cached: bool,
    pub no_store: bool,
    pub no_cache: bool,
    pub private: bool,
    pub public: bool,
    pub max_age: Option<u64>,
    pub s_maxage: Option<u64>,
    pub min_fresh: Option<u64>,
}

impl Control {
    pub(super) fn parse(headers: &HeaderMap) -> Result<Self, ()> {
        let mut result = Self::default();
        let mut extensions = HashSet::new();
        for value in headers.get_all(CACHE_CONTROL) {
            let text = value.to_str().map_err(|_| ())?;
            let mut start = 0;
            let mut quoted = false;
            let mut escaped = false;
            for (index, byte) in text.bytes().chain(std::iter::once(b',')).enumerate() {
                if escaped {
                    escaped = false;
                } else if quoted && byte == b'\\' {
                    escaped = true;
                } else if byte == b'"' {
                    quoted = !quoted;
                } else if byte == b',' && !quoted {
                    let entry = text[start..index].trim();
                    start = index + 1;
                    if !entry.is_empty() {
                        result.insert(entry, &mut extensions)?;
                    }
                }
            }
            if quoted || escaped {
                return Err(());
            }
        }
        Ok(result)
    }

    fn insert(&mut self, entry: &str, extensions: &mut HashSet<HeaderName>) -> Result<(), ()> {
        let (name, raw) = match entry.split_once('=') {
            Some((name, value)) => (name.trim(), Some(value.trim())),
            None => (entry, None),
        };
        // Known names are already valid tokens. Parse their values directly
        // so common request directives need no heap allocations.
        let seconds = if name.eq_ignore_ascii_case("max-age") {
            Some(&mut self.max_age)
        } else if name.eq_ignore_ascii_case("s-maxage") {
            Some(&mut self.s_maxage)
        } else if name.eq_ignore_ascii_case("min-fresh") {
            Some(&mut self.min_fresh)
        } else {
            None
        };
        if let Some(slot) = seconds {
            let value = unquote(raw.ok_or(())?)?;
            if slot.is_some() || value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                return Err(());
            }
            *slot = Some(value.parse().map_err(|_| ())?);
            return Ok(());
        }

        if let Some(value) = raw {
            if value.starts_with('"') {
                unquote(value)?;
            } else {
                HeaderName::from_bytes(value.as_bytes()).map_err(|_| ())?;
            }
        }
        let flag = if name.eq_ignore_ascii_case("only-if-cached") {
            &mut self.only_if_cached
        } else if name.eq_ignore_ascii_case("no-store") {
            &mut self.no_store
        } else if name.eq_ignore_ascii_case("no-cache") {
            &mut self.no_cache
        } else if name.eq_ignore_ascii_case("private") {
            &mut self.private
        } else if name.eq_ignore_ascii_case("public") {
            &mut self.public
        } else {
            let key = HeaderName::from_bytes(name.as_bytes()).map_err(|_| ())?;
            return extensions.insert(key).then_some(()).ok_or(());
        };
        if *flag {
            return Err(());
        }
        *flag = true;
        Ok(())
    }
}

fn unquote(value: &str) -> Result<Cow<'_, str>, ()> {
    let Some(inner) = value.strip_prefix('"') else {
        return Ok(Cow::Borrowed(value));
    };
    let inner = inner.strip_suffix('"').ok_or(())?;
    if !inner.contains(['\\', '"']) {
        return Ok(Cow::Borrowed(inner));
    }
    let mut decoded = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => decoded.push(chars.next().ok_or(())?),
            '"' => return Err(()),
            _ => decoded.push(c),
        }
    }
    Ok(Cow::Owned(decoded))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicates_are_rejected_across_field_lines_even_for_extensions() {
        for duplicate in ["MAX-AGE=2", "Only-If-Cached", "X-Extra=second"] {
            let mut headers = HeaderMap::new();
            headers.append(
                CACHE_CONTROL,
                r#"x-extra="first, \"second\"", max-age="6\0", only-if-cached"#
                    .parse()
                    .unwrap(),
            );
            headers.append(CACHE_CONTROL, "min-fresh=5".parse().unwrap());
            let parsed = Control::parse(&headers).unwrap();
            assert_eq!(parsed.max_age, Some(60));
            assert_eq!(parsed.min_fresh, Some(5));
            assert!(parsed.only_if_cached);
            headers.append(CACHE_CONTROL, duplicate.parse().unwrap());
            assert!(Control::parse(&headers).is_err(), "{duplicate}");
        }
    }

    #[test]
    fn quoted_lists_and_malformed_freshness() {
        let parse = |value: &'static str| {
            let mut headers = HeaderMap::new();
            headers.insert(CACHE_CONTROL, http::HeaderValue::from_static(value));
            Control::parse(&headers)
        };
        let control = parse("private=\"x-user, x-role\", max-age=\"60\"").unwrap();
        assert!(control.private);
        assert_eq!(control.max_age, Some(60));
        assert!(!parse("extension=\"private, no-store\"").unwrap().private);
        for invalid in [
            "max-age",
            "max-age=-1",
            "max-age=+1",
            "max-age=999999999999999999999",
            "max-age=1, MAX-AGE=2",
            "max-age=\"60",
            "private=\"x\"junk",
            "max-age=60, s-maxage=bad",
            "min-fresh=1a",
            "private, PRIVATE=\"field\"",
            "unknown=bad value",
            "unknown=\"a\"\"b\"",
        ] {
            assert!(parse(invalid).is_err(), "{invalid}");
        }
    }
}
