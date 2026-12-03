use hubdouble_hooks::{AppHookConfig, AppHookConfigs, ContentType};
use hubdouble_model::{ApiError, FieldError, Webhook};
use hubdouble_rest::{Ctx, Registry, Reply};
use hubdouble_store::Apps;
use serde::Deserialize;
use serde_json::Value;

use crate::{APP, app, web_url};

pub(crate) fn register(registry: &mut Registry) {
    registry.handle("apps/get-webhook-config-for-app", APP, get);
    registry.handle("apps/update-webhook-config-for-app", APP, update);
}

fn get(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let app = app(ctx)?;
    let config = AppHookConfig::of(ctx.tx(), app.id);
    Reply::json(&config.render(app.webhook.as_ref()))
}

#[derive(Deserialize)]
struct Body {
    url: Option<String>,
    content_type: Option<String>,
    secret: Option<String>,
    insecure_ssl: Option<Value>,
}

fn invalid(field: &str, message: &str) -> ApiError {
    ApiError::unprocessable("Validation Failed").with_error(FieldError {
        resource: "Hook".to_owned(),
        field: field.to_owned(),
        code: "custom".to_owned(),
        message: Some(message.to_owned()),
        value: None,
    })
}

fn update(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let mut app = app(ctx)?.clone();
    let body: Body = ctx.body()?;
    let mut config = AppHookConfig::of(ctx.tx(), app.id);
    let mut hook = app.webhook.clone().unwrap_or(Webhook {
        url: String::new(),
        secret: None,
        active: false,
    });
    if let Some(url) = body.url {
        if !web_url(&url) {
            return Err(invalid("url", "Config url is not a valid URL"));
        }
        hook.url = url;
    }
    if let Some(content_type) = body.content_type {
        config.content_type = ContentType::parse(&content_type)
            .ok_or_else(|| invalid("content_type", "Config content_type must be json or form"))?;
    }
    if let Some(secret) = body.secret {
        hook.secret = Some(secret).filter(|s| !s.is_empty());
    }
    if let Some(ssl) = body.insecure_ssl {
        config.insecure_ssl = match ssl {
            Value::String(s) if s == "0" => false,
            Value::String(s) if s == "1" => true,
            Value::Number(n) if n.as_f64() == Some(0.0) => false,
            Value::Number(n) if n.as_f64() == Some(1.0) => true,
            _ => {
                return Err(invalid(
                    "insecure_ssl",
                    "Config insecure_ssl must be 0 or 1",
                ));
            }
        };
    }
    let webhook =
        (!hook.url.is_empty() || hook.secret.is_some() || app.webhook.is_some()).then_some(hook);
    let config_changed = config != AppHookConfig::of(ctx.tx(), app.id);
    let tx = ctx.tx_mut()?;
    let hook_changed = webhook != app.webhook;
    let changed = hook_changed || config_changed;
    if hook_changed {
        app.webhook = webhook;
        tx.table_mut::<Apps>().replace(app.clone())?;
    }
    let mut configs = tx.table_mut::<AppHookConfigs>();
    if config == AppHookConfig::default_for(app.id) {
        configs.remove(app.id);
    } else {
        configs.replace(config)?;
    }
    if changed && app.webhook.as_ref().is_some_and(|w| w.active) {
        hubdouble_hooks::ping(tx, app.id);
    }
    Reply::json(&config.render(app.webhook.as_ref()))
}
