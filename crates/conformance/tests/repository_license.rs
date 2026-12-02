use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use http::{HeaderMap, HeaderValue, Method, StatusCode};
use hubdouble_testkit::{Answer, GoGithub, TestServer, fixture};
use serde_json::{Value, json};

const MIT: &str = include_str!("../../api-meta/data/licenses/mit.txt");
const APACHE: &str = include_str!("../../api-meta/data/licenses/apache-2.0.txt");
const OWN_TERMS: &str = "You may read this code. Ask before you do anything else with it.\n";
const DOCS: &str =
    "https://docs.github.com/rest/licenses/licenses#get-the-license-for-a-repository";

fn filled_mit() -> String {
    MIT.replace("[year] [fullname]", "2026 Acme")
}

async fn start() -> TestServer {
    TestServer::builder()
        .frame(hubdouble_api::register_all)
        .fixture()
        .entry(
            json!({"kind": "repository", "owner": fixture::ORG, "name": "licensed",
                   "visibility": "public",
                   "files": {"LICENSE": filled_mit(), "README.md": "# licensed\n",
                             "docs/LICENSE": APACHE},
                   "tags": [{"name": "v1.0.0", "message": "first release"}],
                   "commits": [{"branch": "own-terms", "message": "write our own terms",
                                "files": {"LICENSE": OWN_TERMS}}]}),
        )
        .entry(
            json!({"kind": "repository", "owner": fixture::ORG, "name": "dual",
                   "visibility": "public",
                   "files": {"LICENSE-MIT": filled_mit(), "LICENSE-APACHE": APACHE,
                             "PATENTS": "No patents.\n",
                             "COPYRIGHT": "Copyright (c) Acme.\n"}}),
        )
        .entry(
            json!({"kind": "repository", "owner": fixture::ORG, "name": "retagged",
                   "visibility": "public",
                   "files": {"LICENSE.md": filled_mit()},
                   "tags": [{"name": "main", "message": "a tag with the name of the branch"}],
                   "commits": [{"branch": "main", "message": "change the license",
                                "files": {"LICENSE.md": APACHE}}]}),
        )
        .entry(
            json!({"kind": "repository", "owner": fixture::ORG, "name": "secret-terms",
                   "visibility": "private",
                   "files": {"COPYING.md": filled_mit()}}),
        )
        .start()
        .await
}

fn ok(answer: &Answer, what: &str) -> Value {
    assert_eq!(answer.status, StatusCode::OK, "{what}: {:?}", answer.body);
    answer.json()
}

fn accept(media: &'static str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert("accept", HeaderValue::from_static(media));
    headers
}

fn decoded(file: &Value) -> String {
    let wrapped = file["content"].as_str().unwrap_or_default();
    assert!(!wrapped.is_empty(), "no content in {file}");
    assert!(wrapped.lines().all(|line| line.len() <= 60), "{wrapped}");
    let compact: String = wrapped.chars().filter(|c| !c.is_whitespace()).collect();
    let bytes = STANDARD
        .decode(compact)
        .unwrap_or_else(|e| panic!("the content is not base64: {e}"));
    String::from_utf8_lossy(&bytes).into_owned()
}

#[tokio::test]
async fn the_license_of_a_repository_is_its_license_file_and_the_license_it_holds() {
    // Given a public repository whose LICENSE is the MIT text with its copyright line filled in,
    // and an anonymous client
    let server = start().await;
    let client = GoGithub::new(&server);
    let base = client.base().to_owned();

    // When it reads the license of the repository, and the same file through the contents route
    let license = ok(&client.get("repos/acme/licensed/license").await, "license");
    let content = ok(
        &client.get("repos/acme/licensed/contents/LICENSE").await,
        "content",
    );

    // Then the answer is the file as the contents route gives it, as live
    // `gh api repos/cli/cli/license` was on 2026-12-01, with the license that GitHub knows
    assert_eq!(license["name"], "LICENSE");
    assert_eq!(license["path"], "LICENSE");
    assert_eq!(license["type"], "file");
    assert_eq!(license["encoding"], "base64");
    assert_eq!(license["size"], filled_mit().len());
    assert_eq!(decoded(&license), filled_mit());
    assert_eq!(
        license["url"],
        format!("{base}repos/acme/licensed/contents/LICENSE?ref=main")
    );
    for key in [
        "sha",
        "size",
        "url",
        "html_url",
        "git_url",
        "download_url",
        "content",
        "_links",
    ] {
        assert_eq!(license[key], content[key], "{key}");
    }
    assert_eq!(
        license["license"],
        json!({
            "key": "mit",
            "name": "MIT License",
            "spdx_id": "MIT",
            "url": format!("{base}licenses/mit"),
            "node_id": "MDc6TGljZW5zZTEz",
        })
    );
}

