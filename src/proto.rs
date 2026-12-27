//! The `snodra.hub.v1` client types, generated from `proto/hub.proto` (a byte-identical copy of
//! snodra-server's, `scripts/check-proto-sync.sh`): `export` reads the hub's `Catalog` service.
//! The library's own generated types follow its release and may lag the server's proto.

#![allow(clippy::all, missing_docs)]

tonic::include_proto!("snodra.hub.v1");
