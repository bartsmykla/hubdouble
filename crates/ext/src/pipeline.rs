use std::future::poll_fn;
use std::net::IpAddr;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::pin;
use std::sync::Arc;
use std::task::Poll;

use bytes::Bytes;
use http::header::{CONTENT_TYPE, HeaderName, HeaderValue};
use http::{HeaderMap, Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, LengthLimitError, Limited};
use hubdouble_model::{ApiError, Clock};
use hyper::body::Incoming;
use serde_json::{Value, json};

use crate::body::ExtBody;
use crate::catalog::GitHubCatalog;
use crate::config::{ExtConfig, ExtensionInfo, Readiness};
use crate::error::ExtError;
use crate::extension::{EnvLookup, ExtSeedCtx, Extension, ResetCommit, SeedEntry};
use crate::faults::{FaultQuery, FaultSpec, FaultTable, MatchedFault};
use crate::http::{
    ExtAdminRequest, ExtAdminResponse, ExtReply, ExtReplyBody, ExtRequest, JSON_CONTENT_TYPE,
    TEXT_CONTENT_TYPE, admin_empty_response, admin_error_response, admin_json_response,
    parse_json_body,
};
use crate::log::{ExtLog, ExtLogRecord, ExtLogSink, ExtMetrics, LogGone, MetricsSnapshot};
use crate::query::Query;
use crate::seed::{expand_env, parse_seed_file};

/// A mounted extension together with its shared HTTP pipeline, fault table, request log and
/// runtime metrics.
pub struct MountedExtension {
    ext: Arc<dyn Extension>,
    config: ExtConfig,
    clock: Arc<dyn Clock>,
    github: Arc<dyn GitHubCatalog>,
    faults: Arc<FaultTable>,
    log: Arc<ExtLog>,
    sink: Option<ExtLogSink>,
    metrics: ExtMetrics,
}

impl MountedExtension {
    #[must_use]
    pub fn new(
        ext: Arc<dyn Extension>,
        config: ExtConfig,
        clock: Arc<dyn Clock>,
        github: Arc<dyn GitHubCatalog>,
        sink: Option<ExtLogSink>,
    ) -> MountedExtension {
        MountedExtension {
            ext,
            config,
            clock,
            github,
            faults: Arc::new(FaultTable::new()),
            log: Arc::new(ExtLog::default()),
            sink,
            metrics: ExtMetrics::default(),
        }
    }

