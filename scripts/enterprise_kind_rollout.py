#!/usr/bin/env python3
"""Review and advance one in-place application rollout step on the existing kind cluster."""

import argparse
import base64
import contextlib
import copy
import fcntl
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import sys

from enterprise_wal_kind import DEPLOYMENT, PODS, PROFILE, RECEIVER_STAMP, STATEFULSET, SYNC_MAP, SYNC_PATH, encode


# Reuse the installed registration owner's parsers and ConfigMap CAS rules.
spec = importlib.util.spec_from_file_location(
    'wal_registration', Path(__file__).with_name('enterprise-wal-registration.py'))
wal = importlib.util.module_from_spec(spec)
spec.loader.exec_module(wal)
require = wal.require

# Set this example to the independently verified current source revision before use.
SOURCE = '0000000000000000000000000000000000000000'
HEX = re.compile(r'[0-9a-f]{64}')
REVISION = re.compile(r'[0-9a-f]{40}')
IMAGE = re.compile(r'[a-zA-Z0-9][a-zA-Z0-9._:/-]*:[a-zA-Z0-9_][a-zA-Z0-9_.-]*')
PRODUCER = re.compile(r'producer-[0-9a-f]{64}\.json')
AUTHORITY = 'authority'
MANAGEMENT = 'management'
TEMPLATE = 'gateway-template'
RESOURCES = {
    MANAGEMENT: ('deployment', DEPLOYMENT), TEMPLATE: ('statefulset', STATEFULSET),
    AUTHORITY: ('configmap', wal.AUTHORITY_CONFIGMAP),
    **{name: ('pod', name) for name in PODS},
}
RECEIVER_POINTER = '/spec/template/metadata/annotations'
ORIGINAL_LABEL = 'io.hiroute.rollout.original-image'
CONTENT_LABEL = 'io.hiroute.rollout.content-image'
STATE = 'rollout.json'
FORMAT = 'hiroute.kind-rollout/v1'

# Keep exec output limited to protocol records, checksums and numeric identity.
PROCESS_PROBE = r'''
root=$1
shift
test "$(readlink /proc/1/exe)" = /usr/local/bin/hirouted
awk -v root="$root" '$5 == root && $6 ~ /^rw(,|$)/ { found=1 }
    END { exit !found }' /proc/1/mountinfo
test -d "$root" && test -r "$root" && test -w "$root" && test -x "$root"
test -r /proc/1/status
for path; do
    test -r "$path"
    if test -d "$path"; then test -x "$path"; fi
done
sha256sum /proc/1/exe
sha256sum /proc/1/cmdline
awk '$1 == "Uid:" || $1 == "Gid:" || $1 == "Groups:" ||
    $1 ~ /^Cap(Inh|Prm|Eff|Bnd|Amb):$/ || $1 == "NoNewPrivs:" ||
    $1 == "Seccomp:" { print }' /proc/1/status | sha256sum
stat -c '%u:%g:%a' "$root" | sha256sum
'''

PRODUCER_PROBE = r'''
cd "$1"
test -r . && test -w . && test -x .
for file in producer-*.json; do
    test -f "$file" && test ! -L "$file"
    printf '%s\n' "$file"
    head -c 65537 "$file" | base64 | tr -d '\n'
    printf '\n'
done
'''


def digest(value):
    return hashlib.sha256(encode(value).encode()).hexdigest()


def json_object(raw):
    value = json.loads(raw, object_pairs_hook=wal.unique_object)
    require(isinstance(value, dict), 'expected a JSON object')
    return value


def valid_image(name):
    return isinstance(name, str) and bool(IMAGE.fullmatch(name)) and not name.endswith(':latest')


def image_manifest(path, revision):
    value = json_object(path.read_bytes())
    result = {}
    for role in ('management', 'gateway'):
        row = value[role]
        arch = row['arch'].removeprefix('linux/')
        require(valid_image(row['image']) and row['commit'] == revision
                and re.fullmatch(r'sha256:[0-9a-f]{64}', row['id'])
                and HEX.fullmatch(row['binary_sha256']) and arch in ('arm64', 'amd64'),
                f'{role}: invalid image manifest, digest, revision or architecture')
        result[role] = dict(image=row['image'], id=row['id'], commit=revision,
                            arch=arch, binary_sha256=row['binary_sha256'])
    require(result['management']['arch'] == result['gateway']['arch']
            and result['management']['image'] != result['gateway']['image']
            and result['management']['id'] != result['gateway']['id']
            and result['management']['binary_sha256'] != result['gateway']['binary_sha256'],
            'could not distinguish the two same-architecture images')
    return result


def deployment_manifest(images_path, deployment_path, revision):
    content = image_manifest(images_path, revision)
    if deployment_path is None:
        return content
    targets = image_manifest(deployment_path, revision)
    for role, original in content.items():
        target = targets[role]
        require(all(target[key] == original[key] for key in ('arch', 'binary_sha256'))
                and target['id'] != original['id'] and target['image'] != original['image'],
                f'{role}: deployment image does not carry the qualified candidate binary identity')
        target['content_id'] = original['id']
    return targets


def command(argv, label, body=None, timeout=45):
    try:
        result = subprocess.run(argv, input=body, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                timeout=timeout, check=True)
    except subprocess.CalledProcessError as error:
        diagnostic = error.stderr.lower()
        if any(word in diagnostic for word in
               (b'permission denied', b'operation not permitted', b'forbidden', b'unauthorized')):
            raise wal.RegistrationError(f'{label}: permission denied; stopping') from None
        raise wal.RegistrationError(f'{label}: command failed (exit {error.returncode})') from None
    except subprocess.TimeoutExpired:
        raise wal.RegistrationError(f'{label}: timed out; inspect and preview again') from None
    except OSError as error:
        raise wal.RegistrationError(f'{label}: {error.strerror}') from None
    return result.stdout


