use http::header::LINK;
use hubdouble_api_issues::issue_view;
use hubdouble_auth::Actor;
use hubdouble_model::{ApiError, FieldError, Issue, TokenKind};
use hubdouble_render::Urls;
use hubdouble_rest::{Ctx, Page, Reply};
use hubdouble_store::{Accounts, IssueComments, Repos, Tx};
use serde::Serialize;
use serde_json::{Value, json};

use crate::query::{Filter, Is, Query, Refusal, YEARS, is_operator, sort_key, tokens};
use crate::search::{is_sha, people_known, review_comments, run, stem, targets, words};

const OPERATION_DOCS: &str =
    "https://docs.github.com/rest/search/search#search-issues-and-pull-requests";
const MISSING_DOCS: &str = "https://docs.github.com/v3/search";
const LIMIT_DOCS: &str = "https://docs.github.com/v3/search/";
const RESULTS: usize = 1000;
const TEXT_CHARS: usize = 256;
const OPERATORS: usize = 5;
const FRAGMENT_CHARS: usize = 200;
const FRAGMENT_LEAD: usize = 60;

#[derive(Serialize)]
struct Found {
    total_count: usize,
    incomplete_results: bool,
    items: Vec<Value>,
    search_type: &'static str,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    lexical_fallback_reason: Vec<&'static str>,
}

#[derive(Serialize)]
struct TextMatch {
    object_url: String,
    object_type: &'static str,
    property: &'static str,
    fragment: String,
    matches: Vec<Hit>,
}

#[derive(Serialize)]
struct Hit {
    text: String,
    indices: [usize; 2],
}

pub(crate) fn issues(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let text = ctx.query().get("q").unwrap_or_default();
    check(text)?;
    let mut q = Query::parse_rest(text);
    if q.text_chars > TEXT_CHARS {
        let message = "The search is longer than 256 characters.";
        return Err(invalid("invalid", Some(message), LIMIT_DOCS));
    }
    let semantic = match ctx.query().get("search_type") {
        Some("semantic") => Some("semantic"),
        Some("hybrid") => Some("hybrid"),
        _ => None,
    };
    if semantic.is_some() && matches!(ctx.actor(), Actor::Anonymous) {
        return Err(
            ApiError::new(401, "Semantic search requires authentication").with_docs(OPERATION_DOCS),
        );
    }
    if let Some(refusal) = q.refusal {
        return Err(refused(refusal));
    }
    if user_to_server(ctx.actor()) && !q.is_kind {
        return Err(
            ApiError::unprocessable("Query must include 'is:issue' or 'is:pull-request'")
                .with_docs(OPERATION_DOCS),
        );
    }
    let order = match ctx.query().get("order") {
        Some("asc") => "asc",
        _ => "desc",
    };
    if let Some((key, ascending)) = ctx
        .query()
        .get("sort")
        .and_then(|sort| sort_key(&format!("{sort}-{order}")))
    {
        (q.sort, q.ascending) = (key, ascending);
    }
    let (tx, urls) = (ctx.tx(), ctx.urls());
    let targets = targets(tx, ctx.actor(), &q);
    if targets.listed && !targets.visible {
        let message = "The listed users and repositories cannot be searched either because the \
                       resources do not exist or you do not have permission to view them.";
        return Err(invalid("invalid", Some(message), LIMIT_DOCS));
    }
    if !people_known(tx, ctx.actor(), &q) {
        let message = "The listed users cannot be searched either because the users do not \
                       exist or you do not have permission to view the users.";
        return Err(invalid("invalid", Some(message), LIMIT_DOCS));
    }
    let Page { page, per_page } = ctx.page_params()?;
    if (page - 1).saturating_mul(per_page) >= RESULTS {
        return Err(
            ApiError::unprocessable("Only the first 1000 search results are available")
                .with_docs(LIMIT_DOCS),
        );
    }
    let found = run(tx, ctx.git(), ctx.actor(), &q);
    let start = ((page - 1) * per_page).min(found.len());
    let end = start.saturating_add(per_page).min(found.len());
    let text_match = ctx
        .header("accept")
        .is_some_and(|a| a.contains("text-match"));
    let items = found[start..end]
        .iter()
        .map(|i| item(tx, urls, i, &q, text_match))
        .collect::<Result<_, _>>()?;
    let reaches_a_repo = !targets.listed || targets.readable;
    let fallback = semantic.map_or_else(Vec::new, |_| fallback(text, &q, reaches_a_repo));
    let search_type = match semantic {
        Some(kind) if fallback.is_empty() => kind,
        _ => "lexical",
    };
    let reply = Reply::json(&Found {
        total_count: found.len(),
        incomplete_results: false,
        items,
        search_type,
        lexical_fallback_reason: fallback,
    })?;
    if found.is_empty() {
        return Ok(reply);
    }
    let served = found.len().min(RESULTS);
    match ctx.link_header(page, served.div_ceil(per_page)) {
        Some(link) => reply.header(LINK, &link),
        None => Ok(reply),
    }
}

