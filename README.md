<h1 align="center">Snodra Catalog</h1>

<p align="center">
  The add-on that gives Snodra Server's schema catalogue a memory: contract history, compatibility policies, deprecation, retirement and audit, shared by every hub.
</p>

<p align="center">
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

> This repository is new: the checker, the store and the handlers are here; the `check` command for
> CI, the image and the release pipeline follow, with a Snodra Server release that calls the add-on.

## Running it

```sh
SNODRA_SERVER_ADDRESS=static://hub:7000 \
SNODRA_CATALOG_DATABASE_URL=postgres://catalog:secret@db:5432/catalog \
snodra-catalog
```

It registers with every hub as the service `snodra-catalog` (the library sets `SNODRA_SERVICE_NAME`
to it when unset) and runs its migrations at startup. Several replicas may run against one database.

- `snodra-catalog` runs it;
- `snodra-catalog --health-check` probes the local gRPC health service (exit 0 when `SERVING`);
- `snodra-catalog --version` prints the version.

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

## The reserved types

The hubs call the add-on through the types `snodra.catalog.*`, JSON payloads in camelCase. A hub
refuses their registration from any service but `snodra-catalog`.

| Type | Kind | What it does |
|---|---|---|
| `snodra.catalog.Check` | query | how each contract (at most 256) compares with the history; records nothing |
| `snodra.catalog.Record` | command | records the contracts of a registration a hub accepted (the hubs only) |
| `snodra.catalog.History` | query | the recorded versions, a page (at most 500) at a time |
| `snodra.catalog.Lifecycle` | query | every deprecated or retired contract and every type's own policy |
| `snodra.catalog.Audit` | query | the audit trail, newest first, a page at a time |
| `snodra.catalog.SetPolicy` | command | sets a type's policy |
| `snodra.catalog.Deprecate` | command | deprecates a contract, with a message and an optional retirement date |
| `snodra.catalog.Undeprecate` | command | makes a contract active again |
| `snodra.catalog.Retire` | command | retires a contract now |

A contract is the routing identity: `(type, payload version, response version)` for a command or a
query, `(type, payload version)` for an event (response version 0). `Check` answers per contract
one verdict, the worst of its lines: `retired`, `content-changed`, `incompatible`, `cannot-prove`,
`compatible` or `new`, with the policy, the reasons, the lifecycle and the add-on's enforcement.

- a document version not recorded is compared with the lower versions of its line, or answers
  `new` when there is none;
- a recorded version with the same canonical content (keys sorted, no insignificant whitespace) is
  `compatible`: nothing new; with other content, `content-changed` (the first content is kept);
- a contract retired, or deprecated with a retirement date that has passed, is `retired`.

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
| `catalog_documents` | the version lines: per type, role (`payload`, `response`, `event`) and version, the first document recorded and whether it is a checked-in override |
| `catalog_policies` | a type's own policy (none: the default) |
| `catalog_lifecycle` | a contract's state (`deprecated`, `retired`), message and retirement date (none: active) |
| `catalog_audit` | at, actor, hub id, action (`registered`, `policy-set`, `deprecated`, `undeprecated`, `retired`), subject and detail |

## Operation

- **Several hubs, several replicas.** Every hub that accepts a registration records it. Each write is
  one transaction and idempotent: one version row per contract, and one `registered` audit entry per
  contract and instance, however many hubs record it.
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
- **Backups.** The database is the only state: back it up like any PostgreSQL database. A hub keeps
  only caches.

## Compatibility

A type has one policy, `BACKWARD` by default: `BACKWARD`, `FORWARD`, `FULL` or `NONE`, and the
`_TRANSITIVE` form of the first three (`NONE` compares nothing, so it has none).

The payload documents of a type form one version line and its response documents another (an event
has only the payload line). A new document version is compared with the highest recorded lower
version of its line, or with every lower one under a `_TRANSITIVE` policy. A version already recorded
is compared for content only, and a document version unchanged in a new contract is not checked again.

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

The tests run PostgreSQL 18 in containers: Docker must be running.

```sh
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

## Releases

Versions will be cut by CI from the commit types, as in the other Snodra repositories; nobody pushes a
tag. The workflows come with the add-on's runtime.

## License

[Apache-2.0](LICENSE) © 2026 Guilherme D'Amoreira.
