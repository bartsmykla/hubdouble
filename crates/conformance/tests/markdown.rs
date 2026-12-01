use std::collections::BTreeMap;

use http::{HeaderMap, HeaderValue, Method, StatusCode};
use hubdouble_model::{Clock, Token, TokenKind};
use hubdouble_store::Tokens;
use hubdouble_testkit::{Answer, GoGithub, TestServer, fixture};
use serde_json::{Value, json};

const RENDER_DOCS: &str =
    "https://docs.github.com/rest/markdown/markdown#render-a-markdown-document";
const RAW_DOCS: &str =
    "https://docs.github.com/rest/markdown/markdown#render-a-markdown-document-in-raw-mode";
const OLD_DOCS: &str = "https://docs.github.com/v3/markdown/";
const KIB: usize = 1024;
const OUTSIDER_TOKEN: &str = "ghp_da4e00000000000000000000000000000000";

async fn start() -> TestServer {
    TestServer::builder()
        .frame(hubdouble_api::register_all)
        .fixture()
        .start()
        .await
}

fn html(answer: &Answer, what: &str) -> String {
    assert_eq!(answer.status, StatusCode::OK, "{what}: {:?}", answer.body);
    assert_eq!(answer.header("content-type"), "text/html;charset=utf-8");
    String::from_utf8_lossy(&answer.body).into_owned()
}

fn content_type(media: &'static str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert("content-type", HeaderValue::from_static(media));
    headers
}

async fn raw(client: &GoGithub, media: &'static str, text: &str) -> Answer {
    client
        .call_json_headers(
            Method::POST,
            "markdown/raw",
            text.as_bytes().to_vec(),
            content_type(media),
        )
        .await
}

fn refused(answer: &Answer, status: StatusCode, docs: &str) {
    assert_eq!(answer.status, status, "{:?}", answer.body);
    assert_eq!(answer.json()["documentation_url"], docs);
}

#[tokio::test]
async fn a_document_renders_as_a_file_by_default_and_as_a_comment_in_gfm_mode() {
    // Given an anonymous client, as live `curl -X POST https://api.github.com/markdown` was
    // answered without credentials
    let server = start().await;
    let client = GoGithub::new(&server);
    let text = "# Title\n\nline one\nline two with `code`\n\n- [ ] todo";

    // When the text is rendered without a mode, in each mode and with a null mode
    let default = client.post("markdown", &json!({"text": text})).await;
    let markdown = client
        .post("markdown", &json!({"text": text, "mode": "markdown"}))
        .await;
    let null = client
        .post("markdown", &json!({"text": text, "mode": null, "other": 1}))
        .await;
    let gfm = client
        .post("markdown", &json!({"text": text, "mode": "gfm"}))
        .await;

    // Then the default is the form of a file, with an anchor on the heading, a soft line break
    // and no task list, and gfm mode is the form of a comment, as live GitHub answered both
    let file = "<div class=\"markdown-heading\"><h1 class=\"heading-element\">Title</h1><a id=\"user-content-title\" class=\"anchor\" aria-label=\"Permalink: Title\" href=\"#title\"><span aria-hidden=\"true\" class=\"octicon octicon-link\"></span></a></div>\n<p>line one\nline two with <code>code</code></p>\n<ul>\n<li>[ ] todo</li>\n</ul>\n";
    assert_eq!(html(&default, "default"), file);
    assert_eq!(html(&markdown, "markdown"), file);
    assert_eq!(html(&null, "null mode"), file);
    assert_eq!(
        html(&gfm, "gfm"),
        "<h1>Title</h1>\n<p>line one<br>\nline two with <code class=\"notranslate\">code</code></p>\n<ul class=\"contains-task-list\">\n<li class=\"task-list-item\"><input type=\"checkbox\" id=\"\" disabled=\"\" class=\"task-list-item-checkbox\" aria-label=\"Incomplete task\"> todo</li>\n</ul>"
    );
}

