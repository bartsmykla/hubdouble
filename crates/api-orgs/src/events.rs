use hubdouble_model::{Account, Event, Membership, RepoRole, Team, Timestamp, node_id};
use hubdouble_render::{OrgMembership, SimpleUser, Urls};
use hubdouble_store::{Accounts, Teams, Tx, TxMut};
use serde_json::{Map, Value, json};

use crate::team_state::TeamInvitations;
use crate::view;

pub struct Source<'a> {
    pub org: &'a Account,
    pub sender: i64,
}

impl Source<'_> {
    fn send(
        &self,
        tx: &mut TxMut<'_>,
        event: &'static str,
        action: Option<&'static str>,
        repo_id: Option<i64>,
        payload: Value,
    ) {
        let Value::Object(payload) = payload else {
            return;
        };
        hubdouble_hooks::emit(
            tx,
            Event {
                name: event,
                action,
                repo_id,
                org_id: Some(self.org.id),
                sender_id: self.sender,
                app_id: None,
                installation_id: None,
                payload,
            },
        );
    }
}

pub fn organization(
    tx: &mut TxMut<'_>,
    source: &Source<'_>,
    action: &'static str,
    membership: &Membership,
    user: &Account,
) {
    let urls = Urls::new(tx.config(), "");
    let mut body = json!(OrgMembership::new(&urls, membership, source.org, user));
    if let Some(fields) = body.as_object_mut() {
        fields.remove("organization");
    }
    source.send(
        tx,
        "organization",
        Some(action),
        None,
        json!({ "membership": body }),
    );
}

pub fn invitation(
    tx: &mut TxMut<'_>,
    source: &Source<'_>,
    membership: &Membership,
    user: &Account,
    now: Timestamp,
) {
    let urls = Urls::new(tx.config(), "");
    let teams = tx.table::<Teams>();
    let team_count = tx
        .table::<TeamInvitations>()
        .of_user(user.id)
        .filter(|(team, _)| teams.get(*team).is_some_and(|t| t.org_id == source.org.id))
        .count();
    let invitation = invitation_body(
        tx,
        &urls,
        source.org,
        membership,
        user,
        (source.sender, now),
        team_count,
    );
    source.send(
        tx,
        "organization",
        Some("member_invited"),
        None,
        json!({
            "invitation": invitation,
            "user": SimpleUser::new(&urls, user),
        }),
    );
}

/// GitHub's `organization-invitation` of a pending organization membership, sent by the
/// inviter at the time of `sent`, with the number of the organization's teams that the
/// invitation holds.
pub fn invitation_body(
    tx: &Tx,
    urls: &Urls,
    org: &Account,
    membership: &Membership,
    user: &Account,
    sent: (i64, Timestamp),
    team_count: usize,
) -> Value {
    let (inviter, created_at) = sent;
    let inviter = tx.table::<Accounts>().author(inviter);
    let id = membership.id;
    let role = match membership.role {
        hubdouble_model::OrgRole::Admin => "admin",
        hubdouble_model::OrgRole::Member => "direct_member",
    };
    json!({
        "id": id, "node_id": node_id::entity("OI", id), "login": user.login,
        "email": user.email, "role": role, "created_at": created_at,
        "failed_at": null, "failed_reason": null,
        "inviter": SimpleUser::new(urls, inviter), "team_count": team_count,
        "invitation_teams_url": format!("{}/organizations/{}/invitations/{id}/teams", urls.api, org.id),
    })
}

pub fn membership(
    tx: &mut TxMut<'_>,
    source: &Source<'_>,
    action: &'static str,
    team: &Team,
    user: &Account,
) {
    let urls = Urls::new(tx.config(), "");
    let body = team_payload(tx, &urls, team, source.org);
    source.send(
        tx,
        "membership",
        Some(action),
        None,
        json!({
            "scope": "team",
            "team": body,
            "member": SimpleUser::new(&urls, user),
        }),
    );
}

pub fn collaborator(
    tx: &mut TxMut<'_>,
    source: &Source<'_>,
    repo_id: i64,
    user: &Account,
    before: Option<RepoRole>,
    after: Option<RepoRole>,
) {
    let action = match (before, after) {
        (None, Some(_)) => "added",
        (Some(_), None) => "removed",
        (Some(old), Some(new)) if old != new => "edited",
        _ => return,
    };
    let urls = Urls::new(tx.config(), "");
    let mut body = json!({ "member": SimpleUser::new(&urls, user) });
    if action == "edited" {
        body["changes"] = json!({ "old_permission": { "from": legacy_role(before) } });
    }
    source.send(tx, "member", Some(action), Some(repo_id), body);
}

fn legacy_role(role: Option<RepoRole>) -> &'static str {
    match role {
        Some(RepoRole::Read) => "pull",
        Some(RepoRole::Write) => "push",
        Some(role) => role.as_str(),
        None => "none",
    }
}

pub fn team(
    tx: &mut TxMut<'_>,
    source: &Source<'_>,
    action: &'static str,
    team: &Team,
    repo_id: Option<i64>,
    changes: Option<Map<String, Value>>,
) {
    let urls = Urls::new(tx.config(), "");
    let mut body = json!({ "team": team_payload(tx, &urls, team, source.org) });
    if let Some(changes) = changes {
        body["changes"] = Value::Object(changes);
    }
    source.send(tx, "team", Some(action), repo_id, body);
}

/// GitHub's `team_add`, which goes with `team` `added_to_repository` when a repository joins a
/// team.
pub fn team_add(tx: &mut TxMut<'_>, source: &Source<'_>, team: &Team, repo_id: i64) {
    let urls = Urls::new(tx.config(), "");
    let body = json!({ "team": team_payload(tx, &urls, team, source.org) });
    source.send(tx, "team_add", None, Some(repo_id), body);
}

fn team_payload(tx: &Tx, urls: &Urls, team: &Team, org: &Account) -> Value {
    let mut body = json!(view::team_simple(tx, urls, team, org));
    if let Some(parent) = team.parent_id.and_then(|id| tx.table::<Teams>().get(id)) {
        body["parent"] = json!(view::team_simple(tx, urls, parent, org));
    }
    body
}
