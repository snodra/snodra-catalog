<p align="center">
  <img alt="Snodra Catalog mascot" src="docs/assets/brand/svg/snodra-catalog.svg" width="160">
</p>

<h1 align="center">Snodra Catalog</h1>

<p align="center">
  The add-on that gives Snodra Server's schema catalogue a memory: contract history, compatibility policies, deprecation, retirement and audit, shared by every hub.
</p>

<p align="center">
  <a href="https://github.com/snodra/snodra-catalog/actions/workflows/ci.yml"><img alt="ci" src="https://github.com/snodra/snodra-catalog/actions/workflows/ci.yml/badge.svg"></a>
  <a href="https://github.com/snodra/snodra-catalog/releases"><img alt="release" src="https://img.shields.io/github/v/release/snodra/snodra-catalog"></a>
  <a href="https://hub.docker.com/r/snodra/snodra-catalog"><img alt="docker" src="https://img.shields.io/docker/v/snodra/snodra-catalog?label=docker"></a>
  <img alt="Rust" src="https://img.shields.io/badge/Rust-1.99.1-000000?logo=rust&logoColor=white">
  <a href="https://snodra.damoreira.com/docs/"><img alt="docs" src="https://img.shields.io/badge/docs-snodra.damoreira.com-0B5FFF"></a>
  <a href="LICENSE"><img alt="license" src="https://img.shields.io/badge/license-Apache--2.0-blue"></a>
</p>

---

## What it is

Snodra Server keeps no state: its schema catalogue shows the contracts the services register now,
and forgets a contract when its last instance leaves. This add-on remembers. It connects to the
servers like any other Snodra service, records every contract version they see in PostgreSQL, checks
each new document version against the recorded ones under the type's compatibility policy, and keeps
the deprecation and retirement of contracts and an audit of who changed what. Every hub reads the
same history, so a pod that registers on any hub is checked the same way.

- **History.** Every contract version any hub accepted, with both documents, first and last seen,
  and the services that registered it.
- **Compatibility.** Each new document version is checked against the recorded ones under the
  type's policy (`BACKWARD` by default); the hubs warn about, or refuse, a breaking registration.
- **Lifecycle.** Deprecate a contract (with a message and a retirement date) or retire it; the hubs
  tell its callers and refuse new registrations of a retired contract.
- **Audit.** Who registered, set a policy, deprecated or retired what, and when.
- **A CI check.** `snodra-catalog check` asks the catalogue whether a schema file would break its
  readers before anything is deployed.
- **An export.** `snodra-catalog export` writes a hub's live catalogue as JSON Schema files and an
  index, for client generators.

> The hubs call the add-on from Snodra Server 0.12.0; the Accept action of the dashboard needs 0.14.0. With an earlier hub, the add-on registers
> and answers `Check`, but no hub records registrations. The dashboard's history, audit and
> policy and lifecycle actions need Snodra Server 0.13.0.

