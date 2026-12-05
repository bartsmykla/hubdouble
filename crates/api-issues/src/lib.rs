mod across;
mod assignees;
mod comments;
mod cursor;
mod dependencies;
mod events;
mod graphql;
mod issue_labels;
mod issues;
mod labels;
mod links;
mod milestones;
mod pins;
mod reactions;
mod related;
mod relations;
mod shared;
mod sub_issues;

use hubdouble_admin::Registrar;

pub use dependencies::{Dependencies, Dependency};
pub use links::{closing_issues, closing_pull_candidates};
pub use milestones::{
    IssueMilestone, IssueMilestones, Milestone, MilestoneNumber, MilestoneNumbers, Milestones,
};
pub use pins::{PinnedComment, PinnedComments};
pub use related::{Relation, Relations};
pub use shared::{comment_view, issue_view};
pub use sub_issues::{SubIssue, SubIssues};

use crate::shared::{ISSUES_READ, ISSUES_WRITE, READ, WRITE};

/// Registers what this crate owns: the issue event, comment pin, manual link, sub-issue,
/// dependency and related issue side tables, the `issue_link` kind,
/// the ref subscriber that closes issues from commits and pull requests on the default branch,
/// the issue, label, comment, comment pin and reaction operations, and the `Issue`,
/// `IssueComment` and `Repository.issue` GraphQL types and fields.
pub fn register(r: &mut Registrar<'_>) {
    r.store.register_table::<events::IssueEvents>();
    r.store.register_table::<links::IssueLinks>();
    r.store.register_table::<links::MergeCloses>();
    r.store
        .register_table::<links::CommitCloses>()
        .on_delete(links::forget);
    r.store.register_table::<milestones::Milestones>();
    r.store.register_table::<milestones::MilestoneNumbers>();
    r.store
        .register_table::<milestones::IssueMilestones>()
        .on_delete(milestones::forget);
    r.store
        .register_table::<pins::PinnedComments>()
        .on_delete(pins::forget);
    r.store
        .register_table::<sub_issues::SubIssues>()
        .on_delete(sub_issues::forget);
    r.store
        .register_table::<dependencies::Dependencies>()
        .on_delete(dependencies::forget);
    r.store
        .register_table::<related::Relations>()
        .on_delete(related::forget);
    r.git.on_ref_update(links::ref_updated);
    r.admin.kind("issue_link", links::seed);

    let rest = &mut *r.rest;
    rest.handle("issues/list-for-repo", ISSUES_READ, issues::list);
    rest.handle("issues/create", ISSUES_WRITE, issues::create);
    rest.handle("issues/get", ISSUES_READ, issues::get);
    rest.handle("issues/update", WRITE, issues::update);
    rest.handle("issues/lock", WRITE, issues::lock);
    rest.handle("issues/unlock", WRITE, issues::unlock);
    rest.handle("issues/list-events", READ, events::list);
    rest.handle(
        "issues/list-events-for-repo",
        ISSUES_READ,
        events::list_for_repo,
    );
    rest.handle("issues/get-event", READ, events::get);
    rest.handle("issues/add-labels", WRITE, issues::add_labels);
    rest.handle("issues/list-labels-for-repo", READ, labels::list);
    rest.handle("issues/create-label", WRITE, labels::create);
    rest.handle("issues/update-label", WRITE, labels::update);
    rest.handle("issues/get-label", READ, labels::get);
    rest.handle("issues/delete-label", WRITE, labels::delete);
    rest.handle("issues/list-labels-on-issue", READ, issue_labels::list);
    rest.handle("issues/set-labels", WRITE, issue_labels::set);
    rest.handle("issues/remove-label", WRITE, issue_labels::remove);
    rest.handle("issues/remove-all-labels", WRITE, issue_labels::remove_all);
    rest.handle("issues/list-milestones", READ, milestones::list);
    rest.handle("issues/create-milestone", WRITE, milestones::create);
    rest.handle("issues/get-milestone", READ, milestones::get);
    rest.handle("issues/update-milestone", WRITE, milestones::update);
    rest.handle("issues/delete-milestone", WRITE, milestones::delete);
    rest.handle("issues/list-labels-for-milestone", READ, milestones::labels);
    rest.handle("issues/list-assignees", READ, assignees::list);
    rest.handle("issues/check-user-can-be-assigned", READ, assignees::check);
    rest.handle(
        "issues/check-user-can-be-assigned-to-issue",
        READ,
        assignees::check_on_issue,
    );
    rest.handle("issues/add-assignees", WRITE, assignees::add);
    rest.handle("issues/remove-assignees", WRITE, assignees::remove);
    rest.handle("issues/list", across::SIGNED_IN, across::list);
    rest.handle(
        "issues/list-for-authenticated-user",
        across::SIGNED_IN,
        across::list_for_user,
    );
    rest.handle(
        "issues/list-for-org",
        across::SIGNED_IN,
        across::list_for_org,
    );
    rest.handle("issues/list-comments", READ, comments::list);
    rest.handle(
        "issues/list-comments-for-repo",
        READ,
        comments::list_for_repo,
    );
    rest.handle("issues/create-comment", WRITE, comments::create);
    rest.handle("issues/get-comment", READ, comments::get);
    rest.handle("issues/update-comment", WRITE, comments::update);
    rest.handle("issues/delete-comment", WRITE, comments::delete);
    rest.handle("issues/pin-comment", ISSUES_WRITE, pins::pin);
    rest.handle("issues/unpin-comment", ISSUES_WRITE, pins::unpin);
    register_reactions(rest);
    register_relationships(rest);

    graphql::register(r.gql);
}

