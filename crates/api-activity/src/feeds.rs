use hubdouble_auth::Actor;
use hubdouble_model::ApiError;
use hubdouble_rest::{Ctx, Reply};
use serde::Serialize;

use crate::access::scoped;

const ATOM: &str = "application/atom+xml";

#[derive(Serialize)]
struct Link {
    href: String,
    #[serde(rename = "type")]
    media: &'static str,
}

fn link(href: &str) -> Link {
    Link {
        href: href.to_owned(),
        media: ATOM,
    }
}

#[derive(Serialize)]
struct Links {
    timeline: Link,
    user: Link,
    repository_discussions: Link,
    repository_discussions_category: Link,
    #[serde(skip_serializing_if = "Option::is_none")]
    current_user_public: Option<Link>,
    security_advisories: Link,
}

#[derive(Serialize)]
struct Feeds {
    timeline_url: String,
    user_url: String,
    repository_discussions_url: String,
    repository_discussions_category_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    current_user_public_url: Option<String>,
    security_advisories_url: String,
    _links: Links,
}

pub(crate) fn get(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let web = &ctx.urls().web;
    let timeline_url = format!("{web}/timeline");
    let user_url = format!("{web}/{{user}}");
    let repository_discussions_url = format!("{web}/{{user}}/{{repo}}/discussions");
    let repository_discussions_category_url =
        format!("{repository_discussions_url}/categories/{{category}}");
    let security_advisories_url = format!("{web}/security-advisories");
    let current_user_public_url = match ctx.actor() {
        Actor::User { user, .. } => Some(format!("{web}/{}", user.login)),
        _ => None,
    };
    let reply = Reply::json(&Feeds {
        _links: Links {
            timeline: link(&timeline_url),
            user: link(&user_url),
            repository_discussions: link(&repository_discussions_url),
            repository_discussions_category: link(&repository_discussions_category_url),
            current_user_public: current_user_public_url.as_deref().map(link),
            security_advisories: link(&security_advisories_url),
        },
        timeline_url,
        user_url,
        repository_discussions_url,
        repository_discussions_category_url,
        current_user_public_url,
        security_advisories_url,
    })?;
    scoped(ctx, reply, &[])
}
