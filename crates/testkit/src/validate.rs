//! Response and payload validators: REST bodies against the pinned `OpenAPI` description
//! (`OpenAPI` 3.0 schemas converted to JSON Schema draft 4), webhook payloads against the pinned
//! `@octokit/webhooks-schemas` 7.6.1, with the newer fields and the `workflow_job` and
//! `check_suite` conclusions that GitHub's own description holds.

use std::sync::LazyLock;

use jsonschema::{Draft, Registry};
use serde_json::{Map, Value, json};

const OPENAPI_URI: &str = "https://hubdouble.test/openapi.json";
const OCTOKIT_URI: &str = "https://hubdouble.test/octokit.json";
const OPENAPI_PATH: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../spec/openapi/api.github.com.json"
);
const OCTOKIT: &str = include_str!("../spec/octokit/schema.json");

pub(crate) struct OpenApi {
    pub(crate) doc: Value,
    read_as_github_answers: Value,
    registry: Registry<'static>,
}

pub(crate) static OPENAPI: LazyLock<OpenApi> = LazyLock::new(|| {
    let text = std::fs::read_to_string(OPENAPI_PATH)
        .unwrap_or_else(|e| panic!("read {OPENAPI_PATH}: {e}"));
    let doc: Value =
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("parse the OpenAPI bundle: {e}"));
    let components = allow_github_nulls(doc.get("components").cloned().unwrap_or_default());
    let read_as_github_answers = json!({ "components": components.clone() });
    let components = json!({ "components": convert(components) });
    let registry = Registry::new()
        .draft(Draft::Draft4)
        .retrieve_known_draft_meta_schemas(false)
        .add(OPENAPI_URI, components)
        .and_then(jsonschema::RegistryBuilder::prepare)
        .unwrap_or_else(|e| panic!("index the OpenAPI schemas: {e}"));
    OpenApi {
        doc,
        read_as_github_answers,
        registry,
    }
});

const GITHUB_NULLS: [&str; 13] = [
    "/schemas/base-gist/properties/files/additionalProperties/properties/language",
    "/schemas/gist-simple/properties/files/additionalProperties/properties/language",
    "/schemas/issue-search-result-item/properties/body",
    "/schemas/pull-request/properties/head/properties/repo",
    "/schemas/pull-request-simple/properties/head/properties/repo",
    "/schemas/activity-pull-request-minimal/properties/head/properties/repo",
    "/schemas/issues-event/properties/label",
    "/schemas/issues-event/properties/assignee",
    "/schemas/pull-request-event/properties/label",
    "/schemas/pull-request-event/properties/assignee",
    "/schemas/pull-request-simple/properties/labels/items/properties/description",
    "/schemas/diff-entry/properties/blob_url",
    "/schemas/diff-entry/properties/raw_url",
];

const ACTIVITY_PULL_REQUEST_PAYLOADS: [&str; 3] = [
    "pull-request-event",
    "pull-request-review-comment-event",
    "pull-request-review-event",
];

fn allow_github_nulls(mut components: Value) -> Value {
    let minimal = components
        .pointer("/schemas/pull-request-minimal")
        .cloned()
        .unwrap_or_else(|| panic!("the OpenAPI bundle has no pull-request-minimal"));
    if let Some(schemas) = components.get_mut("schemas").and_then(Value::as_object_mut) {
        schemas.insert("activity-pull-request-minimal".to_owned(), minimal);
    }
    for payload in ACTIVITY_PULL_REQUEST_PAYLOADS {
        let pointer = format!("/schemas/{payload}/properties/pull_request");
        let property = components
            .pointer_mut(&pointer)
            .unwrap_or_else(|| panic!("the OpenAPI bundle has no {pointer}"));
        *property = json!({ "$ref": "#/components/schemas/activity-pull-request-minimal" });
    }
    for pointer in GITHUB_NULLS {
        let property = components
            .pointer_mut(pointer)
            .unwrap_or_else(|| panic!("the OpenAPI bundle has no {pointer}"));
        *property = json!({ "allOf": [property.take()], "nullable": true });
    }
    for payload in ORGANIZATION_ONLY_WHEN_OWNED {
        let pointer = format!("/schemas/{payload}/required");
        let required = components
            .pointer_mut(&pointer)
            .and_then(Value::as_array_mut)
            .unwrap_or_else(|| panic!("the OpenAPI bundle has no {pointer}"));
        required.retain(|name| name != "organization");
    }
    components
}

const ORGANIZATION_ONLY_WHEN_OWNED: [&str; 6] = [
    "webhook-issue-dependencies-blocked-by-added",
    "webhook-issue-dependencies-blocked-by-removed",
    "webhook-issue-dependencies-blocking-added",
    "webhook-issue-dependencies-blocking-removed",
    "webhook-issue-relates-to-added",
    "webhook-issue-relates-to-removed",
];

fn counts(names: &[&str]) -> Value {
    let properties: Map<String, Value> = names
        .iter()
        .map(|name| ((*name).to_owned(), json!({ "type": "integer" })))
        .collect();
    json!({
        "type": "object",
        "properties": properties,
        "required": names,
        "additionalProperties": false,
    })
}

fn changed(key: &str, kind: &str) -> Value {
    json!({
        "type": "object",
        "properties": { key: { "type": kind } },
        "required": [key],
        "additionalProperties": false,
    })
}

fn newer_release_fields() -> [(&'static str, &'static str, Value); 4] {
    let edited = "release$edited/properties/changes";
    [
        ("release", "name", json!({ "type": ["string", "null"] })),
        ("release", "body", json!({ "type": ["string", "null"] })),
        (edited, "tag_name", changed("from", "string")),
        (edited, "make_latest", changed("to", "boolean")),
    ]
}

