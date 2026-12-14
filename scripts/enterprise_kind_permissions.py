#!/usr/bin/env python3
"""Migrate the existing local-kind Management and Gateway permissions."""
import argparse
import contextlib
import copy
import fcntl
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import re
import socket
import stat
import subprocess
import sys
import time
from types import SimpleNamespace


UID = 10001
GATE = 'hiroute.io/volume-permissions'
PODS = ('hiroute-gateway-0', 'hiroute-gateway-1')
COMPONENTS = {'management': ('deployment', 'hiroute-management'),
              'gateway': ('statefulset', 'hiroute-gateway')}
POD_SECURITY = dict(runAsNonRoot=True, runAsUser=UID, runAsGroup=UID,
                    fsGroup=UID, fsGroupChangePolicy='OnRootMismatch',
                    seccompProfile={'type': 'RuntimeDefault'})
MAIN_SECURITY = dict(allowPrivilegeEscalation=False, readOnlyRootFilesystem=True)
TMP = 'hiroute-permissions-tmp'
POINTER = 'HIROUTE_WAL_REGISTRATION_FILE'
STATE_DIRS = {'home', 'runtime', 'storage', 'project'}
STATE_FILES = {'console-initialized', 'console-init.receipt'}
HEX = '[a-f0-9]'
PRODUCER_FILE = re.compile(rf'producer-{HEX}{{64}}\.json')
WAL_FILE = re.compile(rf'writer\.lock|segment-[0-9]{{20}}-{HEX}{{64}}\.wal(?:\.ack)?'
                      rf'|(?:producer|confirmed-prefix)-{HEX}{{64}}\.json'
                      rf'|\.hiroute-write-(?:{HEX}{{32}}|{HEX}{{64}})\.tmp')
WAL_ROOT_FILE = re.compile(rf'current-producer\.json|\.hiroute-write-{HEX}{{32}}\.tmp')
BASELINE = 'kind-permissions-baseline.json'
WINDOW = 'kind-permissions-window.json'
APPROVAL = 'hiroute.kind-permissions-approval/v1'
SHA256 = re.compile(r'[a-f0-9]{64}')
DRAINED = 'hiroute.kind-permissions-drained/v1'
STREAM_NUMBERS = {'execution_fact': 1, 'run_relation': 2, 'native_continuation': 3}
STOP_RECORDS = ('old-writer-fence', 'receiver-and-writer-drain', 'exclusive-volume-transfer')
RECORDS = {
    'delete': ('receiver-and-writer-drain', 'exclusive-volume-plan', 'historical-backlog'),
    'storage': STOP_RECORDS,
    'rollback-pending': STOP_RECORDS,
    'complete': ('historical-replay', 'receiver-and-tier2'),
}


class MigrationError(Exception):
    """The current deployment or volume is outside the migration contract."""


def require(condition, message):
    if not condition:
        raise MigrationError(message)


def encode(value):
    return json.dumps(value, sort_keys=True, separators=(',', ':')).encode()


def digest(value):
    return hashlib.sha256(encode(value)).hexdigest()


def emit(value):
    print(encode(value).decode(), flush=True)


def private_json(path):
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(fd, 'rb') as stream:
        meta = os.fstat(stream.fileno())
        require(stat.S_ISREG(meta.st_mode) and meta.st_uid == os.geteuid()
                and not meta.st_mode & 0o077, 'input requires an owner-only regular file')
        data = stream.read(65537)
    require(len(data) <= 65536, 'input is too large')
    return json.loads(data, object_pairs_hook=unique)


def unique(pairs):
    obj = dict(pairs)
    require(len(obj) == len(pairs), 'duplicate JSON key')
    return obj


def fresh_approval(approval, earliest, max_seconds):
    issued, expires = approval['issued_at'], approval['expires_at']
    require(type(issued) is int and type(expires) is int
            and earliest <= issued <= time.time() < expires and expires - issued <= max_seconds,
            'operator approval is expired, premature or outside its validity window')


def operator_approval(wal, phase, subject, path, sha, earliest, max_seconds):
    require(bool(path) == bool(sha), 'supply both operator approval file and independently trusted SHA-256')
    if path is None:
        emit({'stage': phase, 'subject': subject, 'required_records': RECORDS[phase]})
        return None, {}
    raw = wal.private_input(path, 65536, 'permissions operator approval')
    require(SHA256.fullmatch(sha) and hashlib.sha256(raw).hexdigest() == sha,
            'permissions approval differs from the trusted SHA-256')
    value = json.loads(raw, object_pairs_hook=unique)
    require(set(value) == {'schema', 'subject', 'issued_at', 'expires_at', 'records'}
            and value['schema'] == APPROVAL and value['subject'] == subject,
            'permissions approval does not match the observed phase and subject')
    require(set(value['records']) == set(RECORDS[phase]), 'required operator records are missing')
    records = {}
    for name in RECORDS[phase]:
        record = wal.private_input(path.parent / (name + '.record'), wal.MAX_PROJECTION_BYTES, name)
        require(record.strip() and hashlib.sha256(record).hexdigest() == value['records'][name],
                f'{name}: required record is empty or changed')
        records[name] = record
    fresh_approval(value, earliest, max_seconds)
    return value, records


def ack_facts(ack):
    # The receipt envelope and prefix watermark can change on another read.
    return {key: ack[key] for key in ('request_id', 'receipt_id', 'producer_epoch', 'max_sequence', 'historical')}


def review(value, supplied):
    expected = digest(value)
    require(supplied is None or supplied == expected, 'preview digest changed, review again')
    return expected


def choose(items, name):
    matched = [item for item in items if item.get('name') == name]
    require(len(matched) == 1, 'missing or ambiguous expected named entry')
    return matched[0]


def main_container(spec, role):
    containers = spec['containers']
    require(len(containers) == 1 and not spec.get('initContainers')
            and not spec.get('ephemeralContainers')
            and spec.get('os', {}).get('name', 'linux') == 'linux'
            and not any(spec.get(key) for key in ('hostPID', 'hostIPC', 'hostNetwork')),
            'expected one isolated application container')
    return choose(containers, role)


def whole_mount(mount):
    return not (mount.get('subPath') or mount.get('subPathExpr')
                or mount.get('mountPropagation') not in (None, 'None'))


def volume_mount(spec, role, name, path):
    main = main_container(spec, role)
    mount = choose(main.get('volumeMounts', []), name)
    require(mount['mountPath'] == path and whole_mount(mount) and not mount.get('readOnly')
            and not any(m is not mount and (m['mountPath'] == path
                        or m['mountPath'].startswith(path + '/')) for m in main['volumeMounts']),
            'expected the complete writable data volume')
    return mount


def tmp_mount(spec, role):
    main = main_container(spec, role)
    mounts = [m for m in main.get('volumeMounts', []) if m['mountPath'] == '/tmp']
    require(not any(m['mountPath'].startswith('/tmp/') for m in main.get('volumeMounts', [])),
            'nested /tmp mounts need storage owner review')
    if not mounts:
        require(not any(v['name'] == TMP for v in spec.get('volumes', [])),
                'reserved /tmp volume name is in use')
        return None
    require(len(mounts) == 1, 'ambiguous /tmp mount')
    mount = volume_mount(spec, role, mounts[0]['name'], '/tmp')
    require('emptyDir' in choose(spec['volumes'], mount['name']),
            '/tmp requires a dedicated writable emptyDir')
    require(sum(m['name'] == mount['name'] for m in main['volumeMounts']) == 1,
            '/tmp emptyDir must be dedicated')
    return mount


def original_permissions(spec, role):
    return {
        'pod': spec.get('securityContext'),
        'main': main_container(spec, role).get('securityContext'),
        'has_tmp': tmp_mount(spec, role) is not None,
    }


def hardened(original):
    pod = dict(original['pod'] or {}, **POD_SECURITY)
    require(0 not in pod.get('supplementalGroups', []), 'supplemental GID 0 requires operator review')
    main = dict(original['main'] or {}, **MAIN_SECURITY)
    for key in ('runAsNonRoot', 'runAsUser', 'runAsGroup', 'seccompProfile'):
        if key in main:
            main[key] = POD_SECURITY[key]
    if 'privileged' in main:
        main['privileged'] = False
    if 'procMount' in main:
        main['procMount'] = 'Default'
    main['capabilities'] = {'drop': ['ALL']}
    return {'pod': pod, 'main': main, 'has_tmp': True}


def set_field(obj, key, value):
    if value is None:
        obj.pop(key, None)
    else:
        obj[key] = value


def template_permissions(spec, role, original, rollback):
    expected = original if rollback else hardened(original)
    current = original_permissions(spec, role)
    # Empty securityContext may be defaulted on read by the API.
    for key in ('pod', 'main'):
        require((current[key] or {}) in (original[key] or {}, hardened(original)[key] or {}),
                'security context drifted since preflight')
    desired = copy.deepcopy(spec)
    main = main_container(desired, role)
    set_field(desired, 'securityContext', expected['pod'])
    set_field(main, 'securityContext', expected['main'])
    mount = tmp_mount(desired, role)
    if not mount and expected['has_tmp']:
        require(not original['has_tmp'], 'preexisting /tmp mount disappeared')
        desired.setdefault('volumes', []).append({'name': TMP, 'emptyDir': {'sizeLimit': '64Mi'}})
        main.setdefault('volumeMounts', []).append({'name': TMP, 'mountPath': '/tmp'})
    if mount and not original['has_tmp']:
        require(mount['name'] == TMP and choose(desired['volumes'], TMP)
                == {'name': TMP, 'emptyDir': {'sizeLimit': '64Mi'}},
                'added /tmp mount drifted since preflight')
        if rollback:
            main['volumeMounts'].remove(mount)
            desired['volumes'].remove(choose(desired['volumes'], TMP))
    return desired


