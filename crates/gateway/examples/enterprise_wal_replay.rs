//! Local acceptance reader: exercises the production recovery parser after stop.
use hiroute_gateway::server::core_runtime::observation::wal::Tier1Wal;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::args_os()
        .nth(1)
        .ok_or("expected stopped WAL directory")?;
    let wal = Tier1Wal::open(std::path::Path::new(&path))?;
    println!("{}", serde_json::to_string(&wal.producer_registrations()?)?);
    wal.visit_pending(|records| {
        for record in records {
            println!(
                "{}",
                serde_json::to_string(record)
                    .map_err(|_| std::io::Error::other("record encoding"))?
            );
        }
        Ok(())
    })?;
    Ok(())
}