def main_container(pod_spec, role):
    items = pod_spec['containers']
    require(len(items) == 1 and items[0]['name'] == role
            and not pod_spec.get('initContainers') and not pod_spec.get('ephemeralContainers')
            and not any(pod_spec.get(key) for key in ('hostNetwork', 'hostPID', 'hostIPC')),
            f'{role}: expected one isolated application container')
    item = items[0]
    require(item.get('imagePullPolicy') in ('Never', 'IfNotPresent') and valid_image(item['image']),
            f'{role}: expected a tagged, preloaded kind image')
    return item


def pod_spec(key, resource):
    return resource['spec'] if key in PODS else resource['spec']['template']['spec']


def role_for(key):
    return MANAGEMENT if key == MANAGEMENT else 'gateway'


def configured_image(key, resource):
    return main_container(pod_spec(key, resource), role_for(key))['image']


def marker(key, resource):
    metadata = resource['metadata']
    require(metadata['uid'] and not metadata.get('deletionTimestamp'),
            f'{key}: resource is absent or terminating')
    data = [resource.get('data'), resource.get('binaryData'), resource.get('immutable')] if key == AUTHORITY else resource['spec']
    return digest([metadata['uid'], data])


def check_mount(spec, role, volume, path, *, writable=False):
    container = main_container(spec, role)
    mounts = [m for m in container.get('volumeMounts', []) if m['name'] == volume]
    require(len(mounts) == 1 and mounts[0]['mountPath'] == path
            and not mounts[0].get('subPath') and not mounts[0].get('subPathExpr')
            and mounts[0].get('mountPropagation') in (None, 'None')
            and bool(mounts[0].get('readOnly')) != writable
            and not any(m != mounts[0] and (m['mountPath'] == path or m['mountPath'].startswith(path + '/'))
                        for m in container['volumeMounts']),
            f'{role}: expected the complete {path} mount')
    entry = wal.named(spec.get('volumes'), volume)
    require(entry, f'{role}: missing {volume} volume')
    return entry


def owns(pod, kind, controller):
    metadata = controller['metadata']
    owners = [ref for ref in pod['metadata'].get('ownerReferences', []) if ref.get('controller')]
    return len(owners) == 1 and owners[0]['kind'] == kind and owners[0]['uid'] == metadata['uid'] and owners[0]['name'] == metadata['name']


def authority_bindings(config_map, profile):
    raw = config_map['data'][wal.AUTHORITY_KEY]
    authority = json_object(raw)
    require(wal.LIVE_AUTHORITY_KEY not in config_map['data']
            and authority.get('workspace_id') == profile['workspace'], 'expected installed static WAL v1')
    epoch = {key: authority[key] for key in ('workspace_id', 'control_epoch')}
    _, _, bindings, _, _ = wal.live_snapshot(config_map, epoch, True)
    wal.require_text(epoch['control_epoch'], 'missing WAL control epoch')
    require(len(bindings) >= profile['minimum_initial_producers'], 'retained WAL authority is below its historical minimum')
    return raw, authority, bindings, epoch


