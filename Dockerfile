# syntax=docker/dockerfile:1
# snodra-catalog, from the repository root: docker buildx build -t snodra-catalog .
FROM rust:1.99-bookworm AS builder
# protoc: the snodra-messaging build script and this crate's (the Catalog client of `export`) run it.
RUN apt-get update && apt-get install -y --no-install-recommends protobuf-compiler \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY Cargo.toml Cargo.lock ./
# The migrations are embedded in the binary (sqlx::migrate!).
COPY migrations ./migrations
COPY build.rs ./
# The Catalog client of `export` is generated from the vendored hub.proto.
COPY proto ./proto
COPY src ./src
RUN cargo build --release --locked --bin snodra-catalog

FROM gcr.io/distroless/cc-debian12:nonroot
WORKDIR /app
COPY --from=builder /app/target/release/snodra-catalog /app/snodra-catalog
ENV SNODRA_CATALOG_HEALTH_LISTEN=0.0.0.0:7090
EXPOSE 7090
USER nonroot
# Distroless has no shell or curl: the binary probes its own gRPC health service.
HEALTHCHECK --interval=10s --timeout=3s --retries=3 CMD ["/app/snodra-catalog", "--health-check"]
ENTRYPOINT ["/app/snodra-catalog"]
