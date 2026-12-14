//! Regenerate synthetic business samples using the production component encoders.
mod support;

use prost::Message;
use sha2::{Digest, Sha256};
use std::{error::Error, fs, path::PathBuf};

fn main() -> Result<(), Box<dyn Error>> {
    let directory = PathBuf::from(
        std::env::args_os()
            .nth(1)
            .ok_or("output directory required")?,
    );
    fs::create_dir_all(&directory)?;
    let components = [
        ("pricing", support::pricing().encode()?),
        ("native-network", support::native_network().encode()?),
    ];
    let mut checksums = Vec::new();
    for (name, component) in components {
        for (suffix, bytes) in [
            ("json", component.payload.clone()),
            ("pb", component.encode_to_vec()),
        ] {
            let filename = format!("{name}.{suffix}");
            fs::write(directory.join(&filename), &bytes)?;
            checksums.push(format!("{:x}  {filename}\n", Sha256::digest(&bytes)));
        }
    }
    checksums.sort();
    fs::write(directory.join("SHA256SUMS"), checksums.concat())?;
    Ok(())
}
