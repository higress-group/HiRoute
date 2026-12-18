#!/usr/bin/env python3
"""Offline state-machine and exact-input checks for the local-kind rollout."""
import base64
import contextlib
import copy
import hashlib
import io
import json
from pathlib import Path
import subprocess
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch

import enterprise_kind_rollout as rollout


MGMT = rollout.MANAGEMENT
AUTH = rollout.AUTHORITY
TEMPLATE = rollout.TEMPLATE
GW0, GW1 = rollout.PODS
TARGET = '1' * 40


def image(role, revision, char):
    return dict(image=f'hiroute/{role}:{revision}', id=f'sha256:{char * 64}',
                commit=revision, arch='arm64', binary_sha256=char * 64)


OLD = {'management': image('management', rollout.SOURCE, 'a'),
       'gateway': image('gateway', rollout.SOURCE, 'b')}
NEW = {'management': image('management', TARGET, 'c'), 'gateway': image('gateway', TARGET, 'd')}


def resource(key, tag):
    kind, name = rollout.RESOURCES[key]
    role = rollout.role_for(key)
    pod = dict(containers=[dict(name=role, image=tag, imagePullPolicy='Never',
                                args=['--installed-args'], securityContext={'runAsUser': 0})])
    spec = pod if kind == 'pod' else {'template': {'metadata': {'annotations': {'keep': 'keep'}}, 'spec': pod}}
    return dict(metadata=dict(uid=name, name=name, resourceVersion='12'), spec=spec)


def binding(stream, epoch):
    return dict(stream=stream, producer_epoch=epoch, producer_id='producer', stream_id='stream-' + stream)


def runtime(key, name='original', files=()):
    return dict(process=[key, name, 0], binary='a' * 64, launch=['b' * 64] * 3, files=list(files))


class Scene:
    def __init__(self):
        self.resources = {key: resource(key, OLD[rollout.role_for(key)]['image'])
                          for key in (MGMT, TEMPLATE, GW0, GW1)}
        self.anchors = {'scope': 'test', 'claims': {'gateway': 'original'}}
        self.authority = {'producers': [], 'mounts': []}
        self.sync = {'retained': True}
        self.mounts = {key: {'volume': {'claim_uid': key}} for key in rollout.PODS}
        self.bindings = {}
        self.registrations = {key: {} for key in rollout.PODS}
        self.authority_raw = rollout.encode(self.authority)
        self.resources[AUTH] = dict(metadata=dict(uid=AUTH, resourceVersion='10'),
                                    data={rollout.wal.AUTHORITY_KEY: self.authority_raw,
                                          'unrelated': 'keep'})
        self.runtime = {key: runtime(key) for key in (MGMT, GW0, GW1)}
        self.inventory = Mock(return_value={})
        self.live = Mock(side_effect=lambda images, skip: {key: item for key, item in self.runtime.items()
                                                            if key != skip})
        self.management = {'metadata': {'name': 'management-original'}}

    def image(self, key):
        return rollout.configured_image(key, self.resources[key])

    def replacement_unready(self, key):
        return key not in self.runtime

    @property
    def markers(self):
        return {key: rollout.marker(key, obj) for key, obj in self.resources.items()}

    def checkpoint(self):
        return copy.deepcopy(dict(schema=rollout.FORMAT, old=OLD, targets=NEW, anchors=self.anchors,
                                  expected=self.markers, live=self.runtime, pending=None,
                                  initial_authority=self.markers[AUTH], mode='advance',
                                  finished=False, history=[]))

    def change(self, key, row):
        rollout.main_container(rollout.pod_spec(key, self.resources[key]),
                               rollout.role_for(key))['image'] = row['image']

    def land(self, key, row, state):
        state['pending'] = rollout.image_action(self, key, row['image'])
        self.change(key, row)