    #[must_use]
    pub fn name(&self) -> &'static str {
        self.config.name
    }

    #[must_use]
    pub fn info(&self) -> ExtensionInfo {
        self.ext.info()
    }

    #[must_use]
    pub fn config(&self) -> &ExtConfig {
        &self.config
    }

    #[must_use]
    pub fn readiness(&self) -> Readiness {
        self.ext.readiness()
    }

    #[must_use]
    pub fn faults(&self) -> &Arc<FaultTable> {
        &self.faults
    }

    #[must_use]
    pub fn log(&self) -> &Arc<ExtLog> {
        &self.log
    }

    #[must_use]
    pub fn metrics(&self) -> MetricsSnapshot {
        self.metrics.snapshot()
    }

    #[must_use]
    pub fn status_json(&self) -> Value {
        let info = self.info();
        let ready = self.readiness();
        json!({
            "name": info.name,
            "description": info.description,
            "enabled": true,
            "addr": self.config.addr.to_string(),
            "base_url": self.config.base_url,
            "default_port": info.default_port,
            "readiness": ready,
            "seed_kinds": info.seed_kinds,
            "operations": info.operations,
            "metrics": self.metrics.snapshot(),
        })
    }

    /// Loads combined seed entries from `shared_entries` (already expanded from `HUBDOUBLE_SEED`)
    /// plus `config.seed` (`HUBDOUBLE_EXT_<NAME>_SEED`, if configured), sorting by the extension's
    /// declared `seed_kinds` order before calling [`Extension::load_seed`].
    ///
    /// # Errors
    ///
    /// [`ExtError::Seed`] when reading, parsing, expanding or applying seed entries fails.
    pub fn load_seed(
        &self,
        shared_entries: Vec<SeedEntry>,
        env: &EnvLookup<'_>,
    ) -> Result<(), ExtError> {
        let prepared = self.prepare_seed(shared_entries, env)?;
        self.apply_prepared_seed(prepared, env, self.github.as_ref())
    }

    /// Reads, parses, expands, and sorts any per-extension seed file together with
    /// `shared_entries` without acquiring any store lock.
    ///
    /// # Errors
    ///
    /// [`ExtError::Seed`] when reading, parsing, or expanding the per-extension seed file fails.
    pub fn prepare_seed(
        &self,
        mut shared_entries: Vec<SeedEntry>,
        env: &EnvLookup<'_>,
    ) -> Result<Vec<SeedEntry>, ExtError> {
        let kinds = self.ext.info().seed_kinds;
        if let Some(path) = &self.config.seed {
            let text = std::fs::read_to_string(path).map_err(|e| {
                ExtError::seed(ApiError::unprocessable(format!(
                    "seed {}: {e}",
                    path.display()
                )))
            })?;
            let raw = parse_seed_file(path, &text)?;
            let label = path.display();
            for (i, val) in raw.into_iter().enumerate() {
                let position = i + 1;
                let Value::Object(mut map) = val else {
                    return Err(ExtError::seed(ApiError::unprocessable(format!(
                        "seed {label} entry {position} (?): an entry is a mapping"
                    ))));
                };
                let Some(Value::String(name)) = map.remove("kind") else {
                    return Err(ExtError::seed(ApiError::unprocessable(format!(
                        "seed {label} entry {position} (?): kind is missing"
                    ))));
                };
                let Some(&kind) = kinds.iter().find(|&&k| k == name) else {
                    return Err(ExtError::seed(ApiError::unprocessable(format!(
                        "seed {label} entry {position} ({name}): not a seed kind of extension {}",
                        self.name()
                    ))));
                };
                let mut body = Value::Object(map);
                expand_env(&mut body, env).map_err(|mut e| {
                    e.message = format!("seed {label} entry {position} ({kind}): {}", e.message);
                    ExtError::seed(e)
                })?;
                shared_entries.push(SeedEntry {
                    position,
                    kind,
                    body,
                });
            }
        }
        shared_entries.sort_by_key(|e| {
            kinds
                .iter()
                .position(|&k| k == e.kind)
                .unwrap_or(usize::MAX)
        });
        Ok(shared_entries)
    }

    /// Applies entries returned by [`MountedExtension::prepare_seed`] against `github`, catching
    /// panics inside [`Extension::load_seed`].
    ///
    /// # Errors
    ///
    /// [`ExtError::Seed`] when applying or validating entries fails.
    pub fn apply_prepared_seed(
        &self,
        entries: Vec<SeedEntry>,
        env: &EnvLookup<'_>,
        github: &dyn GitHubCatalog,
    ) -> Result<(), ExtError> {
        let ctx = ExtSeedCtx {
            clock: self.clock.as_ref(),
            env,
            github,
        };
        catch_unwind(AssertUnwindSafe(|| self.ext.load_seed(entries, &ctx))).unwrap_or_else(|_| {
            Err(ExtError::seed(ApiError::internal(
                "Applying the seed panicked",
            )))
        })
    }

    /// Finalizes the staged seed snapshot once all sibling services have loaded cleanly.
    pub fn commit_seed(&self) {
        self.ext.commit_seed();
    }

    /// Reverts the last [`MountedExtension::apply_prepared_seed`] when another service's seed
    /// fails.
    pub fn rollback_seed(&self) {
        self.ext.rollback_seed();
    }

    /// Prepares a reset without mutating state yet, catching panics in
    /// [`Extension::prepare_reset`].
    ///
    /// # Errors
    ///
    /// [`ExtError`] when preparation fails or panics.
    pub fn prepare_reset(&self) -> Result<ResetCommit, ExtError> {
        catch_unwind(AssertUnwindSafe(|| self.ext.prepare_reset())).unwrap_or_else(|_| {
            Err(ExtError::admin(ApiError::internal(
                "Preparing extension reset panicked",
            )))
        })
    }

    /// Clears this extension's request log and invalidates prior cursors.
    pub fn reset_log(&self) {
        self.log.reset();
    }

    /// Resets the extension to its post-seed snapshot and resets its request log.
    ///
    /// # Errors
    ///
    /// [`ExtError`] when the extension's reset fails.
    pub fn reset(&self) -> Result<(), ExtError> {
        let commit = self.prepare_reset()?;
        commit();
        self.log.reset();
        Ok(())
    }

    /// Runs the extension's shutdown hook.
    pub async fn shutdown(&self) {
        self.ext.shutdown().await;
    }

    /// Serves one incoming Hyper request on this extension's TCP listener.
    pub async fn handle_http(&self, req: Request<Incoming>, peer: IpAddr) -> Response<ExtBody> {
        let (parts, body) = req.into_parts();
        let path = parts.uri.path().to_owned();
        if self.ext.info().expose_health_probes {
            if path == "/healthz" {
                return plain_response(StatusCode::OK, "ok");
            }
            if path == "/readyz" {
                return match self.readiness() {
                    Readiness::Ready => plain_response(StatusCode::OK, "ok"),
                    Readiness::NotReady { reason } => {
                        plain_response(StatusCode::SERVICE_UNAVAILABLE, &reason)
                    }
                };
            }
        }
        let body = match Limited::new(body, self.config.max_body_bytes)
            .collect()
            .await
        {
            Ok(collected) => collected.to_bytes(),
            Err(e) if e.downcast_ref::<LengthLimitError>().is_some() => {
                let status = StatusCode::PAYLOAD_TOO_LARGE;
                let op = self.ext.operation_id(&parts.method, &path);
                let query = parts.uri.query().map(str::to_owned);
                self.record_request(&parts.method, path, query, op, None, status, None);
                return json_error_body(status, "payload_too_large", "Payload Too Large");
            }
            Err(_) => {
                let status = StatusCode::BAD_REQUEST;
                let op = self.ext.operation_id(&parts.method, &path);
                let query = parts.uri.query().map(str::to_owned);
                self.record_request(&parts.method, path, query, op, None, status, None);
                return json_error_body(
                    status,
                    "invalid_request",
                    "Problems reading the request body",
                );
            }
        };
        let raw_query = parts.uri.query().map(str::to_owned);
        let query = Query::parse(raw_query.as_deref().unwrap_or(""));
        self.handle_request(ExtRequest {
            method: parts.method,
            path,
            raw_query,
            query,
            headers: parts.headers,
            body,
            peer,
        })
        .await
    }

    /// Drives the full extension pipeline (health probes, faults, `catch_unwind`, logging) for an
    /// in-memory [`ExtRequest`]. Useful for zero-socket unit tests.
    pub async fn handle_request(&self, req: ExtRequest) -> Response<ExtBody> {
        if self.ext.info().expose_health_probes {
            if req.path == "/healthz" {
                return plain_response(StatusCode::OK, "ok");
            }
            if req.path == "/readyz" {
                return match self.readiness() {
                    Readiness::Ready => plain_response(StatusCode::OK, "ok"),
                    Readiness::NotReady { reason } => {
                        plain_response(StatusCode::SERVICE_UNAVAILABLE, &reason)
                    }
                };
            }
        }
        let operation_id = self.ext.operation_id(&req.method, &req.path);

        let matched_fault = self.faults.take(&FaultQuery {
            method: req.method.as_str(),
            path: &req.path,
            operation: operation_id,
            query: &req.query,
        });
        if let Some(fault) = &matched_fault
            && !fault.delay.is_zero()
        {
            tokio::time::sleep(fault.delay).await;
        }

        match matched_fault {
            Some(fault) if fault.replaces_response() => {
                let id = fault.id;
                let head = req.method == Method::HEAD;
                let response = build_fault_response(fault, head);
                self.record_request(
                    &req.method,
                    req.path,
                    req.raw_query,
                    operation_id,
                    None,
                    response.status(),
                    Some(id),
                );
                response
            }
            transform => {
                let method = req.method.clone();
                let path = req.path.clone();
                let raw_query = req.raw_query.clone();
                let reply = invoke_handle(self.ext.as_ref(), req).await;
                let fault_id = transform.as_ref().map(|f| f.id);
                let (status, actor, response) =
                    apply_transform_and_build(reply, transform, method == Method::HEAD);
                self.record_request(
                    &method,
                    path,
                    raw_query,
                    operation_id,
                    actor,
                    status,
                    fault_id,
                );
                response
            }
        }
    }

    /// Handles an authenticated admin request under `/_hubdouble/extensions/{name}/...`.
    pub async fn handle_admin(
        &self,
        method: Method,
        subpath: &[String],
        query: Query,
        headers: HeaderMap,
        body: Bytes,
    ) -> ExtAdminResponse {
        let parts: Vec<&str> = subpath.iter().map(String::as_str).collect();
        match (&method, parts.as_slice()) {
            (&Method::GET, []) => admin_json_response(StatusCode::OK, &self.status_json()),
            (&Method::POST, ["reset"]) => {
                if !query.is_empty() {
                    let req = ExtAdminRequest {
                        method,
                        subpath: subpath.to_vec(),
                        query,
                        headers,
                        body,
                        github: Arc::clone(&self.github),
                        clock: Arc::clone(&self.clock),
                    };
                    let resp = invoke_admin(self.ext.as_ref(), req).await;
                    if resp.status() != StatusCode::NOT_FOUND {
                        if resp.status().is_success() {
                            self.log.reset();
                        }
                        return resp;
                    }
                }
                match self.reset() {
                    Ok(()) => admin_empty_response(),
                    Err(e) => admin_error_response(&e.into_api_error()),
                }
            }
            (&Method::GET, ["log"]) => self.admin_log_since(&query),
            (&Method::GET, ["log", "wait"]) => self.admin_log_wait(&query).await,
            (&Method::GET, ["faults"]) => admin_json_response(StatusCode::OK, &self.faults.list()),
            (&Method::DELETE, ["faults"]) => {
                self.faults.clear();
                admin_empty_response()
            }
            (&Method::DELETE, ["faults", raw_id]) => match raw_id.parse::<u64>() {
                Ok(id) if self.faults.remove(id) => admin_empty_response(),
                Ok(_) | Err(_) => admin_error_response(&ApiError::not_found()),
            },
            (&Method::POST, ["faults"]) => {
                let parsed = parse_json_body(&body).and_then(|v| {
                    serde_json::from_value::<FaultSpec>(v)
                        .map_err(|e| ApiError::unprocessable(e.to_string()))
                });
                match parsed.and_then(|spec| self.faults.add(spec)) {
                    Ok(id) => admin_json_response(StatusCode::CREATED, &json!({ "id": id })),
                    Err(e) => admin_error_response(&e),
                }
            }
            (&Method::POST, [kind]) if self.ext.info().seed_kinds.contains(kind) => {
                self.apply_admin_kind_http(kind, &body)
            }
            _ => {
                let req = ExtAdminRequest {
                    method,
                    subpath: subpath.to_vec(),
                    query,
                    headers,
                    body,
                    github: Arc::clone(&self.github),
                    clock: Arc::clone(&self.clock),
                };
                invoke_admin(self.ext.as_ref(), req).await
            }
        }
    }

    /// Applies one seed object through the admin API (`POST /_hubdouble/{kind}` or
    /// `POST /_hubdouble/extensions/{name}/{kind}`).
    #[must_use]
    pub fn apply_admin_kind_http(&self, kind: &str, body: &[u8]) -> ExtAdminResponse {
        let value = match parse_json_body(body) {
            Ok(Value::Object(map)) => Value::Object(map),
            Ok(_) => {
                return admin_error_response(&ApiError::unprocessable("The body is a JSON object"));
            }
            Err(e) => return admin_error_response(&e),
        };
        let empty_env = |_: &str| None;
        let ctx = ExtSeedCtx {
            clock: self.clock.as_ref(),
            env: &empty_env,
            github: self.github.as_ref(),
        };
        let result = catch_unwind(AssertUnwindSafe(|| {
            self.ext.apply_admin_kind(kind, value, &ctx)
        }))
        .unwrap_or_else(|_| Err(ExtError::admin(ApiError::internal("Internal Server Error"))));
        match result {
            Ok(created) => admin_json_response(StatusCode::CREATED, &created),
            Err(e) => admin_error_response(&e.into_api_error()),
        }
    }

    fn admin_log_since(&self, query: &Query) -> ExtAdminResponse {
        let after = match parse_cursor(query) {
            Ok(a) => a,
            Err(e) => return admin_error_response(&e),
        };
        match self.log.since(after) {
            Ok((entries, cursor)) => admin_json_response(
                StatusCode::OK,
                &json!({ "entries": entries, "cursor": cursor }),
            ),
            Err(LogGone) => {
                admin_error_response(&ApiError::new(410, "The cursor is older than the log"))
            }
        }
    }

    async fn admin_log_wait(&self, query: &Query) -> ExtAdminResponse {
        let after = match parse_cursor(query) {
            Ok(a) => a,
            Err(e) => return admin_error_response(&e),
        };
        let patterns: Vec<String> = query.all("match").map(str::to_owned).collect();
        match self.log.wait(after, &patterns).await {
            Ok(entry) => admin_json_response(StatusCode::OK, &entry),
            Err(LogGone) => {
                admin_error_response(&ApiError::new(410, "The cursor is older than the log"))
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "forwards request metadata into metrics, extension log, and shared sink"
    )]
    fn record_request(
        &self,
        method: &Method,
        path: String,
        query: Option<String>,
        operation_id: &'static str,
        actor: Option<String>,
        status: StatusCode,
        fault_id: Option<u64>,
    ) {
        let code = status.as_u16();
        self.metrics.record(code, fault_id.is_some());
        if let Some(sink) = &self.sink {
            sink(&ExtLogRecord {
                service: self.name(),
                method: method.as_str(),
                path: &path,
                operation_id,
                actor: actor.as_deref(),
                status: code,
            });
        }
        self.log.record_owned(
            self.clock.now(),
            method.as_str().to_owned(),
            path,
            query,
            operation_id,
            actor,
            code,
            fault_id,
        );
    }
}