#[tokio::test]
async fn a_ref_reads_the_license_at_that_commit() {
    // Given a repository whose branch `own-terms` replaced the MIT text with its own terms
    let server = start().await;
    let client = GoGithub::new(&server);
    let base = client.base().to_owned();
    let branch = ok(
        &client.get("repos/acme/licensed/branches/own-terms").await,
        "branch",
    );
    let tip = branch["commit"]["sha"].as_str().unwrap();

    // When the license is read at the branch, at its full ref name, at its commit and at a tag
    let at_branch = ok(
        &client
            .get("repos/acme/licensed/license?ref=own-terms")
            .await,
        "branch",
    );
    let at_full = ok(
        &client
            .get("repos/acme/licensed/license?ref=refs/heads/own-terms")
            .await,
        "full ref",
    );
    let at_commit = ok(
        &client
            .get(&format!("repos/acme/licensed/license?ref={tip}"))
            .await,
        "commit",
    );
    let at_tag = ok(
        &client.get("repos/acme/licensed/license?ref=v1.0.0").await,
        "tag",
    );

    // Then the branch holds a text that is no known license, which GitHub names `other` as live
    // `gh api repos/torvalds/linux/license` did, each link carries the ref as it was written,
    // and the tag still holds MIT
    let other = json!({
        "key": "other",
        "name": "Other",
        "spdx_id": "NOASSERTION",
        "url": null,
        "node_id": "MDc6TGljZW5zZTA=",
    });
    for (answer, reference) in [
        (&at_branch, "own-terms"),
        (&at_full, "refs/heads/own-terms"),
        (&at_commit, tip),
    ] {
        assert_eq!(decoded(answer), OWN_TERMS, "{reference}");
        assert_eq!(answer["license"], other, "{reference}");
        assert_eq!(
            answer["url"],
            format!("{base}repos/acme/licensed/contents/LICENSE?ref={reference}")
        );
        assert!(
            answer["html_url"]
                .as_str()
                .unwrap()
                .ends_with(&format!("/acme/licensed/blob/{reference}/LICENSE")),
            "{}",
            answer["html_url"]
        );
    }
    assert_eq!(at_tag["license"]["key"], "mit");
    assert_eq!(decoded(&at_tag), filled_mit());
}

#[tokio::test]
async fn the_best_named_file_in_the_root_is_the_license_file() {
    // Given a repository with `COPYRIGHT`, `LICENSE-APACHE`, `LICENSE-MIT` and `PATENTS` in its
    // root, as
    // rust-lang/rust has the first two, and one with another license below the root
    let server = start().await;
    let client = GoGithub::new(&server);

    // When the license of each is read
    let dual = ok(&client.get("repos/acme/dual/license").await, "dual");
    let licensed = ok(&client.get("repos/acme/licensed/license").await, "licensed");

    // Then the first of the two equally named files is the license file, as live
    // `gh api repos/rust-lang/rust/license` answered `LICENSE-APACHE` on 2026-12-01, and a file
    // below the root does not count
    assert_eq!(dual["name"], "LICENSE-APACHE");
    assert_eq!(dual["license"]["key"], "apache-2.0");
    assert_eq!(dual["license"]["spdx_id"], "Apache-2.0");
    assert_eq!(decoded(&dual), APACHE);
    assert_eq!(licensed["path"], "LICENSE");
}

#[tokio::test]
async fn the_raw_and_html_media_types_answer_the_file_alone() {
    // Given a repository with an MIT license and an anonymous client
    let server = start().await;
    let client = GoGithub::new(&server);
    let path = "repos/acme/licensed/license";

    // When the license is read as raw text and as HTML
    let raw = client
        .call_headers(Method::GET, path, accept("application/vnd.github.raw+json"))
        .await;
    let html = client
        .call_headers(
            Method::GET,
            path,
            accept("application/vnd.github.html+json"),
        )
        .await;

    // Then the raw form is the file, and the HTML form is the text in the frame of a file that
    // is not Markdown, as live `gh api repos/cli/cli/license` answered each on 2026-12-01
    assert_eq!(raw.status, StatusCode::OK);
    assert_eq!(
        raw.header("content-type"),
        "application/vnd.github.raw+json; charset=utf-8"
    );
    assert_eq!(raw.body, filled_mit().as_bytes());
    assert_eq!(html.status, StatusCode::OK);
    assert_eq!(
        html.header("content-type"),
        "application/vnd.github.html+json; charset=utf-8"
    );
    let page = String::from_utf8(html.body.to_vec()).unwrap();
    assert!(
        page.starts_with(
            "<div id=\"readme\" class=\"\" data-path=\"LICENSE\"><div class=\"plain\"><pre style=\"white-space: pre-wrap\">MIT License\n\nCopyright (c) 2026 Acme\n"
        ),
        "{page}"
    );
    assert!(page.contains("(the \"Software\"), to deal"), "{page}");
    assert!(page.ends_with("SOFTWARE.\n</pre></div></div>"), "{page}");
}