def change(before, after, key, prefix):
    path = prefix + '/' + key
    if key not in after:
        return [{'op': 'remove', 'path': path}] if key in before else []
    if key not in before or before[key] != after[key]:
        return [{'op': 'add', 'path': path, 'value': after[key]}]
    return []


def gate_state(spec):
    gates = spec.get('schedulingGates', [])
    require(gates in ([], [{'name': GATE}]), 'unexpected Pod scheduling gate')
    return bool(gates)


def tmp_diff(before, after, key, prefix):
    old, new = before.get(key, []), after.get(key, [])
    path = f'{prefix}/{key}'
    if old == new:
        return []
    if len(new) > len(old) and new[:-1] == old and new[-1]['name'] == TMP:
        return [{'op': 'add', 'path': path + '/-', 'value': new[-1]}] if key in before else [
            {'op': 'add', 'path': path, 'value': new}]
    indexes = [index for index, entry in enumerate(old) if entry['name'] == TMP]
    require(len(indexes) == 1, 'unexpected change to mount or volume list')
    index = indexes[0]
    require(new == old[:index] + old[index + 1:], 'unexpected change to mount or volume list')
    return [{'op': 'remove', 'path': f'{path}/{index}'}]


def template_patch(before, after, role):
    prefix = '/spec/template/spec'
    operations = []
    for field in ('securityContext', 'schedulingGates'):
        operations.extend(change(before, after, field, prefix))
    operations.extend(tmp_diff(before, after, 'volumes', prefix))
    old, new = (main_container(spec, role) for spec in (before, after))
    operations.extend(change(old, new, 'securityContext', prefix + '/containers/0'))
    operations.extend(tmp_diff(old, new, 'volumeMounts', prefix + '/containers/0'))
    return operations


def kubectl(args, **kwargs):
    command = ['kubectl', '--context', os.environ['KUBE_CONTEXT'], '-n', os.environ['NS'], *args]
    try:
        return subprocess.check_output(command, stderr=subprocess.PIPE, timeout=45, **kwargs)
    except (OSError, subprocess.SubprocessError) as error:
        raise MigrationError(f'kubectl {args[0]} failed or timed out; re-read state') from error


def delete_pod(namespace, pod):
    meta = pod['metadata']
    preconditions = {field: meta[field] for field in ('uid', 'resourceVersion')}
    require(all(preconditions.values()), 'a Pod DELETE needs UID and resourceVersion preconditions')
    request = {'apiVersion': 'v1', 'kind': 'DeleteOptions', 'preconditions': preconditions}
    kubectl(['delete', '--raw', f"/api/v1/namespaces/{namespace}/pods/{meta['name']}", '-f', '-'],
            input=encode(request))


def load_wal():
    spec = importlib.util.spec_from_file_location(
        'wal_registration', Path(__file__).with_name('enterprise-wal-registration.py'))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    module.kube = kubectl
    return module


def matches_owner(obj, kind, uid):
    return any(ref.get('controller') is True and ref['kind'] == kind and ref['uid'] == uid
               for ref in obj['metadata'].get('ownerReferences', []))


def matches_permissions(actual, expected):
    return ((actual['pod'] or {}) == (expected['pod'] or {})
            and (actual['main'] or {}) == (expected['main'] or {})
            and actual['has_tmp'] == expected['has_tmp'])


def launch_digest(spec, role, *, ignore_wal_pointer=False):
    main = main_container(spec, role)
    fields = {key: main.get(key) for key in
              ('image', 'imagePullPolicy', 'command', 'args', 'env', 'envFrom', 'workingDir')}
    if ignore_wal_pointer:
        fields['env'] = [e for e in fields['env'] or [] if e['name'] != POINTER]
    return digest(fields)


def retained_template_digest(spec, role):
    retained = copy.deepcopy(spec)
    main = main_container(retained, role)
    mount = tmp_mount(retained, role)
    if mount and mount['name'] == TMP:
        main['volumeMounts'].remove(mount)
        retained['volumes'].remove(choose(retained['volumes'], TMP))
    for obj in (retained, main):
        obj.pop('securityContext', None)
    if not retained.get('volumes'):
        retained.pop('volumes', None)
    retained.pop('schedulingGates', None)
    return digest(retained)


# Verify PID 1, not the kubectl exec process. No payload or file contents leave the Pod.
PROBE = r"""
awk -v want="$1" '
    $1 == "Uid:" { u = ($2 == want && $3 == want && $4 == want && $5 == want) }
    $1 == "Gid:" { g = ($2 == want && $3 == want && $4 == want && $5 == want) }
    $1 == "NoNewPrivs:" { n = ($2 == 1) }
    $1 == "Seccomp:" { s = ($2 == 2) }
    $1 == "Groups:" { for (i = 2; i <= NF; i++) if ($i == 0) bad = 1 }
    $1 ~ /^Cap(Inh|Prm|Eff|Bnd|Amb):$/ { if ($2 !~ /^0+$/) bad = 1; caps++ }
    END { exit !(u && (want == 0 || (g && n && s && !bad && caps == 5))) }
' /proc/1/status
awk -v want="$1" '$5 == "/" {
    split($6, flags, ",")
    for (i in flags) if (flags[i] == (want == 0 ? "rw" : "ro")) ok = 1
} END { exit !ok }' /proc/1/mountinfo
if [ "$1" != 0 ]; then
    test -d /tmp && test -w /tmp || exit 1
    test -d "$2" && test -w "$2" || exit 1
    test "$(stat -c '%u:%g:%a' "$2")" = "10001:10001:$3"
    shift 3
    for directory; do
        test -d "$directory" && test -w "$directory" || exit 1
        test "$(stat -c '%u:%g:%a' "$directory")" = 10001:10001:700
    done
fi
"""


