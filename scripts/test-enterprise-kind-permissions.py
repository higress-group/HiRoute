#!/usr/bin/env python3
"""Synthetic permission migration regressions. No cluster or services."""
import copy
import fcntl
import hashlib
import json
import os
from pathlib import Path
import stat
import tempfile
import time
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch

import enterprise_kind_permissions as permissions


GATEWAY = 'hiroute-gateway-0'
PEER = 'hiroute-gateway-1'
CLAIM_UID = '11223344-1122-3344-abcd-112233445566'


def template():
    return {
        'serviceAccountName': 'hiroute-gateway',
        'securityContext': {'runAsUser': 0, 'fsGroup': 0, 'supplementalGroups': [50]},
        'containers': [{
            'name': 'gateway', 'image': 'example.invalid/release:existing',
            'args': ['--role', 'gateway', '--redis-password-file', '/redis/password'],
            'env': [{'name': 'SOME_EXISTING_SETTING', 'value': 'synthetic'}],
            'securityContext': {'runAsUser': 0, 'runAsGroup': 0, 'privileged': True,
                                'capabilities': {'add': ['NET_BIND_SERVICE']}},
            'volumeMounts': [
                {'name': 'wal', 'mountPath': '/var/lib/hiroute/wal'},
                {'name': 'redis', 'mountPath': '/redis', 'readOnly': True},
                {'name': 'content', 'mountPath': '/run/hiroute-content'},
            ],
        }],
        'volumes': [
            {'name': 'redis', 'secret': {'secretName': 'synthetic-redis', 'defaultMode': 0o440}},
            {'name': 'content', 'emptyDir': {'sizeLimit': '512Mi'}},
        ],
    }


class TemplateTests(unittest.TestCase):
    def test_minimal_forward_change_and_exact_template_rollback(self):
        old = template()
        original = permissions.original_permissions(old, 'gateway')
        new = permissions.template_permissions(old, 'gateway', original, False)
        pod, app = new['securityContext'], new['containers'][0]
        self.assertEqual(pod, dict(permissions.POD_SECURITY, supplementalGroups=[50]))
        self.assertEqual(app['securityContext'], {
            'runAsUser': 10001, 'runAsGroup': 10001, 'privileged': False,
            'capabilities': {'drop': ['ALL']}, 'allowPrivilegeEscalation': False,
            'readOnlyRootFilesystem': True,
        })
        self.assertEqual(permissions.retained_template_digest(old, 'gateway'),
                         permissions.retained_template_digest(new, 'gateway'))
        changes = permissions.template_patch(old, new, 'gateway')
        self.assertEqual([change['path'] for change in changes], [
            '/spec/template/spec/securityContext', '/spec/template/spec/volumes/-',
            '/spec/template/spec/containers/0/securityContext',
            '/spec/template/spec/containers/0/volumeMounts/-',
        ])
        self.assertEqual(new['volumes'][:-1], old['volumes'])
        self.assertEqual(new['volumes'][-1], {'name': permissions.TMP, 'emptyDir': {'sizeLimit': '64Mi'}})
        self.assertEqual(new['containers'][0]['volumeMounts'][:-1], old['containers'][0]['volumeMounts'])
        self.assertEqual(permissions.template_permissions(new, 'gateway', original, False), new)
        self.assertEqual(permissions.template_permissions(new, 'gateway', original, True), old)

    def test_existing_tmp_and_images_are_preserved(self):
        old = template()
        old['volumes'].append({'name': 'tmp', 'emptyDir': {'sizeLimit': '8Mi'}})
        old['containers'][0]['volumeMounts'].append({'name': 'tmp', 'mountPath': '/tmp'})
        new = permissions.template_permissions(old, 'gateway',
                                               permissions.original_permissions(old, 'gateway'), False)
        self.assertEqual(new['volumes'], old['volumes'])
        self.assertEqual(new['containers'][0]['volumeMounts'], old['containers'][0]['volumeMounts'])
        self.assertEqual(permissions.launch_digest(old, 'gateway'), permissions.launch_digest(new, 'gateway'))
        new['containers'][0]['args'][-1] = '/different'
        self.assertNotEqual(permissions.launch_digest(old, 'gateway'), permissions.launch_digest(new, 'gateway'))

    def test_refuses_sidecar_nonwhole_tmp_and_security_drift(self):
        old = template()
        original = copy.deepcopy(permissions.original_permissions(old, 'gateway'))
        sidecar = copy.deepcopy(old)
        sidecar['containers'].append({'name': 'sidecar'})
        with self.assertRaisesRegex(permissions.MigrationError, 'one isolated'):
            permissions.template_permissions(sidecar, 'gateway', original, False)
        old['securityContext']['runAsUser'] = 20
        with self.assertRaisesRegex(permissions.MigrationError, 'drifted'):
            permissions.template_permissions(old, 'gateway', original, False)
        old['volumes'].append({'name': 'tmp', 'emptyDir': {}})
        old['containers'][0]['volumeMounts'].append(
            {'name': 'tmp', 'mountPath': '/tmp', 'subPath': 'different-dir'})
        with self.assertRaisesRegex(permissions.MigrationError, 'complete writable'):
            permissions.tmp_mount(old, 'gateway')