#[tokio::test]
async fn a_markdown_license_file_is_rendered_as_a_document() {
    // Given a repository whose license file at its first commit is `LICENSE.md` with the MIT
    // text
    let server = start().await;
    let client = GoGithub::new(&server);

    // When the license is read as HTML
    let html = client
        .call_headers(
            Method::GET,
            "repos/acme/retagged/license?ref=refs/tags/main",
            accept("application/vnd.github.html+json"),
        )
        .await;

    // Then the file is rendered as Markdown inside the frame of a document, with paragraphs
    // marked `dir="auto"` and soft line breaks, as live
    // `gh api repos/github/choosealicense.com/license` answered its `LICENSE.md` on 2026-12-01
    assert_eq!(html.status, StatusCode::OK);
    let page = String::from_utf8_lossy(&html.body).into_owned();
    assert!(
        page.starts_with(
            "<div id=\"readme\" class=\"md\" data-path=\"LICENSE.md\"><article class=\"markdown-body entry-content container-lg\" itemprop=\"text\"><p dir=\"auto\">MIT License</p>\n<p dir=\"auto\">Copyright (c) 2026 Acme</p>\n<p dir=\"auto\">Permission is hereby granted, free of charge, to any person obtaining a copy\nof this software"
        ),
        "{page}"
    );
    assert!(page.ends_with("SOFTWARE.</p>\n</article></div>"), "{page}");
}

#[tokio::test]
async fn the_default_branch_is_read_also_beside_a_tag_of_its_name() {
    // Given a repository with a tag `main` on its first commit, whose branch `main` has since
    // changed the license from MIT to Apache 2.0
    let server = start().await;
    let client = GoGithub::new(&server);

    // When the license is read without a ref, and at the tag by its full name
    let default = ok(&client.get("repos/acme/retagged/license").await, "default");
    let tagged = ok(
        &client
            .get("repos/acme/retagged/license?ref=refs/tags/main")
            .await,
        "tag",
    );

    // Then the default is the license of the branch, as GitHub reads the default branch, and
    // the tag still holds the first one
    assert_eq!(default["license"]["key"], "apache-2.0");
    assert!(
        default["url"]
            .as_str()
            .is_some_and(|url| url.ends_with("/contents/LICENSE.md?ref=main")),
        "{}",
        default["url"]
    );
    assert_eq!(tagged["license"]["key"], "mit");
}

#[tokio::test]
async fn a_license_file_of_more_than_a_mebibyte_has_no_text_in_json_or_html() {
    // Given a repository whose license file is larger than 1 MiB
    let server = TestServer::builder()
        .frame(hubdouble_api::register_all)
        .fixture()
        .entry(
            json!({"kind": "repository", "owner": fixture::ORG, "name": "long-terms",
                   "visibility": "public",
                   "files": {"LICENSE": "<&>\n".repeat(300_000)}}),
        )
        .start()
        .await;
    let client = GoGithub::new(&server);
    let path = "repos/acme/long-terms/license";

    // When the license is read as JSON, as HTML and raw
    let file = ok(&client.get(path).await, "json");
    let page = client
        .call_headers(
            Method::GET,
            path,
            accept("application/vnd.github.html+json"),
        )
        .await;
    let raw = client
        .call_headers(Method::GET, path, accept("application/vnd.github.raw+json"))
        .await;

    // Then the JSON form has no content, as the contents route has none for such a file, the
    // HTML form is the frame without the text, and the raw form is the whole file
    assert_eq!(file["size"], 1_200_000);
    assert_eq!(file["encoding"], "none");
    assert_eq!(file["content"], "");
    assert_eq!(file["license"]["key"], "other");
    assert_eq!(page.status, StatusCode::OK);
    assert_eq!(
        String::from_utf8_lossy(&page.body),
        "<div id=\"readme\" class=\"\" data-path=\"LICENSE\"><div class=\"plain\"><pre style=\"white-space: pre-wrap\"></pre></div></div>"
    );
    assert_eq!(raw.body.len(), 1_200_000);
}

