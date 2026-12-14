//! Explicit E2E cuts at the real plaintext writer, never production defaults.
#![cfg(feature = "e2e-test-control")]
use super::completion_witness::WriteWitness;
use std::io::{self, Read};
use std::path::PathBuf;

const LAST_CHUNK: &[u8] = b"0\r\n\r\n";

pub(super) struct CompletionFaults {
    directory: PathBuf,
    header: HeaderProgress,
    cut: Option<Cut>,
    failed: bool,
}

struct Cut {
    marker: &'static str,
    stream_id: Option<u32>,
    remaining: usize,
    accepted: usize,
}

#[derive(Default)]
struct HeaderProgress {
    // A mismatching initial HTTP/ prefix disables H1 parsing (notably for H2).
    prefix: usize,
    other_protocol: bool,
    crlf: usize,
    done: bool,
    body_bytes: usize,
}

impl CompletionFaults {
    /// Read the opt-in directory once for this connection. Marker files may be
    /// created later, including while T30 holds the terminal preparation pause.
    pub(super) fn configured() -> Option<Self> {
        let directory = std::env::var_os("HIROUTE_E2E_COMPLETION_DIRECTORY")?;
        if directory.is_empty() {
            return None;
        }
        Some(Self::at(directory.into()))
    }

    fn at(directory: PathBuf) -> Self {
        Self {
            directory,
            header: HeaderProgress::default(),
            cut: None,
            failed: false,
        }
    }

    fn exists(&self, marker: &str) -> bool {
        self.directory.join(marker).is_file()
    }

    fn target(&self, marker: &str) -> Option<u32> {
        let file = std::fs::File::open(self.directory.join(marker)).ok()?;
        let mut value = String::new();
        file.take(32).read_to_string(&mut value).ok()?;
        if value.len() == 32 {
            return None;
        }
        let target = value.trim().parse::<u32>().ok()?;
        (target != 0 && target <= 0x7fff_ffff).then_some(target)
    }

    fn error() -> io::Error {
        io::Error::new(io::ErrorKind::BrokenPipe, "injected completion I/O failure")
    }

    fn trigger(
        &mut self,
        marker: &'static str,
        stream_id: Option<u32>,
        accepted: usize,
    ) -> io::Result<()> {
        // Only the connection that consumes this one-shot marker injects a cut.
        if std::fs::remove_file(self.directory.join(marker)).is_ok() {
            self.failed = true;
            eprintln!(
                "completion I/O fault marker={marker} stream={stream_id:?} accepted_bytes={accepted}"
            );
            Err(Self::error())
        } else {
            Ok(())
        }
    }

    fn armed_limit(&mut self, first: &[u8]) -> io::Result<Option<usize>> {
        let Some(cut) = self.cut.as_ref() else {
            return Ok(None);
        };
        if cut.remaining != 0 {
            return Ok(Some(first.len().min(cut.remaining)));
        }
        let cut = self.cut.take().expect("checked cut");
        self.trigger(cut.marker, cut.stream_id, cut.accepted)?;
        Ok(None)
    }

    /// None preserves the normal writer. Some(n) restricts the next actual write
    /// to the first n bytes of the first nonempty IoSlice; no other slices write.
    pub(super) fn write_limit(
        &mut self,
        witness: &WriteWitness,
        first: &[u8],
    ) -> io::Result<Option<usize>> {
        if self.failed {
            return Err(Self::error());
        }
        if self.cut.is_some() {
            return self.armed_limit(first);
        }
        if first.is_empty() {
            return Ok(None);
        }
        for (marker, zero_bytes) in [("h1-zero-before.fail", 0), ("h1-zero-mid.fail", 2)] {
            if self.exists(marker) && first.ends_with(LAST_CHUNK) {
                self.cut = Some(Cut {
                    marker,
                    stream_id: None,
                    remaining: first.len() - LAST_CHUNK.len() + zero_bytes,
                    accepted: 0,
                });
                return self.armed_limit(first);
            }
        }
        if self.exists("h1-body-mid.fail") {
            if self.header.done {
                let remaining = 8usize.saturating_sub(self.header.body_bytes);
                if remaining == 0 {
                    self.trigger("h1-body-mid.fail", None, self.header.body_bytes)?;
                    return Ok(None);
                }
                return Ok(Some(first.len().min(remaining)));
            }
            // Even when the terminating CRLF occurs at byte 1, at most eight
            // body bytes can be accepted in a single coalesced header write.
            return Ok(Some(first.len().min(9)));
        }
        if let Some(target) = self.target("h2-mid.fail") {
            if let Some(remaining) = witness.pending_terminal_payload(target) {
                self.cut = Some(Cut {
                    marker: "h2-mid.fail",
                    stream_id: Some(target),
                    remaining: (remaining / 2).max(1),
                    accepted: 0,
                });
                return self.armed_limit(first);
            }
            // Locate the actual frame header before choosing a payload cut.
            // A zero-length terminal never has a pending payload and is not cut.
            return Ok(Some(first.len().min(9)));
        }
        if self.exists("h1-zero-before.fail") || self.exists("h1-zero-mid.fail") {
            // Inspect each vector separately so a terminator in a later slice
            // cannot escape a planned cut through a successful writev batch.
            return Ok(Some(first.len()));
        }
        Ok(None)
    }

