# Seed reference

Set `HUBDOUBLE_SEED` to the path of a YAML or JSON file. Use a list of objects. Set the required `kind` string on each object to one of the names below.

hubdouble applies entries in kind order. Within a kind, it uses file order, except that a repository precedes its forks. If you omit an optional `id`, hubdouble allocates it above the largest ID in the seed. An RFC 3339 timestamp is a string such as `2026-01-01T00:00:00Z`.

The YAML examples below form one seed file in the order shown. Set `HUBDOUBLE_APP_PUBLIC_KEY` to a PEM public key before you use the examples.

## Templates

Use `{{env "NAME"}}` in a string value to insert a nonempty environment variable. A missing or empty variable causes the seed load to fail. The error identifies the variable and the entry.

Use `{{sha "owner/repo" "ref"}}` in a repository's `files` or `commits[].files` content. The loader checks the branch before the tag for a short ref. Use a full ref such as `refs/tags/v1.0.0` to select one directly. The loader peels an annotated tag and inserts the target commit SHA. The ref must exist before the file that uses it.

## `user`

| Field | Type | Required | Default |
| --- | --- | --- | --- |
| `id` | Integer | No | Allocated ID |
| `login` | String | Yes | None |
| `type` | `User` or `Bot` | No | `User` |
| `name`, `email`, `company`, `blog`, `location`, `bio`, `twitter_username` | String | No | None |
| `site_admin` | Boolean | No | `false` |
| `verified_email` | Boolean | No | `true` |
| `tokens` | List of token objects | No | `[]` |
| `tokens[].token` | String | No | `ghp_` plus 36 random hex digits |
| `tokens[].scopes` | List of strings | No | `repo`, `workflow`, `read:org`, and `user` |
| `tokens[].expires_at` | RFC 3339 timestamp | No | No expiry |

```yaml
- kind: user
  login: alice
  email: alice@example.com
- kind: user
  login: sam
```

## `org`

| Field | Type | Required | Default |
| --- | --- | --- | --- |
| `id` | Integer | No | Allocated ID |
| `login` | String | Yes | None |
| `name`, `email`, `description`, `company`, `blog`, `location`, `twitter_username` | String | No | None |
| `sso_enforced` | Boolean | No | `false` |
| `members` | List of member objects | No | `[]` |
| `members[].login` | String | Yes | None |
| `members[].role` | `member` or `admin` | No | `member` |

```yaml
- kind: org
  login: workshop
  members:
    - login: alice
      role: admin
```

## `repository`

| Field | Type | Required | Default |
| --- | --- | --- | --- |
| `id` | Integer | No | Allocated ID |
| `owner` | String | Yes | None |
| `name` | String | Yes | None |
| `description`, `homepage`, `language` | String | No | None |
| `topics` | List of strings | No | `[]` |
| `visibility` | `public`, `private`, or `internal` | No | `private` if `private: true`, `public` otherwise |
| `private` | Boolean | No | None. `visibility` has priority |
| `fork_of` | `owner/repo` string | No | None |
| `default_branch` | String | No | The parent's default branch for a fork, `main` otherwise |
| `archived`, `is_template`, `has_discussions`, `allow_auto_merge`, `delete_branch_on_merge` | Boolean | No | `false` |
| `has_issues`, `has_projects`, `has_wiki`, `allow_merge_commit`, `allow_squash_merge`, `allow_rebase_merge` | Boolean | No | `true` |
| `squash_merge_commit_title` | `PR_TITLE` or `COMMIT_OR_PR_TITLE` | No | `COMMIT_OR_PR_TITLE` |
| `squash_merge_commit_message` | `PR_BODY`, `COMMIT_MESSAGES` or `BLANK` | No | `COMMIT_MESSAGES` |
| `collaborators` | List of collaborator objects | No | `[]` |
| `collaborators[].login` | String | Yes | None |
| `collaborators[].permission` | `read`, `triage`, `write`, `maintain`, or `admin` | No | `write` |
| `files` | Map from file paths to strings | No | `{}` |
| `from_dir` | Directory path string | No | None |
| `branches` | List of branch names | No | `[]` |
| `tags` | List of tag objects | No | `[]` |
| `commits` | List of commit objects | No | `[]` |
| `sender` | User login string | No | The repository owner |

The loader resolves a relative `from_dir` from the directory of the seed file. Entries in `files` replace files at the same path from `from_dir`. The loader copies the parent's refs first for a fork. The top-level `tags` attach to the initial commit, and `branches` start at the default branch before the loader applies `commits`.

| Commit field | Type | Required | Default |
| --- | --- | --- | --- |
| `branch` | String | No | Default branch |
| `message` | String | No | `Update` |
| `files` | Map from paths to strings or `null` | No | `{}`. Set a path to `null` to delete it |
| `tags` | List of tag objects | No | `[]` |
| `author` | Object | No | `hubdouble <seed@hubdouble.local>` at `2026-01-01T00:00:00Z` |
| `author.name` | String | Yes, if `author` is present | None |
| `author.email` | String | Yes, if `author` is present | None |
| `author.date` | RFC 3339 timestamp | No | `2026-01-01T00:00:00Z` |

| Tag field | Type | Required | Default |
| --- | --- | --- | --- |
| `name` | String | Yes | None |
| `message` | String | No | None. Set a message to create an annotated tag |

The loader creates a lightweight tag if you omit the message.

