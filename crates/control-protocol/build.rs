use std::error::Error;

fn main() -> Result<(), Box<dyn Error>> {
    let output = std::path::PathBuf::from(std::env::var("OUT_DIR")?);
    let mut config = tonic_prost_build::Config::new();
    config.protoc_executable(protoc_bin_vendored::protoc_bin_path()?);
    // Wire messages may contain credentials or HMAC keys. Avoid derived secret dumps.
    config.skip_debug(["."]);
    tonic_prost_build::configure()
        .file_descriptor_set_path(
            std::path::PathBuf::from(std::env::var("OUT_DIR")?).join("control.bin"),
        )
        .compile_with_config(
            config,
            &["proto/hiroute/control/v1/control.proto"],
            &["proto"],
        )?;
    // Imported service stubs can still be emitted even when their messages use
    // extern_path. Isolate each internal generation so it cannot replace the control types.
    let control_types = std::fs::read(output.join("hiroute.control.v1.rs"))?;
    let control_descriptor = std::fs::read(output.join("control.bin"))?;
    std::fs::create_dir_all(output.join("loss"))?;
    std::fs::create_dir_all(output.join("tier2"))?;
    let mut loss = tonic_prost_build::Config::new();
    loss.protoc_executable(protoc_bin_vendored::protoc_bin_path()?);
    loss.skip_debug(["."]);
    tonic_prost_build::configure()
        .out_dir(output.join("loss"))
        .extern_path(".hiroute.control.v1", "crate::v1")
        .file_descriptor_set_path(
            std::path::PathBuf::from(std::env::var("OUT_DIR")?).join("loss.bin"),
        )
        .compile_with_config(loss, &["proto/hiroute/loss/v1/loss.proto"], &["proto"])?;
    println!("cargo:rerun-if-changed=proto/hiroute/loss/v1/loss.proto");
    println!("cargo:rerun-if-changed=proto/hiroute/control/v1/control.proto");
    let mut tier2 = tonic_prost_build::Config::new();
    tier2.protoc_executable(protoc_bin_vendored::protoc_bin_path()?);
    tier2.skip_debug(["."]);
    tonic_prost_build::configure()
        .out_dir(output.join("tier2"))
        .extern_path(".hiroute.control.v1", "crate::v1")
        .file_descriptor_set_path(
            std::path::PathBuf::from(std::env::var("OUT_DIR")?).join("tier2.bin"),
        )
        .compile_with_config(tier2, &["proto/hiroute/tier2/v1/tier2.proto"], &["proto"])?;
    println!("cargo:rerun-if-changed=proto/hiroute/tier2/v1/tier2.proto");
    if std::fs::read(output.join("hiroute.control.v1.rs"))? != control_types
        || std::fs::read(output.join("control.bin"))? != control_descriptor
    {
        return Err("internal protocol generation replaced frozen GatewayControl output".into());
    }
    Ok(())
}
