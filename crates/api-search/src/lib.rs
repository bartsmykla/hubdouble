use hubdouble_admin::Registrar;
use hubdouble_gql::Conn;
use hubdouble_model::Requirement;

mod kstem;
mod plain;
mod query;
mod rest;
mod search;

/// Registers what this crate owns: `GET /search/issues`, `Query.search` and
/// `SearchResultItemConnection`.
pub fn register(r: &mut Registrar<'_>) {
    r.rest.handle(
        "search/issues-and-pull-requests",
        Requirement::public(),
        rest::issues,
    );
    r.gql.object_resolved::<Conn>("SearchResultItemConnection");
    r.gql.field("Query", "search", search::search);
    r.gql
        .field("SearchResultItemConnection", "nodes", search::nodes);
    r.gql.field(
        "SearchResultItemConnection",
        "issueCount",
        search::issue_count,
    );
}