class Cluster:
    def __init__(self, args, profile):
        self.args = args
        self.profile = profile
        self.kube_prefix = ['kubectl', '--kubeconfig', str(args.kubeconfig), '--context',
                            args.context, '-n', args.namespace, '--request-timeout=30s']
        self.docker_prefix = ['docker', '--context', args.docker_context]

    def kube(self, *args, body=None, label=None):
        return command(self.kube_prefix + list(args), label or 'kubectl ' + ' '.join(args[:2]),
                       body=body)

    def docker(self, *args, label):
        return command(self.docker_prefix + list(args), label)

    def get(self, kind, name=None):
        args = ['get', kind] + ([name] if name else [])
        return json_object(self.kube(*args, '-o', 'json'))

    def exec(self, pod, role, *args, label):
        return self.kube('exec', pod['metadata']['name'], '-c', role, '--', *args, label=label)

    def patch(self, key, resource, operations):
        kind, name = RESOURCES[key]
        latest = self.get(kind, name)
        require(marker(key, latest) == marker(key, resource)
                and latest['metadata'].get('generation') == resource['metadata'].get('generation')
                and (key not in PODS or latest['status'].get('containerStatuses')
                     == resource['status'].get('containerStatuses')), f'{key}: changed before patch')
        # Refresh only CAS metadata, after comparing the exact anchored spec/data.
        self.kube('patch', kind, name, '--type=json', '--patch-file=/dev/stdin', '-o', 'name',
                  body=json.dumps(wal.cas_identity(latest) + operations).encode())

    def recheck(self, snapshot, live, skip):
        for key, address in RESOURCES.items():
            resource = self.get(*address)
            require(marker(key, resource) == snapshot.markers[key],
                    f'{key}: workload or authority changed before apply')
            if key in PODS and key != skip:
                require(wal.process_status(resource, 'gateway') == live[key]['process'],
                        f'{key}: inspected process changed before apply')
        if skip != MANAGEMENT:
            pod = self.get('pod', snapshot.management['metadata']['name'])
            require(wal.process_status(pod, MANAGEMENT) == live[MANAGEMENT]['process'],
                    'Management process changed before apply')

    def scope(self):
        args = self.args
        config = json_object(self.kube('config', 'view', '--minify', '-o', 'json'))
        require(len(config['contexts']) == len(config['clusters']) == 1
                and config['contexts'][0]['name'] == args.context
                and config['contexts'][0]['context']['cluster'] == config['clusters'][0]['name'],
                'kubeconfig did not resolve the explicitly selected context')
        cluster = config['clusters'][0]['cluster']
        require(cluster.get('server') == args.api_server and args.api_server.startswith('https://')
                and not cluster.get('insecure-skip-tls-verify') and not cluster.get('proxy-url'),
                'Kubernetes API server or TLS configuration differs from the explicit kind target')
        namespace = self.get('namespace', args.namespace)['metadata']
        require(namespace['uid'] and not namespace.get('deletionTimestamp'), 'namespace is terminating')
        nodes = {}
        for node in self.get('nodes')['items']:
            metadata = node['metadata']
            name = metadata['name']
            expected = f'kind://docker/{args.context.removeprefix("kind-")}/{name}'
            require(node['spec']['providerID'] == expected and re.fullmatch(r'[a-z0-9][a-z0-9.-]*', name),
                    'Kubernetes node does not belong to the specified Docker kind cluster')
            found = self.docker('inspect', '--type=container', '--format',
                                '{{.Id}} {{index .Config.Labels "io.x-k8s.kind.cluster"}} {{.State.Running}}',
                                name, label='inspect kind node').decode().split()
            require(len(found) == 3 and HEX.fullmatch(found[0])
                    and found[1:] == [args.context.removeprefix('kind-'), 'true'],
                    'Docker context does not contain the running kind node')
            info = node['status']['nodeInfo']
            require(info['operatingSystem'] == 'linux' and not metadata.get('deletionTimestamp'),
                    'expected a live Linux kind node')
            nodes[name] = [metadata['uid'], found[0], info['architecture']]
        require(nodes, 'no kind nodes found')
        return digest([args.context, args.api_server, cluster, args.namespace, namespace['uid'],
                       args.docker_context, nodes]), nodes

    def image_document(self, node, ref):
        require(isinstance(ref, str) and re.fullmatch(r'sha256:[0-9a-f]{64}', ref),
                'expected a sha256 image descriptor')
        raw = self.docker('exec', node, 'ctr', '-n', 'k8s.io', 'content', 'get', ref,
                          label='read preloaded image descriptor')
        require('sha256:' + hashlib.sha256(raw).hexdigest() == ref,
                'preloaded image descriptor digest mismatch')
        doc = json_object(raw)
        require(doc.get('schemaVersion') == 2, 'unsupported image manifest')
        return doc

    def verify_image_identity(self, node, inspected, cri_id, arch):
        # The Docker containerd store may return an OCI index ID while CRI
        # names the selected platform configuration. Verify each digest link.
        identity = inspected['Id']
        if cri_id == identity:
            return
        require((inspected.get('Descriptor') or {}).get('digest') == identity,
                'Docker image has no matching index or manifest descriptor')
        doc = self.image_document(node, identity)
        if 'manifests' in doc:
            matches = [row for row in doc['manifests']
                       if row.get('platform', {}).get('os') == 'linux'
                       and row['platform'].get('architecture') == arch]
            require(len(matches) == 1, 'no unique manifest for the target platform')
            doc = self.image_document(node, matches[0]['digest'])
        require(isinstance(cri_id, str) and re.fullmatch(r'sha256:[0-9a-f]{64}', cri_id)
                and (doc.get('config') or {}).get('digest') == cri_id,
                'kind node image configuration differs from Docker')

    def inspect_image(self, image, revision, arch, nodes):
        raw = self.docker('image', 'inspect', image, label='inspect local Docker image')
        inspected, = json.loads(raw, object_pairs_hook=wal.unique_object)
        cfg = inspected['Config']
        labels = cfg.get('Labels') or {}
        require(inspected['Os'] == 'linux' and inspected['Architecture'] == arch
                and labels.get('org.opencontainers.image.revision') == revision
                and re.fullmatch(r'sha256:[0-9a-f]{64}', inspected['Id']),
                'Docker image revision, ID or architecture mismatch')
        config = {key: cfg.get(key) for key in
                  ('Entrypoint', 'Cmd', 'User', 'Env', 'WorkingDir', 'StopSignal', 'Healthcheck', 'Volumes')}
        refs = {}
        for name, (_, _, node_arch) in nodes.items():
            require(node_arch == arch, 'kind node architecture differs from the image')
            raw = self.docker('exec', name, 'crictl', 'inspecti', '-o', 'json', image,
                              label='inspect preloaded kind image')
            status = json_object(raw)['status']
            self.verify_image_identity(name, inspected, status['id'], arch)
            refs[name] = {status['id'], *(status.get('repoDigests') or [])}
        return dict(id=inspected['Id'], launch=digest(config), refs=refs,
                    original_id=labels.get(ORIGINAL_LABEL), content_id=labels.get(CONTENT_LABEL))

    def claim(self, pod, all_pods, mount, path, role, *, allow_empty=False):
        volume = check_mount(pod, role, mount, path, writable=True)
        source = volume['persistentVolumeClaim']
        require(not source.get('readOnly'), f'{role}: original claim is read-only')
        name = source['claimName']
        pvc = self.get('pvc', name)
        pv = self.get('pv', pvc['spec']['volumeName'])
        binding = pv['spec']['claimRef']
        uid = pvc['metadata']['uid']
        require(uid and pvc['spec'].get('volumeMode', 'Filesystem') == 'Filesystem'
                and all(item['status']['phase'] == 'Bound' and not item['metadata'].get('deletionTimestamp')
                        for item in (pvc, pv))
                and binding['uid'] == uid and binding['namespace'] == self.args.namespace
                and binding['name'] == name, f'{role}: original PVC/PV is not Bound')
        consumers = [item for item in all_pods if item.get('status', {}).get('phase') not in ('Succeeded', 'Failed')
                     and any(v.get('persistentVolumeClaim', {}).get('claimName') == name
                             for v in item['spec'].get('volumes', []))]
        require(len(consumers) == 1 or (allow_empty and not consumers),
                f'{role}: original claim has unexpected consumers')
        return uid, digest([name, uid, pvc['spec'], pv['metadata']['uid'], pv['spec']]), consumers

    def observe(self):
        return Snapshot(self)

    def registrations(self, pod):
        label = pod['metadata']['name'] + ': WAL registration files or mount unreachable'
        raw = self.exec(pod, 'gateway', 'sh', '-ec', PRODUCER_PROBE, 'sh', wal.WAL_DIRECTORY, label=label)
        return decode_registrations(pod['metadata']['name'], raw)

    def process(self, pod, role, root, image, *, records=False):
        before = wal.process_status(pod, role)
        status = wal.named(pod['status']['containerStatuses'], role)
        node = pod['spec']['nodeName']
        image_id = re.sub(r'^[a-zA-Z0-9]+(?:-[a-zA-Z0-9]+)*://', '', status['imageID'])
        require(image_id in image['refs'][node], f'{role}: running image digest differs from the pinned image')
        container = main_container(pod['spec'], role)
        paths = [m['mountPath'] for m in container.get('volumeMounts', [])]
        raw = self.exec(pod, role, 'sh', '-ec', PROCESS_PROBE, 'sh', root, *paths,
                        label=f'{role}: process, permissions or mounted paths')
        hashes = [line.split()[0].decode() for line in raw.splitlines() if line.split()]
        require(len(hashes) == 4 and all(HEX.fullmatch(value) for value in hashes),
                f'{role}: invalid process digest evidence')
        if image.get('binary_sha256') is not None:
            require(hashes[0] == image['binary_sha256'], f'{role}: running hirouted binary digest mismatch')
        registrations = {}
        if records:
            registrations = self.registrations(pod)
            for endpoint, expected in [('ready', 'ready'), ('redis', 'healthy')]:
                data = json_object(self.exec(pod, role, 'curl', '-fsS', '--max-time', '5',
                                             'http://127.0.0.1:8317/_hiroute/' + endpoint,
                                             label=f'{role}: {endpoint} probe'))
                require(data.get('status') == expected, f'{role}: {endpoint} is not healthy')
        after = self.get('pod', pod['metadata']['name'])
        require(wal.process_status(after, role) == before and after['spec'] == pod['spec'],
                f'{role}: process or Pod spec changed during inspection')
        return dict(process=before, binary=hashes[0], launch=hashes[1:], files=sorted(registrations)), registrations

    def management_projection(self, pod, snapshot):
        before = wal.process_status(pod, MANAGEMENT)
        for path, value in ((SYNC_PATH, snapshot.sync_raw), (wal.AUTHORITY_PATH, snapshot.authority_raw)):
            result = self.exec(pod, MANAGEMENT, 'sha256sum', path, label='Management projection is unreachable')
            require(result.split()[0].decode() == hashlib.sha256(value.encode()).hexdigest(),
                    'Management ConfigMap projection has not converged')
        self.exec(pod, MANAGEMENT, 'sh', '-ec',
                  'test -x "$1" && test -r "$1/tls.crt" && test -r "$1/tls.key"', 'sh',
                  snapshot.sync['tls_directory'], label='Management TLS directory is unreachable')
        raw = self.exec(pod, MANAGEMENT, '/usr/local/bin/hiroute-management-db', '--config',
                        self.profile['management']['runtime_config'], 'gateway-epoch',
                        '--workspace', self.profile['workspace'], label='Management PG control-epoch read')
        epoch = json_object(raw)
        require(epoch.get('recovery_ready') is True and all(epoch.get(key) == value for key, value in snapshot.epoch.items()),
                'Management PG recovery, workspace or control epoch mismatch')
        require(wal.process_status(self.get('pod', pod['metadata']['name']), MANAGEMENT) == before,
                'Management process changed during PG/projection checks')


