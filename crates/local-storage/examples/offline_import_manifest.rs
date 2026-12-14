//! Emit a source manifest to stdout only after complete admission.
#[path = "../../management-storage/src/offline_import/verification.rs"]
mod verification;

use hiroute_local_storage::offline_import::OfflineImportSource;
use std::{
    env,
    io::{self, Write},
    path::Path,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let [storage, scratch, cutoff] = args.as_slice() else {
        return Err(
            "usage: offline_import_manifest STORAGE_ROOT SCRATCH_PARENT CUTOFF_UNIX_MS".into(),
        );
    };
    let cutoff = cutoff.to_str().ok_or("invalid cutoff")?.parse()?;
    let source = OfflineImportSource::open(
        Path::new(storage),
        Path::new(scratch),
        cutoff,
        &verification::ObservationVerifier,
    )?;
    let mut output = io::BufWriter::new(io::stdout().lock());
    serde_json::to_writer_pretty(&mut output, source.manifest())?;
    output.write_all(b"\n")?;
    output.flush()?;
    Ok(())
}
