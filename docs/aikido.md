# Aikido Extension

The `aikido` extension runs an in-memory Aikido Security REST API double on its own HTTP listener (default port `8001`).

## Configuration

Enable Aikido with `HUBDOUBLE_EXT_AIKIDO_ADDR=:8001` or `HUBDOUBLE_EXTENSIONS=aikido`.

| Variable | Default | Effect |
| --- | --- | --- |
| `HUBDOUBLE_EXT_AIKIDO_ADDR` | `0.0.0.0:8001` when enabled | Listen address (`:port` or `ip:port`). |
| `HUBDOUBLE_EXT_AIKIDO_BASE_URL` | `http://localhost:<port>` | Advertised Aikido origin (no path prefix). |
| `HUBDOUBLE_EXT_AIKIDO_SEED` | Unset | Optional YAML or JSON Aikido seed file, loaded in addition to any `aikido_*` entries in `HUBDOUBLE_SEED`. |
| `HUBDOUBLE_EXT_AIKIDO_TOKEN_TTL_SECONDS` | `3600` | Default access token TTL (`expires_in`). |
| `HUBDOUBLE_EXT_AIKIDO_CLIENT_ID` | Unset | Optional shortcut to register one OAuth client without a seed entry (requires `HUBDOUBLE_EXT_AIKIDO_CLIENT_SECRET`). |
| `HUBDOUBLE_EXT_AIKIDO_CLIENT_SECRET` | Unset | Secret paired with `HUBDOUBLE_EXT_AIKIDO_CLIENT_ID`. |

## HTTP API

| Method and path | Auth | Notes |
| --- | --- | --- |
| `POST /api/oauth/token` | HTTP Basic (`client_id:client_secret`) | Accepts both RFC 6749 §2.3.1 URL-encoded and raw HTTP Basic credentials, plus JSON `{"grant_type":"client_credentials"}` or `application/x-www-form-urlencoded` (also accepts `client_id`/`client_secret` form fields when Basic is absent). Returns `200` `{"access_token","token_type":"Bearer","expires_in"}`, `401` (`invalid_client`) on missing/wrong credentials, `400` (`unsupported_grant_type`) on unsupported or missing `grant_type`, and `400` (`invalid_request`) on malformed JSON. |
| `GET /api/public/v1/repositories/code` | Bearer token | Query: `page` (0-indexed, default `0`), `per_page` (default/max `200`), `filter_name` (case-insensitive substring match against `name`), `include_inactive` (`false` by default). Ascending ID order, multi-branch repos supported, out-of-range pages return `[]`. |
| `GET /api/public/v1/open-issue-groups` | Bearer token | Query: `filter_code_repo_id`, `page` (0-indexed, default `0`), `per_page` (default/max `100`), optional `filter_type`, `filter_severity`, `filter_group_status`. Emits `X-Has-Next-Page: true` or `false` on every `200` response. |
| `GET /api/public/v1/issues/export` | Bearer token | Query: `format` (`json`; other values return `400`), `filter_status` (comma-separated, e.g. `open`), `filter_code_repo_id`, optional `filter_group_id`, `filter_severity`, `filter_issue_type`. Lazily streams large exports (`> 256` rows) in bounded chunks outside the read lock. |
| `GET /queue` | None | Minimal HTML deep-link stub for `<origin>/queue?sidebarIssue=<id>`. Returns `200` when `sidebarIssue` is omitted or matches an existing issue/group, and `404` otherwise. |
| `GET /healthz`, `GET /readyz` | None | Extension liveness and readiness probes. |

## Seed kinds

Aikido seed kinds can live inside `HUBDOUBLE_SEED` (applied after GitHub kinds so `github_repo` resolves seeded GitHub repositories) or in `HUBDOUBLE_EXT_AIKIDO_SEED`. All string values support `{{env "NAME"}}`.