fn allow_newer_fields(mut schema: Value) -> Value {
    let newer = [
        ("user", "user_view_type", json!({ "type": "string" })),
        ("app", "client_id", json!({ "type": "string" })),
        ("release", "immutable", json!({ "type": "boolean" })),
        (
            "release",
            "updated_at",
            json!({ "type": ["string", "null"] }),
        ),
        (
            "release-asset",
            "digest",
            json!({ "type": ["string", "null"] }),
        ),
        ("issue", "type", json!({ "type": ["object", "null"] })),
        ("issue", "status", json!({ "type": ["object", "null"] })),
        (
            "issue",
            "issue_field_values",
            json!({ "type": "array", "items": { "type": "object" } }),
        ),
        (
            "issue",
            "sub_issues_summary",
            counts(&["total", "completed", "percent_completed"]),
        ),
        (
            "issue",
            "issue_dependencies_summary",
            counts(&[
                "blocked_by",
                "total_blocked_by",
                "blocking",
                "total_blocking",
            ]),
        ),
        (
            "issue",
            "parent_issue_url",
            json!({ "type": ["string", "null"] }),
        ),
        (
            "issue",
            "pinned_comment",
            json!({ "oneOf": [{ "$ref": "#/definitions/issue-comment" }, { "type": "null" }] }),
        ),
        (
            "issue-comment",
            "pin",
            json!({ "type": ["object", "null"] }),
        ),
        (
            "issue-comment",
            "minimized",
            json!({ "type": ["object", "null"] }),
        ),
        (
            "repository$transferred/properties/changes/properties/owner/properties/from",
            "organization",
            json!({ "$ref": "#/definitions/organization" }),
        ),
        (
            "team$edited/properties/changes",
            "notification_setting",
            json!({
                "type": "object",
                "required": ["from"],
                "properties": { "from": { "type": "string" } },
                "additionalProperties": false,
            }),
        ),
    ];
    let access = json!({ "type": "string", "enum": ["read", "write"] });
    let permissions = [
        "artifact_metadata",
        "attestations",
        "code_quality",
        "copilot_requests",
        "drives",
        "models",
    ]
    .map(|name| ("app/properties/permissions", name, access.clone()));
    for (definition, field, field_schema) in newer
        .into_iter()
        .chain(permissions)
        .chain(newer_release_fields())
    {
        if let Some(props) = schema
            .pointer_mut(&format!("/definitions/{definition}/properties"))
            .and_then(Value::as_object_mut)
        {
            props.insert(field.to_owned(), field_schema);
        }
    }
    schema
}

fn allow_github_conclusions(mut schema: Value) -> Value {
    let job = "/components/schemas/webhook-workflow-job-completed/properties/workflow_job/allOf";
    let suite = |action: &str| {
        (
            format!(
                "/components/schemas/webhook-check-suite-{action}/properties/check_suite/properties/conclusion"
            ),
            format!(
                "/definitions/check_suite${action}/properties/check_suite/properties/conclusion"
            ),
        )
    };
    let run_suite = |action: &str| {
        (
            "/components/schemas/simple-check-suite/properties/conclusion".to_owned(),
            format!(
                "/definitions/check_run${action}/properties/check_run/properties/check_suite/properties/conclusion"
            ),
        )
    };
    for (github, octokit) in [
        (
            format!("{job}/0/properties/conclusion"),
            "/definitions/workflow-job/properties/conclusion".to_owned(),
        ),
        (
            format!("{job}/1/properties/conclusion"),
            "/definitions/workflow_job$completed/properties/workflow_job/allOf/1/properties/conclusion".to_owned(),
        ),
        suite("completed"),
        suite("requested"),
        suite("rerequested"),
        run_suite("completed"),
        run_suite("created"),
        run_suite("requested_action"),
        run_suite("rerequested"),
    ] {
        let property = OPENAPI
            .doc
            .pointer(&github)
            .unwrap_or_else(|| panic!("the OpenAPI bundle has no {github}"));
        let mut values = property
            .get("enum")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_else(|| panic!("{github} has no enum"));
        if property.get("nullable") == Some(&Value::Bool(true)) && !values.contains(&Value::Null) {
            values.push(Value::Null);
        }
        *schema
            .pointer_mut(&format!("{octokit}/enum"))
            .unwrap_or_else(|| panic!("octokit has no {octokit}/enum")) = Value::Array(values);
    }
    schema
}

fn allow_string_deployment_payload(mut schema: Value) -> Value {
    let payload = "/definitions/deployment/properties/payload";
    let object = schema
        .pointer_mut(payload)
        .unwrap_or_else(|| panic!("octokit has no {payload}"));
    *object = json!({"anyOf": [object.take(), {"type": "string"}]});
    schema
}

fn allow_deleted_head_forks(mut schema: Value) -> Value {
    let names: Vec<String> = schema["definitions"]
        .as_object()
        .map_or_else(Vec::new, |d| {
            d.keys().filter(|n| n.contains('$')).cloned().collect()
        });
    for name in names {
        let github = format!(
            "/components/schemas/webhook-{}/properties/pull_request/properties/head/properties/repo/nullable",
            name.replace(['_', '$'], "-")
        );
        if OPENAPI.doc.pointer(&github) != Some(&Value::Bool(true)) {
            continue;
        }
        let pull = format!("/definitions/{name}/properties/pull_request");
        let mut inlined = schema
            .pointer(&pull)
            .and_then(|p| match p.get("$ref").and_then(Value::as_str) {
                Some(target) => schema.pointer(target.trim_start_matches('#')).cloned(),
                None => Some(p.clone()),
            })
            .unwrap_or_else(|| panic!("octokit has no {pull}"));
        let repo = inlined
            .pointer_mut("/properties/head/properties/repo")
            .unwrap_or_else(|| panic!("octokit has no {pull}/properties/head/properties/repo"));
        if repo.to_string().contains(r#"{"type":"null"}"#) {
            continue;
        }
        *repo = json!({ "oneOf": [repo.take(), { "type": "null" }] });
        if let Some(target) = schema.pointer_mut(&pull) {
            *target = inlined;
        }
    }
    schema
}

static OCTOKIT_REGISTRY: LazyLock<(Value, Registry<'static>)> = LazyLock::new(|| {
    let schema: Value = allow_string_deployment_payload(allow_deleted_head_forks(
        allow_github_conclusions(allow_newer_fields(
            serde_json::from_str(OCTOKIT)
                .unwrap_or_else(|e| panic!("parse the octokit schema: {e}")),
        )),
    ));
    let registry = Registry::new()
        .draft(Draft::Draft7)
        .retrieve_known_draft_meta_schemas(false)
        .add(OCTOKIT_URI, schema.clone())
        .and_then(jsonschema::RegistryBuilder::prepare)
        .unwrap_or_else(|e| panic!("index the octokit schema: {e}"));
    (schema, registry)
});

