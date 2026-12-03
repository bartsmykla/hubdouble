use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};

use foldhash::fast::FixedState;
use http::header::LINK;
use hubdouble_api_issues::issue_view;
use hubdouble_auth::Actor;
use hubdouble_model::{ApiError, FieldError, Issue, TokenKind};
use hubdouble_render::Urls;
use hubdouble_rest::{Ctx, GithubMedia, Page, Reply, Vnd, accept_header};
use hubdouble_store::{Accounts, IssueComments, Repos, Tx};
use serde::Serialize;
use serde_json::{Value, json};

use crate::kstem::kstem;
use crate::plain::{Indents, plain_text};
use crate::query::{Filter, Is, Query, Refusal, YEARS, is_operator, sort_key, tokens};
use crate::search::{
    PHRASE_SLOP, TEXT_CHARS, TOO_LONG, Token, analyzed, each_word, folded, organization_scope,
    people_known, review_bodies, review_comments, run, targets, words,
};

const OPERATION_DOCS: &str =
    "https://docs.github.com/rest/search/search#search-issues-and-pull-requests";
const MISSING_DOCS: &str = "https://docs.github.com/v3/search";
const LIMIT_DOCS: &str = "https://docs.github.com/v3/search/";
const RESULTS: usize = 1000;
const REPOSITORIES: usize = 4000;
const OPERATORS: usize = 5;
const FRAGMENT_UNITS: usize = 200;
const TOKEN_UNITS: usize = 255;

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
    object_type: Option<&'static str>,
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
    if text.trim().is_empty() {
        return Err(invalid("missing", None, MISSING_DOCS));
    }
    let Page { page, per_page } = ctx.page_params()?;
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
    let mut q = Query::parse_rest(text);
    if matches!(ctx.actor(), Actor::Anonymous) {
        q.clauses.retain(|clause| {
            !matches!(
                clause.any[..],
                [Filter::Team(_) | Filter::TeamReviewRequested(_)]
            )
        });
    }
    if let Some(error) = refusal(ctx.tx(), ctx.actor(), text, &q) {
        return Err(error);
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
        .filter(|sort| !sort.bytes().any(|b| b.is_ascii_uppercase()))
        .and_then(|sort| sort_key(&format!("{sort}-{order}")))
    {
        (q.sort, q.ascending) = (key, ascending);
        q.then.clear();
    }
    let (tx, urls) = (ctx.tx(), ctx.urls());
    let targets = targets(tx, ctx.actor(), &q);
    if targets.listed && !targets.visible {
        let message = "The listed users and repositories cannot be searched either because the \
                       resources do not exist or you do not have permission to view them.";
        return Err(invalid("invalid", Some(message), LIMIT_DOCS));
    }
    if let Some(linked @ (Refusal::Linked | Refusal::LinkedType)) = q.refusal {
        return Err(refused(linked, false));
    }
    if (page - 1).saturating_mul(per_page) >= RESULTS {
        return Err(
            ApiError::unprocessable("Only the first 1000 search results are available")
                .with_docs(LIMIT_DOCS),
        );
    }
    let found = run(tx, ctx.git(), ctx.actor(), &q, REPOSITORIES);
    let start = ((page - 1) * per_page).min(found.len());
    let end = start.saturating_add(per_page).min(found.len());
    let text_match = accept_header(ctx.headers()).is_some_and(|a| wants_text_matches(&a));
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

fn user_to_server(actor: &Actor) -> bool {
    matches!(actor, Actor::User { token, .. } if token.kind == TokenKind::User && token.app_id.is_some())
}

fn refusal(tx: &Tx, actor: &Actor, text: &str, q: &Query<'_>) -> Option<ApiError> {
    if q.refusal == Some(Refusal::OnlyOperators) {
        return Some(refused(Refusal::OnlyOperators, false));
    }
    if q.text_chars > TEXT_CHARS {
        return Some(invalid("invalid", Some(TOO_LONG), LIMIT_DOCS));
    }
    if tokens(text).filter(|w| is_operator(w)).count() > OPERATORS {
        let message = "More than five AND / OR / NOT operators were used.";
        return Some(invalid("invalid", Some(message), LIMIT_DOCS));
    }
    let unknown_status = q.refusal == Some(Refusal::Status);
    let organizations = (unknown_status || q.issue_status) && organization_scope(tx, actor, q);
    if unknown_status || (q.issue_status && !organizations) {
        return Some(refused(Refusal::Status, organizations));
    }
    if !people_known(tx, actor, q) {
        let message = "The listed users cannot be searched either because the users do not \
                       exist or you do not have permission to view the users.";
        return Some(invalid("invalid", Some(message), LIMIT_DOCS));
    }
    q.refusal
        .filter(|refusal| !matches!(refusal, Refusal::Linked | Refusal::LinkedType))
        .map(|refusal| refused(refusal, organizations))
}

fn refused(refusal: Refusal<'_>, organizations: bool) -> ApiError {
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
        Refusal::Status if organizations => {
            "Unknown issue status. Use an exact status name or category key.".to_owned()
        }
        Refusal::Status => "Issue status search is not available for this query.".to_owned(),
        Refusal::Project => "An invalid project was specified.".to_owned(),
        Refusal::Linked => "Unsupported type for the closing reference filter.".to_owned(),
        Refusal::LinkedType => {
            "Cannot search for the closing reference for the same type as the type filter."
                .to_owned()
        }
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

fn wants_text_matches(accept: &str) -> bool {
    GithubMedia::of(accept, Vnd::Lower)
        .is_some_and(|github| github.params().any(|p| p == "text-match"))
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
    let phrases = Wanted::of(q.lit.iter().copied());
    if phrases.phrases.is_empty() {
        return Vec::new();
    }
    let base = format!("{}/repositories/{}", urls.api, i.repo_id);
    let issue_url = format!("{base}/issues/{}", i.number);
    let found = |object_url: String, object_type, property, text: &str, indents: &Indents| {
        matched(text, indents, &phrases).map(|(fragment, matches)| TextMatch {
            object_url,
            object_type,
            property,
            fragment,
            matches,
        })
    };
    let plain = |object_url: String, object_type, markdown: &str| {
        let plain = plain_text(markdown);
        found(object_url, object_type, "body", &plain.text, &plain.indents)
    };
    let comment = q.scope.comments.then(|| {
        let issue_comments = tx
            .table::<IssueComments>()
            .children(i.id)
            .map(|c| (Some(("issues", "IssueComment", c.id)), c.body.as_str()));
        let review_comments =
            review_comments(tx, i).map(|(id, body)| (Some(("pulls", "ReviewComment", id)), body));
        let reviews = review_bodies(tx, i).map(|body| (None, body));
        issue_comments
            .chain(review_comments)
            .chain(reviews)
            .find_map(|(comment, body)| {
                let plain = plain_text(body);
                let (fragment, matches) = matched(&plain.text, &plain.indents, &phrases)?;
                let (object_url, object_type) = match comment {
                    Some((path, kind, id)) => (format!("{base}/{path}/comments/{id}"), Some(kind)),
                    None => (urls.api.clone(), None),
                };
                Some(TextMatch {
                    object_url,
                    object_type,
                    property: "body",
                    fragment,
                    matches,
                })
            })
    });
    let title = q.scope.title.then(|| {
        found(
            issue_url.clone(),
            Some("Issue"),
            "title",
            &i.title,
            &Indents::default(),
        )
    });
    let body = match &i.body {
        Some(body) if q.scope.body => plain(issue_url, Some("Issue"), body),
        _ => None,
    };
    match (title.flatten(), body, comment.flatten()) {
        (Some(title), Some(body), Some(comment)) => vec![comment, title, body],
        (title, body, comment) => title.into_iter().chain(body).chain(comment).collect(),
    }
}

struct Wanted {
    phrases: Vec<Vec<String>>,
    quoted_at: Vec<Vec<usize>>,
    plain_at: HashMap<String, usize>,
}

impl Wanted {
    /// The phrases that light a field: the tokens of a quoted word of the query as one
    /// phrase, and each token of a word without quotes alone, as Lucene reads a phrase query
    /// and the term queries of the tokens of one word.
    fn of<'w>(clauses: impl IntoIterator<Item = (&'w str, bool)>) -> Wanted {
        let mut wanted = Wanted {
            phrases: Vec::new(),
            quoted_at: Vec::new(),
            plain_at: HashMap::new(),
        };
        for (at, (text, quoted)) in clauses.into_iter().enumerate() {
            let tokens = words(text);
            if quoted && tokens.len() > 1 {
                wanted.add(tokens, Some(at));
                continue;
            }
            for token in tokens {
                wanted.plain_at.insert(token.clone(), at);
                wanted.add(vec![token], None);
            }
        }
        wanted
    }

    fn add(&mut self, phrase: Vec<String>, quoted_at: Option<usize>) {
        let known = self
            .phrases
            .iter()
            .position(|known| *known == phrase)
            .unwrap_or_else(|| {
                self.phrases.push(phrase);
                self.quoted_at.push(Vec::new());
                self.phrases.len() - 1
            });
        self.quoted_at[known].extend(quoted_at);
    }
}

