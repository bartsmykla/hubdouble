use hubdouble_admin::Registrar;
use hubdouble_model::{Grant, Requirement, Scope};

mod access;
mod gists;
mod rows;
mod seed;
mod stars;
#[cfg(test)]
mod tests;
mod view;

const GISTS_WRITE: Requirement = Requirement {
    scope: Scope::User,
    any_of: &[],
    all_of: &[Grant::write("gists")],
    scopes: &[],
};

/// A read of the signed-in user's own stars, which answers an anonymous caller `401` before it
/// reads `Accept`, as live `GET /gists/starred` and `GET /gists/{gist_id}/star` with `Accept:
/// image/png` do (2026-12-02).
const SIGNED_IN: Requirement = Requirement {
    scope: Scope::User,
    any_of: &[],
    all_of: &[],
    scopes: &[],
};

/// Registers what this crate owns: gists with their files, revisions and stars, the deletion
/// subscriber that removes a deleted user's gists and stars, and the `gist` seed kind.
pub fn register(r: &mut Registrar<'_>) {
    r.store
        .register_table::<rows::Gists>()
        .register_table::<rows::Revisions>()
        .register_table::<rows::GistStars>()
        .on_delete(rows::forget);
    r.admin.kind("gist", seed::gist);
    let rest = &mut *r.rest;
    let public = Requirement::public();
    rest.handle("gists/list", public, gists::list);
    rest.handle("gists/create", GISTS_WRITE, gists::create);
    rest.handle("gists/list-public", public, gists::list_public);
    rest.handle("gists/list-starred", SIGNED_IN, gists::list_starred);
    rest.handle("gists/get", public, gists::get);
    rest.handle("gists/update", GISTS_WRITE, gists::update);
    rest.handle("gists/delete", GISTS_WRITE, gists::delete);
    rest.handle("gists/list-commits", public, gists::list_commits);
    rest.handle("gists/check-is-starred", SIGNED_IN, stars::check);
    rest.handle("gists/star", GISTS_WRITE, stars::star);
    rest.handle("gists/unstar", GISTS_WRITE, stars::unstar);
    rest.handle("gists/get-revision", public, gists::get_revision);
    rest.handle("gists/list-for-user", public, gists::list_for_user);
}