class Snapshot:
    def __init__(self, cluster):
        self.cluster = cluster
        self.scope, self.nodes = cluster.scope()
        self.resources = {key: cluster.get(*address) for key, address in RESOURCES.items()}
        self.markers = {key: marker(key, value) for key, value in self.resources.items()}
        controller = self.resources[TEMPLATE]
        gw = controller['spec']
        mgmt = self.resources[MANAGEMENT]
        wal.management_deployment_spec(mgmt)
        retention = gw.get('persistentVolumeClaimRetentionPolicy') or {}
        require(gw['replicas'] == 2 and gw['updateStrategy']['type'] == 'OnDelete'
                and all(retention.get(k, 'Retain') == 'Retain' for k in ('whenDeleted', 'whenScaled')),
                'Gateway requires OnDelete, two replicas and retained claims')
        config = cluster.get('configmap', SYNC_MAP)
        self.sync_raw = config['data']['sync.json']
        self.sync = json_object(self.sync_raw)
        require(self.sync.get('usage_authority_file') == wal.AUTHORITY_PATH
                and 'usage_authority_reload' not in self.sync
                and self.sync.get('gateway_namespace') == cluster.args.namespace
                and self.sync.get('gateway_service_account') == 'hiroute-gateway'
                and self.sync.get('tls_directory'), 'Management sync requires existing TLS and static WAL authority')
        self.authority_raw, self.authority, self.bindings, self.epoch = authority_bindings(
            self.resources[AUTHORITY], cluster.profile)
        self.mounts = {m['holder']['pod_name']: m for m in self.authority['mounts']}
        require(set(self.mounts) == set(PODS), 'WAL mounts differ from the two Gateway holders')
        self.pods = cluster.get('pods')['items']
        management_spec = pod_spec(MANAGEMENT, mgmt)
        self.check_management_mounts(management_spec)
        _, mgmt_claim, consumers = cluster.claim(management_spec, self.pods, 'state', '/state',
                                                 MANAGEMENT, allow_empty=True)
        self.management = None
        if consumers:
            pod, = consumers
            owners = [r for r in pod['metadata'].get('ownerReferences', []) if r.get('controller')]
            require(len(owners) == 1 and owners[0]['kind'] == 'ReplicaSet',
                    'original Management claim is consumed outside its ReplicaSet')
            owner, = owners
            rs = cluster.get('replicaset', owner['name'])
            require(owns(pod, 'ReplicaSet', rs) and owns(rs, 'Deployment', mgmt),
                    'original Management claim is outside its Deployment')
            self.check_management_mounts(pod['spec'])
            require(wal.named(pod['spec']['volumes'], 'state') ==
                    wal.named(management_spec['volumes'], 'state'), 'Management Pod state mount drift')
            self.management = pod
        claims = {MANAGEMENT: mgmt_claim}
        for name in PODS:
            pod = self.resources[name]
            require(owns(pod, 'StatefulSet', controller) and pod['spec']['serviceAccountName'] == 'hiroute-gateway',
                    f'{name}: original StatefulSet or service account mismatch')
            uid, claims[name], consumers = cluster.claim(pod['spec'], self.pods, 'wal',
                                                         '/var/lib/hiroute/wal', 'gateway')
            mount = self.mounts[name]
            require(consumers[0]['metadata']['uid'] == pod['metadata']['uid']
                    and wal.named(pod['spec']['volumes'], 'wal')['persistentVolumeClaim']['claimName'] == 'wal-' + name
                    and mount['volume']['claim_uid'] == uid and mount['holder']['pod_uid'] == pod['metadata']['uid'],
                    f'{name}: WAL PVC or holder mismatch')
        names = set()
        specs = [management_spec, pod_spec(TEMPLATE, controller)] + [self.resources[name]['spec'] for name in PODS]
        for pod in specs:
            refs = [v.get('configMap') for v in pod.get('volumes', [])]
            refs += [source.get('configMap') for v in pod.get('volumes', [])
                     for source in v.get('projected', {}).get('sources', [])]
            for container in pod['containers']:
                refs += [e.get('configMapRef') for e in container.get('envFrom', [])]
                refs += [e.get('valueFrom', {}).get('configMapKeyRef') for e in container.get('env', [])]
            names.update(ref['name'] for ref in refs if ref)
        maps = {name: marker(AUTHORITY, cluster.get('configmap', name))
                for name in names - {SYNC_MAP, wal.AUTHORITY_CONFIGMAP}}
        services = [marker('service', service) for service in cluster.get('services')['items']]
        self.anchors = dict(scope=self.scope, claims=claims, config=marker(AUTHORITY, config),
                            maps=maps, services=sorted(services), epoch=self.epoch)
        require(not any(job.get('status', {}).get('active') or job.get('status', {}).get('terminating')
                        for job in cluster.get('jobs')['items']), 'an active Job requires operator review')
        self.registrations = {}

    def check_management_mounts(self, spec):
        volume = self.cluster.profile['management']['authority_volume']
        for name, path, source, claim in ((volume, '/run/authority', 'configMap', wal.AUTHORITY_CONFIGMAP),
                                          ('config', '/run/config', 'configMap', SYNC_MAP)):
            mapping = check_mount(spec, MANAGEMENT, name, path).get(source, {})
            require(mapping.get('name') == claim and not mapping.get('items') and not mapping.get('optional'),
                    'Management requires the complete existing ConfigMap projection')

    def image(self, key):
        return configured_image(key, self.resources[key])

    def replacement_unready(self, key):
        pod = self.management if key == MANAGEMENT else self.resources[key]
        if pod is None or pod['metadata'].get('deletionTimestamp'):
            return True
        return wal.named(pod.get('status', {}).get('containerStatuses'), role_for(key)).get('ready') is not True

    def inventory(self, old, new):
        images = {}
        for role, original in old.items():
            target = new[role]
            require(original['image'] != target['image'], f'{role}: old and candidate tags must differ')
            for row in (original, target):
                item = self.cluster.inspect_image(row['image'], row['commit'], row['arch'], self.nodes)
                require(not row.get('id') or row['id'] == item['id'], f'{role}: image ID drift')
                item['binary_sha256'] = row.get('binary_sha256')
                images[row['image']] = item
            before, after = (images[row['image']] for row in (original, target))
            if 'content_id' in target:
                require(after['original_id'] == before['id'] and after['content_id'] == target['content_id'],
                        f'{role}: deployment image provenance does not match the old and candidate image IDs')
            require(before['launch'] == after['launch'] and before['id'] != after['id'],
                    f'{role}: OCI launch settings or immutable identity mismatch; qualify the original-runtime image')
        return images

    def live(self, images, skip=None):
        result = {}
        for key in (MANAGEMENT, *PODS):
            if key == skip:
                continue
            pod = self.management if key == MANAGEMENT else self.resources[key]
            role = role_for(key)
            require(pod is not None, 'wait for the original Management claim to have its new Pod')
            image = self.image(key)
            require(image in images and main_container(pod['spec'], role)['image'] == image,
                    f'{key}: running Pod has not converged to the expected image')
            if key == MANAGEMENT:
                deployment = self.resources[MANAGEMENT]
                status = deployment['status']
                require(status.get('observedGeneration') == deployment['metadata']['generation']
                        and all(status.get(field) == 1 for field in ('replicas', 'updatedReplicas', 'availableReplicas'))
                        and receiver_stamp(pod['metadata']) == receiver_stamp(deployment['spec']['template']['metadata']),
                        'wait for the Management Recreate rollout')
                self.cluster.management_projection(pod, self)
            root = '/state' if key == MANAGEMENT else '/var/lib/hiroute/wal'
            result[key], self.registrations[key] = self.cluster.process(pod, role, root, images[image],
                                                                       records=key in PODS)
        return result


