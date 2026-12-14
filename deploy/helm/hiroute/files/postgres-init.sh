#!/bin/sh
set -eu
umask 077

patch="$(postgres -V | sed -n 's/^postgres (PostgreSQL) 16\.\([0-9][0-9]*\).*/\1/p')"
if [ -z "$patch" ] || [ "$patch" -lt 16 ]; then
    echo 'Bundled PostgreSQL requires 16.16 or a later PostgreSQL 16 patch.' >&2
    exit 1
fi

# Validate the declared official-image family and its actual account before
# copying TLS material or examining or creating the retained data directory.
actual_distribution="$(. /etc/os-release && printf '%s' "${ID:-}")"
case "$HIROUTE_PG_DISTRIBUTION:$HIROUTE_PG_UID:$HIROUTE_PG_GID" in
    alpine:70:70|debian:999:999) ;;
    *) echo 'Unsupported bundled PostgreSQL image identity.' >&2; exit 1 ;;
esac
if [ "$actual_distribution" != "$HIROUTE_PG_DISTRIBUTION" ] ||
    [ "$(id -u postgres)" != "$HIROUTE_PG_UID" ] ||
    [ "$(id -g postgres)" != "$HIROUTE_PG_GID" ] ||
    [ "$(id -u)" != "$HIROUTE_PG_UID" ] || [ "$(id -g)" != "$HIROUTE_PG_GID" ]; then
    echo 'Bundled PostgreSQL image, account and configured runtime identity differ; preserve the claim.' >&2
    exit 1
fi

test -s /run/tls-source/tls.crt
test -s /run/tls-source/tls.key
install -m 600 /run/tls-source/tls.crt /run/postgres-tls/tls.crt
install -m 600 /run/tls-source/tls.key /run/postgres-tls/tls.key

# The same dedicated claim and provisioning identity must survive each restart.
binding="$(printf '%s\n' "$HIROUTE_PG_DATABASE" "$HIROUTE_PG_SCHEMA" "$HIROUTE_PG_MIGRATION" "$HIROUTE_PG_RUNTIME")"
if [ -e "$PGDATA" ] || [ -L "$PGDATA" ]; then
    if [ ! -L "$PGDATA" ] && [ "$(cat "$PGDATA/PG_VERSION")" = 16 ] &&
        [ "$(cat "$PGDATA/.hiroute-provisioned")" = "$binding" ]; then
        exit 0
    fi
    echo 'Existing PostgreSQL data lacks the matching provisioning receipt; preserve the claim.' >&2
    exit 1
fi

# Incomplete initialization never replaces PGDATA. The temporary server has no
# TCP listener, and its Unix socket is in a directory private to the validated PostgreSQL UID.
scratch="$(mktemp -d /tmp/hiroute-pg.XXXXXX)"
staging="$(mktemp -d "${PGDATA%/*}/.hiroute-init.XXXXXX")"
cleanup() {
    if [ -s "$staging/postmaster.pid" ]; then
        pg_ctl -D "$staging" -m fast -w stop >/dev/null 2>&1 || return
    fi
    rm -rf -- "$staging" "$scratch"
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM

if ! (
    initdb -D "$staging" -U postgres --auth-local=peer --auth-host=reject --no-locale --encoding=UTF8 &&
    pg_ctl -D "$staging" -l "$scratch/postgres.log" -w start -o \
        "-k $scratch -c listen_addresses='' -c track_activities=off -c log_min_messages=panic -c log_min_error_statement=panic -c log_statement=none -c password_encryption=scram-sha-256" &&
    psql -X -q -v ON_ERROR_STOP=1 -h "$scratch" -U postgres -d postgres \
        -v "db=$HIROUTE_PG_DATABASE" -v "schema=$HIROUTE_PG_SCHEMA" \
        -v "migration=$HIROUTE_PG_MIGRATION" -v "runtime=$HIROUTE_PG_RUNTIME" \
        -f /run/provision/postgres-roles.sql
) >/dev/null 2>&1; then
    echo 'PostgreSQL provisioning failed; check image, storage and credential inputs.' >&2
    exit 1
fi

pg_ctl -D "$staging" -m fast -w stop >/dev/null
printf '%s\n' "$binding" > "$staging/.hiroute-provisioned"
sync -f "$staging"
mv -T -n -- "$staging" "$PGDATA"
test ! -e "$staging"
sync -f "$PGDATA"