fn convert(v: Value) -> Value {
    match v {
        Value::Object(map) => {
            let nullable = map.get("nullable") == Some(&Value::Bool(true));
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                match (k.as_str(), v) {
                    ("nullable", Value::Bool(_)) => {}
                    ("$ref", Value::String(r)) if r.starts_with("#/") => {
                        out.insert(k, Value::String(format!("{OPENAPI_URI}{r}")));
                    }
                    (_, v) => {
                        out.insert(k, convert(v));
                    }
                }
            }
            if nullable {
                json!({ "anyOf": [Value::Object(out), { "type": "null" }] })
            } else {
                Value::Object(out)
            }
        }
        Value::Array(items) => Value::Array(items.into_iter().map(convert).collect()),
        other => other,
    }
}

const ONE_OF_READ_AS_ANY_OF: [(&str, u16); 2] = [
    ("git/create-blob", 422),
    ("repos/create-or-update-file-contents", 409),
];

const EVENT_PAYLOADS: [(&str, &str); 16] = [
    ("CreateEvent", "create-event"),
    ("DeleteEvent", "delete-event"),
    ("DiscussionEvent", "discussion-event"),
    ("IssuesEvent", "issues-event"),
    ("IssueCommentEvent", "issue-comment-event"),
    ("ForkEvent", "fork-event"),
    ("GollumEvent", "gollum-event"),
    ("MemberEvent", "member-event"),
    ("PublicEvent", "public-event"),
    ("PushEvent", "push-event"),
    ("PullRequestEvent", "pull-request-event"),
    (
        "PullRequestReviewCommentEvent",
        "pull-request-review-comment-event",
    ),
    ("PullRequestReviewEvent", "pull-request-review-event"),
    ("CommitCommentEvent", "commit-comment-event"),
    ("ReleaseEvent", "release-event"),
    ("WatchEvent", "watch-event"),
];

/// The description's `event` with its payload `oneOf` replaced by the payload schema of the
/// event's `type`: `public-event` is any object, so every payload matches it and one more, and
/// no payload passes the `oneOf`. An unknown `type` matches no schema.
fn event_with_typed_payload() -> Value {
    let typed: Vec<Value> = EVENT_PAYLOADS
        .iter()
        .map(|(kind, name)| {
            json!({
                "required": ["type"],
                "properties": {
                    "type": {"enum": [kind]},
                    "payload": {"$ref": format!("#/components/schemas/{name}")},
                },
            })
        })
        .collect();
    json!({
        "type": "object",
        "required": ["id", "type", "actor", "repo", "payload", "public", "created_at"],
        "properties": {
            "id": {"type": "string"},
            "type": {"type": "string"},
            "actor": {"$ref": "#/components/schemas/actor"},
            "repo": {"type": "object", "required": ["id", "name", "url"], "properties": {
                "id": {"type": "integer"}, "name": {"type": "string"}, "url": {"type": "string"}}},
            "org": {"$ref": "#/components/schemas/actor"},
            "payload": {"type": "object"},
            "public": {"type": "boolean"},
            "created_at": {"type": "string", "nullable": true},
        },
        "anyOf": typed,
    })
}

const DEPLOYMENT_STATUS: &str = "#/components/schemas/deployment-status";

fn deployment_status_with_empty_urls() -> Value {
    let mut status = OPENAPI
        .doc
        .pointer(&DEPLOYMENT_STATUS[1..])
        .cloned()
        .unwrap_or_else(|| panic!("the description has no deployment-status"));
    for name in ["target_url", "log_url", "environment_url"] {
        if let Some(url) = status.pointer_mut(&format!("/properties/{name}")) {
            *url = json!({"anyOf": [url.take(), {"type": "string", "enum": [""]}]});
        }
    }
    if let Some(states) = status
        .pointer_mut("/properties/state/enum")
        .and_then(Value::as_array_mut)
    {
        states.push(json!("waiting"));
    }
    status
}

pub(crate) fn read_around_description_defects(
    operation_id: &str,
    status: u16,
    schema: &Value,
) -> Value {
    let mut schema = schema.clone();
    let names_status = |v: &Value| v.get("$ref") == Some(&json!(DEPLOYMENT_STATUS));
    if names_status(&schema) {
        schema = deployment_status_with_empty_urls();
    } else if let Some(items) = schema.get_mut("items").filter(|items| names_status(items)) {
        *items = deployment_status_with_empty_urls();
    }
    if ONE_OF_READ_AS_ANY_OF.contains(&(operation_id, status))
        && let Some(object) = schema.as_object_mut()
        && let Some(one_of) = object.remove("oneOf")
    {
        object.insert("anyOf".to_owned(), one_of);
    }
    if status == 200
        && operation_id.starts_with("activity/")
        && schema.pointer("/items/$ref") == Some(&json!("#/components/schemas/event"))
        && let Some(items) = schema.get_mut("items")
    {
        *items = event_with_typed_payload();
    }
    if (operation_id, status) == ("repos/get-branch-rules", 200)
        && let Some(items) = schema.get_mut("items")
    {
        let repository_rule = json!({"allOf": [
            {"type": "object", "required": ["type"], "properties": {
                "type": {"type": "string", "enum": ["repository_create", "repository_delete",
                                                    "repository_transfer",
                                                    "repository_visibility"]},
                "parameters": {"type": "object"}}},
            {"$ref": "#/components/schemas/repository-rule-ruleset-info"}]});
        *items = json!({"anyOf": [items.take(), repository_rule]});
    }
    schema
}

const READ_AT_ITS_API_VERSION: [(&str, &str); 3] = [
    ("meta/root", "2026-03-10"),
    ("gists/get", "2026-03-10"),
    ("gists/get-revision", "2026-03-10"),
];
const READ_AT_ITS_API_VERSION_WHEN_SIGNED_IN: [(&str, &str); 1] =
    [("rate-limit/get", "2026-03-10")];

fn merge_patch(target: &mut Value, patch: &Value) {
    let Some(fields) = patch.as_object() else {
        *target = patch.clone();
        return;
    };
    if !target.is_object() {
        *target = json!({});
    }
    let Some(object) = target.as_object_mut() else {
        return;
    };
    for (name, value) in fields {
        if value.is_null() {
            object.remove(name);
        } else {
            merge_patch(object.entry(name.clone()).or_insert(Value::Null), value);
        }
    }
}