- **`aikido_oauth_client`**: `client_id`, `client_secret`, optional `token_ttl_seconds`, optional `tokens[]` (`{ token, expires_at? }`).
- **`aikido_code_repo`**: optional `id`, optional `github_repo: owner/name` (derives `name`, `project`, `provider="github"`, `url`, and `branch` from the seeded GitHub repository), explicit `name`, `project`, `provider`, `url`, `branch`, `active`.
- **`aikido_issue_group`**: optional `id`, `code_repo_id` or `code_repo` (`owner/name[@branch]`), `title`, `description`, `type` (`open_source`, `leaked_secret`, `malware`, `eol`, `license`, `sast`, `iac`, ...), `severity` (`critical`, `high`, `medium`, `low`, `info`, `unranked`, ...), `severity_score`, `group_status` (`open`, `pull_request_open`, `pull_request_merged`, ...), `status` (`open`, `closed`, `ignored`, `snoozed`), `how_to_fix`, `related_cve_ids`.
- **`aikido_issue`**: optional `id`, `group_id`, optional `code_repo_id`, optional `code_repo_branch_name`, optional `status`, `affected_file`, `affected_package`, `start_line`, `cve_id`, `installed_version`, `patched_versions`, `exploitability`.

See [examples/client-aikido.yaml](../examples/client-aikido.yaml) for a complete seed example.

## Aikido admin routes

In addition to the shared `/_hubdouble/extensions/aikido/{reset,log,log/wait,faults}` routes:

| Method and path | Effect |
| --- | --- |
| `GET /_hubdouble/extensions/aikido/state` | Inspect OAuth client IDs, active token count, code repos, issue groups, and issues. |
| `POST /_hubdouble/extensions/aikido/code-repos` | Create a code repository (`201`). |
| `PATCH /_hubdouble/extensions/aikido/code-repos/{id}` | Update fields of a code repository (`200`). |
| `DELETE /_hubdouble/extensions/aikido/code-repos/{id}` | Delete a code repository and cascade to its issue groups and issues (`204`). |
| `POST /_hubdouble/extensions/aikido/issue-groups` | Create an issue group (`201`). |
| `PATCH /_hubdouble/extensions/aikido/issue-groups/{id}` | Update an issue group (setting `status` cascades to child issues unless `cascade_issues: false`). |
| `DELETE /_hubdouble/extensions/aikido/issue-groups/{id}` | Delete an issue group and its issues (`204`). |
| `POST /_hubdouble/extensions/aikido/issues` | Create an issue (`201`). |
| `PATCH /_hubdouble/extensions/aikido/issues/{id}` | Update an issue (`null` clears nullable fields). |
| `DELETE /_hubdouble/extensions/aikido/issues/{id}` | Delete an issue (`204`). |
| `POST /_hubdouble/extensions/aikido/tokens/revoke` | Revoke one `token`, all tokens for a `client_id`, or all tokens (`{}`). |
| `POST /_hubdouble/extensions/aikido/reset?revoke_tokens=true` | Atomically resets Aikido state and revokes all active tokens (including seeded tokens). Newly minted tokens work normally afterwards, and a subsequent normal reset restores seeded `tokens[]`. Invalid `revoke_tokens` values or unknown query parameters return `422`. A normal `POST /_hubdouble/reset` or `POST /_hubdouble/extensions/aikido/reset` restores seeded state (including seeded `tokens[]`) and keeps active unexpired tokens for seeded clients while pruning expired tokens, matching GitHub's reset semantics. |

## Docker and Kubernetes

The standard container image compiles with `ext-aikido` included and keeps it disabled by default. To enable Aikido in Docker, set `HUBDOUBLE_EXT_AIKIDO_ADDR=:8001` and publish port `8001` (for example `-p 127.0.0.1:8000:8000 -p 127.0.0.1:8001:8001`).

Deploy GitHub + Aikido together on Kubernetes by first populating and applying copies of both Secret templates ([deploy/kubernetes/secret.yaml](../deploy/kubernetes/secret.yaml) for `hubdouble-secrets`, as in [docs/seed.md](seed.md), and [deploy/kustomize/components/aikido/secret.yaml](../deploy/kustomize/components/aikido/secret.yaml) for `hubdouble-aikido-secrets` with `HUBDOUBLE_AIKIDO_CLIENT_ID` and `HUBDOUBLE_AIKIDO_CLIENT_SECRET`), then applying the Kustomize overlay:

```sh
kubectl apply -f /path/to/your/hubdouble-secrets.yaml
kubectl apply -f /path/to/your/hubdouble-aikido-secrets.yaml
kubectl apply -k deploy/kustomize/overlays/aikido
```

Neither `kustomization.yaml` applies the empty Secret templates, so applying the overlay does not overwrite existing credentials or fail `{{env "..."}}` expansion on startup. This keeps the base `deploy/kubernetes/` manifests GitHub-only while composing the reusable `deploy/kustomize/components/aikido/` component to expose port `8001` (`http://hubdouble:8001`).
