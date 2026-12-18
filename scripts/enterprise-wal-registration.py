#!/usr/bin/env python3
"""Discover the WAL origin, verify ACKs, and reconcile trusted WAL authority.

Only reconcile/watch with --apply can CAS-update the existing WAL ConfigMap.
See docs/enterprise-wal-registration.zh-CN.md for deployment and recovery.
"""
import argparse
import base64
import hashlib
import json
import os
import re
import stat
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import NamedTuple


WAL_DIRECTORY = '/var/lib/hiroute/wal/records'
AUTHORITY_KEY = 'wal-authority.json'
LIVE_AUTHORITY_KEY = 'wal-authority-v2.json'
AUTHORITY_DIRECTORY = '/run/authority/'
AUTHORITY_PATH = AUTHORITY_DIRECTORY + AUTHORITY_KEY
AUTHORITY_CONFIGMAP = 'hiroute-wal-authority'
SCHEMA = 'hiroute.management-wal-registrations/v1'
LIVE_SCHEMA = 'hiroute.management-wal-registrations/v2'
CURRENT_PRODUCER = '/var/lib/hiroute/wal/current-producer.json'
STREAMS = {'execution_fact', 'run_relation', 'native_continuation'}
MAX_PROJECTION_BYTES = 1024 * 1024


class ManagementLayout(NamedTuple):
    selector: str = 'app.kubernetes.io/name=hiroute-management'
    runtime_config: str = '/run/pg-config/runtime.json'
    authority_volume: str = 'wal-authority'
    expected_pod: str = ''


DEFAULT_LAYOUT = ManagementLayout()


class RegistrationError(Exception):
    """Discovery, validation or evidence preparation failed."""


def require(condition, message):
    if not condition:
        raise RegistrationError(message)


def evidence_directory():
    out = Path(os.environ['WAL_EVIDENCE'])
    try:
        metadata = os.lstat(out)
    except OSError as error:
        raise RegistrationError(f'cannot inspect WAL_EVIDENCE: {error.strerror}') from error
    require(stat.S_ISDIR(metadata.st_mode),
            'WAL_EVIDENCE must be an existing directory, with no symlink at that path')
    require(metadata.st_uid == os.geteuid(), 'WAL_EVIDENCE must be owned by the effective user')
    require((metadata.st_mode & 0o077) == 0, 'WAL_EVIDENCE must deny group and other access (use 0700)')
    return out


def atomic_write(path, data):
    temporary = None
    try:
        with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as stream:
            temporary = Path(stream.name)
            stream.write(data)
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(temporary, path)
        temporary = None
    finally:
        if temporary is not None:
            temporary.unlink(missing_ok=True)


def save_json(path, value, *, ensure_ascii=True):
    atomic_write(path, (json.dumps(value, indent=2, ensure_ascii=ensure_ascii) + '\n').encode())


def parse_json(raw, source, expected=dict):
    try:
        value = json.loads(raw)
    except (TypeError, ValueError) as error:
        raise RegistrationError(f'{source}: invalid or missing JSON: {error}') from error
    require(isinstance(value, expected), f'{source}: expected JSON {expected.__name__}')
    return value


def load_json(path, expected=dict):
    return parse_json(path.read_bytes(), path.name, expected)


def kube(args):
    command = ['kubectl', '--context', os.environ['KUBE_CONTEXT'], '-n', os.environ['NS'], *args]
    operation = ' '.join(args)
    try:
        return subprocess.check_output(command, stderr=subprocess.PIPE, timeout=45)
    except (subprocess.CalledProcessError, subprocess.TimeoutExpired) as error:
        if args[0] == 'patch':
            raise RegistrationError(f'Kubernetes {args[1]} {args[2]} patch failed; check permissions and re-read state') from error
        stderr = (error.stderr or b'').decode(errors='replace').strip() or '(empty)'
        reason = (f'exit {error.returncode}' if isinstance(error, subprocess.CalledProcessError)
                  else f'timed out after {error.timeout}s')
        raise RegistrationError(f'kubectl {operation}: {reason}; stderr: {stderr}') from error
    except OSError as error:
        raise RegistrationError(f'kubectl {operation}: {error}') from error


def kube_json(args):
    return parse_json(kube(args), 'kubectl ' + ' '.join(args))


def get(kind, name):
    return kube_json(['get', kind, name, '-o', 'json'])


def named(items, name):
    return next((item for item in items or [] if item.get('name') == name), {})


def process_status(pod, container, *, require_ready=True):
    metadata = pod.get('metadata') or {}
    label = f'Pod {metadata.get("name", "<unknown>")} container {container}'
    state = named((pod.get('status') or {}).get('containerStatuses'), container)
    if require_ready:
        require(not metadata.get('deletionTimestamp'), f'{label}: Pod is terminating')
        require(state.get('ready') is True, f'{label}: container is not ready')
    uid, container_id, restarts = metadata.get('uid'), state.get('containerID'), state.get('restartCount')
    require(uid and container_id and type(restarts) is int, f'{label}: missing process identity')
    return [uid, container_id, restarts]


def management_epoch(workspace, *, layout=DEFAULT_LAYOUT):
    pods = kube_json(['get', 'pods', '-l', layout.selector, '-o', 'json']).get('items') or []
    require(len(pods) == 1, f'expected exactly one Management Pod, found {len(pods)}')
    before = process_status(pods[0], 'management')
    name = (pods[0].get('metadata') or {}).get('name')
    require(name, 'Management Pod is missing its name')
    require(not layout.expected_pod or name == layout.expected_pod, 'unexpected Management Pod')
    raw = kube(['exec', name, '-c', 'management', '--',
        '/usr/local/bin/hiroute-management-db', '--config', layout.runtime_config,
        'gateway-epoch', '--workspace', workspace])
    require(process_status(get('pod', name), 'management') == before,
            f'Management Pod {name}: process changed during gateway-epoch')
    epoch = parse_json(raw, 'gateway-epoch')
    require(epoch.get('workspace_id') == workspace and epoch.get('recovery_ready') is True,
            'gateway-epoch: wrong workspace or recovery is not ready')
    control_epoch = epoch.get('control_epoch')
    require(isinstance(control_epoch, str) and control_epoch, 'gateway-epoch: missing control epoch')
    return raw, epoch