fn array_index(token: &str) -> Option<usize> {
    let written_as_an_index =
        token.bytes().all(|b| b.is_ascii_digit()) && (token == "0" || !token.starts_with('0'));
    written_as_an_index.then(|| token.parse().ok()).flatten()
}

fn patch_operation(target: &mut Value, operation: &Value) {
    let text = |name| operation.get(name).and_then(Value::as_str);
    let place = text("path")
        .and_then(|path| path.rsplit_once('/'))
        .and_then(|(parent, last)| {
            let last = last.replace("~1", "/").replace("~0", "~");
            Some((target.pointer_mut(parent)?, last))
        });
    let value = operation.get("value").cloned();
    let applied = match (text("op"), place, value) {
        (Some("remove"), Some((Value::Object(object), last)), _) => object.remove(&last).is_some(),
        (Some("remove"), Some((Value::Array(items), last)), _) => array_index(&last)
            .filter(|&at| at < items.len())
            .map(|at| items.remove(at))
            .is_some(),
        (Some("replace"), Some((Value::Object(object), last)), Some(value)) => object
            .get_mut(&last)
            .map(|target| *target = value)
            .is_some(),
        (Some("replace"), Some((Value::Array(items), last)), Some(value)) => array_index(&last)
            .and_then(|at| items.get_mut(at))
            .map(|target| *target = value)
            .is_some(),
        (Some("add"), Some((Value::Object(object), last)), Some(value)) => {
            object.insert(last, value);
            true
        }
        (Some("add"), Some((Value::Array(items), last)), Some(value)) => {
            let end = items.len();
            let at = if last == "-" {
                Some(end)
            } else {
                array_index(&last).filter(|&at| at <= end)
            };
            at.map(|at| items.insert(at, value)).is_some()
        }
        _ => false,
    };
    assert!(
        applied,
        "a version change that the test kit cannot apply: {operation}"
    );
}

/// The schema of an answer of `operation_id` as the description changes it for API `version`
/// (`x-github-breaking-changes`, a JSON merge patch or a list of JSON patch operations), for
/// the operations whose answers follow their version; any other schema is returned as it is.
/// A property that the version removes is refused, not only left out of the schema.
pub(crate) fn at_api_version(
    operation_id: &str,
    (version, signed_in): (&str, bool),
    schema: &Value,
) -> Value {
    let asked = (operation_id, version);
    let follows = READ_AT_ITS_API_VERSION.contains(&asked)
        || signed_in && READ_AT_ITS_API_VERSION_WHEN_SIGNED_IN.contains(&asked);
    if !follows {
        return schema.clone();
    }
    let described = resolve(&OPENAPI.read_as_github_answers, schema);
    let mut versioned = described.clone();
    let changes = described
        .get("x-github-breaking-changes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|change| change.get("version").and_then(Value::as_str) == Some(version));
    for change in changes {
        match change.get("patch") {
            Some(Value::Array(operations)) => {
                for operation in operations {
                    patch_operation(&mut versioned, operation);
                }
            }
            Some(patch) => merge_patch(&mut versioned, patch),
            None => {}
        }
    }
    let removed: Vec<&String> = described
        .get("properties")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|properties| properties.keys())
        .filter(|name| versioned.pointer(&format!("/properties/{name}")).is_none())
        .collect();
    if let Some(properties) = versioned
        .get_mut("properties")
        .and_then(Value::as_object_mut)
    {
        for name in removed {
            properties.insert(name.clone(), json!({"not": {}}));
        }
    }
    versioned
}

pub(crate) fn resolve<'a>(doc: &'a Value, v: &'a Value) -> &'a Value {
    match v
        .get("$ref")
        .and_then(Value::as_str)
        .and_then(|r| r.strip_prefix('#'))
    {
        Some(pointer) => doc.pointer(pointer).unwrap_or(v),
        None => v,
    }
}

fn check(
    schema: &Value,
    registry: &Registry<'static>,
    draft: Draft,
    instance: &Value,
) -> Result<(), Vec<String>> {
    let validator = jsonschema::options()
        .with_draft(draft)
        .with_registry(registry)
        .build(schema)
        .map_err(|e| vec![format!("the schema does not compile: {e}")])?;
    let errors: Vec<String> = validator
        .iter_errors(instance)
        .map(|e| format!("{}: {e}", e.instance_path()))
        .collect();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// The `application/json` schema of `operation_id`'s `status` answer, converted.
///
/// # Errors
///
/// When the operation, the status (or `default`) or its JSON schema is not in the description.
pub fn response_schema(operation_id: &str, status: u16) -> Result<Value, String> {
    let api = &*OPENAPI;
    let op = api
        .doc
        .get("paths")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|paths| paths.values())
        .filter_map(Value::as_object)
        .flat_map(|methods| methods.values())
        .find(|op| op.get("operationId").and_then(Value::as_str) == Some(operation_id))
        .ok_or_else(|| format!("no operation {operation_id}"))?;
    let responses = op
        .get("responses")
        .ok_or_else(|| format!("{operation_id} has no responses"))?;
    let response = responses
        .get(status.to_string())
        .or_else(|| responses.get("default"))
        .ok_or_else(|| format!("{operation_id} documents no {status} answer"))?;
    let schema = resolve(&api.doc, response)
        .pointer("/content/application~1json/schema")
        .ok_or_else(|| format!("{operation_id} {status} has no JSON schema"))?;
    Ok(convert(read_around_description_defects(
        operation_id,
        status,
        schema,
    )))
}

pub(crate) fn openapi_schema(
    operation_id: &str,
    status: u16,
    schema: &Value,
    body: &Value,
) -> Result<(), Vec<String>> {
    check(
        &convert(read_around_description_defects(
            operation_id,
            status,
            schema,
        )),
        &OPENAPI.registry,
        Draft::Draft4,
        body,
    )
}

/// Validates a REST answer body against GitHub's schema for `operation_id` and `status`.
///
/// # Errors
///
/// Each violation with its instance path, or why there is no schema.
pub fn openapi_response(operation_id: &str, status: u16, body: &Value) -> Result<(), Vec<String>> {
    let schema = response_schema(operation_id, status).map_err(|e| vec![e])?;
    check(&schema, &OPENAPI.registry, Draft::Draft4, body)
}

