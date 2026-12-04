use std::borrow::Cow;

use percent_encoding::percent_decode_str;

/// Decoded URL query parameters in request order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Query(Vec<(String, String)>);

impl Query {
    /// Parses `a=1&b=x+y`; `+` decodes to space and invalid UTF-8 pairs are skipped.
    #[must_use]
    pub fn parse(query: &str) -> Query {
        Query(
            query
                .split('&')
                .filter(|p| !p.is_empty())
                .filter_map(|pair| {
                    let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
                    Some((
                        decode_form_component(k).ok()?,
                        decode_form_component(v).ok()?,
                    ))
                })
                .collect(),
        )
    }

    /// Parses `a=1&b=x+y` strictly, returning an error if any key or value contains non-UTF-8
    /// percent-encoding.
    ///
    /// # Errors
    ///
    /// Returns [`std::str::Utf8Error`] when any parameter key or value is not valid UTF-8 after
    /// percent-decoding.
    pub fn parse_strict(query: &str) -> Result<Query, std::str::Utf8Error> {
        let mut pairs = Vec::new();
        for pair in query.split('&').filter(|p| !p.is_empty()) {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            let key = decode_form_component(k)?;
            let val = decode_form_component(v)?;
            pairs.push((key, val));
        }
        Ok(Query(pairs))
    }

    /// Returns the last value for `name`.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .rfind(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }

    /// Returns every value for `name` in request order.
    pub fn all<'q>(&'q self, name: &'q str) -> impl Iterator<Item = &'q str> {
        self.0
            .iter()
            .filter(move |(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0.iter().map(|(n, v)| (n.as_str(), v.as_str()))
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// Decodes one `application/x-www-form-urlencoded` component (`+` -> space, `%XX` -> byte)
/// without allocating a temporary buffer when no `+` is present.
///
/// # Errors
///
/// Returns [`std::str::Utf8Error`] when percent-decoding produces invalid UTF-8.
pub fn decode_form_component(s: &str) -> Result<String, std::str::Utf8Error> {
    let spaced = if s.as_bytes().contains(&b'+') {
        Cow::Owned(s.replace('+', " "))
    } else {
        Cow::Borrowed(s)
    };
    percent_decode_str(&spaced)
        .decode_utf8()
        .map(Cow::into_owned)
}

/// Percent-decodes a single path segment lossily.
#[must_use]
pub fn decode_segment(segment: &str) -> String {
    percent_decode_str(segment).decode_utf8_lossy().into_owned()
}
