# Local enterprise Redis fixture

The T70 fixture runs a real Redis 7.4.12 single primary with native TLS and three
separate local users. Its direct prerequisite is the current T06 contract. Store,
quota, deletion and replay semantics remain owned by that contract and their
implementation tasks. The fixture provides the real connection and fault boundary.
[State contract](gateway-enterprise-state.md) · [Fixture owner](../scripts/redis-fixture.py)

## Prepare and verify

Use an empty directory outside the source checkout. The tool records ownership
and refuses to adopt an unrelated nonempty directory. Existing fixture roots keep
their endpoint, CA and password files. The first bootstrap requires the pinned
Redis source archive, curl, a native C compiler, make and OpenSSL headers/libraries.
The archive SHA-256 is checked against the pinned official Redis checksum.
Subsequent builds can reuse the retained archive and compiler outputs.

On an Apple Silicon Mac with an existing Homebrew openssl@3 installation,

```sh
FIXTURE_ROOT="$HOME/Developer/hiroute-m4/T70"
python3 scripts/redis-fixture.py --root "$FIXTURE_ROOT" bootstrap \
  --openssl-prefix /opt/homebrew/opt/openssl@3
python3 scripts/redis-fixture.py --root "$FIXTURE_ROOT" prepare
python3 scripts/redis-fixture.py --root "$FIXTURE_ROOT" verify
python3 scripts/redis-fixture.py --root "$FIXTURE_ROOT" status
```

`verify` performs SCRIPT FLUSH and a Redis process restart. Coordinate its use with
other consumers of this fixture. It creates unique probe keys, checks the actual
ACL and TLS outcomes, recovers a flushed script and reconnects after restart with
AOF data intact. It removes its successful-run probe keys. The diagnostic Lua
scripts exercise the fixture boundary. Product four-tuple CAS, deletion and quota
scripts are supplied by their owning implementation tasks.

The result must report seven passing groups and zero failures. The independent
native redis-cli and the Python TLS client both contact the real server. Wrong
CA, wrong server name, absent authentication and wrong password must be rejected.
The helper also checks 0600 password files and cleartext-password absence from
current process arguments and fixture logs.

## Consumer manifest and access

`manifest.json` supplies the credential-free rediss URL, host/port, database zero,
TLS server name, CA path, fixed test key prefix and role-specific password paths.
The server listens only on loopback and exposes TLS only. This profile uses
server-authenticated TLS plus ACL passwords. It requires no client certificate.
The generated CA and server certificate are valid for 30 days.

| Role | Key access | Script and control access |
| --- | --- | --- |
| Gateway | session, runtime and quota families under the test prefix | EVAL/EVALSHA and SCRIPT LOAD/EXISTS, ordinary scoped data primitives (including fingerprint LRU sorted sets) and read-only TIME |
| Management | session data, indexes and barriers under the same prefix | Scoped read/write/DEL/UNLINK, read-only TIME and script loading, no runtime/quota access |
| Operator | Same owned test key families | SCRIPT FLUSH, ROLE/INFO/SCAN and SHUTDOWN for controlled fixture operation |

All users start from deny-all. Gateway and management cannot flush the database,
flush the script cache, change server configuration, administer ACL users or shut
Redis down. Lua key access is checked by the real Redis ACL implementation.
Other tenant prefixes are denied. The command allowlist is an initial fixture
profile for the validated data primitives and can be extended alongside actual
product scripts while preserving the role boundaries.

Passwords and private keys remain under the private runtime root. The manifest
contains paths and usernames. The CLI entry reads its selected password file and
passes authentication through REDISCLI_AUTH, keeping passwords out of command
arguments and URLs. Preserve the private directory when retaining development
state. Source checkout files contain no generated credential or CA private key.

## Controlled operations

```sh
python3 scripts/redis-fixture.py --root "$FIXTURE_ROOT" cli gateway PING
python3 scripts/redis-fixture.py --root "$FIXTURE_ROOT" script-flush
python3 scripts/redis-fixture.py --root "$FIXTURE_ROOT" stop
python3 scripts/redis-fixture.py --root "$FIXTURE_ROOT" start
python3 scripts/redis-fixture.py --root "$FIXTURE_ROOT" restart
```

A cache flush must make the next EVALSHA return NOSCRIPT. SCRIPT LOAD restores the
same SHA, and the retry keeps its original operation identity in the product
client. The fixture's self-check proves unchanged script input and key data.
Stopping the owned server breaks old connections. A new TLS/authenticated client
must reconnect after start. These operations affect only the manifest's owned
loopback Redis process and data directory.

`evidence/toolchain.json` records archive provenance, build flags, binary versions,
architecture and SHA-256. `evidence/verification.json` records actual outcomes.
A local native run establishes the Redis fixture boundary. Two-Gateway session
continuation, Gateway outage behavior, actual product Lua/CAS and limited-key
admission are verified by their corresponding tasks using this manifest.

Profiles created before the TIME grant retain their original ACL file. For a new
Store prototype needing Redis TIME inside Lua, create a fresh owned fixture root
with the current helper or update that owned ACL profile during a coordinated
restart. TIME reads the server clock and grants no key or administrative access.

ReasoningStore acceptance needs the scoped sorted-set commands `ZADD`, `ZCARD`,
`ZRANGE`, `ZRANGEBYSCORE`, `ZREM` and `ZSCORE`. Existing fixture roots retain their
ACL files. Use a fresh dedicated root for this profile.