fn matched(text: &str, indents: &Indents, wanted: &Wanted) -> Option<(String, Vec<Hit>)> {
    let phrases = &wanted.phrases;
    let words = analyzed(text);
    let places = WordPlaces::of(&words, phrases);
    let tokens = lucene_tokens(text, indents);
    let mut starts = PhraseStarts::new(text, &tokens, wanted, (&words, &places.keys));
    let mut lit = vec![(false, false); words.len()];
    for (index, phrase) in phrases.iter().enumerate() {
        light(&words, &places, (index, phrase), &mut lit, &mut starts);
    }
    let terms: Vec<(usize, &str)> = words
        .iter()
        .zip(&lit)
        .flat_map(|(token, &(as_word, as_stem))| {
            [(as_word, &token.word), (as_stem, &token.stemmed)]
                .into_iter()
                .filter(|&(on, _)| on)
                .map(|(_, key)| (token.start, key.as_str()))
        })
        .collect();
    let (from, to) = best_fragment(&fragments(text, indents, &tokens, &starts.first), &terms)?;
    let token_of = |byte: usize| {
        let at = tokens.partition_point(|&(start, _, _)| start <= byte);
        at.checked_sub(1).filter(|&i| byte < tokens[i].1)
    };
    let mut hits: Vec<(usize, usize, Option<usize>)> = Vec::new();
    for &Token { start, end, .. } in words
        .iter()
        .zip(&lit)
        .filter(|&(_, &(as_word, as_stem))| as_word || as_stem)
        .map(|(w, _)| w)
    {
        if start < from || end > to {
            continue;
        }
        let token = token_of(start);
        match hits.last_mut() {
            Some(last)
                if start <= last.1
                    || (token.is_some() && last.2 == token)
                    || text[last.1..start].chars().all(char::is_whitespace) =>
            {
                (last.1, last.2) = (last.1.max(end), token);
            }
            _ => hits.push((start, end, token)),
        }
    }
    let chars = |end: usize| {
        text[from..end].chars().count() + indents.added_before(end) - indents.added_before(from)
    };
    let matches = hits
        .iter()
        .map(|&(start, end, _)| Hit {
            text: indents.expand(text, start, end),
            indices: [chars(start), chars(end)],
        })
        .collect();
    Some((indents.expand(text, from, to), matches))
}