```yaml
- kind: repository
  owner: workshop
  name: demo
  files:
    README.md: "# Demo\n"
  tags:
    - name: v1.0.0
      message: Version 1.0.0
  commits:
    - branch: add-guide
      author:
        name: Alice
        email: alice@example.com
      files:
        guide.md: "# Guide\n"
```

## `app`

The ID `15368` and the slug `github-actions` belong to the built-in GitHub Actions App. A seed or admin entry that uses either fails with `422`. An allocated App ID is never `15368`.

| Field | Type | Required | Default |
| --- | --- | --- | --- |
| `id` | Integer | No | Allocated ID |
| `slug` | String | Yes | None |
| `name` | String | No | App slug |
| `owner` | Account login string | Yes | None |
| `bot_id` | Integer | No | Allocated ID for `<slug>[bot]` |
| `description` | String | No | None |
| `external_url` | String | No | `https://github.com/apps/<slug>` |
| `client_id` | String | No | `Iv23` plus the App ID as 16 lowercase hex digits |
| `client_secret` | String | No | 40 random hex digits |
| `public_key` | PEM string | Yes | None |
| `private_key` | PEM string | No | None |
| `webhook` | Object | No | No webhook |
| `webhook.url` | URL string | Yes, if `webhook` is present | None |
| `webhook.secret` | String | No | None |
| `webhook.active` | Boolean | No | `true` |
| `permissions` | Map from permission names to `read`, `write`, or `admin` | No | `{}` |
| `events` | List of event names | No | `[]` |
| `device_flow` | Boolean | No | `false` |

```yaml
- kind: app
  slug: workshop-app
  owner: workshop
  public_key: '{{env "HUBDOUBLE_APP_PUBLIC_KEY"}}'
  permissions:
    contents: read
```

## `installation`

| Field | Type | Required | Default |
| --- | --- | --- | --- |
| `id` | Integer | No | Allocated ID |
| `app` | Integer App ID or string App slug | Yes | None |
| `account` | Account login string | Yes | None |
| `repository_selection` | `all` or `selected` | No | `all` for an empty repository list, `selected` otherwise |
| `repositories` | List of repository names or `owner/repo` strings | No | `[]` |
| `permissions` | Map from permission names to `read`, `write`, or `admin` | No | The App's permissions |
| `events` | List of event names | No | The App's events |
| `suspended` | Boolean | No | `false` |

Use `selected` to give an installation access to named repositories. The repositories must belong to the account. Each installation permission must be within the App's grant. An installation never holds `installation_repositories`, which an App holds only for its user access tokens: the default leaves it out, and naming it fails with `422`.

```yaml
- kind: installation
  app: workshop-app
  account: workshop
  repositories: [demo]
```

## `app_manifest`

A manifest that a user submitted through GitHub's web flow, with the temporary `code` that `POST /app-manifests/{code}/conversions` turns into an App. The code works once, for one hour from `created_at`. The App's secrets and private key derive from the code, so the same seed makes the same App on every server.

| Field | Type | Required | Default |
| --- | --- | --- | --- |
| `id` | Integer | No | Allocated ID |
| `code` | String of ASCII letters and digits | Yes | None |
| `owner` | User or organization login string | Yes | None |
| `created_at` | RFC 3339 timestamp | No | The server's time |
| `manifest.name` | String with a letter or digit | Yes | None. The App's slug is its lowercase letters and digits, accents removed, joined by `-` |
| `manifest.url` | `http` or `https` URL string | Yes | None. The App's `external_url` |
| `manifest.description` | String | No | None |
| `manifest.hook_attributes.url` | `http` or `https` URL string | Yes, if `hook_attributes` is present | None. Without `hook_attributes` the App has no webhook |
| `manifest.hook_attributes.active` | Boolean | No | `true` |
| `manifest.default_events` | List of event names | No | `[]` |
| `manifest.default_permissions` | Map from permission names to `read`, `write`, or `admin` | No | `{}` |
| `manifest.redirect_url`, `manifest.callback_urls`, `manifest.setup_url`, `manifest.public`, `manifest.request_oauth_on_install`, `manifest.setup_on_update` | As GitHub's manifest | No | Taken and not kept |

```yaml
- kind: app_manifest
  code: a1b2c3d4
  owner: workshop
  manifest:
    name: Workshop Bot
    url: https://example.com/bot
    hook_attributes: {url: 'http://receiver/webhook'}
    default_permissions: {issues: write}
```

## `installation_request`

A user's request to install an App on an organization. Made while the App has no installation there, `GET /app/installation-requests` lists it until one exists. Made beside an installation, it asks for more access and is listed until a write of that installation gives it more access (all repositories, another repository, or a new or higher permission) or another installation replaces it. A request that names a repository is listed until an installation has access to that repository, and the entry fails with `422` when the installation already has it.

| Field | Type | Required | Default |
| --- | --- | --- | --- |
| `id` | Integer | No | Allocated ID |
| `app` | Integer App ID or string App slug | Yes | None |
| `account` | Organization login string | Yes | None. A user installs an App on their own account without a request |
| `requester` | Login string of an active member of the organization or an outside collaborator on one of its repositories. An owner of the organization fails with `422`, as an owner installs the App instead | Yes | None |
| `repository` | Name of a repository of the organization | No | None. A request that names one is fulfilled only by access to it |
| `created_at` | RFC 3339 timestamp | No | The server's time |

## `marketplace_plan`

A plan of an App's GitHub Marketplace listing.