fn invalid(code: &str, message: Option<&str>, docs: &str) -> ApiError {
    ApiError::unprocessable("Validation Failed")
        .with_error(FieldError {
            resource: "Search".to_owned(),
            field: "q".to_owned(),
            code: code.to_owned(),
            message: message.map(str::to_owned),
            value: None,
        })
        .with_docs(docs)
}

fn check(text: &str) -> Result<(), ApiError> {
    if text.trim().is_empty() {
        return Err(invalid("missing", None, MISSING_DOCS));
    }
    if tokens(text).filter(|w| is_operator(w)).count() > OPERATORS {
        let message = "More than five AND / OR / NOT operators were used.";
        return Err(invalid("invalid", Some(message), LIMIT_DOCS));
    }
    Ok(())
}

fn user_to_server(actor: &Actor) -> bool {
    matches!(actor, Actor::User { token, .. } if token.kind == TokenKind::User && token.app_id.is_some())
}

fn refused(refusal: Refusal<'_>) -> ApiError {
    let message = match refusal {
        Refusal::OnlyOperators => "The search contains only logical operators (AND / OR / NOT) \
                                   without any search terms. Logical operators only apply to \
                                   text, not to qualifiers."
            .to_owned(),
        Refusal::NotNumeric(value) => {
            format!("\"{value}\" is not a numeric value - please provide an integer value")
        }
        Refusal::Reversed(low, high) => {
            format!(
                "the lower bound of the range ({low} .. {high}) is greater than the upper bound"
            )
        }
        Refusal::NotDate(value) => format!(
            "\"{value}\" is not a recognized date/time format. Please provide an ISO 8601 \
             date/time value, such as YYYY-MM-DD."
        ),
        Refusal::Year(year, value) => format!(
            "The year {year} in \"{value}\" is outside the accepted range {} to {}.",
            YEARS.start(),
            YEARS.end()
        ),
        Refusal::Status => "Issue status search is not available for this query.".to_owned(),
        Refusal::Linked => "Unsupported type for the closing reference filter.".to_owned(),
    };
    invalid("invalid", Some(&message), LIMIT_DOCS)
}