/// For each distinct phrase word, the positions of the tokens that hold it as written or as
/// their `KStem` form, and beside them the indices of those tokens.
type Keys<'k> = HashMap<&'k str, usize, FixedState>;

struct WordPlaces<'p> {
    keys: Keys<'p>,
    at: Vec<Vec<usize>>,
    tokens: Vec<Vec<usize>>,
    stem_of: Vec<Option<usize>>,
}

impl<'p> WordPlaces<'p> {
    fn of(words: &[Token], phrases: &'p [Vec<String>]) -> Self {
        let mut keys = Keys::default();
        for want in phrases.iter().flatten() {
            let next = keys.len();
            keys.entry(want.as_str()).or_insert(next);
        }
        let mut places = WordPlaces {
            at: vec![Vec::new(); keys.len()],
            tokens: vec![Vec::new(); keys.len()],
            stem_of: vec![None; keys.len()],
            keys,
        };
        for (index, token) in words.iter().enumerate() {
            let own = places.keys.get(token.word.as_str()).copied();
            if let Some(key) = own {
                places.at[key].push(token.at);
                places.tokens[key].push(index);
            }
            let stem = (token.stemmed != token.word)
                .then(|| places.keys.get(token.stemmed.as_str()).copied())
                .flatten()
                .filter(|&key| Some(key) != own);
            if let Some(key) = stem {
                places.at[key].push(token.at);
                places.tokens[key].push(index);
                if let Some(word_key) = own {
                    places.stem_of[word_key] = Some(key);
                }
            }
        }
        places
    }
}

struct PhraseStarts<'t> {
    text: &'t str,
    tokens: &'t [(usize, usize, usize)],
    wanted: &'t Wanted,
    words: &'t [Token],
    keys: &'t Keys<'t>,
    word_tokens: Vec<(usize, usize)>,
    terms: Vec<Option<[Option<usize>; 2]>>,
    phrase: Option<usize>,
    clauses: Vec<Option<usize>>,
    first: Vec<Option<(usize, usize)>>,
}