def management_deployment_spec(deployment, *, replicas=1):
    spec = deployment.get('spec') or {}
    require(spec.get('replicas') == replicas and (spec.get('strategy') or {}).get('type') == 'Recreate',
            f'Management Deployment must use {replicas} replica(s) and the Recreate strategy')
    return spec


def gateway_mount(name, pod, controller_uid, workspace, all_pods):
    fingerprint = process_status(pod, 'gateway')
    pod_uid = fingerprint[0]
    pod_spec = pod.get('spec') or {}
    require(pod_spec.get('serviceAccountName') == 'hiroute-gateway',
            f'{name}: expected hiroute-gateway service account')
    require(any(ref.get('controller') and ref.get('kind') == 'StatefulSet'
                and ref.get('uid') == controller_uid
                for ref in (pod.get('metadata') or {}).get('ownerReferences') or []),
            f'{name}: controller does not match the Gateway StatefulSet')
    container = named(pod_spec.get('containers'), 'gateway')
    args = container.get('args') or []
    for flag, expected in [('--wal-directory', WAL_DIRECTORY), ('--sync-workspace', workspace)]:
        index = args.index(flag) + 1 if flag in args else len(args)
        require(args[index:index + 1] == [expected],
                f'{name}: expected {flag} {expected}')
    mount = named(container.get('volumeMounts'), 'wal')
    require(mount.get('mountPath') == '/var/lib/hiroute/wal' and not mount.get('readOnly')
            and not mount.get('subPath') and not mount.get('subPathExpr'),
            f'{name}: expected a WAL mount at /var/lib/hiroute/wal without a subPath')
    volume = named(pod_spec.get('volumes'), 'wal')
    claim_name = (volume.get('persistentVolumeClaim') or {}).get('claimName')
    require(claim_name == 'wal-' + name, f'{name}: unexpected WAL PVC name {claim_name}')
    claim = get('pvc', claim_name)
    require((claim.get('status') or {}).get('phase') == 'Bound'
            and not (claim.get('metadata') or {}).get('deletionTimestamp'), f'{claim_name}: PVC is not Bound or is terminating')
    claim_uid = (claim.get('metadata') or {}).get('uid')
    require(claim_uid, f'{claim_name}: missing PVC UID')
    # Reject other visible nonterminal Pods referencing this claim, even if Pending.
    for other in all_pods:
        if (other.get('metadata') or {}).get('uid') == pod_uid:
            continue
        if (other.get('status') or {}).get('phase') in ['Succeeded', 'Failed']:
            continue
        require(not any((v.get('persistentVolumeClaim') or {}).get('claimName') == claim_name
            for v in (other.get('spec') or {}).get('volumes') or []),
            f'{claim_name}: another Pod references WAL PVC')
    return fingerprint, claim_name, claim_uid, claim


def producer_coordinates(name, filename, raw):
    require(len(raw) <= 65536 and filename == 'producer-' + hashlib.sha256(raw).hexdigest() + '.json',
            f'{name}: producer path, size or SHA-256 mismatch')
    registration = parse_json(raw, f'{name} producer registration')
    require(registration.get('schema_version') == 'hiroute.gateway.tier1-producers/v1'
            and registration.get('possible_tail_gap') is True,
            f'{name}: unexpected producer registration schema or missing possible_tail_gap')
    identities = registration.get('identities') or []
    require(len(identities) == 3 and {i.get('channel') for i in identities} == STREAMS,
            f'{name}: expected all three producer channels')
    fields = ['producer_epoch', 'producer_id', 'stream_id']
    for identity in identities:
        require(all(isinstance(identity.get(field), str) and identity[field] for field in fields),
                f'{name}: incomplete producer identity for {identity.get("channel")}')
    return [dict({field: i[field] for field in fields}, stream=i['channel']) for i in identities]


def capture():
    out = evidence_directory()
    require(not any(out.iterdir()), 'capture requires an empty evidence directory; retain previous evidence')
    ns, workspace = os.environ['NS'], os.environ['WORKSPACE']

    cm = get('configmap', 'hiroute-management-config')
    save_json(out / 'management-config.before.json', cm, ensure_ascii=False)
    sync = parse_json((cm.get('data') or {}).get('sync.json'), 'Management ConfigMap sync.json')
    require('usage_authority_file' not in sync, 'existing authority: use retention/update procedure')
    require(sync.get('gateway_namespace') == ns and sync.get('gateway_service_account') == 'hiroute-gateway',
            'Management ConfigMap sync.json: Gateway namespace or service account does not match')
    deployment = get('deployment', 'hiroute-management')
    save_json(out / 'management-deployment.before.json', deployment, ensure_ascii=False)
    management_deployment_spec(deployment)
    epoch_raw, epoch = management_epoch(workspace)
    atomic_write(out / 'epoch.json', epoch_raw)

    controller = get('statefulset', 'hiroute-gateway')
    save_json(out / 'gateway-statefulset.json', controller, ensure_ascii=False)
    controller_uid = (controller.get('metadata') or {}).get('uid')
    require(controller_uid and (controller.get('spec') or {}).get('replicas') == 2,
            'Gateway StatefulSet must have a UID and exactly two replicas')
    authority = {'schema': SCHEMA,
        'workspace_id': workspace, 'control_epoch': epoch['control_epoch'],
        'mounts': [], 'producers': []}
    proof, claims, coordinates = [], set(), set()
    all_pods = kube_json(['get', 'pods', '-o', 'json']).get('items') or []
    for name in ['hiroute-gateway-0', 'hiroute-gateway-1']:
        pod = get('pod', name)
        save_json(out / (name + '.pod.json'), pod, ensure_ascii=False)
        fingerprint, claim_name, claim_uid, claim = gateway_mount(
            name, pod, controller_uid, workspace, all_pods)
        pod_uid = fingerprint[0]
        require(claim_uid not in claims, f'{claim_name}: shared PVC UID')
        claims.add(claim_uid)
        save_json(out / (name + '.pvc.json'), claim, ensure_ascii=False)
        paths = kube(['exec', name, '-c', 'gateway', '--', 'find',
            WAL_DIRECTORY, '-maxdepth', '1', '-type', 'f', '-name', 'producer-*.json']).decode().splitlines()
        require(len(paths) == 1, f'{name}: expected one producer file; retain all original registrations')
        raw = kube(['exec', name, '-c', 'gateway', '--', 'cat', paths[0]])
        filename = Path(paths[0]).name
        require(paths[0] == f'{WAL_DIRECTORY}/{filename}', f'{name}: invalid producer path')
        producers = producer_coordinates(name, filename, raw)
        atomic_write(out / (name + '.' + filename), raw)
        origin = {'workspace_id': workspace, 'control_epoch': epoch['control_epoch'],
            'claim_uid': claim_uid}
        holder = {'namespace': ns, 'service_account': 'hiroute-gateway',
            'pod_name': name, 'pod_uid': pod_uid}
        authority['mounts'].append({'volume': origin, 'holder': holder})
        for producer in producers:
            key = (producer['stream'], producer['producer_epoch'])
            require(key not in coordinates, f'{name}: ambiguous producer registration')
            coordinates.add(key)
            authority['producers'].append({'volume': origin, 'producer': producer})
        require(process_status(get('pod', name), 'gateway') == fingerprint,
                f'{name}: process changed during capture')
        proof.append({'pod_name': name, 'process': fingerprint, 'claim_name': claim_name,
            'claim_uid': claim_uid, 'registration_path': paths[0], 'sha256': hashlib.sha256(raw).hexdigest()})
    save_json(out / 'origins.json', proof, ensure_ascii=False)
    save_json(out / 'wal-authority.json', authority, ensure_ascii=False)
    print(json.dumps({'evidence': str(out), 'mounts': len(authority['mounts']),
        'producers': len(authority['producers']), 'control_epoch': epoch['control_epoch']}))