def decode_registrations(name, raw):
    lines = raw.splitlines()
    require(lines and len(lines) % 2 == 0, f'{name}: WAL registration inventory is empty or malformed')
    result = {}
    for filename, payload in zip(lines[::2], lines[1::2]):
        filename = filename.decode('ascii')
        require(PRODUCER.fullmatch(filename) and filename not in result,
                f'{name}: invalid or duplicate WAL registration path')
        result[filename] = wal.producer_coordinates(name, filename, base64.b64decode(payload, validate=True))
    return result


def unbound(snapshot, keys):
    additions = []
    seen = dict(snapshot.bindings)
    for name in keys:
        volume = snapshot.mounts[name]['volume']
        for producers in snapshot.registrations[name].values():
            for producer in producers:
                identity = wal.producer_key(producer)
                binding = dict(volume=volume, producer=producer)
                prior = seen.get(identity)
                require(prior is None or prior == binding, f'{name}: WAL producer binding collision')
                if prior is None:
                    seen[identity] = binding
                    additions.append(binding)
    return additions


def receiver_stamp(metadata):
    return (metadata.get('annotations') or {}).get(RECEIVER_STAMP)


def desired_stamp(snapshot):
    return wal.AUTHORITY_KEY + ':' + digest([snapshot.sync, snapshot.authority_raw])


