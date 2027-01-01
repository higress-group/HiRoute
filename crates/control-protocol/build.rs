use std::error::Error;

fn main() -> Result<(), Box<dyn Error>> {
    let output = std::path::PathBuf::from(std::env::var("OUT_DIR")?);
    let mut config = tonic_prost_build::Config::new();
    config.protoc_executable(protoc_bin_vendored::protoc_bin_path()?);
    // Wire messages may contain credentials or HMAC keys. Avoid derived secret dumps.
    config.skip_debug(["."]);
    tonic_prost_build::configure().compile_with_config(
        config,
        &["proto/hiroute/control/v1/control.proto"],
        &["proto"],
    )?;
    // Imported service stubs can still be emitted even when their messages use
    // extern_path. Isolate each internal generation so it cannot replace the control types.
    let control_types = std::fs::read(output.join("hiroute.control.v1.rs"))?;
    std::fs::create_dir_all(output.join("tier2"))?;
    println!("cargo:rerun-if-changed=proto/hiroute/control/v1/control.proto");
    let mut tier2 = tonic_prost_build::Config::new();
    tier2.protoc_executable(protoc_bin_vendored::protoc_bin_path()?);
    tier2.skip_debug(["."]);
    tonic_prost_build::configure()
        .out_dir(output.join("tier2"))
        .extern_path(".hiroute.control.v1", "crate::v1")
        .compile_with_config(tier2, &["proto/hiroute/tier2/v1/tier2.proto"], &["proto"])?;
    println!("cargo:rerun-if-changed=proto/hiroute/tier2/v1/tier2.proto");
    if std::fs::read(output.join("hiroute.control.v1.rs"))? != control_types {
        return Err("internal protocol generation replaced frozen GatewayControl output".into());
    }
    Ok(())
}
