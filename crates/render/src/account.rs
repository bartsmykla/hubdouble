use hubdouble_model as m;
use serde::ser::SerializeStruct as _;
use serde::{Serialize, Serializer};

use crate::{Urls, url};

/// GitHub's `simple-user`, for users, bots and organizations as actors. It serializes
/// `followers_url`, `following_url`, `gists_url`, `starred_url`, `subscriptions_url`,
/// `organizations_url`, `repos_url`, `events_url` and `received_events_url` from `url`.
#[derive(Debug, Clone, PartialEq)]
pub struct SimpleUser {
    pub name: Option<String>,
    pub email: Option<String>,
    pub login: String,
    pub id: i64,
    pub node_id: String,
    pub avatar_url: String,
    pub gravatar_id: String,
    pub url: String,
    pub html_url: String,
    pub kind: &'static str,
    pub site_admin: bool,
    pub user_view_type: &'static str,
}

const USER_TAILS: [(&str, &str); 9] = [
    ("followers_url", "/followers"),
    ("following_url", "/following{/other_user}"),
    ("gists_url", "/gists{/gist_id}"),
    ("starred_url", "/starred{/owner}{/repo}"),
    ("subscriptions_url", "/subscriptions"),
    ("organizations_url", "/orgs"),
    ("repos_url", "/repos"),
    ("events_url", "/events{/privacy}"),
    ("received_events_url", "/received_events"),
];

impl SimpleUser {
    #[must_use]
    pub fn new(urls: &Urls, a: &m::Account) -> SimpleUser {
        let html_url = match (a.kind, a.login.strip_suffix("[bot]")) {
            (m::AccountKind::Bot, Some(slug)) => url!("{}/apps/{slug}", urls.web),
            _ => url!("{}/{}", urls.web, a.login),
        };
        SimpleUser {
            name: None,
            email: None,
            login: a.login.clone(),
            id: a.id,
            node_id: a.node_id.clone(),
            avatar_url: url!("{}/avatars/u/{}?v=4", urls.base, a.id),
            gravatar_id: String::new(),
            html_url,
            url: url!("{}/users/{}", urls.api, crate::escaped(&a.login)),
            kind: a.kind.as_str(),
            site_admin: a.site_admin,
            user_view_type: "public",
        }
    }
}

impl Serialize for SimpleUser {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let named = [&self.name, &self.email];
        let len = 12 + USER_TAILS.len() - named.iter().filter(|v| v.is_none()).count();
        let mut out = s.serialize_struct("SimpleUser", len)?;
        for (key, value) in ["name", "email"].into_iter().zip(named) {
            match value {
                Some(value) => out.serialize_field(key, value)?,
                None => out.skip_field(key)?,
            }
        }
        out.serialize_field("login", &self.login)?;
        out.serialize_field("id", &self.id)?;
        out.serialize_field("node_id", &self.node_id)?;
        out.serialize_field("avatar_url", &self.avatar_url)?;
        out.serialize_field("gravatar_id", &self.gravatar_id)?;
        out.serialize_field("url", &self.url)?;
        out.serialize_field("html_url", &self.html_url)?;
        for (key, tail) in USER_TAILS {
            out.serialize_field(key, &crate::Joined(&self.url, tail))?;
        }
        out.serialize_field("type", self.kind)?;
        out.serialize_field("site_admin", &self.site_admin)?;
        out.serialize_field("user_view_type", self.user_view_type)?;
        out.end()
    }
}

/// GitHub's `organization-simple`. It serializes `repos_url`, `events_url`, `hooks_url`,
/// `issues_url`, `members_url` and `public_members_url` from `url`.
#[derive(Debug, Clone, PartialEq)]
pub struct OrganizationSimple {
    pub login: String,
    pub id: i64,
    pub node_id: String,
    pub url: String,
    pub avatar_url: String,
    pub description: Option<String>,
}

const ORG_TAILS: [(&str, &str); 6] = [
    ("repos_url", "/repos"),
    ("events_url", "/events"),
    ("hooks_url", "/hooks"),
    ("issues_url", "/issues"),
    ("members_url", "/members{/member}"),
    ("public_members_url", "/public_members{/member}"),
];