def image_action(snapshot, key, image):
    previous = snapshot.resources[key]
    current = copy.deepcopy(previous)
    container = main_container(pod_spec(key, current), role_for(key))
    prior = container['image']
    container['image'] = image
    prefix = '/spec' if key in PODS else '/spec/template/spec'
    path = prefix + '/containers/0/image'
    return action(key, previous, current, [
        dict(op='test', path=path, value=prior),
        dict(op='replace', path=path, value=image),
    ], image=image)


def stamp_action(snapshot):
    previous = snapshot.resources[MANAGEMENT]
    current = copy.deepcopy(previous)
    metadata = current['spec']['template']['metadata']
    stamp = desired_stamp(snapshot)
    path, value = RECEIVER_POINTER, {RECEIVER_STAMP: stamp}
    if 'annotations' in metadata:
        path += '/' + RECEIVER_STAMP.replace('/', '~1')
        value = stamp
    metadata.setdefault('annotations', {})[RECEIVER_STAMP] = stamp
    return action(MANAGEMENT, previous, current, [dict(op='add', path=path, value=value)],
                  receiver_reload=True)


def wal_action(snapshot, additions):
    previous = snapshot.resources[AUTHORITY]
    current = copy.deepcopy(previous)
    authority = copy.deepcopy(snapshot.authority)
    authority['producers'].extend(additions)
    raw = encode(authority)
    current['data'][wal.AUTHORITY_KEY] = raw
    operations = wal.authority_patch(previous, wal.AUTHORITY_KEY, raw)[2:]
    return action(AUTHORITY, previous, current, operations, add_producers=len(additions))


def action(key, previous, current, operations, **summary):
    before, after = marker(key, previous), marker(key, current)
    require(before != after, f'{key}: operation has no expected effect')
    return dict(key=key, before=before, after=after, summary=summary, operations=operations)


def baseline(snapshot, targets):
    require(snapshot.image(TEMPLATE) == snapshot.image(PODS[0]) == snapshot.image(PODS[1]),
            'Gateway template and both Pods must be at the same original image')
    old = {role_for(key): dict(image=snapshot.image(key), commit=SOURCE,
                              arch=targets[role_for(key)]['arch']) for key in (MANAGEMENT, TEMPLATE)}
    images = snapshot.inventory(old, targets)
    require(len(images) == 4, 'old and candidate roles must have distinct image references')
    live = snapshot.live(images)
    require(live[PODS[0]]['binary'] == live[PODS[1]]['binary']
            and live[MANAGEMENT]['binary'] != live[PODS[0]]['binary']
            and not unbound(snapshot, PODS), 'original Gateway binary or registered WAL mismatch')
    annotation = receiver_stamp(snapshot.resources[MANAGEMENT]['spec']['template']['metadata'])
    require(annotation in (None, desired_stamp(snapshot)), 'initial receiver stamp differs from installed static authority')
    for key in (MANAGEMENT, PODS[0]):
        row = old[role_for(key)]
        row.update(id=images[row['image']]['id'], binary_sha256=live[key]['binary'])
    return dict(schema=FORMAT, old=old, targets=targets, anchors=snapshot.anchors,
                expected=snapshot.markers, initial_authority=snapshot.markers[AUTHORITY],
                live=live, pending=None, mode='advance', finished=False, history=[])


