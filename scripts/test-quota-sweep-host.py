#!/usr/bin/env python3
"""Run automatic retired-quota cleanup against NEW isolated PG and TLS Redis.

The test uses matching prebuilt hiroute-quota-provision and management-db
binaries. It supplies synthetic consumed grants and ledger records through the
fixture operator. It exercises the production discovery, authority checks,
Redis transport and pruning script without contacting an existing deployment.
With --management-test-binary, automatic calls use the Management library test
management::quota_cleanup::tests::managed_sweep_on_isolated_stores and the normal
hiroute_runtime database identity. Without it, the existing CLI path is used.
Both servers are stopped on exit. Receipts and private inputs stay in --root.
"""
import argparse
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys

REPO = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location('quota_host', REPO / 'scripts/test-quota-provision-host.py')
host = importlib.util.module_from_spec(spec)
spec.loader.exec_module(host)
RETENTION_MS = 7 * 24 * 60 * 60 * 1000
MANAGEMENT_TEST = 'management::quota_cleanup::tests::managed_sweep_on_isolated_stores'
MANAGEMENT_RECEIPT = 'MANAGED_SWEEP_JSON='


def hash_fields(client, key):
    # HGETALL is unordered, including while Redis rehashes the field table.
    # Compare every field and value, retaining duplicates if a reply is malformed.
    values = client.command('HGETALL', key)
    if not values or len(values) % 2:
        raise AssertionError('missing or malformed fixture hash')
    return sorted(zip(values[::2], values[1::2]))


