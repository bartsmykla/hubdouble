use hubdouble_admin::Registrar;
use hubdouble_model::{Grant, Requirement, Scope};

mod conduct;
mod emojis;
mod gitignore;
mod licenses;
mod markdown;
mod media;
mod octocat;
mod overview;
mod rate;
mod root;

#[cfg(test)]
mod tests;

const READ_METADATA: Requirement = Requirement {
    any_of: &[Grant::read("metadata")],
    all_of: &[],
    scope: Scope::Repo,
    scopes: &[],
};

/// Registers what this crate owns: the meta, rate limit, emoji, gitignore, license, markdown and
/// code of conduct operations.
pub fn register(r: &mut Registrar<'_>) {
    overview::register(r);
    let rest = &mut *r.rest;
    let public = Requirement::public();
    rest.handle("meta/root", public, root::root);
    rest.handle("meta/get", public, overview::get);
    rest.handle("meta/get-octocat", public, octocat::octocat);
    rest.handle("meta/get-zen", public, octocat::zen);
    rest.handle("meta/get-all-versions", public, root::versions);
    rest.handle("rate-limit/get", public, rate::get);
    rest.handle("emojis/get", public, emojis::get);
    rest.handle(
        "codes-of-conduct/get-all-codes-of-conduct",
        public,
        conduct::list,
    );
    rest.handle("codes-of-conduct/get-conduct-code", public, conduct::get);
    rest.handle("gitignore/get-all-templates", public, gitignore::list);
    rest.handle("gitignore/get-template", public, gitignore::get);
    rest.handle("licenses/get-all-commonly-used", public, licenses::list);
    rest.handle("licenses/get", public, licenses::get);
    rest.handle("licenses/get-for-repo", READ_METADATA, licenses::for_repo);
    rest.handle("markdown/render", public, markdown::render);
    rest.handle("markdown/render-raw", public, markdown::render_raw);
}