class Cluster:
    def __init__(self, wal):
        from enterprise_wal_kind import Cutover

        self.wal = wal
        self.cutover = Cutover(self.wal, self.wal.evidence_directory())
        self.out = self.cutover.out
        self.profile = self.cutover.profile
        self.baseline_path = self.out / BASELINE
        self.window_path = self.out / WINDOW

    def load_state(self):
        self.baseline = private_json(self.baseline_path) if self.baseline_path.exists() else None
        self.window = private_json(self.window_path) if self.window_path.exists() else {}
        require(not self.baseline or self.baseline['context'] == self.profile['context'],
                'permissions baseline is for another context')

    def save_window(self):
        self.wal.save_json(self.window_path, self.window)
        with opened(None, self.out, directory=True) as fd:
            os.fsync(fd)

    def replace_window(self, value):
        self.wal.save_json(self.out / f'kind-permissions-window-{digest(self.window)}.json', self.window)
        self.window = value
        self.save_window()

    def receiver(self, *, allow_static=False):
        self.cutover.read()
        if self.baseline:
            require(self.cutover.deployment['metadata']['uid'] == self.baseline['controllers']['management']
                    and retained_template_digest(self.cutover.deployment['spec']['template']['spec'], 'management')
                    == self.baseline['templates']['management'], 'Management Pod template changed since preflight')
        if self.cutover.key == self.cutover.v1:
            require(allow_static and self.cutover.v2 not in self.cutover.cm['data'],
                    'complete WAL v2 activation, or finish Gateway cutover before staging v2')
        return self.cutover.receiver(allow_original=allow_static)[0]

    def controller(self, role):
        kind, name = COMPONENTS[role]
        obj = self.wal.get(kind, name)
        require(not obj['metadata'].get('deletionTimestamp'), 'controller is terminating')
        spec = obj['spec']
        if role == 'management':
            require(spec.get('replicas') in (0, 1) and spec['strategy']['type'] == 'Recreate',
                    'Management needs a single replica and Recreate')
        else:
            policy = spec.get('persistentVolumeClaimRetentionPolicy', {})
            require(spec.get('replicas') == 2 and spec['updateStrategy']['type'] == 'OnDelete'
                    and spec.get('ordinals', {}).get('start', 0) == 0
                    and all(policy.get(k, 'Retain') == 'Retain' for k in ('whenScaled', 'whenDeleted')),
                    'Gateway needs two OnDelete ordinals with retained claims')
        if self.baseline:
            require(obj['metadata']['uid'] == self.baseline['controllers'][role],
                    'controller UID changed since preflight')
            require(retained_template_digest(spec['template']['spec'], role)
                    == self.baseline['templates'][role], 'unrelated Pod template fields changed since preflight')
        return obj

    def claim_name(self, controller, target):
        role = 'management' if target == 'management' else 'gateway'
        spec = controller['spec']['template']['spec']
        if role == 'management':
            volume_mount(spec, role, 'state', '/state')
            source = choose(spec['volumes'], 'state')['persistentVolumeClaim']
            require(not source.get('readOnly'), 'Management state claim is read-only')
            return source['claimName']
        volume_mount(spec, role, 'wal', '/var/lib/hiroute/wal')
        templates = controller['spec']['volumeClaimTemplates']
        require(sum(t['metadata']['name'] == 'wal' for t in templates) == 1
                and not any(v['name'] == 'wal' for v in spec.get('volumes', [])),
                'Gateway WAL must come from the original claim template')
        return 'wal-' + target

    def volume(self, claim_name, *, node):
        claim = self.wal.get('pvc', claim_name)
        spec = claim['spec']
        claim_uid = claim['metadata']['uid']
        require(claim['status']['phase'] == 'Bound' and not claim['metadata'].get('deletionTimestamp')
                and spec.get('volumeMode', 'Filesystem') == 'Filesystem'
                and spec.get('accessModes') == ['ReadWriteOnce'], 'expected a retained RWO filesystem PVC')
        pv = self.wal.get('pv', spec['volumeName'])
        binding = pv['spec']['claimRef']
        require(pv['status']['phase'] == 'Bound' and not pv['metadata'].get('deletionTimestamp')
                and binding['name'] == claim_name and binding['namespace'] == self.profile['namespace']
                and binding['uid'] == claim_uid, 'PV binding differs from the original claim')
        backend = [key for key in ('hostPath', 'local') if key in pv['spec']]
        require(len(backend) == 1, 'expected a node-local kind PV')
        affinity = pv['spec']['nodeAffinity']['required']['nodeSelectorTerms']
        require(bool(affinity) and all(any(
            e['key'] == 'kubernetes.io/hostname' and e['operator'] == 'In' and e['values'] == [node]
            for e in term.get('matchExpressions', [])) for term in affinity),
            'expected PV affinity pinned to the original kind node')
        path = pv['spec'][backend[0]]['path']
        require(storage_path(path, claim_uid, self.profile['namespace'], claim_name),
                'PV path is outside the default local-path claim layout')
        return {'claim': claim_name, 'claim_uid': claim_uid, 'pv_uid': pv['metadata']['uid'],
                'backend': backend[0], 'path': path, 'node': node}

    def anchored_volume(self, controller, target):
        expected = self.baseline['volumes'][target]
        current = self.volume(self.claim_name(controller, target), node=expected['node'])
        require(current == expected, 'original PVC, PV or node mapping changed')
        return current

    def consumers(self, volume):
        # Terminating Pods still count until the API no longer lists them.
        pods = self.wal.kube_json(['get', 'pods', '-o', 'json'])['items']
        return [pod for pod in pods if pod.get('status', {}).get('phase') not in ('Succeeded', 'Failed')
                and any(v.get('persistentVolumeClaim', {}).get('claimName') == volume['claim']
                        for v in pod['spec'].get('volumes', []))]

    def probe(self, pod, role, *, root=False, volume=None):
        name = pod['metadata']['name']
        fingerprint = self.wal.process_status(pod, role)
        paths = []
        if not root:
            mode = '2770' if volume['backend'] == 'local' else '700'
            if role == 'management':
                paths = ['/state', mode, *('/state/' + part for part in sorted(STATE_DIRS))]
            else:
                paths = ['/var/lib/hiroute/wal', mode, self.wal.WAL_DIRECTORY]
        kubectl(['exec', name, '-c', role, '--', 'sh', '-ec', PROBE, 'sh',
                 '0' if root else str(UID), *paths])
        require(fingerprint == self.wal.process_status(self.wal.get('pod', name), role),
                'process changed during the permission probe')

    def root_metadata(self, pod, role):
        name = pod['metadata']['name']
        fingerprint = self.wal.process_status(pod, role)
        path = '/state' if role == 'management' else '/var/lib/hiroute/wal'
        raw = kubectl(['exec', name, '-c', role, '--', 'stat', '-c', '%u %g %a %d %i', path])
        uid, gid, mode, device, inode = raw.decode().split()
        require(fingerprint == self.wal.process_status(self.wal.get('pod', name), role),
                'process changed during the PVC root probe')
        return [int(uid), int(gid), int(mode, 8), int(device), int(inode)]

    def establish(self, supplied):
        require(self.baseline is None, 'permissions baseline already exists')
        management = self.receiver(allow_static=True)
        controllers, volumes, security, roots, templates, pods = {}, {}, {}, {}, {}, {}
        for role in COMPONENTS:
            obj = self.controller(role)
            spec = obj['spec']['template']['spec']
            require(not gate_state(spec), 'preflight requires the original ungated template')
            controllers[role] = obj['metadata']['uid']
            security[role] = original_permissions(spec, role)
            require(not security[role]['has_tmp'] or tmp_mount(spec, role)['name'] != TMP,
                    'reserved /tmp volume name is already in use')
            templates[role] = retained_template_digest(spec, role)
            hardened(security[role])
            if role == 'gateway':
                env = main_container(spec, role).get('env', [])
                require([e for e in env if e['name'] == POINTER]
                        == [{'name': POINTER, 'value': self.wal.CURRENT_PRODUCER}],
                        'stage the existing WAL Gateway pointer template before saving permissions')
            for target in ('management',) if role == 'management' else PODS:
                pod = management if role == 'management' else self.registered_gateway(target)
                ignore_pointer = role == 'gateway' and self.cutover.key == self.cutover.v1
                require(launch_digest(pod['spec'], role, ignore_wal_pointer=ignore_pointer)
                        == launch_digest(spec, role, ignore_wal_pointer=ignore_pointer),
                        'running release and controller launch settings differ')
                volume = self.volume(self.claim_name(obj, target), node=pod['spec']['nodeName'])
                require([p['metadata']['uid'] for p in self.consumers(volume)]
                        == [pod['metadata']['uid']], 'original PVC does not have a unique Pod consumer')
                volumes[target] = volume
                pods[target] = pod['metadata']['uid']
                self.probe(pod, role, root=True)
                roots[target] = self.root_metadata(pod, role)
                require(roots[target][0] == 0 and roots[target][1] in (0, UID),
                        'original PVC root permissions require storage owner review')
                original = security[role]['pod'] or {}
                require(volume['backend'] != 'local' or 'fsGroup' not in original
                        or (original.get('fsGroupChangePolicy') == 'OnRootMismatch'
                            and original['fsGroup'] == roots[target][1]),
                        'original local PV fsGroup would reopen private modes on rollback')
        value = {'context': self.profile['context'], 'controllers': controllers, 'volumes': volumes,
                 'security': security, 'roots': roots, 'templates': templates, 'pods': pods}
        token = review(value, supplied)
        if supplied is not None:
            self.wal.save_json(self.baseline_path, value)
        emit({'stage': 'baseline', 'review': token, 'saved': supplied is not None})

    def registered_gateway(self, name, *, require_pointer=False):
        pod = self.wal.get('pod', name)
        env = main_container(pod['spec'], 'gateway').get('env', [])
        if require_pointer or self.cutover.key == self.cutover.v2 or any(e['name'] == POINTER for e in env):
            _, fingerprint, _, _ = self.cutover.current_gateway(name)
        else:
            holder, fingerprint = self.cutover.gateway(name)
            require(self.cutover.mounts[name]['holder'] == holder, 'complete the static WAL holder transfer first')
        pod = self.wal.get('pod', name)
        require(self.wal.process_status(pod, 'gateway') == fingerprint,
                'registered Gateway changed during inspection')
        return pod

    def patch(self, label, kind, obj, operations, supplied, *, evidence=None, before_apply=None):
        if not operations:
            emit({'stage': label, 'result': 'unchanged'})
            return
        name = obj['metadata']['name']
        patch = self.wal.cas_identity(obj) + operations
        # A status-only update can change resourceVersion between preview and apply.
        # The apply still uses a fresh API CAS and repeats all preconditions.
        token = review([kind, name, obj['metadata']['uid'], obj['metadata'].get('generation'),
                        operations, evidence], supplied)
        if supplied is not None:
            if before_apply:
                before_apply()
            self.wal.apply_patch(self.out, kind, name, patch)
        emit({'stage': label, 'review': token, 'applied': supplied is not None, 'patch': patch})

    def stage(self, role, rollback, supplied):
        obj = self.controller(role)
        kind, _ = COMPONENTS[role]
        spec = obj['spec']['template']['spec']
        original = self.baseline['security'][role]
        expected = original if rollback else hardened(original)
        desired = template_permissions(spec, role, original, rollback)
        operations = []
        if role == 'management':
            require(not self.window or self.window.get('finished'),
                    'finish the Gateway permissions window before stopping Management')
            volume = self.anchored_volume(obj, 'management')
            if obj['spec']['replicas'] == 1:
                if matches_permissions(original_permissions(spec, role), expected):
                    self.verify('management', rollback)
                    self.patch('stage', kind, obj, [], supplied)
                    return
                # Recovery must also be able to stop an unhealthy candidate.
                if not rollback:
                    pod = self.receiver()
                    if matches_permissions(original_permissions(pod['spec'], role), hardened(original)):
                        self.probe(pod, role, volume=volume)
                    else:
                        self.probe(pod, role, root=True)
                operations.append({'op': 'replace', 'path': '/spec/replicas', 'value': 0})
        else:
            self.receiver(allow_static=True)
            for target in PODS:
                self.anchored_volume(obj, target)
            gate_state(spec)
            desired['schedulingGates'] = [{'name': GATE}]
            operations = template_patch(spec, desired, role)
            require(not self.window or self.window.get('finished') or not operations,
                    'resume and finish the current Gateway permissions window before staging another direction')

        def start_window():
            if role == 'gateway' and self.window.get('finished'):
                self.replace_window({})

        self.patch('stage', kind, obj, operations, supplied, before_apply=start_window)

    def approval(self, args, phase, subject, earliest):
        return operator_approval(self.wal, phase, subject, args.approval_file, args.approval_sha256,
                                 earliest, self.profile['takeover_approval_max_seconds'])

    def gateway_stage(self, target, rollback):
        obj = self.controller('gateway')
        meta, status = obj['metadata'], obj['status']
        spec = obj['spec']['template']['spec']
        original = self.baseline['security']['gateway']
        require(status.get('observedGeneration') == meta['generation'] and gate_state(spec)
                and matches_permissions(original_permissions(spec, 'gateway'),
                                        original if rollback else hardened(original)),
                'wait for the observed gated permissions template in this direction')
        self.wal.require_text(status.get('updateRevision'), 'missing StatefulSet update revision')
        volume = self.anchored_volume(obj, target)
        return {'controller_uid': meta['uid'], 'generation': meta['generation'], 'revision': status['updateRevision'],
                'volume': volume, 'rollback': rollback, 'target': target}

    def check_peer(self, target, *, same_receiver=False):
        peer = next(name for name in PODS if name != target)
        if peer in self.window:
            subject = self.completed_gateway(peer, require_fresh=True)
            if same_receiver:
                require(subject['management_container'] == self.cutover.management_pod()[1]
                        and subject['scope'] == self.cutover.takeover_scope(),
                        'receiver changed after the previous ordinal completed; refresh its completion evidence')
        else:
            pod = self.registered_gateway(peer)
            volume = self.anchored_volume(self.controller('gateway'), peer)
            require(pod['spec']['nodeName'] == volume['node'], 'peer Gateway left its original node')

    def retained_before(self, path):
        from enterprise_wal_kind import BEFORE_SCHEMA

        raw = self.wal.private_input(path, 65536, 'old-holder observation')
        sha = hashlib.sha256(raw).hexdigest()
        require(path.resolve() == self.out / f'kind-takeover-before-{sha}.json',
                'use the retained WAL takeover-before observation from WAL_EVIDENCE')
        before = json.loads(raw, object_pairs_hook=unique)
        require(before['schema'] == BEFORE_SCHEMA and type(before['captured_at']) is int,
                'invalid WAL takeover-before observation')
        return before, sha

    def drained_inventory(self, target):
        # Every directory entry must be a plain retained metadata file. A failed
        # read, symlink, unknown file or unfinished write never means empty.
        root = self.wal.WAL_DIRECTORY
        raw = self.wal.kube(['exec', target, '-c', 'gateway', '--', 'sh', '-ec',
            'for p in "$1"/* "$1"/.[!.]* "$1"/..?*; do '
            '[ -e "$p" ] || [ -L "$p" ] || continue; '
            '[ ! -L "$p" ] && [ -f "$p" ] || exit 1; printf "%s\\n" "$p"; done',
            'sh', root])
        require(len(raw) <= self.wal.MAX_PROJECTION_BYTES, 'drained WAL inventory is oversized')
        paths = raw.decode().splitlines()
        require(len(paths) == len(set(paths)) and paths, 'missing or duplicate drained WAL inventory')
        names = []
        for path in paths:
            name = path.removeprefix(root + '/')
            require(path == root + '/' + name and '/' not in name and
                    (name == 'writer.lock' or PRODUCER_FILE.fullmatch(name)
                     or re.fullmatch(r'confirmed-prefix-[a-f0-9]{64}\.json', name)),
                    'drained WAL still has pending segments, unfinished writes or unknown files')
            names.append(name)
        require('writer.lock' in names and any(PRODUCER_FILE.fullmatch(name) for name in names),
                'drained WAL is missing its writer or producer registration')
        return sorted(names)

    def check_drained(self, target, proof, before, before_sha, *, deleting):
        required = {'schema', 'before_sha256', 'scope', 'holder', 'bound_volume', 'process',
                    'admission_closed', 'writers_flushed', 'receiver_drained', 'inventory_sha256', 'streams'}
        require(set(proof) == required and proof['schema'] == DRAINED
                and proof['before_sha256'] == before_sha
                and all(proof[k] == before[k] for k in ('scope', 'holder', 'bound_volume', 'process'))
                and all(proof[k] is True for k in ('admission_closed', 'writers_flushed', 'receiver_drained'))
                and isinstance(proof['inventory_sha256'], str) and SHA256.fullmatch(proof['inventory_sha256']),
                'drained proof does not bind the stopped old writer, receiver and original volume')
        mounts, bindings, _, revoked = self.cutover.active_bindings()
        volume = mounts[target]['volume']
        if not deleting:
            raw = self.wal.private_input(self.history_path(before), self.wal.MAX_PROJECTION_BYTES,
                                         'retained pre-deletion authority')
            require(hashlib.sha256(raw).hexdigest() == before['scope']['authority_sha256'],
                    'drained proof retained authority changed')
            _, _, bindings, _, revoked = self.wal.live_snapshot(
                {'data': {self.cutover.key: raw.decode()}}, self.cutover.epoch,
                self.cutover.key == self.cutover.v1, self.cutover.key)
        expected = {key: row['producer'] for key, row in bindings.items() if row['volume'] == volume}
        require(expected and {key[0] for key in expected} == set(STREAM_NUMBERS)
                and not set(expected).intersection(revoked),
                'drained proof needs all original unrevoked producer streams on this claim')
        streams = proof['streams']
        require(isinstance(streams, list) and len(streams) == len(expected),
                'drained proof is missing retained producer streams')
        observed = {}
        for row in streams:
            require(isinstance(row, dict) and set(row) == {'producer', 'last_sequence', 'confirmed_through',
                                                         'receiver_through', 'prefix_sha256'},
                    'invalid drained producer record')
            producer = row['producer']
            require(isinstance(producer, dict) and set(producer) ==
                    {'stream', 'producer_epoch', 'producer_id', 'stream_id'}, 'invalid drained producer identity')
            key = self.wal.producer_key(producer)
            require(key in expected and expected[key] == producer and key not in observed,
                    'drained proof has a duplicate, foreign or changed producer')
            values = [row[k] for k in ('last_sequence', 'confirmed_through', 'receiver_through')]
            require(all(type(v) is int and 0 <= v < 2**64 for v in values) and len(set(values)) == 1,
                    'drained producer has an unconfirmed or unknown tail')
            identity = [self.cutover.epoch['workspace_id'], self.cutover.epoch['control_epoch'],
                        producer['producer_epoch'], STREAM_NUMBERS[producer['stream']]]
            encoded = json.dumps(identity, ensure_ascii=False, separators=(',', ':')).encode()
            filename = 'confirmed-prefix-' + hashlib.sha256(encoded).hexdigest() + '.json'
            if row['confirmed_through'] == 0:
                require(row['prefix_sha256'] is None, 'zero drained stream cannot invent a prefix')
                if not deleting:
                    absent = self.wal.kube(['exec', target, '-c', 'gateway', '--', 'sh', '-ec',
                        '[ ! -e "$1" ] && [ ! -L "$1" ] && printf absent', 'sh',
                        self.wal.WAL_DIRECTORY + '/' + filename])
                    require(absent == b'absent', 'old zero-sequence stream gained a confirmed prefix')
            else:
                require(isinstance(row['prefix_sha256'], str) and SHA256.fullmatch(row['prefix_sha256']),
                        'drained producer is missing its confirmed prefix digest')
                raw = self.wal.kube(['exec', target, '-c', 'gateway', '--', 'head', '-c', '65537',
                                     self.wal.WAL_DIRECTORY + '/' + filename])
                require(len(raw) <= 65536 and hashlib.sha256(raw).hexdigest() == row['prefix_sha256'],
                        'drained producer confirmed prefix changed or is missing')
                prefix = json.loads(raw, object_pairs_hook=unique)
                require(set(prefix) == {'schema_version', 'workspace', 'control_epoch', 'producer_epoch',
                                        'stream', 'through', 'sha256'}
                        and prefix['schema_version'] == 'hiroute.gateway.tier1-confirmed-prefix/v1'
                        and [prefix[k] for k in ('workspace', 'control_epoch', 'producer_epoch', 'stream')] == identity
                        and type(prefix['stream']) is int and type(prefix['through']) is int
                        and prefix['through'] == row['confirmed_through'],
                        'drained producer confirmed prefix has the wrong scope or watermark')
                checksum = [prefix['schema_version'], *identity, prefix['through']]
                require(prefix['sha256'] == hashlib.sha256(json.dumps(checksum, ensure_ascii=False,
                        separators=(',', ':')).encode()).hexdigest(), 'drained confirmed prefix checksum mismatch')
            observed[key] = filename
        if deleting:
            inventory = self.drained_inventory(target)
            require(proof['inventory_sha256'] == digest(inventory), 'drained WAL inventory changed')
            require({name for name in inventory if name.startswith('confirmed-prefix-')}
                    == {filename for row, filename in zip(streams, observed.values())
                        if row['confirmed_through'] > 0},
                    'drained inventory has a missing, unexpected or zero-sequence confirmed prefix')
            registered = {}
            for name in inventory:
                if not PRODUCER_FILE.fullmatch(name):
                    continue
                raw = self.wal.kube(['exec', target, '-c', 'gateway', '--', 'head', '-c', '65537',
                                     self.wal.WAL_DIRECTORY + '/' + name])
                for producer in self.wal.producer_coordinates(target, name, raw):
                    key = self.wal.producer_key(producer)
                    require(key in expected and expected[key] == producer and key not in registered,
                            'drained registration is duplicate or outside the original authority')
                    registered[key] = producer
            require(registered == expected, 'drained proof does not cover every original registration')
        return proof

    def delete_gateway(self, args):
        from enterprise_wal_kind import registration_evidence

        target = args.target
        require(not self.window.get('finish'), 'resume the current finish before another deletion')
        self.receiver(allow_static=True)
        self.check_peer(target, same_receiver=True)
        subject = self.gateway_stage(target, args.rollback)
        before, sha = self.retained_before(args.before_file)
        require(before['scope'] == self.cutover.takeover_scope() and before['holder']['pod_name'] == target,
                'old-holder evidence has a different control epoch, authority, sync config or ordinal')
        management, management_process = self.cutover.management_pod()
        require(management_process == before['management_container'],
                'Management changed since observing the old holder')
        mounts, bindings, _, revoked = self.cutover.active_bindings()
        holder, fingerprint = self.cutover.gateway(target)
        require(holder == mounts[target]['holder'] == before['holder'], 'old Pod is no longer the authorized holder')
        bound = self.cutover.bound_volume(target, fingerprint)
        volume = subject['volume']
        require(bound == before['bound_volume'] and (bound['claim_name'], bound['claim_uid'], bound['pv_uid'], bound['node'])
                == (volume['claim'], volume['claim_uid'], volume['pv_uid'], volume['node']),
                'old observation is outside the original PVC, PV or node')
        pod = self.wal.get('pod', target)
        require(self.wal.process_status(pod, 'gateway') == fingerprint
                and self.root_metadata(pod, 'gateway')[3:] == self.baseline['roots'][target][3:],
                'old Gateway process or physical WAL mount changed')
        if 'process_epoch' in before['process']:
            _, fingerprint, process, producers = self.cutover.current_gateway(target)
            old_process = registration_evidence(fingerprint, process, producers)
        else:
            require(self.cutover.key == self.cutover.v1 and not any(e['name'] == POINTER
                    for e in main_container(pod['spec'], 'gateway').get('env', [])),
                    'current registration evidence is required for this old process')
            old_process = {'container': fingerprint, 'pid1': self.wal.gateway_pid1(target)}
        require(old_process == before['process'], 'old Gateway process changed since takeover-before')
        subject.update(phase='delete', before_sha256=sha, old_pod_uid=fingerprint[0])
        entry = self.window.get(target)
        require(not entry or (not entry.get('released_uid') and all(
            k == 'before_sha256' or entry['subject'][k] == v for k, v in subject.items())),
                'a different handover is already recorded for this ordinal')
        approval, records = self.approval(args, 'delete', subject, before['captured_at'])
        if approval is None:
            require(args.apply is None, 'delete requires trusted pre-deletion approval')
            return
        backlog = json.loads(records['historical-backlog'], object_pairs_hook=unique)
        drained = isinstance(backlog, dict) and backlog.get('schema') == DRAINED
        if drained:
            self.check_drained(target, backlog, before, sha, deleting=True)
        else:
            require(set(backlog) == {'request_id', 'producer_epoch', 'sequence', 'confirmed_through'}
                    and type(backlog['sequence']) is int and type(backlog['confirmed_through']) is int
                    and 0 <= backlog['confirmed_through'] < backlog['sequence'],
                    'historical backlog must identify an unacknowledged execution fact')
            self.wal.require_text(backlog['request_id'], 'historical backlog has no request ID')
            key = ('execution_fact', backlog['producer_epoch'])
            require(key in bindings and key not in revoked and bindings[key]['volume'] == mounts[target]['volume'],
                    'historical backlog is outside retained authority on this claim')
        require(not entry or entry['subject']['before_sha256'] != sha or entry['backlog'] == backlog,
                'recorded deletion has different historical backlog or drained evidence')
        token = review([subject, args.approval_sha256], args.apply)
        if args.apply is not None:
            authority = self.cutover.cm['data'][self.cutover.key]
            self.wal.atomic_write(self.history_path(before), authority.encode())
            self.window[target] = {'subject': subject, 'backlog': backlog, 'delete_issued_at': approval['issued_at'],
                                   'delete_approval_sha256': args.approval_sha256}
            self.save_window()
            # Use a fresh Pod CAS. A status update between this read and DELETE
            # conflicts instead of deleting a replacement or a restarted process.
            self.cutover.check_sources()
            self.cutover.check_management(management, management_process)
            require(self.gateway_stage(target, args.rollback) == {k: subject[k] for k in (
                'controller_uid', 'generation', 'revision', 'volume', 'rollback', 'target')},
                'Gateway controller or volume changed before deletion')
            pod = self.wal.get('pod', target)
            require(self.wal.gateway_pid1(target) == old_process['pid1']
                    and self.wal.process_status(pod, 'gateway') == fingerprint,
                    'old Gateway process changed before deletion')
            if drained:
                self.check_drained(target, backlog, before, sha, deleting=True)
            fresh_approval(approval, before['captured_at'], self.profile['takeover_approval_max_seconds'])
            delete_pod(self.profile['namespace'], pod)
        emit({'stage': 'delete', 'review': token, 'applied': args.apply is not None, 'pod_uid': fingerprint[0]})

    def history_path(self, before):
        sha = before['scope']['authority_sha256']
        require(SHA256.fullmatch(sha), 'invalid retained authority digest')
        return self.out / f'kind-permissions-authority-{sha}.json'

    def gateway_entry(self, target, *, staged=True):
        entry = self.window.get(target)
        require(entry, 'record and apply the pre-deletion gate for this ordinal first')
        subject = entry['subject']
        sha = subject['before_sha256']
        require(SHA256.fullmatch(sha), 'invalid retained observation digest')
        path = self.out / f'kind-takeover-before-{sha}.json'
        before, current_sha = self.retained_before(path)
        require(current_sha == sha and before['scope']['identity'] == self.cutover.identity
                and before['scope']['authority_key'] == self.cutover.key,
                'original holder observation or control epoch changed')
        if staged:
            require(not entry.get('pending_rollback'), 'resume the interrupted pending rollback first')
            require(all(subject[k] == v for k, v in self.gateway_stage(target, subject['rollback']).items()),
                    'original gated controller generation or volume changed')
        return entry, before, path

    def pending_gateway(self, obj, target, volume):
        consumers = self.consumers(volume)
        require(len(consumers) == 1, 'wait for a unique gated replacement using the original WAL PVC')
        pod = consumers[0]
        require(pod['metadata']['name'] == target and matches_owner(pod, 'StatefulSet', obj['metadata']['uid'])
                and not pod['metadata'].get('deletionTimestamp') and pod['status']['phase'] == 'Pending'
                and not pod['spec'].get('nodeName') and gate_state(pod['spec'])
                and not any(pod['status'].get(k) for k in (
                    'containerStatuses', 'initContainerStatuses', 'ephemeralContainerStatuses')),
                'expected an unscheduled and never-started Gateway replacement')
        volume_mount(pod['spec'], 'gateway', 'wal', '/var/lib/hiroute/wal')
        source = choose(pod['spec']['volumes'], 'wal')['persistentVolumeClaim']
        require(source['claimName'] == volume['claim'] and not source.get('readOnly')
                and launch_digest(pod['spec'], 'gateway') == launch_digest(obj['spec']['template']['spec'], 'gateway'),
                'the gated Pod launch or WAL mount differs from its controller')
        return pod

    def rollback_pending(self, args):
        target = args.target
        self.receiver(allow_static=True)
        entry, before, _ = self.gateway_entry(target, staged=False)
        original = entry['subject']
        require(not original['rollback'] and not entry.get('released_uid') and not entry.get('complete')
                and before['scope'] == self.cutover.takeover_scope()
                and before['management_container'] == self.cutover.management_pod()[1],
                'pending rollback needs the original control scope and a replacement that was never released')
        self.check_history(before)
        obj = self.controller('gateway')
        spec = obj['spec']['template']['spec']
        volume = self.anchored_volume(obj, target)
        pod = self.pending_gateway(obj, target, volume)
        uid = pod['metadata']['uid']
        require(volume == original['volume'] and uid != original['old_pod_uid'],
                'pending rollback is outside the original handover')
        generation = obj['metadata']['generation']
        progress = entry.get('pending_rollback')
        restage = generation == original['generation']
        if restage:
            self.check_peer(target)
        else:
            peer = next(name for name in PODS if name != target)
            if peer in self.window:
                self.completed_gateway(peer, require_fresh=False, staged=False)
            else:
                self.check_peer(target)
            require(progress and generation == original['generation'] + 1,
                    'Gateway generation changed outside the pending rollback')
        current = self.gateway_stage(target, not restage)
        pod_revision = pod['metadata']['labels']['controller-revision-hash']
        security = self.baseline['security']['gateway']
        if not restage and uid != progress['uid']:
            require(progress.get('delete_requested') and pod_revision == current['revision']
                    and matches_permissions(original_permissions(pod['spec'], 'gateway'), security),
                    'new Pending Pod does not belong to the reviewed rollback')
            restored = dict(entry, subject=dict(original, **current))
            restored.pop('pending_rollback')
            self.replace_window({target: restored})
            emit({'stage': 'rollback-pending', 'target': target, 'pending_uid': uid, 'result': 'restaged'})
            return
        require(pod_revision == original['revision'] and (not progress or uid == progress['uid'])
                and matches_permissions(original_permissions(pod['spec'], 'gateway'), hardened(security)),
                'old Pending Pod drifted from its original staged revision')
        subject = {'phase': 'rollback-pending', 'handover': original, 'controller': current,
                   'pending_uid': uid, 'step': 'restage' if restage else 'delete-pending'}
        approval, _ = self.approval(args, 'rollback-pending', subject, entry['delete_issued_at'])
        if approval is None:
            require(args.apply is None, 'pending rollback requires trusted fencing and storage approval')
            return

        def arm(label):
            entry.setdefault('pending_rollback', {'uid': uid})[label] = args.approval_sha256
            self.save_window()
            self.cutover.check_sources()
            fresh_approval(approval, entry['delete_issued_at'], self.profile['takeover_approval_max_seconds'])

        if restage:
            desired = template_permissions(spec, 'gateway', security, True)
            self.patch('restage-rollback', 'statefulset', obj, template_patch(spec, desired, 'gateway'), args.apply,
                       evidence=digest([subject, args.approval_sha256]), before_apply=lambda: arm('restage_requested'))
        else:
            token = review([subject, args.approval_sha256], args.apply)
            if args.apply is not None:
                arm('delete_requested')
                # Use the observed resourceVersion so any intervening scheduling or Pod change conflicts.
                delete_pod(self.profile['namespace'], pod)
            emit({'stage': 'rollback-pending', 'review': token, 'applied': args.apply is not None, 'pod_uid': uid})

    def ticket(self, target, rollback, args):
        management = target == 'management'
        role = 'management' if management else 'gateway'
        obj = self.controller(role)
        volume = self.anchored_volume(obj, target)
        meta = obj['metadata']
        require(obj['status'].get('observedGeneration') == meta['generation'],
                'wait for the controller to observe its latest generation')
        pending_uid = previous_uid = before_sha = None
        earliest = 0
        if management:
            require(not self.window or self.window.get('finished'),
                    'finish the Gateway permissions window before moving Management storage')
            require(obj['spec']['replicas'] == 0 and not obj['status'].get('replicas') and not self.consumers(volume),
                    'wait for Management to stop and release the original state PVC')
            self.cutover.read(stopped=True)
            require(self.cutover.key == self.cutover.v2, 'Management must retain its WAL v2 receiver')
        else:
            self.receiver(allow_static=True)
            self.check_peer(target)
            entry, before, _ = self.gateway_entry(target)
            require(not entry.get('complete') and entry['subject']['rollback'] == rollback
                    and before['scope'] == self.cutover.takeover_scope()
                    and before['management_container'] == self.cutover.management_pod()[1],
                    'stop evidence is outside the recorded direction, authority or Management process')
            self.check_history(before)
            wanted = self.baseline['security'][role]
            if not rollback:
                wanted = hardened(wanted)
            pod = self.pending_gateway(obj, target, volume)
            pending_uid = pod['metadata']['uid']
            require(pod['metadata']['labels']['controller-revision-hash'] == obj['status']['updateRevision']
                    and matches_permissions(original_permissions(pod['spec'], role), wanted),
                    'expected the unscheduled replacement from the current permissions template')
            previous_uid = before['holder']['pod_uid']
            require(pending_uid != previous_uid and entry.get('released_uid', pending_uid) == pending_uid,
                    'gated replacement differs from the recorded handover')
            before_sha = entry['subject']['before_sha256']
            earliest = entry['delete_issued_at']
        subject = {'phase': 'storage', 'target': target, 'namespace': self.profile['namespace'],
                   'context': self.profile['context'], 'rollback': rollback, 'volume': volume,
                   'root_original': self.baseline['roots'][target][:3],
                   'root_identity': self.baseline['roots'][target][3:],
                   'original_fs_group': (self.baseline['security'][role]['pod'] or {}).get('fsGroup'),
                   'scope': self.cutover.takeover_scope(), 'controller_uid': meta['uid'], 'generation': meta['generation'],
                   'pending_uid': pending_uid, 'previous_holder_uid': previous_uid, 'before_sha256': before_sha}
        approval, _ = self.approval(args, 'storage', subject, earliest)
        if approval is not None:
            return dict(subject, schema=2, approval_sha256=args.approval_sha256, expires_at=approval['expires_at'])
        return None

    def release(self, target, receipt, args):
        recorded = receipt['ticket']
        require(type(receipt['entries']) is int and receipt['entries'] > 0
                and SHA256.fullmatch(receipt['verified']), 'invalid storage receipt')
        require(args.approval_file and args.approval_sha256, 'release requires the trusted storage approval')
        fresh = self.ticket(target, recorded['rollback'], args)
        require(fresh == recorded and time.time() < fresh['expires_at'],
                'storage receipt does not match the currently fenced target or has expired')

        def arm_release():
            if target != 'management':
                # Record the only UID that can proceed even if the API reply is lost.
                self.window[target]['released_uid'] = fresh['pending_uid']
                self.save_window()
                self.gateway_entry(target)
            self.cutover.check_sources()
            require(time.time() < fresh['expires_at'], 'storage approval expired before release')

        if target == 'management':
            role = 'management'
            obj = self.controller(role)
            spec = obj['spec']['template']['spec']
            require(obj['metadata']['generation'] == fresh['generation'] and obj['spec']['replicas'] == 0,
                    'Management controller changed during release')
            desired = template_permissions(spec, role, self.baseline['security'][role], fresh['rollback'])
            operations = template_patch(spec, desired, role)
            operations.append({'op': 'replace', 'path': '/spec/replicas', 'value': 1})
            self.patch('release', 'deployment', obj, operations, args.apply,
                       evidence=digest(receipt), before_apply=arm_release)
        else:
            pod = self.wal.get('pod', target)
            require(pod['metadata']['uid'] == fresh['pending_uid'] and gate_state(pod['spec'])
                    and not pod['metadata'].get('deletionTimestamp') and not pod['spec'].get('nodeName'),
                    'Gateway replacement changed during release')
            self.patch('release', 'pod', pod,
                       [{'op': 'test', 'path': '/spec/schedulingGates', 'value': [{'name': GATE}]},
                        {'op': 'remove', 'path': '/spec/schedulingGates/0'}], args.apply,
                       evidence=digest(receipt), before_apply=arm_release)

    def verify(self, target, rollback):
        management = target == 'management'
        self.receiver(allow_static=not management)
        role = 'management' if management else 'gateway'
        controller = self.controller(role)
        volume = self.anchored_volume(controller, target)
        pod = (self.cutover.management_pod()[0] if management
               else self.registered_gateway(target, require_pointer=not rollback))
        require(pod['spec']['nodeName'] == volume['node']
                and [p['metadata']['uid'] for p in self.consumers(volume)] == [pod['metadata']['uid']],
                'running Pod is not the unique consumer on the pinned node')
        original = self.baseline['security'][role]
        expected = original if rollback else hardened(original)
        require(matches_permissions(original_permissions(pod['spec'], role), expected),
                'running Pod has unexpected permissions')
        ignore_pointer = not management and rollback and self.cutover.key == self.cutover.v1
        require(launch_digest(pod['spec'], role, ignore_wal_pointer=ignore_pointer)
                == launch_digest(controller['spec']['template']['spec'], role, ignore_wal_pointer=ignore_pointer),
                'running release and controller launch settings differ')
        self.probe(pod, role, root=rollback, volume=volume)
        return pod

    def replacement(self, target, entry, observed):
        holder, fingerprint, _, _ = observed
        pod = self.wal.get('pod', target)
        volume = entry['subject']['volume']
        require(entry.get('released_uid') == holder['pod_uid'] == fingerprint[0]
                and self.wal.process_status(pod, 'gateway') == fingerprint
                and not gate_state(pod['spec']) and pod['spec']['nodeName'] == volume['node']
                and pod['metadata']['labels']['controller-revision-hash'] == entry['subject']['revision'],
                'Gateway is not the released replacement on the original node and revision')
        original = self.baseline['security']['gateway']
        rollback = entry['subject']['rollback']
        require(matches_permissions(original_permissions(pod['spec'], 'gateway'),
                                    original if rollback else hardened(original))
                and self.root_metadata(pod, 'gateway')[3:] == self.baseline['roots'][target][3:],
                'replacement permissions or physical WAL mount changed')
        return pod

    def register(self, args):
        self.cutover.read()
        self.controller('management')
        target = args.target
        self.check_peer(target)
        entry, before, path = self.gateway_entry(target)
        self.check_history(before)
        observed = self.cutover.gateway(target, pointer=True)
        self.replacement(target, entry, observed)
        holder, _, _, _ = observed
        mounts, _, _, _ = self.cutover.active_bindings()
        old, volume = mounts[target]['holder'], mounts[target]['volume']
        takeover = (args.before_file, args.takeover_file, args.takeover_sha256)
        if old != holder:
            require(all(takeover) and args.before_file.resolve() == path and old == before['holder'],
                    'provide the recorded --before-file and the trusted WAL takeover approval and SHA-256')
            require(self.cutover.management_pod()[1] == before['management_container'],
                    'Management changed before holder registration')
            authorize = self.cutover.review_takeover(args)
            authorize(volume, old, *observed)
        else:
            require(not any(takeover), 'holder already published; resume receiver reload or same-Pod registration')
            authorize = None
        token = review([entry['subject'], self.cutover.takeover_scope(), observed, args.takeover_sha256], args.apply)
        apply = args.apply is not None
        if apply:
            self.gateway_entry(target)
            require(self.cutover.gateway(target, pointer=True) == observed,
                    'replacement process changed before WAL publication')
        if self.cutover.key == self.cutover.v1:
            self.cutover.register_static(SimpleNamespace(pod=target, apply=apply, before_file=args.before_file,
                                                         takeover_file=args.takeover_file,
                                                         takeover_sha256=args.takeover_sha256))
        else:
            self.cutover.reconcile_live(apply=apply, authorize=authorize)
        emit({'stage': 'permissions-register', 'review': token, 'applied': apply})

    def check_history(self, before):
        scope = before['scope']
        current = self.cutover.takeover_scope()
        require(all(current[k] == v for k, v in scope.items() if k != 'authority_sha256'),
                'control scope or synchronization configuration changed during permissions cutover')
        raw = self.wal.private_input(self.history_path(before), self.wal.MAX_PROJECTION_BYTES,
                                     'retained pre-deletion authority')
        require(hashlib.sha256(raw).hexdigest() == scope['authority_sha256'], 'retained authority bytes changed')
        key = self.cutover.key
        _, _, prior, _, old_revoked = self.wal.live_snapshot({'data': {key: raw.decode()}}, self.cutover.epoch,
                                                            key == self.cutover.v1, key)
        _, current_bindings, _, revoked = self.cutover.active_bindings()
        require(all(current_bindings.get(k) == v for k, v in prior.items()) and old_revoked == revoked,
                'active authority lost historical producer coordinates or changed revocations')

    def ack(self, target, request_id, receipt_id, historical):
        from enterprise_wal_kind import digest as wal_digest, encode as wal_encode

        self.cutover.ack(SimpleNamespace(pod=target, request_id=request_id, receipt_id=receipt_id,
                                        current=not historical, historical=historical))
        sha = wal_digest(wal_encode([request_id, receipt_id]))
        return private_json(self.out / f'{target}.kind-ack-{sha}.json')

    def complete(self, args):
        from enterprise_wal_kind import registration_evidence

        target = args.target
        self.receiver(allow_static=True)
        entry, before, _ = self.gateway_entry(target)
        management, container, revision = self.cutover.receiver()
        require(container != before['management_container'], 'wait for the receiver and Tier 2 holder reload')
        observed = self.cutover.current_gateway(target)
        pod = self.replacement(target, entry, observed)
        self.probe(pod, 'gateway', root=entry['subject']['rollback'], volume=entry['subject']['volume'])
        self.check_history(before)
        backlog = entry['backlog']
        drained = backlog.get('schema') == DRAINED
        if drained:
            require(not args.historical_receipt_id, 'drained handover has no historical request receipt')
            self.check_drained(target, backlog, before, entry['subject']['before_sha256'], deleting=False)
        else:
            require(args.historical_receipt_id and args.request_id != backlog['request_id']
                    and args.receipt_id != args.historical_receipt_id,
                    'current and historical ACK must use distinct request and receipt IDs')
        current = self.ack(target, args.request_id, args.receipt_id, False)
        historical = None
        if not drained:
            historical = self.ack(target, backlog['request_id'], args.historical_receipt_id, True)
            require(historical['producer_epoch'] == backlog['producer_epoch']
                    and historical['max_sequence'] == backlog['sequence'],
                    'historical ACK is outside the reviewed pre-deletion backlog')
        _, fingerprint, process, producers = observed
        require(all((ack['pod_uid'], ack['process_epoch'], ack['claim_uid'], ack['revision'])
                    == (fingerprint[0], process[0], entry['subject']['volume']['claim_uid'], revision)
                    for ack in (current, historical) if ack is not None)
                and self.cutover.current_gateway(target) == observed,
                'Gateway process, volume or receiver revision changed during ACK verification')
        self.cutover.check_management(management, container)
        self.cutover.check_sources()
        tier2 = self.cutover.sync.get('tier2')
        subject = {'phase': 'complete', 'handover': entry['subject'], 'scope': self.cutover.takeover_scope(),
                   'gateway': registration_evidence(fingerprint, process, producers),
                   'management_container': container, 'tier2': ('managed' if tier2 and tier2.get('managed_capture')
                                                                else 'static' if tier2 else 'disabled'),
                   'current_ack': ack_facts(current), 'historical_ack': ack_facts(historical) if historical else None,
                   'drained_evidence_sha256': digest(backlog) if drained else None}
        approval, _ = self.approval(args, 'complete', subject, entry['delete_issued_at'])
        if approval is not None:
            self.cutover.check_sources()
            self.cutover.check_management(management, container)
            require(self.cutover.current_gateway(target) == observed, 'Gateway changed before recording completion')
            fresh_approval(approval, entry['delete_issued_at'], self.profile['takeover_approval_max_seconds'])
            entry['complete'] = {'subject': subject, 'file': str(args.approval_file.absolute()),
                                 'sha256': args.approval_sha256}
            self.save_window()
            emit({'stage': 'complete', 'target': target, 'pod_uid': fingerprint[0]})

    def completed_gateway(self, target, *, require_fresh, staged=True):
        from enterprise_wal_kind import registration_evidence

        entry, before, _ = self.gateway_entry(target, staged=staged)
        proof = entry.get('complete')
        require(proof, 'complete the previous ordinal with receiver, Tier 2 and durable ACK evidence first')
        observed = self.cutover.current_gateway(target)
        self.replacement(target, entry, observed)
        require(registration_evidence(*observed[1:]) == proof['subject']['gateway'],
                'completed Gateway process changed; refresh its registration and ACK evidence')
        self.check_history(before)
        if require_fresh:
            operator_approval(self.wal, 'complete', proof['subject'], Path(proof['file']), proof['sha256'],
                              entry['delete_issued_at'], self.profile['takeover_approval_max_seconds'])
        return proof['subject']

    def finish(self, rollback, supplied):
        obj = self.controller('gateway')
        spec = obj['spec']['template']['spec']
        original = self.baseline['security']['gateway']
        expected = original if rollback else hardened(original)
        require(matches_permissions(original_permissions(spec, 'gateway'), expected),
                'Gateway template does not match the direction being finalized')
        gated = gate_state(spec)
        generation = obj['metadata']['generation']
        intent = self.window.get('finish')
        if not gated and self.window.get('finished'):
            emit({'stage': 'finish', 'result': 'unchanged'})
            return
        if not gated and self.window:
            require(intent and generation == intent['generation'] + 1 and rollback == intent['rollback'],
                    'Gateway template gate disappeared outside the reviewed finish')
        for target in PODS:
            pod = self.verify(target, rollback)
            if target in self.window:
                self.completed_gateway(target, require_fresh=gated, staged=gated)
            else:
                original_uid = self.baseline.get('pods', {}).get(target)
                require(rollback and original_uid == pod['metadata']['uid'],
                        'finish requires verified handover evidence for each replaced ordinal')
        if not gated:
            if intent:
                self.window['finished'] = True
                self.save_window()
            emit({'stage': 'finish', 'result': 'unchanged'})
            return
        desired = dict(spec)
        desired.pop('schedulingGates')

        def arm_finish():
            self.window['finish'] = {'generation': generation, 'rollback': rollback}
            self.save_window()

        self.patch('finish', 'statefulset', obj, template_patch(spec, desired, 'gateway'), supplied,
                   evidence=digest(self.window), before_apply=arm_finish)
        if supplied is not None:
            self.window['finished'] = True
            self.save_window()


