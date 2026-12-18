#!/usr/bin/env bash
# Run on a Unix host with loopback listeners and the prepared offline Cargo cache.
set -euo pipefail
cd "$(dirname "$0")/../.."
case "$(uname -s)" in
    Darwin|Linux) ;;
    *) echo 'The projected-volume acceptance requires Linux or macOS' >&2; exit 2 ;;
esac

git rev-parse HEAD
cargo --version
rustc --version --verbose
python3 - <<'PY'
import hashlib
from pathlib import Path

paths = [Path("Cargo.lock"), Path("Cargo.toml")]
for root in ["crates/control-protocol", "crates/management-rpc"]:
    paths.extend(p for p in Path(root).rglob("*") if p.is_file())
for p in sorted(paths):
    print(hashlib.sha256(p.read_bytes()).hexdigest(), p)
PY
# Run both host scenarios even if one fails. Each Cargo result is propagated.
cargo test --locked --offline -p hiroute-management-rpc --no-fail-fast --all-targets -- --test-threads=1 --nocapture