def prepare():
    out = evidence_directory()
    mount_path = out / 'management-mount.patch.json'
    sync_path = out / 'sync.patch.json'
    # Retain old derived evidence without leaving a runnable patch after refusal.
    for path in [sync_path, mount_path]:
        if path.exists() or path.is_symlink():
            path.rename(out / (path.name + '.previous-' + str(time.time_ns())))

    origins = load_json(out / 'origins.json', list)
    require([origin.get('pod_name') for origin in origins] == ['hiroute-gateway-0', 'hiroute-gateway-1'],
            'origins.json: expected both Gateway Pods in capture order')
    for origin in origins:
        name = origin['pod_name']
        require(process_status(get('pod', name), 'gateway') == origin.get('process'),
                f'{name}: Gateway process changed since capture')
        claim_name = origin.get('claim_name')
        require(claim_name == 'wal-' + name and origin.get('claim_uid'),
                f'{name}: origins.json is missing its WAL PVC identity')
        claim = get('pvc', claim_name)
        require((claim.get('metadata') or {}).get('uid') == origin['claim_uid'],
                f'{claim_name}: WAL PVC changed since capture')
    _, epoch = management_epoch(os.environ['WORKSPACE'])
    require(epoch == load_json(out / 'epoch.json'), 'gateway-epoch changed since capture')

    cm = get('configmap', 'hiroute-management-config')
    sync_raw = (cm.get('data') or {}).get('sync.json')
    sync = parse_json(sync_raw, 'Management ConfigMap sync.json')
    require(sync.get('gateway_namespace') == os.environ['NS']
            and sync.get('gateway_service_account') == 'hiroute-gateway',
            'Management ConfigMap sync.json: Gateway namespace or service account does not match')
    require(sync.get('usage_authority_file', AUTHORITY_PATH) == AUTHORITY_PATH,
            'Management ConfigMap sync.json: unexpected existing usage_authority_file')
    d = get('deployment', 'hiroute-management')
    spec = (management_deployment_spec(d).get('template') or {}).get('spec') or {}
    container = named(spec.get('containers'), 'management')
    require(container, 'Management Deployment: missing management container')
    volume = named(spec.get('volumes'), 'wal-authority')
    authority_mounts = [mount for mount in container.get('volumeMounts') or []
                        if mount.get('mountPath') == '/run/authority' or mount.get('name') == 'wal-authority']
    mounted = bool(volume or authority_mounts)
    if mounted:
        source = volume.get('configMap') or {}
        require(source.get('name') == 'hiroute-wal-authority' and not source.get('items')
                and len(authority_mounts) == 1,
                'Management Deployment: conflicting WAL authority volume or mount')
        mount = authority_mounts[0]
        require(mount.get('name') == 'wal-authority' and mount.get('mountPath') == '/run/authority'
                and mount.get('readOnly') is True and not mount.get('subPath') and not mount.get('subPathExpr'),
                'Management Deployment: conflicting WAL authority mount')
    if mounted or 'usage_authority_file' in sync:
        installed = get('configmap', 'hiroute-wal-authority')
        require(parse_json((installed.get('data') or {}).get('wal-authority.json'), 'installed WAL authority')
                == load_json(out / 'wal-authority.json'), 'installed authority differs; preserve it')
    require(not (mounted and 'usage_authority_file' in sync),
            'authority mount and sync setting are already configured; continue with rollout verification')

    cm_version = (cm.get('metadata') or {}).get('resourceVersion')
    deployment_version = (d.get('metadata') or {}).get('resourceVersion')
    require(cm_version and deployment_version, 'missing Management ConfigMap or Deployment resourceVersion')
    sync['usage_authority_file'] = AUTHORITY_PATH
    sync_patch = [{'op': 'test', 'path': '/metadata/resourceVersion', 'value': cm_version},
                  {'op': 'test', 'path': '/data/sync.json', 'value': sync_raw},
                  {'op': 'replace', 'path': '/data/sync.json', 'value': json.dumps(sync, indent=2) + '\n'}]
    mount_patch = {'metadata': {'resourceVersion': deployment_version},
        'spec': {'template': {'spec': {
            'volumes': [{'name': 'wal-authority', 'configMap': {
                'name': 'hiroute-wal-authority', 'defaultMode': 292}}],  # 0444
            'containers': [{'name': 'management', 'volumeMounts': [{
                'name': 'wal-authority', 'mountPath': '/run/authority', 'readOnly': True}]}]
        }}}}
    save_json(out / 'management-config.prepared.json', cm)
    save_json(out / 'management-deployment.prepared.json', d)
    if not mounted:
        save_json(mount_path, mount_patch)
    try:
        save_json(sync_path, sync_patch)
    except OSError:
        mount_path.unlink(missing_ok=True)
        raise
    prepared = 'sync.patch.json' if mounted else 'management-mount.patch.json and sync.patch.json'
    print(f'Prepared {prepared}; no cluster writes')