def storage_path(value, uid, namespace, claim):
    path = Path(value)
    base = 'pvc-' + uid
    return (bool(re.fullmatch(r'[a-f0-9-]{36}', uid))
            and path.is_absolute() and path.as_posix() == value and '..' not in path.parts
            and len(path.parts) >= 3 and path.name in (base, f'{base}_{namespace}_{claim}'))


def nested_mounts(path):
    # st_dev alone cannot detect a bind mount from the same filesystem.
    with open('/proc/self/mountinfo', encoding='utf-8', errors='surrogateescape') as stream:
        for line in stream:
            escaped = line.split()[4]
            mount = re.sub(r'\\([0-7]{3})', lambda m: chr(int(m[1], 8)), escaped)
            if mount.startswith(str(path) + '/'):
                return True
    return False


@contextlib.contextmanager
def opened(parent, name, *, directory):
    flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK
    if directory:
        flags |= os.O_DIRECTORY
    fd = os.open(name, flags, dir_fd=parent)
    try:
        yield fd
    finally:
        os.close(fd)


def mode_identity(meta):
    return [meta.st_dev, meta.st_ino, stat.S_IFMT(meta.st_mode),
            meta.st_uid, meta.st_gid, stat.S_IMODE(meta.st_mode), meta.st_size, meta.st_mtime_ns, meta.st_nlink]


