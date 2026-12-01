use http::{Method, StatusCode};
use hubdouble_testkit::{Answer, GoGithub, TestServer};
use serde_json::{Value, json};

fn ok(answer: &Answer, what: &str) -> Value {
    assert_eq!(answer.status, StatusCode::OK, "{what}: {:?}", answer.body);
    answer.json()
}

#[tokio::test]
async fn the_meta_information_has_the_signing_key_and_the_seeded_and_admin_set_fields() {
    // Given a server whose seed sets the webhook addresses, and an anonymous client
    let server = TestServer::builder()
        .frame(hubdouble_api::register_all)
        .fixture()
        .entry(json!({"kind": "meta", "hooks": ["192.0.2.0/24"]}))
        .start()
        .await;
    let client = GoGithub::new(&server);

    // When it reads the meta information, the admin API changes it, refuses a bad change, and resets
    let seeded = ok(&client.get("meta").await, "seeded");
    let set = server
        .admin(
            Method::POST,
            "meta",
            Some(&json!({
                "verifiable_password_authentication": true,
                "hooks": null,
                "git": ["198.51.100.7/32"],
                "domains": {"website": ["hubdouble.test"]},
            })),
        )
        .await;
    let changed = ok(&client.get("meta").await, "changed");
    let unknown_field = server
        .admin(Method::POST, "meta", Some(&json!({"hook": ["192.0.2.1"]})))
        .await;
    let wrong_type = server
        .admin(Method::POST, "meta", Some(&json!({"web": "192.0.2.1"})))
        .await;
    let after_refusals = ok(&client.get("meta").await, "after the refusals");
    let reset = server.admin(Method::POST, "reset", None).await;
    let restored = ok(&client.get("meta").await, "restored");

    // Then each read shows the fields as set, over defaults with the key that signs web commits
    assert_eq!(seeded["verifiable_password_authentication"], false);
    assert_eq!(seeded["hooks"], json!(["192.0.2.0/24"]));
    assert_eq!(seeded["git"], json!([]));
    assert_eq!(seeded["actions"], json!([]));
    let keys = seeded["commit_signing_keys"].as_array().unwrap();
    assert_eq!(keys.len(), 1);
    assert!(
        keys[0]
            .as_str()
            .unwrap()
            .starts_with("-----BEGIN PGP PUBLIC KEY BLOCK-----")
    );
    assert_eq!(set.status, StatusCode::CREATED);
    assert_eq!(changed["verifiable_password_authentication"], true);
    assert_eq!(changed["hooks"], json!([]));
    assert_eq!(changed["git"], json!(["198.51.100.7/32"]));
    assert_eq!(changed["domains"], json!({"website": ["hubdouble.test"]}));
    assert_eq!(
        changed["commit_signing_keys"],
        seeded["commit_signing_keys"]
    );
    assert_eq!(unknown_field.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(wrong_type.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(after_refusals, changed);
    assert_eq!(reset.status, StatusCode::NO_CONTENT);
    assert_eq!(restored, seeded);
}