impl<'t> PhraseStarts<'t> {
    fn new(
        text: &'t str,
        tokens: &'t [(usize, usize, usize)],
        wanted: &'t Wanted,
        (words, keys): (&'t [Token], &'t Keys<'t>),
    ) -> Self {
        PhraseStarts {
            text,
            tokens,
            wanted,
            words,
            keys,
            word_tokens: Vec::new(),
            terms: Vec::new(),
            phrase: None,
            clauses: Vec::new(),
            first: Vec::new(),
        }
    }

    /// Keeps, for each distinct phrase word of `phrase`, the first quoted clause of that
    /// phrase after the last plain clause of the word.
    fn clauses_of(&mut self, phrase: usize) {
        let (quoted_at, plain_at) = (&self.wanted.quoted_at[phrase], &self.wanted.plain_at);
        self.clauses.clear();
        self.clauses.resize(self.keys.len(), None);
        for word in &self.wanted.phrases[phrase] {
            let cleared = plain_at.get(word);
            self.clauses[self.keys[word.as_str()]] = quoted_at
                .iter()
                .copied()
                .find(|&at| cleared.is_none_or(|&cleared| cleared < at));
        }
        self.phrase = Some(phrase);
    }

    fn fill(&mut self) {
        let tokens = self.tokens;
        let mut at = 0;
        let mut token_at = |byte: usize| {
            while tokens
                .get(at + 1)
                .is_some_and(|&(start, _, _)| start <= byte)
            {
                at += 1;
            }
            at
        };
        self.word_tokens = self
            .words
            .iter()
            .filter(|token| !token.whole)
            .map(|token| (token_at(token.start), token_at(token.end - 1)))
            .collect();
        self.terms = vec![None; tokens.len()];
        self.first = vec![None; tokens.len()];
    }

    fn add(&mut self, phrase: usize, from: usize, to: usize) {
        let Some(&lowest) = self.wanted.quoted_at[phrase].first() else {
            return;
        };
        if self.first.len() < self.tokens.len() {
            self.fill();
        }
        if self.phrase != Some(phrase) {
            self.clauses_of(phrase);
        }
        let (Some(&(start, _)), Some(&(_, last))) =
            (self.word_tokens.get(from), self.word_tokens.get(to))
        else {
            return;
        };
        let (text, keys, next) = (self.text, self.keys, self.tokens.get(start + 1));
        let (Some(first), Some(forms), Some(&(from, to, _))) =
            (self.first.get_mut(start), self.terms.get_mut(start), next)
        else {
            return;
        };
        if first.is_some_and(|(known, _)| known < lowest) {
            return;
        }
        let forms = forms.get_or_insert_with(|| {
            let term = folded(&text[from..to]);
            let stemmed = kstem(&term);
            [term.as_str(), &*stemmed].map(|form| keys.get(form).copied())
        });
        let Some(clause) = forms
            .iter()
            .flatten()
            .filter_map(|&key| self.clauses[key])
            .min()
        else {
            return;
        };
        match first {
            Some((known, end)) if *known == clause => *end = (*end).min(last),
            Some((known, _)) if *known < clause => {}
            _ => *first = Some((clause, last)),
        }
    }
}

fn light(
    words: &[Token],
    word_places: &WordPlaces<'_>,
    (index, phrase): (usize, &[String]),
    lit: &mut [(bool, bool)],
    starts: &mut PhraseStarts<'_>,
) {
    let mut distinct: Vec<(&str, usize)> = Vec::new();
    let mut group: HashMap<usize, usize> = HashMap::new();
    let clauses: Vec<usize> = phrase
        .iter()
        .map(|want| {
            let key = word_places.keys[want.as_str()];
            *group.entry(key).or_insert_with(|| {
                distinct.push((want, key));
                distinct.len() - 1
            })
        })
        .collect();
    let places: Vec<&[usize]> = distinct
        .iter()
        .map(|&(_, key)| word_places.at[key].as_slice())
        .collect();
    if places.iter().any(|at| at.is_empty()) {
        return;
    }
    let shared = distinct
        .iter()
        .any(|&(_, key)| word_places.stem_of[key].is_some_and(|stem| group.contains_key(&stem)));
    let spans = if shared {
        clause_spans(&places, &clauses)
    } else {
        group_spans(&places, &clauses)
    };
    let mut covered: Vec<(usize, usize)> = Vec::new();
    for (from, to) in spans {
        starts.add(index, from, to);
        match covered.last_mut() {
            Some(last) if from <= last.1 => last.1 = last.1.max(to),
            _ => covered.push((from, to)),
        }
    }
    for (&(want, key), &at) in distinct.iter().zip(&places) {
        let mut span = 0;
        for (&p, &index) in at.iter().zip(&word_places.tokens[key]) {
            while covered.get(span).is_some_and(|&(_, to)| to < p) {
                span += 1;
            }
            if covered.get(span).is_some_and(|&(from, _)| from <= p) {
                if words[index].word == want {
                    lit[index].0 = true;
                } else {
                    lit[index].1 = true;
                }
            }
        }
    }
}

fn push_span(spans: &mut Vec<(usize, usize)>, len: usize, span: (usize, usize)) {
    if span.1 < span.0 + len + PHRASE_SLOP && spans.last() != Some(&span) {
        spans.push(span);
    }
}

fn group_spans(places: &[&[usize]], clauses: &[usize]) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut count = vec![0; places.len()];
    for &g in clauses {
        count[g] += 1;
    }
    let mut next = vec![0; places.len()];
    let mut queue = BinaryHeap::new();
    let mut last = 0;
    for (g, at) in places.iter().enumerate() {
        let Some(&first) = at.first() else {
            return spans;
        };
        last = last.max(first);
        queue.push(Reverse((first, g)));
    }
    while let Some(Reverse((first, g))) = queue.pop() {
        push_span(&mut spans, clauses.len(), (first, last));
        next[g] += 1;
        let Some(&p) = places[g].get(next[g]) else {
            break;
        };
        last = last.max(p);
        if count[g] > 1 {
            push_span(&mut spans, clauses.len(), (first, last));
        }
        queue.push(Reverse((p, g)));
    }
    spans
}