fn parse_cursor(query: &Query) -> Result<Option<u64>, ApiError> {
    query
        .get("after")
        .map(|a| {
            a.parse::<u64>()
                .map_err(|_| ApiError::unprocessable("after is not a log cursor"))
        })
        .transpose()
}

fn plain_response(status: StatusCode, text: &str) -> Response<ExtBody> {
    let mut response = Response::new(ExtBody::full(Bytes::copy_from_slice(text.as_bytes())));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static(TEXT_CONTENT_TYPE));
    response
}

fn json_error_body(status: StatusCode, error: &str, message: &str) -> Response<ExtBody> {
    let body = json!({ "error": error, "message": message }).to_string();
    let mut response = Response::new(ExtBody::full(Bytes::from(body)));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static(JSON_CONTENT_TYPE));
    response
}

fn apply_headers(headers: &mut HeaderMap, extra: &[(String, String)]) {
    for (name, value) in extra {
        if let (Ok(n), Ok(v)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) {
            headers.insert(n, v);
        }
    }
}

fn build_fault_response(fault: MatchedFault, head: bool) -> Response<ExtBody> {
    let status = fault
        .status
        .and_then(|s| StatusCode::from_u16(s).ok())
        .unwrap_or(StatusCode::OK);
    let raw = fault.body.unwrap_or_default();
    let mut headers = HeaderMap::new();
    if !raw.is_empty() {
        headers.insert(CONTENT_TYPE, HeaderValue::from_static(JSON_CONTENT_TYPE));
    }
    apply_headers(&mut headers, &fault.headers);
    let body = frame_body(
        ExtReplyBody::Bytes(raw),
        fault.truncate_bytes,
        fault.abort_after_bytes,
        head,
    );
    let mut response = Response::new(body);
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    response
}