fn register_relationships(rest: &mut hubdouble_rest::Registry) {
    rest.handle("issues/list-sub-issues", ISSUES_READ, sub_issues::list);
    rest.handle("issues/add-sub-issue", ISSUES_WRITE, sub_issues::add);
    rest.handle("issues/remove-sub-issue", ISSUES_WRITE, sub_issues::remove);
    rest.handle(
        "issues/reprioritize-sub-issue",
        ISSUES_WRITE,
        sub_issues::reprioritize,
    );
    rest.handle("issues/get-parent", ISSUES_READ, sub_issues::parent);
    rest.handle(
        "issues/list-dependencies-blocked-by",
        ISSUES_READ,
        dependencies::list_blocked_by,
    );
    rest.handle(
        "issues/add-blocked-by-dependency",
        relations::CHECKED_BY_HANDLER,
        dependencies::add,
    );
    rest.handle(
        "issues/remove-dependency-blocked-by",
        relations::CHECKED_BY_HANDLER,
        dependencies::remove,
    );
    rest.handle(
        "issues/list-dependencies-blocking",
        ISSUES_READ,
        dependencies::list_blocking,
    );
    rest.handle("issues/list-relates-to", ISSUES_READ, related::list);
    rest.handle("issues/add-relates-to", ISSUES_WRITE, related::add);
    rest.handle("issues/remove-relates-to", ISSUES_WRITE, related::remove);
}

fn register_reactions(rest: &mut hubdouble_rest::Registry) {
    rest.handle(
        "reactions/list-for-issue-comment",
        ISSUES_READ,
        reactions::list_for_comment,
    );
    rest.handle(
        "reactions/create-for-issue-comment",
        ISSUES_WRITE,
        reactions::create_for_comment,
    );
    rest.handle(
        "reactions/delete-for-issue-comment",
        ISSUES_WRITE,
        reactions::delete_for_comment,
    );
    rest.handle(
        "reactions/list-for-issue",
        ISSUES_READ,
        reactions::list_for_issue,
    );
    rest.handle(
        "reactions/create-for-issue",
        ISSUES_WRITE,
        reactions::create_for_issue,
    );
    rest.handle(
        "reactions/delete-for-issue",
        ISSUES_WRITE,
        reactions::delete_for_issue,
    );
}
