//! Generates the message types from `proto/remote.proto` and
//! `proto/relay.proto`. Neither is a gRPC service: both are frames on a
//! stream, so this is `prost` alone.

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // The vendored compiler, so `cargo build` never needs protoc installed.
    let protoc = protoc_bin_vendored::protoc_bin_path()?;
    std::env::set_var("PROTOC", protoc);

    let protos = ["../../proto/remote.proto", "../../proto/relay.proto"];
    for proto in protos {
        println!("cargo:rerun-if-changed={proto}");
    }
    prost_build::compile_protos(&protos, &["../../proto"])?;
    Ok(())
}