class WorkflowTests(unittest.TestCase):
    def setUp(self):
        self.template = template()
        self.volume = {'claim_uid': CLAIM_UID, 'claim': 'wal-' + GATEWAY, 'node': 'kind-worker', 'pv_uid': 'original-pv'}
        self.obj = {'metadata': {'uid': 'original-sts', 'name': 'hiroute-gateway',
                                 'resourceVersion': '7', 'generation': 3},
                    'spec': {'template': {'spec': self.template}},
                    'status': {'observedGeneration': 3, 'updateRevision': 'permissions-revision'}}
        original = permissions.original_permissions(self.template, 'gateway')
        self.cluster = permissions.Cluster.__new__(permissions.Cluster)
        self.cluster.baseline = {'security': {'gateway': original}, 'roots': {GATEWAY: [0, 0, 0o777, 1, 2]}}
        self.cluster.profile = {'context': 'kind-example', 'namespace': 'example', 'takeover_approval_max_seconds': 900}
        self.cluster.window = {}
        self.cluster.save_window = Mock()
        self.cluster.controller = Mock(return_value=self.obj)
        self.cluster.anchored_volume = Mock(return_value=self.volume)
        self.cluster.cutover = Mock()
        self.cluster.cutover.key = 'wal-authority-v2.json'
        self.cluster.cutover.v1 = 'wal-authority.json'
        self.cluster.cutover.v2 = 'wal-authority-v2.json'
        self.cluster.cutover.identity = {'epoch': 'original-epoch'}
        self.scope = {'identity': self.cluster.cutover.identity, 'authority_key': self.cluster.cutover.key,
                      'authority_sha256': hashlib.sha256(b'original authority').hexdigest(), 'sync_sha256': 'sync'}
        self.holder = {'pod_name': GATEWAY, 'pod_uid': 'old-holder'}
        self.fingerprint = ['old-holder', 'old-container', 0]
        self.pid1 = {'pid': 1, 'start_ticks': 10, 'boot_id': 'original-boot'}
        self.bound = {'claim_name': self.volume['claim'], 'claim_uid': CLAIM_UID, 'pv_uid': 'original-pv',
                      'pv_name': 'wal-pv', 'node': self.volume['node']}
        self.management = ['old-management', 'management-container', 0]
        self.before = {'holder': self.holder, 'captured_at': int(time.time()) - 30, 'scope': self.scope,
                       'management_container': self.management, 'bound_volume': self.bound,
                       'process': {'container': self.fingerprint, 'pid1': self.pid1}}
        authority_volume = {'claim_uid': CLAIM_UID}
        self.backlog = {'request_id': 'old-request', 'producer_epoch': 'old-epoch', 'sequence': 4,
                        'confirmed_through': 3}
        wal = self.cluster.cutover
        wal.takeover_scope.return_value = self.scope
        wal.cm = {'data': {wal.key: 'original authority'}}
        wal.management_pod.return_value = ({}, self.management)
        wal.gateway.return_value = (self.holder, self.fingerprint)
        wal.bound_volume.return_value = self.bound
        wal.active_bindings.return_value = ({GATEWAY: {'volume': authority_volume, 'holder': self.holder}},
                                            {('execution_fact', 'old-epoch'): {'volume': authority_volume}}, {}, set())
        self.cluster.retained_before = Mock(return_value=(self.before, 'b' * 64))
        self.cluster.check_history = Mock()
        self.cluster.root_metadata = Mock(return_value=self.cluster.baseline['roots'][GATEWAY])
        self.cluster.receiver = Mock()
        self.cluster.registered_gateway = Mock(return_value={'spec': {'nodeName': self.volume['node']}})
        self.cluster.wal = Mock()
        self.cluster.wal.gateway_pid1.return_value = self.pid1
        self.cluster.wal.process_status.return_value = self.fingerprint
        self.cluster.out = Path('synthetic').resolve()
        self.before_file = self.cluster.out / ('kind-takeover-before-' + 'b' * 64 + '.json')
        self.approval = {'issued_at': int(time.time()) - 2, 'expires_at': int(time.time()) + 300}
        self.cluster.approval = Mock(return_value=(self.approval, {}))
        self.cluster.wal.cas_identity.return_value = [
            {'op': 'test', 'path': '/metadata/uid', 'value': 'original-sts'},
            {'op': 'test', 'path': '/metadata/resourceVersion', 'value': '7'},
        ]
        self.emit = patch.object(permissions, 'emit').start()
        self.addCleanup(patch.stopall)

    def args(self, **changes):
        return SimpleNamespace(**dict({'target': GATEWAY, 'rollback': False, 'apply': None,
                                      'approval_file': Path('approval.json'), 'approval_sha256': 'c' * 64}, **changes))

    def test_stage_is_preview_first_and_combines_gate_with_security(self):
        self.cluster.stage('gateway', False, None)
        self.cluster.wal.apply_patch.assert_not_called()
        result = self.emit.call_args.args[0]
        self.assertFalse(result['applied'])
        self.assertIn({'op': 'add', 'path': '/spec/template/spec/schedulingGates',
                       'value': [{'name': permissions.GATE}]}, result['patch'])
        self.assertEqual(result['patch'][:2], self.cluster.wal.cas_identity.return_value)
        self.cluster.stage('gateway', False, result['review'])
        self.cluster.wal.apply_patch.assert_called_once_with(
            self.cluster.out, 'statefulset', 'hiroute-gateway', result['patch'])
        self.obj['metadata']['generation'] += 1
        with self.assertRaisesRegex(permissions.MigrationError, 'preview digest changed'):
            self.cluster.stage('gateway', False, result['review'])

    def gate_replacement(self):
        desired = permissions.template_permissions(
            self.template, 'gateway', self.cluster.baseline['security']['gateway'], False)
        desired['schedulingGates'] = [{'name': permissions.GATE}]
        self.obj['spec']['template']['spec'] = desired
        pod = {
            'metadata': {'uid': 'replacement-uid', 'resourceVersion': '9', 'name': GATEWAY,
                         'labels': {'controller-revision-hash': 'permissions-revision'},
                         'ownerReferences': [{'kind': 'StatefulSet', 'uid': 'original-sts',
                                              'controller': True}]},
            'spec': copy.deepcopy(desired),
            'status': {'phase': 'Pending'},
        }
        pod['spec']['volumes'].append({'name': 'wal', 'persistentVolumeClaim': {
            'claimName': self.volume['claim'],
        }})
        self.cluster.consumers = Mock(return_value=[pod])
        self.cluster.wal.get.return_value = pod
        return pod

    def record_delete(self):
        subject = self.cluster.gateway_stage(GATEWAY, False)
        subject.update(phase='delete', before_sha256='b' * 64, old_pod_uid=self.holder['pod_uid'])
        entry = {'subject': subject, 'delete_issued_at': self.approval['issued_at'], 'backlog': self.backlog}
        self.cluster.window[GATEWAY] = entry
        return entry

    def test_delete_requires_live_observation_review_and_server_side_uid_cas(self):
        self.gate_replacement()
        self.cluster.cutover.key = self.cluster.cutover.v1
        self.scope['authority_key'] = self.cluster.cutover.v1
        self.cluster.cutover.cm['data'][self.scope['authority_key']] = 'original authority'
        old = {'metadata': {'name': GATEWAY, 'uid': self.holder['pod_uid'], 'resourceVersion': 'old-rv'},
               'spec': self.template}
        self.cluster.wal.get.return_value = old
        self.cluster.approval.return_value = (self.approval, {'historical-backlog': permissions.encode(self.backlog)})
        args = self.args(before_file=self.before_file)
        with patch.object(permissions, 'kubectl') as kube:
            self.cluster.delete_gateway(args)
            kube.assert_not_called()
            self.assertEqual(self.cluster.window, {})
            args.apply = self.emit.call_args.args[0]['review']

            def lose_reply(*_, **__):
                self.assertEqual(self.cluster.window[GATEWAY]['subject']['old_pod_uid'], 'old-holder')
                raise permissions.MigrationError('reply lost')

            kube.side_effect = lose_reply
            with self.assertRaisesRegex(permissions.MigrationError, 'reply lost'):
                self.cluster.delete_gateway(args)
        self.assertEqual(kube.call_args.args[0], ['delete', '--raw', f'/api/v1/namespaces/example/pods/{GATEWAY}', '-f', '-'])
        self.assertEqual(json.loads(kube.call_args.kwargs['input']), {
            'apiVersion': 'v1', 'kind': 'DeleteOptions',
            'preconditions': {'uid': 'old-holder', 'resourceVersion': 'old-rv'},
        })
        pod = self.gate_replacement()
        self.cluster.approval.return_value = self.approval, {}
        ticket = self.cluster.ticket(GATEWAY, False, self.args())
        self.assertEqual(ticket['pending_uid'], pod['metadata']['uid'])

    def test_drained_delete_rechecks_evidence_before_uid_bound_deletion(self):
        self.gate_replacement()
        self.cluster.cutover.key = self.cluster.cutover.v1
        self.scope['authority_key'] = self.cluster.cutover.v1
        self.cluster.cutover.cm['data'][self.scope['authority_key']] = 'original authority'
        old = {'metadata': {'name': GATEWAY, 'uid': self.holder['pod_uid'], 'resourceVersion': 'old-rv'},
               'spec': self.template}
        self.cluster.wal.get.return_value = old
        proof = {'schema': permissions.DRAINED, 'before_sha256': 'b' * 64}
        self.cluster.approval.return_value = (self.approval, {'historical-backlog': permissions.encode(proof)})
        self.cluster.check_drained = Mock(return_value=proof)
        args = self.args(before_file=self.before_file)
        with patch.object(permissions, 'kubectl') as kube:
            self.cluster.delete_gateway(args)
            kube.assert_not_called()
            args.apply = self.emit.call_args.args[0]['review']
            self.cluster.check_drained.reset_mock()
            self.cluster.delete_gateway(args)
            self.assertEqual(self.cluster.check_drained.call_count, 2)
            self.assertEqual(self.cluster.window[GATEWAY]['backlog'], proof)
            self.assertEqual(json.loads(kube.call_args.kwargs['input'])['preconditions'],
                             {'uid': 'old-holder', 'resourceVersion': 'old-rv'})

    def test_delete_refuses_missing_evidence_or_changed_epoch_pv_and_process(self):
        self.gate_replacement()
        self.cluster.cutover.key = self.cluster.cutover.v1
        self.scope['authority_key'] = self.cluster.cutover.key
        self.cluster.wal.get.return_value = {'spec': self.template}
        args = self.args(before_file=self.before_file)
        with patch.object(permissions, 'kubectl') as kube:
            self.cluster.approval.return_value = None, {}
            self.cluster.delete_gateway(args)
            self.assertFalse(self.cluster.window)
            args.apply = 'd' * 64
            with self.assertRaisesRegex(permissions.MigrationError, 'trusted pre-deletion approval'):
                self.cluster.delete_gateway(args)
            for field, changed in (
                ('scope', dict(self.scope, identity={'epoch': 'foreign'})),
                ('bound_volume', dict(self.bound, pv_uid='different-pv')),
                ('process', dict(self.before['process'], pid1={'start_ticks': 11})),
                ('management_container', ['other-management', 'other-container', 0]),
            ):
                with self.subTest(field=field):
                    self.cluster.retained_before.return_value = (dict(self.before, **{field: changed}), 'b' * 64)
                    with self.assertRaisesRegex(permissions.MigrationError, 'different control epoch' if field == 'scope' else 'observation|process|Management changed'):
                        self.cluster.delete_gateway(args)
            kube.assert_not_called()

    def test_release_requires_exact_gated_pod_original_claim_and_peer(self):
        pod = self.gate_replacement()
        args = self.args()
        with self.assertRaisesRegex(permissions.MigrationError, 'pre-deletion gate'):
            self.cluster.ticket(GATEWAY, False, args)
        self.record_delete()
        self.cluster.registered_gateway.reset_mock()
        ticket = self.cluster.ticket(GATEWAY, False, args)
        self.assertEqual(ticket['previous_holder_uid'], 'old-holder')
        self.assertEqual(ticket['pending_uid'], 'replacement-uid')
        self.assertEqual(ticket['root_identity'], [1, 2])
        self.cluster.registered_gateway.assert_called_once_with('hiroute-gateway-1')
        receipt = {'ticket': ticket, 'entries': 4, 'verified': 'a' * 64}
        self.cluster.release(GATEWAY, receipt, args)
        self.cluster.wal.apply_patch.assert_not_called()
        plan = self.emit.call_args.args[0]
        self.assertEqual(plan['patch'][-1], {'op': 'remove', 'path': '/spec/schedulingGates/0'})
        args.apply = plan['review']
        self.cluster.release(GATEWAY, receipt, args)
        self.cluster.wal.apply_patch.assert_called_once()
        with self.assertRaisesRegex(permissions.MigrationError, 'preview digest changed'):
            self.cluster.release(GATEWAY, dict(receipt, verified='b' * 64), args)
        for mutation in ('bound', 'changed-pvc', 'different-uid', 'wrong-revision'):
            with self.subTest(mutation=mutation):
                bad_pod = copy.deepcopy(pod)
                if mutation == 'bound':
                    bad_pod['spec']['nodeName'] = 'kind-worker'
                elif mutation == 'changed-pvc':
                    bad_pod['spec']['volumes'][-1]['persistentVolumeClaim']['claimName'] = 'foreign'
                elif mutation == 'different-uid':
                    bad_pod['metadata']['uid'] = 'different'
                else:
                    bad_pod['metadata']['labels']['controller-revision-hash'] = 'different'
                self.cluster.consumers.return_value = [bad_pod]
                with self.assertRaises(permissions.MigrationError):
                    self.cluster.release(GATEWAY, receipt, args)
        self.cluster.wal.apply_patch.assert_called_once()
        self.assertEqual(self.cluster.window[GATEWAY]['released_uid'], pod['metadata']['uid'])

    def test_stop_ticket_rejects_pv_and_controller_generation_drift(self):
        self.gate_replacement()
        self.record_delete()
        self.cluster.anchored_volume.return_value = dict(self.volume, pv_uid='foreign-pv')
        with self.assertRaisesRegex(permissions.MigrationError, 'generation or volume changed'):
            self.cluster.ticket(GATEWAY, False, self.args())
        self.cluster.anchored_volume.return_value = self.volume
        self.obj['metadata']['generation'] = self.obj['status']['observedGeneration'] = 4
        with self.assertRaisesRegex(permissions.MigrationError, 'generation or volume changed'):
            self.cluster.ticket(GATEWAY, False, self.args())
        self.cluster.approval.assert_not_called()

    def test_gateway_finish_removes_only_template_gate_after_both_checks(self):
        self.gate_replacement()
        self.cluster.verify = Mock()
        with self.assertRaisesRegex(permissions.MigrationError, 'handover evidence'):
            self.cluster.finish(False, None)
        self.cluster.verify.reset_mock()
        self.cluster.completed_gateway = Mock()
        self.cluster.window = {name: {'complete': {}} for name in permissions.PODS}
        self.cluster.finish(False, None)
        self.assertEqual([c.args for c in self.cluster.verify.call_args_list],
                         [(name, False) for name in permissions.PODS])
        self.assertEqual(self.emit.call_args.args[0]['patch'][-1], {
            'op': 'remove', 'path': '/spec/template/spec/schedulingGates',
        })
        self.assertEqual([c.args for c in self.cluster.completed_gateway.call_args_list], [(GATEWAY,), (PEER,)])

    def test_static_gateway_uses_the_same_gated_replacement_before_v2_activation(self):
        self.gate_replacement()
        self.record_delete()
        self.cluster.cutover.key = self.cluster.cutover.v1
        self.scope['authority_key'] = self.cluster.cutover.v1
        args = self.args()
        ticket = self.cluster.ticket(GATEWAY, False, args)
        self.assertEqual(ticket['previous_holder_uid'], 'old-holder')
        self.assertEqual(ticket['scope']['authority_key'], self.cluster.cutover.v1)
        self.cluster.receiver.assert_called_once_with(allow_static=True)
        self.cluster.cutover.key = self.cluster.cutover.v2
        with self.assertRaisesRegex(permissions.MigrationError, 'control epoch changed'):
            self.cluster.release(GATEWAY, {'ticket': ticket, 'entries': 4, 'verified': 'a' * 64}, args)

    def test_register_reuses_bound_wal_proof_for_both_modes_and_resumes_published_holder(self):
        pod = self.gate_replacement()
        entry = self.record_delete()
        entry['released_uid'] = pod['metadata']['uid']
        self.cluster.replacement = Mock()
        holder = dict(self.holder, pod_uid=entry['released_uid'])
        observed = holder, [entry['released_uid'], 'new-container', 0], ('new-process', 'file', self.pid1), []
        cutover = self.cluster.cutover
        cutover.gateway.return_value = observed
        proof = dict(before_file=self.before_file, takeover_file=Path('wal-approval.json'), takeover_sha256='f' * 64)
        for mode in (cutover.v1, cutover.v2):
            with self.subTest(mode=mode):
                cutover.key = self.scope['authority_key'] = mode
                cutover.register_static.reset_mock()
                cutover.reconcile_live.reset_mock()
                args = self.args(**proof)
                self.cluster.register(args)
                args.apply = self.emit.call_args.args[0]['review']
                self.cluster.register(args)
                cutover.review_takeover.return_value.assert_called_with({'claim_uid': CLAIM_UID}, self.holder, *observed)
                if mode == cutover.v1:
                    self.assertTrue(cutover.register_static.call_args.args[0].apply)
                    self.assertEqual(cutover.register_static.call_args.args[0].pod, GATEWAY)
                    self.assertEqual(cutover.register_static.call_args.args[0].takeover_sha256, 'f' * 64)
                    cutover.reconcile_live.assert_not_called()
                else:
                    cutover.reconcile_live.assert_called_with(apply=True, authorize=cutover.review_takeover.return_value)
                    cutover.register_static.assert_not_called()
        cutover.active_bindings.return_value[0][GATEWAY]['holder'] = holder
        with self.assertRaisesRegex(permissions.MigrationError, 'already published'):
            self.cluster.register(self.args(**proof))
        self.cluster.register(self.args(before_file=None, takeover_file=None, takeover_sha256=None))
        cutover.reconcile_live.assert_called_with(apply=False, authorize=None)

    def test_completion_requires_reloaded_receiver_live_acks_and_trusted_tier2(self):
        pod = self.gate_replacement()
        entry = self.record_delete()
        entry['released_uid'] = pod['metadata']['uid']
        self.cluster.replacement = Mock(return_value=pod)
        self.cluster.probe = Mock()
        self.cluster.ack = Mock()
        cutover = self.cluster.cutover
        cutover.sync = {'tier2': {'managed_capture': True}}
        revision = 4
        cutover.receiver.return_value = ({}, self.management, revision)
        pid = [entry['released_uid'], 'new-container', 0]
        holder = dict(self.holder, pod_uid=pid[0])
        observed = holder, pid, ('new-epoch', 'file', self.pid1), []
        cutover.current_gateway.return_value = observed
        args = self.args(request_id='new-request', receipt_id='new-receipt', historical_receipt_id='old-receipt')
        with self.assertRaisesRegex(permissions.MigrationError, 'receiver and Tier 2 holder reload'):
            self.cluster.complete(args)
        self.cluster.ack.assert_not_called()
        with self.assertRaisesRegex(permissions.MigrationError, 'previous ordinal'):
            self.cluster.check_peer(PEER)
        cutover.receiver.return_value = ({}, ['new-management', 'new-container', 0], revision)
        current = {'pod_uid': pid[0], 'process_epoch': 'new-epoch', 'claim_uid': CLAIM_UID, 'revision': revision,
                   'request_id': 'new-request', 'receipt_id': 'new-receipt', 'producer_epoch': 'new-epoch',
                   'max_sequence': 2, 'historical': False}
        historical = dict(current, request_id='old-request', receipt_id='old-receipt', producer_epoch='old-epoch',
                          historical=True, max_sequence=self.backlog['sequence'])
        self.cluster.ack.side_effect = [current, dict(historical, max_sequence=3)]
        with self.assertRaisesRegex(permissions.MigrationError, 'pre-deletion backlog'):
            self.cluster.complete(args)
        self.assertNotIn('complete', entry)
        self.cluster.ack.side_effect = [current, historical]
        self.cluster.approval.return_value = None, {}
        self.cluster.complete(args)
        self.assertNotIn('complete', entry)
        subject = self.cluster.approval.call_args.args[2]
        self.assertEqual(subject['tier2'], 'managed')
        self.assertEqual(subject['historical_ack']['request_id'], 'old-request')
        self.assertEqual(subject['current_ack']['receipt_id'], 'new-receipt')
        self.cluster.ack.side_effect = [current, historical]
        self.cluster.approval.return_value = self.approval, {}
        self.cluster.complete(args)
        self.assertIn('complete', entry)
        warning = permissions.MigrationError('operator approval is expired')
        with patch.object(permissions, 'operator_approval', side_effect=warning):
            with self.assertRaisesRegex(permissions.MigrationError, 'expired'):
                self.cluster.check_peer(PEER)
        cutover.current_gateway.return_value = holder, [pid[0], 'restarted', 1], observed[2], observed[3]
        with self.assertRaisesRegex(permissions.MigrationError, 'completed Gateway process changed'):
            self.cluster.check_peer(PEER)

    def test_drained_completion_still_requires_new_request_and_receiver_reload(self):
        pod = self.gate_replacement()
        entry = self.record_delete()
        entry['backlog'] = {'schema': permissions.DRAINED, 'before_sha256': 'b' * 64}
        entry['released_uid'] = pod['metadata']['uid']
        self.cluster.replacement = Mock(return_value=pod)
        self.cluster.probe = Mock()
        self.cluster.check_drained = Mock()
        cutover = self.cluster.cutover
        cutover.sync = {'tier2': {'managed_capture': True}}
        pid = [entry['released_uid'], 'new-container', 0]
        observed = (dict(self.holder, pod_uid=pid[0]), pid, ('new-epoch', 'file', self.pid1), [])
        cutover.current_gateway.return_value = observed
        cutover.receiver.return_value = ({}, ['new-management', 'new-container', 0], 4)
        args = self.args(request_id='new-request', receipt_id='new-receipt', historical_receipt_id=None)
        current = {'pod_uid': pid[0], 'process_epoch': 'new-epoch', 'claim_uid': CLAIM_UID, 'revision': 4,
                   'request_id': 'new-request', 'receipt_id': 'new-receipt', 'producer_epoch': 'new-epoch',
                   'max_sequence': 2, 'historical': False}
        self.cluster.ack = Mock(return_value=current)
        self.cluster.complete(args)
        self.cluster.ack.assert_called_once_with(GATEWAY, 'new-request', 'new-receipt', False)
        self.cluster.check_drained.assert_called_with(GATEWAY, entry['backlog'], self.before,
                                                     'b' * 64, deleting=False)
        subject = entry['complete']['subject']
        self.assertIsNone(subject['historical_ack'])
        self.assertEqual(subject['drained_evidence_sha256'], permissions.digest(entry['backlog']))
        args.historical_receipt_id = 'invented-receipt'
        with self.assertRaisesRegex(permissions.MigrationError, 'no historical request'):
            self.cluster.complete(args)

    def test_pending_rollback_preserves_old_evidence_across_two_cas_operations(self):
        pending = self.gate_replacement()
        entry = self.record_delete()
        entry['released_uid'] = pending['metadata']['uid']
        args = self.args()
        with self.assertRaisesRegex(permissions.MigrationError, 'never released'):
            self.cluster.rollback_pending(args)
        del entry['released_uid']
        self.cluster.rollback_pending(args)
        args.apply = self.emit.call_args.args[0]['review']
        self.cluster.rollback_pending(args)
        self.cluster.wal.apply_patch.assert_called_once()
        self.assertEqual(entry['pending_rollback']['uid'], pending['metadata']['uid'])
        original = self.cluster.baseline['security']['gateway']
        self.obj['spec']['template']['spec'] = permissions.template_permissions(
            self.obj['spec']['template']['spec'], 'gateway', original, True)
        self.obj['metadata']['generation'] = self.obj['status']['observedGeneration'] = 4
        self.obj['status']['updateRevision'] = 'rollback-revision'
        args.apply = None
        self.cluster.rollback_pending(args)
        args.apply = self.emit.call_args.args[0]['review']
        with patch.object(permissions, 'kubectl') as kube:
            self.cluster.rollback_pending(args)
        self.assertEqual(json.loads(kube.call_args.kwargs['input'])['preconditions']['uid'], 'replacement-uid')
        replacement = copy.deepcopy(pending)
        replacement['metadata']['uid'] = 'rollback-uid'
        replacement['metadata']['labels']['controller-revision-hash'] = 'rollback-revision'
        replacement['spec'] = permissions.template_permissions(pending['spec'], 'gateway', original, True)
        self.cluster.consumers.return_value = [replacement]
        self.cluster.rollback_pending(self.args())
        entry = self.cluster.window[GATEWAY]
        self.assertEqual(entry['subject']['before_sha256'], 'b' * 64)
        self.assertEqual(entry['subject']['generation'], 4)
        self.assertTrue(entry['subject']['rollback'])
        self.assertEqual(self.cluster.ticket(GATEWAY, True, self.args())['pending_uid'], 'rollback-uid')

    def test_management_release_atomically_resumes_with_new_permissions(self):
        old = template()
        old['containers'][0]['name'] = 'management'
        controller = {'metadata': {'uid': 'management-uid', 'name': 'hiroute-management',
                                   'resourceVersion': '42', 'generation': 4},
                      'spec': {'replicas': 0, 'template': {'spec': old}}}
        self.cluster.controller.return_value = controller
        self.cluster.baseline['security']['management'] = permissions.original_permissions(old, 'management')
        ticket = {'target': 'management', 'generation': 4, 'rollback': False, 'expires_at': self.approval['expires_at']}
        self.cluster.ticket = Mock(return_value=ticket)
        receipt = {'ticket': ticket, 'entries': 10, 'verified': 'a' * 64}
        args = self.args()
        self.cluster.release('management', receipt, args)
        plan = self.emit.call_args.args[0]
        self.assertEqual(plan['patch'][-1], {'op': 'replace', 'path': '/spec/replicas', 'value': 1})
        self.assertIn('/spec/template/spec/securityContext', [op['path'] for op in plan['patch']])
        self.cluster.wal.apply_patch.assert_not_called()
        args.apply = plan['review']
        self.cluster.release('management', receipt, args)
        self.cluster.wal.apply_patch.assert_called_once()
        controller['spec']['replicas'] = 1
        with self.assertRaisesRegex(permissions.MigrationError, 'changed during release'):
            self.cluster.release('management', receipt, args)