    /// Only bytes actually accepted by the underlying transport advance cuts.
    /// H1 scans headers only; its body is counted without retaining or scanning it.
    pub(super) fn observe_written(&mut self, actual: &[u8]) {
        self.header.observe(actual);
        if let Some(cut) = self.cut.as_mut() {
            cut.remaining = cut.remaining.saturating_sub(actual.len());
            cut.accepted = cut.accepted.saturating_add(actual.len());
        }
    }

    /// Call before polling the underlying flush. This is an injected failure,
    /// never a successful flush receipt; the caller must fail its witness too.
    pub(super) fn flush_allowed(&mut self, witness: &WriteWitness) -> io::Result<()> {
        if self.failed {
            return Err(Self::error());
        }
        if self.cut.as_ref().is_some_and(|cut| cut.remaining == 0) {
            let cut = self.cut.take().expect("checked cut");
            self.trigger(cut.marker, cut.stream_id, cut.accepted)?;
        }
        if self.exists("h1-body-mid.fail") && self.header.done && self.header.body_bytes >= 8 {
            self.trigger("h1-body-mid.fail", None, self.header.body_bytes)?;
        }
        if self.exists("h1-flush.fail") {
            self.trigger("h1-flush.fail", None, 0)?;
        }
        if let Some(target) = self.target("h2-flush.fail")
            && witness.has_unflushed_terminal(target)
        {
            self.trigger("h2-flush.fail", Some(target), 0)?;
        }
        Ok(())
    }
}