The documentation, with the install, the compose file with PostgreSQL, the ACL rights and the
operation, is on the site: [Schema catalogue add-on](https://snodra.damoreira.com/docs/tools/catalog/).

## Quick start

A hub, PostgreSQL and the add-on with Docker Compose:

```yaml
services:
  snodra-server:
    image: snodra/snodra-server:latest
    ports: ["7000:7000", "7001:7001"]
  catalog-db:
    image: postgres:18
    environment:
      POSTGRES_USER: catalog
      POSTGRES_PASSWORD: secret
      POSTGRES_DB: catalog
    healthcheck:
      test: ["CMD-SHELL", "pg_isready -U catalog -d catalog"]
      interval: 5s
      timeout: 3s
      retries: 10
  snodra-catalog:
    # Built from the release's tag; once the release's image step has run, use
    # `image: snodra/snodra-catalog:0.2.0` instead.
    build:
      context: https://github.com/snodra/snodra-catalog.git#v0.2.0
    environment:
      SNODRA_SERVER_ADDRESS: static://snodra-server:7000
      SNODRA_CATALOG_DATABASE_URL: postgres://catalog:secret@catalog-db:5432/catalog
    restart: unless-stopped
    depends_on:
      snodra-server:
        condition: service_started
      catalog-db:
        condition: service_healthy
```

The image `snodra/snodra-catalog` is pushed to Docker Hub by the release's image step, which runs
once the repository's Docker Hub secrets are set (see [Releases](#releases)); it is not there yet,
so the compose file builds the image from the release's tag. Once a version's image is published,
replace the `build:` with `image: snodra/snodra-catalog:<version>`.

Or the binary from a [release](https://github.com/snodra/snodra-catalog/releases) (Linux and Windows;
macOS when a macOS runner was free, see [Releases](#releases)):

```sh
SNODRA_SERVER_ADDRESS=static://hub:7000 \
SNODRA_CATALOG_DATABASE_URL=postgres://catalog:secret@db:5432/catalog \
snodra-catalog
```

It registers with every hub as the service `snodra-catalog` (the library sets `SNODRA_SERVICE_NAME`
to it when unset) and runs its migrations at startup. Several replicas may run against one database.

- `snodra-catalog` runs it;
- `snodra-catalog --health-check` probes the local gRPC health service (exit 0 when `SERVING`; the
  image's `HEALTHCHECK`);
- `snodra-catalog --version` prints the version;
- `snodra-catalog check …` checks a schema file against the catalogue (see [The CI check](#the-ci-check)).

## Settings

| Variable | Default | Meaning |
|---|---|---|
| `SNODRA_CATALOG_DATABASE_URL` | required | the PostgreSQL database, `postgres://user:password@host:port/db` (never logged) |
| `SNODRA_CATALOG_ENFORCEMENT` | `warn` | `warn`: the hubs accept an incompatible or content-changed registration with a warning; `refuse`: they refuse it |
| `SNODRA_CATALOG_DEFAULT_POLICY` | `BACKWARD` | the policy of a type without its own (see [Compatibility](#compatibility)) |
| `SNODRA_CATALOG_AUDIT_RETENTION_DAYS` | `400` | how long audit entries are kept; `0` keeps them for ever |
| `SNODRA_CATALOG_HEALTH_LISTEN` | `0.0.0.0:7090` | the gRPC health service (`grpc.health.v1.Health`), or `off` |
| `SNODRA_OTLP_ENDPOINT` | unset | where metrics are pushed over OTLP gRPC; unset exports nothing |

The hub connection is the library's: `SNODRA_SERVER_ADDRESS`, `SNODRA_SERVER_TOKEN` (or OAuth2, mTLS)
and the other `SNODRA_*` settings of `snodra-messaging`. Logs are JSON lines on stdout, filtered by
`RUST_LOG` (default `info`). An unknown `SNODRA_CATALOG_*` variable is a startup warning; a wrong value
stops the start with a message naming the variable.

## The CI check

`snodra-catalog check` asks the catalogue, through a hub, how a schema file compares with the
recorded history, before the service carrying it is deployed. It connects as the service
`snodra-catalog-check`, registers no handler, sends one `snodra.catalog.Check` query and records
nothing.

```sh
snodra-catalog check --hub hub.example.com:7000 \
  --type orders.PlaceOrder --kind command \
  --payload-version 2 --schema schemas/orders.PlaceOrder.v2.json \
  --response-version 1 --response-schema schemas/orders.PlaceOrder.reply.v1.json
```

```text
incompatible: command orders.PlaceOrder v2/1 (policy BACKWARD)
  payload v2: /properties/total: required by the reader, absent from the writer
```

| Argument | Meaning |
|---|---|
| `--hub` | the hub's gRPC address (`host:port`, `static://host:port`, `dns:///name:port`); default `SNODRA_SERVER_ADDRESS` |
| `--token` | the hub token. Prefer `SNODRA_SERVER_TOKEN` or `SNODRA_SERVER_TOKEN_FILE`, read by default: a command-line argument is visible to other processes on the machine. TLS and OAuth2 come from the library's `SNODRA_SERVER_*` variables |
| `--type`, `--kind` | the message type and `command`, `query` or `event` |
| `--payload-version`, `--schema` | the payload's version and its JSON Schema file |
| `--response-version`, `--response-schema` | the response's version and file (commands and queries; an event has none) |
| `--strict` | fail when the checker cannot prove compatibility |
| `--generated` | the files were generated by a Snodra library, not written by hand (see below) |

It prints one line with the verdict, the contract, the policy and the lifecycle, then one line per
reason. Exit codes:

| Exit | When |
|---|---|
| `0` | `compatible`, `new`, or `cannot-prove` without `--strict` |
| `1` | `incompatible`, `content-changed`, `retired`, or `cannot-prove` with `--strict` |
| `2` | a usage error, an unreadable file, a hub that does not answer or refuses the session, or no catalogue registered on the hub |

A file is read as a checked-in override (`schemaOverride: true`): standard JSON Schema, where an
object without `additionalProperties` is open. That is what a hand-written schema in a repository
usually is. Pass `--generated` for a file a library generated (for example one exported from a
service's declared contract): the checker then reads an object that declares properties without
`additionalProperties` as closed, as the libraries write it (see [Compatibility](#compatibility)).

A GitHub Actions step (pin the release you want):

```yaml
- name: the contract stays compatible
  env:
    SNODRA_SERVER_TOKEN: ${{ secrets.SNODRA_SERVER_TOKEN }}
  run: |
    curl -fsSL https://github.com/snodra/snodra-catalog/releases/download/v0.2.0/snodra-catalog-v0.2.0-x86_64-unknown-linux-musl.tar.gz | tar xz
    ./snodra-catalog check --hub hub.example.com:7000 \
      --type orders.PlaceOrder --kind command \
      --payload-version 2 --schema schemas/orders.PlaceOrder.v2.json \
      --response-version 1 --response-schema schemas/orders.PlaceOrder.reply.v1.json
```

On a hub with access control, the check service needs an ACL entry like any caller (a token for
`snodra-catalog-check`); `snodra.catalog.Check` needs no `send` pattern: any authenticated client
may send it.

## Exporting the catalogue

`snodra-catalog export` writes a hub's live catalogue (the contracts the connected services declare
now) as JSON Schema files, for client generators. It reads the hub's `snodra.hub.v1.Catalog` gRPC
service once (`List` with the event contracts) and needs neither the add-on nor PostgreSQL: any
Snodra Server 0.15.0 or later answers.

```sh
export SNODRA_SERVER_TOKEN_FILE=/run/secrets/snodra-token   # or SNODRA_SERVER_TOKEN
snodra-catalog export --hub hub.example.com:7000 --out contracts --events
```

```text
contracts/
  index.json
  orders.PlaceOrder/v1-r1.payload.schema.json
  orders.PlaceOrder/v1-r1.response.schema.json
  orders.FindOrders/v2-r1.payload.schema.json
  orders.FindOrders/v2-r1.response.schema.json
  events/shipping.OrderShipped/v3.schema.json
```

| Argument | Meaning |
|---|---|
| `--hub` | the hub's gRPC address (`host:port`, `static://host:port`, `dns:///name:port`; the first hub of a list); default `SNODRA_SERVER_ADDRESS` |
| `--out` | the directory to write; it must be new or empty |
| `--type` | export only this type; repeat it for several. Each must be live |
| `--events` | write the live event contracts too, under `events/`. Needs Snodra Server 0.15.0 or later: an older hub answers with no events, without an error |
| `--format` | `json-schema`, the only format |
| `--token` | the hub token. Prefer `SNODRA_SERVER_TOKEN` or `SNODRA_SERVER_TOKEN_FILE`, read by default: a command-line argument is visible to other processes on the machine |

The call authenticates like a hub client: a token from the hub's ACL, an OAuth2 access token
(`SNODRA_SERVER_OAUTH2_*`, client id `snodra-catalog-export` unless set) or a client certificate
(`SNODRA_SERVER_TLS_*`), with TLS from the library's `SNODRA_SERVER_TLS_*` variables.

Each file is the hub's canonical document with `$id` set to `snodra:<type>:<kind>:v<payload>`
(`snodra:<type>:<kind>:v<payload>:r<response>` for a response) and `title` set to the type name when
the document has none. `index.json` lists one row per contract:

```json
[
  {
    "type": "orders.PlaceOrder", "kind": "command",
    "payloadVersion": 1, "responseVersion": 1,
    "shared": false, "subscription": false, "override": false,
    "payloadHash": "4f1c…", "responseHash": "9a02…",
    "files": ["orders.PlaceOrder/v1-r1.payload.schema.json", "orders.PlaceOrder/v1-r1.response.schema.json"]
  },
  {
    "type": "shipping.OrderShipped", "kind": "event",
    "payloadVersion": 3, "responseVersion": null,
    "shared": false, "subscription": false, "override": false,
    "payloadHash": "c7e9…", "responseHash": null,
    "files": ["events/shipping.OrderShipped/v3.schema.json"]
  }
]
```

`override` says the documents are checked-in overrides rather than library-generated; the hashes
are the SHA-256 of the canonical documents, as the hub's dashboard and `Catalog` service show them. A
type name is its directory name when it matches `^[A-Za-z0-9_.-]{1,200}$` and is safe on Linux,
macOS and Windows: not `.`, `..`, `events` or `index.json` in any letter case, not a Windows device
name before its first `.` (`CON`, `PRN`, `AUX`, `NUL`, `COM1`–`COM9`, `LPT1`–`LPT9`, any case), not
ending in `.` or a space, not starting with `sha256-`, and not a name another type differs from only
in letter case. Any other name becomes `sha256-<hex of the name>`: read `files` in the index rather
than guessing paths. Nothing is ever written outside `--out`, and a failed export leaves nothing: into
an existing empty directory (a mounted volume, `.`) the files go straight in and a failure removes
what the run wrote there; a new `--out` is written as a temporary sibling `<out>.tmp-<pid>`, renamed
to `--out` once complete.

| Exit | When |
|---|---|
| `0` | written |
| `2` | a usage error, a hub that does not answer or refuses the call, a `--type` that is not live, an `--out` that is not empty, or a hub whose catalogue is off (`the catalogue is off on this hub`; nothing is written) |

Generators then read the files, one language per tool the site names:

```sh
# TypeScript, Go and Kotlin: quicktype
npx quicktype --src-lang schema --lang typescript --out src/contracts.ts \
  contracts/orders.PlaceOrder/v1-r1.payload.schema.json contracts/orders.PlaceOrder/v1-r1.response.schema.json
npx quicktype --src-lang schema --lang go --package contracts --out contracts.go \
  contracts/orders.PlaceOrder/*.schema.json
npx quicktype --src-lang schema --lang kotlin --framework just-types --out Contracts.kt \
  contracts/orders.PlaceOrder/*.schema.json

# Python: datamodel-code-generator (pydantic models)
datamodel-codegen --input contracts/orders.PlaceOrder/v1-r1.payload.schema.json \
  --input-file-type jsonschema --output-model-type pydantic_v2.BaseModel --output place_order.py
```

The export documents the wire; it does not replace the library. A service still declares and
sends its contracts through its Snodra library's own message types (the library generates their
schemas and the hub checks them at registration), so generated types must match those message
types, not stand in for them. Use them for clients outside a Snodra library, for documentation, or
to check by hand what a type looks like on the wire.

## The reserved types

The hubs call the add-on through the types `snodra.catalog.*`, JSON payloads in camelCase. A hub
refuses their registration from any service but `snodra-catalog`.

| Type | Kind | What it does |
|---|---|---|
| `snodra.catalog.Check` | query | how each contract (at most 256) compares with the history; records nothing |
| `snodra.catalog.Record` | command | records the contracts of a registration a hub accepted, with their verdicts (the hubs only); answers the conflicts it found |
| `snodra.catalog.History` | query | the recorded versions, a page (at most 500) at a time |
| `snodra.catalog.Lifecycle` | query | every deprecated or retired contract and every type's own policy (at most 50 000 of each; `truncated` past that) |
| `snodra.catalog.Audit` | query | the audit trail, newest first, a page at a time |
| `snodra.catalog.SetPolicy` | command | sets a type's policy |
| `snodra.catalog.Deprecate` | command | deprecates a contract, with a message and an optional retirement date |
| `snodra.catalog.Undeprecate` | command | makes a contract active again |
| `snodra.catalog.Retire` | command | retires a contract now |
| `snodra.catalog.Accept` | command | accepts a contract recorded with a breaking verdict, or with a conflicting content |

A contract is the routing identity: `(type, payload version, response version)` for a command or a
query, `(type, payload version)` for an event (response version 0). `Check` answers per contract
one verdict, the worst of its lines: `retired`, `content-changed`, `incompatible`, `cannot-prove`,
`compatible` or `new`, with the policy, the reasons, the lifecycle and the add-on's enforcement.

- a document version not recorded is compared with the lower versions of its line, or answers
  `new` when there is none;
- a recorded version with the same canonical content (keys sorted, no insignificant whitespace)
  answers the verdict it was recorded with when that was `incompatible` or `content-changed` and no
  admin accepted it (`Accept`), so a breaking version a hub let through (warned, or unchecked during
  an outage and judged later) never becomes the baseline by being recorded; a version recorded
  unchecked is compared with the lower versions again; otherwise `compatible`: nothing new;
- a recorded version with other content is `content-changed` (the first content stays on the line).
  When a hub records another content for a recorded version (two hubs, or a pod that changed its
  documents without a new version), the other content is kept apart as a conflict, audited
  `content-changed` with both hashes and returned in `Record`'s answer; both contents then answer
  `content-changed` until an admin accepts the contract;
- a contract retired, or deprecated with a retirement date that has passed, is `retired`.

A `Check` carries at most 256 contracts; each schema document is at most 64 KiB in its canonical
form and nested at most 100 levels (the hub's limits); a larger one is refused. The comparisons
run off the add-on's request threads, each within one million schema node visits: past that the
answer is `cannot-prove` with the reason `too complex to compare`.

The admin commands carry the `actor` the hub sets from the caller (its ACL entry, JWT subject or
dashboard token); a command without one is refused. A refusal (a missing actor, an unknown policy,
a limit too high) is a handler error with a short message and the details `{"code":"INVALID_REQUEST"}`,
which the hub answers as `INVALID_REQUEST`; a database failure has the details
`{"code":"UNAVAILABLE"}`.

## Tables

The migrations (`migrations/`) create:

| Table | Holds |
|---|---|
| `catalog_versions` | one row per contract: both documents, their SHA-256, first and last seen, the services that registered it |
| `catalog_documents` | the version lines: per type, role (`payload`, `response`, `event`) and version, the first document recorded, whether it is a checked-in override, the verdict and reasons it was recorded with, and who accepted it and when |
| `catalog_conflicts` | another content recorded for a version already on its line: its hash and document, the hash on the line, the hub, and who accepted it and when |
| `catalog_policies` | a type's own policy (none: the default) |
| `catalog_lifecycle` | a contract's state (`deprecated`, `retired`), message and retirement date (none: active) |
| `catalog_audit` | at, actor, hub id, action (`registered`, `content-changed`, `policy-set`, `deprecated`, `undeprecated`, `retired`, `accepted`), subject and detail |

## Operation

- **Several hubs, several replicas.** Every hub that accepts a registration records it. Each write is
  one transaction and idempotent: one version row per contract, and one `registered` audit entry per
  contract, instance, documents and verdict, however many hubs record it (a stable instance id that
  comes back with other documents, or the same ones judged otherwise, is audited again).
- **Health.** `SERVING` while at least one hub has the add-on registered and the database answers.
- **Audit paging.** `Audit` pages by entry id, newest first (`before` is the previous page's `next`).
  Ids are taken when a transaction starts writing and become visible when it commits, so an entry
  whose transaction commits after a page was read, with an id below that page's last, is not on the
  next page; it shows on a fresh first read. Acceptable for an audit view, which is read again from
  the top.
- **Admin commands, one at a time per contract.** The commands on one contract (and `SetPolicy` on
  one type) run one after the other, so each audit entry names the state the previous one left.
  `Deprecate` refuses a retired contract (also one whose retirement date has passed):
  `Undeprecate` it first.
- **Clocks.** A version's first and last seen and a `registered` entry's time are the hub's clock
  (`Record.at`, when it accepted the registration); admin entries and the lifecycle use the
  add-on's.
- **Audit retention.** Entries older than `SNODRA_CATALOG_AUDIT_RETENTION_DAYS` are deleted hourly.
  Versions, documents, policies and lifecycle are never deleted.
- **Access control.** The hub's ACL entry of the add-on needs `catalog = true` (only service
  `snodra-catalog` may register `snodra.catalog.*`). `Check`, `History` and `Lifecycle` may be sent
  by any authenticated client; `Audit`, `SetPolicy`, `Deprecate`, `Undeprecate`, `Retire` and `Accept` need
  `catalog-admin = true`; `Record` is refused from every client (the hubs send it).
- **Image.** `snodra/snodra-catalog:X.Y.Z` is distroless and runs as `nonroot`; its `HEALTHCHECK`
  runs `--health-check` on port 7090.
- **Backups.** The database is the only state: back it up like any PostgreSQL database. A hub keeps
  only caches.

## Compatibility

A type has one policy, `BACKWARD` by default: `BACKWARD`, `FORWARD`, `FULL` or `NONE`, and the
`_TRANSITIVE` form of the first three (`NONE` compares nothing, so it has none).

The payload documents of a type form one version line and its response documents another (an event
has only the payload line). A new document version is compared with the highest recorded lower
version of its line, or with every lower one under a `_TRANSITIVE` policy. A version already recorded
is compared for content (and answers its recorded breaking verdict until accepted, see above), and a
document version unchanged in a new contract is not checked again.

The reader of a payload is the new handler; the reader of a response is the old caller. So a response
gets the reverse check of a payload:

| Policy | Payload, event | Response |
|---|---|---|
| `BACKWARD` | the new version reads the old | the old version reads the new |
| `FORWARD` | the old version reads the new | the new version reads the old |
| `FULL` | both | both |
| `NONE` | nothing | nothing |

"Reads" means that every document the writer's schema accepts is accepted by the reader's. The checker
compares the JSON Schema subset the official libraries generate:

- `type` (one name or a list; `number` covers `integer`), `enum` (a writer writes only its enum's
  values, so `{"type":"number","enum":[1,2]}` writes integers);
- strings: `contentEncoding` (bytes are `{"type":"string","contentEncoding":"base64"}`);
- objects: `properties`, `required`, `additionalProperties` (`false`, `true`, or a schema for a map);
- arrays: `items`, `uniqueItems` (sets);
- `anyOf` and `oneOf`: a reader reads a writer when one of its branches reads each writer branch;
  `anyOf [X, {"type": "null"}]` is the libraries' optional value. A `oneOf` whose branches may overlap
  (same or overlapping types) cannot be proved;
- `title`, `description`, `$schema`, `format`, `default` and `examples` are ignored.

What an object writer may write beyond the properties it declares:

- nothing, when `additionalProperties` is `false`;
- properties of the `additionalProperties` schema, when it is `true` or a schema (a map);
- nothing, when it declares properties and says nothing about `additionalProperties`: that is the
  libraries' shape for a struct or a class, and they write only the declared fields;
- anything otherwise: `true`, `{}` (the libraries' `JsonNode`, `Any`, `serde_json::Value`, `interface{}`)
  and `{"type": "object"}` without properties. A property it requires without declaring it may hold any
  value (or the map's).

A checked-in override schema (`schemaOverride` in a registration) is hand-written, so it is read as
standard JSON Schema: an override that declares properties without `additionalProperties` may write
any other property.

A reader that does not know a property ignores it, unless its `additionalProperties` is `false`. Any
other keyword (`$ref`, `$defs`, `allOf`, `patternProperties`, `if`, `const`, `minimum`, …) answers
**cannot prove**, naming the keyword: the checker never calls compatible what it cannot compare. The
response of a subscription query is generated with `$defs` (its initial and update documents), so it
always answers cannot prove.

Each answer comes with short reasons that name the JSON path, for example
`/properties/total: required by the reader, absent from the writer`.

## Contributing

Branches off `main`, conventional commits, a pull request with a green workflow.

The tests run PostgreSQL 18 in containers, and the end-to-end tests (`tests/e2e.rs`,
`tests/export.rs`) a hub from its image, named in full by `SNODRA_SERVER_IMAGE` (CI pins it in
`.github/workflows/ci.yml`; the repository variable `SNODRA_SERVER_VERSION` overrides the pin).
Docker must be running.

`export`'s `Catalog` client is generated (`build.rs`, protoc) from `proto/hub.proto`, a
byte-identical copy of snodra-server's `proto/hub.proto`; when the server's changes, copy it again.
`scripts/check-proto-sync.sh` compares the two (CI's `proto-sync` job, against the server's `main`).

```sh
SNODRA_SERVER_IMAGE=snodra/snodra-server:0.15.0 cargo test -- --test-threads=1
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

## Releases

Versions are cut by CI from the commit types. Nobody pushes a tag. When the checks pass on a push to
`main`, the subjects since the last `v*` tag decide (none yet: the first release is `0.1.0`). Any
`feat` is the next minor. Otherwise any `fix` or `perf` is the next patch. Anything else (`docs`,
`test`, `chore`, `ci`, `refactor`, `build`, `style`) releases nothing.

Before anything is tagged, CI builds the new version as the release will: every required binary target and
the amd64 image. Then it commits `release: X.Y.Z` (the version in `Cargo.toml`, `Cargo.lock` and this
README) and tags `vX.Y.Z`. The release workflow builds the binaries again from the tag. Once every
required one is built, it pushes the image `snodra/snodra-catalog:X.Y.Z` and checks that the image reports
that version. The GitHub release comes last, with the binaries attached. Pull before you push: `main`
then carries that commit.

- The image needs the repository secrets `DOCKERHUB_USERNAME` and `DOCKERHUB_TOKEN`. Without them the
  release skips the image with a notice and still publishes the binaries; once they are set, run the
  `release` workflow by hand with the tag to push its image.
- The macOS archives are best-effort: GitHub's macOS runners are often unavailable, so a macOS build that
  fails, runs past 45 minutes or gets no runner holds nothing back. The tag, the image and the GitHub release
  go out with the Linux and Windows archives, the release notes list the platforms attached and the run shows a
  warning. Once macOS runners are free, run the `release` workflow by hand with the tag: it builds only
  the archives the release lacks and attaches them, and pushes the same image again.
- Below 1.0.0, any `type!:` subject and any line starting `BREAKING CHANGE:` count as a minor, never
  a major. 1.0.0 is declared by hand.
- Only tags shaped `vN.N.N` count. The highest one reachable from `main` is the last release.
- `scripts/next-version.sh` holds the rule. `for t in scripts/*.test.sh; do sh "$t"; done` tests it.

If a release fails halfway (the tag exists, some artifacts do not), use **Re-run failed jobs** on that
run, or run the `release` workflow by hand with the existing tag. Both repeat only what is safe to
repeat.

## License

[Apache-2.0](LICENSE) © 2026 Guilherme D'Amoreira.