class DrainedProofTests(unittest.TestCase):
    def setUp(self):
        self.cluster = permissions.Cluster.__new__(permissions.Cluster)
        self.wal = permissions.load_wal()
        self.cluster.wal = self.wal
        self.cluster.cutover = Mock()
        self.cluster.cutover.epoch = {'workspace_id': 'workspace', 'control_epoch': 'epoch'}
        self.volume = {'claim_uid': CLAIM_UID, 'workspace_id': 'workspace', 'control_epoch': 'epoch'}
        self.producers = [dict(stream=stream, producer_epoch='old-' + stream,
                               producer_id='gateway', stream_id='stream-' + stream)
                          for stream in permissions.STREAM_NUMBERS]
        self.bindings = {self.wal.producer_key(p): {'producer': p, 'volume': self.volume}
                         for p in self.producers}
        self.cluster.cutover.active_bindings.return_value = (
            {GATEWAY: {'volume': self.volume}}, self.bindings, {}, set())
        self.before = {'scope': {'authority_sha256': hashlib.sha256(b'authority').hexdigest()},
                       'holder': {'pod_name': GATEWAY, 'pod_uid': 'old-holder'},
                       'bound_volume': {'claim_uid': CLAIM_UID, 'pv_uid': 'original-pv'},
                       'process': {'pid1': {'pid': 1, 'start_ticks': 10}}}
        registration = {'schema_version': 'hiroute.gateway.tier1-producers/v1', 'possible_tail_gap': True,
                        'identities': [dict(channel=p['stream'], **{k: p[k] for k in (
                            'producer_epoch', 'producer_id', 'stream_id')}) for p in self.producers]}
        raw = permissions.encode(registration)
        self.files = {'writer.lock': b'', 'producer-' + hashlib.sha256(raw).hexdigest() + '.json': raw}
        rows = []
        for index, producer in enumerate(self.producers):
            number = permissions.STREAM_NUMBERS[producer['stream']]
            identity = ['workspace', 'epoch', producer['producer_epoch'], number]
            final = index + 1
            prefix = {'schema_version': 'hiroute.gateway.tier1-confirmed-prefix/v1',
                      'workspace': identity[0], 'control_epoch': identity[1],
                      'producer_epoch': identity[2], 'stream': number, 'through': final}
            checksum = [prefix['schema_version'], *identity, final]
            prefix['sha256'] = hashlib.sha256(json.dumps(checksum, separators=(',', ':')).encode()).hexdigest()
            raw = permissions.encode(prefix)
            filename = 'confirmed-prefix-' + hashlib.sha256(
                json.dumps(identity, separators=(',', ':')).encode()).hexdigest() + '.json'
            self.files[filename] = raw
            rows.append(dict(producer=producer, last_sequence=final, confirmed_through=final,
                             receiver_through=final, prefix_sha256=hashlib.sha256(raw).hexdigest()))
        self.proof = dict(schema=permissions.DRAINED, before_sha256='a' * 64, **self.before,
                          admission_closed=True, writers_flushed=True, receiver_drained=True,
                          inventory_sha256=permissions.digest(sorted(self.files)), streams=rows)
        self.patch = patch.object(self.wal, 'kube', side_effect=self.read)
        self.patch.start()
        self.addCleanup(self.patch.stop)

    def read(self, args):
        if args[5] == 'sh':
            return ''.join(self.wal.WAL_DIRECTORY + '/' + f + '\n' for f in sorted(self.files)).encode()
        return self.files[Path(args[-1]).name]

    def check(self, proof=None, *, deleting=True):
        return self.cluster.check_drained(GATEWAY, proof or self.proof, self.before, 'a' * 64,
                                          deleting=deleting)

    def test_proves_all_original_streams_against_inventory_and_durable_prefixes(self):
        self.assertEqual(self.check(), self.proof)
        self.cluster.cutover.key = self.cluster.cutover.v2 = 'wal-authority-v2.json'
        self.cluster.cutover.v1 = 'wal-authority.json'
        self.cluster.history_path = Mock(return_value=Path('retained'))
        # The replacement adds a new producer, but old stream proof is checked
        # against the retained pre-deletion authority rather than the new set.
        self.bindings[('execution_fact', 'new')] = {'producer': {'producer_epoch': 'new'}, 'volume': self.volume}
        original = {self.wal.producer_key(p): {'producer': p, 'volume': self.volume} for p in self.producers}
        with patch.object(self.wal, 'private_input', return_value=b'authority'), \
                patch.object(self.wal, 'live_snapshot', return_value=(None, None, original, None, set())):
            self.assertEqual(self.check(deleting=False), self.proof)

    def test_refuses_missing_or_changed_scope_streams_and_unconfirmed_tail(self):
        mutations = [dict(self.proof, before_sha256='b' * 64),
                     dict(self.proof, writers_flushed=False), dict(self.proof, receiver_drained=False),
                     dict(self.proof, streams=self.proof['streams'][:-1]),
                     dict(self.proof, streams=self.proof['streams'] + self.proof['streams'][:1]),
                     dict(self.proof, inventory_sha256='f' * 64)]
        for field in ['last_sequence', 'confirmed_through', 'receiver_through']:
            item = copy.deepcopy(self.proof)
            item['streams'][0][field] += 1
            mutations.append(item)
        for item in mutations:
            with self.subTest(item=item), self.assertRaises(permissions.MigrationError):
                self.check(item)
        del self.files[next(n for n in self.files if n.startswith('confirmed-prefix-'))]
        with self.assertRaises(KeyError):
            self.check()

    def test_refuses_segments_partial_writes_unknown_files_and_io_errors(self):
        for name in ['segment-' + '0' * 20 + '-' + 'a' * 64 + '.wal',
                     '.hiroute-write-' + 'a' * 32 + '.tmp', 'unknown.json']:
            self.files[name] = b''
            self.proof['inventory_sha256'] = permissions.digest(sorted(self.files))
            with self.subTest(name=name), self.assertRaisesRegex(permissions.MigrationError, 'pending segments'):
                self.check()
            del self.files[name]
        self.proof['inventory_sha256'] = permissions.digest(sorted(self.files))
        with patch.object(self.wal, 'kube', side_effect=OSError('unreadable')):
            with self.assertRaises(OSError):
                self.check()

    def test_zero_is_explicit_and_cannot_hide_an_existing_confirmed_prefix(self):
        row = self.proof['streams'][0]
        raw = next(self.files[n] for n in self.files if n.startswith('confirmed-prefix-')
                   and json.loads(self.files[n])['producer_epoch'] == row['producer']['producer_epoch'])
        name = next(n for n, value in self.files.items() if value == raw)
        row.update(last_sequence=0, confirmed_through=0, receiver_through=0, prefix_sha256=None)
        with self.assertRaisesRegex(permissions.MigrationError, 'zero-sequence'):
            self.check()
        del self.files[name]
        self.proof['inventory_sha256'] = permissions.digest(sorted(self.files))
        self.assertEqual(self.check(), self.proof)


