use hubdouble_model::ApiError;
use hubdouble_rest::{Ctx, Reply};
use serde::Serialize;

const DOCS: &str =
    "https://docs.github.com/rest/codes-of-conduct/codes-of-conduct#get-a-code-of-conduct";

struct Code {
    key: &'static str,
    name: &'static str,
    listed: bool,
    body: &'static str,
}

const CODES: [Code; 3] = [
    Code {
        key: "django",
        name: "Django",
        listed: true,
        body: include_str!("../data/codes_of_conduct/django.md"),
    },
    Code {
        key: "contributor_covenant",
        name: "Contributor Covenant",
        listed: true,
        body: include_str!("../data/codes_of_conduct/contributor_covenant.md"),
    },
    Code {
        key: "citizen_code_of_conduct",
        name: "Citizen Code Of Conduct",
        listed: false,
        body: include_str!("../data/codes_of_conduct/citizen_code_of_conduct.md"),
    },
];

#[derive(Serialize)]
struct Rendered {
    key: &'static str,
    name: &'static str,
    html_url: Option<&'static str>,
    url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    body: Option<&'static str>,
}

fn render(ctx: &Ctx<'_>, code: &Code, body: bool) -> Rendered {
    Rendered {
        key: code.key,
        name: code.name,
        html_url: None,
        url: format!("{}/codes_of_conduct/{}", ctx.urls().api, code.key),
        body: body.then_some(code.body),
    }
}

pub(crate) fn list(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let listed: Vec<Rendered> = CODES
        .iter()
        .filter(|code| code.listed)
        .map(|code| render(ctx, code, false))
        .collect();
    Reply::json(&listed)
}

pub(crate) fn get(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let key = ctx.param("key")?;
    let code = CODES
        .iter()
        .find(|code| code.key == key)
        .ok_or_else(|| ApiError::not_found().with_docs(DOCS))?;
    Reply::json(&render(ctx, code, true))
}