fn clause_spans(places: &[&[usize]], clauses: &[usize]) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let lists: Vec<&[usize]> = clauses.iter().map(|&g| places[g]).collect();
    let mut cursors = vec![0; lists.len()];
    let mut heap: Vec<(usize, usize)> = Vec::with_capacity(lists.len());
    let mut last = 0;
    for (clause, list) in lists.iter().enumerate() {
        let Some(&first) = list.first() else {
            return spans;
        };
        last = last.max(first);
        let mut at = heap.len();
        heap.push((first, clause));
        while at > 0 && first < heap[(at - 1) / 2].0 {
            heap[at] = heap[(at - 1) / 2];
            at = (at - 1) / 2;
        }
        heap[at] = (first, clause);
    }
    while let Some(&(first, clause)) = heap.first() {
        push_span(&mut spans, lists.len(), (first, last));
        cursors[clause] += 1;
        let Some(&next) = lists[clause].get(cursors[clause]) else {
            break;
        };
        last = last.max(next);
        sift_down(&mut heap, (next, clause));
    }
    spans
}

fn sift_down(heap: &mut [(usize, usize)], node: (usize, usize)) {
    let smaller = |heap: &[(usize, usize)], left: usize| {
        if left + 1 < heap.len() && heap[left + 1].0 < heap[left].0 {
            left + 1
        } else {
            left
        }
    };
    let mut at = 0;
    let mut child = smaller(heap, 1);
    while child < heap.len() && heap[child].0 < node.0 {
        heap[at] = heap[child];
        at = child;
        child = smaller(heap, 2 * at + 1);
    }
    heap[at] = node;
}

fn best_fragment(fragments: &[(usize, usize)], terms: &[(usize, &str)]) -> Option<(usize, usize)> {
    let mut best = None;
    let mut most = 0;
    let mut rest = terms;
    for &(from, to) in fragments {
        let inside = rest.partition_point(|&(at, _)| at < to);
        let mut found: Vec<&str> = rest[..inside].iter().map(|&(_, key)| key).collect();
        rest = &rest[inside..];
        found.sort_unstable();
        found.dedup();
        if found.len() > most {
            most = found.len();
            best = Some((from, to));
        }
    }
    best
}

fn fragments(
    text: &str,
    indents: &Indents,
    tokens: &[(usize, usize, usize)],
    starts: &[Option<(usize, usize)>],
) -> Vec<(usize, usize)> {
    let size = text.chars().map(char::len_utf16).sum::<usize>() + indents.added_before(text.len());
    let mut cuts = vec![0];
    let mut wait = None;
    for (i, &(_, _, units)) in tokens.iter().enumerate().skip(1) {
        let position = i - 1;
        match wait {
            Some(until) if until <= position => wait = None,
            Some(_) => continue,
            None => {}
        }
        if let Some(&Some((_, last))) = starts.get(position) {
            wait = Some(last + 1);
        }
        if units >= FRAGMENT_UNITS * cuts.len() && size - units >= FRAGMENT_UNITS / 2 {
            cuts.push(tokens[i - 1].1);
        }
    }
    cuts.push(text.len());
    cuts.windows(2).map(|w| (w[0], w[1])).collect()
}

fn lucene_tokens(text: &str, indents: &Indents) -> Vec<(usize, usize, usize)> {
    let mut tokens = Vec::new();
    let (mut at, mut units) = (0, 0);
    each_word(text, |start, word| {
        units += text[at..start].chars().map(char::len_utf16).sum::<usize>()
            + indents.added_before(start)
            - indents.added_before(at);
        let (mut piece, mut piece_units) = (start, units);
        for (i, c) in word.char_indices() {
            if units + c.len_utf16() - piece_units > TOKEN_UNITS {
                tokens.push((piece, start + i, units));
                (piece, piece_units) = (start + i, units);
            }
            units += c.len_utf16();
        }
        at = start + word.len();
        tokens.push((piece, at, units));
    });
    tokens
}

#[cfg(test)]
mod tests {
    use super::*;

    fn phrases(query: &[&str]) -> Wanted {
        Wanted::of(query.iter().map(|&q| (q, true)))
    }

    fn clauses(query: &[(&str, bool)]) -> Wanted {
        Wanted::of(query.iter().copied())
    }

    fn hits(text: &str, query: &[&str]) -> (String, Vec<(String, [usize; 2])>) {
        clause_hits(text, &phrases(query))
    }

    fn clause_hits(text: &str, wanted: &Wanted) -> (String, Vec<(String, [usize; 2])>) {
        let (fragment, hits) = matched(text, &Indents::default(), wanted).unwrap();
        (
            fragment,
            hits.into_iter().map(|h| (h.text, h.indices)).collect(),
        )
    }

    fn hit(text: &str, indices: [usize; 2]) -> (String, [usize; 2]) {
        (text.to_owned(), indices)
    }

