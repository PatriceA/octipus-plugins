# octipus-plugins

The Octipus plugin marketplace: reviewed plugin packages, the checks they go
through, the command that signs and publishes them, and the static site
[plugins.octipus.cc](https://plugins.octipus.cc), which serves the signed
index and the tarballs that Octipus hosts install from.

The marketplace launches **empty**. Octipus's example plugins (`reader`,
`research`) stay in Octipus only; a copy of `reader` lives under
`tests/fixtures/` for the tests and is never published.

The design is in [docs/plans/marketplace.md](https://github.com/PatriceA/octipus/blob/main/docs/plans/marketplace.md)
in the Octipus repository; the package format, signatures and registries in
[docs/PLUGIN-PACKAGES.md](https://github.com/PatriceA/octipus/blob/main/docs/PLUGIN-PACKAGES.md).

```
plugins/<name>/            one plugin each: manifest, server, ui/, tests, README.md, CHANGELOG.md, marketplace.json
schema/                    marketplace.schema.json, the listing schema
keys/                      root/*.pub, signing/*.pub and endorsements.json (public halves only; keys/README.md)
revoked.json               revoked package versions and keys (append-only), published in the index
published.json             what is published (append-only, anchored to the signed index)
OCTIPUS_REF                the 40-hex Octipus commit whose CLI the store tool and CI use
tools/store/               the store tool (Rust, one binary `store`): check and test-plugins (PR gate), report
                           (PR comment), build (CI build), publish (build, finish), sign (the key session),
                           keys (keys.json), stats, release; src/safe_fs.rs (no links), src/git.rs (trees from
                           git objects), src/octi.rs (the CLI), src/wasm.rs (runtime "wasm" rebuilds),
                           site-data (what the site draws besides the index)
plugins/_template-rust/    the starting point (runtime "wasm"; anything starting with _ is never published)
site/                      the Astro site, in the octipus.cc design (site/src/design/)
.github/                   CODEOWNERS; workflows pr.yml, pr-report.yml, build.yml, site.yml, test.yml
```

## Install or publish

Users install plugins from **Administration → Plugin packages → Marketplace**. Choose a
package, connect existing resources in its setup flow, review access, then install and test.
A private local plugin follows the same flow and needs no signing keys.

Marketplace maintainers build the store tool once (Rust stable) and run one local command
from this repository:

```sh
cargo build --release --manifest-path tools/store/Cargo.toml
tools/store/target/release/store release
```

Below, `store` is `tools/store/target/release/store`.

First use asks for existing encrypted signing-key and root-public-key file paths, and the
publishing destination. These choices are saved outside the repository; passphrases are never
saved. The assistant builds the pinned Octipus CLI (once per `OCTIPUS_REF`), checks prerequisites,
compares CI, prepares every package, asks once to review/sign the batch, assembles the site,
asks before publication, and verifies the live artifacts and publication record.
Keys remain on the publisher's machine. Never send a key or passphrase to an agent or chat.

If interrupted, run the same command. It checks earlier effects and resumes unfinished stages;
a lost publication response is verified before another transfer. `--status` shows progress,
`--configure` changes publisher settings, and `--new` archives unfinished local preparation.
An uncertain publication must be reconciled first. Older manual build/sign/finish commands
below remain available for offline key sessions and advanced workflows.

## Trust, in one paragraph

Four boundaries are hard: the sandbox a host runs a plugin in, the
signatures, the listing matching the plugin that is downloaded, and the
runtime enforcement of what the plugin declared. Everything this repository
does to protect the **signatures** is hard too, and fails closed: no symbolic
link or submodule is ever accepted anywhere; `published.json` and
`revoked.json` only grow and must match the last signed index; the pull
request gate runs only the base branch's code; the key session runs only the
pinned Octipus CLI and a small dependency-free script; the signing keys are
the ones an offline root key endorses. The rest (a widened permission, a
lookalike name, an unknown licence) is guidance for the reviewer: a label, a
warning, a line in the checklist.

## The Octipus CLI is the single source of truth

Nothing here hashes, packs, signs or computes permissions itself. Every such
step calls the Rust Octipus CLI, `octipus plugin <cmd>`, through
[`tools/store/src/octi.rs`](tools/store/src/octi.rs) (the key session's
stricter form included), one of two ways:

```sh
"$OCTIPUS/rust/target/release/octipus" plugin <cmd> …   # built in the checkout at OCTIPUS_REF
"$OCTIPUS_CLI" plugin <cmd> …                            # a binary you vouch for
```

- `$OCTIPUS` defaults to `../octipus`, a checkout of PatriceA/octipus. Its
  HEAD must be exactly the 40-hex commit in [`OCTIPUS_REF`](OCTIPUS_REF)
  and `git status` must be empty; otherwise every command stops. Build the
  CLI in it with its own toolchain (`rust/rust-toolchain.toml`):
  `cargo build --release -p octipus --locked` in `$OCTIPUS/rust`.
- `$OCTIPUS_CLI` may name an `octipus` binary instead. A binary cannot be
  checked against `OCTIPUS_REF`; the key session says so when it uses one.
- There is no other override: `$OCTI_CLI` (the Node CLI's) is refused.
- `OCTIPUS_REF` is a commit id, never a branch, tag or `refs/pull/…`. Moving
  it is a reviewed change (CODEOWNERS).
- `rust/target/` of the Octipus checkout is not covered by the clean check
  (it is ignored by git): build the CLI there yourself, from the pinned
  lockfile, on a machine you trust.

A runtime `wasm` package (a WebAssembly component built from Rust, see
[`plugins/_template-rust`](plugins/_template-rust)) ships its source,
`Cargo.lock` and the component. The check job only requires the three
(data only); the test job and every pack (CI's build, `publish build`)
first run `octipus plugin build --check`, which rebuilds the component from
the source in the OS sandbox, offline, against the SDK pinned with the CLI,
and refuse unless it is byte-identical to the shipped one; then the package
is packed as shipped (`pack --prebuilt`), never rebuilt outside the
sandbox. Byte-identical builds need the Rust release of `OCTIPUS_REF`'s
`rust/rust-toolchain.toml`, with the `wasm32-wasip2` target. The store tool
selects that release itself, whatever your default is, and says what to
install when it is missing.

The commands used: `validate`, `hash`, `pack`, `permissions`, `verify`,
`verify-index`, `sign`, `sign-index`, `keygen`, `sign-keys` for keys.json,
and `build --check` and `test --prebuilt` for runtime `wasm` (all offline).

`OCTIPUS_REF` pins the Octipus commit on `main` whose CLI every script
runs (54c78c0d, the merge of #681). `store sign`
and `store keys` refuse a CLI checkout that is not exactly that commit,
clean, and an ancestor of Octipus `origin/main`.

## How the CI works

### Pull requests: `pr.yml` and `pr-report.yml`

`pr.yml` has two jobs, both with a read-only token, for forks too:

- **`check`** (Check changed plugins (data only)) checks out the **base**
  commit into `base/` and builds its store tool there, the pull request's
  tree into `pr/` as data, and the Octipus CLI at the base's `OCTIPUS_REF`;
  it runs `store check`. Nothing of the pull request runs: not its tests,
  its server, its tools, schema or `OCTIPUS_REF`. It checks:
  1. no symbolic link or submodule anywhere in the pull request's tree;
  2. `published.json` and `revoked.json` against the base: no entry removed
     or changed; a record added to `published.json` must be exactly one the
     live signed index already has;
  3. for each changed plugin directory, exported from git (regular files
     only): `octipus-plugin.json` present (a legacy `plugin.json` is refused
     before `validate`, which would import its code), name and version rules
     (no reserved name, no build metadata), `octipus plugin validate`, the
     listing schema and text rules, README and CHANGELOG present and within
     64 KB and 32 KB, no committed signature, no `dependencies`, no
     `in-process` runtime, a `wasm` package's `Cargo.toml`, `Cargo.lock`
     and component present (nothing of it is built here), the install
     limits, a version greater than the published one, and the permissions
     diff (`package` ↔ `wasm` does not widen: both run sandboxed).
  It uploads only `check-result.json`.
- **`test`** (Plugin tests (sandboxed)) runs the base's `store test-plugins`:
  each changed plugin's `npm test --ignore-scripts` and a smoke run of its
  server (`initialize`, `tools/list`), both in bwrap with no network, a
  read-only system, and nothing of the runner's workspace. It passes or
  fails; it uploads nothing and nothing it prints reaches the report.

`pr-report.yml` runs on `workflow_run` from the default branch, with the
write token, and runs nothing of the pull request. It finds the pull request
from the event (head repository, branch and commit), lists its files and the
two jobs' outcomes through the API, downloads `check-result.json` as data,
validates it strictly ([`tools/store/src/check_result.rs`](tools/store/src/check_result.rs)),
and renders the comment itself (`store report`, built from the default
branch: [`tools/store/src/cmd/report.rs`](tools/store/src/cmd/report.rs)):
every string from the pull request sits in a code span or a fenced block
longer than any backtick run in it. It adds labels and never removes them:

- `needs-security-review`: a plugin asks for something new or wider, by
  Octipus's own rules (`diffPermissions` in `src/shared/plugin-permissions.ts`,
  mirrored in [`tools/store/src/permissions.rs`](tools/store/src/permissions.rs)):
  a host scope, a network host, a tool or a secret; a wider tool effect, or
  one moved to `read` (no per-call approval any more: it can run
  unattended); a new or retargeted command; a schedule's tool or cron; an added event handler; a
  changed prompt file or text (its sha256); prompt or context roles that
  reach more agents; another context tool; an added or changed page; other
  page files (the `ui` hash); a per-user store or a larger store quota;
  `trustedInput`; a higher `maxProtection`. A
  schedule's or a command's `input` alone, a setting, a removal (a store's
  too) or a narrowing (a smaller quota) is listed but does not add the
  label. (`secrets` and `settings` are read when the pinned CLI lists them,
  and as none when it does not; `store` is read as null when it is absent.)
  A wildcard network host with fewer than three labels after the `*`
  (`*.github.io`, `*.co.uk`) is a warning;
- `needs-maintainer-review`: the pull request touches anything outside
  `plugins/<name>/` (`published.json`, `revoked.json`, `keys/`, `tools/`,
  `site/`, the workflows, `OCTIPUS_REF`, `package*.json`, `tests/`, the
  template), or the check result is missing, invalid or contradicts its job.

A pull request can edit `pr.yml` itself: on `pull_request` the checks run the
pull request's own workflow and scripts, so their artifact and outcomes say
whatever it likes. So when the API's file list has any path outside
`plugins/<name>/`, the report shows no verdict at all: "Not checked: this
pull request changes repository files outside plugins/ … A maintainer must
review it by hand.", with both labels, decided before the artifact is read.
Code owners' review is what keeps such a change out of `main`.

Locally: `store check --plugin <name>` checks your commits against
`origin/main` (commit first: it reads git, not the working tree), and
`store test-plugins --plugin <name>` runs the sandboxed tests
(bwrap required).

### `main`: `build.yml`, and the rest

On every push to `main`, `build.yml` runs `store build`: it exports
the commit's tree from git and packs every version `published.json` does not
have, recording `build-record.json` (`{ schema, commit, packages: [{ name,
version, sha256, contentHash }] }`) as the artifact `build-record`. CI holds
no key and never signs. `site.yml` builds the site on pull requests that
touch it, and `test.yml` runs clippy, `cargo test` and `npm test`. The
workflows that need the CLI check out PatriceA/octipus at `OCTIPUS_REF`,
install the Rust release of its `rust/rust-toolchain.toml` with
`wasm32-wasip2`, and build `octipus` there (cached per `OCTIPUS_REF`); the
pull request gate builds the store tool and reads `OCTIPUS_REF` from the
base, never from the pull request. Node is used for the site only; every
`npm ci` runs with `--ignore-scripts`; every action is pinned to a commit
(checked against its tag).

### Branch protection (turn it on)

In the repository settings, for `main`:

1. **Require a pull request before merging**, with at least one approval,
   **Require review from Code Owners**, and dismiss stale approvals on new
   commits. [`.github/CODEOWNERS`](.github/CODEOWNERS) assigns everything
   outside `plugins/<name>/` (and the template) to the maintainer.
2. **Require status checks to pass**: `Check changed plugins (data only)`
   and `Plugin tests (sandboxed)` (and `npm test` from `test.yml`), with the
   branch up to date.
3. Do not allow force pushes or deletions. If you keep pushing the publish
   commit (`published.json`) directly, allow only the maintainer to bypass;
   otherwise send it as a pull request: CI accepts its new records only when
   they match the live signed index.

## Publishing

Publishing is three steps; only the middle one holds a key.

```
store publish build              no key: plan, pack, compare with CI, index template   → release/
store sign …                      the key session: pinned CLI only; asks, signs         → release/signed/
store publish finish …            no key: verify, published.json, the site              → dist/
```

### The keys

The marketplace has an offline **root** key (and a backup root) and
**signing** keys. Octipus ships only the root public keys; the root signs
`keys.json`, which endorses the signing keys; a signing key signs packages
and the index. See [keys/README.md](keys/README.md) for the layout and the
`keys.json` format.

Once:

1. Make the root key, a backup root and a signing key, each with its own
   passphrase, **outside this repository** (`octipus plugin keygen <prefix>
   --passphrase-file -`). Keep both roots offline.
2. Put the public halves in `keys/root/` and `keys/signing/`, name the
   signing key in `keys/endorsements.json`, and merge that (code owners).
3. Keep a copy of the root public key(s) on the root key and publishing
   machines, outside the repository: `store keys` and `store sign` take the
   root from there (`--root-pub`, required), never from `keys/`, so a pull
   request cannot choose it.
4. In the root key session, from a clean `main` equal to `origin/main`:
   `store keys sign --first --root-pub <root.pub> --key
   <root.key>` (directly: it refuses npm). It shows what keys.json
   endorses and revokes against the published one, has you type each added
   key id, then signs through the pinned CLI. Deploy
   `release-keys/keys.json` and `keys.json.sig` to the site.

### Every release

1. Merge the reviewed pull requests and wait for **Build** on the merge
   commit.
2. **Build** (no key; `gh` logged in, the CLI built in `../octipus` at
   `OCTIPUS_REF`, Node for the site):

   ```sh
   git switch main && git pull --ff-only
   npm ci --ignore-scripts
   cargo build --release --manifest-path tools/store/Cargo.toml
   store publish build
   ```

   It checks the worktree (clean, `main`, equal to `origin/main`) and the
   commit's tree (no link or submodule), and reads everything from a copy
   exported from git. It verifies the live `keys.json` with the root keys
   and the live `index.json` with an endorsed signing key, and refuses when
   `published.json` or `revoked.json` drops, changes or adds anything the
   signed index does not have, or when a record is malformed (name, `dir`,
   version, `commit` an ancestor of HEAD, canonical `signatureFile`). It
   packs each new version, compares it with CI's build record (a successful
   **push** run of `build.yml` on `main` for exactly this commit), rebuilds
   every published version byte for byte, and writes
   `release/release-plan.json`, the unsigned tarballs and the index
   template. It prints the git diff stat of everything outside the plugin
   directories since the last publish.

   `--index-from <file|url>` and `--keys-from <file|url>` replace the live
   files (tests); the first publish of all uses `--no-previous-index`.
   `--build-record <file>` and `--skip-ci-compare` bypass the CI compare only
   after you type `bypass the CI compare for <commit>`; the plan records it
   and `store sign` shows it.
3. **Sign** (the key session): run the binary directly, never through `npm`
   (npm would run a `presign` script and read the repository's `.npmrc`):

   ```sh
   store sign --plan release/release-plan.json \
     --key ~/octipus-keys/signing.key --root-pub ~/octipus-keys/root.pub
   ```

   `store sign` (its dependencies locked in `tools/store/Cargo.lock`) starts
   only git, `gh` (when
   installed) and the pinned CLI (HEAD exactly `OCTIPUS_REF`, clean, an
   ancestor of its `origin/main`). It verifies `keys.json` with your root key
   and the live index with an endorsed key, shows the diff stat outside the
   plugins, then for each package extracts the tarball (files and
   directories only) and checks name, version and content hash with the
   CLI. It trusts nothing in `release/` by itself (`build` ran npm packages
   on this machine): it exports `plugins/<name>` at the plan's commit from
   git's objects (as CI's build does: no checkout, no link) and hashes it
   with the pinned CLI, and takes CI's content hash from the build record of
   `build.yml`'s push run (through `gh`; without `gh`, it asks you to paste
   it from that run's log, or take it as `--ci-content-hash
   <name>@<version>=sha256:<hex>`; for a re-sign, from the last signed
   index). It signs only when git, the tarball, CI and the plan agree, shows
   them with the permissions, and asks you to type `sign <name> <version>`. It signs the
   extracted copy (the signature covers the content hash), verifies it, packs
   it again with its signature, fills the tarballs' sha256 and key id into
   the index, checks the index against the live one (nothing dropped or
   changed, no revocation undone), and asks before signing it. `--yes` skips
   the questions, with a loud banner. Read `git diff <last publish>..HEAD --
   tools/store` before a release when it changed.

   **Retry after a typo or interruption:** rerun the same signing command
   with `--retry`. It preserves the incomplete `release/signed/` directory
   in a unique `release/signing-recovery-*/signed/` archive, then repeats
   all checks and confirmations. A running signer blocks concurrent attempts;
   markers from exited processes are preserved and safely ignored. Nothing is
   uploaded by signing. Type
   `sign <name> <version>` for each package, then `sign the index` exactly.
   If `release/signed/signed.json` exists, signing already completed:
   continue with **Finish** below. Completed signing output is never
   replaced, even with `--retry`.

   Why packing after signing is safe: the signature is over the content hash,
   and the signature file is the one file the content hash leaves out, so the
   signed tarball has the same content hash as the unsigned one that was
   compared with CI; `store sign` checks that, and its sha256 goes into the
   index it then signs.
4. **Finish** (no key):

   ```sh
   store publish finish --plan release/release-plan.json [--stats stats.json]
   ```

   It verifies what sign wrote, adds the records to `published.json`, and
   assembles `dist/`: the tarballs, `index.json(.sig)`, `keys.json(.sig)`,
   the site, the listing images. It prints when the index and `keys.json`
   expire.
5. **Deploy** `dist/` as it is (`rsync -a --delete --filter 'P stats.json'
   dist/ <server>:/var/www/plugins.octipus.cc/`), and **commit and push
   `published.json`**.
6. **Republish at least weekly.** Octipus requires `expires` on the index
   and on `keys.json`. The index expires 30 days after `build`
   (`--index-expires-days`, at most 45: hosts refuse a longer life), and
   hosts warn their admins once the index they hold is more than 7 days
   old, so run the release again **at least weekly**, even with nothing
   new. `keys.json` expires 60 days after the root key signs it
   (`--expires-days`, at most 90): **renew it before it is 60 days old**
   (`build` warns when it expires before the index would). An expired one
   makes the whole marketplace unavailable to hosts. Scheduling both is the
   key holder's job: set reminders.

### Rotating a signing key

1. Make the new signing key, add it to `keys/signing/` and
   `keys/endorsements.json` beside the old one, and merge.
2. Root session: `store keys sign --root-pub <root.pub> --key
   <root.key>` (version + 1, both keys endorsed; type the new key id when
   asked, after checking it against your own record of the new key); deploy
   keys.json.
3. `store publish build --resign-to <new key id>`; `store sign` with the
   new key re-signs every live version (same content hash, rebuilt
   reproducibly; revoked versions keep their old signature); finish; deploy.
4. Remove the old key from `signingKeys` and add it to `revokedKeys` in
   `keys/endorsements.json`, merge, root-sign keys.json again, deploy.

If the old key leaked, do steps 1-2 with the old key already revoked; the
last index then verifies only with the old key: pass
`--previous-keys-from <the older keys.json>` to build and sign (both say so
loudly).

### Revoking

Append the version (`{ "name", "version", "reason" }`) or key (`{ "keyId",
"reason" }`) to [`revoked.json`](revoked.json), merge, and publish: the index
carries it in `revoked`. A revocation is never removed: CI refuses it, and
publish refuses an index that would drop it.

### Download counts

`store stats [--out stats.json] /var/log/nginx/access.log*` counts the
`GET /dl/<name>-<version>.tar.gz` answered 200 per plugin into
`stats.json` (`{ generatedAt, downloads: { "<name>": n } }`), and keeps
nothing else (no address, user agent or time). Run it on the web server or
the deploy machine, never in the key session; serve it as
`/stats.json` (unsigned, display only), and pass it to `finish --stats` to
show the counts on the site.

### Serving the site

`dist/` is static: HTML, `/_astro/`, `/dl/*.tar.gz`, `/index.json(.sig)`,
`/keys.json(.sig)`, `/stats.json`, and listing images under `/<name>/`. No
cookies, no analytics, no external scripts; the only remote resource is the
Manrope font.

The CSP allows exactly the two inline scripts of `site/src/scripts/`, by
the hash of their source, and the build fails on any other script, `on*`
attribute or `javascript:` URL in a page. The build writes the headers to
`dist/_headers` and the CSP to `dist/csp.txt`. With nginx, `add_header` in a
`location` replaces every `add_header` of the server, so repeat the security
headers in each location that adds its own:

```nginx
# /etc/nginx/snippets/octipus-plugins-security.conf
add_header Content-Security-Policy "<contents of dist/csp.txt>" always;
add_header Strict-Transport-Security "max-age=63072000; includeSubDomains" always;
add_header X-Content-Type-Options "nosniff" always;
add_header Referrer-Policy "no-referrer" always;
add_header Permissions-Policy "camera=(), microphone=(), geolocation=(), interest-cohort=()" always;
add_header Cross-Origin-Opener-Policy "same-origin" always;
add_header X-Frame-Options "DENY" always;
```

```nginx
server {
  listen 443 ssl;
  server_name plugins.octipus.cc;
  root /var/www/plugins.octipus.cc;
  include snippets/octipus-plugins-security.conf;

  location /dl/ {
    include snippets/octipus-plugins-security.conf;
    types { application/gzip gz; }
    add_header Cache-Control "public, max-age=31536000, immutable" always;
  }
  location ~ ^/(index|keys)\.json(\.sig)?$ {
    include snippets/octipus-plugins-security.conf;
    default_type application/json;
    types { application/json json sig; }
    add_header Cache-Control "public, max-age=300" always;
  }
  location = /stats.json {
    include snippets/octipus-plugins-security.conf;
    add_header Cache-Control "public, max-age=300" always;
  }
}
```

Take the CSP from `dist/csp.txt` after each publish (it changes only when
the scripts do).

## Index v2

`https://plugins.octipus.cc/index.json`, signed by `index.json.sig` over its
exact bytes. It is backward compatible: a v1 host reads `name`, `version`,
`description`, `url` and `sha256` and ignores the rest.

```json
{
  "schema": 2,
  "generatedAt": "2026-11-10T12:00:00Z",
  "expires": "2026-12-10T12:00:00Z",
  "publisher": "Octipus",
  "url": "https://plugins.octipus.cc/index.json",
  "packages": [{
    "name": "weekly-review", "version": "1.2.0", "description": "…",
    "url": "https://plugins.octipus.cc/dl/weekly-review-1.2.0.tar.gz",
    "sha256": "<hex>", "contentHash": "sha256:<hex>", "apiVersion": "1.0.0", "minOctipus": "0.7.0",
    "title": "Weekly review", "summary": "…", "category": "productivity", "tags": ["tasks", "notes"],
    "icon": "https://plugins.octipus.cc/weekly-review/icon.png", "screenshots": ["…"],
    "homepage": "https://…", "author": { "name": "…", "url": "https://…" },
    "readme": "…", "changelog": "…",
    "publisher": "Octipus", "license": "MIT", "publishedAt": "…", "keyId": "ed25519:<hex>",
    "permissions": {
      "name": "weekly-review", "version": "1.2.0", "apiVersion": "1.0.0", "runtime": "package",
      "host": ["notes:write", "store:read", "store:write", "tasks:read"], "network": [],
      "secrets": [], "settings": [], "store": { "quotaBytes": 5242880 },
      "tools": [{ "name": "review", "effect": "read" }, { "name": "save", "effect": "write" }],
      "effects": { "read": 1, "write": 1, "external": 0 },
      "contributions": {
        "commands": [{ "name": "review", "tool": "review" }],
        "schedules": [{ "id": "friday", "cron": "0 16 * * 5", "tool": "review", "input": { "days": 7 } }],
        "events": [],
        "prompt": { "file": "prompt.md", "sha256": "<hex of its bytes>", "roles": ["assistant"] },
        "context": null
      },
      "pages": [{ "path": "review", "title": "Weekly review", "entry": "index.html" }],
      "ui": { "dir": "ui", "sha256": "<hex>" },
      "trustedInput": false, "maxProtection": 1
    },
    "deprecated": null
  }],
  "revoked": [{ "name": "x", "version": "1.0.0", "reason": "…" }, { "keyId": "ed25519:…", "reason": "…" }]
}
```

- `permissions` is exactly what `octipus plugin permissions --json` prints for
  the package, key for key and in its order: the secrets' and settings'
  names, the per-user store's quota (`store`, right after `settings`:
  `{ "quotaBytes": n }` with n from 1024 to 20971520, `{}` in the manifest
  printing the default 5242880, and null without a store; a CLI from before
  the store prints no `store`, and a host reads a listing without it as
  null), what each command, schedule
  and event is bound to (its tool; a schedule's cron and `input` when it has
  one), the prompt file's sha256 and roles, the context tool and roles,
  every page's path, title and entry, and the page files' hash (`ui`, null
  without pages); lists sorted, `roles` left out when there are none. A host
  recomputes it from the downloaded package and refuses an install when the
  two differ in anything; it refuses the old shape (`pages` a count,
  `prompt` a boolean) outright. `tools/store/src/permissions.rs` checks the
  exact form wherever an index entry or a `published.json` record is made
  or read.
- `expires` is required: `generatedAt` + 30 days (`publish build
  --index-expires-days <n>`, at most 45; Octipus refuses an index without
  `expires` or with a longer life). A host refuses an expired index and
  warns its admins once the last index it accepted is more than 7 days old:
  the key holder publishes again (build, sign, finish; a release with
  nothing new only re-signs the index) at least weekly and always before
  `expires`. Nothing here schedules that: set yourself a reminder.
- Every published version is listed, newest first per plugin; `readme` and
  `changelog` ride on the newest entry of each plugin only (older entries
  have `null`), to keep the index far below a host's 1 MB cap.
- Listing metadata comes from the current `marketplace.json`, which can
  change without a new version. Icons and screenshots are always under
  `https://plugins.octipus.cc/<name>/`, tarballs under `/dl/` on the same
  origin, and `homepage` and `author.url` are https (the host drops
  anything else). README and CHANGELOG stay within 64 KB and 32 KB here (the
  host reads at most 200k and 100k characters).
- `keyId` is informational: a host takes the key from the signature.

## Developing

```sh
npm ci --ignore-scripts
cargo test --manifest-path tools/store/Cargo.toml   # the store tool: unit tests, the security regressions, the PR gate, build/sign/finish end to end
cargo clippy --all-targets --manifest-path tools/store/Cargo.toml -- -D warnings
npm test               # the site
npm run build:site     # the empty marketplace, into dist/
npm run dev:site
```

The integration tests need the pinned CLI: `$OCTIPUS_CLI`, or the binary
built in `$OCTIPUS` (default `../octipus`) at `OCTIPUS_REF`, clean
(`tools/store/tests/common/market.rs` checks it as the store does). The site build
stages assets in the checkout so `TMPDIR` can be on another filesystem.
bwrap is needed for the
sandboxed-test test. The end-to-end test makes a temporary marketplace with
throwaway encrypted root and signing keys, publishes the reader fixture
twice, rotates the signing key, and replays the review's attacks;
`wasm_e2e.rs` takes the wasm-reader fixture from submission to the signed
index (it needs `wasm32-wasip2` and the Rust release of `OCTIPUS_REF`). The
site's tests build the store tool with cargo (`STORE_BIN` names a built one
instead).

The site's design (`site/src/design/`) is a stand-in for the octipus.cc
design source: see [its README](site/src/design/README.md).
