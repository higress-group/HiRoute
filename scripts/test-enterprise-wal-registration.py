#!/usr/bin/env python3
"""Offline WAL registration regressions; all Kubernetes data is synthetic."""
import contextlib
import hashlib
import importlib.util
import io
import json
import os
import stat
import subprocess
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

SPEC = importlib.util.spec_from_file_location(
    'wal_registration', Path(__file__).with_name('enterprise-wal-registration.py'))
HELPER = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(HELPER)


def encode(value):
    return json.dumps(value, ensure_ascii=False, separators=(',', ':')).encode()


class WalRegistrationTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory(prefix='hiroute-wal-test-')
        self.addCleanup(directory.cleanup)
        self.out = Path(directory.name)
        self.env = patch.dict(os.environ, {'NS': 'hiroute-system', 'WORKSPACE': 'enterprise/main',
            'KUBE_CONTEXT': 'synthetic-only', 'WAL_EVIDENCE': str(self.out)})
        self.env.start()
        self.addCleanup(self.env.stop)
        self.epoch = {'workspace_id': 'enterprise/main', 'control_epoch': 'synthetic-epoch',
            'recovery_ready': True}
        self.management = {'metadata': {'name': 'management-test', 'uid': 'management-uid'},
            'spec': {'volumes': []}, 'status': {'phase': 'Running', 'containerStatuses': [{
                'name': 'management', 'containerID': 'management-instance',
                'restartCount': 0, 'ready': True}]}}
        self.cm = {'metadata': {'resourceVersion': '10'}, 'data': {'sync.json': json.dumps({
            'gateway_namespace': 'hiroute-system', 'gateway_service_account': 'hiroute-gateway',
            'policy': {'manifest_ttl_ms': 300000}}), 'unrelated-key': 'preserve'}}
        self.deployment = {'metadata': {'resourceVersion': '11'}, 'spec': {
            'replicas': 1, 'strategy': {'type': 'Recreate'}, 'template': {'spec': {
                'volumes': [{'name': 'config', 'configMap': {'name': 'hiroute-management-config'}}],
                'containers': [{'name': 'management', 'image': 'synthetic:image',
                    'volumeMounts': [{'name': 'config', 'mountPath': '/run/config'}]}]}}}}
        self.objects = {('configmap', 'hiroute-management-config'): self.cm,
            ('deployment', 'hiroute-management'): self.deployment,
            ('statefulset', 'hiroute-gateway'): {'metadata': {'uid': 'controller-uid'},
                'spec': {'replicas': 2}}, ('pod', 'management-test'): self.management}
        self.gateways, self.files = [], {}
        for ordinal in range(2):
            name = f'hiroute-gateway-{ordinal}'
            pod = {'metadata': {'name': name, 'uid': name + '-uid', 'ownerReferences': [{
                'controller': True, 'kind': 'StatefulSet', 'uid': 'controller-uid'}]},
                'spec': {'serviceAccountName': 'hiroute-gateway', 'containers': [{
                    'name': 'gateway', 'args': ['--wal-directory', '/var/lib/hiroute/wal/records',
                        '--sync-workspace', 'enterprise/main'], 'volumeMounts': [{
                            'name': 'wal', 'mountPath': '/var/lib/hiroute/wal'}]}],
                    'volumes': [{'name': 'wal', 'persistentVolumeClaim': {'claimName': 'wal-' + name}}]},
                'status': {'phase': 'Running', 'containerStatuses': [{'name': 'gateway',
                    'containerID': name + '-instance', 'restartCount': 0, 'ready': True}]}}
            self.gateways.append(pod)
            self.objects['pod', name] = pod
            self.objects['pvc', 'wal-' + name] = {'metadata': {'uid': 'pvc-' + str(ordinal)},
                'status': {'phase': 'Bound'}}
            identities = [{'channel': stream, 'producer_id': name + stream + '-id',
                'producer_epoch': name + stream + '-epoch', 'stream_id': name + stream + '-stream'}
                for stream in ['execution_fact', 'run_relation', 'native_continuation']]
            raw = encode({'schema_version': 'hiroute.gateway.tier1-producers/v1',
                'identities': identities, 'possible_tail_gap': True})
            filename = 'producer-' + hashlib.sha256(raw).hexdigest() + '.json'
            self.files[name, filename] = raw
            identity = ['enterprise/main', 'synthetic-epoch', identities[0]['producer_epoch'], 1]
            checkpoint = {'schema_version': 'hiroute.gateway.tier1-confirmed-prefix/v1',
                'workspace': identity[0], 'control_epoch': identity[1], 'producer_epoch': identity[2],
                'stream': 1, 'through': 7}
            checkpoint['sha256'] = hashlib.sha256(encode([
                checkpoint['schema_version'], *identity, 7])).hexdigest()
            filename = 'confirmed-prefix-' + hashlib.sha256(encode(identity)).hexdigest() + '.json'
            self.files[name, filename] = encode(checkpoint)
        self.mode = None
        self.calls = []
        mocked = patch.object(HELPER.subprocess, 'check_output', side_effect=self.kubectl)
        mocked.start()
        self.addCleanup(mocked.stop)
        quiet = contextlib.redirect_stdout(io.StringIO())
        quiet.__enter__()
        self.addCleanup(quiet.__exit__, None, None, None)

    def kubectl(self, command, *, stderr, timeout):
        self.assertEqual(stderr, subprocess.PIPE)
        self.assertEqual(timeout, 45)
        self.assertEqual(command[:5], ['kubectl', '--context', 'synthetic-only', '-n', 'hiroute-system'])
        args = command[5:]
        self.calls.append(args)
        if args[0] == 'get':
            if args[1] == 'pods':
                return encode({'items': [self.management] if '-l' in args
                    else self.gateways + [self.management]})
            return encode(self.objects[args[1], args[2]])
        self.assertEqual(args[0], 'exec', 'helper attempted a cluster mutation')
        if 'gateway-epoch' in args:
            self.assertEqual(args[5], '/usr/local/bin/hiroute-management-db')
            if self.mode == 'management-restarted':
                self.management['status']['containerStatuses'][0]['restartCount'] += 1
            if self.mode == 'management-replaced':
                self.management['metadata']['uid'] = 'replacement-management'
            if self.mode == 'management-terminating-during-exec':
                self.management['metadata']['deletionTimestamp'] = '2026-01-01T00:00:00Z'
            if self.mode == 'epoch-failed':
                raise subprocess.CalledProcessError(17, command, stderr=b'synthetic epoch error\n')
            return encode(self.epoch)
        name = args[1]
        if 'find' in args:
            path = next(file for pod, file in self.files if pod == name and file.startswith('producer-'))
            return (('/var/lib/hiroute/wal/records/' + path + '\n') *
                (2 if self.mode == 'multiple' else 1)).encode()
        self.assertIn('cat', args)
        raw = self.files[name, Path(args[-1]).name]
        return raw + b' ' if self.mode == 'bad-registration' else raw

    def read(self, name):
        return json.loads((self.out / name).read_text())

    def tearDown(self):
        self.assertTrue(all(call[0] in ['get', 'exec'] for call in self.calls))

    def test_authority_and_durable_confirmations(self):
        HELPER.capture()
        authority = self.read('wal-authority.json')
        self.assertEqual(len(authority['mounts']), 2)
        self.assertEqual(len(authority['producers']), 6)
        self.assertEqual({p['producer']['stream'] for p in authority['producers']},
            {'execution_fact', 'run_relation', 'native_continuation'})
        self.assertEqual({m['volume']['claim_uid'] for m in authority['mounts']}, {'pvc-0', 'pvc-1'})
        HELPER.verify()
        self.assertEqual([v['through'] for v in self.read('durable-confirmations.json')], [7, 7])
        key = next(k for k in self.files if k[1].startswith('confirmed-prefix-'))
        value = json.loads(self.files[key])
        value['through'] += 1
        self.files[key] = encode(value)
        with self.assertRaisesRegex(HELPER.RegistrationError, 'checksum mismatch'):
            HELPER.verify()

    def test_invalid_registration_digest_and_multiple_generations_refused(self):
        environment = {key: os.environ[key] for key in
            ['NS', 'WORKSPACE', 'KUBE_CONTEXT', 'WAL_EVIDENCE']}
        for missing in ['KUBE_CONTEXT', 'NS', 'WORKSPACE']:
            with self.subTest(missing=missing), patch.dict(os.environ,
                    {key: value for key, value in environment.items() if key != missing},
                    clear=True), patch('sys.argv', ['wal-registration', 'capture']), \
                    contextlib.redirect_stderr(io.StringIO()):
                with self.assertRaises(SystemExit) as stopped:
                    HELPER.main()
                self.assertEqual(stopped.exception.code, 2)
        self.assertEqual(self.calls, [], 'missing context must fail before kubectl')
        for mode, message in [('bad-registration', 'SHA-256 mismatch'),
                              ('multiple', 'expected one producer file')]:
            with self.subTest(mode=mode):
                evidence = self.out / mode
                evidence.mkdir(mode=0o700)
                self.mode = mode
                with patch.dict(os.environ, {'WAL_EVIDENCE': str(evidence)}):
                    with self.assertRaisesRegex(HELPER.RegistrationError, message):
                        HELPER.capture()
                self.assertFalse((evidence / 'wal-authority.json').exists())

    def test_changed_holder_refused_and_old_patches_archived(self):
        HELPER.capture()
        HELPER.prepare()
        self.gateways[0]['metadata']['uid'] = 'replacement-pod-uid'
        with self.assertRaisesRegex(HELPER.RegistrationError, 'Gateway process changed'):
            HELPER.prepare()
        with self.assertRaisesRegex(HELPER.RegistrationError, 'Gateway holder or process changed'):
            HELPER.verify()
        for name in ['sync.patch.json', 'management-mount.patch.json']:
            self.assertFalse((self.out / name).exists())
            self.assertEqual(len(list(self.out.glob(name + '.previous-*'))), 1)

    def test_prepare_refreshes_versions_and_preserves_configuration_on_retry(self):
        HELPER.capture()
        self.cm['metadata']['resourceVersion'] = '20'
        sync = json.loads(self.cm['data']['sync.json'])
        sync['budget_redis'] = {'url': 'rediss://synthetic.invalid:6379/0'}
        self.cm['data']['sync.json'] = json.dumps(sync)
        self.deployment['metadata']['resourceVersion'] = '21'
        HELPER.prepare()
        first = self.read('sync.patch.json')
        self.assertEqual(first[0]['value'], '20')
        self.assertEqual(json.loads(first[2]['value'])['budget_redis'], sync['budget_redis'])
        mount = self.read('management-mount.patch.json')
        self.assertEqual(mount['metadata']['resourceVersion'], '21')
        self.assertEqual(set(mount['spec']['template']['spec']['containers'][0]),
            {'name', 'volumeMounts'})
        # The mount succeeded. Another ConfigMap update raced the still-pending sync patch.
        pod_spec = self.deployment['spec']['template']['spec']
        mount_spec = mount['spec']['template']['spec']
        pod_spec['volumes'].extend(mount_spec['volumes'])
        pod_spec['containers'][0]['volumeMounts'].extend(mount_spec['containers'][0]['volumeMounts'])
        sync['policy']['manifest_ttl_ms'] = 400000
        self.cm['data']['sync.json'] = json.dumps(sync)
        self.cm['metadata']['resourceVersion'] = '22'
        self.objects['configmap', 'hiroute-wal-authority'] = {'data': {
            'wal-authority.json': (self.out / 'wal-authority.json').read_text()}}
        self.deployment['metadata']['resourceVersion'] = '23'
        HELPER.prepare()
        retry = self.read('sync.patch.json')
        self.assertEqual(retry[0]['value'], '22')
        self.assertEqual(json.loads(retry[2]['value'])['policy']['manifest_ttl_ms'], 400000)
        self.assertFalse((self.out / 'management-mount.patch.json').exists())

        self.cm['data']['sync.json'] = retry[2]['value']
        with self.assertRaisesRegex(HELPER.RegistrationError, 'already configured'):
            HELPER.prepare()
        installed = self.read('wal-authority.json')
        installed['mounts'][0]['holder']['pod_uid'] = 'different-installed-holder'
        self.objects['configmap', 'hiroute-wal-authority']['data']['wal-authority.json'] = json.dumps(installed)
        with self.assertRaisesRegex(HELPER.RegistrationError, 'installed authority differs'):
            HELPER.prepare()
        self.assertFalse((self.out / 'sync.patch.json').exists())

    def test_evidence_directory_requires_private_owned_directory_before_kubectl(self):
        shared = self.out / 'shared'
        shared.mkdir(mode=0o750)
        shared.chmod(0o750)
        link = self.out / 'link'
        private = self.out / 'private'
        private.mkdir(mode=0o700)
        link.symlink_to(private, target_is_directory=True)
        file = self.out / 'ordinary-file'
        file.touch()
        for path, message in [(shared, 'deny group and other access'),
                              (link, 'must be an existing directory'),
                              (file, 'must be an existing directory'),
                              (self.out / 'missing', 'cannot inspect WAL_EVIDENCE')]:
            with self.subTest(path=path.name), patch.dict(os.environ, {'WAL_EVIDENCE': str(path)}):
                for action in [HELPER.capture, HELPER.prepare, HELPER.verify]:
                    with self.assertRaisesRegex(HELPER.RegistrationError, message):
                        action()
        with patch.object(HELPER.os, 'geteuid', return_value=os.geteuid() + 1):
            with self.assertRaisesRegex(HELPER.RegistrationError, 'owned by the effective user'):
                HELPER.capture()
        self.assertEqual(self.calls, [])

    def test_atomic_write_fsyncs_private_temp_file_before_replacing_symlink(self):
        target = self.out / 'target.json'
        target.write_bytes(b'preserve')
        destination = self.out / 'evidence.json'
        destination.symlink_to(target)
        real_fsync, real_replace = os.fsync, os.replace
        observed = []

        def fsync(fd):
            observed.append('fsync')
            self.assertEqual(stat.S_IMODE(os.fstat(fd).st_mode), 0o600)
            real_fsync(fd)

        def replace(source, path):
            self.assertEqual(observed, ['fsync'])
            self.assertEqual(source.parent, destination.parent)
            self.assertEqual(source.read_bytes(), b'complete evidence')
            self.assertTrue(path.is_symlink())
            observed.append('replace')
            real_replace(source, path)

        with patch.object(HELPER.os, 'fsync', side_effect=fsync), \
                patch.object(HELPER.os, 'replace', side_effect=replace):
            HELPER.atomic_write(destination, b'complete evidence')
        self.assertEqual(observed, ['fsync', 'replace'])
        self.assertFalse(destination.is_symlink())
        self.assertEqual(destination.read_bytes(), b'complete evidence')
        self.assertEqual(target.read_bytes(), b'preserve')

    def test_failed_atomic_write_preserves_destination_and_cleans_temp_file(self):
        destination = self.out / 'evidence.json'
        destination.write_bytes(b'previous')
        for operation in ['fsync', 'replace']:
            with self.subTest(operation=operation), \
                    patch.object(HELPER.os, operation, side_effect=OSError('synthetic failure')):
                with self.assertRaisesRegex(OSError, 'synthetic failure'):
                    HELPER.atomic_write(destination, b'new evidence')
                self.assertEqual(destination.read_bytes(), b'previous')
                self.assertEqual(list(self.out.iterdir()), [destination])

    def test_pinned_management_pod_checked_before_epoch_exec(self):
        with self.assertRaisesRegex(HELPER.RegistrationError, 'unexpected Management Pod'):
            HELPER.management_epoch('enterprise/main', layout=HELPER.ManagementLayout(expected_pod='other'))
        self.assertFalse(any(call[0] == 'exec' for call in self.calls))

    def test_prepare_refuses_terminating_or_unready_management_before_exec(self):
        HELPER.capture()
        metadata, status = self.management['metadata'], self.management['status']
        ready = status['containerStatuses']
        for field, key, value, message in [
            (metadata, 'deletionTimestamp', '2026-01-01T00:00:00Z', 'Pod is terminating'),
            (status, 'containerStatuses', None, 'container is not ready'),
            (status, 'containerStatuses', [dict(ready[0], ready=False)], 'container is not ready'),
        ]:
            with self.subTest(value=value), patch.dict(field, {key: value}):
                self.calls.clear()
                with self.assertRaisesRegex(HELPER.RegistrationError, message):
                    HELPER.prepare()
                self.assertFalse(any(call[0] == 'exec' for call in self.calls))
                self.assertFalse((self.out / 'sync.patch.json').exists())

    def test_prepare_refuses_management_process_change_during_epoch_query(self):
        HELPER.capture()
        for mode, message in [('management-restarted', 'process changed during gateway-epoch'),
                              ('management-replaced', 'process changed during gateway-epoch'),
                              ('management-terminating-during-exec', 'Pod is terminating')]:
            with self.subTest(mode=mode):
                self.mode = mode
                self.calls.clear()
                with self.assertRaisesRegex(HELPER.RegistrationError, message):
                    HELPER.prepare()
                epoch_call = next(call for call in self.calls if 'gateway-epoch' in call)
                self.assertEqual(self.calls[self.calls.index(epoch_call) + 1][:3],
                                 ['get', 'pod', 'management-test'])
                self.assertFalse((self.out / 'management-mount.patch.json').exists())

    def test_prepare_failure_includes_kubectl_stderr(self):
        HELPER.capture()
        self.mode = 'epoch-failed'
        stderr = io.StringIO()
        with patch('sys.argv', ['wal-registration', 'prepare']), contextlib.redirect_stderr(stderr):
            with self.assertRaises(SystemExit) as stopped:
                HELPER.main()
        self.assertEqual(stopped.exception.code, 1)
        self.assertIn('WAL registration prepare: kubectl exec management-test', stderr.getvalue())
        self.assertIn('exit 17; stderr: synthetic epoch error', stderr.getvalue())
        self.assertFalse((self.out / 'sync.patch.json').exists())

    def test_prepare_does_not_leave_mount_patch_when_sync_write_fails(self):
        HELPER.capture()
        atomic_write = HELPER.atomic_write

        def fail_sync_write(path, data):
            if path.name == 'sync.patch.json':
                raise OSError('synthetic sync write error')
            atomic_write(path, data)

        with patch.object(HELPER, 'atomic_write', side_effect=fail_sync_write):
            with self.assertRaisesRegex(OSError, 'synthetic sync write error'):
                HELPER.prepare()
        self.assertFalse((self.out / 'management-mount.patch.json').exists())
        self.assertFalse((self.out / 'sync.patch.json').exists())


class WalLiveRegistrationTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory(prefix='hiroute-wal-live-test-')
        self.addCleanup(tmp.cleanup)
        self.out = Path(tmp.name)
        self.enterContext(patch.dict(os.environ, {'NS': 'hiroute-system',
            'WORKSPACE': 'enterprise/main', 'KUBE_CONTEXT': 'synthetic-only'}))
        self.enterContext(contextlib.redirect_stdout(io.StringIO()))
        self.epoch = {'workspace_id': 'enterprise/main', 'control_epoch': 'control-a', 'recovery_ready': True}
        self.state = {'schema': HELPER.LIVE_SCHEMA, 'revision': 1,
            'registrations': {'schema': HELPER.SCHEMA, 'workspace_id': 'enterprise/main',
                'control_epoch': 'control-a', 'mounts': [], 'producers': []},
            'sessions': [], 'revoked_producers': []}
        self.cm = {'metadata': {'uid': 'configmap-uid', 'resourceVersion': '20'}, 'data': {}}
        self.current = {}
        self.writes = []
        self.reject_cas = False
        for index in range(2):
            name = f'hiroute-gateway-{index}'
            claim = f'pvc-{index}'
            volume = {'workspace_id': 'enterprise/main', 'control_epoch': 'control-a', 'claim_uid': claim}
            holder = {'namespace': 'hiroute-system', 'service_account': 'hiroute-gateway',
                      'pod_name': name, 'pod_uid': 'uid-' + name}
            self.state['registrations']['mounts'].append({'volume': volume, 'holder': holder})
            self.state['sessions'].append({'claim_uid': claim, 'process_epoch': 'original-' + name})
            raw, coordinates = self.registration('original-' + name)
            filename = 'producer-' + hashlib.sha256(raw).hexdigest() + '.json'
            self.current[name] = {'holder': dict(holder), 'epoch': 'original-' + name,
                                  'claim': claim, 'registration': raw, 'filename': filename}
            self.state['registrations']['producers'].extend(
                {'volume': volume, 'producer': value} for value in coordinates)
        self.store(self.state)
        self.enterContext(patch.object(HELPER, 'managed_projection', return_value=HELPER.AUTHORITY_KEY))
        self.enterContext(patch.object(HELPER, 'management_epoch', return_value=(b'', self.epoch)))
        self.enterContext(patch.object(HELPER, 'get', side_effect=self.get))
        self.enterContext(patch.object(HELPER, 'gateway_mount', side_effect=self.mount))
        self.enterContext(patch.object(HELPER, 'process_status', side_effect=self.fingerprint))
        self.enterContext(patch.object(HELPER, 'live_process', side_effect=self.process))
        self.enterContext(patch.object(HELPER, 'kube_json', return_value={'items': []}))
        self.enterContext(patch.object(HELPER, 'kube', side_effect=self.kube))

    def registration(self, process):
        coordinates = [{'producer_epoch': process + stream, 'stream': stream,
                        'producer_id': 'producer', 'stream_id': process + stream + '-stream'}
                       for stream in sorted(HELPER.STREAMS)]
        identities = [dict({k: v for k, v in item.items() if k != 'stream'}, channel=item['stream'])
                      for item in coordinates]
        return encode({'schema_version': 'hiroute.gateway.tier1-producers/v1', 'identities': identities,
                       'possible_tail_gap': True}), coordinates

    def store(self, value):
        self.cm['data']['wal-authority.json'] = json.dumps(value)

    def installed(self):
        return json.loads(self.cm['data']['wal-authority.json'])

    def get(self, kind, name):
        if kind == 'configmap':
            self.assertEqual(name, HELPER.AUTHORITY_CONFIGMAP)
            return self.cm
        if kind == 'statefulset':
            return {'metadata': {'uid': 'controller-uid'}, 'spec': {'replicas': 2}}
        self.assertEqual(kind, 'pod')
        return name

    def fingerprint(self, pod, container):
        current = self.current[pod]
        return [current['holder']['pod_uid'], current['epoch'], 1]

    def mount(self, name, pod, controller_uid, workspace, all_pods):
        return self.fingerprint(pod, 'gateway'), 'wal-' + name, self.current[name]['claim'], {}

    def process(self, name, holder, epoch):
        self.assertEqual(holder, self.current[name]['holder'])
        self.assertEqual(epoch, self.epoch)
        return self.current[name]['epoch'], self.current[name]['filename']

    def kube(self, args):
        if args[0] == 'exec':
            return self.current[args[1]]['registration']
        self.assertEqual(args[:4], ['patch', 'configmap', HELPER.AUTHORITY_CONFIGMAP, '--type=json'])
        self.assertEqual(args[4], '--patch-file')
        path = Path(args[5])
        self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o600)
        document = json.loads(path.read_text())
        self.assertEqual(document[:3], [
            {'op': 'test', 'path': '/metadata/uid', 'value': 'configmap-uid'},
            {'op': 'test', 'path': '/metadata/resourceVersion', 'value': self.cm['metadata']['resourceVersion']},
            {'op': 'test', 'path': '/data/wal-authority.json', 'value': self.cm['data']['wal-authority.json']}])
        if self.reject_cas:
            raise HELPER.RegistrationError('synthetic compare-and-swap conflict')
        self.writes.append(document)
        self.cm['data']['wal-authority.json'] = document[-1]['value']
        self.cm['metadata']['resourceVersion'] = str(int(self.cm['metadata']['resourceVersion']) + 1)
        return b''

    def restart(self, name, epoch):
        current = self.current[name]
        raw, _ = self.registration(epoch)
        current.update(epoch=epoch, registration=raw,
                       filename='producer-' + hashlib.sha256(raw).hexdigest() + '.json')

    def cluster_fixture(self):
        pod = 'hiroute-management-abcdef1234-abcde'
        self.enterContext(patch.dict(os.environ, {
            'WAL_MANAGEMENT_POD': pod, 'WAL_AUTHORITY_UID': 'configmap-uid',
            'WAL_GATEWAY_UID': 'controller-uid', 'WAL_MANAGEMENT_UID': 'deployment-uid'}))
        self.checkpoint = self.cm['data'][HELPER.AUTHORITY_KEY].encode()
        self.projected = self.checkpoint

        def get(kind, name):
            if kind == 'deployment':
                return {'metadata': {'uid': 'deployment-uid'}}
            return self.get(kind, name)

        def kube(args):
            if args[:2] == ['exec', pod]:
                self.assertEqual(args[2:6], ['-c', 'management', '--', 'cat'])
                if args[-1] == HELPER.AUTHORITY_PATH:
                    return self.projected
                self.assertEqual(args[-1], '/state/runtime/wal-authority-checkpoint.json')
                return self.checkpoint
            return self.kube(args)

        HELPER.get.side_effect = get
        HELPER.kube.side_effect = kube

    def test_cluster_registration_waits_for_management_and_never_replays_a_patch(self):
        self.cluster_fixture()
        self.restart('hiroute-gateway-0', 'fresh-process')
        self.assertEqual(HELPER.cluster_round(self.out, False)['wal_authority'], 'preview')
        self.assertEqual(self.writes, [])
        self.assertEqual(HELPER.cluster_round(self.out, True)['wal_authority'], 'published')
        self.assertEqual(len(self.installed()['registrations']['producers']), 9)
        with self.assertRaisesRegex(HELPER.RegistrationError, 'projection'):
            HELPER.cluster_round(self.out, True)
        self.projected = self.cm['data'][HELPER.AUTHORITY_KEY].encode()
        with self.assertRaisesRegex(HELPER.RegistrationError, 'checkpoint'):
            HELPER.cluster_round(self.out, True)
        self.checkpoint = self.projected
        self.assertEqual(HELPER.cluster_round(self.out, True), {'wal_authority': 'unchanged', 'revision': 2})
        self.assertEqual(len(self.writes), 1)

    def test_cluster_refuses_recreated_objects_and_unapproved_takeover(self):
        self.cluster_fixture()
        self.restart('hiroute-gateway-0', 'fresh-process')
        for key in ('WAL_AUTHORITY_UID', 'WAL_GATEWAY_UID', 'WAL_MANAGEMENT_UID'):
            with self.subTest(key=key), patch.dict(os.environ, {key: 'replacement'}):
                with self.assertRaises(HELPER.RegistrationError):
                    HELPER.cluster_round(self.out, True)
        self.current['hiroute-gateway-0']['holder']['pod_uid'] = 'replacement'
        with self.assertRaisesRegex(HELPER.RegistrationError, 'takeover proof required'):
            HELPER.cluster_round(self.out, True)
        self.assertEqual(self.writes, [])

    def test_cluster_conflict_never_marks_a_pending_registration_ready(self):
        self.cluster_fixture()
        self.restart('hiroute-gateway-0', 'fresh-process')
        self.reject_cas = True
        with self.assertRaisesRegex(HELPER.RegistrationError, 'compare-and-swap'):
            HELPER.cluster_round(self.out, True)
        self.assertEqual(self.writes, [])

    def test_cluster_ready_requires_confirmation_and_fresh_heartbeat(self):
        self.cluster_fixture()
        with patch.object(HELPER, 'REGISTRAR_DIR', self.out), patch.object(HELPER.time, 'monotonic') as clock:
            clock.return_value = 10
            self.assertFalse(HELPER.registrar_ready())
            HELPER.registrar_tick(self.out, False, 30)
            self.assertTrue(HELPER.registrar_ready())
            clock.return_value = 101
            self.assertFalse(HELPER.registrar_ready())
            HELPER.registrar_tick(self.out, True, 30)
            self.assertTrue(HELPER.registrar_ready())
            self.restart('hiroute-gateway-0', 'new-process')
            HELPER.registrar_tick(self.out, True, 30)
            self.assertFalse(HELPER.registrar_ready())
            self.checkpoint = self.projected = self.cm['data'][HELPER.AUTHORITY_KEY].encode()
            HELPER.registrar_tick(self.out, True, 30)
            self.assertTrue(HELPER.registrar_ready())
            self.assertEqual(len(self.writes), 1)
            with patch.object(HELPER, 'cluster_round', side_effect=HELPER.RegistrationError('private sentinel')), \
                    contextlib.redirect_stdout(io.StringIO()) as output:
                HELPER.registrar_tick(self.out, True, 30)
            self.assertFalse(HELPER.registrar_ready())
            self.assertNotIn('private sentinel', output.getvalue())
            self.assertEqual(json.loads(output.getvalue())['wal_authority'], 'blocked')

    def test_cluster_uses_projected_identity_and_rejects_namespace_drift(self):
        self.cluster_fixture()
        sa = self.out / 'serviceaccount'
        sa.mkdir()
        (sa / 'namespace').write_text('other')
        (sa / 'token').write_text('private sentinel')
        scratch = self.out / 'scratch'
        with patch.object(HELPER, 'SERVICE_ACCOUNT', sa), patch.object(HELPER, 'REGISTRAR_DIR', scratch):
            with self.assertRaisesRegex(HELPER.RegistrationError, 'namespace'):
                HELPER.configure_registrar()
            self.assertFalse(scratch.exists())
            (sa / 'namespace').write_text(os.environ['NS'])
            self.assertEqual(HELPER.configure_registrar(), scratch)
            config = HELPER.load_json(Path(os.environ['KUBECONFIG']))
            self.assertEqual(config['users'][0]['user'], {'tokenFile': str(sa / 'token')})
            self.assertEqual(config['clusters'][0]['cluster'], {
                'server': 'https://kubernetes.default.svc', 'certificate-authority': str(sa / 'ca.crt')})
            self.assertEqual(config['current-context'], os.environ['KUBE_CONTEXT'])
            self.assertNotIn('private sentinel', json.dumps(config))
            self.assertEqual(stat.S_IMODE(scratch.stat().st_mode), 0o700)
            (scratch / 'ready').write_text('stale')
            HELPER.configure_registrar()
            self.assertFalse((scratch / 'ready').exists())

    def test_same_pod_restart_retains_old_registrations_and_retry_is_idempotent(self):
        self.restart('hiroute-gateway-0', 'restart-a')
        HELPER.reconcile(self.out, apply=True)
        updated = self.installed()
        self.assertEqual(updated['revision'], 2)
        self.assertEqual(updated['sessions'][0]['process_epoch'], 'restart-a')
        self.assertEqual(updated['registrations']['producers'][:6], self.state['registrations']['producers'])
        self.assertEqual(len(updated['registrations']['producers']), 9)
        HELPER.reconcile(self.out, apply=True)
        self.assertEqual(len(self.writes), 1)

    def test_takeover_requires_exact_proof_and_same_retained_claim(self):
        name = 'hiroute-gateway-0'
        self.restart(name, 'replacement-process')
        self.current[name]['holder']['pod_uid'] = 'replacement-uid'
        with self.assertRaisesRegex(HELPER.RegistrationError, 'takeover proof required'):
            HELPER.reconcile(self.out, apply=True)
        origin = self.state['registrations']['mounts'][0]
        proof = {'schema': 'hiroute.wal-takeover-proof/v1', 'kube_context':'synthetic-only',
                 'statefulset_uid':'controller-uid', 'volume': origin['volume'],
                 'previous_holder': origin['holder'], 'replacement_holder': self.current[name]['holder'],
                 'previous_holder_fenced': True, 'exclusive_attachment_confirmed': True,
                 'evidence_reference': 'synthetic-fence-record'}
        self.current[name]['claim'] = 'other-pvc'
        with self.assertRaisesRegex(HELPER.RegistrationError, 'WAL PVC changed'):
            HELPER.reconcile(self.out, apply=True, proof=proof)
        self.assertEqual(self.writes, [])
        self.current[name]['claim'] = 'pvc-0'
        HELPER.reconcile(self.out, apply=True, proof=proof)
        updated = self.installed()
        self.assertEqual(updated['registrations']['mounts'][0]['holder']['pod_uid'], 'replacement-uid')
        self.assertEqual(updated['registrations']['producers'][:6], self.state['registrations']['producers'])

    def test_conflict_rejects_without_partial_update_and_retry_reads_current_state(self):
        name = 'hiroute-gateway-0'
        self.restart(name, 'original-hiroute-gateway-1')
        with self.assertRaisesRegex(HELPER.RegistrationError, 'conflicts with its original volume'):
            HELPER.reconcile(self.out, apply=True)
        self.restart(name, 'new-process')
        self.reject_cas = True
        with self.assertRaisesRegex(HELPER.RegistrationError, 'compare-and-swap'):
            HELPER.reconcile(self.out, apply=True)
        self.assertEqual(self.installed(), self.state)
        self.reject_cas = False
        HELPER.reconcile(self.out, apply=True)
        self.assertEqual(self.installed()['revision'], 2)

    def test_epoch_change_cannot_relabel_original_bytes(self):
        self.restart('hiroute-gateway-0', 'restart-a')
        future = dict(self.epoch, control_epoch='future')
        with patch.object(HELPER, 'management_epoch', side_effect=[(b'', self.epoch), (b'', future)]):
            with self.assertRaisesRegex(HELPER.RegistrationError, 'control epoch changed'):
                HELPER.reconcile(self.out, apply=True)
        self.assertEqual(self.writes, [])

    def test_container_restart_between_capture_and_cas_refuses_the_staged_update(self):
        name = 'hiroute-gateway-0'
        self.restart(name, 'captured-first')

        def replace_during_registration(args):
            raw = self.kube(args)
            if args[0] == 'exec':
                self.restart(name, 'captured-too-late')
            return raw

        with patch.object(HELPER, 'kube', side_effect=replace_during_registration):
            with self.assertRaisesRegex(HELPER.RegistrationError, 'process or volume changed'):
                HELPER.reconcile(self.out, apply=True)
        self.assertEqual(self.writes, [])

    def test_revocation_is_permanent_and_does_not_remove_original_binding(self):
        from argparse import Namespace
        args = Namespace(claim_uid='pvc-0', producer=None, apply=True)
        HELPER.revoke(self.out, args)
        HELPER.revoke(self.out, args)
        self.restart('hiroute-gateway-0', 'post-revocation')
        HELPER.reconcile(self.out, apply=True)
        updated = self.installed()
        self.assertEqual(len(self.writes), 1)
        self.assertIsNone(updated['sessions'][0]['process_epoch'])
        self.assertEqual(updated['registrations'], self.state['registrations'])

    def test_original_v1_bootstrap_keeps_all_prior_producers(self):
        self.store(self.state['registrations'])
        self.restart('hiroute-gateway-0', 'current-during-upgrade')
        HELPER.reconcile(self.out, initialize=True, apply=True)
        updated = self.installed()
        self.assertEqual(updated['schema'], HELPER.LIVE_SCHEMA)
        self.assertEqual(updated['revision'], 1)
        self.assertEqual(updated['registrations']['producers'][:6], self.state['registrations']['producers'])
        self.assertEqual(len(updated['registrations']['producers']), 9)