    #[test]
    fn a_long_field_is_cut_after_the_token_that_crosses_each_200_utf16_units() {
        // Given Lucene's SimpleSpanFragmenter of 200 units, which fit every live fragment: a
        // fragment ends at the end of the token before the first token that ends at or past
        // the next multiple of 200 UTF-16 units, while at least 100 units follow that token,
        // and a character outside the Basic Multilingual Plane counts as two units but as one
        // character in the indices
        for (lead, at) in [("word", 51), ("𝐀𝐀", 31)] {
            let lead = format!("{lead} ");
            let text = format!("{}grammar {}", lead.repeat(50), "tail ".repeat(50));
            let joined = format!("{}grammar {}", lead.repeat(50), "tail ".repeat(40));

            // When the field is cut
            let (fragment, found) = hits(&text, &["grammar"]);
            let (tail, _) = hits(&joined, &["grammar"]);

            // Then the second fragment holds the match, and a last piece under 100 units
            // stays with the fragment before it
            let start = format!(" {}grammar ", lead.repeat(10));
            assert_eq!(fragment, format!("{start}{}tail", "tail ".repeat(27)));
            assert_eq!(found, [hit("grammar", [at, at + 7])]);
            assert_eq!(tail, format!("{start}{}", "tail ".repeat(40)));
        }
        assert_eq!(
            hits("the grammar fails", &["grammar"]),
            (
                "the grammar fails".to_owned(),
                vec![hit("grammar", [4, 11])]
            )
        );
        assert!(
            matched(
                "the grammar fails",
                &Indents::default(),
                &phrases(&["syntax"])
            )
            .is_none()
        );
    }

    #[test]
    fn a_fragment_ends_between_unicode_words_and_not_inside_one() {
        // Given a live body where `read:user` crossed 200 units: the fragment started before
        // it, as a Unicode word boundary keeps `read:user` one token
        let text = format!("{}read:user {}", "word ".repeat(39), "tail ".repeat(30));

        // When the field is cut
        let (fragment, found) = hits(&text, &["user"]);

        // Then the fragment starts before the whole token
        assert_eq!(fragment, format!(" read:user {}", "tail ".repeat(30)));
        assert_eq!(found, [hit("user", [6, 10])]);
    }

    #[test]
    fn the_fragment_with_the_most_distinct_search_words_wins_and_the_first_on_a_tie() {
        // Given live fragments, which held the most distinct search words, or the first such
        // fragment when two held as many
        let mut words = vec!["word"; 100];
        words[0] = "alfa";
        words[1] = "alfa";
        words[60] = "alfa";
        let tie = format!("{} ", words.join(" "));
        words[63] = "beta";
        let text = format!("{} ", words.join(" "));

        // When each field is matched for `alfa beta`
        let (second, found) = hits(&text, &["alfa", "beta"]);
        let (first, _) = hits(&tie, &["alfa", "beta"]);

        // Then the fragment with both words wins over the one with `alfa` twice
        assert_eq!(second, text[199..]);
        assert_eq!(found, [hit("alfa", [101, 105]), hit("beta", [116, 120])]);
        assert_eq!(first, tie[..199]);
    }

    #[test]
    fn a_phrase_highlights_its_words_and_one_run_of_them_is_one_match() {
        // Given live matches of issue 4161 and of other octocat/Hello-World bodies: `practice`
        // matched `practices` and `Practice`, "best practices" matched `best practices` as one
        // match, and "best practices" matched `practices` and `Best` apart, and not `Practice`
        let body = "control practices. Source: Best Practice Impact: Safe";

        // Then the words of a phrase match, one by one unless only spaces divide them
        assert_eq!(
            hits(body, &["practice"]).1,
            [hit("practices", [8, 17]), hit("Practice", [32, 40])]
        );
        assert_eq!(
            hits(body, &["best practices"]).1,
            [hit("practices", [8, 17]), hit("Best", [27, 31])]
        );
        assert_eq!(
            hits("follow best practices here", &["best practices"]).1,
            [hit("best practices", [7, 21])]
        );
    }

    #[test]
    fn search_words_inside_one_unicode_word_are_one_match() {
        // Given live title matches of octocat/Hello-World issues 155 and 4196: `can` matched
        // `Can` of "Can't download", and "can t" or `can t` matched `Can't` and `can't` whole
        let title = "Can't download";

        // Then the words found inside one Unicode word match from the first to the last
        assert_eq!(hits(title, &["can"]).1, [hit("Can", [0, 3])]);
        assert_eq!(hits(title, &["can t"]).1, [hit("Can't", [0, 5])]);
        assert_eq!(hits(title, &["can", "t"]).1, [hit("Can't", [0, 5])]);
        assert_eq!(
            hits("I can't find the lyrics", &["can t"]).1,
            [hit("can't", [2, 7])]
        );
    }