#[tokio::test]
async fn the_context_of_a_repository_links_its_issues_and_marks_the_direction() {
    // Given the public repository with an issue and a pull request, a user and an organization
    let server = start().await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let issue = alice
        .post("repos/acme/public/issues", &json!({"title": "A question"}))
        .await;
    assert_eq!(issue.status, StatusCode::CREATED, "{:?}", issue.body);
    let issue = issue.json();
    let (number, id) = (
        issue["number"].as_i64().unwrap(),
        issue["id"].as_i64().unwrap(),
    );
    let client = GoGithub::new(&server);
    let web = server.base.clone();
    let text = format!("see #{number}, acme/public#{number}, #999, @alice, @acme and @nobody-here");

    // When the text is rendered in gfm mode with the repository as context, without a context,
    // with a context that does not exist, and in the default mode with the context
    let with = |body: Value| {
        let client = client.clone();
        async move { client.post("markdown", &body).await }
    };
    let in_context = with(json!({"text": text, "mode": "gfm", "context": "acme/public"})).await;
    let other_case = with(json!({"text": text, "mode": "gfm", "context": "ACME/Public"})).await;
    let no_context = with(json!({"text": text, "mode": "gfm"})).await;
    let unknown = with(json!({"text": text, "mode": "gfm", "context": "acme/nope"})).await;
    let malformed = with(json!({"text": text, "mode": "gfm", "context": "acme"})).await;
    let not_text = with(json!({"text": text, "mode": "gfm", "context": 5})).await;
    let default = with(json!({"text": text, "mode": "markdown", "context": "acme/public"})).await;

    // Then the context links the bare number and shortens the full reference, marks the
    // paragraph `dir="auto"`, and leaves the unknown issue and user as text; without a context
    // that the caller can read only the accounts and the full reference are links; the default
    // mode links nothing. Live `cli/cli` answered each of these forms on 2026-12-01.
    let link = |shown: &str| {
        format!(
            "<a class=\"issue-link js-issue-link\" data-error-text=\"Failed to load title\" data-id=\"{id}\" data-permission-text=\"Title is private\" data-url=\"{web}/acme/public/issues/{number}\" data-hovercard-type=\"issue\" data-hovercard-url=\"/acme/public/issues/{number}/hovercard\" href=\"{web}/acme/public/issues/{number}\">{shown}</a>"
        )
    };
    let alice_link = format!(
        "<a class=\"user-mention notranslate\" data-hovercard-type=\"user\" data-hovercard-url=\"/users/alice/hovercard\" data-octo-click=\"hovercard-link-click\" data-octo-dimensions=\"link_type:self\" href=\"{web}/alice\">@alice</a>"
    );
    let acme_link = format!(
        "<a class=\"user-mention notranslate\" data-hovercard-type=\"organization\" data-hovercard-url=\"/orgs/acme/hovercard\" data-octo-click=\"hovercard-link-click\" data-octo-dimensions=\"link_type:self\" href=\"{web}/acme\">@acme</a>"
    );
    let short = link(&format!("#{number}"));
    let full = link(&format!("acme/public#{number}"));
    let linked = format!(
        "<p dir=\"auto\">see {short}, {short}, #999, {alice_link}, {acme_link} and @nobody-here</p>"
    );
    let unlinked =
        format!("<p>see #{number}, {full}, #999, {alice_link}, {acme_link} and @nobody-here</p>");
    assert_eq!(html(&in_context, "context"), linked);
    assert_eq!(html(&other_case, "context in another case"), linked);
    for (answer, what) in [
        (&no_context, "no context"),
        (&unknown, "unknown context"),
        (&malformed, "context without a slash"),
        (&not_text, "context that is a number"),
    ] {
        assert_eq!(html(answer, what), unlinked, "{what}");
    }
    assert_eq!(html(&default, "default mode"), format!("<p>{text}</p>\n"));
}