def check_live(before, seen, changed, *, restored=False):
    for key, item in seen.items():
        prior = before[key]
        require(item['launch'] == prior['launch'], f'{key}: PID 1 arguments or permissions drifted')
        require(set(prior['files']).issubset(item['files']), f'{key}: retained WAL registrations disappeared')
        if key == changed:
            distinct = item['process'][1] != prior['process'][1]
            require(distinct or (restored and item == prior), f'{key}: wait for the expected container replacement')
            if key in PODS:
                require(item['process'][0] == prior['process'][0], f'{key}: original Pod UID changed')
                require(item == prior or set(item['files']) - set(prior['files']),
                        f'{key}: replacement has no fresh durable WAL registration')
            else:
                require(item['process'][0] != prior['process'][0] or (restored and item == prior),
                        'wait for the Management Recreate Pod')
        else:
            require(item == prior, f'{key}: process, image or WAL files drifted outside the pending operation')


def next_action(snapshot, state, skip=None):
    mode = state['mode']
    images = state['old' if mode == 'rollback' else 'targets']
    if skip is not None:
        # Recovery from an unready replacement restores exactly its prior image.
        return image_action(snapshot, skip, state['old'][role_for(skip)]['image'])
    additions = unbound(snapshot, PODS)
    if additions:
        return wal_action(snapshot, additions)
    if (snapshot.markers[AUTHORITY] != state['initial_authority']
            and receiver_stamp(snapshot.resources[MANAGEMENT]['spec']['template']['metadata']) != desired_stamp(snapshot)):
        return stamp_action(snapshot)
    keys = (MANAGEMENT, *PODS, TEMPLATE) if mode == 'advance' else (*reversed(PODS), MANAGEMENT, TEMPLATE)
    for key in keys:
        desired = images[role_for(key)]['image']
        if snapshot.image(key) != desired:
            return image_action(snapshot, key, desired)
    return None


def run_plan(snapshot, recorded, targets, mode):
    if recorded is None:
        require(mode == 'advance', 'start by anchoring the original deployment')
        return baseline(snapshot, targets), None, None, 'baseline'
    state = copy.deepcopy(recorded)
    require(state['schema'] == FORMAT and state['targets'] == targets,
            'checkpoint format, target revision or image digests differ')
    require(state['anchors'] == snapshot.anchors, 'cluster, volume, epoch, configuration or Service drift')
    require(state['mode'] != 'rollback' or mode == 'rollback', 'rollback is active; finish it with the same checkpoint')
    state['mode'] = mode
    images = snapshot.inventory(state['old'], targets)
    pending = state['pending']
    expected = dict(state['expected'])
    changed = None
    if pending and snapshot.markers[pending['key']] == pending['after']:
        expected[pending['key']] = pending['after']
        if pending['key'] in (MANAGEMENT, *PODS):
            changed = pending['key']
    require(snapshot.markers == expected, 'workload or WAL authority drifted outside the checkpoint')
    state['expected'] = expected
    state['pending'] = None

    skip = None
    if pending and pending.get('recovery') and changed is None:
        skip = pending['key']
    elif mode == 'rollback' and changed and snapshot.replacement_unready(changed):
        if snapshot.image(changed) != state['old'][role_for(changed)]['image']:
            skip = changed
    live = snapshot.live(images, skip=skip)
    check_live(state['live'], live, changed, restored=bool(pending and pending.get('recovery')))
    if changed in PODS and changed != skip and live[changed] != state['live'][changed]:
        original = state['live'][changed]['files']
        require(any(filename not in original and all(wal.producer_key(p) not in snapshot.bindings for p in rows)
                    for filename, rows in snapshot.registrations[changed].items()),
                f'{changed}: replacement lacks a fresh three-stream producer registration')
    state['live'].update(live)
    if pending and expected[pending['key']] != pending['after'] and mode == recorded['mode']:
        planned = next_action(snapshot, state, skip)
        require(planned is not None and all(planned[k] == pending[k] for k in ('key', 'before', 'after')),
                'previous patch did not land and the planned operation changed')
        if pending.get('recovery'):
            # Pending recovery can be retried while the failed original replacement stays unready.
            planned['recovery'] = True
    else:
        planned = next_action(snapshot, state, skip)
        if skip:
            planned['recovery'] = True
    if planned is None:
        if recorded['finished'] and recorded['mode'] == mode:
            phase = 'complete'
        else:
            phase = 'finish'
    elif planned['key'] == AUTHORITY:
        phase = 'wal-register'
    elif planned['summary'].get('receiver_reload'):
        phase = 'receiver-reload'
    else:
        phase = 'image'
    return state, planned, skip, phase


def proof_checks(snapshot, phase, planned, state):
    common = {'pg-observation-v2', 'tls-and-private-entries'}
    if phase == 'baseline':
        return sorted(common | {'qualified-images-and-mixed-versions', 'drained-maintenance-window',
                                'sync-and-redis', 'current-durable-ack'})
    if phase == 'complete':
        return []
    if planned and planned.get('recovery'):
        common = {'failed-replacement-and-healthy-peer', 'drained-maintenance-window',
                  'pg-and-tls-recovery-preconditions'}
    elif snapshot.markers[AUTHORITY] == state['initial_authority'] or (
            receiver_stamp(snapshot.resources[MANAGEMENT]['spec']['template']['metadata']) == desired_stamp(snapshot)):
        if phase == 'wal-register':
            common |= {'sync-and-redis', 'peer-durable-ack', 'new-writer-ingress-held'}
        else:
            common |= {'sync-and-redis', 'current-durable-ack'}
    else:
        common |= {'sync-and-redis', 'peer-durable-ack', 'new-writer-ingress-held'}
    if planned and planned['key'] in PODS:
        common.add('drain-pod-and-confirm-peer')
    if planned and planned['key'] == MANAGEMENT:
        common.add('management-recreate-window')
    if phase == 'finish':
        common.add('retained-data-and-original-ingress')
    return sorted(common)


