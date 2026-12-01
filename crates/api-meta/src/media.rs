use hubdouble_rest::Ctx;

/// One GitHub media type that a route serves beside JSON, with the content type of each form
/// that names it: plain, `+json`, `v3.` and `v3.` with `+json`.
pub(crate) struct Media {
    name: &'static str,
    types: [&'static str; 4],
}

pub(crate) const RAW: Media = Media {
    name: "raw",
    types: [
        "application/vnd.github.raw; charset=utf-8",
        "application/vnd.github.raw+json; charset=utf-8",
        "application/vnd.github.v3.raw; charset=utf-8",
        "application/vnd.github.v3.raw+json; charset=utf-8",
    ],
};

pub(crate) const HTML: Media = Media {
    name: "html",
    types: [
        "application/vnd.github.html; charset=utf-8",
        "application/vnd.github.html+json; charset=utf-8",
        "application/vnd.github.v3.html; charset=utf-8",
        "application/vnd.github.v3.html+json; charset=utf-8",
    ],
};

impl Media {
    /// The content type of the answer when a range of `Accept` asks for this media type.
    pub(crate) fn asked(&self, ctx: &Ctx<'_>) -> Option<&'static str> {
        ctx.header("accept")?.split(',').find_map(|range| {
            let media = range.split(';').next()?.trim();
            let kind = media.strip_prefix("application/vnd.github.")?;
            let (versioned, kind) = kind.strip_prefix("v3.").map_or((0, kind), |k| (2, k));
            let (json, kind) = kind.strip_suffix("+json").map_or((0, kind), |k| (1, k));
            (kind == self.name).then(|| self.types[versioned + json])
        })
    }
}
