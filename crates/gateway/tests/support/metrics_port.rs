//! The authenticated Gateway process suites share a single host network.
use hiroute_diagnostics::files::{FileSafetyError, PrivateDir, VerifiedFile, WRITER_LOCK_FILE};
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub fn reserve() -> VerifiedFile {
    // Parallel tests can race on the first open before the file lock exists.
    // Serialize setup only. The file itself coordinates separate processes.
    static SETUP: Mutex<()> = Mutex::new(());
    let lock = {
        let _setup = SETUP.lock().unwrap();
        let root = Path::new(env!("CARGO_BIN_EXE_hirouted")).with_file_name("gateway-test-9317");
        let dir = PrivateDir::open_or_create(&root).unwrap();
        dir.open_lock(WRITER_LOCK_FILE).unwrap()
    };
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        match lock.try_lock_exclusive() {
            Ok(()) => return lock,
            Err(FileSafetyError::Locked) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(error) => panic!("cannot reserve metrics port for process test: {error:?}"),
        }
    }
}