def verify():
    out = evidence_directory()
    authority = load_json(out / 'wal-authority.json')
    require(authority.get('workspace_id') == os.environ['WORKSPACE'],
            'wal-authority.json: workspace does not match')
    origins = load_json(out / 'origins.json', list)
    mounts = authority.get('mounts') or []
    require(len(mounts) == 2, 'wal-authority.json: expected two WAL mounts')

    receipts = []
    for mount in mounts:
        holder, volume = mount.get('holder') or {}, mount.get('volume') or {}
        name = holder.get('pod_name')
        require(name and holder.get('namespace') == os.environ['NS'],
                'wal-authority.json: missing Pod name or wrong namespace')
        origin = next((item for item in origins if item.get('pod_name') == name), {})
        claim_name = origin.get('claim_name')
        require(claim_name == 'wal-' + name, f'{name}: missing or unexpected WAL claim in origins.json')
        process = process_status(get('pod', name), 'gateway', require_ready=False)
        require(process == origin.get('process') and process[0] == holder.get('pod_uid'),
                f'{name}: Gateway holder or process changed since capture')
        claim = get('pvc', claim_name)
        claim_uid = (claim.get('metadata') or {}).get('uid')
        require(claim_uid and claim_uid == volume.get('claim_uid'),
                f'{claim_name}: WAL PVC does not match the registered mount')
        execution = [p['producer'] for p in authority.get('producers') or []
            if p.get('volume') == volume and (p.get('producer') or {}).get('stream') == 'execution_fact']
        require(len(execution) == 1 and execution[0].get('producer_epoch'),
                f'{name}: expected one registered execution_fact producer')
        producer = execution[0]['producer_epoch']
        control_epoch = authority.get('control_epoch')
        require(control_epoch, 'wal-authority.json: missing control epoch')
        receipts.append(confirmed_prefix(out, name, authority['workspace_id'], control_epoch, producer))
    save_json(out / 'durable-confirmations.json', receipts)
    print(json.dumps(receipts, indent=2))


def confirmed_prefix(out, name, workspace, control_epoch, producer):
    def encode(value):
        return json.dumps(value, ensure_ascii=False, separators=(',', ':')).encode()

    identity = [workspace, control_epoch, producer, 1]
    filename = 'confirmed-prefix-' + hashlib.sha256(encode(identity)).hexdigest() + '.json'
    raw = kube(['exec', name, '-c', 'gateway', '--', 'cat', WAL_DIRECTORY + '/' + filename])
    require(len(raw) <= 65536, f'{name}: confirmed prefix is oversized')
    value = parse_json(raw, f'{name} confirmed prefix')
    require(value.get('schema_version') == 'hiroute.gateway.tier1-confirmed-prefix/v1',
            f'{name}: unexpected confirmed-prefix schema')
    require([value.get('workspace'), value.get('control_epoch'), value.get('producer_epoch'),
             value.get('stream')] == identity, f'{name}: wrong confirmed-prefix identity')
    through = value.get('through')
    require(type(through) is int and through > 0, f'{name}: confirmed prefix must be a positive integer')
    checksum_input = [value['schema_version'], *identity, through]
    require(value.get('sha256') == hashlib.sha256(encode(checksum_input)).hexdigest(),
            f'{name}: confirmed-prefix checksum mismatch')
    atomic_write(out / (name + '.' + filename), raw)
    return {'pod': name, 'producer_epoch': producer, 'through': through,
            'checkpoint_sha256': hashlib.sha256(raw).hexdigest()}


def unique_object(pairs):
    result = {}
    for key, value in pairs:
        require(key not in result, 'authority input contains a duplicate JSON field')
        result[key] = value
    return result


def require_text(value, message):
    require(isinstance(value, str) and value and not any(ord(c) < 32 for c in value), message)


def producer_key(producer):
    return producer['stream'], producer['producer_epoch']


