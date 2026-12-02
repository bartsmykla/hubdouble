use hubdouble_admin::{Registrar, SeedCtx};
use hubdouble_model::{ApiError, FieldError};
use hubdouble_rest::{Ctx, Reply};
use hubdouble_store::Table;
use serde_json::{Map, Value, json};

const LISTS: [&str; 16] = [
    "ssh_keys",
    "hooks",
    "github_enterprise_importer",
    "web",
    "shared_ingress",
    "api",
    "git",
    "packages",
    "pages",
    "importer",
    "actions",
    "actions_macos",
    "codespaces",
    "dependabot",
    "copilot",
    "commit_signing_keys",
];
const FINGERPRINTS: [&str; 4] = ["SHA256_RSA", "SHA256_DSA", "SHA256_ECDSA", "SHA256_ED25519"];
const DOMAIN_LISTS: [&str; 6] = [
    "website",
    "codespaces",
    "copilot",
    "packages",
    "storage",
    "actions",
];
const INBOUND_LISTS: [&str; 2] = ["full_domains", "wildcard_domains"];

#[derive(Clone, Default)]
pub(crate) struct Overviews {
    set: Map<String, Value>,
}

impl Table for Overviews {}

pub(crate) fn register(r: &mut Registrar<'_>) {
    r.store.register_table::<Overviews>();
    r.admin.kind("meta", seed);
}

fn refused(field: &str, code: &str, message: String) -> ApiError {
    ApiError::unprocessable(message).with_error(FieldError {
        resource: "Meta".to_owned(),
        field: field.to_owned(),
        code: code.to_owned(),
        message: None,
        value: None,
    })
}

fn invalid(field: &str, expected: &str) -> ApiError {
    refused(field, "invalid", format!("{field} must be {expected}"))
}

fn strings(field: &str, value: &Value) -> Result<(), ApiError> {
    match value.as_array() {
        Some(items) if items.iter().all(Value::is_string) => Ok(()),
        _ => Err(invalid(field, "a list of strings")),
    }
}

fn object<'a>(field: &str, value: &'a Value) -> Result<&'a Map<String, Value>, ApiError> {
    value.as_object().ok_or_else(|| invalid(field, "a mapping"))
}

fn unknown(field: &str) -> ApiError {
    refused(
        field,
        "unprocessable",
        format!("{field} is not a field of the meta information"),
    )
}

fn check_domains(value: &Value) -> Result<(), ApiError> {
    for (name, value) in object("domains", value)? {
        match name.as_str() {
            name if DOMAIN_LISTS.contains(&name) => strings(name, value)?,
            "actions_inbound" => {
                for (list, value) in object(name, value)? {
                    if !INBOUND_LISTS.contains(&list.as_str()) {
                        return Err(unknown(list));
                    }
                    strings(list, value)?;
                }
            }
            "artifact_attestations" => {
                for (part, value) in object(name, value)? {
                    match part.as_str() {
                        "trust_domain" if value.is_string() => {}
                        "trust_domain" => return Err(invalid(part, "a string")),
                        "services" => strings(part, value)?,
                        _ => return Err(unknown(part)),
                    }
                }
            }
            _ => return Err(unknown(name)),
        }
    }
    Ok(())
}

fn known(name: &str) -> bool {
    matches!(
        name,
        "verifiable_password_authentication" | "ssh_key_fingerprints" | "domains"
    ) || LISTS.contains(&name)
}

fn check(name: &str, value: &Value) -> Result<(), ApiError> {
    match name {
        "verifiable_password_authentication" if value.is_boolean() => Ok(()),
        "verifiable_password_authentication" => Err(invalid(name, "a boolean")),
        "ssh_key_fingerprints" => {
            for (kind, value) in object(name, value)? {
                if !FINGERPRINTS.contains(&kind.as_str()) {
                    return Err(unknown(kind));
                }
                if !value.is_string() {
                    return Err(invalid(kind, "a string"));
                }
            }
            Ok(())
        }
        "domains" => check_domains(value),
        name if LISTS.contains(&name) => strings(name, value),
        _ => Err(unknown(name)),
    }
}

fn seed(ctx: &mut SeedCtx<'_>, body: Value) -> Result<(), ApiError> {
    let Value::Object(fields) = body else {
        return Err(invalid("meta", "a mapping"));
    };
    for (name, value) in &fields {
        if !value.is_null() {
            check(name, value)?;
        } else if !known(name) {
            return Err(unknown(name));
        }
    }
    let mut table = ctx.tx.table_mut::<Overviews>();
    let set = &mut table.get_mut().set;
    for (name, value) in fields {
        if value.is_null() {
            set.remove(&name);
        } else {
            set.insert(name, value);
        }
    }
    Ok(())
}

pub(crate) fn get(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let set = &ctx.tx().table::<Overviews>().set;
    let mut overview = Map::new();
    overview.insert(
        "verifiable_password_authentication".to_owned(),
        json!(false),
    );
    overview.insert("ssh_key_fingerprints".to_owned(), json!({}));
    for name in LISTS {
        if !matches!(
            name,
            "shared_ingress" | "dependabot" | "commit_signing_keys"
        ) {
            overview.insert(name.to_owned(), json!([]));
        }
    }
    if !set.contains_key("commit_signing_keys") {
        let key = ctx
            .git()
            .web_flow_public_key()
            .map_err(|e| ApiError::internal(e.to_string()))?;
        overview.insert("commit_signing_keys".to_owned(), json!([key]));
    }
    overview.insert(
        "domains".to_owned(),
        json!({
            "website": [],
            "codespaces": [],
            "copilot": [],
            "packages": [],
            "actions": [],
            "actions_inbound": {"full_domains": [], "wildcard_domains": []},
            "artifact_attestations": {"trust_domain": "", "services": []},
        }),
    );
    for (name, value) in set {
        let no_ranges = name == "shared_ingress" && value.as_array().is_some_and(Vec::is_empty);
        if !no_ranges {
            overview.insert(name.clone(), value.clone());
        }
    }
    Reply::json(&overview)
}
