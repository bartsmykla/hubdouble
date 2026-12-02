use http::{HeaderMap, Method, StatusCode};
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
    let signing_key = server.server.services().git.web_flow_public_key().unwrap();
    assert_eq!(keys[0], signing_key);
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

#[tokio::test]
async fn the_unset_meta_information_has_the_keys_of_a_live_read_and_answers_a_conditional_read() {
    // Given a server without a `meta` entry, and an anonymous client
    let server = TestServer::builder()
        .frame(hubdouble_api::register_all)
        .fixture()
        .start()
        .await;
    let client = GoGithub::new(&server);

    // When it reads the meta information, and again with the tag of the first answer
    let first = client.get("meta").await;
    let mut body = ok(&first, "meta");
    let mut tagged = HeaderMap::new();
    tagged.insert("if-none-match", first.headers["etag"].clone());
    let again = client.call_headers(Method::GET, "meta", tagged).await;

    // Then the body has the keys that live GitHub answered on 2026-12-01, empty but for the
    // signing key, without `shared_ingress`, which GitHub omits when it has no ranges, and without
    // the keys that were absent there, and the second read is not modified
    let keys = body["commit_signing_keys"].take();
    assert_eq!(keys.as_array().map(Vec::len), Some(1));
    assert_eq!(
        body,
        json!({
            "verifiable_password_authentication": false,
            "ssh_key_fingerprints": {},
            "ssh_keys": [],
            "hooks": [],
            "web": [],
            "api": [],
            "git": [],
            "github_enterprise_importer": [],
            "packages": [],
            "pages": [],
            "importer": [],
            "actions": [],
            "actions_macos": [],
            "codespaces": [],
            "copilot": [],
            "commit_signing_keys": null,
            "domains": {
                "website": [],
                "codespaces": [],
                "copilot": [],
                "packages": [],
                "actions": [],
                "actions_inbound": {"full_domains": [], "wildcard_domains": []},
                "artifact_attestations": {"trust_domain": "", "services": []},
            },
        })
    );
    assert_eq!(again.status, StatusCode::NOT_MODIFIED);
    assert!(again.body.is_empty());
}

fn every_described_field() -> Value {
    json!({
        "verifiable_password_authentication": true,
        "ssh_key_fingerprints": {
            "SHA256_RSA": "a",
            "SHA256_DSA": "b",
            "SHA256_ECDSA": "c",
            "SHA256_ED25519": "d",
        },
        "ssh_keys": ["ssh-ed25519 AAAA"],
        "hooks": ["192.0.2.1/32"],
        "github_enterprise_importer": ["192.0.2.2/32"],
        "web": ["192.0.2.3/32"],
        "shared_ingress": ["192.0.2.4/32"],
        "api": ["192.0.2.5/32"],
        "git": ["192.0.2.6/32"],
        "packages": ["192.0.2.7/32"],
        "pages": ["192.0.2.8/32"],
        "importer": ["192.0.2.9/32"],
        "actions": ["192.0.2.10/32"],
        "actions_macos": ["192.0.2.11/32"],
        "codespaces": ["192.0.2.12/32"],
        "dependabot": ["192.0.2.13/32"],
        "copilot": ["192.0.2.14/32"],
        "commit_signing_keys": ["key"],
        "domains": {
            "website": ["a.test"],
            "codespaces": ["b.test"],
            "copilot": ["c.test"],
            "packages": ["d.test"],
            "storage": ["e.test"],
            "actions": ["f.test"],
            "actions_inbound": {"full_domains": ["g.test"], "wildcard_domains": ["*.h.test"]},
            "artifact_attestations": {"trust_domain": "i", "services": ["j.test"]},
        },
    })
}

#[tokio::test]
async fn the_meta_kind_takes_every_described_field_and_refuses_what_the_description_lacks() {
    // Given a server and the admin API
    let server = TestServer::builder()
        .frame(hubdouble_api::register_all)
        .fixture()
        .start()
        .await;
    let client = GoGithub::new(&server);
    let described = every_described_field();

    // When it sets every field of the described schema, and then sends each kind of bad change
    let set = server.admin(Method::POST, "meta", Some(&described)).await;
    let whole = ok(&client.get("meta").await, "every field");
    let mut refused = Vec::new();
    for (bad, field, code) in [
        (json!({"hook": null}), "hook", "unprocessable"),
        (
            json!({"hooks": ["198.51.100.1/32"], "web": 1}),
            "web",
            "invalid",
        ),
        (json!({"git": null, "gits": []}), "gits", "unprocessable"),
        (json!({"hooks": [1]}), "hooks", "invalid"),
        (
            json!({"verifiable_password_authentication": "yes"}),
            "verifiable_password_authentication",
            "invalid",
        ),
        (
            json!({"ssh_key_fingerprints": {"SHA256_RSA": 1}}),
            "SHA256_RSA",
            "invalid",
        ),
        (
            json!({"ssh_key_fingerprints": {"MD5_RSA": "a"}}),
            "MD5_RSA",
            "unprocessable",
        ),
        (
            json!({"ssh_key_fingerprints": []}),
            "ssh_key_fingerprints",
            "invalid",
        ),
        (
            json!({"domains": {"websites": []}}),
            "websites",
            "unprocessable",
        ),
        (
            json!({"domains": {"website": "a.test"}}),
            "website",
            "invalid",
        ),
        (
            json!({"domains": {"actions_inbound": {"domains": []}}}),
            "domains",
            "unprocessable",
        ),
        (
            json!({"domains": {"actions_inbound": {"full_domains": [1]}}}),
            "full_domains",
            "invalid",
        ),
        (
            json!({"domains": {"artifact_attestations": {"trust_domain": 1}}}),
            "trust_domain",
            "invalid",
        ),
        (
            json!({"domains": {"artifact_attestations": {"service": []}}}),
            "service",
            "unprocessable",
        ),
    ] {
        let answer = server.admin(Method::POST, "meta", Some(&bad)).await;
        let expected = json!([{"resource": "Meta", "field": field, "code": code}]);
        refused.push((bad, answer, expected));
    }
    let after = ok(&client.get("meta").await, "after the refusals");
    let emptied = server
        .admin(Method::POST, "meta", Some(&json!({"shared_ingress": []})))
        .await;
    let without_ranges = ok(&client.get("meta").await, "without ingress ranges");

    // Then the read answers exactly what was set, each bad change is refused with the field and
    // the code of its error and changes nothing,
    // and `shared_ingress` without a range is omitted, as the description says
    assert_eq!(set.status, StatusCode::CREATED);
    assert_eq!(whole, described);
    for (bad, answer, errors) in refused {
        assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
        assert_eq!(answer.json()["errors"], errors, "{bad}");
    }
    assert_eq!(after, described);
    assert_eq!(emptied.status, StatusCode::CREATED);
    let mut expected = described.clone();
    expected.as_object_mut().unwrap().remove("shared_ingress");
    assert_eq!(without_ranges, expected);
}
