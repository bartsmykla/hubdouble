# Service Double Extensions

`hubdouble` can run sibling third-party service doubles inside the same static binary alongside the GitHub API double. All extensions are **disabled at runtime by default**: pure-GitHub deployments bind only `HUBDOUBLE_ADDR`, allocate zero extension state, and incur zero hot-path overhead.

Run `hubdouble extensions` to list the extensions compiled into the binary, their default ports, seed kinds, and operation IDs.

## Enablement and configuration

| Variable | Default | Effect |
| --- | --- | --- |
| `HUBDOUBLE_EXTENSIONS` | Unset | Comma-separated extension names to enable (for example `aikido`). Set to `none` to disable every extension even when per-extension address variables are present. Unknown or duplicate names fail at startup. |
| `HUBDOUBLE_EXT_<NAME>_ADDR` | `0.0.0.0:<default_port>` when enabled | Listen address (`:port` or `ip:port`). When `HUBDOUBLE_EXTENSIONS` is unset, setting `HUBDOUBLE_EXT_<NAME>_ADDR` enables `<name>`. Duplicate non-zero addresses across GitHub and extensions fail at startup. |
| `HUBDOUBLE_EXT_<NAME>_BASE_URL` | `http://localhost:<port>` | Advertised HTTP origin (`http://` or `https://`, trailing `/` stripped). |
| `HUBDOUBLE_EXT_<NAME>_SEED` | Unset | Optional YAML or JSON seed file for this extension, applied after any matching entries in `HUBDOUBLE_SEED`. |

Each enabled extension binds its own TCP listener and owns `/` cleanly (matching clients that configure a bare HTTP origin with no path prefix). `/readyz` on the GitHub listener returns `200` when GitHub and every enabled extension are ready, and `503` otherwise.

## Cargo features

The `hubdouble` binary enables `ext-aikido` by default (`default = ["ext-aikido"]`) so the published container image can enable Aikido via environment variables without rebuilding. Build with `--no-default-features` to compile a pure-GitHub binary with no extension implementations linked in (only the empty extension contract remains in `hubdouble-server`/`hubdouble-admin`, with zero extensions registered).

## Shared admin API (`/_hubdouble/extensions/*`)

Every admin endpoint requires `Authorization: Bearer <HUBDOUBLE_ADMIN_TOKEN>`.

| Method and path | Effect |
| --- | --- |
| `GET /_hubdouble/extensions` | Lists compiled extensions, whether each is enabled, listener address, base URL, readiness, seed kinds, operations, and request metrics. |
| `GET /_hubdouble/extensions/{name}` | Status, readiness, and metrics for one enabled extension. |
| `POST /_hubdouble/extensions/{name}/reset` | Restores `{name}` to its post-seed snapshot (preserving monotonic ID sequences and active unexpired tokens for seeded clients, matching GitHub reset semantics) and resets its request log. |
| `GET /_hubdouble/extensions/{name}/log` | Returns the extension's request ring buffer (`?after=<cursor>`). Returns `410` for expired cursors. |
| `GET /_hubdouble/extensions/{name}/log/wait` | Long-polls until a matching request arrives (`?after=<cursor>&match=...`). |
| `POST /_hubdouble/extensions/{name}/faults` | Adds a fault rule scoped to `{name}` (`201 {"id": n}`). |
| `GET /_hubdouble/extensions/{name}/faults` | Lists active fault rules and remaining counts. |
| `DELETE /_hubdouble/extensions/{name}/faults` | Clears every fault rule for `{name}`. |
| `DELETE /_hubdouble/extensions/{name}/faults/{id}` | Removes one fault rule by ID. |
| `POST /_hubdouble/extensions/{name}/{kind}` | Creates one seed object dynamically (`POST /_hubdouble/{kind}` also works). |

`POST /_hubdouble/reset` resets GitHub and every enabled extension together in one coordinated step (preparing every extension first and holding GitHub's store write lock while extension commits run so callers cannot observe post-reset GitHub with pre-reset extension state). Requests on an extension listener are also forwarded to `/_hubdouble/log` with `"service": "<name>"`, sharing its 50,000-entry ring window with GitHub traffic (heavy extension traffic can therefore evict older GitHub cursors sooner; use `/_hubdouble/extensions/{name}/log` for an extension-isolated ring).

### Extension fault rules

Extension fault rules accept:

- Matchers: `method` (case-insensitive), `path` (glob with `*`), `operation` (extension operation ID), and `query` (map of exact query parameter values).
- Actions: `status` (`200..=599`), `body` (JSON value or raw string for malformed JSON), `body_fill_bytes` (generated JSON payload up to 64 MiB), `headers` (map of string values such as `Retry-After`), `delay_ms`, `truncate_bytes` (slices the response body to `N` bytes with valid HTTP framing), `abort_after_bytes` (writes `N` bytes then aborts the stream; advertises full `Content-Length` for fixed-size responses and uses chunked/unknown length for streaming responses), and `count` (positive integer match limit).

## Adding a new extension

1. Create `crates/ext-<name>/` depending only on `hubdouble-ext` and `hubdouble-model`.
2. Implement `ExtensionFactory` and `Extension`, keeping state inside `hubdouble_ext::ExtStore<S>` and accessing GitHub data only through the read-only `GitHubCatalog`. Follow the lock order `GitHubCatalog` -> `ExtStore`: resolve any `GitHubCatalog` queries before acquiring an `ExtStore` read or write lock so concurrent unified resets never deadlock.
3. Register the factory behind a Cargo feature in `crates/extensions/` and forward the feature in `crates/hubdouble/Cargo.toml`.
4. Add unit tests, criterion benchmarks, whole-server conformance tests in `crates/conformance/tests/ext_<name>.rs`, and a Kustomize `Component` under `deploy/kustomize/components/<name>/`.

## Shipped extensions

- [Aikido](aikido.md) (`aikido`, default port `8001`)