@contextlib.contextmanager
def state_lock(state_dir, apply):
    # flock the existing private directory; preview creates no file and cannot race a CLI writer.
    fd = os.open(state_dir, os.O_RDONLY | os.O_NOFOLLOW | os.O_DIRECTORY)
    try:
        meta = os.fstat(fd)
        require(meta.st_uid == os.geteuid() and not meta.st_mode & 0o077,
                'state directory requires owner-only access (0700)')
        fcntl.flock(fd, (fcntl.LOCK_EX if apply else fcntl.LOCK_SH) | fcntl.LOCK_NB)
        yield fd
    except BlockingIOError:
        raise wal.RegistrationError('another rollout invocation owns the state directory') from None
    finally:
        os.close(fd)


def private_json(path):
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(fd, 'rb') as handle:
        meta = os.fstat(handle.fileno())
        require(stat.S_ISREG(meta.st_mode) and meta.st_uid == os.geteuid() and not meta.st_mode & 0o077,
                'checkpoint and evidence require owner-only regular files')
        return json_object(handle.read())


def check_proof(path, review, checks):
    evidence = private_json(path)
    require(set(evidence) == {'review', 'checks'} and evidence['review'] == review
            and set(evidence['checks']) == set(checks)
            and all(isinstance(value, str) and HEX.fullmatch(value) and value != '0' * 64
                    for value in evidence['checks'].values()),
            'review-bound evidence is missing checks or has invalid SHA-256 values')
    return digest(evidence)


def run(args, cluster, targets):
    state_file = args.state_dir / STATE
    with state_lock(args.state_dir, args.apply is not None) as fd:
        try:
            recorded = private_json(state_file)
        except FileNotFoundError:
            recorded = None
        snapshot = cluster.observe()
        state, planned, skip, phase = run_plan(snapshot, recorded, targets, args.mode)
        checks = proof_checks(snapshot, phase, planned, state)
        intent = {key: value for key, value in planned.items() if key != 'operations'} if planned else None
        review = digest([recorded, state, intent, checks, phase])
        output = dict(phase=phase, mode=args.mode, revision=args.revision, review=review,
                      action=intent, checks=checks, producer_count=len(snapshot.bindings),
                      processes={key: entry['process'] for key, entry in state['live'].items() if key != skip})
        print(encode(output), end='', flush=True)
        if args.apply is None:
            return
        require(args.apply == review and phase != 'complete', 'review changed or rollout already complete')
        receipt = check_proof(args.evidence, review, checks)
        cluster.recheck(snapshot, state['live'], skip)
        state['history'].append(dict(review=review, evidence=receipt, phase=phase, action=intent))
        state['pending'] = intent
        state['finished'] = phase == 'finish'
        # Persist intended effect before submitting CAS. On restart, either expected marker is admissible.
        wal.save_json(state_file, state)
        os.fsync(fd)
        if planned:
            key = planned['key']
            cluster.patch(key, snapshot.resources[key], planned['operations'])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--revision', required=True, help='full integrated candidate SHA')
    parser.add_argument('--images', type=Path, required=True, help='qualified candidate image manifest')
    parser.add_argument('--deployment-images', type=Path, help='qualified candidate payload on the original runtime images')
    parser.add_argument('--kubeconfig', type=Path, required=True)
    parser.add_argument('--context', required=True)
    parser.add_argument('--namespace', required=True)
    parser.add_argument('--api-server', required=True, help='exact expected HTTPS kind API server')
    parser.add_argument('--docker-context', required=True)
    parser.add_argument('--state-dir', type=Path, required=True, help='existing owner-only state directory')
    parser.add_argument('--mode', choices=('advance', 'rollback'), default='advance')
    parser.add_argument('--apply', metavar='REVIEW', help='apply at most one reviewed step')
    parser.add_argument('--evidence', type=Path, help='owner-only evidence index for this review digest')
    args = parser.parse_args()
    try:
        require(bool(args.apply) == bool(args.evidence) and (args.apply is None or HEX.fullmatch(args.apply)),
                '--apply REVIEW and --evidence are required together')
        require(REVISION.fullmatch(args.revision) and args.revision != SOURCE, 'supply the full integrated candidate SHA')
        profile = json_object(PROFILE.read_bytes())
        require(args.context == profile['context'] and args.namespace == profile['namespace'],
                'context or namespace does not match the repository local-kind profile')
        # The shared WAL authority parser validates holders against this explicit namespace.
        os.environ['NS'] = args.namespace
        targets = deployment_manifest(args.images, args.deployment_images, args.revision)
        run(args, Cluster(args, profile), targets)
    except wal.RegistrationError as error:
        print(f'rollout stopped: {error}', file=sys.stderr)
        return 1
    except (ValueError, TypeError, KeyError, IndexError, UnicodeError):
        print('rollout stopped: malformed or incomplete image, checkpoint, evidence or live data', file=sys.stderr)
        return 1
    except OSError as error:
        print(f'rollout stopped: local file or lock: {error.strerror}', file=sys.stderr)
        return 1
    return 0


if __name__ == '__main__':
    sys.exit(main())