#[tokio::test]
async fn the_links_escape_the_name_of_the_license_file() {
    // Given a repository whose license file has a `#` and a space in its name
    let server = TestServer::builder()
        .frame(hubdouble_api::register_all)
        .fixture()
        .entry(
            json!({"kind": "repository", "owner": fixture::ORG, "name": "odd-name",
                   "visibility": "public",
                   "files": {"LICENSE-MIT #2026.txt": filled_mit()}}),
        )
        .start()
        .await;
    let client = GoGithub::new(&server);
    let base = client.base().to_owned();

    // When its license is read
    let license = ok(&client.get("repos/acme/odd-name/license").await, "license");

    // Then the name is as it is, and each link has it as one escaped path segment, so that
    // the `#` starts no fragment and the `ref` stays in the query
    assert_eq!(license["name"], "LICENSE-MIT #2026.txt");
    assert_eq!(license["path"], "LICENSE-MIT #2026.txt");
    assert_eq!(license["license"]["key"], "mit");
    assert_eq!(
        license["url"],
        format!("{base}repos/acme/odd-name/contents/LICENSE-MIT%20%232026.txt?ref=main")
    );
    for key in ["html_url", "download_url"] {
        let link = license[key].as_str().unwrap_or_default();
        assert!(link.ends_with("/main/LICENSE-MIT%20%232026.txt"), "{link}");
    }
    assert_eq!(license["_links"]["self"], license["url"]);
}

#[tokio::test]
async fn a_markdown_license_file_has_the_markup_of_a_repository_page() {
    // Given a repository whose `LICENSE.md` has a heading, a table and a list
    let server = TestServer::builder()
        .frame(hubdouble_api::register_all)
        .fixture()
        .entry(
            json!({"kind": "repository", "owner": fixture::ORG, "name": "documented",
                   "visibility": "public",
                   "files": {"LICENSE.md":
                       "## Linked code\n\n| Library | License |\n|---|---|\n| `a` | MIT |\n\n- `b` is ours\n"}}),
        )
        .start()
        .await;
    let client = GoGithub::new(&server);

    // When its license is read as HTML, at its branch and at the first 8 digits of its commit
    let branch = ok(
        &client.get("repos/acme/documented/branches/main").await,
        "branch",
    );
    let short = &branch["commit"]["sha"].as_str().unwrap_or_default()[..8];
    let path = "repos/acme/documented/license";
    let html = client
        .call_headers(
            Method::GET,
            path,
            accept("application/vnd.github.html+json"),
        )
        .await;
    let at_commit = ok(
        &client.get(&format!("{path}?ref={short}")).await,
        "short SHA",
    );
    let upper = short.to_ascii_uppercase();
    let at_upper = ok(
        &client.get(&format!("{path}?ref={upper}")).await,
        "upper SHA",
    );

    // Then the heading and its frame are `dir="auto"` with the link icon, the table is in
    // GitHub's frame and the list item has no line of its own, as live
    // `gh api repos/oven-sh/bun/license` answered its `LICENSE.md` on 2026-12-01; and the short
    // SHA, in lower or upper case, reads the same file with the SHA in its links, as live
    // `repos/cli/cli/license?ref=ca8061f0` and `?ref=CA8061F0` did
    let page = String::from_utf8_lossy(&html.body).into_owned();
    assert!(
        page.contains(
            "<div class=\"markdown-heading\" dir=\"auto\"><h2 class=\"heading-element\" dir=\"auto\">Linked code</h2><a id=\"user-content-linked-code\" class=\"anchor\" aria-label=\"Permalink: Linked code\" href=\"#linked-code\"><svg data-component=\"Octicon\" class=\"octicon octicon-link\" viewBox=\"0 0 16 16\" version=\"1.1\" width=\"16\" height=\"16\" aria-hidden=\"true\"><path d=\"m7.775 3.275"
        ),
        "{page}"
    );
    assert!(
        page.contains(
            "</svg></a></div>\n<markdown-accessiblity-table><table>\n<thead>\n<tr>\n<th>Library</th>\n<th>License</th>\n</tr>\n</thead>\n<tbody>\n<tr>\n<td><code>a</code></td>\n<td>MIT</td>\n</tr>\n</tbody>\n</table></markdown-accessiblity-table>\n<ul dir=\"auto\">\n<li><code>b</code> is ours</li>\n</ul>\n</article></div>"
        ),
        "{page}"
    );
    assert_eq!(at_commit["name"], "LICENSE.md");
    assert_eq!(at_upper["sha"], at_commit["sha"]);
    assert!(
        at_upper["url"]
            .as_str()
            .is_some_and(|url| url.ends_with(&format!("?ref={upper}"))),
        "{}",
        at_upper["url"]
    );
    assert!(
        at_commit["url"]
            .as_str()
            .is_some_and(|url| url.ends_with(&format!("/contents/LICENSE.md?ref={short}"))),
        "{}",
        at_commit["url"]
    );
}