impl OrganizationSimple {
    #[must_use]
    pub fn new(urls: &Urls, org: &m::Account) -> OrganizationSimple {
        OrganizationSimple {
            login: org.login.clone(),
            id: org.id,
            node_id: org.node_id.clone(),
            url: url!("{}/orgs/{}", urls.api, org.login),
            avatar_url: url!("{}/avatars/u/{}?v=4", urls.base, org.id),
            description: org.description.clone(),
        }
    }
}

impl Serialize for OrganizationSimple {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut out = s.serialize_struct("OrganizationSimple", 6 + ORG_TAILS.len())?;
        out.serialize_field("login", &self.login)?;
        out.serialize_field("id", &self.id)?;
        out.serialize_field("node_id", &self.node_id)?;
        out.serialize_field("url", &self.url)?;
        for (key, tail) in ORG_TAILS {
            out.serialize_field(key, &crate::Joined(&self.url, tail))?;
        }
        out.serialize_field("avatar_url", &self.avatar_url)?;
        out.serialize_field("description", &self.description)?;
        out.end()
    }
}

/// GitHub's `team-simple`, the parent of a [`Team`] and the requested teams of a pull request.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TeamSimple {
    pub id: i64,
    pub node_id: String,
    pub url: String,
    pub members_url: String,
    pub name: String,
    pub description: Option<String>,
    pub permission: &'static str,
    pub privacy: &'static str,
    pub notification_setting: &'static str,
    pub html_url: String,
    pub repositories_url: String,
    pub slug: String,
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub organization_id: i64,
}

impl TeamSimple {
    #[must_use]
    pub fn new(urls: &Urls, t: &m::Team, org: &m::Account) -> TeamSimple {
        let api = url!("{}/organizations/{}/team/{}", urls.api, t.org_id, t.id);
        TeamSimple {
            id: t.id,
            node_id: t.node_id.clone(),
            members_url: crate::joined(&api, "/members{/member}"),
            repositories_url: crate::joined(&api, "/repos"),
            url: api,
            name: t.name.clone(),
            description: t.description.clone(),
            permission: "pull",
            privacy: t.privacy.as_str(),
            notification_setting: if t.notifications_enabled {
                "notifications_enabled"
            } else {
                "notifications_disabled"
            },
            html_url: url!("{}/orgs/{}/teams/{}", urls.web, org.login, t.slug),
            slug: t.slug.clone(),
            kind: "organization",
            organization_id: t.org_id,
        }
    }
}

/// GitHub's `team`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Team {
    #[serde(flatten)]
    pub team: TeamSimple,
    pub parent: Option<TeamSimple>,
}

impl Team {
    #[must_use]
    pub fn new(urls: &Urls, t: &m::Team, org: &m::Account, parent: Option<&m::Team>) -> Team {
        Team {
            team: TeamSimple::new(urls, t, org),
            parent: parent.map(|p| TeamSimple::new(urls, p, org)),
        }
    }
}

/// GitHub's `org-membership`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct OrgMembership {
    pub url: String,
    pub state: &'static str,
    pub role: &'static str,
    pub organization_url: String,
    pub organization: OrganizationSimple,
    pub user: Option<SimpleUser>,
}

impl OrgMembership {
    #[must_use]
    pub fn new(
        urls: &Urls,
        ms: &m::Membership,
        org: &m::Account,
        user: &m::Account,
    ) -> OrgMembership {
        OrgMembership {
            url: url!("{}/orgs/{}/memberships/{}", urls.api, org.login, user.login),
            state: ms.state.as_str(),
            role: ms.role.as_str(),
            organization_url: url!("{}/orgs/{}", urls.api, org.login),
            organization: OrganizationSimple::new(urls, org),
            user: Some(SimpleUser::new(urls, user)),
        }
    }
}

/// GitHub's `team-membership`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TeamMembership {
    pub url: String,
    pub role: &'static str,
    pub state: &'static str,
}

impl TeamMembership {
    #[must_use]
    pub fn new(
        urls: &Urls,
        t: &m::Team,
        member: &m::TeamMember,
        user: &m::Account,
    ) -> TeamMembership {
        TeamMembership {
            url: url!(
                "{}/organizations/{}/team/{}/memberships/{}",
                urls.api,
                t.org_id,
                t.id,
                user.login
            ),
            role: member.role.as_str(),
            state: "active",
        }
    }
}
