#!/usr/bin/env python3
"""Run the quota provision CLI against NEW isolated PostgreSQL and Redis TLS fixtures.

Example (binaries must come from the tested source revision)::

    python3 scripts/test-quota-provision-host.py \
      --root /private/tmp/hiroute-quota-host-UNIQUE \
      --binary target/debug/hiroute-quota-provision \
      --management-db target/debug/hiroute-management-db \
      --pg-bin-dir /path/to/postgresql-16.16/bin \
      --redis-bin-dir /path/to/redis-7.4.12/bin

Only the named new root is mutated. The scenario supplies synthetic persisted T92
rows and explicit synthetic authorizer grants. It does not establish publisher,
console authorization, deployment ACL ownership or business balance provenance.
Both servers are stopped on exit. Unique private inputs and receipt are retained.
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import subprocess
import sys
import time

REPO = Path(__file__).resolve().parents[1]


def load_fixture(name):
    spec = importlib.util.spec_from_file_location(name.replace('-', '_'), REPO / 'scripts' / (name + '.py'))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def canonical(value):
    return json.dumps(value, sort_keys=True, separators=(',', ':'), ensure_ascii=False)


def digest(value):
    return 'sha256:' + hashlib.sha256(canonical(value).encode()).hexdigest()


def literal(value):
    return "'" + str(value).replace("'", "''") + "'"


def save(path, value):
    path.write_text(json.dumps(value, indent=2) + '\n')


def run(command, *, expected=0):
    result = subprocess.run([str(part) for part in command], text=True, capture_output=True, timeout=30)
    if result.returncode != expected:
        raise AssertionError(f'{Path(command[0]).name} exit {result.returncode}, expected {expected}: {result.stderr[-1000:]}')
    return result


def address(workspace, epoch, budget, period):
    value = hashlib.sha256(b'hiroute-key-spend/v1')
    for part in (workspace, epoch, budget, period):
        encoded = part.encode()
        value.update(len(encoded).to_bytes(8, 'big'))
        value.update(encoded)
    return value.hexdigest()


class Scenario:
    def __init__(self, args, pg_module, redis_module):
        self.args = args
        self.pg_module = pg_module
        self.redis_module = redis_module
        self.pg = None
        self.redis = None
        self.results = []
        self.root = args.root
        self.workspace = 'quota-synthetic-workspace'
        self.epoch = 'quota-synthetic-control-epoch'
        self.quota_schema = 'hiroute_quota_' + hashlib.sha256(b'hiroute').hexdigest()[:32]

    def check(self, name, assertion):
        if not assertion:
            raise AssertionError(name)
        self.results.append({'case': name, 'verdict': 'pass'})

    def sql(self, statement, role='hiroute_operator', expected=0, sqlstate='42501'):
        environment = {key: value for key, value in os.environ.items() if not key.startswith('PG')}
        result = subprocess.run([str(self.args.pg_bin_dir / 'psql'), '-X', '-v', 'ON_ERROR_STOP=1', '-v', 'VERBOSITY=verbose',
                                 '-h', self.pg['socket_dir'], '-p', str(self.pg['port']), '-U', role,
                                 '-d', self.pg['database'], '-At'], input=statement,
                                text=True, capture_output=True, env=environment, timeout=10)
        if expected == 0 and result.returncode != 0:
            raise AssertionError(f'synthetic fixture SQL failed, role {role}, exit {result.returncode}')
        if expected != 0 and (result.returncode == 0
                              or re.search(r'ERROR:\s+' + re.escape(sqlstate) + ':', result.stderr) is None):
            raise AssertionError(f'expected SQLSTATE {sqlstate}, role {role}, exit {result.returncode}')
        return result.stdout.strip()

    def prepare(self, *, maintenance=False):
        self.pg = self.pg_module.prepare(self.pg_module.owned(self.root / 'pg'), self.args.pg_bin_dir)
        run([self.args.management_db, '--config', self.pg['configs']['migrate'], 'bootstrap-control',
             '--runtime-role', 'hiroute_runtime'])
        # Separate synthetic authorizer and provisioner credentials stay inside the
        # private fixture root. The normal management runtime receives neither.
        for role in ('provisioner', 'authorizer'):
            password = secrets.token_urlsafe(32)
            secret = self.root / 'pg' / 'secrets' / (role + '.password')
            secret.write_text(password + '\n')
            secret.chmod(0o600)
            self.sql(f'CREATE ROLE hiroute_{role} LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE '
                     f'NOINHERIT NOREPLICATION NOBYPASSRLS PASSWORD {literal(password)};'
                     f'GRANT CONNECT ON DATABASE hiroute_enterprise TO hiroute_{role};')
        self.sql('GRANT CREATE ON DATABASE hiroute_enterprise TO hiroute_migrate;')
        run([self.args.management_db, '--config', self.pg['configs']['migrate'], 'bootstrap-quota-provision',
             '--provisioner-role', 'hiroute_provisioner', '--authorizer-role', 'hiroute_authorizer'])
        self.sql('REVOKE CREATE ON DATABASE hiroute_enterprise FROM hiroute_migrate;')
        install = [self.args.management_db, '--config', self.pg['configs']['migrate'],
                   'bootstrap-quota-provision', '--provisioner-role', 'hiroute_provisioner',
                   '--authorizer-role', 'hiroute_authorizer']
        run(install)
        self.check('same-role quota schema bootstrap is idempotent', True)
        swapped = run([self.args.management_db, '--config', self.pg['configs']['migrate'],
                       'bootstrap-quota-provision', '--provisioner-role', 'hiroute_authorizer',
                       '--authorizer-role', 'hiroute_provisioner'], expected=1)
        self.check('quota schema bootstrap refuses swapped privilege owners',
                   json.loads(swapped.stderr) == {'ready': False, 'error': 'permission'})
        redis_root = self.root / 'redis'
        (redis_root / 'bin').mkdir(parents=True, mode=0o700)
        for name in ('redis-server', 'redis-cli'):
            shutil.copy2(self.args.redis_bin_dir / name, redis_root / 'bin' / name)
        self.redis = self.redis_module.prepare(redis_root)
        password_file = redis_root / 'secrets' / 'provisioner.password'
        password_file.write_text(secrets.token_urlsafe(32) + '\n')
        password_file.chmod(0o600)
        acl = redis_root / 'runtime' / 'users.acl'
        lines = acl.read_text().splitlines()
        commands = ['+auth', '+hello', '+select', '+client|setname', '+client|setinfo',
                    '+ping', '+echo', '+type', '+time', '+pttl', '+hget', '+hset',
                    '+evalsha', '+script|load']
        if maintenance:
            # Use an isolated maintenance ACL instead of granting the running
            # fixture's operator account permission to manage Redis users.
            commands.remove('+hset')
            commands.extend(['+sscan', '+scard', '+sismember', '+zscore', '+srem', '+del'])
        password_hash = hashlib.sha256(password_file.read_text().strip().encode()).hexdigest()
        lines.append(' '.join(['user hiroute_provisioner reset on', '#' + password_hash,
                               '~' + self.redis['prefix'] + 'quota:*', *commands]))
        acl.write_text('\n'.join(lines) + '\n')
        self.redis['users']['provisioner'] = {'username': 'hiroute_provisioner', 'password_file': str(password_file)}
        self.redis_module.start(redis_root, self.redis)
        postgres = json.loads(Path(self.pg['configs']['runtime']).read_text())
        postgres.update(username='hiroute_provisioner', password_file=str(self.root / 'pg/secrets/provisioner.password'))
        self.config = {'postgres': postgres, 'redis': {
            'endpoint': self.redis['url'], 'username': 'hiroute_provisioner', 'password_file': str(password_file),
            'ca_file': self.redis['tls']['ca_file'], 'prefix': self.redis['prefix']}}
        self.config_path = self.root / 'provision.json'
        save(self.config_path, self.config)

    def invoke(self, grant, success=True, error=None, config_path=None):
        result = run([self.args.binary, '--config', config_path or self.config_path, '--workspace', self.workspace,
                      '--grant-id', grant], expected=0 if success else 1)
        value = json.loads(result.stdout if success else result.stderr)
        if error is not None and value.get('error') != error:
            raise AssertionError(f'expected closed error {error}, received {value}')
        return value

    def seed(self, budget_id, grant_id):
        definition = {'budget_id': budget_id, 'revision': 1, 'display_name': 'Synthetic budget',
                      'policy': {'currency': 'USD', 'amount_micros': 5000, 'renewal': None}}
        owner = 'synthetic-owner-' + grant_id
        self.sql(f"INSERT INTO hiroute.workspace_revision_heads(workspace_id,revision) "
                 f"VALUES({literal(self.workspace)},1) ON CONFLICT DO NOTHING;")
        self.sql(f"INSERT INTO hiroute.operations(operation_id,workspace_id,principal,operation_kind,"
                 f"idempotency_key,request_digest,accepted_change_digest,expected_revisions_json,"
                 f"schema_version,plan_json,state,steps_json) VALUES({literal(owner)},"
                 f"{literal(self.workspace)},'synthetic-authorizer','synthetic',"
                 f"{literal(grant_id)},{literal(digest({}))},{literal(digest({}))},'{{}}',1,'{{}}','succeeded','[]');"
                 f"INSERT INTO hiroute.key_budget_definitions(workspace_id,budget_id,definition_json,"
                 f"definition_digest,owner_operation_id) VALUES({literal(self.workspace)},"
                 f"{literal(budget_id)},{literal(canonical(definition))},{literal(digest(definition))},{literal(owner)});")
        period = 'synthetic-period-' + grant_id
        grant = {'grant_id': grant_id, 'workspace_id': self.workspace, 'control_epoch': self.epoch,
                 'budget_id': budget_id, 'definition_digest': digest(definition),
                 'definition_owner_operation_id': owner, 'period_id': period, 'budget_epoch': 1,
                 'expires_at_unix_ms': int(time.time() * 1000) + 600000, 'opening_micros': 1000,
                 'redis_target': self.redis['url'], 'redis_prefix': self.redis['prefix']}
        locator = address(self.workspace, self.epoch, budget_id, period)
        columns = ['grant_id', 'workspace_id', 'redis_target', 'redis_prefix', 'ledger_address',
                   'grant_json', 'grant_digest']
        values = [grant_id, self.workspace, self.redis['url'], self.redis['prefix'], locator,
                  canonical(grant), digest(grant)]
        self.sql(f'INSERT INTO "{self.quota_schema}".quota_provision_grants('
                 + ','.join(columns) + ') VALUES(' + ','.join(map(literal, values)) + ');',
                 role='hiroute_authorizer')
        return self.redis['prefix'] + 'quota:' + locator, grant, definition

    def claim_is_false(self, grant_id):
        return self.sql(f'SELECT claimed FROM "{self.quota_schema}".quota_provision_grants '
                        f'WHERE grant_id={literal(grant_id)};') == 'f'

    def check_receipt(self, receipt, grant, definition, outcome):
        budget = {'definition': definition, 'budget_epoch': grant['budget_epoch'],
                  'period_id': grant['period_id'], 'expires_at_unix_ms': grant['expires_at_unix_ms']}
        self.check('receipt matches canonical T29 policy and address (' + outcome + ')',
                   receipt == {'outcome': outcome,
                               'ledger_address': address(self.workspace, self.epoch, grant['budget_id'], grant['period_id']),
                               'ledger_policy_digest': digest(budget), 'grant_digest': digest(grant)})

    def first_claim(self, grant):
        result = subprocess.run([str(self.args.binary), '--config', str(self.config_path),
                                 '--workspace', self.workspace, '--grant-id', grant],
                                text=True, capture_output=True, timeout=30)
        if result.returncode == 0:
            return json.loads(result.stdout)
        if result.returncode == 1:
            value = json.loads(result.stderr)
            if value == {'error': 'consumed quota grant requires ledger reconciliation'}:
                return value
        raise AssertionError('simultaneous first issuance returned an unexpected outcome')

    def t29(self, client, account, token, action, amount=0, charge=0):
        source = (REPO / 'crates/gateway/src/key_spending/redis.rs').read_text()
        script = re.search(r'const SCRIPT: &str = r#"(.*?)"#;', source, re.S).group(1)
        reservation = account + ':reservation:' + token
        policy = client.command('HGET', account, 'policy')
        expiry = int(time.time() * 1000) + 300000
        return client.command('EVAL', script, 4, account, reservation, account + ':pending',
                              account + ':reservations', 'synthetic-op-' + token, action, policy,
                              amount, 'synthetic-fixed-estimate', 'synthetic-key-generation',
                              'synthetic-settlement-' + action, charge, 30000, expiry, 1,
                              'synthetic-request-' + token)

    def execute(self):
        self.prepare()
        # A valid workspace with no grant demonstrates authority rejection separately
        # from the absence of a workspace configuration row.
        self.sql(f"INSERT INTO hiroute.workspace_revision_heads VALUES({literal(self.workspace)},1);")
        self.invoke('missing-authority', success=False, error='trusted quota provision authority is missing')
        self.check('missing durable authority rejected', True)
        account, grant, definition = self.seed('budget/synthetic-main', 'synthetic-main')
        receipt = self.invoke(grant['grant_id'])
        self.check_receipt(receipt, grant, definition, 'created')
        duplicate = dict(grant)
        duplicate.update(grant_id='synthetic-alias-duplicate',
                         redis_target=self.redis['url'].replace('localhost', '127.0.0.1'),
                         redis_prefix='synthetic-failover:')
        alias_values = [duplicate['grant_id'], self.workspace, duplicate['redis_target'],
                        duplicate['redis_prefix'], account.rsplit(':', 1)[1],
                        canonical(duplicate), digest(duplicate)]
        self.sql(f'INSERT INTO "{self.quota_schema}".quota_provision_grants('
                 'grant_id,workspace_id,redis_target,redis_prefix,ledger_address,grant_json,grant_digest) '
                 'VALUES(' + ','.join(map(literal, alias_values)) + ');',
                 role='hiroute_authorizer', expected=1, sqlstate='23505')
        self.check('endpoint alias and new prefix cannot reissue the same ledger address',
                   self.sql(f'SELECT count(*) FROM "{self.quota_schema}".quota_provision_grants '
                            f'WHERE grant_id={literal(duplicate["grant_id"])};') == '0')
        with self.redis_module.Client(self.redis, 'operator') as client:
            self.check('opening comes from explicit 1000 grant and differs from policy 5000',
                       client.command('HMGET', account, 'available', 'occupied', 'spent') == ['1000', '0', '0'])
            self.check('real T29 reserve succeeds', self.t29(client, account, 'spend', 'reserve', 300) == 1)
            self.check('real T29 mark sent succeeds', self.t29(client, account, 'spend', 'sent') == 1)
            self.check('real T29 known charge succeeds', self.t29(client, account, 'spend', 'usage', charge=120) == 1)
            self.check('real T29 second reservation succeeds', self.t29(client, account, 'unknown', 'reserve', 400) == 1)
            self.check('real T29 second mark sent succeeds', self.t29(client, account, 'unknown', 'sent') == 1)
            self.check('real T29 Unknown retains occupancy', self.t29(client, account, 'unknown', 'unknown') == 1)
            before = client.command('HGETALL', account)
            unknown_before = client.command('HGETALL', account + ':reservation:unknown')
            self.check('spent and Unknown counters reflect execution',
                       client.command('HMGET', account, 'available', 'occupied', 'spent') == ['480', '400', '120'])
        self.check_receipt(self.invoke(grant['grant_id']), grant, definition, 'existing')
        with ThreadPoolExecutor(max_workers=6) as pool:
            receipts = list(pool.map(lambda _: self.invoke(grant['grant_id']), range(12)))
        self.check('concurrent repeats report existing', all(value['outcome'] == 'existing' for value in receipts))
        with self.redis_module.Client(self.redis, 'operator') as client:
            self.check('repeat and concurrent provision preserve exact ledger bytes', client.command('HGETALL', account) == before)
            self.check('repeat and concurrent provision preserve Unknown bytes',
                       client.command('HGETALL', account + ':reservation:unknown') == unknown_before)
            self.check('ledger and Unknown retain no TTL', client.command('PTTL', account) == -1
                       and client.command('PTTL', account + ':reservation:unknown') == -1)
            # Only fixture-owned quota keys are removed. The durable PG claim remains.
            client.command('DEL', account, account + ':reservation:spend', account + ':reservation:unknown',
                           account + ':pending', account + ':reservations')
        self.invoke(grant['grant_id'], success=False, error='consumed quota grant requires ledger reconciliation')
        with self.redis_module.Client(self.redis, 'operator') as client:
            self.check('complete Redis ledger loss cannot reissue consumed grant', client.command('EXISTS', account) == 0)
        stale_account, stale_grant, stale_definition = self.seed('budget/synthetic-stale', 'synthetic-stale')
        stale_definition['revision'] = 2
        self.sql(f"UPDATE hiroute.key_budget_definitions SET definition_json={literal(canonical(stale_definition))},"
                 f"definition_digest={literal(digest(stale_definition))} WHERE workspace_id={literal(self.workspace)} "
                 f"AND budget_id={literal(stale_grant['budget_id'])};")
        self.invoke(stale_grant['grant_id'], success=False, error='quota provision definition is stale or corrupt')
        self.check('stale definition refusal leaves grant unclaimed', self.claim_is_false(stale_grant['grant_id']))
        with self.redis_module.Client(self.redis, 'operator') as client:
            self.check('stale T92 definition rejected before creating Redis state', client.command('EXISTS', stale_account) == 0)
        concurrent_account, concurrent_grant, concurrent_definition = self.seed('budget/synthetic-concurrent', 'synthetic-concurrent')
        with ThreadPoolExecutor(max_workers=8) as pool:
            first_results = list(pool.map(lambda _: self.first_claim(concurrent_grant['grant_id']), range(8)))
        self.check('simultaneous first claims create exactly one ledger',
                   sum(value.get('outcome') == 'created' for value in first_results) == 1)
        self.check_receipt(self.invoke(concurrent_grant['grant_id']), concurrent_grant, concurrent_definition, 'existing')
        with self.redis_module.Client(self.redis, 'operator') as client:
            self.check('simultaneous first claims retain one opening balance',
                       client.command('HMGET', concurrent_account, 'available', 'occupied', 'spent') == ['1000', '0', '0'])
        denied_config = json.loads(canonical(self.config))
        denied_config['redis']['prefix'] = 'hiroute-synthetic-other:'
        denied_path = self.root / 'wrong-namespace.json'
        save(denied_path, denied_config)
        self.invoke(stale_grant['grant_id'], success=False, error='invalid quota provision input', config_path=denied_path)
        self.check('namespace refusal leaves grant unclaimed', self.claim_is_false(stale_grant['grant_id']))
        for statement in (
            'SELECT plan_json FROM hiroute.operations;',
            'UPDATE hiroute.workspace_revision_heads SET revision=revision;',
            'UPDATE hiroute.key_budget_definitions SET definition_digest=definition_digest;',
            'UPDATE hiroute.operations SET state=state;',
            f'DELETE FROM "{self.quota_schema}".quota_provision_grants;',
            f'TRUNCATE "{self.quota_schema}".quota_provision_grants;',
        ):
            self.sql(statement, role='hiroute_provisioner', expected=1)
        self.check('provisioner cannot read plans or mutate T92 authority and durable grants', True)
        self.sql(f'UPDATE "{self.quota_schema}".quota_provision_grants SET claimed=true;',
                 role='hiroute_authorizer', expected=1)
        self.check('authorizer cannot consume grants', True)
        denied = False
        with self.redis_module.Client(self.redis, 'provisioner') as client:
            try:
                client.command('DEL', concurrent_account)
            except self.redis_module.RedisReplyError as error:
                denied = str(error).startswith('NOPERM')
        self.check('Redis provisioner ACL denies ledger deletion', denied)
        self.sql(f'UPDATE "{self.quota_schema}".quota_provision_grants SET claimed=false '
                 f'WHERE grant_id={literal(grant["grant_id"])};', role='hiroute_provisioner', expected=1, sqlstate='P0001')
        self.check('provisioner cannot reset the durable claim', True)
        self.sql(f'INSERT INTO "{self.quota_schema}".quota_provision_grants('
                 'grant_id,workspace_id,redis_target,redis_prefix,ledger_address,grant_json,grant_digest) '
                 "VALUES('forbidden','w','r','p','a','{}','x');", role='hiroute_runtime', expected=1)
        self.check('normal management runtime cannot mint quota grants', True)
        self.sql(f'INSERT INTO "{self.quota_schema}".quota_provision_grants('
                 'grant_id,workspace_id,redis_target,redis_prefix,ledger_address,grant_json,grant_digest) '
                 "VALUES('forbidden-provisioner','w','r','p','a','{}','x');",
                 role='hiroute_provisioner', expected=1)
        self.check('provisioner cannot mint quota grants', True)

    def stop(self):
        # Preparation can fail after a server has started. Recover only manifests
        # written under this run's newly created private fixture directories.
        redis_manifest = self.root / 'redis/manifest.json'
        pg_manifest = self.root / 'pg/manifest.json'
        if self.redis is None and redis_manifest.is_file():
            self.redis = json.loads(redis_manifest.read_text())
        if self.pg is None and pg_manifest.is_file():
            self.pg = json.loads(pg_manifest.read_text())
        try:
            if self.redis is not None:
                self.redis_module.stop(self.redis)
        finally:
            if self.pg is not None:
                self.pg_module.stop(self.pg)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--root', type=Path, required=True)
    parser.add_argument('--binary', type=Path, required=True)
    parser.add_argument('--management-db', type=Path, required=True)
    parser.add_argument('--pg-bin-dir', type=Path, required=True)
    parser.add_argument('--redis-bin-dir', type=Path, required=True)
    args = parser.parse_args()
    os.umask(0o077)
    for name in ('root', 'binary', 'management_db', 'pg_bin_dir', 'redis_bin_dir'):
        setattr(args, name, getattr(args, name).expanduser().absolute())
    if args.root.is_symlink() or (args.root.exists() and any(args.root.iterdir())):
        parser.error('--root must be a new empty private directory')
    for path in (args.binary, args.management_db, args.pg_bin_dir / 'postgres', args.redis_bin_dir / 'redis-server'):
        if not path.is_file():
            parser.error(f'missing required binary {path}')
    args.root.mkdir(parents=True, exist_ok=True, mode=0o700)
    args.root.chmod(0o700)
    scenario = Scenario(args, load_fixture('management-pg-fixture'), load_fixture('redis-fixture'))
    receipt = {'schema': 'hiroute.quota-provision-host-scenario/v1', 'fixture': 'synthetic authorizations only',
               'source': run(['git', '-C', REPO, 'rev-parse', 'HEAD']).stdout.strip(),
               'binary_sha256': hashlib.sha256(args.binary.read_bytes()).hexdigest(),
               'harness_sha256': hashlib.sha256(Path(__file__).read_bytes()).hexdigest(),
               'worktree_status': run(['git', '-C', REPO, 'status', '--porcelain']).stdout.splitlines(),
               'source_files': {str(path.relative_to(REPO)): hashlib.sha256(path.read_bytes()).hexdigest()
                                for pattern in ('crates/daemon/src/quota_provision/*',
                                                'crates/management-storage/src/quota_provision.rs',
                                                'crates/management-storage/src/quota_provision/*',
                                                'crates/gateway/src/key_spending/redis.rs')
                                for path in REPO.glob(pattern) if path.is_file()}}
    code = 1
    try:
        scenario.execute()
        receipt['status'] = 'passed'
        code = 0
    except (OSError, RuntimeError, AssertionError, subprocess.SubprocessError) as error:
        receipt['status'] = 'failed'
        receipt['error'] = str(error)
    finally:
        try:
            scenario.stop()
        except (OSError, RuntimeError, subprocess.SubprocessError) as error:
            receipt['cleanup_error'] = type(error).__name__
            code = 1
        receipt['cases'] = scenario.results
        save(args.root / 'receipt.json', receipt)
    print(json.dumps({'receipt': str(args.root / 'receipt.json'), 'status': receipt['status'],
                      'passed_cases': len(scenario.results)}))
    return code


if __name__ == '__main__':
    sys.exit(main())
