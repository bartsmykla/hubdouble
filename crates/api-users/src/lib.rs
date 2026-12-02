mod admin;
mod blocks;
mod device;
mod emails;
mod followers;
mod gpg;
mod graphql;
mod hovercard;
mod keys;
mod oauth;
mod params;
mod social;
mod ssh;
mod sso;
mod state;
mod users;

use hubdouble_admin::Registrar;

/// Registers what this crate owns: tables, REST operations, GraphQL fields, ref subscribers, seed kinds
/// and admin routes.
pub fn register(r: &mut Registrar<'_>) {
    state::register_tables(r.store);
    users::register(r.rest);
    emails::register(r.rest);
    followers::register(r.rest);
    keys::register(r.rest);
    gpg::register(r.rest);
    blocks::register(r.rest);
    social::register(r.rest);
    hovercard::register(r.rest);
    oauth::register(r.rest);
    device::register(r.rest);
    sso::register(r.rest);
    graphql::register(r.gql);
    admin::register(r.admin);
}