def read_current_marker_case(boot_id, ticks, workspace):
    holder = {'namespace': 'hiroute-system', 'service_account': 'hiroute-gateway',
              'pod_name': 'hiroute-gateway-0', 'pod_uid': 'pod'}
    marker = dict(holder, schema_version='hiroute.gateway.tier1-current-producer/v1', pid=1,
                  start_ticks=ticks, boot_id=boot_id, process_epoch='session',
                  workspace_id=workspace, control_epoch='epoch',
                  registration_file='producer-' + 'a' * 64 + '.json')
    proc_stat = b'1 (hiroute gateway) S ' + (b'0 ' * 18) + b'9600'
    with patch.object(HELPER, 'kube', return_value=proc_stat + b'\ncurrent-boot\n' + encode(marker)):
        return HELPER.live_process('hiroute-gateway-0', holder,
            {'workspace_id': 'workspace', 'control_epoch': 'epoch'})


class WalMarkerTests(unittest.TestCase):
    def test_old_gateway_identity_can_be_observed_without_a_producer_pointer(self):
        proc_stat = b'1 (hiroute gateway) S ' + (b'0 ' * 18) + b'9600'
        raw = proc_stat + b'\ncurrent-boot\n'
        with patch.object(HELPER, 'kube', return_value=raw) as kube:
            self.assertEqual(HELPER.gateway_pid1('hiroute-gateway-0'),
                             {'pid': 1, 'start_ticks': 9600, 'boot_id': 'current-boot'})
        self.assertNotIn(HELPER.CURRENT_PRODUCER, kube.call_args.args[0])

    def test_pointer_from_prior_boot_process_or_workspace_is_refused(self):
        self.assertEqual(read_current_marker_case('current-boot', 9600, 'workspace')[0], 'session')
        for boot_id, ticks, workspace in [('prior-boot', 9600, 'workspace'),
            ('current-boot', 9599, 'workspace'), ('current-boot', 9600, 'other-workspace')]:
            with self.subTest(boot_id=boot_id, ticks=ticks, workspace=workspace):
                with self.assertRaises(HELPER.RegistrationError):
                    read_current_marker_case(boot_id, ticks, workspace)


if __name__ == '__main__':
    unittest.main()