def live_snapshot(cm, epoch, initialize, key=AUTHORITY_KEY):
    raw = cm['data'][key]
    current = json.loads(raw, object_pairs_hook=unique_object)
    if initialize:
        require(current.get('schema') == SCHEMA, 'initialization requires installed v1 authority')
        value = {'schema': LIVE_SCHEMA, 'revision': 0, 'registrations': current,
                 'sessions': [], 'revoked_producers': []}
    else:
        require(current.get('schema') == LIVE_SCHEMA, 'expected v2 authority; complete live initialization')
        value = current
    require(set(value) == {'schema', 'revision', 'registrations', 'sessions', 'revoked_producers'}
            and type(value['revision']) is int and (initialize or 0 < value['revision'] < 2**64),
            'invalid WAL authority revision or fields')
    registered = value['registrations']
    require(set(registered) == {'schema', 'workspace_id', 'control_epoch', 'mounts', 'producers'}
            and registered['schema'] == SCHEMA and registered['workspace_id'] == epoch['workspace_id']
            and registered['control_epoch'] == epoch['control_epoch'],
            'WAL authority is outside the committed workspace or control epoch')
    for field in ('mounts', 'producers'):
        require(isinstance(registered[field], list), 'WAL authority arrays are invalid')
    require(isinstance(value['sessions'], list) and isinstance(value['revoked_producers'], list),
            'WAL authority session or revocation array is invalid')
    volumes, names, pod_uids = {}, set(), set()
    for entry in registered['mounts']:
        volume, holder = entry['volume'], entry['holder']
        uid = volume['claim_uid']
        require_text(uid, 'WAL mount is missing a claim UID')
        require(set(entry) == {'volume', 'holder'} and volume == {
            'workspace_id': epoch['workspace_id'], 'control_epoch': epoch['control_epoch'], 'claim_uid': uid},
            'WAL mount scope is invalid')
        require(set(holder) == {'namespace', 'service_account', 'pod_name', 'pod_uid'}
                and holder['namespace'] == os.environ['NS']
                and holder['service_account'] == 'hiroute-gateway'
                and holder['pod_name'] in {'hiroute-gateway-0', 'hiroute-gateway-1'},
                'WAL mount holder is outside the deployed workload scope')
        require_text(holder['pod_uid'], 'WAL mount is missing a Pod UID')
        require(uid not in volumes and holder['pod_name'] not in names and holder['pod_uid'] not in pod_uids,
                'WAL mount is ambiguous')
        volumes[uid] = volume
        names.add(holder['pod_name'])
        pod_uids.add(holder['pod_uid'])
    bindings = {}
    for binding in registered['producers']:
        producer = binding['producer']
        require(set(binding) == {'volume', 'producer'}
                and binding['volume'] == volumes.get(binding['volume']['claim_uid'])
                and set(producer) == {'producer_epoch', 'stream', 'producer_id', 'stream_id'}
                and producer['stream'] in STREAMS, 'WAL producer scope is invalid')
        for field in ('producer_epoch', 'producer_id', 'stream_id'):
            require_text(producer[field], 'WAL producer has incomplete original coordinates')
        key = producer_key(producer)
        require(key not in bindings, 'WAL producer is assigned more than once')
        bindings[key] = binding
    sessions = {}
    for session in value['sessions']:
        claim, process = session['claim_uid'], session['process_epoch']
        require(set(session) == {'claim_uid', 'process_epoch'}
                and claim in volumes and claim not in sessions, 'WAL claim session is ambiguous')
        if process is not None:
            require_text(process, 'WAL claim lacks a process epoch')
        sessions[claim] = session
    require(initialize or sessions.keys() == volumes.keys(), 'WAL claim session coverage is incomplete')
    revoked = set()
    for entry in value['revoked_producers']:
        key = producer_key(entry)
        require(set(entry) == {'stream', 'producer_epoch'} and key in bindings and key not in revoked,
                'WAL producer revocation is ambiguous')
        revoked.add(key)
    return raw, value, bindings, sessions, revoked


def pid1_identity(proc_stat, boot_id):
    start_ticks = int(proc_stat.rsplit(b')', 1)[1].split()[19])
    boot = boot_id.decode().strip()
    require(proc_stat.startswith(b'1 (') and start_ticks > 0 and boot,
            'Gateway PID 1 identity is unavailable')
    return {'pid': 1, 'start_ticks': start_ticks, 'boot_id': boot}


def gateway_pid1(name):
    raw = kube(['exec', name, '-c', 'gateway', '--', 'sh', '-ec',
                'cat /proc/1/stat; cat /proc/sys/kernel/random/boot_id'])
    proc_stat, boot_id = raw.splitlines()
    return pid1_identity(proc_stat, boot_id)


def live_process(name, holder, epoch, *, include_pid1=False):
    raw = kube(['exec', name, '-c', 'gateway', '--', 'sh', '-ec',
                'cat /proc/1/stat; cat /proc/sys/kernel/random/boot_id; head -c 65537 "$1"',
                'sh', CURRENT_PRODUCER])
    proc_stat, boot_id, marker_raw = raw.split(b'\n', 2)
    require(len(marker_raw) <= 65536, f'{name}: registration pointer is oversized')
    marker = json.loads(marker_raw, object_pairs_hook=unique_object)
    require(set(marker) == {'schema_version', 'pid', 'start_ticks', 'boot_id', 'registration_file',
                                'process_epoch', 'namespace', 'service_account', 'pod_name', 'pod_uid',
                                'workspace_id', 'control_epoch'}
            and marker['schema_version'] == 'hiroute.gateway.tier1-current-producer/v1'
            and all(marker[k] == v for k, v in holder.items())
            and all(marker[k] == epoch[k] for k in ('workspace_id', 'control_epoch')),
            f'{name}: registration pointer is outside the current holder or control epoch')
    pid1 = pid1_identity(proc_stat, boot_id)
    require(type(marker['pid']) is int and marker['pid'] == 1
            and type(marker['start_ticks']) is int and marker['start_ticks'] == pid1['start_ticks']
            and marker['boot_id'] == pid1['boot_id'],
            f'{name}: registration pointer does not belong to the running container process')
    process_epoch, filename = marker['process_epoch'], marker['registration_file']
    require_text(process_epoch, f'{name}: registration pointer is missing process epoch')
    require(re.fullmatch(r'producer-[0-9a-f]{64}\.json', filename), f'{name}: invalid producer filename')
    return (process_epoch, filename, pid1) if include_pid1 else (process_epoch, filename)


def private_input(path, limit, label):
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(fd, 'rb') as handle:
        metadata = os.fstat(handle.fileno())
        require(stat.S_ISREG(metadata.st_mode) and metadata.st_uid == os.geteuid()
                and not metadata.st_mode & 0o077,
                f'{label} requires an operator-owned private regular file')
        raw = handle.read(limit + 1)
    require(len(raw) <= limit, f'{label} is too large')
    return raw


def takeover_proof(path):
    return json.loads(private_input(path, 65536, 'takeover proof'), object_pairs_hook=unique_object)


def check_takeover(proof, controller_uid, volume, old, new):
    require(proof is not None, f"{old['pod_name']}: holder changed; trusted takeover proof required")
    expected = {'schema': 'hiroute.wal-takeover-proof/v1', 'kube_context': os.environ['KUBE_CONTEXT'],
                'statefulset_uid': controller_uid, 'volume': volume, 'previous_holder': old,
                'replacement_holder': new, 'previous_holder_fenced': True,
                'exclusive_attachment_confirmed': True}
    require(set(proof) == set(expected) | {'evidence_reference'}
            and all(proof.get(k) == v for k, v in expected.items())
            and proof['previous_holder_fenced'] is True and proof['exclusive_attachment_confirmed'] is True,
            f"{old['pod_name']}: takeover proof does not match this fenced handover")
    require_text(proof['evidence_reference'], 'takeover evidence reference is required')