fn fallback(text: &str, q: &Query<'_>, reaches_a_repo: bool) -> Vec<&'static str> {
    let mut reasons = Vec::new();
    if q.wanted_terms().is_empty() {
        reasons.push("no_text_terms");
    }
    if text.contains('"') {
        reasons.push("quoted_text");
    }
    if q.filters()
        .iter()
        .any(|&(negated, f)| !negated && *f == Filter::Is(Is::Pull))
    {
        reasons.push("non_issue_target");
    }
    if text.split_whitespace().any(|w| matches!(w, "OR" | "NOT")) {
        reasons.push("or_boolean_not_supported");
    }
    if !reaches_a_repo {
        reasons.push("no_accessible_repos");
    }
    if !q.scope.title && !q.scope.body {
        reasons.push("only_non_semantic_fields_requested");
    }
    reasons
}

fn item(
    tx: &Tx,
    urls: &Urls,
    issue: &Issue,
    q: &Query<'_>,
    text_match: bool,
) -> Result<Value, ApiError> {
    let repo = tx
        .table::<Repos>()
        .get(issue.repo_id)
        .ok_or_else(ApiError::not_found)?;
    let owner = tx
        .table::<Accounts>()
        .get(repo.owner_id)
        .map_or("", |a| a.login.as_str());
    let view = issue_view(tx, urls, repo, &format!("{owner}/{}", repo.name), issue);
    let mut value = serde_json::to_value(view).map_err(|e| ApiError::internal(e.to_string()))?;
    if let Value::Object(fields) = &mut value {
        fields.remove("closed_by");
        fields.insert("score".to_owned(), json!(1.0));
        if text_match {
            let matches = serde_json::to_value(text_matches(tx, urls, issue, q))
                .map_err(|e| ApiError::internal(e.to_string()))?;
            fields.insert("text_matches".to_owned(), matches);
        }
    }
    Ok(value)
}

fn text_matches(tx: &Tx, urls: &Urls, i: &Issue, q: &Query<'_>) -> Vec<TextMatch> {
    let phrases: Vec<Vec<String>> = q
        .wanted_terms()
        .into_iter()
        .filter(|t| !is_sha(t))
        .map(words)
        .filter(|w| !w.is_empty())
        .collect();
    let mut out = Vec::new();
    if phrases.is_empty() {
        return out;
    }
    let base = format!("{}/repositories/{}", urls.api, i.repo_id);
    let issue_url = format!("{base}/issues/{}", i.number);
    let mut add = |object_url: &str, object_type, property, text: &str| {
        if let Some((fragment, matches)) = matched(text, &phrases) {
            out.push(TextMatch {
                object_url: object_url.to_owned(),
                object_type,
                property,
                fragment,
                matches,
            });
        }
    };
    if q.scope.title {
        add(&issue_url, "Issue", "title", &i.title);
    }
    if q.scope.body
        && let Some(body) = &i.body
    {
        add(&issue_url, "Issue", "body", body);
    }
    if q.scope.comments {
        for c in tx.table::<IssueComments>().children(i.id) {
            let url = format!("{base}/issues/comments/{}", c.id);
            add(&url, "IssueComment", "body", &c.body);
        }
        for (id, body) in review_comments(tx, i) {
            let url = format!("{base}/pulls/comments/{id}");
            add(&url, "ReviewComment", "body", body);
        }
    }
    out
}

fn matched(text: &str, phrases: &[Vec<String>]) -> Option<(String, Vec<Hit>)> {
    let text = text.replace("\r\n", "\n");
    let spans: Vec<(usize, usize, String, String)> = word_spans(&text)
        .map(|(start, end)| {
            let lower = text[start..end].to_lowercase();
            let stemmed = stem(&lower);
            (start, end, lower, stemmed)
        })
        .collect();
    let mut hits: Vec<(usize, usize)> = phrases
        .iter()
        .flat_map(|phrase| {
            spans
                .windows(phrase.len())
                .filter(|window| {
                    window
                        .iter()
                        .zip(phrase)
                        .all(|((_, _, word, stemmed), want)| word == want || stemmed == want)
                })
                .map(|window| (window[0].0, window[window.len() - 1].1))
                .collect::<Vec<_>>()
        })
        .collect();
    hits.sort_unstable();
    hits.dedup();
    let &(first, _) = hits.first()?;
    let (from, to) = fragment_bounds(&text, first);
    let chars = |end: usize| text[from..end].chars().count();
    let matches = hits
        .iter()
        .filter(|&&(start, end)| start >= from && end <= to)
        .map(|&(start, end)| Hit {
            text: text[start..end].to_owned(),
            indices: [chars(start), chars(end)],
        })
        .collect();
    Some((text[from..to].to_owned(), matches))
}

fn word_spans(text: &str) -> impl Iterator<Item = (usize, usize)> + '_ {
    let mut start = None;
    text.char_indices()
        .map(Some)
        .chain([None])
        .filter_map(move |next| match (next, start) {
            (Some((i, c)), None) if c.is_alphanumeric() => {
                start = Some(i);
                None
            }
            (Some((_, c)), Some(_)) if c.is_alphanumeric() => None,
            (Some((i, _)), Some(s)) => {
                start = None;
                Some((s, i))
            }
            (None, Some(s)) => Some((s, text.len())),
            _ => None,
        })
}

fn fragment_bounds(text: &str, first: usize) -> (usize, usize) {
    if text.chars().count() <= FRAGMENT_CHARS {
        return (0, text.len());
    }
    let lead = text[..first]
        .char_indices()
        .rev()
        .nth(FRAGMENT_LEAD - 1)
        .map_or(0, |(i, _)| i);
    let start = if lead == 0 {
        0
    } else {
        text[lead..first]
            .find(char::is_whitespace)
            .map_or(lead, |n| lead + n)
    };
    let end = text[start..]
        .char_indices()
        .nth(FRAGMENT_CHARS)
        .map_or(text.len(), |(i, _)| start + i);
    if end == text.len() {
        return (start, end);
    }
    let cut = text[first..end]
        .rfind(char::is_whitespace)
        .map_or(end, |n| first + n);
    (start, cut)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_field_gives_a_fragment_around_the_first_match_cut_at_whitespace() {
        // Given a body much longer than a fragment, with the match far from its start
        let body = format!(
            "{} the grammar fails {}",
            "word ".repeat(80),
            "tail ".repeat(80)
        );
        let phrases = vec![vec!["grammar".to_owned()]];

        // When the match is found
        let (fragment, hits) = matched(&body, &phrases).unwrap();

        // Then the fragment holds the match, starts and ends at whitespace, and the indices
        // point into it
        assert!(fragment.chars().count() <= FRAGMENT_CHARS, "{fragment}");
        assert!(
            fragment.starts_with(' ') && body.contains(&fragment),
            "{fragment:?}"
        );
        let [start, end] = hits[0].indices;
        let found: String = fragment.chars().skip(start).take(end - start).collect();
        assert_eq!(found, "grammar");
    }
}
