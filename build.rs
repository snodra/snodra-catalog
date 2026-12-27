//! The `snodra.hub.v1.Catalog` client of `snodra-catalog export`, from `proto/hub.proto` (a
//! byte-identical copy of snodra-server's, checked by `scripts/check-proto-sync.sh`).

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=proto/hub.proto");
    tonic_prost_build::configure()
        .build_server(false)
        .build_client(true)
        // The `Connect` rpc would clash with the generated `connect`; the channel is built by hand.
        .build_transport(false)
        .compile_protos(&["proto/hub.proto"], &["proto"])?;
    Ok(())
}