def cas_identity(resource):
    metadata = resource['metadata']
    for key in ('uid', 'resourceVersion'):
        require_text(metadata[key], 'Kubernetes resource lacks its CAS identity')
    return [{'op': 'test', 'path': '/metadata/' + key, 'value': metadata[key]}
            for key in ('uid', 'resourceVersion')]


def apply_patch(out, kind, name, patch):
    # Unique private files keep independent operations on their own CAS inputs.
    with tempfile.NamedTemporaryFile(dir=out) as handle:
        handle.write(json.dumps(patch, ensure_ascii=False).encode())
        handle.flush()
        kube(['patch', kind, name, '--type=json', '--patch-file', handle.name])


def data_patch(cm, key, new):
    old = cm['data'].get(key)
    path = '/data/' + key
    patch = cas_identity(cm)
    if old is not None:
        patch.append({'op': 'test', 'path': path, 'value': old})
    if new is None:
        require(old is not None, 'ConfigMap key to remove is absent')
        return patch + [{'op': 'remove', 'path': path}]
    return patch + [{'op': 'replace' if old is not None else 'add', 'path': path, 'value': new}]


def authority_patch(cm, key, new):
    if new is not None:
        # Kubernetes caps the complete ConfigMap, including other projected data.
        size = len(new.encode())
        size += sum(len(v.encode()) for k, v in cm['data'].items() if k != key)
        size += sum(len(base64.b64decode(v, validate=True)) for v in cm.get('binaryData', {}).values())
        require(key not in cm.get('binaryData', {}) and size <= MAX_PROJECTION_BYTES,
                'WAL authority exceeds the ConfigMap limit or conflicts with binaryData')
    return data_patch(cm, key, new)


def publish_authority(out, cm, raw, value, apply, key=AUTHORITY_KEY):
    require(value['revision'] < 2**64 - 1, 'WAL authority revision exhausted')
    value['revision'] += 1
    data = json.dumps(value, separators=(',', ':'), ensure_ascii=False) + '\n'
    require(cm['data'].get(key) == raw, 'WAL authority patch source changed')
    patch = authority_patch(cm, key, data)
    if apply:
        apply_patch(out, 'configmap', AUTHORITY_CONFIGMAP, patch)
    result = {'wal_authority': 'published' if apply else 'preview',
              'revision': value['revision'], 'producers': len(value['registrations']['producers'])}
    print(json.dumps(result))
    return result


def managed_projection(initialize, *, layout=DEFAULT_LAYOUT):
    spec = management_deployment_spec(get('deployment', 'hiroute-management'))['template']['spec']
    mount = named(named(spec['containers'], 'management').get('volumeMounts'), layout.authority_volume)
    volume = named(spec['volumes'], layout.authority_volume)
    require(mount.get('mountPath') == '/run/authority' and mount.get('readOnly') is True
            and not mount.get('subPath') and not mount.get('subPathExpr')
            and (volume.get('configMap') or {}).get('name') == AUTHORITY_CONFIGMAP,
            'Management requires the complete read-only WAL ConfigMap projection')
    config = get('configmap', 'hiroute-management-config')
    sync = parse_json(config['data']['sync.json'], 'Management ConfigMap sync.json')
    path = sync.get('usage_authority_file')
    keys = (AUTHORITY_KEY,) if initialize else (AUTHORITY_KEY, LIVE_AUTHORITY_KEY)
    require(path in [AUTHORITY_DIRECTORY + key for key in keys]
            and sync.get('gateway_namespace') == os.environ['NS']
            and sync.get('gateway_service_account') == 'hiroute-gateway'
            and (initialize or sync.get('usage_authority_reload')),
            'Management WAL projection or live reload is not configured for this workload')
    if path == AUTHORITY_DIRECTORY + LIVE_AUTHORITY_KEY:
        require(not (volume.get('configMap') or {}).get('items'),
                'alternate live authority requires the complete WAL ConfigMap projection')
    return path[len(AUTHORITY_DIRECTORY):]


def reconcile(out, *, initialize=False, apply=False, proof=None, layout=DEFAULT_LAYOUT):
    key = managed_projection(initialize, layout=layout)
    cm = get('configmap', AUTHORITY_CONFIGMAP)
    _, epoch = management_epoch(os.environ['WORKSPACE'], layout=layout)
    raw, value, changed = plan_reconciliation(cm, epoch, initialize=initialize, proof=proof, key=key, layout=layout)
    if changed:
        require(managed_projection(initialize, layout=layout) == key, 'Management WAL authority path changed')
        return publish_authority(out, cm, raw, value, apply, key)
    result = {'wal_authority': 'unchanged', 'revision': value['revision']}
    print(json.dumps(result))
    return result