class ApprovalTests(unittest.TestCase):
    def test_operator_sourced_hash_binds_exact_subject_records_and_expiry(self):
        wal = permissions.load_wal()
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            subject = {'phase': 'delete', 'old_pod_uid': 'original-uid'}
            records = {}
            for name in permissions.RECORDS['delete']:
                path = root / (name + '.record')
                raw = ('synthetic test record for ' + name).encode()
                path.write_bytes(raw)
                path.chmod(0o600)
                records[name] = hashlib.sha256(raw).hexdigest()
            now = int(time.time())
            approval = {'schema': permissions.APPROVAL, 'subject': subject, 'records': records,
                        'issued_at': now - 1, 'expires_at': now + 300}
            path = root / 'trusted-approval.json'

            def write_approval(value):
                raw = permissions.encode(value)
                path.write_bytes(raw)
                path.chmod(0o600)
                return hashlib.sha256(raw).hexdigest()

            approval_sha = write_approval(approval)

            def check(sha, expected=subject):
                return permissions.operator_approval(wal, 'delete', expected, path, sha, now - 30, 900)

            self.assertEqual(check(approval_sha)[0], approval)
            with self.assertRaisesRegex(permissions.MigrationError, 'trusted SHA-256'):
                check('0' * 64)
            with self.assertRaisesRegex(permissions.MigrationError, 'observed phase and subject'):
                check(approval_sha, dict(subject, old_pod_uid='different-uid'))
            with self.assertRaisesRegex(permissions.MigrationError, 'expired'):
                check(write_approval(dict(approval, expires_at=now - 1)))
            approval_sha = write_approval(approval)
            record = root / 'receiver-and-writer-drain.record'
            record.write_bytes(b'changed source bytes')
            with self.assertRaisesRegex(permissions.MigrationError, 'empty or changed'):
                check(approval_sha)
            record.unlink()
            with self.assertRaises(FileNotFoundError):
                check(approval_sha)


class StorageTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.real_fstat = os.fstat
        self.uid = self.gid = 0
        self.owner = {}
        self.ticket = {'target': GATEWAY, 'volume': {'backend': 'hostPath'}, 'rollback': False,
                       'root_original': [0, 0, 0o777], 'original_fs_group': None}
        (self.root / 'records').mkdir(mode=0o700)
        self.raw = b'fixture WAL contents'
        self.file = self.root / 'records' / ('segment-' + '0' * 20 + '-' + 'a' * 64 + '.wal')
        self.file.write_bytes(self.raw)
        self.file.chmod(0o640)
        self.writer = self.file.parent / 'writer.lock'
        self.writer.touch(mode=0o600)
        self.producer = self.file.parent / ('producer-' + 'a' * 64 + '.json')
        self.producer.touch(mode=0o600)
        (self.root / 'current-producer.json').touch(mode=0o600)

    def fstat(self, fd):
        info = self.real_fstat(fd)
        uid, gid = self.owner.get(info.st_ino, (self.uid, self.gid))
        return SimpleNamespace(st_dev=info.st_dev, st_ino=info.st_ino, st_mode=info.st_mode,
                               st_nlink=info.st_nlink, st_uid=uid, st_gid=gid,
                               st_size=info.st_size, st_mtime_ns=info.st_mtime_ns)

    def chown(self, fd, uid, gid):
        self.owner[self.real_fstat(fd).st_ino] = (uid, gid)

    def test_node_storage_refuses_expired_ticket_or_live_writer_lock(self):
        claim = 'wal-' + GATEWAY
        path = self.root.resolve() / ('pvc-' + CLAIM_UID)
        path.mkdir()
        records = path / 'records'
        records.mkdir()
        writer = records / 'writer.lock'
        writer.touch()
        root = path.stat()
        ticket = {'schema': 2, 'phase': 'storage', 'target': GATEWAY, 'namespace': 'example', 'rollback': False,
                  'volume': {'claim': claim, 'claim_uid': CLAIM_UID, 'backend': 'hostPath', 'node': 'kind-worker',
                             'path': str(path)}, 'root_identity': [root.st_dev, root.st_ino],
                  'approval_sha256': 'd' * 64, 'expires_at': int(time.time()) - 1}
        args = SimpleNamespace(ticket=Path('fixture-ticket'), apply=None)
        with patch.object(permissions.sys, 'platform', 'linux'), patch.object(os, 'geteuid', return_value=0), \
                patch.object(permissions.socket, 'gethostname', return_value='kind-worker'), \
                patch.object(permissions, 'private_json', return_value=ticket), \
                patch.object(permissions, 'nested_mounts', return_value=False):
            with self.assertRaisesRegex(permissions.MigrationError, 'ticket expired'):
                permissions.storage(args)
            ticket['expires_at'] += 300
            with writer.open('rb') as owned:
                fcntl.flock(owned.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
                with self.assertRaisesRegex(permissions.MigrationError, 'old WAL writer still owns'):
                    permissions.storage(args)

    def test_inode_preserving_private_forward_and_rollback_without_content_changes(self):
        with permissions.opened(None, self.root, directory=True) as fd, \
                patch.object(os, 'fstat', side_effect=self.fstat), \
                patch.object(os, 'listxattr', return_value=[], create=True), \
                patch.object(os, 'fchown', side_effect=self.chown):
            tool = permissions.Storage(self.ticket, fd)
            first = tool.inventory()
            self.assertEqual(len(first), 6)
            tool.migrate(first)
            applied = tool.inventory()
            self.assertTrue(all(before[3:6] == after for _, before, after in applied))
            self.assertEqual(first[-1][1][:3], applied[-1][1][:3])
            self.assertEqual(stat.S_IMODE(self.file.stat().st_mode), 0o600)
            self.assertEqual(self.file.read_bytes(), self.raw)
            reverse = permissions.Storage(dict(self.ticket, rollback=True), fd)
            reverse.migrate(reverse.inventory())
            self.assertTrue(all(before[3:6] == after for _, before, after in reverse.inventory()))
            self.assertEqual(self.file.read_bytes(), self.raw)
            self.assertEqual(stat.S_IMODE(self.file.stat().st_mode), 0o600)

    def test_local_root_satisfies_on_root_mismatch_without_opening_children(self):
        self.ticket['volume']['backend'] = 'local'
        with permissions.opened(None, self.root, directory=True) as fd, \
                patch.object(os, 'fstat', side_effect=self.fstat), \
                patch.object(os, 'listxattr', return_value=[], create=True):
            plan = permissions.Storage(self.ticket, fd).inventory()
        self.assertEqual(plan[0][2], [10001, 10001, 0o2770])
        self.assertEqual(next(after for parts, _, after in plan if parts == ('records',)),
                         [10001, 10001, 0o700])

    def test_links_unknown_entries_and_mixed_foreign_owner_refuse_before_writes(self):
        with permissions.opened(None, self.root, directory=True) as fd, \
                patch.object(os, 'fstat', side_effect=self.fstat), \
                patch.object(os, 'listxattr', return_value=[], create=True), \
                patch.object(os, 'fchown') as chown:
            tool = permissions.Storage(self.ticket, fd)
            link = self.root / 'records' / ('confirmed-prefix-' + 'a' * 64 + '.json')
            link.symlink_to(self.file)
            with self.assertRaisesRegex(permissions.MigrationError, 'symlink'):
                tool.inventory()
            link.unlink()
            os.link(self.file, link)
            with self.assertRaisesRegex(permissions.MigrationError, 'hard link'):
                tool.inventory()
            link.unlink()
            outside = self.root / 'not-part-of-hiroute'
            outside.mkdir()
            with self.assertRaisesRegex(permissions.MigrationError, 'unexpected entry at the PVC root'):
                tool.inventory()
            outside.rmdir()
            self.owner[self.file.stat().st_ino] = (12345, 0)
            with self.assertRaisesRegex(permissions.MigrationError, 'unexpected owner'):
                tool.inventory()
            chown.assert_not_called()

    def test_stale_inventory_cannot_modify_a_replaced_inode(self):
        with permissions.opened(None, self.root, directory=True) as fd, \
                patch.object(os, 'fstat', side_effect=self.fstat), \
                patch.object(os, 'listxattr', return_value=[], create=True), \
                patch.object(os, 'fchown') as chown:
            tool = permissions.Storage(self.ticket, fd)
            plan = tool.inventory()
            self.writer.rename(self.writer.with_suffix('.old'))
            self.writer.touch(mode=0o600)
            with self.assertRaisesRegex(permissions.MigrationError, 'inode changed'):
                tool.migrate(plan)
            chown.assert_not_called()

    def test_interrupted_transfer_can_resume_using_mixed_owners(self):
        self.owner[self.file.stat().st_ino] = (10001, 10001)
        with permissions.opened(None, self.root, directory=True) as fd, \
                patch.object(os, 'fstat', side_effect=self.fstat), \
                patch.object(os, 'listxattr', return_value=[], create=True), \
                patch.object(os, 'fchown', side_effect=self.chown):
            tool = permissions.Storage(self.ticket, fd)
            tool.migrate(tool.inventory())
            self.assertTrue(all(before[3:6] == after for _, before, after in tool.inventory()))

    def test_management_requires_retained_checkpoint(self):
        (self.root / 'current-producer.json').unlink()
        self.file.unlink()
        self.writer.unlink()
        self.producer.unlink()
        (self.root / 'records').rmdir()
        for name in permissions.STATE_DIRS:
            (self.root / name).mkdir(mode=0o700)
        self.ticket['target'] = 'management'
        with permissions.opened(None, self.root, directory=True) as fd, \
                patch.object(os, 'fstat', side_effect=self.fstat), \
                patch.object(os, 'listxattr', return_value=[], create=True):
            tool = permissions.Storage(self.ticket, fd)
            with self.assertRaisesRegex(permissions.MigrationError, 'checkpoint is missing'):
                tool.inventory()
            checkpoint = self.root / 'runtime' / 'wal-authority-checkpoint.json'
            checkpoint.write_bytes(b'fixture accepted checkpoint')
            self.assertEqual(len(tool.inventory()), 6)
            self.assertEqual(checkpoint.read_bytes(), b'fixture accepted checkpoint')

    def test_preserves_both_wal_staging_name_formats(self):
        for length in (32, 64):
            (self.file.parent / ('.hiroute-write-' + 'b' * length + '.tmp')).touch(mode=0o600)
        with permissions.opened(None, self.root, directory=True) as fd, \
                patch.object(os, 'fstat', side_effect=self.fstat), \
                patch.object(os, 'listxattr', return_value=[], create=True):
            self.assertEqual(len(permissions.Storage(self.ticket, fd).inventory()), 8)


if __name__ == '__main__':
    unittest.main()