class Storage:
    """Plan and recheck metadata by inode on a stopped, operator-fenced PVC."""

    def __init__(self, ticket, root):
        self.ticket = ticket
        self.root = root
        self.device = os.fstat(root).st_dev
        self.management = ticket['target'] == 'management'
        self.owner = 0 if ticket['rollback'] else UID
        # OnRootMismatch checks root group rwx + setgid for local volumes. When
        # it matches, kubelet leaves the private children alone. The in-tree
        # kind hostPath plugin leaves ownership alone, so its root stays 0700.
        if ticket['rollback']:
            self.root_owner, self.root_group, _ = ticket['root_original']
            use_group = ticket['volume']['backend'] == 'local' and ticket['original_fs_group'] is not None
            self.root_mode = 0o2770 if use_group else 0o700
        else:
            self.root_owner = self.root_group = UID
            self.root_mode = 0o2770 if ticket['volume']['backend'] == 'local' else 0o700

    def inventory(self):
        result = []
        self.scan(self.root, (), result)
        return result

    def scan(self, fd, parts, result):
        meta = os.fstat(fd)
        is_dir = stat.S_ISDIR(meta.st_mode)
        require(meta.st_dev == self.device and (is_dir or (stat.S_ISREG(meta.st_mode) and meta.st_nlink == 1)),
                'unexpected filesystem, inode type or hard link in application storage')
        require(not set(os.listxattr(fd)) & {'system.posix_acl_access', 'system.posix_acl_default',
                                            'security.capability'},
                'ACL or file capability requires storage owner review')
        mode = stat.S_IMODE(meta.st_mode)
        require(not mode & (stat.S_ISUID | stat.S_ISVTX) and (is_dir or not mode & stat.S_ISGID)
                and (mode & 0o700 == 0o700 if is_dir else mode & 0o400),
                'unsupported owner mode in application storage')
        if parts:
            require(meta.st_uid in (0, UID) and meta.st_gid in (0, UID),
                    'unexpected owner in application storage')
            after = [self.owner, self.owner, mode & 0o700]
        else:
            old_uid, old_gid, _ = self.ticket['root_original']
            require(meta.st_uid in (old_uid, UID) and meta.st_gid in (old_gid, UID),
                    'PVC root owner differs from the original or target')
            after = [self.root_owner, self.root_group, self.root_mode]
        result.append((parts, mode_identity(meta), after))
        if not is_dir:
            return
        names = sorted(os.listdir(fd))
        if not parts:
            required = STATE_DIRS if self.management else {'records'}
            require(required <= set(names), 'expected existing application data directories')
        if parts == ('runtime',) and self.management:
            checkpoint = 'wal-authority-checkpoint.json'
            require(checkpoint in names and os.stat(checkpoint, dir_fd=fd, follow_symlinks=False).st_size > 0,
                    'accepted WAL v2 checkpoint is missing or empty')
        if parts == ('records',) and not self.management:
            require('writer.lock' in names and any(PRODUCER_FILE.fullmatch(name) for name in names),
                    'original WAL writer lock or producer registration is missing')
        for name in names:
            mode = os.stat(name, dir_fd=fd, follow_symlinks=False).st_mode
            is_child_dir = stat.S_ISDIR(mode)
            if not parts:
                if self.management:
                    allowed = name in (STATE_DIRS if is_child_dir else STATE_FILES)
                else:
                    allowed = name == 'records' if is_child_dir else WAL_ROOT_FILE.fullmatch(name)
                require(allowed, 'unexpected entry at the PVC root')
            elif not self.management:
                require(not is_child_dir and WAL_FILE.fullmatch(name), 'unexpected entry in WAL records')
            elif parts == ('runtime',) and name == 'wal-authority-checkpoint.json':
                require(not is_child_dir, 'expected WAL v2 checkpoint file')
            require(is_child_dir or stat.S_ISREG(mode), 'symlink or special file in application storage')
            with opened(fd, name, directory=is_child_dir) as child:
                meta_child = os.fstat(child)
                require(stat.S_IFMT(mode) == stat.S_IFMT(meta_child.st_mode), 'storage entry type changed')
                self.scan(child, (*parts, name), result)

    def migrate(self, plan):
        # The inventory is checked before any mutation. Each named inode is
        # opened without following links and checked again at the write.
        for parts, before, after in reversed(plan):
            if before[3:6] == after:
                continue
            with contextlib.ExitStack() as stack:
                fd = self.root
                for index, name in enumerate(parts):
                    directory = index < len(parts) - 1 or before[2] == stat.S_IFDIR
                    fd = stack.enter_context(opened(fd, name, directory=directory))
                require(mode_identity(os.fstat(fd)) == before, 'storage inode changed after inventory')
                if before[3:5] != after[:2]:
                    os.fchown(fd, *after[:2])
                os.fchmod(fd, after[2])
                os.fsync(fd)