class RolloutTests(unittest.TestCase):
    def test_cri_config_must_belong_to_exact_local_linux_image(self):
        cluster = object.__new__(rollout.Cluster)
        docs = {}

        def store(value):
            raw = json.dumps(dict(schemaVersion=2, **value)).encode()
            ref = 'sha256:' + hashlib.sha256(raw).hexdigest()
            docs[ref] = raw
            return ref

        config = 'sha256:' + 'b' * 64
        manifest = store(dict(config=dict(digest=config)))
        arm = dict(platform=dict(os='linux', architecture='arm64'), digest=manifest)
        index = store(dict(manifests=[arm, dict(platform=dict(os='unknown', architecture='unknown'))]))
        cluster.docker = Mock(side_effect=lambda *args, **kwargs: docs[args[-1]])

        def verify(ref, actual=config, arch='arm64'):
            cluster.verify_image_identity('worker', dict(Id=ref, Descriptor=dict(digest=ref)), actual, arch)

        verify(index)
        verify(manifest)
        with self.assertRaises(rollout.wal.RegistrationError):
            verify(index, 'sha256:' + 'c' * 64)
        with self.assertRaises(rollout.wal.RegistrationError):
            verify(index, arch='amd64')
        with self.assertRaises(rollout.wal.RegistrationError):
            verify(store(dict(manifests=[arm, arm])))
        docs[manifest] += b' '
        with self.assertRaises(rollout.wal.RegistrationError):
            verify(index)

    def test_manifest_binds_both_exact_roles_revision_platform_and_digest(self):
        with tempfile.TemporaryDirectory() as directory:
            source = Path(directory) / 'images.json'
            rows = copy.deepcopy(NEW)
            rows['management']['arch'] = 'linux/arm64'
            source.write_text(json.dumps(rows))
            self.assertEqual(rollout.image_manifest(source, TARGET), NEW)
            for field, value in [('commit', rollout.SOURCE), ('id', 'sha256:short'),
                                 ('binary_sha256', 'short'), ('arch', 'amd64')]:
                with self.subTest(field=field):
                    invalid = copy.deepcopy(rows)
                    invalid['gateway'][field] = value
                    source.write_text(json.dumps(invalid))
                    with self.assertRaises(rollout.wal.RegistrationError):
                        rollout.image_manifest(source, TARGET)

    def test_derived_manifest_keeps_candidate_binary_and_binds_qualified_image_id(self):
        with tempfile.TemporaryDirectory() as directory:
            source = Path(directory) / 'images.json'
            deployment = Path(directory) / 'deployment-images.json'
            source.write_text(json.dumps(NEW))
            derived = copy.deepcopy(NEW)
            for role, item in derived.items():
                item.update(image=f'hiroute/{role}-local:{TARGET}',
                            id='sha256:' + ('e' if role == MGMT else 'f') * 64)
            deployment.write_text(json.dumps(derived))
            result = rollout.deployment_manifest(source, deployment, TARGET)
            self.assertEqual(result[MGMT]['content_id'], NEW[MGMT]['id'])
            self.assertEqual(result['gateway']['image'], derived['gateway']['image'])
            derived['gateway']['binary_sha256'] = 'f' * 64
            deployment.write_text(json.dumps(derived))
            with self.assertRaisesRegex(rollout.wal.RegistrationError, 'candidate binary'):
                rollout.deployment_manifest(source, deployment, TARGET)

    def test_wal_reader_binds_exact_file_digest_and_three_channels(self):
        raw = json.dumps({'schema_version': 'hiroute.gateway.tier1-producers/v1',
                          'possible_tail_gap': True, 'identities': [
                              dict(channel=s, producer_epoch=s, producer_id='producer', stream_id=s)
                              for s in sorted(rollout.wal.STREAMS)]}).encode()
        filename = 'producer-' + hashlib.sha256(raw).hexdigest() + '.json'
        inventory = filename.encode() + b'\n' + base64.b64encode(raw) + b'\n'
        self.assertEqual({p['stream'] for p in rollout.decode_registrations(GW0, inventory)[filename]},
                         rollout.wal.STREAMS)
        with self.assertRaisesRegex(rollout.wal.RegistrationError, 'digest|SHA-256'):
            rollout.decode_registrations(GW0, b'producer-' + b'0' * 64 + b'.json\n'
                                         + base64.b64encode(raw) + b'\n')

    def test_wal_patch_appends_preserving_history_and_rejects_collision(self):
        scene = Scene()
        prior = {'volume': scene.mounts[GW1]['volume'],
                 'producer': binding('run_relation', 'before')}
        scene.authority['producers'] = [prior]
        scene.bindings[rollout.wal.producer_key(prior['producer'])] = prior
        scene.registrations[GW0] = {'new-file': [binding('run_relation', 'after')]}
        additions = rollout.unbound(scene, rollout.PODS)
        action = rollout.wal_action(scene, additions)
        self.assertEqual(action['summary'], {'add_producers': 1})
        patch_tail = action['operations']
        self.assertEqual([op['op'] for op in patch_tail], ['test', 'replace'])
        self.assertEqual(patch_tail[1]['path'], '/data/' + rollout.wal.AUTHORITY_KEY)
        self.assertEqual(json.loads(patch_tail[1]['value'])['producers'], [prior, *additions])
        scene.registrations[GW0]['new-file'].append(prior['producer'])
        with self.assertRaisesRegex(rollout.wal.RegistrationError, 'collision'):
            rollout.unbound(scene, rollout.PODS)

    def test_gateway_image_cas_has_only_existing_image_path(self):
        scene = Scene()
        step = rollout.image_action(scene, GW0, NEW['gateway']['image'])
        self.assertEqual([op['op'] for op in step['operations']], ['test', 'replace'])
        self.assertTrue(all(op['path'] == '/spec/containers/0/image' for op in step['operations']))
        self.assertEqual(step['before'], scene.markers[GW0])
        self.assertEqual(scene.image(GW0), OLD['gateway']['image'])

    def test_resume_after_applied_image_registers_before_touching_peer(self):
        scene = Scene()
        scene.change(MGMT, NEW[MGMT])
        state = scene.checkpoint()
        scene.land(GW0, NEW['gateway'], state)
        scene.runtime[GW0] = runtime(GW0, 'replacement', ('new-file',))
        scene.registrations[GW0] = {'new-file': [binding(stream, 'new') for stream in rollout.wal.STREAMS]}
        planned_state, step, skip, phase = rollout.run_plan(scene, state, NEW, 'advance')
        self.assertIsNone(skip)
        self.assertEqual(phase, 'wal-register')
        self.assertEqual(step['summary']['add_producers'], 3)
        self.assertEqual(planned_state['expected'][GW0], scene.markers[GW0])
        self.assertEqual(scene.image(GW1), OLD['gateway']['image'])
        scene.bindings = {rollout.wal.producer_key(row): {'volume': scene.mounts[GW0]['volume'], 'producer': row}
                          for row in scene.registrations[GW0]['new-file']}
        scene.resources[AUTH]['data'][rollout.wal.AUTHORITY_KEY] += ' '
        self.assertTrue(rollout.next_action(scene, planned_state)['summary']['receiver_reload'])

    def test_wrong_process_mount_or_spec_refuses_plan(self):
        scene = Scene()
        state = scene.checkpoint()
        scene.anchors['claims']['gateway'] = 'another-pvc'
        with self.assertRaisesRegex(rollout.wal.RegistrationError, 'volume|drift'):
            rollout.run_plan(scene, state, NEW, 'advance')
        scene.anchors = copy.deepcopy(state['anchors'])
        scene.resources[GW0]['spec']['containers'][0]['args'] = ['unexpected']
        with self.assertRaisesRegex(rollout.wal.RegistrationError, 'drift'):
            rollout.run_plan(scene, state, NEW, 'advance')

    def test_lost_registration_or_replaced_holder_fails(self):
        original = {GW0: runtime(GW0, files=('old-file',))}
        with self.assertRaisesRegex(rollout.wal.RegistrationError, 'disappeared'):
            rollout.check_live(original, {GW0: runtime(GW0, 'new', ('fresh',))}, GW0)
        replacement = runtime(GW0, 'new', ('old-file', 'fresh'))
        replacement['process'][0] = 'unexpected-pod-uid'
        with self.assertRaisesRegex(rollout.wal.RegistrationError, 'Pod UID'):
            rollout.check_live(original, {GW0: replacement}, GW0)

    def test_resume_before_patch_reissues_same_image_and_rechecks(self):
        scene = Scene()
        state = scene.checkpoint()
        state['pending'] = rollout.image_action(scene, MGMT, NEW[MGMT]['image'])
        _, action, _, phase = rollout.run_plan(scene, state, NEW, 'advance')
        self.assertEqual(phase, 'image')
        self.assertEqual(action, state['pending'])

    def test_failed_replacement_rolls_back_and_retries_without_peer_mutation(self):
        scene = Scene()
        scene.change(MGMT, NEW[MGMT])
        state = scene.checkpoint()
        scene.land(GW0, NEW['gateway'], state)
        del scene.runtime[GW0]
        rolled, action, skip, phase = rollout.run_plan(scene, state, NEW, 'rollback')
        self.assertEqual((action['key'], skip, phase), (GW0, GW0, 'image'))
        self.assertEqual(action['summary']['image'], OLD['gateway']['image'])
        self.assertTrue(action['recovery'])
        rolled['pending'] = action
        _, retried, skip, _ = rollout.run_plan(scene, rolled, NEW, 'rollback')
        self.assertEqual(retried, action)
        self.assertEqual(skip, GW0)

    def test_preview_does_not_save_or_patch_and_receipt_binds_review(self):
        scene = Scene()
        state = scene.checkpoint()
        operation = rollout.image_action(scene, MGMT, NEW[MGMT]['image'])
        cluster = Mock()
        cluster.observe.return_value = scene
        with tempfile.TemporaryDirectory() as directory:
            args = SimpleNamespace(state_dir=Path(directory), apply=None, evidence=None,
                                   revision=TARGET, mode='advance')
            with patch.object(rollout, 'run_plan', return_value=(state, operation, None, 'image')):
                output = io.StringIO()
                with contextlib.redirect_stdout(output):
                    rollout.run(args, cluster, NEW)
                cluster.patch.assert_not_called()
                self.assertEqual(list(Path(directory).iterdir()), [])
                review = json.loads(output.getvalue())
                args.apply = review['review']
                args.evidence = Path(directory) / 'receipt.json'
                args.evidence.touch(mode=0o600)
                args.evidence.write_text(json.dumps({'review': '0' * 64, 'checks': {}}))
                with contextlib.redirect_stdout(io.StringIO()):
                    with self.assertRaisesRegex(rollout.wal.RegistrationError, 'evidence'):
                        rollout.run(args, cluster, NEW)
                cluster.patch.assert_not_called()

                evidence = {'review': review['review'], 'checks': {key: 'f' * 64 for key in review['checks']}}
                args.evidence.write_text(json.dumps(evidence))

                def verify_intent(key, resource, operations):
                    pending = rollout.private_json(args.state_dir / rollout.STATE)['pending']
                    self.assertEqual(pending['key'], key)
                    self.assertEqual(pending['after'], operation['after'])

                cluster.patch.side_effect = verify_intent
                with contextlib.redirect_stdout(io.StringIO()):
                    rollout.run(args, cluster, NEW)
                cluster.patch.assert_called_once()

    def test_denied_command_stops_and_suppresses_private_diagnostic(self):
        denial = subprocess.CalledProcessError(1, ['docker'], stderr=b'operation not permitted: private-detail')
        with patch.object(rollout.subprocess, 'run', side_effect=denial) as command:
            with self.assertRaisesRegex(rollout.wal.RegistrationError, '^inspect: permission denied; stopping$'):
                rollout.command(['docker'], 'inspect')
        command.assert_called_once()


if __name__ == '__main__':
    unittest.main()
