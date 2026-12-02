# Admin API

Send these requests to the hubdouble API base URL. Add `Authorization: Bearer <admin token>` to every request. The `token` authorization scheme also works. See [Configuration](configuration.md) for the token.

Send JSON for a request with a body. The tables list the success status and response. A `204` response has an empty body. An error response contains `message`, `documentation_url`, and a string `status`. It can also contain `errors`. A missing or invalid admin credential returns `401`. An unknown route or resource returns `404`. Malformed JSON returns `400`, and a body that fails validation usually returns `422`.

## Seed objects

Use `POST /_hubdouble/{kind}` with one JSON object. Use the fields for that kind from the [seed reference](seed.md). Omit the `kind` field because the path supplies it. The response is `201 {}`.

| Path suffix after `/_hubdouble/` | Request body |
| --- | --- |
| `user`, `org`, `repository` | [User](seed.md#user), [organization](seed.md#org), or [repository](seed.md#repository) fields |
| `app`, `installation`, `token`, `oauth` | [App](seed.md#app), [installation](seed.md#installation), [token](seed.md#token), or [OAuth](seed.md#oauth) fields |
| `app_manifest`, `installation_request` | [App manifest](seed.md#app_manifest) or [installation request](seed.md#installation_request) fields |
| `marketplace_plan`, `marketplace_purchase` | [Marketplace plan](seed.md#marketplace_plan) or [purchase](seed.md#marketplace_purchase) fields. A purchase emits `marketplace_purchase` `purchased` to the App's webhook, and fails with `422` when the account already holds a purchase of the App |
| `user_email` | [User email](seed.md#user_email) fields. A second request for the same address updates it |
| `user_key`, `user_ssh_signing_key`, `user_gpg_key` | [SSH key](seed.md#user_key-and-user_ssh_signing_key) or [GPG key](seed.md#user_gpg_key) fields. A second request for a key of the same user updates its `title` and `last_used`, or the `name` of a GPG key, and nothing that is read from the key |
| `user_block` | [User block](seed.md#user_block) fields |
| `user_social_account` | [Social account](seed.md#user_social_account) fields. A second request for a link that the user holds changes nothing |
| `gist` | [Gist](seed.md#gist) fields. Emits nothing, as GitHub sends no webhook for a gist |
| `org_membership`, `team` | [Membership](seed.md#org_membership) or [team](seed.md#team) fields |
| `pull_request`, `review`, `review_thread` | [Pull request](seed.md#pull_request), [review](seed.md#review), or [thread](seed.md#review_thread) fields |
| `mergeability` | [Mergeability](seed.md#mergeability) fields. A second request for the same repository replaces its `reads` |
| `check_run`, `status` | [Check run](seed.md#check_run) or [commit status](seed.md#status) fields |
| `actions`, `actions_secret`, `actions_variable` | [Actions policy](seed.md#actions) or [secret and variable](seed.md#actions_secret-and-actions_variable) fields |
| `actions_runner` | [Self-hosted runner](seed.md#actions_runner) fields |
| `release`, `ruleset` | [Release](seed.md#release) or [ruleset](seed.md#ruleset) fields |
| `environment` | [Environment](seed.md#environment) fields |
| `deployment` | [Deployment](seed.md#deployment) fields. Emits `deployment` `created`, and `deployment_status` `created` for each status that is not `inactive` |
| `notification` | [Notification thread](seed.md#notification) fields. The response does not hold the thread ID: list the user's notifications with `all=true` to read it |
| `repository_languages` | [Repository languages](seed.md#repository_languages) fields. A second request for the same repository replaces its languages |
| `meta` | [Meta information](seed.md#meta) fields. A request sets the fields that it gives, and a `null` value puts a field back to its default |
| `repository_invitation` | [Repository invitation](seed.md#repository_invitation) fields. Emits nothing |
| `deploy_key` | [Deploy key](seed.md#deploy_key) fields. Emits `deploy_key` `created` |

An explicit ID must exceed the current ID sequence, except an `actions_runner` `id`, which is kept as given, and an `org_membership` `id`, which is ignored. An explicit `id` or `bot_id` below 1 fails with `422`, in an admin request and in the startup seed, except an `org_membership` `id`. Replace startup environment templates with their values in admin requests. Some creates emit webhook events. Startup seed application emits none.

## State, request log, and faults

| Method and path | Request | Response |
| --- | --- | --- |
| `POST /_hubdouble/reset` | No body | `204`. Restores the startup snapshot and clears the request log. |
| `POST /_hubdouble/hooks/drain` | No body | `204` after the webhook queue drains. |
| `POST /_hubdouble/events` | Required `event` and one of `app` (slug or ID) and `hook` (the App's hook ID, which is its App ID). Optional `action`, `installation` (ID of an installation of that App), `repository` (`owner/name`), `sender` (login), and `payload` object. `event` and `action` are lowercase names with `_`. | `204`. Queues one signed delivery of the event to that App, whatever events it subscribes to, and logs it like every other delivery. The body is `payload` plus `action`, `installation`, `repository`, `organization`, and `sender` where the payload does not have them. Returns `422` if the App has no active webhook or the installation is not the App's. |
| `GET /_hubdouble/log` | Optional unsigned integer `after` in the query | `200` with `{"entries":[...],"cursor":number}`. Return entries with a cursor greater than `after`. |
| `GET /_hubdouble/log/wait` | Optional `after` and repeated `match` query parameters | `200` with the first matching entry. Hold the request open if no entry matches. |
| `POST /_hubdouble/faults` | A fault object, described below | `201` with `{"id":number}`. |
| `GET /_hubdouble/faults` | No body | `200` with an array of fault objects, each with its `id` and remaining `count`. |
| `DELETE /_hubdouble/faults` | No body | `204`. Removes all fault rules. |

The log keeps the last 50,000 records. Each has a `cursor` and a `kind`:

- `"request"`: an API request, with `method`, `path`, `operation_id`, `actor` (login or null), and `status`. The wait route looks for every `match` string in the space-separated method, path, operation ID, status, and actor.
- `"event"`: an event that got a delivery ID for one App, with `app_id`, `delivery_id`, `event`, and `action` (or null). The wait route matches against `event`, then `event.action`, the App ID and the delivery ID, for example `event issues.opened`.
- `"delivery"`: a finished attempt that the delivery list now shows, with `app_id`, `delivery_id`, `event`, `action`, and `status_code` (`0` when no answer came). The wait route matches against `delivery`, then `event.action`, the status code, the App ID and the delivery ID, for example `delivery issues.opened 200`. Omit `after` to start at the oldest available entry. Both routes return `410` for a cursor older than the window. A reset also returns `410` to a wait request that is open across the reset.

A fault requires `status` from 100 through 599. Use optional `method` (case insensitive), `path` (a pattern with `*`), or `operation` (a REST operation ID or GraphQL operation name). All supplied match fields must match. Optional fields are `body` (raw string or JSON), `headers` (object of string values), `delay_ms` (default 0), and `count` (omit for no limit). The first applicable rule replaces the normal response. A positive count decreases after each match and the rule expires at zero. A rule with an initial count of zero never matches.

## Users, Apps, and installations

| Method and path | Request body | Response |
| --- | --- | --- |
| `GET /_hubdouble/user/{login}` | None | `200` with `id`, `node_id`, `login`, `type`, and `tokens`. Each token has `id`, `token`, `kind`, `scopes`, `expires_at`, and `revoked`. |
| `DELETE /_hubdouble/user/{login}` | None | `204`. Deletes the user or bot, its repositories, memberships, tokens, installations, and every row that other features keep for them. Returns `422` for the bot of an existing App. Delete the App to remove its bot. |
| `GET /_hubdouble/app/{slug}` | None | `200` with `id`, `slug`, `node_id`, `client_id`, `client_secret`, `public_key`, `private_key`, `webhook`, and `bot` (object with `id` and `login`, or null). |
| `PATCH /_hubdouble/app/{slug}` | Optional `name`, `permissions` map, `events` list, and `webhook` object. The webhook requires `url` and accepts `secret` and `active` (default true). | `200` with `{"id":number}`. |
| `DELETE /_hubdouble/app/{slug}` | None | `204`. Removes the App, its webhook configuration, installation requests and Marketplace plans and purchases, and revokes its tokens. Returns `409` if the App still has installations. |
| `DELETE /_hubdouble/app/{slug}/authorizations/{login}` | None | `204`. Revokes the user's App user and refresh tokens and emits the authorization event. |
| `GET /_hubdouble/installation/{id}` | None | `200` with the GitHub installation object, including the App, target account, selection, permissions, events, and suspension fields. |
| `PATCH /_hubdouble/installation/{id}` | Optional `suspended` boolean, `repository_selection` (`all` or `selected`), `repositories` list of repository names, and `permissions` map. | `200` with the updated installation object. A repository list without an explicit selection implies `selected`. |
| `DELETE /_hubdouble/installation/{id}` | None | `204`. Removes the installation, every token made for it, and every row that other features keep for it, and emits the `installation` `deleted` event. |
| `PATCH /_hubdouble/installation-target/{login}` | Required new `login` | `200` with `id` and the new `login`. |
| `PATCH /_hubdouble/marketplace_purchase/{slug}/{login}` | Optional `plan` ID of the App's listing, `billing_cycle`, `unit_count`, `on_free_trial`, `free_trial_ends_on`, `next_billing_date`, `sender` login, `pending` boolean (default false), and `effective_date`. | `200` with `{"id":number}`. Without `pending`, changes the purchase at once, to the pending change's plan, unit count and billing cycle where the body names no plan or the pending change's plan (a change to another plan drops the pending change and sends only `changed`), drops the pending change, and emits `marketplace_purchase` `changed` with `previous_marketplace_purchase`. With `pending: true`, records a pending change to `plan`, `unit_count` and `billing_cycle` for `effective_date` (default `next_billing_date`, moved past the current time by whole cycles when it has passed), which nothing applies by itself: a later `PATCH` without `pending` applies it, and emits `pending_change`, whose `marketplace_purchase` is the coming state; without `pending`, `effective_date` fails with `422`; a free trial needs a plan with `has_free_trial`, turning it off clears `free_trial_ends_on`, turning it on without dates ends it in 14 days and bills then, moving its end moves the first bill with it, and applying a pending change, or a change at once to a plan without a trial, ends it; with `pending: true`, `on_free_trial`, `free_trial_ends_on` and `next_billing_date` fail with `422`. The sender defaults to the account if it is a user, else to the organization's first admin, else to the user who ordered the purchase, else to GitHub's `ghost`, also for the two `DELETE` routes, as a webhook sender is always a user. A plan whose `price_model` is not `PER_UNIT` holds no `unit_count`, so a change to one clears it. Returns `404` if the account holds no purchase of the App. |
| `DELETE /_hubdouble/marketplace_purchase/{slug}/{login}` | None | `204`. Cancels the purchase and emits `marketplace_purchase` `cancelled`. |
| `DELETE /_hubdouble/marketplace_purchase/{slug}/{login}/pending_change` | None | `204`. Drops the pending change and emits `marketplace_purchase` `pending_change_cancelled` with the pending change's `effective_date`. Returns `404` without a pending change. |
| `POST /_hubdouble/oauth/device/{user_code}` | Optional `login` and `approve` (default true). If you omit `login`, approval uses the configured default OAuth user. | `204`. Approves or denies the device request. |

The App routes accept a numeric App ID in place of the slug. App and user reads can return credentials.

## Repositories, organizations, and teams

`permission` accepts `read`, `triage`, `write`, `maintain`, or `admin`. `sender` names the account to attribute to the change or event.

| Method and path | Request body | Response |
| --- | --- | --- |
| `PATCH /_hubdouble/repos/{owner}/{repo}` | Optional `sender`, `name`, `owner`, `description`, `homepage`, `default_branch`, `topics`, `archived`, `visibility`, and `private`. | `200` with the updated repository object. |
| `DELETE /_hubdouble/repos/{owner}/{repo}` | Optional `sender` | `204`. Removes the repository. |
| `DELETE /_hubdouble/environments/{owner}/{repo}/{name}` | None | `204`. Removes the environment and every row that other features keep for it. The name matches without case. Returns `404` if the repository has no such environment. |
| `POST /_hubdouble/repos/{owner}/{repo}/pulls/{pull_number}/mergeability` | No body | `200` with the pull request object. Completes a pending mergeability computation at once against the base the pull request shows. On a pull request without one, computes the test merge against the live base tip and keeps `base.sha`, as GitHub's later computation after a base push does. A closed pull request does not change. |
| `PATCH /_hubdouble/releases/{release_id}` | Optional `sender`, `tag_name`, `target_commitish`, `name`, `body`, `draft`, and `prerelease`. | `200` with the updated release object. |
| `GET /_hubdouble/org/{org}/members/{login}` | None | `200` with the membership object, including `url`, `organization_url`, `organization`, `user`, `role`, and `state`. |
| `PUT /_hubdouble/org/{org}/members/{login}` | Optional `sender`, `role` (`member` or `admin`), `state` (`active` or `pending`), and `public` (boolean). A new membership defaults to `member`, `active`, and private. | `204`. Creates or updates the membership. |
| `DELETE /_hubdouble/org/{org}` | None | `204`. Deletes the organization, its repositories and teams, memberships, installations, and every row that other features keep for them. |
| `DELETE /_hubdouble/org/{org}/members/{login}` | Optional `sender` | `204`. Removes the membership. An active member also leaves the organization's teams and loses each direct collaborator grant on its repositories and on another user's private fork of its private repositories, and the member's private forks of its private repositories are deleted. A fork of such a fork that another account owns stays. The member's SSO for the organization is revoked, so a member who is added again needs SSO again where the organization enforces it. |
| `PUT /_hubdouble/repository/{owner}/{repo}/collaborators/{login}` | Required `permission` and optional `sender` | `204`. Sets the collaborator's permission. |
| `DELETE /_hubdouble/repository/{owner}/{repo}/collaborators/{login}` | Optional `sender` | `204`. Removes the collaborator. |
| `GET /_hubdouble/team/{org}/{slug}` | None | `200` with the stored team, including `id`, `nodeId`, `orgId`, `name`, `slug`, `description`, `privacy`, `notificationsEnabled`, `parentId`, `members`, `repos`, `createdAt`, `updatedAt`, and `permission` (`pull`, `push`, or `admin`). |
| `PATCH /_hubdouble/team/{org}/{slug}` | Optional `name`, `slug`, `description`, `parent` (team slug), `privacy` (`closed` or `secret`), `notifications_enabled`, `permission` (`pull`, `push`, or `admin`), and `sender`. Set `description` or `parent` to null to clear it. | `204`. Updates the team. |
| `DELETE /_hubdouble/team/{org}/{slug}` | Optional `sender` | `204`. Removes the team and its child teams, with a `team` `deleted` event for each, as `DELETE /orgs/{org}/teams/{team_slug}` does. |
| `PUT /_hubdouble/team/{org}/{slug}/members/{login}` | Optional `role` (`member` by default, or `maintainer`) and `sender` | `204`. Sets the team member's role. A user who is not an active member of the org gets a pending team membership and, without an invitation yet, an org invitation, as `PUT /orgs/{org}/teams/{team_slug}/memberships/{username}` gives. |
| `DELETE /_hubdouble/team/{org}/{slug}/members/{login}` | Optional `sender` | `204`. Removes the team member. |
| `PUT /_hubdouble/team/{org}/{slug}/repos/{owner}/{repo}` | Required `permission` and optional `sender` | `204`. Sets the team's repository permission. A repository new to the team sends `team` `added_to_repository` and `team_add`. |
| `DELETE /_hubdouble/team/{org}/{slug}/repos/{owner}/{repo}` | Optional `sender` | `204`. Removes the team's repository permission. |

## Checks and Actions

| Method and path | Request body | Response |
| --- | --- | --- |
| `POST /_hubdouble/check-runs/{id}/requested-action` | Required `identifier` and `sender` (login) | `204`. Emits the requested action event for that check run. |
| `GET /_hubdouble/actions` | None | `200` with `auto_complete` (`none`, `success`, or `failure`). |
| `POST /_hubdouble/actions/runs/{id}` | Optional `status`, `conclusion`, and `jobs` (job update objects). See the fields below. | `200` with the updated workflow run object. |
| `POST /_hubdouble/actions/oidc/token` | Required numeric `run_id`. Optional numeric `job_id`, string `audience`, and `claims` object. | `200` with `token` (JWT), `request_token` (runner credential), and `request_url` (the runner endpoint). Use the runner credential as a bearer token at that URL. |

Each job update requires numeric `id`. Optional fields are `status`, `conclusion`, `steps`, `logs` (text), `labels` (string array), `runner_id`, `runner_name`, `runner_group_id`, `runner_group_name`, and `annotations`. The `annotations` array has the annotation objects of the Checks API `output.annotations` and appends them to the job's check run. Each step requires `number`, `name`, and `status`. It can also have `conclusion`, `started_at`, and `completed_at`. A completed run or job requires a conclusion.

An OIDC claim override must name a claim that the token already has. Use integers for time claims and strings for the other claims. A supplied `job_id` must belong to the current run attempt.

Each path below supports `GET` and `DELETE`. Both methods take no body. `GET` returns `200` with `name`, `created_at`, and `updated_at`. Variables also return `value`. `DELETE` removes the named entry and returns `204`.

| Paths |
| --- |
| `/_hubdouble/actions/repos/{owner}/{repo}/secrets/{name}` |
| `/_hubdouble/actions/repos/{owner}/{repo}/variables/{name}` |
| `/_hubdouble/actions/orgs/{owner}/secrets/{name}` |
| `/_hubdouble/actions/orgs/{owner}/variables/{name}` |
| `/_hubdouble/actions/repos/{owner}/{repo}/environments/{environment}/secrets/{name}` |
| `/_hubdouble/actions/repos/{owner}/{repo}/environments/{environment}/variables/{name}` |

Encode a slash in `{environment}` as `%2F`. Names of environments and entries match with ASCII letters in any case.

## Extensions

Enabled service double extensions expose shared lifecycle, log, fault injection, and dynamic seed routes under `/_hubdouble/extensions/{name}/...` plus `GET /_hubdouble/extensions`. `POST /_hubdouble/reset` resets GitHub and every enabled extension together atomically, and extension requests appear in `/_hubdouble/log` with a `"service"` field (sharing its 50,000-entry ring window with GitHub traffic). See [Extensions](extensions.md) and [Aikido](aikido.md).