def storage(args):
    require(sys.platform == 'linux' and os.geteuid() == 0, 'storage requires the trusted Linux node operator')
    ticket = private_json(args.ticket)
    volume = ticket['volume']
    require(ticket['schema'] == 2 and ticket['phase'] == 'storage' and ticket['target'] in ('management', *PODS)
            and type(ticket['rollback']) is bool
            and SHA256.fullmatch(ticket['approval_sha256']) and type(ticket['expires_at']) is int
            and volume['backend'] in ('hostPath', 'local') and volume['node'] == socket.gethostname()
            and storage_path(volume['path'], volume['claim_uid'], ticket['namespace'], volume['claim']),
            'ticket does not match this node-local volume')
    require(time.time() < ticket['expires_at'], 'storage ticket expired')
    path = Path(volume['path'])
    require(path.resolve(strict=True) == path and not nested_mounts(path), 'PVC path has an alias or nested mount')
    with opened(None, path, directory=True) as fd, contextlib.ExitStack() as locks:
        # Private maintenance lock on the actual directory, without a PVC file.
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        root = os.fstat(fd)
        require([root.st_dev, root.st_ino] == ticket['root_identity'],
                'physical PVC root differs from the original Pod mount')
        if ticket['target'] in PODS:
            records = locks.enter_context(opened(fd, 'records', directory=True))
            writer = locks.enter_context(opened(records, 'writer.lock', directory=False))
            writer_meta = os.fstat(writer)
            require(stat.S_ISREG(writer_meta.st_mode) and writer_meta.st_nlink == 1,
                    'expected the original WAL writer lock file')
            try:
                fcntl.flock(writer, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError as error:
                raise MigrationError('old WAL writer still owns the original volume') from error
        tool = Storage(ticket, fd)
        plan = tool.inventory()
        token = review([ticket, plan], args.apply)
        result = {'review': token, 'entries': len(plan),
                  'changes': sum(before[3:6] != after for _, before, after in plan)}
        if args.apply is not None:
            require(time.time() < ticket['expires_at'], 'storage ticket expired before mutation')
            tool.migrate(plan)
            after = tool.inventory()
            require([(p, i[:3], i[6:], intended) for p, i, intended in plan]
                    == [(p, i[:3], i[6:], i[3:6]) for p, i, _ in after],
                    'volume contents, inode identity or expected permissions changed')
            emit({'ticket': ticket, 'entries': len(after), 'verified': digest(after)})
        else:
            emit(result)


def run(args):
    if args.command == 'storage':
        storage(args)
        return
    wal = load_wal()
    try:
        run_cluster(args, Cluster(wal))
    except wal.RegistrationError as error:
        raise MigrationError('WAL precondition failed; inspect the existing WAL receiver workflow') from error


def run_cluster(args, cluster):
    # Use the existing local kind locks and require the watcher to be stopped.
    with cluster.cutover.lock('kind-watch.lock'), cluster.cutover.lock('kind-operation.lock'):
        cluster.load_state()
        if args.command == 'baseline':
            cluster.establish(args.apply)
            return
        require(cluster.baseline, 'save the original permissions baseline first')
        if args.command == 'stage':
            cluster.stage(args.role, args.rollback, args.apply)
        elif args.command == 'delete':
            cluster.delete_gateway(args)
        elif args.command == 'rollback-pending':
            cluster.rollback_pending(args)
        elif args.command == 'ticket':
            ticket = cluster.ticket(args.target, args.rollback, args)
            if ticket is not None:
                emit(ticket)
        elif args.command == 'release':
            raw = cluster.wal.private_input(args.receipt, 65536, 'node storage receipt')
            require(hashlib.sha256(raw).hexdigest() == args.receipt_sha256,
                    'storage receipt differs from the trusted node receipt SHA-256')
            cluster.release(args.target, json.loads(raw, object_pairs_hook=unique), args)
        elif args.command == 'register':
            cluster.register(args)
        elif args.command == 'complete':
            cluster.complete(args)
        elif args.command == 'verify':
            pod = cluster.verify(args.target, args.rollback)
            emit({'stage': 'verify', 'target': args.target, 'pod_uid': pod['metadata']['uid']})
        else:
            cluster.finish(args.rollback, args.apply)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest='command', required=True)
    baseline = commands.add_parser('baseline', help='inspect and anchor the original workloads and volumes')
    stage = commands.add_parser('stage', help='stop Management or stage a gated Gateway template')
    stage.add_argument('role', choices=COMPONENTS)
    delete = commands.add_parser('delete', help='review and CAS-delete one observed old Gateway Pod')
    delete.add_argument('--before-file', required=True, type=Path)
    pending = commands.add_parser('rollback-pending', help='retarget one never-released Gateway to the original permissions')
    ticket = commands.add_parser('ticket', help='read a private transfer ticket after trusted fencing')
    move = commands.add_parser('storage', help='preview/apply ownership on the fenced Linux node')
    move.add_argument('--ticket', required=True, type=Path)
    release = commands.add_parser('release', help='CAS-resume Management or release one Gateway scheduling gate')
    release.add_argument('--receipt', required=True, type=Path)
    release.add_argument('--receipt-sha256', required=True, help='SHA-256 from the trusted Linux node operator')
    register = commands.add_parser('register', help='publish one released holder through the current WAL mode')
    register.add_argument('--before-file', type=Path, help='retained old-holder observation')
    register.add_argument('--takeover-file', type=Path, help='reviewed local-kind WAL takeover approval')
    register.add_argument('--takeover-sha256', help='SHA-256 from the trusted WAL approval channel')
    complete = commands.add_parser('complete', help='verify durable ACK and trusted Tier 2 before proceeding')
    complete.add_argument('--request-id', required=True, help='new logical request on this Gateway')
    complete.add_argument('--receipt-id', required=True, help='durable receipt for the new logical request')
    complete.add_argument('--historical-receipt-id', help='required only for a reviewed unacknowledged old request')
    verify = commands.add_parser('verify', help='check the live process, PVC and WAL v2 authority')
    finish = commands.add_parser('finish', help='remove the temporary gate from the Gateway template')
    for command in (ticket, release, verify):
        command.add_argument('target', choices=('management', *PODS))
    for command in (delete, pending, register, complete):
        command.add_argument('target', choices=PODS)
    for command in (delete, pending, ticket, release, complete):
        command.add_argument('--approval-file', type=Path, help='approval and adjacent operator records')
        command.add_argument('--approval-sha256', help='approval SHA-256 from the trusted operator channel')
    for command in (stage, delete, ticket, verify, finish):
        command.add_argument('--rollback', action='store_true', help='use the anchored original permissions')
    for command in (baseline, stage, delete, pending, move, release, register, finish):
        command.add_argument('--apply', metavar='REVIEW_SHA256', help='apply the exact reviewed preview')
    args = parser.parse_args()
    try:
        run(args)
    except MigrationError as error:
        parser.exit(1, f'kind permissions: {error}\n')
    except (OSError, ValueError, IndexError, KeyError, TypeError, StopIteration, AttributeError):
        parser.exit(1, 'kind permissions: unavailable, unsafe or unexpected input; re-read state\n')


if __name__ == '__main__':
    main()