    #[test]
    fn a_joined_word_lights_whole_and_a_part_of_one_lights_alone() {
        // Given live title matches of cli/cli for token gh_token and for gh_token gh
        let lit = |title: &str, part: &str| {
            clause_hits(title, &clauses(&[(part, false), ("gh_token", false)])).1
        };

        // Then GH_TOKEN lights whole, also when its first part is a search word, and a part of
        // another word lights alone
        assert_eq!(
            lit(
                "In Codespaces, GITHUB_TOKEN seems to be used instead of GH_TOKEN",
                "token"
            ),
            [hit("TOKEN", [22, 27]), hit("GH_TOKEN", [56, 64])]
        );
        assert_eq!(
            lit("Add support for GH_TOKEN and GH_ENTERPRISE_TOKEN", "token"),
            [hit("GH_TOKEN", [16, 24]), hit("TOKEN", [43, 48])]
        );
        assert_eq!(
            lit("If `GH_TOKEN` is set `gh auth token` prints value", "token"),
            [hit("GH_TOKEN", [4, 12]), hit("token", [30, 35])]
        );
        assert_eq!(
            lit("Bump cli/go-gh v2.6.0 for tenant using GH_TOKEN", "gh"),
            [hit("gh", [12, 14]), hit("GH_TOKEN", [39, 47])]
        );
    }

    #[test]
    fn each_place_of_a_repeated_phrase_word_widens_the_span() {
        // Given Lucene's unordered SpanNearQuery, which takes one span for each phrase place,
        // also for a repeated word, and lets the spans reach their count plus the slop of 10
        let text = format!("a {}b", "x ".repeat(15));
        let phrase = format!("{}b", "a ".repeat(12));

        // Then a phrase of 12 places of `a` and one of `b` matches the two words 16 apart
        assert_eq!(
            hits(&text, &[&phrase]).1,
            [hit("a", [0, 1]), hit("b", [32, 33])]
        );
    }

    #[test]
    fn a_word_that_holds_two_phrase_words_lets_only_the_first_reach_further() {
        // Given the body of octocat/Hello-World issue 4161, where `practices` holds the words
        // `practices` and `practice` and Lucene's span queue keeps the first phrase word on top
        let text = "practices. Source: Best Practice Impact";

        // Then `practice` moves on to the next `Practice` while `practices` is still held
        assert_eq!(
            hits(text, &["practice practices"]).1,
            [hit("practices", [0, 9]), hit("Practice", [24, 32])]
        );

        // And with the words swapped, `practices` has no further place and the span ends
        assert_eq!(
            hits(text, &["practices practice"]).1,
            [hit("practices", [0, 9])]
        );
    }

    #[test]
    fn a_word_that_holds_two_phrase_words_twice_lets_the_queue_reach_the_next_stem() {
        // Given a text match fragment of cli/cli issue 4250, where each `issues` holds the words
        // `issues` and `issue` and a later `issue` holds only `issue`
        let text = " context\n\nThis is split off from https://github.com/cli/cli/issues/4081, and \
                    would also improve the experience of the\nconfiguration value proposed in \
                    https://github.com/cli/cli/issues/4249 (though this issue and that are \
                    technically\northogonal).\n";

        // Then the span queue reaches the later `issue` from the second `issues`, as the live
        // search for "issues issue" in cli/cli lit it
        assert_eq!(
            hits(text, &["issues issue"]).1,
            [
                hit("issues", [60, 66]),
                hit("issues", [177, 183]),
                hit("issue", [202, 207])
            ]
        );
    }

