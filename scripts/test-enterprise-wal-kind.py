#!/usr/bin/env python3
"""Synthetic local-kind cutover regressions. No kubectl or database access."""
import contextlib
import copy
import hashlib
import importlib.util
import io
import json
import os
import subprocess
from pathlib import Path
import tempfile
import time
from types import SimpleNamespace
import unittest
from unittest.mock import patch

import enterprise_wal_kind as kind

SPEC = importlib.util.spec_from_file_location(
    'wal_registration', Path(__file__).with_name('enterprise-wal-registration.py'))
wal = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(wal)


def encode(value):
    return json.dumps(value, separators=(',', ':'), ensure_ascii=False).encode()


class KindCutoverTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.out = Path(temporary.name)
        self.profile = wal.load_json(kind.PROFILE)
        self.workspace = self.profile['workspace']
        self.namespace = self.profile['namespace']
        self.epoch = {'workspace_id': self.workspace, 'control_epoch': 'local-epoch', 'recovery_ready': True}
        self.enterContext(patch.dict(os.environ, {
            'KUBE_CONTEXT': self.profile['context'], 'NS': self.namespace, 'WORKSPACE': self.workspace}))
        self.enterContext(contextlib.redirect_stdout(io.StringIO()))
        self.v1, self.v2 = wal.AUTHORITY_KEY, wal.LIVE_AUTHORITY_KEY
        self.checkpoint = None
        self.writes = []
        self.fail_patch = False
        self.receipt = None
        self.prefix = None
        self.processes = {}
        self.before_files = {}
        self.closed_marker = None
        self.objects = {}
        self.sts = self.store('statefulset', kind.STATEFULSET, {
            'spec': {'replicas': 2, 'updateStrategy': {'type': 'OnDelete'},
                     'template': {'spec': {'containers': [{'name': 'gateway', 'env': [
                         {'name': 'OTHER', 'value': 'preserved'}]}]}}}})
        state_mapping = [
            ('state', '/state', 'persistentVolumeClaim', 'claimName', 'local-state', False),
            ('authority', '/run/authority', 'configMap', 'name', wal.AUTHORITY_CONFIGMAP, True),
            ('config', '/run/config', 'configMap', 'name', kind.SYNC_MAP, True),
        ]
        management_spec = {
            'containers': [{'name': 'management', 'volumeMounts': [
                {'name': name, 'mountPath': path, 'readOnly': readonly}
                for name, path, _, _, _, readonly in state_mapping]}],
            'volumes': [{'name': name, source: {field: value}}
                        for name, _, source, field, value, _ in state_mapping],
        }
        self.deployment = self.store('deployment', kind.DEPLOYMENT, {
            'spec': {'replicas': 1, 'strategy': {'type': 'Recreate'},
                     'selector': {'matchLabels': {'app': 'hiroute-management'}},
                     'template': {'metadata': {'annotations': {'other': 'retained'}}, 'spec': management_spec}},
            'status': {'observedGeneration': 1, 'replicas': 1, 'updatedReplicas': 1, 'availableReplicas': 1}})
        self.rs = self.store('replicaset', 'management-rs', {})
        self.rs['metadata']['ownerReferences'] = [self.owner('Deployment', self.deployment)]
        self.store('pvc', 'local-state', {'status': {'phase': 'Bound'}})
        self.management_generation = 0
        self.sync = {'usage_authority_file': wal.AUTHORITY_PATH, 'gateway_namespace': self.namespace,
                     'gateway_service_account': 'hiroute-gateway',
                     'budget_redis': {'other': 'existing'}, 'tier2': {'managed_capture': True},
                     'policy': {'manifest_ttl_ms': 300000}}
        self.config = self.store('configmap', kind.SYNC_MAP, {'data': {'sync.json': kind.encode(self.sync)}})
        self.rollout()
        mounts, history = [], []
        for index, pod in enumerate(kind.PODS):
            self.replace(pod, uid=f'original-{index}', claim=f'wal-{pod}', initial=True)
            volume = {'claim_uid': self.objects['pvc', f'wal-{pod}']['metadata']['uid'],
                      'workspace_id': self.workspace, 'control_epoch': self.epoch['control_epoch']}
            mounts.append({'volume': volume, 'holder': self.holder(pod)})
        for index in range(27):
            for producer in self.registration(f'history-{index}')[1]:
                history.append({'volume': mounts[index % 2]['volume'], 'producer': producer})
        self.history = copy.deepcopy(history)
        self.cm = self.store('configmap', wal.AUTHORITY_CONFIGMAP, {'data': {self.v1: kind.encode({
            'schema': wal.SCHEMA, 'workspace_id': self.workspace, 'control_epoch': self.epoch['control_epoch'],
            'mounts': mounts, 'producers': history})}})
        for name, implementation in (
            ('get', self.get), ('kube_json', self.list_pods), ('kube', self.exec),
            ('apply_patch', self.apply),
        ):
            self.enterContext(patch.object(wal, name, side_effect=implementation))
        self.tool = kind.Cutover(wal, self.out)

    def store(self, resource, name, value):
        value['metadata'] = {'name': name, 'uid': resource + '-' + name, 'resourceVersion': '1', 'generation': 1}
        self.objects[resource, name] = value
        return value

    def owner(self, kind_name, value):
        return {'controller': True, 'kind': kind_name, **{
            k: value['metadata'][k] for k in ('uid', 'name')}}

    def get(self, resource, name):
        return copy.deepcopy(self.objects[resource, name])

    def list_pods(self, args):
        self.assertEqual(args[:2], ['get', 'pods'])
        if '-l' in args:
            self.assertEqual(args[args.index('-l') + 1], 'app=hiroute-management')
        names = ('management-pod',) if '-l' in args else (*kind.PODS, 'management-pod')
        return {'items': [self.get('pod', name) for name in names if ('pod', name) in self.objects]}

    def rollout(self):
        self.management_generation += 1
        pod = self.store('pod', 'management-pod', {
            'spec': copy.deepcopy(self.deployment['spec']['template']['spec']),
            'status': self.status('management', self.management_generation)})
        pod['metadata'].update(uid=f'management-uid-{self.management_generation}',
            ownerReferences=[self.owner('ReplicaSet', self.rs)],
            annotations=copy.deepcopy(self.deployment['spec']['template']['metadata']['annotations']))
        self.deployment['status']['observedGeneration'] = self.deployment['metadata']['generation']
        if json.loads(self.config['data']['sync.json']).get('usage_authority_reload'):
            self.checkpoint = self.cm['data'][self.v2]

    def status(self, container, instance):
        return {'containerStatuses': [{'name': container, 'ready': True,
            'containerID': f'container-{instance}', 'restartCount': instance}]}

    def replace(self, name, uid, claim, *, initial=False):
        if initial:
            pv = 'pv-' + claim
            pvc = self.store('pvc', claim, {'status': {'phase': 'Bound'}, 'spec': {'volumeName': pv}})
            self.store('pv', pv, {'status': {'phase': 'Bound'}, 'spec': {'claimRef': {
                'name': claim, 'namespace': self.namespace, 'uid': pvc['metadata']['uid']}}})
        prior = self.processes.get(name, 0)
        self.processes[name] = prior + 1
        container = copy.deepcopy(self.sts['spec']['template']['spec']['containers'][0])
        container.update(args=['--wal-directory', wal.WAL_DIRECTORY, '--sync-workspace', self.workspace],
                         volumeMounts=[{'name': 'wal', 'mountPath': '/var/lib/hiroute/wal'}])
        pod = self.store('pod', name, {
            'spec': {'containers': [container], 'serviceAccountName': 'hiroute-gateway', 'nodeName': 'worker-1',
                     'volumes': [{'name': 'wal', 'persistentVolumeClaim': {'claimName': claim}}]},
            'status': self.status('gateway', prior + 1)})
        pod['metadata'].update(uid=uid, ownerReferences=[self.owner('StatefulSet', self.sts)])

    def holder(self, name):
        return {'namespace': self.namespace, 'service_account': 'hiroute-gateway',
                'pod_name': name, 'pod_uid': self.objects['pod', name]['metadata']['uid']}

    def process(self, pod):
        return f'{pod}-process-{self.processes[pod]}'

    def registration(self, process):
        coordinates = [{'stream': stream, 'producer_epoch': f'{process}-{stream}',
                        'producer_id': 'gateway', 'stream_id': f'{process}-stream-{stream}'}
                       for stream in sorted(wal.STREAMS)]
        identities = [dict({k: v for k, v in item.items() if k != 'stream'}, channel=item['stream'])
                      for item in coordinates]
        return encode({'schema_version': 'hiroute.gateway.tier1-producers/v1',
                       'identities': identities, 'possible_tail_gap': True}), coordinates

    def exec(self, args):
        self.assertEqual(args[0], 'exec')
        pod, container, operation = args[1], args[3], args[5:]
        if operation[0] == '/usr/local/bin/hiroute-management-db':
            self.assertEqual((pod, container), ('management-pod', 'management'))
            self.assertEqual(operation[1:], ['--config', '/run/config/runtime.json',
                                             'gateway-epoch', '--workspace', self.workspace])
            return encode(self.epoch)
        if container == 'gateway':
            raw, _ = self.registration(self.process(pod))
            filename = 'producer-' + hashlib.sha256(raw).hexdigest() + '.json'
            if operation[0] == 'sh':
                ticks = 100 + self.processes[pod]
                pid1 = b'1 (gateway) S ' + (b'0 ' * 18) + f'{ticks}\nlocal-boot\n'.encode()
                if len(operation) == 3:
                    return pid1
                return (pid1 + encode(dict(self.holder(pod), schema_version='hiroute.gateway.tier1-current-producer/v1',
                            pid=1, start_ticks=ticks - 1 if self.closed_marker == pod else ticks,
                            boot_id='local-boot', registration_file=filename, process_epoch=self.process(pod),
                            workspace_id=self.workspace, control_epoch=self.epoch['control_epoch'])))
            if operation[0] == 'head':
                self.assertEqual(operation[-1], wal.WAL_DIRECTORY + '/' + filename)
                return raw
            self.assertTrue(operation[-1].startswith(wal.WAL_DIRECTORY + '/confirmed-prefix-'))
            return self.prefix
        if operation[0] == 'sh':
            if operation[-1] == self.profile['reload']['checkpoint_file']:
                return b'present\n' if self.checkpoint else b'absent\n'
            if 'head -c' in operation[2]:
                self.assertEqual(operation[-2], self.profile['reload']['checkpoint_file'])
                return self.checkpoint.encode()
            if 'sessions receipt' in operation[2]:
                return encode(self.receipt)
            self.assertIn('test -d', operation[2])
            return b''
        path = operation[-1]
        if path == kind.SYNC_PATH:
            return self.config['data']['sync.json'].encode()
        return self.cm['data'][Path(path).name].encode()

    def apply(self, out, resource, name, ops):
        self.assertEqual(out, self.out.resolve())
        obj = self.objects[resource, name]
        self.assertEqual([op['path'] for op in ops[:2]], ['/metadata/uid', '/metadata/resourceVersion'])
        for op in ops:
            target = obj
            *parents, key = op['path'][1:].split('/')
            for part in parents:
                target = target[int(part)] if isinstance(target, list) else target[part]
            key = key.replace('~1', '/')
            if op['op'] == 'test':
                self.assertEqual(target[key], op['value'])
            elif self.fail_patch:
                self.fail_patch = False
                raise wal.RegistrationError('synthetic CAS conflict')
            elif op['op'] == 'remove':
                del target[key]
            elif key == '-':
                target.append(op['value'])
            else:
                target[key] = op['value']
        obj['metadata']['resourceVersion'] = str(int(obj['metadata']['resourceVersion']) + 1)
        if resource == 'deployment':
            obj['metadata']['generation'] += 1
        self.writes.append((resource, name, ops))

    def stage(self, method, *args):
        self.tool.read()
        return getattr(self.tool, method)(*args)

    def transfer(self, name, apply=True, *, approved=True):
        return self.stage('register_static', self.transfer_args(name, apply, approved=approved))

    def transfer_args(self, name, apply, *, approved=True, stage='register-static'):
        proof = self.out / name / 'approval.json'
        return SimpleNamespace(stage=stage, pod=name, apply=apply,
            before_file=self.before_files[name] if approved else None,
            takeover_file=proof if approved else None,
            takeover_sha256=hashlib.sha256(proof.read_bytes()).hexdigest() if approved else None)

    def capture_old(self, name):
        with contextlib.redirect_stdout(io.StringIO()) as report:
            self.stage('takeover_before', SimpleNamespace(pod=name, record=True))
        return self.out / json.loads(report.getvalue())['before_file']

    def new_holder(self, name, *, uid=None):
        before = self.capture_old(name)
        self.before_files[name] = before
        self.replace(name, uid=uid or 'replacement-' + name, claim='wal-' + name)
        with contextlib.redirect_stdout(io.StringIO()) as report:
            self.stage('takeover_preview', before)
        subject = json.loads(report.getvalue())['subject']
        approval_dir = self.out / name
        approval_dir.mkdir(mode=0o700, exist_ok=True)
        records = {}
        for record in kind.TAKEOVER_RECORDS:
            content = ('synthetic fixture for ' + record).encode()
            wal.atomic_write(approval_dir / (record + '.record'), content)
            records[record] = hashlib.sha256(content).hexdigest()
        issued = int(time.time())
        wal.save_json(approval_dir / 'approval.json', {'schema': kind.APPROVAL_SCHEMA, 'subject': subject,
                      'issued_at': issued, 'expires_at': issued + 60, 'records': records})
        return approval_dir / 'approval.json'

    def move_to_stage(self):
        self.tool.preflight(True)
        self.stage('gateway_template', True)
        for name in kind.PODS:
            self.new_holder(name)
            self.transfer(name)
            self.stage('restart_management', True)
            self.rollout()
            self.stage('receiver')
        self.stage('stage_v2', True)

    def activate(self):
        self.stage('activate', True)
        self.stage('restart_management', True)
        self.rollout()

    def test_preflight_rejects_wrong_selector_or_partial_authority_mount(self):
        spec = self.deployment['spec']
        spec['selector']['matchLabels']['app'] = 'other'
        with self.assertRaises(wal.RegistrationError):
            self.tool.preflight(False)
        spec['selector']['matchLabels']['app'] = 'hiroute-management'
        volumes = spec['template']['spec']['volumes']
        wal.named(volumes, 'authority')['configMap']['items'] = [{'key': self.v1, 'path': self.v1}]
        with self.assertRaises(wal.RegistrationError):
            self.tool.preflight(False)
        self.assertEqual(self.writes, [])

    def test_live_preflight_checks_template_and_current_processes(self):
        self.move_to_stage()
        self.activate()
        writes = copy.deepcopy(self.writes)
        static = json.loads(self.cm['data'][self.v1])
        static['producers'].extend({'volume': static['mounts'][0]['volume'], 'producer': producer}
                                   for producer in self.registration('static-only')[1])
        self.cm['data'][self.v1] = kind.encode(static)
        with contextlib.redirect_stdout(io.StringIO()) as report:
            self.tool.preflight(False)
        observed = json.loads(report.getvalue())
        self.assertNotIn('image_pointer_pods', observed)
        self.assertEqual(observed['static_binding_mismatches'], 3)
        self.assertEqual(observed['producers'], len(json.loads(self.cm['data'][self.v2])['registrations']['producers']))
        container = self.sts['spec']['template']['spec']['containers'][0]
        pointer = next(e for e in container['env'] if e['name'] == kind.POINTER)
        original_env = copy.deepcopy(container['env'])
        for declared in ([], [dict(pointer, value='/tmp/wrong')], [pointer, pointer]):
            with self.subTest(declared=declared):
                container['env'] = [e for e in original_env if e['name'] != kind.POINTER] + declared
                with self.assertRaisesRegex(wal.RegistrationError, 'template.*pointer'):
                    self.tool.preflight(False)
        container['env'] = original_env
        self.closed_marker = kind.PODS[0]
        with self.assertRaisesRegex(wal.RegistrationError, 'running container process'):
            self.tool.preflight(False)
        self.closed_marker = None
        self.replace(kind.PODS[0], self.holder(kind.PODS[0])['pod_uid'], 'wal-' + kind.PODS[0])
        with self.assertRaisesRegex(wal.RegistrationError, 'not been registered'):
            self.tool.preflight(False)
        self.assertEqual(self.writes, writes)

    def test_live_preflight_rejects_revoked_current_producer(self):
        self.move_to_stage()
        self.activate()
        live = json.loads(self.cm['data'][self.v2])
        producer = live['registrations']['producers'][-1]['producer']
        live['revoked_producers'] = [{k: producer[k] for k in ('stream', 'producer_epoch')}]
        live['revision'] += 1
        self.checkpoint = self.cm['data'][self.v2] = kind.encode(live)
        with self.assertRaisesRegex(wal.RegistrationError, 'revoked'):
            self.tool.preflight(False)

    def test_live_preflight_accepts_image_pointer_and_rejects_bad_runtime_values(self):
        self.move_to_stage()
        self.activate()
        name = kind.PODS[0]
        container = self.objects['pod', name]['spec']['containers'][0]
        container['env'] = [e for e in container['env'] if e['name'] != kind.POINTER]
        expected = b'valid\n'
        original = self.exec
        runtime = expected

        def execute(args):
            if args[1] == name and args[5] == 'sh' and '/proc/1/environ' in args[7]:
                return runtime
            return original(args)

        writes = copy.deepcopy(self.writes)
        with patch.object(wal, 'kube', side_effect=execute):
            with contextlib.redirect_stdout(io.StringIO()) as report:
                self.tool.preflight(False)
            observed = json.loads(report.getvalue())
            self.assertEqual(observed['image_pointer_pods'], [name])
            self.assertIn('same-Pod image updates', observed['image_pointer_requirement'])
            with self.assertRaisesRegex(wal.RegistrationError, 'live Pod lacks'):
                self.stage('current_gateway', name)
            container['env'].append({'name': kind.POINTER, 'value': '/tmp/wrong'})
            with self.assertRaisesRegex(wal.RegistrationError, 'live Pod lacks'):
                self.tool.preflight(False)
            container['env'].pop()
            for runtime in (b'', b'valid', expected * 2):
                with self.subTest(runtime=runtime):
                    with self.assertRaisesRegex(wal.RegistrationError, 'running.*pointer'):
                        self.tool.preflight(False)
        self.assertEqual(self.writes, writes)

    def test_runtime_pointer_probe_filters_effective_pid1_environment(self):
        source = self.out / 'environment'
        probe = kind.RUNTIME_POINTER_PROBE.replace('/proc/1/environ', '"$3"')
        expected = (kind.POINTER + '=' + wal.CURRENT_PRODUCER).encode()
        for environment, valid in (
            (b'OTHER=private\0' + expected + b'\0', True),
            (b'OTHER=private\0', False),
            (b'OTHER=private\n' + expected + b'\0', False),
            (expected + b'\nOTHER=private\0', False),
            (b'HIROUTE_WAL_REGISTRATION_FILE=/tmp/wrong\0', False),
            (expected + b'\0' + expected + b'\0', False),
        ):
            with self.subTest(environment=environment):
                source.write_bytes(environment)
                result = subprocess.run(['sh', '-ec', probe, 'sh', kind.POINTER,
                                         wal.CURRENT_PRODUCER, str(source)], check=True, capture_output=True)
                self.assertEqual(result.stdout, b'valid\n' if valid else b'')
                self.assertEqual(result.stderr, b'')

    def test_local_live_takeover_checks_proof_and_preserves_preview(self):
        self.move_to_stage()
        self.activate()
        name = kind.PODS[0]
        self.new_holder(name, uid='second-replacement')
        before = self.cm['data'][self.v2]
        with self.assertRaisesRegex(wal.RegistrationError, 'trusted takeover proof required'):
            self.tool.watch_round()
        self.assertEqual(self.cm['data'][self.v2], before)
        args = self.transfer_args(name, False, stage='reconcile')
        kind.run(args, wal, self.out)
        self.assertEqual(self.cm['data'][self.v2], before)
        args.apply = True
        kind.run(args, wal, self.out)
        after = json.loads(self.cm['data'][self.v2])
        self.assertEqual(after['revision'], 2)
        self.assertIn(self.holder(name), [m['holder'] for m in after['registrations']['mounts']])
        self.assertEqual(after['registrations']['producers'][:81], self.history)
        self.checkpoint = self.cm['data'][self.v2]
        with self.assertRaisesRegex(wal.RegistrationError, 'Tier 2 holders'):
            self.tool.watch_round()
        self.stage('restart_management', True)
        self.rollout()
        self.stage('current_gateway', name)
        self.assertEqual(self.tool.watch_round()['state'], 'unchanged')

    def test_sequential_cutover_preserves_static_history_and_registers_same_pod_restart(self):
        self.move_to_stage()
        self.assertEqual(json.loads(self.cm['data'][self.v1])['producers'][:81], self.history)
        self.assertEqual(self.config['data']['sync.json'], kind.encode(self.sync))
        self.assertEqual(len(json.loads(self.cm['data'][self.v2])['registrations']['producers']), 87)
        self.activate()
        self.stage('receiver')
        name = kind.PODS[0]
        old_uid = self.holder(name)['pod_uid']
        self.replace(name, old_uid, 'wal-' + name)
        self.assertEqual(self.tool.watch_round()['revision'], 2)
        live = json.loads(self.cm['data'][self.v2])
        self.assertEqual(live['registrations']['producers'][:81], self.history)
        self.assertEqual(len(live['registrations']['producers']), 90)
        self.assertEqual(live['sessions'][0]['process_epoch'], self.process(name))
        self.checkpoint = self.cm['data'][self.v2]
        self.assertEqual(self.tool.watch_round()['state'], 'unchanged')
        updated = json.loads(self.config['data']['sync.json'])
        self.assertEqual({k: updated[k] for k in self.sync if k != 'usage_authority_file'},
                         {k: v for k, v in self.sync.items() if k != 'usage_authority_file'})

    def test_preview_conflict_stale_pointer_and_replay_cannot_change_authority(self):
        self.tool.preflight(False)
        self.assertFalse((self.out / kind.BASELINE).exists())
        self.tool.preflight(True)
        self.stage('gateway_template', False)
        self.assertEqual(self.writes, [])
        self.stage('gateway_template', True)
        name = kind.PODS[0]
        proof_path = self.new_holder(name)
        proof = wal.load_json(proof_path)
        stale = copy.deepcopy(proof)
        stale['subject']['replacement_holder']['pod_uid'] = 'stale-uid'
        wal.save_json(proof_path, stale)
        with self.assertRaisesRegex(wal.RegistrationError, 'does not match'):
            self.transfer(name)
        wal.save_json(proof_path, proof)
        self.closed_marker = name
        with self.assertRaisesRegex(wal.RegistrationError, 'running container process'):
            self.transfer(name)
        self.closed_marker = None
        self.transfer(name, apply=False)
        self.fail_patch = True
        with self.assertRaisesRegex(wal.RegistrationError, 'CAS conflict'):
            self.transfer(name)
        self.assertEqual(len(self.writes), 1)
        self.transfer(name)
        with self.assertRaisesRegex(wal.RegistrationError, 'obsolete authority'):
            self.transfer(name)
        self.transfer(name, approved=False)
        self.assertEqual(len(self.writes), 2)
        with self.assertRaisesRegex(wal.RegistrationError, 'complete the Management Recreate rollout'):
            self.capture_old(kind.PODS[1])
        self.assertEqual(len(self.writes), 2)

    def test_takeover_rejects_unreviewed_expired_and_tampered_evidence(self):
        self.tool.preflight(True)
        self.stage('gateway_template', True)
        name = kind.PODS[0]
        proof_path = self.new_holder(name)
        proof = wal.load_json(proof_path)
        with self.assertRaisesRegex(wal.RegistrationError, 'reviewed takeover approval required'):
            self.transfer(name, approved=False)
        args = self.transfer_args(name, True)
        wal.save_json(proof_path, {'previous_holder_fenced': True, 'exclusive_attachment_confirmed': True})
        with self.assertRaisesRegex(wal.RegistrationError, 'trusted SHA-256'):
            self.stage('register_static', args)
        with self.assertRaisesRegex(wal.RegistrationError, 'time-bound approval'):
            self.transfer(name)
        wal.save_json(proof_path, proof)
        record = proof_path.parent / 'receiver-and-writer-drain.record'
        original = record.read_bytes()
        record.unlink()
        with self.assertRaises(FileNotFoundError):
            self.transfer(name)
        wal.atomic_write(record, b'unreviewed drain data')
        with self.assertRaisesRegex(wal.RegistrationError, 'record is empty or its SHA-256 differs'):
            self.transfer(name)
        wal.atomic_write(record, original)
        with patch.object(kind.time, 'time', return_value=proof['expires_at']):
            with self.assertRaisesRegex(wal.RegistrationError, 'expired'):
                self.transfer(name)
        self.assertEqual(len(self.writes), 1)

    def test_takeover_rejects_same_name_pv_replacement_and_later_process(self):
        self.tool.preflight(True)
        self.stage('gateway_template', True)
        name = kind.PODS[0]
        self.new_holder(name)
        pv = self.objects['pv', 'pv-wal-' + name]
        original = pv['metadata']['uid']
        pv['metadata']['uid'] = 'different-pv-uid'
        with self.assertRaisesRegex(wal.RegistrationError, 'original PVC/PV binding'):
            self.transfer(name)
        pv['metadata']['uid'] = original
        self.replace(name, self.holder(name)['pod_uid'], 'wal-' + name)
        with self.assertRaisesRegex(wal.RegistrationError, 'does not match the observed subject'):
            self.transfer(name)
        self.assertEqual(len(self.writes), 1)

    def test_first_v2_restart_detects_process_change_after_activation_and_can_roll_back(self):
        self.move_to_stage()
        self.stage('activate', True)
        name = kind.PODS[0]
        self.replace(name, self.holder(name)['pod_uid'], 'wal-' + name)
        before = len(self.writes)
        with self.assertRaisesRegex(wal.RegistrationError, 'staged session is stale'):
            self.stage('restart_management', True)
        self.assertEqual(len(self.writes), before)
        self.stage('rollback', True)
        self.stage('rollback', True)
        self.transfer(name, approved=False)
        self.stage('restart_management', True)
        self.rollout()
        self.stage('stage_v2', True)

    def test_rollback_preserves_static_sync_and_never_discards_live_checkpoint(self):
        self.move_to_stage()
        self.stage('activate', True)
        self.stage('rollback', True)
        self.assertEqual(json.loads(self.config['data']['sync.json']), self.sync)
        self.stage('rollback', True)
        self.assertNotIn(self.v2, self.cm['data'])
        self.stage('stage_v2', True)
        self.activate()
        with self.assertRaisesRegex(wal.RegistrationError, 'finish activation or recover v2'):
            self.stage('rollback', True)
        accepted = self.checkpoint
        altered = json.loads(accepted)
        altered['sessions'][0]['process_epoch'] = 'conflicting-process'
        self.cm['data'][self.v2] = kind.encode(altered)
        with self.assertRaisesRegex(wal.RegistrationError, 'checkpoint differs'):
            self.stage('receiver')
        self.stage('recover_v2', True)
        self.assertEqual(self.cm['data'][self.v2], accepted)
        altered['revision'] += 1
        self.cm['data'][self.v2] = kind.encode(altered)
        with self.assertRaisesRegex(wal.RegistrationError, 'newer revision'):
            self.stage('recover_v2', True)

    def test_offline_recovery_requires_stopped_management_and_exact_checkpoint_digest(self):
        self.move_to_stage()
        self.activate()
        accepted = self.out / 'accepted-checkpoint.json'
        wal.atomic_write(accepted, self.checkpoint.encode())
        with self.assertRaisesRegex(wal.RegistrationError, '0 replica'):
            self.tool.read(stopped=True)
        self.deployment['spec']['replicas'] = 0
        self.deployment['status'] = {'observedGeneration': self.deployment['metadata']['generation']}
        del self.objects['pod', 'management-pod']
        del self.cm['data'][self.v2]
        self.tool.read(stopped=True)
        with self.assertRaisesRegex(wal.RegistrationError, 'SHA-256 differs'):
            self.tool.recover_v2(True, accepted, 'wrong')
        self.assertNotIn(self.v2, self.cm['data'])
        self.tool.recover_v2(True, accepted, kind.digest(self.checkpoint))
        self.assertEqual(self.cm['data'][self.v2], self.checkpoint)

    def test_recovery_reselects_v2_if_a_checkpoint_was_accepted_during_rollback(self):
        self.move_to_stage()
        self.stage('activate', True)
        self.stage('rollback', True)
        accepted = self.cm['data'][self.v2]
        self.checkpoint = accepted
        with self.assertRaisesRegex(wal.RegistrationError, 'v2 checkpoint exists'):
            self.stage('rollback', True)
        del self.cm['data'][self.v2]
        self.stage('recover_v2', True)
        self.assertEqual(self.cm['data'][self.v2], accepted)
        self.assertEqual(json.loads(self.config['data']['sync.json']), self.sync)
        self.stage('recover_v2', True)
        selected = json.loads(self.config['data']['sync.json'])
        self.assertEqual(selected['usage_authority_file'], wal.AUTHORITY_DIRECTORY + self.v2)
        self.stage('restart_management', True)
        self.rollout()
        self.stage('receiver')
        self.assertEqual(self.checkpoint, accepted)

    def test_health_rejects_expired_or_mismatched_watcher_evidence(self):
        self.move_to_stage()
        self.activate()
        self.tool.read()
        interval = self.profile['watch_interval_seconds']
        value = {'state': 'unchanged', 'target': self.cm['metadata']['uid'],
                 'revision': 1, 'updated_at': 10}
        heartbeat = self.out / kind.HEARTBEAT
        wal.save_json(heartbeat, value)
        with self.assertRaisesRegex(wal.RegistrationError, 'not holding'):
            self.tool.health()
        with self.tool.lock('kind-watch.lock'):
            with patch.object(kind.time, 'time', return_value=10 + 3 * interval + 1):
                with self.assertRaisesRegex(wal.RegistrationError, 'heartbeat expired'):
                    self.tool.health()
            with patch.object(kind.time, 'time', return_value=11):
                self.tool.health()
                wal.save_json(heartbeat, dict(value, revision=2))
                with self.assertRaisesRegex(wal.RegistrationError, 'current receiver revision'):
                    self.tool.health()

    def receipt_for(self, producer):
        self.receipt = {'status': 'succeeded', 'data': {
            'schema': 'hiroute.routing-receipt/v1', 'workspace_id': self.workspace, 'receipt_id': 'receipt-a',
            'request_id': 'request-a', 'producer': {'stream': producer}, 'outcome': 'accepted',
            'facts_completeness': 'complete', 'ordered_facts': [{'sequence': 2}, {'sequence': 7}]}}

    def prefix_for(self, producer, through):
        schema = 'hiroute.gateway.tier1-confirmed-prefix/v1'
        identity = [self.workspace, self.epoch['control_epoch'], producer['producer_epoch'], 1]
        self.prefix = encode(dict(zip(('workspace', 'control_epoch', 'producer_epoch', 'stream'), identity),
            schema_version=schema, through=through,
            sha256=hashlib.sha256(encode([schema, *identity, through])).hexdigest()))

    def test_same_pod_restart_requires_durable_ack_of_the_new_exact_receipt(self):
        self.move_to_stage()
        self.activate()
        name = kind.PODS[1]
        uid = self.holder(name)['pod_uid']
        self.replace(name, uid, 'wal-' + name)
        self.tool.watch_round()
        self.checkpoint = self.cm['data'][self.v2]
        stream = next(p for p in self.registration(self.process(name))[1] if p['stream'] == 'execution_fact')
        self.receipt_for(stream)
        args = SimpleNamespace(pod=name, current=True, historical=False, request_id='request-a', receipt_id='receipt-a')
        for through in (6, 7):
            self.prefix_for(stream, through)
            if through == 6:
                with self.assertRaisesRegex(wal.RegistrationError, 'has not covered'):
                    self.stage('ack', args)
            else:
                self.stage('ack', args)
        record, = self.out.glob(name + '.kind-ack-*.json')
        self.assertEqual(wal.load_json(record)['max_sequence'], 7)
        self.assertEqual(wal.load_json(record)['pod_uid'], uid)
        self.receipt['data']['request_id'] = 'another-request'
        with self.assertRaisesRegex(wal.RegistrationError, 'exact complete accepted receipt'):
            self.stage('ack', args)

    def test_historical_ack_belongs_to_retained_original_claim_after_takeover(self):
        self.move_to_stage()
        self.activate()
        name, peer = kind.PODS
        old_binding = next(b for b in self.history if b['producer']['stream'] == 'execution_fact')
        self.receipt_for(old_binding['producer'])
        self.prefix_for(old_binding['producer'], 7)
        args = SimpleNamespace(pod=name, current=False, historical=True, request_id='request-a', receipt_id='receipt-a')
        self.stage('ack', args)
        record, = self.out.glob(name + '.kind-ack-*.json')
        self.assertEqual(wal.load_json(record)['claim_uid'], old_binding['volume']['claim_uid'])
        args.pod = peer
        with self.assertRaisesRegex(wal.RegistrationError, 'outside the selected claim'):
            self.stage('ack', args)
        args.pod = name
        current = next(p for p in self.registration(self.process(name))[1] if p['stream'] == 'execution_fact')
        self.receipt_for(current)
        with self.assertRaisesRegex(wal.RegistrationError, 'requires a retained producer'):
            self.stage('ack', args)


if __name__ == '__main__':
    unittest.main()