def plan_reconciliation(cm, epoch, *, initialize=False, proof=None, key=AUTHORITY_KEY, layout=DEFAULT_LAYOUT,
                        authorize_takeover=None):
    workspace = epoch['workspace_id']
    raw, value, bindings, sessions, revoked = live_snapshot(cm, epoch, initialize, key)
    controller = get('statefulset', 'hiroute-gateway')
    controller_uid = controller['metadata']['uid']
    require(controller_uid and controller['spec']['replicas'] == 2, 'unexpected Gateway StatefulSet')
    all_pods = kube_json(['get', 'pods', '-o', 'json'])['items']
    staged = []
    reviewed_subject = None
    changed, took_over = initialize, False
    require(not initialize or len(value['registrations']['mounts']) == 2,
            'establish both trusted v1 mounts before enabling automatic registration')
    for mount in value['registrations']['mounts']:
        volume, old = mount['volume'], mount['holder']
        name, claim = old['pod_name'], volume['claim_uid']
        if claim in sessions and sessions[claim]['process_epoch'] is None:
            continue
        pod = get('pod', name)
        fingerprint, claim_name, claim_uid, _ = gateway_mount(name, pod, controller_uid, workspace, all_pods)
        require(claim_uid == claim, f'{name}: WAL PVC changed')
        new = dict(old, pod_uid=fingerprint[0])
        if new != old:
            require(not took_over, 'one trusted takeover proof is required per replacement')
            if authorize_takeover is None:
                check_takeover(proof, controller_uid, volume, old, new)
            mount['holder'] = new
            changed = took_over = True
        guarded = new != old and authorize_takeover is not None
        process = (live_process(name, new, epoch, include_pid1=True) if guarded else live_process(name, new, epoch))
        process_epoch, filename = process[:2]
        if claim in sessions and sessions[claim]['process_epoch'] == process_epoch and new == old:
            continue
        require(claim not in sessions or sessions[claim]['process_epoch'] != process_epoch,
                f'{name}: replacement reused the previous process epoch')
        registration = kube(['exec', name, '-c', 'gateway', '--', 'head', '-c', '65537',
                             WAL_DIRECTORY + '/' + filename])
        producers = producer_coordinates(name, filename, registration)
        if guarded:
            reviewed_subject = (volume, old, new, fingerprint, process, producers)
        for producer in producers:
            key = producer_key(producer)
            binding = {'volume': volume, 'producer': producer}
            require(key not in revoked, f'{name}: current registration includes a revoked producer')
            if key in bindings:
                require(bindings[key] == binding, f'{name}: producer conflicts with its original volume or identity')
                require(initialize, f'{name}: new process reused a previously registered producer')
            else:
                value['registrations']['producers'].append(binding)
                bindings[key] = binding
        if claim not in sessions:
            sessions[claim] = {'claim_uid': claim, 'process_epoch': None}
            value['sessions'].append(sessions[claim])
        sessions[claim]['process_epoch'] = process_epoch
        staged.append((name, fingerprint, claim_name, claim, new, process, guarded))
        changed = True

    require((proof is None and authorize_takeover is None) or took_over,
            'takeover proof is unused; inspect the current authority')
    if not changed:
        return raw, value, False
    require(get('statefulset', 'hiroute-gateway')['metadata']['uid'] == controller_uid,
            'Gateway controller changed during registration')
    all_pods = kube_json(['get', 'pods', '-o', 'json'])['items']
    for name, fingerprint, claim_name, claim, holder, process, guarded in staged:
        current, current_name, current_uid, _ = gateway_mount(
            name, get('pod', name), controller_uid, workspace, all_pods)
        checked = (live_process(name, holder, epoch, include_pid1=True) if guarded
                   else live_process(name, holder, epoch))
        require((current, current_name, current_uid) == (fingerprint, claim_name, claim) and checked == process,
                f'{name}: process or volume changed while registering')
        require(process_status(get('pod', name), 'gateway') == fingerprint,
                f'{name}: process changed during final registration check')
    require(management_epoch(workspace, layout=layout)[1] == epoch, 'control epoch changed while registering')
    if reviewed_subject:
        authorize_takeover(*reviewed_subject)
    return raw, value, True


def revoke(out, args):
    key = managed_projection(False)
    cm = get('configmap', AUTHORITY_CONFIGMAP)
    _, epoch = management_epoch(os.environ['WORKSPACE'])
    raw, value, bindings, sessions, revoked = live_snapshot(cm, epoch, False, key)
    changed = False
    if args.claim_uid:
        require(args.claim_uid in sessions, 'unknown WAL claim')
        changed = sessions[args.claim_uid]['process_epoch'] is not None
        sessions[args.claim_uid]['process_epoch'] = None
    else:
        producer = tuple(args.producer)
        require(producer in bindings, 'unknown WAL producer')
        changed = producer not in revoked
        if changed:
            value['revoked_producers'].append({'stream': producer[0], 'producer_epoch': producer[1]})
    if changed:
        require(managed_projection(False) == key, 'Management WAL authority path changed')
        publish_authority(out, cm, raw, value, args.apply, key)
    else:
        print(json.dumps({'wal_authority': 'unchanged', 'revision': value['revision']}))


# The Helm registrar uses only its projected service account. Keep the token
# file reference so each kubectl invocation sees kubelet's latest rotation.
REGISTRAR_DIR = Path('/tmp/hiroute-wal-registrar')
SERVICE_ACCOUNT = Path('/var/run/secrets/kubernetes.io/serviceaccount')


def configure_registrar():
    for name in ('NS', 'WORKSPACE', 'WAL_MANAGEMENT_POD', 'WAL_MANAGEMENT_UID',
                 'WAL_GATEWAY_UID', 'WAL_AUTHORITY_UID'):
        require_text(os.environ.get(name), f'missing registrar setting {name}')
    require((SERVICE_ACCOUNT / 'namespace').read_text().strip() == os.environ['NS'],
            'registrar namespace differs from its service account')
    REGISTRAR_DIR.mkdir(mode=0o700, exist_ok=True)
    os.environ.update(WAL_EVIDENCE=str(REGISTRAR_DIR), KUBE_CONTEXT='registrar',
                      KUBECONFIG=str(REGISTRAR_DIR / 'kubeconfig'))
    out = evidence_directory()
    (out / 'ready').unlink(missing_ok=True)
    save_json(out / 'kubeconfig', {
        'apiVersion': 'v1', 'kind': 'Config', 'current-context': 'registrar',
        'clusters': [{'name': 'local', 'cluster': {
            'server': 'https://kubernetes.default.svc',
            'certificate-authority': str(SERVICE_ACCOUNT / 'ca.crt')}}],
        'users': [{'name': 'registrar', 'user': {'tokenFile': str(SERVICE_ACCOUNT / 'token')}}],
        'contexts': [{'name': 'registrar', 'context': {
            'cluster': 'local', 'user': 'registrar', 'namespace': os.environ['NS']}}],
    })
    return out