fn described_webhook(event: &str, action: &str) -> Option<&'static str> {
    let doc = &OPENAPI.doc;
    doc.get("x-webhooks")?
        .as_object()?
        .values()
        .filter_map(|w| w.get("post"))
        .filter(|operation| {
            operation
                .get("operationId")
                .and_then(Value::as_str)
                .and_then(|id| id.split_once('/'))
                .is_some_and(|(name, _)| name.replace('-', "_") == event)
        })
        .filter_map(|operation| {
            operation
                .pointer("/requestBody/content/application~1json/schema/$ref")?
                .as_str()
        })
        .find(|schema| {
            schema
                .strip_prefix('#')
                .and_then(|pointer| doc.pointer(&format!("{pointer}/properties/action/enum")))
                .and_then(Value::as_array)
                .is_some_and(|actions| actions.iter().any(|a| a.as_str() == Some(action)))
        })
}

const FREE_ACTION_EVENTS: [&str; 1] = ["repository_dispatch"];

/// Validates a webhook payload against octokit's schema for `event` and `action`
/// (`issue_comment$created`, or `push$event` for an event without actions), or, for an action
/// that octokit's last release predates, against the payload schema of the pinned
/// description's webhook operation for that event and action (`webhook-issue-comment-pinned`).
///
/// # Errors
///
/// Each violation with its instance path, or why there is no schema.
pub fn webhook_payload(
    event: &str,
    action: Option<&str>,
    payload: &Value,
) -> Result<(), Vec<String>> {
    let (schema, registry) = &*OCTOKIT_REGISTRY;
    let action = action.filter(|_| !FREE_ACTION_EVENTS.contains(&event));
    let name = format!("{event}${}", action.unwrap_or("event"));
    if schema
        .pointer(&format!(
            "/definitions/{}",
            name.replace('~', "~0").replace('/', "~1")
        ))
        .is_none()
    {
        return match action.and_then(|a| described_webhook(event, a)) {
            Some(schema) => {
                let target = json!({ "$ref": format!("{OPENAPI_URI}{schema}") });
                check(&target, &OPENAPI.registry, Draft::Draft4, payload)
            }
            None => Err(vec![format!("octokit has no schema {name}")]),
        };
    }
    let target = json!({ "$ref": format!("{OCTOKIT_URI}#/definitions/{name}") });
    check(&target, registry, Draft::Draft7, payload)
}

/// Checks one webhook delivery: its payload against octokit's schema for the `X-GitHub-Event`
/// header and the payload's `action`, and its headers against
/// <https://docs.github.com/en/webhooks/webhook-events-and-payloads#delivery-headers>:
/// `X-GitHub-Event`, `X-GitHub-Delivery` (a lowercase UUID),
/// `X-GitHub-Hook-ID` and `X-GitHub-Hook-Installation-Target-ID` (numbers),
/// `X-GitHub-Hook-Installation-Target-Type`, `X-Hub-Signature-256` (`sha256=` and 64 hex) and
/// `X-Hub-Signature` (`sha1=` and 40 hex), both or neither, a `User-Agent` that starts with
/// `GitHub-Hookshot/`, and `Content-Type: application/json`, or
/// `application/x-www-form-urlencoded` with the JSON in a `payload` parameter.
///
/// # Errors
///
/// Each way the delivery differs from GitHub's docs.
pub fn webhook_delivery(headers: &http::HeaderMap, body: &[u8]) -> Result<(), Vec<String>> {
    checked_webhook_delivery(headers, body).map(|_| ())
}

/// The JSON of a delivery body: the body itself for `application/json`, and the `payload`
/// parameter for `application/x-www-form-urlencoded`, as a `form` webhook sends it.
pub(crate) fn delivery_json(content_type: &str, body: &[u8]) -> Option<Vec<u8>> {
    match content_type.split(';').next().map(str::trim) {
        Some("application/json") => Some(body.to_vec()),
        Some("application/x-www-form-urlencoded") => url::form_urlencoded::parse(body)
            .find(|(name, _)| name == "payload")
            .map(|(_, value)| value.into_owned().into_bytes()),
        _ => None,
    }
}