#[tokio::test]
async fn a_lesser_gpl_file_beside_the_gpl_names_the_lesser_license() {
    // Given a repository with the GPL 3.0 text as `COPYING` and the LGPL 3.0 text as
    // `COPYING.LESSER`, GNU's layout for an LGPL project, and one with the GPL alone
    let gpl = include_str!("../../api-meta/data/licenses/gpl-3.0.txt");
    let lgpl = include_str!("../../api-meta/data/licenses/lgpl-3.0.txt");
    let server = TestServer::builder()
        .frame(hubdouble_api::register_all)
        .fixture()
        .entry(
            json!({"kind": "repository", "owner": fixture::ORG, "name": "lesser",
                   "visibility": "public",
                   "files": {"COPYING": gpl, "COPYING.LESSER": lgpl}}),
        )
        .entry(
            json!({"kind": "repository", "owner": fixture::ORG, "name": "general",
                   "visibility": "public", "files": {"COPYING": gpl}}),
        )
        .start()
        .await;
    let client = GoGithub::new(&server);

    // When the license of each is read
    let lesser = ok(&client.get("repos/acme/lesser/license").await, "lesser");
    let general = ok(&client.get("repos/acme/general/license").await, "general");

    // Then the first answers the `COPYING` file with the LGPL as its license, as live
    // `gh api repos/PyGithub/PyGithub/license` did on 2026-12-01, and the second the GPL
    assert_eq!(lesser["name"], "COPYING");
    assert_eq!(decoded(&lesser), gpl);
    assert_eq!(lesser["license"]["key"], "lgpl-3.0");
    assert_eq!(lesser["license"]["spdx_id"], "LGPL-3.0");
    assert_eq!(general["license"]["key"], "gpl-3.0");
}

#[tokio::test]
async fn the_license_answer_carries_the_time_of_its_commit() {
    // Given a repository whose seeded commit has the fixed seed time
    let server = start().await;
    let client = GoGithub::new(&server);

    // When its license is read
    let answer = client.get("repos/acme/licensed/license").await;

    // Then `Last-Modified` is the time of the commit, as live `gh api -i
    // 'repos/cli/cli/license?ref=v2.0.0'` carried the day of that release
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(
        answer.header("last-modified"),
        "Thu, 01 Jan 2026 00:00:00 GMT"
    );
}

#[tokio::test]
async fn a_repository_without_a_license_file_and_a_missing_ref_are_not_found() {
    // Given a repository without a license file, one with a license, and an anonymous client
    let server = start().await;
    let client = GoGithub::new(&server);

    // When the license is read where none is, at an unknown ref, at an empty ref and in a
    // repository that does not exist
    let answers = [
        client.get("repos/acme/public/license").await,
        client.get("repos/acme/licensed/license?ref=nope").await,
        client.get("repos/acme/licensed/license?ref=").await,
        client.get("repos/acme/nope/license").await,
    ];

    // Then each is GitHub's 404, as live reads of octocat/Hello-World, of
    // `repos/cli/cli/license?ref=nope-nope` and of `repos/cli/cli/license?ref=` were
    for answer in &answers[..3] {
        assert_eq!(answer.status, StatusCode::NOT_FOUND);
        assert_eq!(answer.json()["documentation_url"], DOCS);
    }
    assert_eq!(answers[3].status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_license_of_a_private_repository_is_hidden_from_those_who_cannot_see_it() {
    // Given a private repository whose license file is `COPYING.md`, a member of its
    // organization and an outsider
    let server = start().await;
    let anonymous = GoGithub::new(&server);
    let member = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let outsider = GoGithub::new(&server).with_token(fixture::CAROL_TOKEN);

    // When each reads its license
    let seen = ok(
        &member.get("repos/acme/secret-terms/license").await,
        "member",
    );
    let hidden = [
        anonymous.get("repos/acme/secret-terms/license").await,
        outsider.get("repos/acme/secret-terms/license").await,
    ];

    // Then the member reads the file and its license, and the others get a 404
    assert_eq!(seen["name"], "COPYING.md");
    assert_eq!(seen["license"]["key"], "mit");
    for answer in hidden {
        assert_eq!(answer.status, StatusCode::NOT_FOUND);
    }
}