def check_cluster_source(cm):
    for resource, setting in (
        (cm, 'WAL_AUTHORITY_UID'),
        (get('statefulset', 'hiroute-gateway'), 'WAL_GATEWAY_UID'),
        (get('deployment', 'hiroute-management'), 'WAL_MANAGEMENT_UID'),
    ):
        metadata = resource['metadata']
        require(metadata['uid'] == os.environ[setting] and not metadata.get('deletionTimestamp'),
                f'registrar identity changed: {setting}')
    raw = cm['data'][AUTHORITY_KEY].encode()
    pod = os.environ['WAL_MANAGEMENT_POD']
    for label, path in [('projection', AUTHORITY_PATH),
                        ('checkpoint', '/state/runtime/wal-authority-checkpoint.json')]:
        mounted = kube(['exec', pod, '-c', 'management', '--', 'cat', path])
        require(mounted == raw, f'wait for the Management {label}')


def cluster_round(out, apply):
    # Never initialize, revoke or supply takeover proof from a workload.
    require(managed_projection(False) == AUTHORITY_KEY, 'unexpected registrar projection')
    cm = get('configmap', AUTHORITY_CONFIGMAP)
    check_cluster_source(cm)
    layout = DEFAULT_LAYOUT._replace(expected_pod=os.environ['WAL_MANAGEMENT_POD'])
    _, epoch = management_epoch(os.environ['WORKSPACE'], layout=layout)
    raw, value, changed = plan_reconciliation(cm, epoch, layout=layout)
    require(len(value['sessions']) == 2 and all(s['process_epoch'] for s in value['sessions']),
            'registrar requires two active sessions')
    if not changed:
        return {'wal_authority': 'unchanged', 'revision': value['revision']}
    require(managed_projection(False) == AUTHORITY_KEY, 'registrar projection changed')
    check_cluster_source(cm)
    return publish_authority(out, cm, raw, value, apply)


def registrar_tick(out, apply, interval):
    ready = out / 'ready'
    try:
        result = cluster_round(out, apply)
    except (RegistrationError, OSError, AttributeError, IndexError, KeyError, TypeError, ValueError) as error:
        ready.unlink(missing_ok=True)
        # kubectl errors may include commands, authority data or API responses.
        print(json.dumps({'wal_authority': 'blocked', 'error': type(error).__name__}), flush=True)
        return
    if result['wal_authority'] == 'unchanged':
        save_json(ready, {'expires': time.monotonic() + max(90, 3 * interval)})
        print(json.dumps(result), flush=True)
    else:
        # A successful PATCH still needs the receiver to accept the new revision.
        ready.unlink(missing_ok=True)


def registrar_ready():
    try:
        return time.monotonic() < load_json(REGISTRAR_DIR / 'ready')['expires']
    except (OSError, RegistrationError, KeyError, TypeError):
        return False


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest='action', required=True)
    for name in ('capture', 'prepare', 'verify'):
        commands.add_parser(name)
    once = commands.add_parser('reconcile', help='reconcile live producers on previously assigned PVCs')
    once.add_argument('--initialize', action='store_true', help='preserve installed v1 history while enabling v2')
    once.add_argument('--takeover-file', type=Path, help='operator-owned proof for one replacement holder')
    watch = commands.add_parser('watch', help='repeat reconciliation for same-holder restarts')
    watch.add_argument('--interval-seconds', type=int, required=True)
    watch.add_argument('--in-cluster', action='store_true', help='use the chart registrar identity and checkpoint')
    commands.add_parser('registrar-ready', help='check the in-cluster registrar heartbeat')
    revoke_parser = commands.add_parser('revoke', help='withdraw an existing claim or producer in the current epoch')
    target = revoke_parser.add_mutually_exclusive_group(required=True)
    target.add_argument('--claim-uid')
    target.add_argument('--producer', nargs=2, metavar=('STREAM', 'PRODUCER_EPOCH'))
    for command in (once, watch, revoke_parser):
        command.add_argument('--apply', action='store_true', help='CAS-update the existing WAL ConfigMap')
    kind = commands.add_parser('kind', help='migrate the existing local kind deployment')
    if sys.argv[1:2] == ['kind']:
        from enterprise_wal_kind import add_commands
        add_commands(kind)
    args = parser.parse_args()
    if args.action == 'registrar-ready':
        sys.exit(0 if registrar_ready() else 1)
    if args.action == 'watch' and args.in_cluster:
        if not 10 <= args.interval_seconds <= 600:
            parser.error('in-cluster interval must be 10 to 600 seconds')
        try:
            out = configure_registrar()
        except (RegistrationError, OSError) as error:
            parser.exit(1, f'cannot initialize WAL registrar: {error}\n')
        while True:
            registrar_tick(out, args.apply, args.interval_seconds)
            time.sleep(args.interval_seconds)
    for key in ['NS', 'WORKSPACE', 'KUBE_CONTEXT', 'WAL_EVIDENCE']:
        if not os.environ.get(key):
            parser.error(f'{key} must be set; see the deployment guide')
    try:
        first_install = {'capture': capture, 'prepare': prepare, 'verify': verify}.get(args.action)
        if first_install:
            first_install()
            return
        out = evidence_directory()
        if args.action == 'kind':
            from enterprise_wal_kind import run
            run(args, sys.modules[__name__], out)
        elif args.action == 'reconcile':
            proof = takeover_proof(args.takeover_file) if args.takeover_file else None
            reconcile(out, initialize=args.initialize, apply=args.apply, proof=proof)
        elif args.action == 'revoke':
            revoke(out, args)
        else:
            require(0 < args.interval_seconds <= 86400, 'watch requires an interval of 1 to 86400 seconds')
            while True:
                try:
                    reconcile(out, apply=args.apply)
                except (RegistrationError, OSError, AttributeError, IndexError, KeyError, TypeError, ValueError) as error:
                    if isinstance(error, RegistrationError):
                        print(f'WAL registration watch blocked: {error}', file=sys.stderr, flush=True)
                    else:
                        print('WAL registration watch blocked: invalid or unavailable input', file=sys.stderr, flush=True)
                sys.stdout.flush()
                time.sleep(args.interval_seconds)
    except (RegistrationError, OSError, AttributeError, IndexError, KeyError, TypeError, ValueError) as error:
        parser.exit(1, f'WAL registration {args.action}: {error}\n')


if __name__ == '__main__':
    main()
