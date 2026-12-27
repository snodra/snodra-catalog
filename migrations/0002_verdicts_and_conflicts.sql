-- The verdict of each recorded document, and the contents recorded for a version that already
-- held another one.

-- The verdict the hub gave the contract that first carried the document ('unchecked' when the
-- hub recorded it without one; NULL for a document recorded before verdicts were kept, read as
-- accepted). A breaking verdict ('incompatible', 'content-changed') keeps answering until an admin
-- accepts it (snodra.catalog.Accept): accepted_by and accepted_at are then set.
-- reasons are the hub's reasons for that verdict, when it sent them.
ALTER TABLE catalog_documents
    ADD COLUMN verdict     text,
    ADD COLUMN reasons     jsonb,
    ADD COLUMN accepted_by text,
    ADD COLUMN accepted_at timestamptz;

-- Another content recorded for a version whose document was already on its line (two hubs, or
-- one hub, recording different documents for one version): the first content stays on the line,
-- the other is kept here, and both answer content-changed until an admin accepts the contract.
CREATE TABLE catalog_conflicts (
    type          text        NOT NULL,
    role          text        NOT NULL CHECK (role IN ('payload', 'response', 'event')),
    version       integer     NOT NULL CHECK (version >= 1),
    hash          text        NOT NULL,
    recorded_hash text        NOT NULL,
    schema        jsonb       NOT NULL,
    hub_id        text        NOT NULL,
    first_seen    timestamptz NOT NULL,
    accepted_by   text,
    accepted_at   timestamptz,
    PRIMARY KEY (type, role, version, hash)
);
