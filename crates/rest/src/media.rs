const VENDOR: &str = "github";
const VERSIONS: [&str; 2] = ["v3", "v4"];

/// One range of an `Accept` header: the range as written, its media type without
/// parameters, and its quality, 1 without a `q` parameter.
#[derive(Debug, Clone, Copy)]
pub struct MediaRange<'a> {
    pub text: &'a str,
    pub media: &'a str,
    pub q: f32,
}

impl<'a> MediaRange<'a> {
    /// Whether the range is a GitHub media type, `application/vnd.github` with `application`
    /// and `github` in any case but `vnd.` only in lower case, as GitHub reads it.
    #[must_use]
    pub fn is_github(self) -> bool {
        Vendor::parse(self.media).is_some()
    }

    /// Whether the range is `application/json`, `application/*` or `text/*`, in any case.
    #[must_use]
    pub fn is_json(self) -> bool {
        ["application/json", "application/*", "text/*"]
            .iter()
            .any(|m| self.media.eq_ignore_ascii_case(m))
    }

    fn vendor(self) -> Option<Vendor<'a>> {
        Vendor::parse(self.media)
    }
}

/// The ranges of an `Accept` header in header order, without empty ones.
pub fn media_ranges(accept: &str) -> impl Iterator<Item = MediaRange<'_>> + Clone {
    accept
        .split(',')
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(|text| {
            let mut params = text.split(';');
            let media = params.next().unwrap_or_default().trim();
            let q = params
                .filter_map(|p| p.split_once('='))
                .find(|(name, _)| name.trim().eq_ignore_ascii_case("q"))
                .and_then(|(_, value)| value.trim().parse().ok())
                .unwrap_or(1.0);
            MediaRange { text, media, q }
        })
}

/// The ranges of an `Accept` header from the highest quality down, ranges of one quality in
/// header order. A range of quality 0 stays, last.
pub fn by_quality(accept: &str) -> impl Iterator<Item = MediaRange<'_>> + Clone {
    let below = move |level: Option<f32>| {
        media_ranges(accept)
            .map(|r| r.q)
            .filter(move |q| level.is_none_or(|level| q.total_cmp(&level).is_lt()))
            .max_by(f32::total_cmp)
    };
    std::iter::successors(below(None), move |&level| below(Some(level)))
        .flat_map(move |level| media_ranges(accept).filter(move |r| r.q.total_cmp(&level).is_eq()))
}

/// The GitHub media type that an `Accept` header asks for, read from its GitHub ranges in
/// quality order as GitHub reads them.
#[derive(Debug, Clone, Copy)]
pub struct GithubMedia<'a> {
    accept: &'a str,
}

impl<'a> GithubMedia<'a> {
    /// The GitHub media type of `accept`, or `None` when no range is a GitHub one.
    #[must_use]
    pub fn of(accept: &'a str) -> Option<Self> {
        media_ranges(accept)
            .any(MediaRange::is_github)
            .then_some(GithubMedia { accept })
    }

    fn vendors(self) -> impl Iterator<Item = Vendor<'a>> {
        by_quality(self.accept).filter_map(MediaRange::vendor)
    }

    /// The version of the first GitHub range when its first name is `v3` or `v4`. A version
    /// in a later range counts for nothing.
    #[must_use]
    pub fn version(self) -> Option<&'a str> {
        self.vendors().next().and_then(|v| v.version)
    }

    /// The names after the version of each GitHub range, in order, a repeat included. A range
    /// stops at an empty name, so `application/vnd.github..text-match` has none.
    pub fn params(self) -> impl Iterator<Item = &'a str> {
        self.vendors().flat_map(Vendor::names)
    }

    /// The format after `+` of the first range that is a GitHub or JSON type, when that range
    /// is a GitHub one whose names hold no empty one.
    #[must_use]
    pub fn format(self) -> Option<&'a str> {
        by_quality(self.accept)
            .find(|r| r.is_github() || r.is_json())
            .and_then(MediaRange::vendor)
            .and_then(|v| v.format)
    }
}

#[derive(Clone, Copy)]
struct Vendor<'a> {
    version: Option<&'a str>,
    names: Option<&'a str>,
    format: Option<&'a str>,
}

impl<'a> Vendor<'a> {
    fn parse(media: &'a str) -> Option<Self> {
        let (kind, subtype) = media.split_once('/')?;
        let vendor = subtype.strip_prefix("vnd.")?;
        if !kind.eq_ignore_ascii_case("application")
            || !vendor.get(..VENDOR.len())?.eq_ignore_ascii_case(VENDOR)
        {
            return None;
        }
        let rest = vendor.get(VENDOR.len()..)?;
        let (dotted, format) = match rest.split_once('+') {
            Some((dotted, format)) => (dotted, Some(format)),
            None => (rest, None),
        };
        let Some((_, names)) = dotted.split_once('.') else {
            return Some(Vendor {
                version: None,
                names: None,
                format,
            });
        };
        let (version, names) = match names.split_once('.') {
            Some((first, more)) if VERSIONS.contains(&first) => (Some(first), Some(more)),
            None if VERSIONS.contains(&names) => (Some(names), None),
            _ => (None, Some(names)),
        };
        let whole = names.is_none_or(|names| !names.split('.').any(str::is_empty));
        Some(Vendor {
            version,
            names,
            format: format.filter(|_| whole),
        })
    }

    fn names(self) -> impl Iterator<Item = &'a str> {
        self.names
            .into_iter()
            .flat_map(|names| names.split('.'))
            .take_while(|name| !name.is_empty())
    }
}
