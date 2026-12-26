-- The catalogue: every contract version the hubs recorded, the version lines of its documents,
-- the policies per type, the lifecycle per contract and the audit trail.

-- One row per contract: (type, kind, payload version, response version); an event's response
-- version is 0 and its response schema null. The hashes are the lowercase hexadecimal SHA-256 of
-- the canonical documents (keys sorted, no insignificant whitespace), as the hub's.
CREATE TABLE catalog_versions (
    type             text        NOT NULL,
    kind             text        NOT NULL CHECK (kind IN ('command', 'query', 'event')),
    payload_version  integer     NOT NULL CHECK (payload_version >= 1),
    response_version integer     NOT NULL CHECK (response_version >= 0),
    payload_schema   jsonb       NOT NULL,
    response_schema  jsonb,
    payload_hash     text        NOT NULL,
    response_hash    text,
    first_seen       timestamptz NOT NULL,
    last_seen        timestamptz NOT NULL,
    services         text[]      NOT NULL DEFAULT '{}',
    PRIMARY KEY (type, kind, payload_version, response_version)
);

-- The version lines: per type, the payload documents (role 'payload'), the response documents
-- ('response') and an event's payload documents ('event'). The first content recorded for a
-- version is kept; another content for it is answered content-changed.
CREATE TABLE catalog_documents (
    type            text        NOT NULL,
    role            text        NOT NULL CHECK (role IN ('payload', 'response', 'event')),
    version         integer     NOT NULL CHECK (version >= 1),
    schema          jsonb       NOT NULL,
    hash            text        NOT NULL,
    schema_override boolean     NOT NULL DEFAULT false,
    first_seen      timestamptz NOT NULL,
    PRIMARY KEY (type, role, version)
);

-- A type without a row has the add-on's default policy (SNODRA_CATALOG_DEFAULT_POLICY).
CREATE TABLE catalog_policies (
    type   text NOT NULL PRIMARY KEY,
    policy text NOT NULL
);

-- A contract without a row is active.
CREATE TABLE catalog_lifecycle (
    type             text        NOT NULL,
    kind             text        NOT NULL CHECK (kind IN ('command', 'query', 'event')),
    payload_version  integer     NOT NULL,
    response_version integer     NOT NULL,
    state            text        NOT NULL CHECK (state IN ('deprecated', 'retired')),
    message          text,
    retire_at        timestamptz,
    updated_at       timestamptz NOT NULL,
    PRIMARY KEY (type, kind, payload_version, response_version)
);

-- Who did what. A registration is recorded by every hub that saw it: its dedup_key
-- (contract and instance) keeps one entry. Other actions have no dedup_key.
CREATE TABLE catalog_audit (
    id        bigserial   PRIMARY KEY,
    at        timestamptz NOT NULL,
    actor     text,
    hub_id    text,
    action    text        NOT NULL,
    subject   jsonb       NOT NULL,
    detail    jsonb       NOT NULL DEFAULT '{}',
    dedup_key text        UNIQUE
);

CREATE INDEX catalog_audit_at ON catalog_audit (at);
CREATE INDEX catalog_audit_type ON catalog_audit ((subject ->> 'type'), id);