pub(crate) fn checked_webhook_delivery(
    headers: &http::HeaderMap,
    body: &[u8],
) -> Result<Value, Vec<String>> {
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
    };
    let hex = |s: &str, len: usize| {
        s.len() == len
            && s.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    };
    let mut errors = Vec::new();
    let event = header("x-github-event");
    if event.is_empty() {
        errors.push("no X-GitHub-Event".to_owned());
    }
    let guid: Vec<&str> = header("x-github-delivery").split('-').collect();
    let lengths: Vec<usize> = guid.iter().map(|g| g.len()).collect();
    if lengths != [8, 4, 4, 4, 12] || !guid.iter().all(|g| hex(g, g.len())) {
        errors.push(format!(
            "X-GitHub-Delivery {:?} is not a lowercase UUID",
            header("x-github-delivery")
        ));
    }
    for name in ["x-github-hook-id", "x-github-hook-installation-target-id"] {
        if header(name).parse::<u64>().is_err() {
            errors.push(format!("{name} {:?} is not a number", header(name)));
        }
    }
    if header("x-github-hook-installation-target-type").is_empty() {
        errors.push("no X-GitHub-Hook-Installation-Target-Type".to_owned());
    }
    let sha256 = header("x-hub-signature-256");
    let sha1 = header("x-hub-signature");
    match (sha256.is_empty(), sha1.is_empty()) {
        (true, true) => {}
        (false, false) => {
            if !sha256.strip_prefix("sha256=").is_some_and(|h| hex(h, 64)) {
                errors.push(format!("X-Hub-Signature-256 {sha256:?}"));
            }
            if !sha1.strip_prefix("sha1=").is_some_and(|h| hex(h, 40)) {
                errors.push(format!("X-Hub-Signature {sha1:?}"));
            }
        }
        _ => errors.push("only one of X-Hub-Signature and X-Hub-Signature-256".to_owned()),
    }
    if !header("user-agent").starts_with("GitHub-Hookshot/") {
        errors.push(format!("User-Agent {:?}", header("user-agent")));
    }
    let Some(json) = delivery_json(header("content-type"), body) else {
        errors.push(format!(
            "Content-Type {:?} with a body that is neither JSON nor a payload form",
            header("content-type")
        ));
        return Err(errors);
    };
    let payload = match serde_json::from_slice::<Value>(&json) {
        Ok(payload) => {
            let action = payload.get("action").and_then(Value::as_str);
            if let Err(e) = webhook_payload(event, action, &payload) {
                errors.extend(e);
            }
            payload
        }
        Err(e) => {
            errors.push(format!("the payload is not JSON: {e}"));
            Value::Null
        }
    };
    if errors.is_empty() {
        Ok(payload)
    } else {
        Err(errors)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nullable_schemas_accept_null_and_refs_become_absolute() {
        let s = convert(json!({"type": "object", "properties": {
            "a": {"type": "string", "nullable": true},
            "b": {"$ref": "#/components/schemas/simple-user"}
        }}));
        assert_eq!(
            s["properties"]["a"],
            json!({"anyOf": [{"type": "string"}, {"type": "null"}]})
        );
        assert_eq!(
            s["properties"]["b"]["$ref"],
            format!("{OPENAPI_URI}#/components/schemas/simple-user")
        );
    }

    #[test]
    fn a_github_answer_passes_and_a_broken_one_fails() {
        // Given
        let zen = response_schema("meta/root", 200).unwrap();
        assert!(zen.is_object());
        let user = json!({
            "login": "octocat", "id": 1, "node_id": "MDQ6VXNlcjE=", "avatar_url": "https://a",
            "gravatar_id": "", "url": "https://u", "html_url": "https://h", "followers_url": "https://f",
            "following_url": "https://f", "gists_url": "https://g", "starred_url": "https://s",
            "subscriptions_url": "https://s", "organizations_url": "https://o", "repos_url": "https://r",
            "events_url": "https://e", "received_events_url": "https://r", "type": "User",
            "site_admin": false, "name": null, "email": null
        });
        // When
        let ok = openapi_response("orgs/list-members", 200, &json!([user.clone()]));
        let mut broken = user;
        broken["id"] = json!("one");
        let bad = openapi_response("orgs/list-members", 200, &json!([broken]));
        // Then
        assert_eq!(ok, Ok(()));
        let errors = bad.unwrap_err();
        assert!(errors.iter().any(|e| e.starts_with("/0/id")), "{errors:?}");
    }

    fn checked_at(
        operation_id: &str,
        asked: (&str, bool),
        schema: &str,
        body: &Value,
    ) -> Result<(), Vec<String>> {
        let schema = json!({ "$ref": format!("#/components/schemas/{schema}") });
        let versioned = at_api_version(operation_id, asked, &schema);
        openapi_schema(operation_id, 200, &versioned, body)
    }

    #[test]
    fn a_gist_answer_of_the_newer_version_has_no_forks_and_no_history() {
        // Given the gist example of the description, and the same without `forks` and
        // `history`, which version 2026-03-10 removes from a single gist
        let older = OPENAPI
            .doc
            .pointer("/components/examples/gist/value")
            .unwrap()
            .clone();
        let mut newer = older.clone();
        for removed in ["forks", "history"] {
            newer.as_object_mut().unwrap().remove(removed);
        }
        for operation in ["gists/get", "gists/get-revision"] {
            let at = |version, body: &Value| {
                checked_at(operation, (version, false), "gist-simple", body)
            };

            // When each is checked as an answer of each version, of a gist and of a revision
            let older_at_default = at("2022-11-28", &older);
            let newer_at_newer = at("2026-03-10", &newer);
            let older_at_newer = at("2026-03-10", &older);

            // Then the newer version refuses the two fields that it removes
            assert_eq!(older_at_default, Ok(()), "{operation}");
            assert_eq!(newer_at_newer, Ok(()), "{operation}");
            assert!(older_at_newer.is_err(), "{operation}");
        }
    }

    #[test]
    fn a_root_answer_is_checked_against_the_links_of_its_api_version() {
        // Given the root example of the description, and the same without the links that
        // version 2026-03-10 removes
        let older = OPENAPI
            .doc
            .pointer("/components/examples/root/value")
            .unwrap()
            .clone();
        let mut newer = older.clone();
        for removed in ["authorizations_url", "hub_url"] {
            newer.as_object_mut().unwrap().remove(removed);
        }
        let mut with_one_removed_link = newer.clone();
        with_one_removed_link["hub_url"] = older["hub_url"].clone();
        let mut without_a_kept_link = newer.clone();
        without_a_kept_link
            .as_object_mut()
            .unwrap()
            .remove("current_user_url");
        let at = |version, body: &Value| checked_at("meta/root", (version, false), "root", body);

        // When each is checked as an answer of each version
        let older_at_default = at("2022-11-28", &older);
        let newer_at_default = at("2022-11-28", &newer);
        let newer_at_newer = at("2026-03-10", &newer);
        let older_at_newer = at("2026-03-10", &older);
        let removed_link_at_newer = at("2026-03-10", &with_one_removed_link);
        let missing_link_at_newer = at("2026-03-10", &without_a_kept_link);

        // Then each version takes only its own links, and still needs the links it keeps
        assert_eq!(older_at_default, Ok(()));
        assert!(newer_at_default.is_err());
        assert_eq!(newer_at_newer, Ok(()));
        assert!(older_at_newer.is_err());
        assert!(removed_link_at_newer.is_err());
        assert!(missing_link_at_newer.is_err());
    }

    #[test]
    fn a_rate_limit_answer_loses_rate_only_for_a_signed_in_caller_of_the_newer_version() {
        // Given a rate limit body with `rate`, and one without it
        let rate = json!({"limit": 60, "remaining": 59, "reset": 1, "used": 1});
        let with_rate = json!({"resources": {"core": rate, "search": rate}, "rate": rate});
        let mut without_rate = with_rate.clone();
        without_rate.as_object_mut().unwrap().remove("rate");
        let at = |signed_in, body: &Value| {
            checked_at(
                "rate-limit/get",
                ("2026-03-10", signed_in),
                "rate-limit-overview",
                body,
            )
        };

        // When each is checked as a 2026-03-10 answer to a signed-in and to an anonymous caller
        let signed_in_without = at(true, &without_rate);
        let signed_in_with = at(true, &with_rate);
        let anonymous_with = at(false, &with_rate);
        let anonymous_without = at(false, &without_rate);

        // Then a signed-in answer must leave `rate` out and an anonymous one must keep it
        assert_eq!(signed_in_without, Ok(()));
        assert!(signed_in_with.is_err());
        assert_eq!(anonymous_with, Ok(()));
        assert!(anonymous_without.is_err());
    }

    #[test]
    fn a_version_change_is_applied_or_the_check_fails() {
        // Given a schema, changes that fit it, and changes that do not
        let schema = json!({"properties": {"a": {}, "b": {}}, "required": ["a", "b"]});
        let fitting = [
            json!({"op": "remove", "path": "/properties/a"}),
            json!({"op": "remove", "path": "/required/0"}),
            json!({"op": "replace", "path": "/properties/b", "value": {"type": "string"}}),
            json!({"op": "add", "path": "/properties/d", "value": {}}),
            json!({"op": "add", "path": "/required/-", "value": "d"}),
            json!({"op": "add", "path": "/required/0", "value": "e"}),
            json!({"op": "replace", "path": "/required/2", "value": "f"}),
        ];
        let unfit = [
            json!({"op": "remove", "path": "/properties/c"}),
            json!({"op": "replace", "path": "/properties/c", "value": {}}),
            json!({"op": "replace", "path": "/properties/a"}),
            json!({"op": "replace", "path": "/required/2", "value": "c"}),
            json!({"op": "remove", "path": "/required/2"}),
            json!({"op": "remove", "path": "/required/01"}),
            json!({"op": "remove", "path": "/required/+1"}),
            json!({"op": "remove", "path": "/absent/a"}),
            json!({"op": "remove", "path": "a"}),
            json!({"op": "add", "path": "a", "value": {}}),
            json!({"op": "add", "path": "/properties/c"}),
            json!({"op": "add", "path": "/required/3", "value": "c"}),
            json!({"op": "move", "path": "/properties/a", "from": "/properties/b"}),
        ];

        // When the fitting ones are applied in turn, and each unfit one alone
        let mut changed = schema.clone();
        for operation in &fitting {
            patch_operation(&mut changed, operation);
        }
        let refused = unfit.map(|operation| {
            let mut target = schema.clone();
            std::panic::catch_unwind(move || patch_operation(&mut target, &operation)).is_err()
        });

        // Then the schema has every fitting change, and no unfit change passes in silence
        assert_eq!(
            changed,
            json!({"properties": {"b": {"type": "string"}, "d": {}}, "required": ["e", "b", "f"]})
        );
        assert_eq!(refused, [true; 13]);
    }

    #[test]
    fn an_operation_outside_the_list_is_checked_against_the_unchanged_schema() {
        // Given a schema that version 2026-03-10 changes, of an operation the list does not hold
        let schema = json!({ "$ref": "#/components/schemas/root" });

        // When it is read at that version
        let read = at_api_version("repos/get", ("2026-03-10", true), &schema);

        // Then it is the schema as given
        assert_eq!(read, schema);
    }

    #[test]
    fn only_the_listed_description_defect_reads_one_of_as_any_of() {
        // Given a blob validation error as GitHub sends it, and the description's own 422 schema
        let error = json!({
            "message": "Validation Failed",
            "documentation_url": "https://docs.github.com/rest/git/blobs#create-a-blob",
            "status": "422",
            "errors": [{"resource": "Blob", "field": "encoding", "code": "invalid"}]
        });
        let described = OPENAPI
            .doc
            .pointer("/paths/~1repos~1{owner}~1{repo}~1git~1blobs/post/responses/422/content/application~1json/schema")
            .unwrap()
            .clone();
        // When
        let as_described = check(
            &convert(described.clone()),
            &OPENAPI.registry,
            Draft::Draft4,
            &error,
        );
        let read_around = openapi_response("git/create-blob", 422, &error);
        let elsewhere = openapi_schema("orgs/update", 422, &described, &error);
        let mut broken = error;
        broken["message"] = json!(7);
        let still_checked = openapi_response("git/create-blob", 422, &broken);
        // Then
        assert!(as_described.is_err());
        assert_eq!(read_around, Ok(()));
        assert!(elsewhere.is_err());
        assert!(still_checked.is_err());
    }

    #[test]
    fn an_activity_event_payload_is_checked_against_the_schema_of_its_type() {
        // Given a push event as GitHub lists it
        let event = |kind: &str, payload: Value| {
            json!([{
                "id": "1", "type": kind, "public": true, "created_at": "2026-01-01T00:00:00Z",
                "actor": {"id": 1, "login": "octocat", "gravatar_id": "",
                          "url": "https://u", "avatar_url": "https://a"},
                "repo": {"id": 2, "name": "octocat/hello", "url": "https://r"},
                "payload": payload,
            }])
        };
        let push = json!({"repository_id": 2, "push_id": 3, "ref": "refs/heads/main",
                          "head": "a".repeat(40), "before": "b".repeat(40)});
        // When
        let check = |kind: &str, payload: Value| {
            openapi_response("activity/list-repo-events", 200, &event(kind, payload))
        };
        // Then
        assert_eq!(check("PushEvent", push.clone()), Ok(()));
        assert!(check("PushEvent", json!({})).is_err());
        assert!(check("UnknownEvent", push).is_err());
        assert_eq!(check("PublicEvent", json!({})), Ok(()));
    }

    #[test]
    fn only_an_activity_event_may_carry_a_null_head_repository() {
        // Given a minimal pull request whose head fork is deleted
        let side = |repo: Value| json!({"ref": "feature", "sha": "a".repeat(40), "repo": repo});
        let pull = json!({"id": 1, "number": 1, "url": "https://p",
                          "head": side(Value::Null),
                          "base": side(json!({"id": 2, "url": "https://r", "name": "hello"}))});
        let event = json!([{
            "id": "1", "type": "PullRequestEvent", "public": true,
            "created_at": "2026-01-01T00:00:00Z",
            "actor": {"id": 1, "login": "octocat", "gravatar_id": "",
                      "url": "https://u", "avatar_url": "https://a"},
            "repo": {"id": 2, "name": "octocat/hello", "url": "https://r"},
            "payload": {"action": "closed", "number": 1, "pull_request": pull.clone()},
        }]);
        // When
        let in_feed = openapi_response("activity/list-repo-events", 200, &event);
        let elsewhere = check(
            &convert(json!({"$ref": "#/components/schemas/pull-request-minimal"})),
            &OPENAPI.registry,
            Draft::Draft4,
            &pull,
        );
        // Then
        assert_eq!(in_feed, Ok(()));
        assert!(elsewhere.is_err());
    }

    #[test]
    fn a_repository_dispatch_of_any_event_type_is_checked_against_its_one_schema() {
        // Given repository_dispatch payloads whose action is the event_type the sender chose,
        // as GitHub's docs describe it, one well formed and one without its branch
        let good = json!({"action": "deploy", "branch": "main", "client_payload": {"a": 1},
                          "repository": {}, "sender": {}, "installation": {"id": 1}});
        let mut broken = good.clone();
        if let Some(members) = broken.as_object_mut() {
            members.remove("branch");
        }
        let mut errors = Vec::new();
        for payload in [&good, &broken] {
            // When the payload is checked with its own action and with none
            let as_sent = webhook_payload("repository_dispatch", Some("deploy"), payload);
            let as_event = webhook_payload("repository_dispatch", None, payload);

            // Then both are checked against octokit's one repository_dispatch schema
            assert_eq!(as_sent, as_event, "{payload}");
            errors.push(as_sent.err().unwrap_or_default().len());
        }

        // Then the schema finds the missing branch
        assert!(errors[1] > errors[0], "{errors:?}");
    }

    #[test]
    fn an_unknown_operation_or_event_has_no_schema() {
        assert!(openapi_response("nope/nope", 200, &json!({})).is_err());
        assert!(webhook_payload("nope", None, &json!({})).is_err());
        assert!(webhook_payload("issue_comment", Some("nope"), &json!({})).is_err());
    }

    #[test]
    fn an_action_newer_than_octokit_is_checked_against_the_description() {
        // Given an issue_comment action that octokit 7.6.1 has no schema for
        let incomplete = json!({"action": "pinned"});

        // When its payload is checked
        let errors = webhook_payload("issue_comment", Some("pinned"), &incomplete).unwrap_err();

        // Then the description's webhook-issue-comment-pinned schema finds each of its four
        // missing required members, where an action that no source describes has one error
        let undescribed = webhook_payload("issue_comment", Some("nope"), &incomplete).unwrap_err();
        let misnamed = webhook_payload("issue-comment", Some("pinned"), &incomplete).unwrap_err();
        assert_eq!(errors.len(), 4, "{errors:?}");
        assert_eq!(undescribed.len(), 1, "{undescribed:?}");
        assert_eq!(misnamed.len(), 1, "{misnamed:?}");
        let promoted = json!({"action": "promote_to_enterprise",
                              "definition": {"property_name": "team", "value_type": "string"}});
        assert_eq!(
            webhook_payload("custom_property", Some("promote_to_enterprise"), &promoted),
            Ok(())
        );
        let closed = webhook_payload("discussion", Some("closed"), &json!({"action": "closed"}))
            .unwrap_err();
        assert_eq!(closed.len(), 3, "{closed:?}");
        let plural = webhook_payload("discussions", Some("closed"), &json!({"action": "closed"}))
            .unwrap_err();
        assert_eq!(plural.len(), 1, "{plural:?}");
    }

    #[test]
    fn a_delivery_needs_githubs_headers_and_a_schema_valid_payload() {
        // Given a ping as GitHub delivers it
        let ping = br#"{"zen": "z", "hook_id": 1, "hook": {"type": "App", "id": 1, "name": "web",
            "active": true, "events": ["push"], "config": {"content_type": "json",
            "insecure_ssl": "0", "url": "http://r/webhook"}, "updated_at": "2026-01-01T00:00:00Z",
            "created_at": "2026-01-01T00:00:00Z", "app_id": 1, "deliveries_url": "http://d",
            "url": "http://h", "ping_url": "http://p"}}"#;
        let mut headers = http::HeaderMap::new();
        for (n, v) in [
            ("x-github-event", "ping"),
            ("x-github-delivery", "72d3162e-cc78-11e3-81ab-4c9367dc0958"),
            ("x-github-hook-id", "292430182"),
            ("x-github-hook-installation-target-id", "79929171"),
            ("x-github-hook-installation-target-type", "integration"),
            (
                "x-hub-signature",
                "sha1=7d38cdd689735b008b3c702edd92eea23791c5f6",
            ),
            (
                "x-hub-signature-256",
                "sha256=d57c68ca6f92289e6987922ff26938930f6e66a2d161ef06abdf1859230aa23c",
            ),
            ("user-agent", "GitHub-Hookshot/044aadd"),
            ("content-type", "application/json"),
        ] {
            headers.insert(n, v.parse().unwrap());
        }
        // Then
        assert_eq!(webhook_delivery(&headers, ping), Ok(()));
        for (name, bad) in [
            ("x-github-delivery", "72D3162E-CC78-11E3-81AB-4C9367DC0958"),
            ("x-github-hook-id", "web"),
            ("x-hub-signature-256", "sha256=nope"),
            ("user-agent", "hubdouble"),
            ("content-type", "application/x-www-form-urlencoded"),
        ] {
            let mut broken = headers.clone();
            broken.insert(name, bad.parse().unwrap());
            assert!(webhook_delivery(&broken, ping).is_err(), "{name}");
        }
        let mut form = headers.clone();
        form.insert(
            "content-type",
            "application/x-www-form-urlencoded".parse().unwrap(),
        );
        let encoded: String = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("payload", std::str::from_utf8(ping).unwrap())
            .finish();
        assert_eq!(webhook_delivery(&form, encoded.as_bytes()), Ok(()));
        let mut unsigned = headers.clone();
        unsigned.remove("x-hub-signature");
        assert!(webhook_delivery(&unsigned, ping).is_err());
        assert!(webhook_delivery(&headers, br#"{"zen": 1}"#).is_err());
    }

    #[test]
    fn a_ping_payload_is_checked_against_octokit() {
        let ping = json!({
            "zen": "Keep it logically awesome.", "hook_id": 1,
            "hook": {"type": "App", "id": 1, "name": "web", "active": true, "events": ["push"],
                     "config": {"content_type": "json", "insecure_ssl": "0", "url": "http://r/webhook"},
                     "updated_at": "2026-01-01T00:00:00Z", "created_at": "2026-01-01T00:00:00Z",
                     "app_id": 1, "deliveries_url": "http://d", "url": "http://h",
                     "ping_url": "http://p"}
        });
        assert_eq!(webhook_payload("ping", None, &ping), Ok(()));
        let errors = webhook_payload("ping", None, &json!({"zen": 1})).unwrap_err();
        assert_ne!(errors, Vec::<String>::new());
    }
}
