#!/usr/bin/env python3
"""Fresh issuer -> real Redis -> T07 period regression on NEW isolated fixtures.

Requires matching hiroute-quota-authorize, hiroute-quota-provision and
hiroute-management-db binaries; never builds them. Synthetic definition/T07
setup only: this does not establish ordinary provider, Plan or employee flows.
The existing host fixture owns and stops its PostgreSQL/Redis servers.
"""
import argparse
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import time

REPO = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location('quota_host', REPO / 'scripts/test-quota-provision-host.py')
host = importlib.util.module_from_spec(spec)
spec.loader.exec_module(host)


class Scenario(host.Scenario):
    def ready(self):
        self.prepare()
        host.run([self.args.management_db, '--config', self.pg['configs']['migrate'],
                  'bootstrap-gateway-sync', '--runtime-role', 'hiroute_runtime'])
        # T07 is now installed; repeat the explicit owner bootstrap to grant the
        # issuer only its current epoch/readiness witness columns.
        host.run([self.args.management_db, '--config', self.pg['configs']['migrate'],
                  'bootstrap-quota-provision', '--provisioner-role', 'hiroute_provisioner',
                  '--authorizer-role', 'hiroute_authorizer'])
        self.sql(f"INSERT INTO hiroute.workspace_revision_heads VALUES({host.literal(self.workspace)},1);"
                 f"INSERT INTO hiroute.gateway_control_epochs(workspace_id,control_epoch,recovery_ready) "
                 f"VALUES({host.literal(self.workspace)},{host.literal(self.epoch)},true);"
                 f"INSERT INTO hiroute.gateway_sync_workspaces(workspace_id,control_epoch,protection_key_id) "
                 f"VALUES({host.literal(self.workspace)},{host.literal(self.epoch)},'synthetic-protection');")
        issuer = dict(self.config['postgres'])
        issuer.update(username='hiroute_authorizer',
                      password_file=str(self.root / 'pg/secrets/authorizer.password'))
        self.issuer_config = self.root / 'issuer.json'
        host.save(self.issuer_config, issuer)
        self.denied_config = self.root / 'not-issuer.json'
        host.save(self.denied_config, self.config['postgres'])

    def issue(self, grant, *, success=True, config=None):
        path = self.root / 'grant.json'
        host.save(path, grant)
        result = host.run([self.args.authorizer, '--config', config or self.issuer_config,
                           '--workspace', self.workspace, 'issue', '--grant-file', path],
                          expected=0 if success else 1)
        return json.loads(result.stdout if success else result.stderr)

    def fresh(self, suffix, opening=0):
        budget = 'budget/fresh-' + suffix
        owner = 'synthetic-fresh-owner-' + suffix
        definition = {'budget_id': budget, 'revision': 1, 'display_name': 'Synthetic fresh budget',
                      'policy': {'currency': 'USD', 'amount_micros': 5000, 'renewal': None}}
        self.sql(f"INSERT INTO hiroute.operations(operation_id,workspace_id,principal,operation_kind,"
                 f"idempotency_key,request_digest,accepted_change_digest,expected_revisions_json,"
                 f"schema_version,plan_json,state,steps_json) VALUES({host.literal(owner)},"
                 f"{host.literal(self.workspace)},'synthetic-authorizer','synthetic',"
                 f"{host.literal(suffix)},{host.literal(host.digest({}))},{host.literal(host.digest({}))},"
                 f"'{{}}',1,'{{}}','succeeded','[]');"
                 f"INSERT INTO hiroute.key_budget_definitions(workspace_id,budget_id,definition_json,"
                 f"definition_digest,owner_operation_id) VALUES({host.literal(self.workspace)},"
                 f"{host.literal(budget)},{host.literal(host.canonical(definition))},"
                 f"{host.literal(host.digest(definition))},{host.literal(owner)});")
        grant = {'grant_id': 'fresh-' + suffix, 'workspace_id': self.workspace,
                 'control_epoch': self.epoch, 'budget_id': budget,
                 'definition_digest': host.digest(definition), 'definition_owner_operation_id': owner,
                 'period_id': 'fresh-period-' + suffix, 'budget_epoch': 1,
                 'expires_at_unix_ms': int(time.time() * 1000) + 600000,
                 'opening_micros': opening, 'redis_target': self.redis['url'],
                 'redis_prefix': self.redis['prefix']}
        return grant, definition

    def publish(self, grant, *, success=True):
        result = host.run([self.args.binary, '--config', self.config_path,
                          '--workspace', self.workspace, '--grant-id', grant['grant_id'], '--publish'],
                         expected=0 if success else 1)
        return json.loads(result.stdout if success else result.stderr)

    def periods(self, grant):
        return self.sql('SELECT count(*) FROM hiroute.gateway_budget_periods '
                        f"WHERE budget_id={host.literal(grant['budget_id'])};")

    def execute(self):
        self.ready()
        # Both financial identities use the same production readiness probe.
        # Column-only marker reads must not confer configuration or secret reads.
        for role in ('hiroute_authorizer', 'hiroute_provisioner'):
            for marker, version in (('management_bootstrap', 1), ('control_repository_meta', 3)):
                self.check(role + ' reads only readiness columns of ' + marker,
                           self.sql(f'SELECT singleton,version FROM hiroute.{marker};', role=role)
                           == f't|{version}')
                for statement in (f'UPDATE hiroute.{marker} SET version=version;',
                                  f'DELETE FROM hiroute.{marker};',
                                  f'INSERT INTO hiroute.{marker}(singleton,version) VALUES(false,1);'):
                    self.sql(statement, role=role, expected=1)
            self.sql('SELECT plan_json FROM hiroute.operations LIMIT 1;', role=role, expected=1)
            self.sql('SELECT ciphertext FROM hiroute.gateway_protected_materials LIMIT 1;',
                     role=role, expected=1)
            self.check(role + ' cannot mutate readiness or read operation inputs/provider material', True)
        grant, definition = self.fresh('zero')
        result = host.run([self.args.authorizer, '--config', self.issuer_config,
                           '--workspace', self.workspace, 'inspect', '--budget-id', grant['budget_id']])
        self.check('issuer inspects current completed definition and ready control epoch',
                   json.loads(result.stdout) == {'workspace_id': self.workspace, 'control_epoch': self.epoch,
                   'definition': definition, 'definition_digest': grant['definition_digest'],
                   'definition_owner_operation_id': grant['definition_owner_operation_id']})
        missing = dict(grant)
        del missing['opening_micros']
        self.issue(missing, success=False)
        self.issue(grant, success=False, config=self.denied_config)
        wrong = dict(grant, control_epoch='stale-control-epoch')
        self.issue(wrong, success=False)
        wrong = dict(grant, definition_owner_operation_id='wrong-owner')
        self.issue(wrong, success=False)
        self.check('missing opening, non-issuer, stale epoch and owner never authorize',
                   self.sql(f'SELECT count(*) FROM "{self.quota_schema}".quota_provision_grants;') == '0')
        receipt = self.issue(grant)
        self.check('explicit zero opening issued with canonical receipt',
                   receipt == {'grant_id': grant['grant_id'], 'grant_digest': host.digest(grant),
                   'ledger_address': host.address(self.workspace, self.epoch, grant['budget_id'], grant['period_id']),
                   'existing': False})
        self.check('unclaimed grant cannot publish a period',
                   self.sql(f'SELECT "{self.quota_schema}".quota_publish_verified_period('
                            f"{host.literal(grant['grant_id'])},{host.literal(host.digest(grant))});",
                            role='hiroute_provisioner') == 'f' and self.periods(grant) == '0')
        first = self.publish(grant)
        self.check('real zero Redis opening precedes existing T07 period publication',
                   first['outcome'] == 'created' and first['period_published'] is True
                   and first['grant_digest'] == receipt['grant_digest'] and self.periods(grant) == '1')
        self.check('same-ID issuance retry leaves consumed marker set',
                   self.issue(grant)['existing'] is True and not self.claim_is_false(grant['grant_id']))
        self.check('same-grant publish is idempotent and does not advance material twice',
                   self.publish(grant)['outcome'] == 'existing'
                   and self.sql('SELECT material_revision FROM hiroute.gateway_sync_workspaces;') == '1')
        account = self.redis['prefix'] + 'quota:' + first['ledger_address']
        with self.redis_module.Client(self.redis, 'operator') as client:
            self.check('policy maximum is not the explicit zero ledger balance',
                       client.command('HMGET', account, 'available', 'occupied', 'spent') == ['0', '0', '0'])
        self.issue(dict(grant, opening_micros=1000), success=False)
        self.issue(dict(grant, grant_id='fresh-alias', redis_prefix='another:'), success=False)
        self.check('changed same-ID and alias address cannot authorize a second opening',
                   self.sql(f'SELECT count(*) FROM "{self.quota_schema}".quota_provision_grants;') == '1')
        # A committed claim without Redis success must not expose a T07 period.
        missing, _ = self.fresh('lost')
        self.issue(missing)
        self.sql(f'UPDATE "{self.quota_schema}".quota_provision_grants SET claimed=true '
                 f"WHERE grant_id={host.literal(missing['grant_id'])};", role='hiroute_provisioner')
        error = self.publish(missing, success=False)
        self.check('consumed-but-missing Redis ledger cannot publish or recreate',
                   error == {'error': 'consumed quota grant requires ledger reconciliation'}
                   and self.periods(missing) == '0')
        stale, old = self.fresh('stale')
        changed = dict(old, revision=2)
        self.sql(f"UPDATE hiroute.key_budget_definitions SET definition_json={host.literal(host.canonical(changed))},"
                 f"definition_digest={host.literal(host.digest(changed))} WHERE budget_id={host.literal(stale['budget_id'])};")
        self.issue(stale, success=False)
        self.check('changed definition cannot be authorized from an old witness', self.periods(stale) == '0')
        # Receipt-only compatibility permits no T07 metadata, then stale epoch
        # rejects publication even though the old Redis ledger still exists.
        epoch_grant, _ = self.fresh('epoch', 1000)
        self.issue(epoch_grant)
        legacy = self.invoke(epoch_grant['grant_id'])
        self.check('legacy receipt-only invocation remains unchanged',
                   'period_published' not in legacy and self.periods(epoch_grant) == '0')
        self.sql(f"INSERT INTO hiroute.gateway_control_epochs(workspace_id,control_epoch,recovery_ready) "
                 f"VALUES({host.literal(self.workspace)},'new-control-epoch',true);"
                 "UPDATE hiroute.gateway_sync_workspaces SET control_epoch='new-control-epoch';")
        self.publish(epoch_grant, success=False)
        self.check('stale control epoch cannot publish an already created ledger', self.periods(epoch_grant) == '0')
        self.sql(f'SELECT "{self.quota_schema}".quota_publish_verified_period('
                 f"{host.literal(grant['grant_id'])},{host.literal(host.digest(grant))});",
                 role='hiroute_authorizer', expected=1)
        self.sql(f'SELECT "{self.quota_schema}".quota_publish_verified_period('
                 f"{host.literal(grant['grant_id'])},{host.literal(host.digest(grant))});",
                 role='hiroute_runtime', expected=1)
        self.check('issuer and normal runtime have no period completion capability', True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ('root', 'binary', 'authorizer', 'management-db', 'pg-bin-dir', 'redis-bin-dir'):
        parser.add_argument('--' + name, type=Path, required=True)
    args = parser.parse_args()
    os.umask(0o077)
    for name in vars(args):
        setattr(args, name, getattr(args, name).expanduser().absolute())
    if args.root.is_symlink() or (args.root.exists() and any(args.root.iterdir())):
        parser.error('--root must be a new empty private directory')
    for path in (args.binary, args.authorizer, args.management_db,
                 args.pg_bin_dir / 'postgres', args.redis_bin_dir / 'redis-server'):
        if not path.is_file():
            parser.error(f'missing required binary {path}')
    args.root.mkdir(parents=True, exist_ok=True, mode=0o700)
    args.root.chmod(0o700)
    scenario = Scenario(args, host.load_fixture('management-pg-fixture'), host.load_fixture('redis-fixture'))
    receipt = {'schema': 'hiroute.quota-fresh-host-scenario/v1', 'fixture': 'synthetic definitions/T07 only',
               'source': host.run(['git', '-C', REPO, 'rev-parse', 'HEAD']).stdout.strip(),
               'worktree_status': host.run(['git', '-C', REPO, 'status', '--porcelain']).stdout.splitlines(),
               'binaries': {str(p): hashlib.sha256(p.read_bytes()).hexdigest()
                            for p in (args.binary, args.authorizer, args.management_db)}}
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
        host.save(args.root / 'receipt.json', receipt)
    print(json.dumps({'receipt': str(args.root / 'receipt.json'), 'status': receipt['status'],
                      'passed_cases': len(scenario.results)}))
    return code


if __name__ == '__main__':
    sys.exit(main())
