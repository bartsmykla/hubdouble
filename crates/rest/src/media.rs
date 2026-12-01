/// A GitHub media type, `application/vnd.github[.version][.param][+format]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GithubMedia<'a> {
    pub version: Option<&'a str>,
    pub param: Option<&'a str>,
    pub format: Option<&'a str>,
}

impl<'a> GithubMedia<'a> {
    /// Reads a media range without its parameters as GitHub does: `application` and `github`
    /// in any case but `vnd.` only in lower case, and only the names after a `.` that follows
    /// `github`, so `application/vnd.githubx+json` is a GitHub media type with no param.
    #[must_use]
    pub fn parse(media: &'a str) -> Option<Self> {
        const VENDOR: &str = "github";
        let (kind, subtype) = media.split_once('/')?;
        let vendor = subtype.strip_prefix("vnd.")?;
        if !kind.eq_ignore_ascii_case("application")
            || !vendor.get(..VENDOR.len())?.eq_ignore_ascii_case(VENDOR)
        {
            return None;
        }
        let rest = vendor.get(VENDOR.len()..)?;
        let (names, format) = match rest.split_once('+') {
            Some((names, format)) => (names, Some(format)),
            None => (rest, None),
        };
        let mut names = names
            .split('.')
            .skip(1)
            .filter(|name| !name.is_empty())
            .peekable();
        let version = names.next_if(|name| {
            name.strip_prefix('v')
                .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
        });
        Some(GithubMedia {
            version,
            param: names.next(),
            format,
        })
    }
}
