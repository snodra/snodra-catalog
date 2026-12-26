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

> This repository is new: the compatibility checker is here; the add-on's runtime, its image and its
> documentation follow.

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

A reader that does not know a property ignores it, unless its `additionalProperties` is `false`. Any
other keyword (`$ref`, `$defs`, `allOf`, `patternProperties`, `if`, `const`, `minimum`, …) answers
**cannot prove**, naming the keyword: the checker never calls compatible what it cannot compare. The
response of a subscription query is generated with `$defs` (its initial and update documents), so it
always answers cannot prove.

Each answer comes with short reasons that name the JSON path, for example
`/properties/total: required by the reader, absent from the writer`.

## Contributing

Branches off `main`, conventional commits, a pull request with a green workflow.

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