#[tokio::test]
async fn a_private_repository_is_a_context_only_for_those_who_can_read_it() {
    // Given an issue in the private repository, a member of its organization and a signed-in
    // user who is no member and no collaborator
    let server = TestServer::builder()
        .frame(hubdouble_api::register_all)
        .fixture()
        .entry(json!({"kind": "user", "login": "dave", "tokens": [{"token": OUTSIDER_TOKEN}]}))
        .start()
        .await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let issue = alice
        .post("repos/acme/private/issues", &json!({"title": "Secret"}))
        .await;
    assert_eq!(issue.status, StatusCode::CREATED, "{:?}", issue.body);
    let number = issue.json()["number"].as_i64().unwrap();
    let body = json!({"text": format!("#{number} and acme/private#{number}"),
                      "mode": "gfm", "context": "acme/private"});

    // When the member, an anonymous caller and a user without access render a reference to it
    let seen = alice.post("markdown", &body).await;
    let anonymous = GoGithub::new(&server).post("markdown", &body).await;
    let outsider = GoGithub::new(&server)
        .with_token(OUTSIDER_TOKEN)
        .post("markdown", &body)
        .await;

    // Then only the member gets links, and the others get the text, as live GitHub answers a
    // context that the caller cannot see as it answers one that does not exist
    assert!(html(&seen, "member").contains("class=\"issue-link js-issue-link\""));
    assert_eq!(
        html(&anonymous, "anonymous"),
        format!("<p>#{number} and acme/private#{number}</p>")
    );
    assert_eq!(
        html(&outsider, "outsider"),
        format!("<p>#{number} and acme/private#{number}</p>")
    );
}

fn installation_token(server: &TestServer, token: &str, app_id: i64, installation_id: i64) {
    let now = server.clock.now();
    server
        .server
        .services()
        .store
        .update(|tx| {
            let id = tx.next_id();
            tx.table_mut::<Tokens>().insert(Token {
                id,
                token: token.to_owned(),
                kind: TokenKind::Installation,
                app_id: Some(app_id),
                installation_id: Some(installation_id),
                user_id: None,
                repo_ids: None,
                permissions: BTreeMap::new(),
                scopes: Vec::new(),
                expires_at: None,
                revoked: false,
                owner_seeded: false,
                created_at: now,
            })?;
            Ok(())
        })
        .unwrap_or_else(|e| panic!("add the token {token}: {e:?}"));
}

#[tokio::test]
async fn an_installation_that_reads_contents_but_no_issues_gets_no_issue_links() {
    // Given an issue in the private repository, an installation with only `contents` read on
    // it, and one that also reads issues
    let mut builder = TestServer::builder()
        .frame(hubdouble_api::register_all)
        .fixture();
    for (app, installation, slug, permissions) in [
        (
            4011,
            5011,
            "contents-only",
            json!({"contents": "read", "metadata": "read"}),
        ),
        (
            4012,
            5012,
            "contents-and-issues",
            json!({"contents": "read", "issues": "read", "metadata": "read"}),
        ),
    ] {
        builder = builder
            .entry(
                json!({"kind": "app", "id": app, "slug": slug, "owner": fixture::ORG,
                          "public_key": fixture::APP_PUBLIC_KEY,
                          "permissions": permissions, "events": []}),
            )
            .entry(
                json!({"kind": "installation", "id": installation, "app": slug,
                          "account": fixture::ORG, "repository_selection": "all",
                          "permissions": permissions}),
            );
    }
    let server = builder.start().await;
    installation_token(&server, "ghs_contents_only", 4011, 5011);
    installation_token(&server, "ghs_contents_and_issues", 4012, 5012);
    let issue = GoGithub::new(&server)
        .with_token(fixture::ALICE_TOKEN)
        .post("repos/acme/private/issues", &json!({"title": "Secret"}))
        .await;
    assert_eq!(issue.status, StatusCode::CREATED, "{:?}", issue.body);
    let number = issue.json()["number"].as_i64().unwrap_or_default();
    let body = json!({"text": format!("#{number} and acme/private#{number}"),
                      "mode": "gfm", "context": "acme/private"});

    // When each installation renders a reference to the issue with the repository as context
    let without = GoGithub::new(&server)
        .with_token("ghs_contents_only")
        .post("markdown", &body)
        .await;
    let with = GoGithub::new(&server)
        .with_token("ghs_contents_and_issues")
        .post("markdown", &body)
        .await;

    // Then the first has the context, which needs `contents` read as GitHub documents, but no
    // link and no id of an issue that it may not read, and the second has both links
    assert_eq!(
        html(&without, "contents only"),
        format!("<p dir=\"auto\">#{number} and acme/private#{number}</p>")
    );
    assert_eq!(
        html(&with, "contents and issues")
            .matches("class=\"issue-link js-issue-link\"")
            .count(),
        2
    );
}