fn apply_transform_and_build(
    reply: ExtReply,
    transform: Option<MatchedFault>,
    head: bool,
) -> (StatusCode, Option<String>, Response<ExtBody>) {
    let ExtReply {
        status,
        mut headers,
        body,
        actor,
    } = reply;
    let (truncate_bytes, abort_after_bytes) = match transform {
        Some(f) => {
            apply_headers(&mut headers, &f.headers);
            (f.truncate_bytes, f.abort_after_bytes)
        }
        None => (None, None),
    };
    let body = frame_body(body, truncate_bytes, abort_after_bytes, head);
    let mut response = Response::new(body);
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    (status, actor, response)
}

fn frame_body(
    body: ExtReplyBody,
    truncate_bytes: Option<usize>,
    abort_after_bytes: Option<usize>,
    head: bool,
) -> ExtBody {
    if head {
        return ExtBody::empty();
    }
    match body {
        ExtReplyBody::Bytes(full) => {
            if let Some(abort_at) = abort_after_bytes {
                let declared_len = u64::try_from(full.len()).unwrap_or(u64::MAX);
                let prefix = full.slice(..full.len().min(abort_at));
                return ExtBody::aborted(prefix, declared_len);
            }
            if let Some(limit) = truncate_bytes {
                return ExtBody::full(full.slice(..full.len().min(limit)));
            }
            ExtBody::full(full)
        }
        ExtReplyBody::Chunks(chunks) => {
            let ext_body = ExtBody::chunks(chunks);
            if let Some(abort_at) = abort_after_bytes {
                return ext_body.abort_stream_after(abort_at);
            }
            if let Some(limit) = truncate_bytes {
                return ext_body.truncate(limit);
            }
            ext_body
        }
        ExtReplyBody::Stream(stream) => {
            let ext_body = ExtBody::stream(stream);
            if let Some(abort_at) = abort_after_bytes {
                return ext_body.abort_stream_after(abort_at);
            }
            if let Some(limit) = truncate_bytes {
                return ext_body.truncate(limit);
            }
            ext_body
        }
    }
}

