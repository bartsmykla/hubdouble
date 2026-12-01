use std::collections::BTreeMap;

use hubdouble_model::{Timestamp, Token, TokenKind};
use hubdouble_store::Tokens;
use hubdouble_testkit::{GoGithub, TestServer, fixture};
use serde_json::{Value, json};

const INSTALLATION_TOKEN: &str = "ghs_fixture_installation_for_feeds";

fn atom(href: &str) -> Value {
    json!({"href": href, "type": "application/atom+xml"})
}

async fn start() -> TestServer {
    TestServer::builder()
        .frame(hubdouble_api::register_all)
        .fixture()
        .start()
        .await
}

#[tokio::test]
async fn the_feeds_are_public_and_name_the_feed_of_the_signed_in_user() {
    // Given an anonymous caller and bob
    let server = start().await;
    let bob = GoGithub::new(&server).with_token(fixture::BOB_TOKEN);
    let web = server.server.services().config.web_url.clone();

    // When each reads the feeds
    let anonymous = GoGithub::new(&server).get("feeds").await;
    let his = bob.get("feeds").await;

    // Then the anonymous answer has the public feeds, as live GitHub answers
    assert_eq!(anonymous.status.as_u16(), 200, "{:?}", anonymous.body);
    let discussions = format!("{web}/{{user}}/{{repo}}/discussions");
    let category = format!("{discussions}/categories/{{category}}");
    let public = json!({
        "timeline_url": format!("{web}/timeline"),
        "user_url": format!("{web}/{{user}}"),
        "repository_discussions_url": discussions,
        "repository_discussions_category_url": category,
        "security_advisories_url": format!("{web}/security-advisories"),
        "_links": {
            "timeline": atom(&format!("{web}/timeline")),
            "user": atom(&format!("{web}/{{user}}")),
            "repository_discussions": atom(&discussions),
            "repository_discussions_category": atom(&category),
            "security_advisories": atom(&format!("{web}/security-advisories")),
        }
    });
    assert_eq!(anonymous.json(), public);

    // And bob's answer adds only his public feed
    assert_eq!(his.status.as_u16(), 200, "{:?}", his.body);
    let mut expected = public;
    expected["current_user_public_url"] = json!(format!("{web}/bob"));
    expected["_links"]["current_user_public"] = atom(&format!("{web}/bob"));
    assert_eq!(his.json(), expected);

    // And a classic token gets the empty list of accepted scopes, as live GitHub sends
    assert_eq!(
        his.headers
            .get("x-accepted-oauth-scopes")
            .map(http::HeaderValue::as_bytes),
        Some(&b""[..])
    );
}

#[tokio::test]
async fn an_installation_reads_the_public_feeds_without_a_user_feed() {
    // Given an installation token of the fixture App
    let server = start().await;
    server
        .server
        .services()
        .store
        .update(|tx| {
            let id = tx.next_id();
            tx.table_mut::<Tokens>().insert(Token {
                id,
                token: INSTALLATION_TOKEN.into(),
                kind: TokenKind::Installation,
                user_id: None,
                app_id: Some(fixture::APP_ID),
                installation_id: Some(fixture::INSTALLATION_ID),
                repo_ids: None,
                permissions: BTreeMap::new(),
                scopes: Vec::new(),
                expires_at: None,
                revoked: false,
                owner_seeded: true,
                created_at: Timestamp::SEED,
            })?;
            Ok(())
        })
        .unwrap_or_else(|error| panic!("{error}"));

    // When the installation reads the feeds
    let feeds = GoGithub::new(&server)
        .with_token(INSTALLATION_TOKEN)
        .get("feeds")
        .await;

    // Then it gets the public feeds and no feed of a user
    assert_eq!(feeds.status.as_u16(), 200, "{:?}", feeds.body);
    let feeds = feeds.json();
    assert_eq!(feeds["current_user_public_url"], Value::Null);
    assert_eq!(feeds["_links"]["current_user_public"], Value::Null);
    assert!(feeds["timeline_url"].is_string());
}