#[tokio::test]
async fn mentions_and_references_past_their_bounds_stay_text() {
    // Given an issue of the public repository, a text that refers to it 600 times, and one
    // that mentions a user 10 010 times
    let server = start().await;
    let issue = GoGithub::new(&server)
        .with_token(fixture::ALICE_TOKEN)
        .post("repos/acme/public/issues", &json!({"title": "A question"}))
        .await;
    assert_eq!(issue.status, StatusCode::CREATED, "{:?}", issue.body);
    let number = issue.json()["number"].as_i64().unwrap_or_default();
    let client = GoGithub::new(&server);

    // When each is rendered in gfm mode
    let references = client
        .post(
            "markdown",
            &json!({"text": format!("#{number} ").repeat(600), "mode": "gfm",
                    "context": "acme/public"}),
        )
        .await;
    let mentions = client
        .post(
            "markdown",
            &json!({"text": "@alice ".repeat(10_010), "mode": "gfm"}),
        )
        .await;

    // Then the first 500 references are links, as live `POST /markdown` linked 500 of 600,
    // 1 200, 3 000 and 6 000 references to `cli/cli` issue 1 on 2026-12-01, and the first
    // 10 000 mentions, the bound that `docs/fidelity.md` records
    assert_eq!(
        html(&references, "references")
            .matches("class=\"issue-link js-issue-link\"")
            .count(),
        500
    );
    assert_eq!(
        html(&mentions, "mentions")
            .matches("class=\"user-mention")
            .count(),
        10_000
    );
}

#[tokio::test]
async fn a_request_without_a_text_or_with_an_unknown_mode_is_refused() {
    // Given an anonymous client
    let server = start().await;
    let client = GoGithub::new(&server);
    let post = |body: Value| {
        let client = client.clone();
        async move { client.post("markdown", &body).await }
    };

    // When it sends bodies that live GitHub refused on 2026-12-01
    let no_text = post(json!({})).await;
    let null_text = post(json!({"text": null})).await;
    let number_text = post(json!({"text": 5})).await;
    let bad_mode = post(json!({"text": "a", "mode": "nope"})).await;
    let upper_mode = post(json!({"text": "a", "mode": "GFM"})).await;
    let number_mode = post(json!({"text": "a", "mode": 1})).await;
    let array = post(json!(["a"])).await;
    let empty = client
        .call_bytes(Method::POST, "markdown", Vec::new())
        .await;
    let not_json = client
        .call_bytes(Method::POST, "markdown", b"hello".to_vec())
        .await;

    // Then a missing or wrong text is 422, an unknown mode 400 with the older documentation
    // link, and a body that is no JSON object 400
    for answer in [&no_text, &null_text, &number_text] {
        refused(answer, StatusCode::UNPROCESSABLE_ENTITY, RENDER_DOCS);
    }
    for answer in [&bad_mode, &upper_mode, &number_mode] {
        refused(answer, StatusCode::BAD_REQUEST, OLD_DOCS);
    }
    for answer in [&array, &empty, &not_json] {
        refused(answer, StatusCode::BAD_REQUEST, RENDER_DOCS);
    }
}