impl HeaderProgress {
    fn observe(&mut self, actual: &[u8]) {
        if self.other_protocol {
            return;
        }
        if self.done {
            self.body_bytes = self.body_bytes.saturating_add(actual.len());
            return;
        }
        for (index, byte) in actual.iter().copied().enumerate() {
            if self.prefix < 5 {
                if byte != b"HTTP/"[self.prefix] {
                    self.other_protocol = true;
                    return;
                }
                self.prefix += 1;
            }
            self.crlf = match (self.crlf, byte) {
                (0 | 2, b'\r') => self.crlf + 1,
                (1, b'\n') => 2,
                (3, b'\n') => {
                    self.done = true;
                    self.body_bytes = actual.len() - index - 1;
                    return;
                }
                (_, b'\r') => 1,
                _ => 0,
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        directory: PathBuf,
        faults: CompletionFaults,
    }
    impl Fixture {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let directory = std::env::temp_dir().join(format!(
                "hiroute-completion-faults-{}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            std::fs::create_dir(&directory).unwrap();
            Self {
                faults: CompletionFaults::at(directory.clone()),
                directory,
            }
        }
        fn arm(&self, marker: &str, target: &str) {
            std::fs::write(self.directory.join(marker), target).unwrap();
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.directory);
        }
    }
    fn frame(kind: u8, flags: u8, stream: u32, payload: &[u8]) -> Vec<u8> {
        let n = payload.len();
        let mut wire = vec![(n >> 16) as u8, (n >> 8) as u8, n as u8, kind, flags];
        wire.extend_from_slice(&stream.to_be_bytes());
        wire.extend_from_slice(payload);
        wire
    }
    fn h2() -> std::sync::Arc<WriteWitness> {
        let witness = WriteWitness::new();
        witness.enable_h2();
        witness.observe_written(&frame(4, 0, 0, &[]));
        witness
    }
    fn assert_broken(result: io::Result<()>) {
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::BrokenPipe);
    }

    #[test]
    fn h1_zero_cuts_use_only_actual_short_write_progress() {
        for (marker, zero) in [("h1-zero-before.fail", 0), ("h1-zero-mid.fail", 2)] {
            let mut fixture = Fixture::new();
            fixture.arm(marker, "");
            let witness = WriteWitness::new();
            let wire = b"prefix0\r\n\r\n";
            let allowed = fixture.faults.write_limit(&witness, wire).unwrap().unwrap();
            assert_eq!(allowed, 6 + zero);
            fixture.faults.observe_written(&wire[..3]);
            let allowed = fixture
                .faults
                .write_limit(&witness, &wire[3..])
                .unwrap()
                .unwrap();
            assert_eq!(allowed, 3 + zero);
            fixture.faults.observe_written(&wire[3..6 + zero]);
            assert_broken(fixture.faults.flush_allowed(&witness));
            assert!(!fixture.directory.join(marker).exists());
        }
    }

    #[test]
    fn coalesced_h1_header_and_body_stop_after_eight_body_bytes() {
        let mut fixture = Fixture::new();
        fixture.arm("h1-body-mid.fail", "");
        let witness = WriteWitness::new();
        let wire = b"HTTP/1.1 200 OK\r\nContent-Length: 20\r\n\r\nabcdefghijklmnopqrst";
        let header_end = wire.windows(4).position(|b| b == b"\r\n\r\n").unwrap() + 4;
        let mut written = 0;
        loop {
            match fixture.faults.write_limit(&witness, &wire[written..]) {
                Ok(Some(limit)) => {
                    assert!(limit > 0);
                    fixture
                        .faults
                        .observe_written(&wire[written..written + limit]);
                    written += limit;
                }
                Err(error) => {
                    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
                    break;
                }
                Ok(None) => panic!("armed body cut was bypassed"),
            }
        }
        assert_eq!(written, header_end + 8);
        assert_eq!(fixture.faults.header.body_bytes, 8);
    }

    #[test]
    fn h1_flush_marker_can_be_created_after_the_header_already_wrote() {
        let mut fixture = Fixture::new();
        let witness = WriteWitness::new();
        fixture
            .faults
            .observe_written(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\n");
        fixture.faults.flush_allowed(&witness).unwrap();
        fixture.arm("h1-flush.fail", "");
        assert_broken(fixture.faults.flush_allowed(&witness));
        assert!(!fixture.directory.join("h1-flush.fail").exists());
    }

    #[test]
    fn h2_mid_cut_is_inside_the_selected_nonempty_terminal_payload() {
        let mut fixture = Fixture::new();
        fixture.arm("h2-mid.fail", "3");
        let witness = h2();
        let _waiter = witness.register(3);
        let wire = frame(0, 1, 3, b"0123456789abcdef");
        assert_eq!(
            fixture.faults.write_limit(&witness, &wire).unwrap(),
            Some(9)
        );
        witness.observe_written(&wire[..9]);
        fixture.faults.observe_written(&wire[..9]);
        assert_eq!(witness.pending_terminal_payload(3), Some(16));
        assert_eq!(
            fixture.faults.write_limit(&witness, &wire[9..]).unwrap(),
            Some(8)
        );
        witness.observe_written(&wire[9..17]);
        fixture.faults.observe_written(&wire[9..17]);
        assert_eq!(witness.pending_terminal_payload(3), Some(8));
        assert_broken(fixture.faults.flush_allowed(&witness));
        assert!(!witness.has_unflushed_terminal(3));
    }

    #[test]
    fn h2_flush_cut_waits_for_the_selected_stream_not_another_stream() {
        let mut fixture = Fixture::new();
        fixture.arm("h2-flush.fail", "3");
        let witness = h2();
        let _first = witness.register(1);
        let _second = witness.register(3);
        witness.observe_written(&frame(0, 1, 1, b"first"));
        fixture.faults.flush_allowed(&witness).unwrap();
        witness.flushed();
        assert!(fixture.directory.join("h2-flush.fail").exists());
        witness.observe_written(&frame(0, 1, 3, b"second"));
        assert_broken(fixture.faults.flush_allowed(&witness));
        assert!(!fixture.directory.join("h2-flush.fail").exists());
    }

    #[test]
    fn zero_payload_terminal_does_not_claim_a_mid_payload_cut() {
        let mut fixture = Fixture::new();
        fixture.arm("h2-mid.fail", "1");
        let witness = h2();
        let _waiter = witness.register(1);
        let wire = frame(0, 1, 1, &[]);
        let limit = fixture
            .faults
            .write_limit(&witness, &wire)
            .unwrap()
            .unwrap();
        witness.observe_written(&wire[..limit]);
        fixture.faults.observe_written(&wire[..limit]);
        assert!(witness.pending_terminal_payload(1).is_none());
        fixture.faults.flush_allowed(&witness).unwrap();
        assert!(fixture.directory.join("h2-mid.fail").exists());
    }
}