    #[test]
    fn phrase_words_that_share_no_word_get_the_spans_of_the_span_queue() {
        // Given bodies and phrases where each word fills at most one phrase word, so the places
        // of one phrase word that tie in Lucene's span queue can move in any order
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = |bound: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            usize::try_from(seed % bound).unwrap()
        };
        for _ in 0..5000 {
            let body: Vec<usize> = (0..=next(40)).map(|_| next(4)).collect();
            let wanted: Vec<usize> = (0..=next(8)).map(|_| next(3)).collect();
            let mut words = wanted.clone();
            words.sort_unstable();
            words.dedup();
            let clauses: Vec<usize> = wanted
                .iter()
                .map(|w| words.binary_search(w).unwrap())
                .collect();
            let places: Vec<Vec<usize>> = words
                .iter()
                .map(|w| (0..body.len()).filter(|&at| body[at] == *w).collect())
                .collect();
            let places: Vec<&[usize]> = places.iter().map(Vec::as_slice).collect();

            // Then taking the places of one word together gives the spans of the queue
            assert_eq!(
                group_spans(&places, &clauses),
                clause_spans(&places, &clauses),
                "{body:?} {wanted:?}"
            );
        }
    }

    #[test]
    fn a_cut_waits_for_the_end_of_a_phrase_that_starts_before_it() {
        // Given Lucene's SimpleSpanFragmenter, which holds back a cut until the end of a
        // phrase match whose first word is the token before the one it reads
        let text = format!(
            "{}best practices {}",
            "word ".repeat(37),
            "tail ".repeat(40)
        );

        // When the field is cut for the word, for the phrase and for a phrase that matches
        // "practices" only through its KStem form
        let (word, _) = hits(&text, &["best"]);
        let (phrase, found) = hits(&text, &["best practices"]);
        let (stemmed, stem_found) = hits(&text, &["best practice"]);

        // Then both phrases move the cut past the next token
        assert_eq!(word, text[..199]);
        assert_eq!(phrase, text[..204]);
        assert_eq!(found, [hit("best practices", [185, 199])]);
        assert_eq!(stemmed, text[..204]);
        assert_eq!(stem_found, found);

        // When the phrase matches with a word between its words
        let apart = format!(
            "{}best of practices {}",
            "word ".repeat(37),
            "tail ".repeat(40)
        );
        let (cut, apart_found) = hits(&apart, &["best practices"]);

        // Then the cut does not wait, as the token after the first phrase word is no phrase word
        assert_eq!(cut, apart[..192]);
        assert_eq!(apart_found, [hit("best", [185, 189])]);
    }

    #[test]
    fn a_later_single_term_of_a_phrase_word_lets_the_cut_through() {
        // Given Lucene's WeightedSpanTermExtractor, where a term query puts a new entry for its
        // term in place of the phrase spans before it, and a phrase adds its spans to the entry
        let text = format!(
            "{}best practices {}",
            "word ".repeat(37),
            "tail ".repeat(40)
        );
        let cut = |query: &[(&str, bool)]| clause_hits(&text, &clauses(query)).0;

        // When the phrase comes before or after a word, a quoted word or a hyphenated word that
        // holds its second word, the token that the cut reads
        let before_word = cut(&[("best practices", true), ("practices", false)]);
        let before_quoted = cut(&[("best practices", true), ("practices", true)]);
        let before_hyphen = cut(&[("best practices", true), ("practices-zzz", false)]);
        let after_word = cut(&[("practices", false), ("best practices", true)]);
        let again = cut(&[
            ("best practices", true),
            ("practices", false),
            ("best practices", true),
        ]);

        // Then only a phrase after the last such term holds the cut back, as live cli/cli 14780
        // gave a fragment that ends at none for "lines none" none, "lines none" "none" and
        // "lines none" OR none-zzzzqqq, but one that ends at gh for "lines none" and for
        // none "lines none"
        assert_eq!(before_word, text[..199]);
        assert_eq!(before_quoted, text[..199]);
        assert_eq!(before_hyphen, text[..199]);
        assert_eq!(after_word, text[..204]);
        assert_eq!(again, text[..204]);
    }

    fn body_hits(markdown: &str, query: &[&str]) -> (String, Vec<(String, [usize; 2])>) {
        let plain = plain_text(markdown);
        let (fragment, hits) = matched(&plain.text, &plain.indents, &phrases(query)).unwrap();
        (
            fragment,
            hits.into_iter().map(|h| (h.text, h.indices)).collect(),
        )
    }

    #[test]
    fn a_fragment_and_its_indices_count_the_indent_of_a_wrapped_list_item() {
        // Given the body of octocat/Hello-World issue 10771, whose live text match for
        // `in:body code` gave the end of the body, with the indent of the wrapped list line
        let body = "## Summary\nFixes the greeting in the README. The file's sole content was \
                    `Hello World!`; this adds the comma so it reads as the canonical `Hello, \
                    World!`.\n\n## Change\n```diff\n-Hello World!\n+Hello, World!\n```\n\n## \
                    Notes\n- Minimal, single-line change \u{2014} no other content touched.\n\
                    - Opened as a **draft** for human review: the original text was not \
                    misspelled, so if the missing comma was not the intended \"greeting typo,\" \
                    feel free to close.\n\n\u{1f916} Generated with [Claude \
                    Code](https://claude.com/claude-code)\n";

        // When the body is matched
        let (fragment, found) = body_hits(body, &["code"]);

        // Then the fragment and the indices are the live ones
        assert_eq!(
            fragment,
            "\n\n  - Minimal, single-line change \u{2014} no other content touched.\n  - Opened \
             as a draft for human review: the original text was not misspelled, so if the \
             missing comma was not the\n    intended greeting typo, feel free to close.\n\n\
             \u{1f916} Generated with Claude Code\n"
        );
        assert_eq!(found, [hit("Code", [249, 253])]);
    }

    #[test]
    fn a_deep_list_matches_as_its_text_with_every_indent_written_out() {
        // Given a list 30 levels deep, whose plain text indents each wrapped line by 330
        // spaces, so that every line crosses a fragment end
        let body = format!(
            "{}{}grammar best practices {}",
            "999999999. ".repeat(30),
            "word ".repeat(300),
            "tail ".repeat(300)
        );
        let plain = plain_text(&body);
        let written = plain.indents.expand(&plain.text, 0, plain.text.len());

        for query in [&["grammar"][..], &["best practices"], &["word", "tail"]] {
            // When the body is matched with its indents and as the written out text
            let indented = matched(&plain.text, &plain.indents, &phrases(query));
            let full = matched(&written, &Indents::default(), &phrases(query));

            // Then both give the same fragment and matches
            let view = |m: Option<(String, Vec<Hit>)>| {
                m.map(|(f, h)| {
                    (
                        f,
                        h.into_iter()
                            .map(|h| (h.text, h.indices))
                            .collect::<Vec<_>>(),
                    )
                })
            };
            assert_eq!(view(indented), view(full), "{query:?}");
        }
        assert!(plain.text.len() * 3 < written.len());
    }
}