class Scenario(host.Scenario):
    def ready(self):
        self.prepare(maintenance=True)
        host.run([self.args.management_db, '--config', self.pg['configs']['migrate'],
                  'bootstrap-gateway-sync', '--runtime-role', 'hiroute_runtime'])
        host.run([self.args.management_db, '--config', self.pg['configs']['migrate'],
                  'bootstrap-quota-provision', '--provisioner-role', 'hiroute_provisioner',
                  '--authorizer-role', 'hiroute_authorizer'])
        self.sql(f"INSERT INTO hiroute.workspace_revision_heads VALUES({host.literal(self.workspace)},1);"
                 f"INSERT INTO hiroute.gateway_control_epochs(workspace_id,control_epoch,recovery_ready) "
                 f"VALUES({host.literal(self.workspace)},{host.literal(self.epoch)},true);"
                 f"INSERT INTO hiroute.gateway_sync_workspaces(workspace_id,control_epoch,protection_key_id) "
                 f"VALUES({host.literal(self.workspace)},{host.literal(self.epoch)},'synthetic-protection');")
        with self.redis_module.Client(self.redis, 'operator') as client:
            seconds, micros = client.command('TIME')
            self.now = int(seconds) * 1000 + int(micros) // 1000
        if self.args.management_test_binary is not None:
            runtime = json.loads(Path(self.pg['configs']['runtime']).read_text())
            permissions = self.sql(
                "SELECT current_user,has_column_privilege(current_user,"
                f"{host.literal(self.quota_schema + '.quota_provision_grants')},'grant_json','SELECT'),"
                "has_column_privilege(current_user,"
                f"{host.literal(self.quota_schema + '.quota_provision_grants')},'claimed','UPDATE');",
                role='hiroute_runtime')
            self.check('management fixture reads grants without consuming issuance authority',
                       runtime['username'] == 'hiroute_runtime' and permissions == 'hiroute_runtime|t|f')
            redis = self.config['redis']
            self.managed_config_path = self.root / 'managed-sweep.json'
            host.save(self.managed_config_path, {
                'postgres': runtime,
                'workspace': self.workspace,
                'budget_redis': {
                    'url': redis['endpoint'], 'username': redis['username'],
                    'password_file': redis['password_file'], 'ca_file': redis['ca_file'],
                    'prefix': redis['prefix'], 'connection_timeout_ms': 2000,
                    'operation_timeout_ms': 5000, 'max_in_flight': 1,
                },
            })
            self.managed_invocations = 0

    def seed_retired(self, suffix, *, claimed=True, expires=None, **overrides):
        workspace = overrides.get('workspace_id', self.workspace)
        budget_id = 'budget/sweep-' + suffix
        owner = 'synthetic-sweep-owner-' + suffix
        definition = {'budget_id': budget_id, 'revision': 1, 'display_name': 'Synthetic sweep budget',
                      'policy': {'currency': 'USD', 'amount_micros': 5000, 'renewal': None}}
        self.sql(f"INSERT INTO hiroute.workspace_revision_heads(workspace_id,revision) "
                 f"VALUES({host.literal(workspace)},1) ON CONFLICT DO NOTHING;"
                 f"INSERT INTO hiroute.operations(operation_id,workspace_id,principal,operation_kind,"
                 f"idempotency_key,request_digest,accepted_change_digest,expected_revisions_json,"
                 f"schema_version,plan_json,state,steps_json) VALUES({host.literal(owner)},"
                 f"{host.literal(workspace)},'synthetic-authorizer','synthetic',"
                 f"{host.literal(suffix)},{host.literal(host.digest({}))},{host.literal(host.digest({}))},"
                 f"'{{}}',1,'{{}}','succeeded','[]');"
                 f"INSERT INTO hiroute.key_budget_definitions(workspace_id,budget_id,definition_json,"
                 f"definition_digest,owner_operation_id) VALUES({host.literal(workspace)},"
                 f"{host.literal(budget_id)},{host.literal(host.canonical(definition))},"
                 f"{host.literal(host.digest(definition))},{host.literal(owner)});")
        grant = {'grant_id': 'sweep-' + suffix, 'workspace_id': workspace, 'control_epoch': self.epoch,
                 'budget_id': budget_id, 'definition_digest': host.digest(definition),
                 'definition_owner_operation_id': owner, 'period_id': 'period-' + suffix,
                 'budget_epoch': 1, 'expires_at_unix_ms': self.now - 60_000 if expires is None else expires,
                 'opening_micros': 1000, 'redis_target': self.redis['url'],
                 'redis_prefix': self.redis['prefix'], **overrides}
        address = host.address(workspace, grant['control_epoch'], budget_id, grant['period_id'])
        fields = [grant['grant_id'], workspace, grant['redis_target'], grant['redis_prefix'], address,
                  host.canonical(grant), host.digest(grant)]
        self.sql(f'INSERT INTO "{self.quota_schema}".quota_provision_grants('
                 'grant_id,workspace_id,redis_target,redis_prefix,ledger_address,grant_json,grant_digest,claimed) '
                 'VALUES(' + ','.join(map(host.literal, fields)) + ',' + ('true' if claimed else 'false') + ');')
        budget = {'definition': definition, 'budget_epoch': grant['budget_epoch'],
                  'period_id': grant['period_id'], 'expires_at_unix_ms': grant['expires_at_unix_ms']}
        return grant['redis_prefix'] + 'quota:' + address, grant, host.digest(budget)

    def account(self, client, account, grant, policy, occupied=0):
        client.command('HSET', account, 'policy', policy, 'grant_digest', host.digest(grant),
                       'provision_schema', 'hiroute.management-quota-provision/v1',
                       'opening_micros', grant['opening_micros'], 'available', 970 - occupied,
                       'occupied', occupied, 'spent', 30)

    def item(self, client, account, policy, number, state, *, age=RETENTION_MS + 60_000, closed=True):
        key = account + ':reservation:' + f'{number:064x}'
        client.command('HSET', key, 'state', state, 'amount', 1 if state in ('reserved', 'sent', 'unknown') else 0,
                       'policy', policy)
        if closed:
            client.command('HSET', key, 'closed_at_ms', self.now - age)
        client.command('SADD', account + ':reservations', key)
        if state == 'reserved':
            client.command('ZADD', account + ':pending', self.now + 300_000, key)
        return key

    def managed_sweep(self):
        command = [str(self.args.management_test_binary), '--ignored', '--exact',
                   MANAGEMENT_TEST, '--nocapture']
        environment = dict(os.environ, HIROUTE_MANAGED_SWEEP_CONFIG=str(self.managed_config_path))
        result = subprocess.run(command, text=True, capture_output=True, env=environment, timeout=30)
        self.managed_invocations += 1
        prefix = self.root / f'managed-run-{self.managed_invocations:02}'
        prefix.with_suffix('.stdout.log').write_text(result.stdout)
        prefix.with_suffix('.stderr.log').write_text(result.stderr)
        if result.returncode != 0:
            raise AssertionError(f'management fixture test exited {result.returncode}; see {prefix.name} logs')
        payloads = [line.partition(MANAGEMENT_RECEIPT)[2] for line in result.stdout.splitlines()
                    if MANAGEMENT_RECEIPT in line]
        if len(payloads) != 1:
            raise AssertionError('management test must emit exactly one sweep receipt')
        return json.loads(payloads[0])

    def sweep(self, success=True):
        if self.args.management_test_binary is None:
            result = host.run([self.args.binary, '--config', self.config_path,
                               '--workspace', self.workspace, '--sweep-retired'], expected=0 if success else 1)
            receipt = json.loads(result.stdout)
        else:
            receipt = self.managed_sweep()
        self.check('sweep outcome matches the expected success or rejection',
                   receipt['outcome'] == 'swept_retired' and (receipt['failed'] == 0) == success)
        if success:
            self.receipts.append(receipt)
        return receipt

    def grant_bytes(self):
        return self.sql(f'SELECT json_agg(g ORDER BY grant_id)::text '
                        f'FROM "{self.quota_schema}".quota_provision_grants g;')

    def execute(self):
        self.receipts = []
        self.ready()
        primary = self.seed_retired('a-primary')
        second = self.seed_retired('b-second')
        ignored = [self.seed_retired('live', expires=self.now + 600_000),
                   self.seed_retired('unclaimed', claimed=False),
                   self.seed_retired('old-epoch', control_epoch='synthetic-old-epoch'),
                   self.seed_retired('other-prefix', redis_prefix=self.redis['prefix'] + 'quota:other:'),
                   self.seed_retired('other-target', redis_target=self.redis['url'].replace('localhost', '127.0.0.1')),
                   self.seed_retired('other-workspace', workspace_id='another-synthetic-workspace'),
                   self.seed_retired('imported', **{'import': {'source_id': 'synthetic-source',
                       'manifest_digest': host.digest('synthetic-manifest'),
                       'source_budget_epoch': 1, 'source_renewal_index': 0}})]
        removed = []
        retained = []
        with self.redis_module.Client(self.redis, 'operator') as client:
            self.account(client, *primary, occupied=3)
            self.account(client, *second)
            for account, grant, policy in ignored:
                self.account(client, account, grant, policy)
                retained.append(self.item(client, account, policy, 1, 'settled'))
            for number in range(1, 71):
                removed.append(self.item(client, primary[0], primary[2], number,
                                         'settled' if number % 2 else 'released'))
            for number in range(1, 6):
                removed.append(self.item(client, second[0], second[2], number, 'settled'))
            for number, state in enumerate(('sent', 'unknown', 'reserved'), 100):
                retained.append(self.item(client, primary[0], primary[2], number, state))
            retained.append(self.item(client, primary[0], primary[2], 110, 'settled', age=60_000))
            retained.append(self.item(client, primary[0], primary[2], 111, 'released', age=60_000))
            retained.append(self.item(client, primary[0], primary[2], 112, 'released', closed=False))
            accounts = [primary[0], second[0], *(item[0] for item in ignored)]
            balances = {account: hash_fields(client, account) for account in accounts}
            preserved = {key: hash_fields(client, key) for key in retained}
        grants = self.grant_bytes()
        if self.args.management_test_binary is not None:
            # A restricted account must not fall back to a more privileged
            # identity or remove anything when it cannot touch quota keys.
            original = self.managed_config_path.read_bytes()
            limited = json.loads(original)
            user = self.redis['users']['management']
            limited['budget_redis'].update(username=user['username'], password_file=user['password_file'])
            host.save(self.managed_config_path, limited)
            try:
                denied = self.managed_sweep()
                self.check('denied maintenance ACL preserves every eligible record',
                           denied['failed'] == 2 and denied['removed'] == 0)
                with self.redis_module.Client(self.redis, 'operator') as client:
                    self.check('no credential fallback on quota ACL denial',
                               all(client.command('EXISTS', k) == 1 for k in removed))
            finally:
                self.managed_config_path.write_bytes(original)
        receipt = self.sweep()
        self.check('automatic discovery scans two matching consumed expired ordinary grants',
                   receipt['grants'] == 2 and receipt['failed'] == 0)
        self.check('one invocation drains multiple reservation pages',
                   receipt['removed'] == 75 and receipt['inspected'] >= 81 and receipt['retained'] >= 6)
        with self.redis_module.Client(self.redis, 'operator') as client:
            self.check('aged terminal hashes and index memberships are removed together',
                       all(client.command('EXISTS', key) == 0
                           and client.command('SISMEMBER', key.rsplit(':reservation:', 1)[0] + ':reservations', key) == 0
                           for key in removed))
            self.check('recent, unresolved, legacy and nonmatching grant records retain exact bytes',
                       all(hash_fields(client, key) == value for key, value in preserved.items()))
            self.check('all account balance and authority fields remain byte-identical',
                       all(hash_fields(client, key) == value for key, value in balances.items()))
            self.check('pending reservation remains indexed', client.command('ZCARD', primary[0] + ':pending') == 1)
        self.check('automatic cleanup does not mutate any grant or consume unclaimed authority',
                   self.grant_bytes() == grants)
        repeated = self.sweep()
        self.check('repeated sweep is idempotent and discovers the same eligible grants',
                   repeated['grants'] == 2 and repeated['removed'] == 0 and repeated['failed'] == 0)
        manual = host.run([self.args.binary, '--config', self.config_path, '--workspace', self.workspace,
                           '--prune-retired', '--grant-id', second[1]['grant_id']])
        page = json.loads(manual.stdout)
        self.check('single-grant maintenance keeps its original receipt',
                   page['outcome'] == 'pruned_retired' and page['scan_complete'] is True
                   and page['next_cursor'] is None and page['removed'] == 0
                   and page['grant_digest'] == host.digest(second[1]))
        broken = self.seed_retired('c-conflicting-authority')
        later = self.seed_retired('d-after-conflict')
        with self.redis_module.Client(self.redis, 'operator') as client:
            self.account(client, *broken)
            key = self.item(client, broken[0], broken[2], 1, 'settled')
            client.command('HSET', broken[0], 'grant_digest', host.digest('another-authority'))
            before = hash_fields(client, broken[0])
            self.account(client, *later)
            later_item = self.item(client, later[0], later[2], 1, 'released')
        partial = self.sweep(success=False)
        self.check('a bad grant is counted without starving a later ledger',
                   partial['failed'] == 1 and partial['grants'] == 3 and partial['removed'] == 1)
        with self.redis_module.Client(self.redis, 'operator') as client:
            self.check('later ledger was pruned', client.command('EXISTS', later_item) == 0)
            self.check('authority mismatch fails the job and preserves foreign account and terminal evidence',
                       hash_fields(client, broken[0]) == before and client.command('EXISTS', key) == 1)
        host.save(self.root / 'sweep-receipts.json', self.receipts)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    for name in ('root', 'binary', 'management-db', 'pg-bin-dir', 'redis-bin-dir'):
        parser.add_argument('--' + name, type=Path, required=True)
    parser.add_argument('--management-test-binary', type=Path,
                        help='matching hiroute-daemon library test executable for internal maintenance')
    args = parser.parse_args()
    os.umask(0o077)
    for name in ('root', 'binary', 'management_db', 'pg_bin_dir', 'redis_bin_dir'):
        setattr(args, name, getattr(args, name).expanduser().absolute())
    if args.management_test_binary is not None:
        args.management_test_binary = args.management_test_binary.expanduser().absolute()
        if not args.management_test_binary.is_file():
            parser.error('missing management library test executable')
    if args.root.is_symlink() or (args.root.exists() and any(args.root.iterdir())):
        parser.error('--root must be a new empty private directory')
    for path in (args.binary, args.management_db, args.pg_bin_dir / 'postgres', args.redis_bin_dir / 'redis-server'):
        if not path.is_file():
            parser.error(f'missing required binary {path}')
    args.root.mkdir(parents=True, exist_ok=True, mode=0o700)
    args.root.chmod(0o700)
    scenario = Scenario(args, host.load_fixture('management-pg-fixture'), host.load_fixture('redis-fixture'))
    receipt = {'schema': 'hiroute.quota-sweep-host-scenario/v1', 'fixture': 'synthetic consumed grants and Redis records',
               'source': host.run(['git', '-C', REPO, 'rev-parse', 'HEAD']).stdout.strip(),
               'binary_sha256': hashlib.sha256(args.binary.read_bytes()).hexdigest(),
               'harness_sha256': hashlib.sha256(Path(__file__).read_bytes()).hexdigest(),
               'worktree_status': host.run(['git', '-C', REPO, 'status', '--porcelain']).stdout.splitlines(),
               'source_files': {str(path.relative_to(REPO)): hashlib.sha256(path.read_bytes()).hexdigest()
                                for pattern in ('crates/daemon/src/quota_provision/*',
                                                'crates/management-storage/src/quota_provision.rs',
                                                'crates/management-storage/src/quota_provision/*',
                                                'crates/daemon/src/management/quota_cleanup.rs',
                                                'crates/daemon/src/management/quota_cleanup/*')
                                for path in REPO.glob(pattern) if path.is_file()}}
    if args.management_test_binary is not None:
        receipt['management_test'] = MANAGEMENT_TEST
        receipt['management_test_binary_sha256'] = hashlib.sha256(args.management_test_binary.read_bytes()).hexdigest()
    code = 1
    try:
        scenario.execute()
        receipt['status'] = 'passed'
        code = 0
    except (OSError, RuntimeError, ValueError, AssertionError, subprocess.SubprocessError) as error:
        receipt['status'] = 'failed'
        receipt['error'] = str(error)
    finally:
        try:
            scenario.stop()
        except (OSError, RuntimeError, subprocess.SubprocessError) as error:
            receipt['cleanup_error'] = type(error).__name__
            code = 1
        receipt['cases'] = scenario.results
        host.save(args.root / 'receipt.json', receipt)
    print(json.dumps({'receipt': str(args.root / 'receipt.json'), 'status': receipt['status']}))
    return code


if __name__ == '__main__':
    sys.exit(main())