#[tokio::test]
async fn a_text_of_more_than_400_kib_is_too_large() {
    // Given an anonymous client, and the sizes that live GitHub took and refused on 2026-12-01:
    // a text of 409 600 characters rendered and one more did not, a text of 204 801 two-byte
    // characters rendered, and a body of 410 625 bytes with a short text did not
    let server = start().await;
    let client = GoGithub::new(&server);
    let padded = |bytes: usize| {
        let frame = json!({"text": "a", "pad": ""}).to_string().len() + 1;
        json!({"text": "a", "pad": "b".repeat(bytes - frame)})
    };

    // When each is sent
    let at_limit = client
        .post("markdown", &json!({"text": "a".repeat(400 * KIB)}))
        .await;
    let over_limit = client
        .post("markdown", &json!({"text": "a".repeat(400 * KIB + 1)}))
        .await;
    let wide = client
        .post("markdown", &json!({"text": "é".repeat(200 * KIB + 1)}))
        .await;
    let body_at_limit = client.post("markdown", &padded(401 * KIB)).await;
    let body_over_limit = client.post("markdown", &padded(401 * KIB + 1)).await;
    let raw_at_limit = raw(&client, "text/plain", &"a".repeat(400 * KIB)).await;
    let raw_over_limit = raw(&client, "text/plain", &"a".repeat(400 * KIB + 1)).await;

    // Then the limit counts the characters of the text and the bytes of the body, and a
    // refusal is GitHub's 403 with a `too_large` error on the Markdown data
    for (answer, what) in [
        (&at_limit, "400 KiB of text"),
        (&wide, "200 KiB of two-byte characters"),
        (&body_at_limit, "a body of 401 KiB"),
        (&raw_at_limit, "400 KiB of raw text"),
    ] {
        assert_eq!(answer.status, StatusCode::OK, "{what}");
    }
    for (answer, what) in [
        (&over_limit, "a text over the limit"),
        (&body_over_limit, "a body over the limit"),
        (&raw_over_limit, "a raw text over the limit"),
    ] {
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{what}");
        let body = answer.json();
        assert_eq!(body["documentation_url"], OLD_DOCS, "{what}");
        assert_eq!(
            body["errors"],
            json!([{"resource": "Markdown", "field": "data", "code": "too_large"}]),
            "{what}"
        );
    }
}

#[tokio::test]
async fn raw_mode_renders_a_plain_text_body_as_a_file() {
    // Given an anonymous client
    let server = start().await;
    let client = GoGithub::new(&server);
    let text = "**a**\nb #1 @alice - [ ] t";

    // When it sends the text as each media type that live GitHub rendered on 2026-12-01, and
    // an empty body
    let plain = raw(&client, "text/plain", text).await;
    let markdown = raw(&client, "text/x-markdown", text).await;
    let charset = raw(&client, "text/plain; charset=utf-8", text).await;
    let upper = raw(&client, "TEXT/PLAIN", text).await;
    let empty = raw(&client, "text/plain", "").await;

    // Then each is the default mode: no line break, no mention, no reference and no task
    let file = "<p><strong>a</strong>\nb #1 @alice - [ ] t</p>\n";
    for (answer, what) in [
        (&plain, "text/plain"),
        (&markdown, "text/x-markdown"),
        (&charset, "with a charset"),
        (&upper, "in upper case"),
    ] {
        assert_eq!(html(answer, what), file, "{what}");
    }
    assert_eq!(html(&empty, "empty"), "");
}

#[tokio::test]
async fn raw_mode_refuses_a_body_that_is_not_plain_text() {
    // Given an anonymous client
    let server = start().await;
    let client = GoGithub::new(&server);

    // When it sends the text as each media type that live GitHub refused on 2026-12-01
    let mut answers = Vec::new();
    for media in [
        "application/json",
        "text/html",
        "application/octet-stream",
        "application/x-www-form-urlencoded",
    ] {
        answers.push((media, raw(&client, media, "**a**").await));
    }

    // Then each is GitHub's 415
    for (media, answer) in &answers {
        assert_eq!(answer.status, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{media}");
        assert_eq!(answer.json()["documentation_url"], RAW_DOCS);
    }
}