| Field | Type | Required | Default |
| --- | --- | --- | --- |
| `id` | Integer | No | Allocated ID |
| `app` | Integer App ID or string App slug | Yes | None |
| `number` | Integer | No | One more than the listing's highest number. Unique in the listing |
| `name` | String | Yes | None |
| `description` | String | No | `""` |
| `price_model` | `FREE`, `FLAT_RATE`, or `PER_UNIT` | Yes | None |
| `monthly_price_in_cents`, `yearly_price_in_cents` | Integer, not negative, `0` for a `FREE` plan | No | `0` |
| `has_free_trial` | Boolean, not `true` for a `FREE` plan | No | `false` |
| `unit_name` | String | Yes for a `PER_UNIT` plan, such as `seat` | None |
| `state` | `published` or `draft`; only a published plan can be bought | No | `published` |
| `bullets` | List of strings | No | `[]` |

## `marketplace_purchase`

An account's purchase of a plan of an App's listing; an account holds at most one per App. Created through the admin API, it sends `marketplace_purchase` `purchased` to the App.

| Field | Type | Required | Default |
| --- | --- | --- | --- |
| `app` | Integer App ID or string App slug | Yes | None |
| `account` | User or organization login string | Yes | None |
| `plan` | Integer plan ID of the App's listing | Yes | None |
| `billing_cycle` | `monthly` or `yearly` | No | `monthly` |
| `unit_count` | Integer | Yes, at least 1, for a `PER_UNIT` plan | None. Kept only for a `PER_UNIT` plan |
| `on_free_trial` | Boolean | No | `false`. Needs a plan with `has_free_trial` |
| `free_trial_ends_on` | RFC 3339 timestamp | No | 14 days after the purchase when `on_free_trial` is true, else none, which a given value is too |
| `next_billing_date` | RFC 3339 timestamp | No | The trial's end on a free trial; for a paid plan on an account with another paid purchase that is not on a free trial, the next date on that purchase's billing day, taking one of the same cycle first; else the purchase day one month later, one year later for `yearly`, at the end of a shorter month |
| `sender` | User login string | No | The account if it is a user, else the organization's first admin, else GitHub's `ghost` |
| `pending` | Object with `plan` (a plan ID of the App's listing), `unit_count`, `billing_cycle` and `effective_date` | No | None. A change already scheduled; `effective_date` defaults to `next_billing_date` |

```yaml
- kind: marketplace_plan
  id: 7001
  app: workshop-app
  name: Pro
  price_model: FLAT_RATE
  monthly_price_in_cents: 1099
- kind: marketplace_purchase
  app: workshop-app
  account: workshop
  plan: 7001
```

## `token`

| Field | Type | Required | Default |
| --- | --- | --- | --- |
| `user` | User login string | Yes | None |
| `token` | String | No | `ghp_` plus 36 random hex digits |
| `scopes` | List of strings | No | `repo`, `workflow`, `read:org`, and `user` |
| `expires_at` | RFC 3339 timestamp | No | No expiry |

```yaml
- kind: token
  user: alice
  scopes: [repo]
```

## `oauth`

| Field | Type | Required | Default |
| --- | --- | --- | --- |
| `default_user` | User login string | Yes | None |

```yaml
- kind: oauth
  default_user: alice
```

## `user_email`

An email address of a user, with what only GitHub decides for it: whether it is verified and whether it is the primary address. Until a user's addresses first change, the user's `email` is their primary address, verified as `verified_email` says.

| Field | Type | Required | Default |
| --- | --- | --- | --- |
| `user` | Login string of a user or bot | Yes | None |
| `email` | String | Yes | None |
| `primary` | Boolean | No | `false`. `true` moves the primary address to this one. `false` leaves a primary address as it is. |
| `verified` | Boolean | No | `true` |
| `visibility` | `public` or `private` | No | Current visibility, or `public` for a new address. It counts for the primary address only. |

A public, verified primary address becomes the `email` of the user's profile, and a private or unverified one clears it, on every entry for the primary address, also one that does not move it. A new primary address is public unless `visibility` says `private`, also when the old one was private. An address that loses its verification leaves the profile. An address that another user holds fails with `422`.

```yaml
- kind: user_email
  user: sam
  email: sam@example.com
  primary: true
```

## `user_key` and `user_ssh_signing_key`

A public SSH key of a user: `user_key` for access to Git, `user_ssh_signing_key` for signed commits. One key can be both. A user adds keys through the API too. The seed adds them without a request, and sets the time that only GitHub records.

| Field | Type | Required | Default |
| --- | --- | --- | --- |
| `user` | User login string | Yes | None |
| `key` | One line in the OpenSSH public key format | Yes | None |
| `title` | String | No | The comment of the key, or an empty title. For a key that the user holds, the current title. |
| `last_used` | RFC 3339 timestamp | No | `null`. For a key that the user holds, the time that it already has, also for an entry with `null`. `user_key` only. |

An entry for a key that the user already holds for that use updates its `title` and `last_used` and keeps its ID. A text that is no key, and a key that another user holds for that use, fail with `422`.

```yaml
- kind: user_key
  user: sam
  title: laptop
  key: ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAINWPivR3v4/VnGq7wcJwBo6H+QTNJB9Ko5d1bHZtrQCH
  last_used: "2026-01-01T00:00:00Z"
```

## `user_gpg_key`

| Field | Type | Required | Default |
| --- | --- | --- | --- |
| `user` | User login string | Yes | None |
| `armored_public_key` | One ASCII-armored OpenPGP public key | Yes | None |
| `name` | String | No | `null`. For a key that the user holds, the current name. |

An entry for a key that the user already holds updates its `name` and keeps its ID. A text that is not one public key, and a key or subkey that another key on the server holds, fail with `422`.

```yaml
- kind: user_gpg_key
  user: sam
  name: laptop
  armored_public_key: |
    -----BEGIN PGP PUBLIC KEY BLOCK-----

    mDMEaVW5ABYJKwYBBAHaRw8BAQdAWZcCU2jfLGHDIw9Zi3pU3crE9/dB1JTfqnsm
    Nq44BYq0FUJvYiA8Ym9iQGV4YW1wbGUuY29tPoiWBBMWCgA+FiEEkwzDk3TiyAGq
    Jc4N2XWs+oX0Us0FAmlVuQACGwMFCQPCZwAFCwkIBwIGFQoJCAsCBBYCAwECHgEC
    F4AACgkQ2XWs+oX0Us29kAEAlbansjlrtWWXI9QvbonsAvEOsomHDQScMcQ0toJQ
    BBkA/2ijN8fndKMvPuvO+X+dq7eYyP2La6+TJvNI9NGorawJuDgEaVW5ABIKKwYB
    BAGXVQEFAQEHQEsiW2HadUzSQWpjKLZFrDV6WocNN82kqSZtmebu2NgNAwEIB4h+
    BBgWCgAmFiEEkwzDk3TiyAGqJc4N2XWs+oX0Us0FAmlVuQACGwwFCQPCZwAACgkQ
    2XWs+oX0Us30SQD7By3ZHkNcGxMEf6Y94BNFAMgKxKLsTAoy3W+6plPpWxAA/3Hh
    dvpB9gPmNDgjD86AJKY9NCs/cSPwM7k0O/BQR04A
    =+Lw0
    -----END PGP PUBLIC KEY BLOCK-----
```

## `user_block`

A block of one account by a user. It ends the follow that the blocked account has of the user, as a block through the API does.

| Field | Type | Required | Default |
| --- | --- | --- | --- |
| `user` | User login string | Yes | None |
| `blocked` | Login string of any other account | Yes | None |

```yaml
- kind: user_block
  user: sam
  blocked: alice
```

## `user_social_account`

A link to a social account on a user's profile, taken as `POST /user/social_accounts` takes it: the `provider` comes from the link, and a profile holds at most four links. An entry for a link that the user holds changes nothing.

| Field | Type | Required | Default |
| --- | --- | --- | --- |
| `user` | User login string | Yes | None |
| `url` | Absolute `http` or `https` URL string | Yes | None |

```yaml
- kind: user_social_account
  user: sam
  url: https://x.com/sam
```

## `gist`

A gist of a user with its first revision, and the users who starred it.

| Field | Type | Required | Default |
| --- | --- | --- | --- |
| `id` | 1 to 64 lowercase hex digits | No | 32 hex digits made from the allocated row ID |
| `owner` | User login string | Yes | None |
| `public` | Boolean | No | `false`, a secret gist |
| `description` | String | No | `null` |
| `files` | Map of file name to content string | Yes | None |
| `created_at` | RFC 3339 time | No | `2026-01-01T00:00:00Z` |
| `starred_by` | List of user login strings | No | `[]` |

A file with blank content is left out, and a gist must keep at least one file. The ID, the node ID and the `version` of the revision depend only on the seed, so the same seed gives the same values on every start.

```yaml
- kind: gist
  owner: sam
  public: true
  description: Notes
  files:
    notes.md: "# Notes\n"
  starred_by: [alice]
```

## `org_membership`

| Field | Type | Required | Default |
| --- | --- | --- | --- |
| `org` | Organization login string | Yes | None |
| `login` | User login string | Yes | None |
| `role` | `admin` or `member` | No | Current role, or `member` for a new membership |
| `state` | `active` or `pending` | No | Current state, or `active` for a new membership |
| `public` | Boolean | No | Current visibility, or `false` for a new membership |
| `sender` | User login string | No | The first active org admin, or the org if it has no active admin |

```yaml
- kind: org_membership
  org: workshop
  login: sam
```

## `team`

| Field | Type | Required | Default |
| --- | --- | --- | --- |
| `id` | Integer | No | Allocated ID |
| `org` (alias `organization`) | Organization login string | Yes | None |
| `name` | String | Yes | None |
| `slug` | ASCII letters, digits, hyphens and underscores, stored in lowercase | No | Lowercase ASCII words from `name`, with Latin letters folded to their base letters (`My TEam Näme` gives `my-team-name`), underscores kept, and hyphens between them; a `name` without Latin letters, digits or underscores needs a `slug` |
| `parent` | Team slug string | No | No parent |
| `privacy` | `closed` or `secret` | No | `closed` |
| `description` | String | No | None |
| `notifications_enabled` | Boolean | No | `true` |
| `permission` | `pull`, `push`, or `admin`: the team's `permission`, which a repository added through `PUT /orgs/{org}/teams/{team_slug}/repos/{owner}/{repo}` without one gets | No | `pull` |
| `sender` | User login string | No | The first active org admin, or the org if it has no active admin |
| `members` | List of member objects | No | `[]` |
| `members[].login` | User login string | Yes | None |
| `members[].role` | `member` or `maintainer` | No | `member` |
| `repositories` | List of repository objects | No | `[]` |
| `repositories[].repository` (alias `name`) | Repository name or `owner/repo` string | Yes | None |
| `repositories[].permission` | `read`, `triage`, `write`, `maintain`, or `admin` | No | `read` |

A team member must be an active member of the org. Put a parent team before its children. Secret teams cannot have parents or children.

```yaml
- kind: team
  org: workshop
  name: Reviewers
  members:
    - login: sam
  repositories:
    - repository: demo
```

## `pull_request`

| Field | Type | Required | Default |
| --- | --- | --- | --- |
| `id` | Integer | No | Allocated ID |
| `repository` (alias `repo`) | `owner/repo` string | Yes | None |
| `user` (alias `author`) | User login string | Yes | None |
| `title` | String | Yes | None |
| `head` | Branch name or `owner:branch` string | Yes | None |
| `head_repo` | Repository name or `owner/repo` string | No | Inferred from `head` and the repository |
| `base` | Branch name string | Yes | None |
| `body` | String | No | None |
| `draft` | Boolean | No | `false` |
| `maintainer_can_modify` | Boolean | No | `true` |

```yaml
- kind: pull_request
  repository: workshop/demo
  user: alice
  title: Add guide
  head: add-guide
  base: main
```

A seeded pull request has its mergeability and test merge computed when it loads. One that the API opens, reopens, moves to another base, or gets a new head answers `mergeable: null` until reads complete the computation, as the [`mergeability`](#mergeability) kind sets.

## `mergeability`

Sets how many reads of a pull request in a repository answer `mergeable: null` after its mergeability goes stale. A read is `GET /repos/{owner}/{repo}/pulls/{pull_number}` or a GraphQL read of `PullRequest.mergeable` or `mergeStateStatus`. The read after the last of them answers the computed value.

| Field | Type | Required | Default |
| --- | --- | --- | --- |
| `repository` (alias `repo`) | `owner/repo` string | Yes | None |
| `reads` | Integer, `0` or more | Yes | `2` for a repository without this entry. `0` computes the test merge in the change itself, so no read answers `null` |

```yaml
- kind: mergeability
  repository: workshop/demo
  reads: 0
```

## `review`

| Field | Type | Required | Default |
| --- | --- | --- | --- |
| `id` | Integer | No | Allocated ID |
| `repository` | `owner/repo` string | Yes | None |
| `pull_number` | Integer | Yes | None |
| `author` | User login string | Yes | None |
| `body` | String | With `event: COMMENT` or `event: REQUEST_CHANGES` | Empty string |
| `event` | `APPROVE`, `REQUEST_CHANGES`, or `COMMENT` | No | None. The review stays pending |
| `commit_id` | Commit SHA string | No | Pull request head SHA |

```yaml
- kind: review
  id: 100
  repository: workshop/demo
  pull_number: 1
  author: sam
  event: COMMENT
  body: Please add a short example.
```

## `review_thread`

| Field | Type | Required | Default |
| --- | --- | --- | --- |
| `id` | Integer | No | Allocated ID |
| `review_id` | Integer | Yes | None |
| `comment` | Object | Yes | None |
| `comment.id` | Integer | No | Allocated ID |
| `comment.body` | String | Yes | None |
| `comment.path` | File path string | Yes | None |
| `comment.subject_type` | `file` or `line` | No | `line` |
| `comment.line` | Integer | For a line comment without `position` | None |
| `comment.position` | Integer | For a line comment without `line` | None |
| `comment.side` | `LEFT` or `RIGHT` | No | `RIGHT` for `line`, the side from the diff for `position` |
| `comment.start_line` | Integer | No | None |
| `comment.start_side` | `LEFT` or `RIGHT` | No | Same as `side` if `start_line` is present |

```yaml
- kind: review_thread
  review_id: 100
  comment:
    body: Add a short example to the guide.
    path: guide.md
    subject_type: file
```

## `issue_link`

Links a pull request to an issue by hand, as the issue's Development sidebar does on GitHub. The issue and the pull request are in the same repository. GraphQL `Issue.closedByPullRequestsReferences` lists the pull request unless `excludeUserLinked` is `true`.

| Field | Type | Required | Default |
| --- | --- | --- | --- |
| `repository` | `owner/repo` string | Yes | None |
| `issue_number` | Integer | Yes | None |
| `pull_number` | Integer | Yes | None |

```yaml
- kind: issue_link
  repository: workshop/demo
  issue_number: 2
  pull_number: 1
```

## `check_run`

| Field | Type | Required | Default |
| --- | --- | --- | --- |
| `id` | Integer | No | Allocated ID |
| `repository` | `owner/repo` string | Yes | None |
| `app` | App slug string | Yes | None |
| `name` | String | Yes | None |
| `head_sha` | Commit SHA or Git ref string | Yes | None |
| `details_url` | URL string | No | The App's external URL |
| `external_id` | String | No | Empty string |
| `status` | `queued`, `in_progress`, `completed`, `waiting`, `requested`, or `pending` | No | `queued`, or `completed` with a conclusion |
| `conclusion` | `action_required`, `cancelled`, `failure`, `neutral`, `success`, `skipped`, `stale`, `timed_out`, or `startup_failure` | With `status: completed` | None |
| `started_at` | RFC 3339 timestamp | No | Server time at seed load |
| `completed_at` | RFC 3339 timestamp | No | Server time at seed load for a completed run |
| `output` | Object | No | Empty output |
| `output.title`, `output.summary` | String | Yes, if `output` is present | None |
| `output.text` | String | No | None |
| `output.annotations` | List of up to 50 annotation objects | No | `[]` |
| `output.annotations[].path` | File path string | Yes | None |
| `output.annotations[].start_line`, `output.annotations[].end_line` | Integer | Yes | None |
| `output.annotations[].start_column`, `output.annotations[].end_column` | Integer | No | None |
| `output.annotations[].annotation_level` | `notice`, `warning`, or `failure` | Yes | None |
| `output.annotations[].message` | String | Yes | None |
| `output.annotations[].title`, `output.annotations[].raw_details` | String | No | None |
| `actions` | List of up to three action objects | No | `[]` |
| `actions[].label`, `actions[].identifier` | String of up to 20 characters | Yes | None |
| `actions[].description` | String of up to 40 characters | Yes | None |

```yaml
- kind: check_run
  repository: workshop/demo
  app: workshop-app
  name: Check docs
  head_sha: main
  conclusion: success
```

## `status`

| Field | Type | Required | Default |
| --- | --- | --- | --- |
| `id` | Integer | No | Allocated ID |
| `repository` | `owner/repo` string | Yes | None |
| `sha` | Commit SHA or Git ref string | Yes | None |
| `creator` | User or bot login string | Yes | None |
| `state` | `error`, `failure`, `pending`, or `success` | Yes | None |
| `target_url` | URL string | No | None |
| `description` | String | No | None |
| `context` | String | No | `default` |

```yaml
- kind: status
  repository: workshop/demo
  sha: main
  creator: alice
  state: success
```

## `actions`

This policy applies to the server.

| Field | Type | Required | Default |
| --- | --- | --- | --- |
| `auto_complete` | `none`, `success`, or `failure` | No | `none` |
| `oidc_signing_key` | PEM RSA private key with at least 2048 bits | No | An RSA key that the server generates on first use |

With `none`, a dispatch creates a queued run. Use `POST /_hubdouble/actions/runs/{id}` with the admin token to change the run state.

Use `POST /_hubdouble/actions/oidc/token` with the admin token to mint a token for a run. The discovery path is `/_actions/.well-known/openid-configuration`. The JSON Web Key Set (JWKS) path is `/_actions/.well-known/jwks`. A runner uses its bearer token at `/_actions/token`. If you set `HUBDOUBLE_OIDC_ISSUER`, use a URL that ends in `/_actions`.

```yaml
- kind: actions
  auto_complete: none
```

## `actions_secret` and `actions_variable`

| Field | Type | Required | Default |
| --- | --- | --- | --- |
| `repository` | `owner/repo` string | Exactly one of `repository` and `organization` | None |
| `environment` | Environment name of `repository`, its ASCII letters matched in any case | No; needs `repository` | None |
| `organization` | Organization login string | Exactly one of `repository` and `organization` | None |
| `name` | String | Yes | None |
| `value` | String for a variable, `null` for a secret | For a variable | None |
| `visibility` | `all`, `private`, or `selected` | No | `private` for an organization, none for a repository |
| `repositories` | List of `owner/repo` strings | No | `[]` |

Use letters, digits, and underscores in a name. Start it with a letter or underscore. The REST API refuses a variable or secret name that starts with `GITHUB_`, as GitHub does. The seed accepts it. The server stores the name in uppercase. A secret has metadata only: the seed takes no value, and the REST API opens a sealed secret value only to check it. The public key of each repository, environment and organization is derived from its ID, so the seed has no field for it.

With `environment`, the entry belongs to that environment of the repository. Seed the environment with the [`environment`](#environment) kind, in any place of the file: the API shows the entry once the repository has an environment of that name. Deleting the environment, its repository, or the organization deletes the entry.

Set `visibility` only for organization entries. Set `repositories` only with `visibility: selected`. Each selected repository must belong to the organization.

```yaml
- kind: actions_secret
  repository: workshop/demo
  name: NPM_TOKEN
```

```yaml
- kind: actions_variable
  repository: workshop/demo
  name: AGENT_TRIGGER_PHRASE
  value: /review
```

```yaml
- kind: actions_variable
  repository: workshop/demo
  environment: production
  name: DEPLOY_TARGET
  value: eu-west
```

## `actions_runner`

Add a self-hosted runner to an organization. Use an installation token with `organization_self_hosted_runners: read` to read the runner by ID.

| Field | Type | Required |
| --- | --- | --- |
| `organization` | Organization login string | Yes |
| `id` | Integer | Yes |
| `name`, `os`, `status` | String | Yes |
| `busy` | Boolean | Yes |
| `labels` | List of label objects | Yes |
| `runner_group_id` | Integer | No |
| `ephemeral` | Boolean | No |
| `version` | String or null | No |

A label has a string `name`, an optional integer `id`, and an optional `type` of `read-only` or `custom`.

```yaml
- kind: actions_runner
  organization: workshop
  id: 7011
  name: local-runner
  os: Linux
  status: online
  busy: true
  runner_group_id: 1
  ephemeral: true
  labels:
    - name: self-hosted
      type: read-only
```

## `release`

| Field | Type | Required | Default |
| --- | --- | --- | --- |
| `id` | Integer | No | Allocated ID |
| `repository` | `owner/repo` string | Yes | None |
| `tag_name` | String | Yes | None |
| `target_commitish` | Git ref or commit SHA string | No | Default branch |
| `name`, `body` | String | No | None |
| `draft`, `prerelease` | Boolean | No | `false` |
| `author` | Account login string | No | Repository owner |
| `assets` | List of asset objects | No | `[]` |
| `assets[].id` | Integer | No | Allocated ID |
| `assets[].name` | String | Yes | None |
| `assets[].label` | String | No | None |
| `assets[].content_type` | Media type string | No | `application/octet-stream` |
| `assets[].content` | String | No | Empty string |

For a release with `draft: false`, the loader creates the tag at `target_commitish` if the tag does not exist.

```yaml
- kind: release
  repository: workshop/demo
  tag_name: v1.0.0
  author: alice
```

## `environment`

| Field | Type | Required | Default |
| --- | --- | --- | --- |
| `id` | Integer | No | Allocated ID |
| `repository` | `owner/repo` string | Yes | None |
| `name` | String, unique in the repository without case | Yes | None |

```yaml
- kind: environment
  repository: workshop/demo
  name: production
```

## `deployment`

| Field | Type | Required | Default |
| --- | --- | --- | --- |
| `id` | Integer | No | Allocated ID |
| `repository` | `owner/repo` string | Yes | None |
| `ref` | Branch, tag, or commit SHA string | Yes | None |
| `creator` | User or bot login string | Yes | None |
| `app` | App slug string | No | No App |
| `task` | String | No | `deploy` |
| `environment` | String | No | `production` |
| `description` | String | No | None |
| `payload` | Object or string | No | `{}` |
| `transient_environment` | Boolean | No | `false` |
| `production_environment` | Boolean | No | `true` for the `production` environment, else `false` |
| `statuses` | List of status objects, oldest first | No | `[]` |
| `statuses[].state` | `error`, `failure`, `inactive`, `in_progress`, `queued`, `pending`, `success`, or `waiting` | Yes | None |
| `statuses[].creator` | User or bot login string | No | The deployment's `creator` |
| `statuses[].app` | App slug string | No | The deployment's `app` when the status has no `creator`, else no App |
| `statuses[].description` | String of at most 140 characters | No | Empty |
| `statuses[].log_url` | URL string | No | Empty |
| `statuses[].environment` | String | No | The environment of the status before it, or of the deployment |
| `statuses[].environment_url` | URL string | No | Empty |
| `statuses[].auto_inactive` | Boolean | No | `true` |

The loader creates the environment if the repository has none with that name. It does not merge the default branch into `ref` and does not check commit statuses.

A deployment with a larger ID is the newer one: the list is newest first by ID, and `auto_inactive` replaces the deployments with a smaller ID. The loader starts allocated IDs above the largest `id` in the seed, as for every kind. Give every deployment of a repository an `id`, or none, so that the IDs follow the file order.

```yaml
- kind: deployment
  repository: workshop/demo
  ref: main
  creator: alice
  environment: staging
  statuses:
    - state: success
      environment_url: https://staging.example.com
```

## `notification`

Makes one notification thread of one user, for a subject that only GitHub can make, such as a release, a discussion or a security alert, or for a state that a test needs at once. The API makes the other threads from activity, see the [fidelity table](fidelity.md). Give either `number` or `subject`.

| Field | Type | Required | Default |
| --- | --- | --- | --- |
| `user` | User login string | Yes | None |
| `repository` | `owner/repo` string | Yes | None |
| `number` | Integer | Without `subject` | None. The number of an issue or a pull request of the repository, which gives the subject |
| `subject` | Object | Without `number` | None |
| `subject.type` | String | Yes, if `subject` is present | None. GitHub's subject type, such as `Release`, `Discussion`, `Commit`, `CheckSuite` or `RepositoryVulnerabilityAlert` |
| `subject.title` | String | Yes, if `subject` is present | None |
| `subject.url` | URL string | Yes, if `subject` is present | None |
| `subject.latest_comment_url` | URL string | No | `subject.url` |
| `reason` | One of GitHub's [reasons](https://docs.github.com/en/rest/activity/notifications#about-notification-reasons) | No | `subscribed` |
| `unread` | Boolean | No | `true` |
| `updated_at` | RFC 3339 timestamp of a real day, not after the server time | No | Server time when the thread is made |
| `last_read_at` | RFC 3339 timestamp of a real day, not after the server time | No | None |

A thread with a `number` is the one thread of that user and that issue or pull request: a second object for the same pair replaces its notification, and later activity on the subject moves it while the user watches the repository or has a subscription to the thread. A `reason` other than `subscribed` also gives the thread a subscription with that reason, or sets the reason of the one it has. The user sees the thread only while that user can see the repository, and only while `updated_at` is within the last 90 days of the server's clock.

```yaml
- kind: notification
  user: sam
  repository: workshop/demo
  reason: security_alert
  subject:
    type: RepositoryVulnerabilityAlert
    title: Potential security vulnerability found in the lodash dependency
    url: https://api.github.com/repos/workshop/demo/dependabot/alerts/1
- kind: notification
  user: sam
  repository: workshop/demo
  number: 1
  reason: review_requested
```

## `repository_languages`

GitHub computes the languages of a repository from its files. hubdouble stores what this kind gives and answers it from `GET /repos/{owner}/{repo}/languages`, most bytes first. The kind also sets the repository's `language` to the language with the most bytes. A second object for the same repository replaces the first, and an empty map removes the languages.

| Field | Type | Required | Default |
| --- | --- | --- | --- |
| `repository` | `owner/repo` string | Yes | None |
| `languages` | Map from language names to bytes of code | Yes | None |

```yaml
- kind: repository_languages
  repository: workshop/demo
  languages:
    Rust: 48213
    Shell: 912
```

## `repository_invitation`

A pending invitation to a repository. The invitee becomes a collaborator only by accepting it through `PATCH /user/repository_invitations/{invitation_id}`.

| Field | Type | Required | Default |
| --- | --- | --- | --- |
| `repository` | `owner/repo` string | Yes | None |
| `invitee` | User login string, not the repository owner | Yes | None |
| `inviter` | User login string | Yes for a repository of an organization | The owner of a personal repository |
| `permission` | `read`, `triage`, `write`, `maintain`, or `admin`; only `write` on a personal repository | No | `write` |
| `created_at` | RFC 3339 time string | No | The server's current time |

An invitation older than 7 days is listed with `expired: true` and cannot be accepted. The ID is allocated. A second invitation of the same user to the same repository changes the role of the first while the first is still pending at the second's `created_at`; once the first has expired, the second replaces it with a new ID.

```yaml
- kind: repository_invitation
  repository: workshop/demo
  invitee: sam
  inviter: alice
  permission: triage
```

## `deploy_key`

| Field | Type | Required | Default |
| --- | --- | --- | --- |
| `repository` | `owner/repo` string | Yes | None |
| `key` | OpenSSH public key line, not used by another deploy key | Yes | None |
| `title` | String | No | The key's comment, else empty |
| `read_only` | Boolean | No | `false` |
| `added_by` | User login string; the webhook's `sender` | Yes for a repository of an organization | The owner of a personal repository |
| `created_at` | RFC 3339 time string | No | The server's current time |
| `last_used` | RFC 3339 time string | No | `null` |

`last_used` records a Git access that hubdouble does not serve. The ID is allocated.

```yaml
- kind: deploy_key
  repository: workshop/demo
  key: ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIHaSw601QLuAPAILOu5mzYiHEjI06gxucUPArdc/9DHt ci
  added_by: alice
  read_only: true
  last_used: 2026-02-03T04:05:06Z
```

## `ruleset`

| Field | Type | Required | Default |
| --- | --- | --- | --- |
| `id` | Integer | No | Allocated ID |
| `repository` | `owner/repo` string | Exactly one of `repository` and `org` | None |
| `org` | Organization login string | Exactly one of `repository` and `org` | None |
| `name` | String | Yes | None |
| `target` | `branch`, `tag`, or `push` | No | `branch` |
| `enforcement` | `disabled`, `active`, or `evaluate` | No | `active` |
| `bypass_actors` | List of bypass actor objects | No | `[]` |
| `bypass_actors[].actor_id` | Integer | No | None |
| `bypass_actors[].actor_type` | `Integration`, `OrganizationAdmin`, `RepositoryRole`, `Team`, or `DeployKey` | Yes | None |
| `bypass_actors[].bypass_mode` | `always`, `pull_request`, or `exempt` | No | `always` |
| `conditions` | JSON value | No | None |
| `rules` | List of rule objects | No | `[]` |
| `rules[].type` | String | Yes | None |
| `rules[].parameters` | JSON value | No | None |

```yaml
- kind: ruleset
  repository: workshop/demo
  name: Protect main
  conditions:
    ref_name:
      include: ["~DEFAULT_BRANCH"]
      exclude: []
  rules:
    - type: pull_request
```

## `meta`

Sets fields of `GET /meta`. An entry sets the fields that it gives and keeps the others. A `null` value puts a field back to its default.

| Field | Type | Required | Default |
| --- | --- | --- | --- |
| `verifiable_password_authentication` | Boolean | No | `false` |
| `ssh_key_fingerprints` | Mapping of `SHA256_RSA`, `SHA256_DSA`, `SHA256_ECDSA`, and `SHA256_ED25519` to strings | No | `{}` |
| `ssh_keys`, `hooks`, `web`, `api`, `git`, `github_enterprise_importer`, `packages`, `pages`, `importer`, `actions`, `actions_macos`, `codespaces`, `copilot` | List of strings | No | `[]` |
| `shared_ingress` | List of strings. An empty list leaves the field out, as GitHub omits it without ranges | No | The field is absent |
| `dependabot` | List of strings | No | The field is absent |
| `commit_signing_keys` | List of strings | No | The public key that signs the commits hubdouble writes |
| `domains` | Mapping. `website`, `codespaces`, `copilot`, `packages`, `storage`, and `actions` are lists of strings. `actions_inbound` holds the lists `full_domains` and `wildcard_domains`. `artifact_attestations` holds the string `trust_domain` and the list `services`. The mapping replaces the whole default | No | Empty lists, without `storage`, and an empty `trust_domain` |

```yaml
- kind: meta
  hooks: ["192.0.2.0/24"]
```

## Kubernetes example

Make a copy of the [Secret template](../deploy/kubernetes/secret.yaml). Set the PEM public key for App `1000001`. Set the webhook secret to the value that the client uses. Set the user token to `ghp_` followed by 36 hex digits. Set the admin token to a random value.

Apply your Secret and the other manifests in the same namespace.

```sh
kubectl apply -f /path/to/your/secret.yaml
kubectl apply -f deploy/kubernetes/configmap.yaml -f deploy/kubernetes/deployment.yaml -f deploy/kubernetes/service.yaml
```

Keep the [ConfigMap](../deploy/kubernetes/configmap.yaml) in sync with [the example seed](../examples/client.yaml).

## Extension seed kinds

When service double extensions are enabled, their namespaced kinds (such as `aikido_oauth_client`, `aikido_code_repo`, `aikido_issue_group`, and `aikido_issue`) may be included directly in `HUBDOUBLE_SEED` or placed in a dedicated `HUBDOUBLE_EXT_<NAME>_SEED` file. Extension kinds apply after GitHub kinds so they can cross-reference seeded GitHub repositories. See [Extensions](extensions.md) and [Aikido](aikido.md).