async fn invoke_handle(ext: &dyn Extension, req: ExtRequest) -> ExtReply {
    match catch_unwind(AssertUnwindSafe(|| ext.handle(req))) {
        Ok(fut) => run_catching_panics(fut).await,
        Err(_) => ExtReply::json(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({ "error": "internal_error", "message": "Internal Server Error" }),
        ),
    }
}

async fn invoke_admin(ext: &dyn Extension, req: ExtAdminRequest) -> ExtAdminResponse {
    match catch_unwind(AssertUnwindSafe(|| ext.handle_admin(req))) {
        Ok(fut) => run_admin_catching_panics(fut).await,
        Err(_) => admin_error_response(&ApiError::internal("Internal Server Error")),
    }
}

async fn run_catching_panics(fut: crate::extension::ExtFuture<ExtReply>) -> ExtReply {
    let mut pinned = pin!(fut);
    poll_fn(|cx| {
        catch_unwind(AssertUnwindSafe(|| pinned.as_mut().poll(cx))).unwrap_or_else(|_| {
            Poll::Ready(ExtReply::json(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({ "error": "internal_error", "message": "Internal Server Error" }),
            ))
        })
    })
    .await
}

async fn run_admin_catching_panics(
    fut: crate::extension::ExtFuture<ExtAdminResponse>,
) -> ExtAdminResponse {
    let mut pinned = pin!(fut);
    poll_fn(|cx| {
        catch_unwind(AssertUnwindSafe(|| pinned.as_mut().poll(cx))).unwrap_or_else(|_| {
            Poll::Ready(admin_error_response(&ApiError::internal(
                "Internal Server Error",
            )))
        })
    })
    .await
}
