"""Operator stages for moving an existing local-kind WAL receiver to live authority."""
import contextlib
import hashlib
import json
import os
import plistlib
import sys
import time
from pathlib import Path

PROFILE = Path(__file__).resolve().parents[1] / 'deploy/kubernetes/local-kind/wal-registration.json'
SYNC_MAP = 'hiroute-management-config'
SYNC_PATH = '/run/config/sync.json'
DEPLOYMENT = 'hiroute-management'
STATEFULSET = 'hiroute-gateway'
PODS = ('hiroute-gateway-0', 'hiroute-gateway-1')
POINTER = 'HIROUTE_WAL_REGISTRATION_FILE'
RECEIVER_STAMP = 'hiroute.io/wal-receiver'
BASELINE = 'kind-baseline.json'
HEARTBEAT = 'kind-watch-health.json'
WATCH_LABEL = 'io.hiroute.kind-wal-registration'
BEFORE_SCHEMA = 'hiroute.kind-wal-takeover-before/v1'
APPROVAL_SCHEMA = 'hiroute.kind-wal-takeover-approval/v1'
TAKEOVER_RECORDS = ('old-writer-fence', 'receiver-and-writer-drain', 'exclusive-volume-transfer')
RUNTIME_POINTER_PROBE = r'''tr '\n' '?' < /proc/1/environ | tr '\000' '\n' | awk -v key="$1=" -v expected="$1=$2" '
    index($0, key) == 1 { count++; if ($0 == expected) matched++ }
    END { if (count == 1 && matched == 1) print "valid" }'
'''


def encode(value):
    return json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(',', ':')) + '\n'


def digest(data):
    return hashlib.sha256(data.encode()).hexdigest()


def registration_evidence(fingerprint, process, producers):
    epoch, filename, pid1 = process
    return {'container': fingerprint, 'pid1': pid1, 'process_epoch': epoch,
            'registration_file': filename, 'producers': sorted(producers, key=lambda p: p['stream'])}


def add_commands(parser):
    stages = parser.add_subparsers(dest='stage', required=True)
    for name, help_text in (
        ('preflight', 'inspect and optionally record the static baseline'),
        ('gateway-template', 'add the pointer to the OnDelete template only'),
        ('register-static', 'register a current process during the static transition'),
        ('stage-v2', 'build revision 1 beside the running static authority'),
        ('activate', 'switch the sync config to the staged live authority'),
        ('restart-management', 'request one Recreate rollout for the current config and Tier 2 holders'),
        ('rollback', 'return to static before the first live checkpoint'),
        ('recover-v2', 'restore the exact accepted live snapshot after a bad projection'),
    ):
        stage = stages.add_parser(name, help=help_text)
        stage.add_argument('--apply', action='store_true')
        if name == 'register-static':
            stage.add_argument('--pod', choices=PODS, required=True)
            add_takeover_inputs(stage)
        if name == 'recover-v2':
            stage.add_argument('--accepted-file', type=Path, help='trusted copy from the stopped Management state PVC')
            stage.add_argument('--accepted-sha256', help='independently verified SHA-256 of that exact checkpoint')
    before = stages.add_parser('takeover-before', help='observe the old holder before the operator fences it')
    before.add_argument('--pod', choices=PODS, required=True)
    before.add_argument('--record', action='store_true', help='retain the observation in WAL_EVIDENCE')
    stages.add_parser('takeover-preview', help='show the observed subject for an operator approval').add_argument(
        '--before-file', type=Path, required=True)
    takeover = stages.add_parser('reconcile', help='reconcile live processes or one reviewed holder replacement')
    add_takeover_inputs(takeover)
    takeover.add_argument('--apply', action='store_true')
    stages.add_parser('receiver', help='verify rollout and projected authority').add_argument('--pod', choices=PODS)
    stages.add_parser('watch-plist', help='write a launchd job for the current trusted operator')
    stages.add_parser('watch', help='run the supervised live registrar').add_argument(
        '--apply', action='store_true', required=True)
    stages.add_parser('health', help='verify receiver and recent watcher reconciliation')
    ack = stages.add_parser('ack', help='verify exact persisted receipt and Gateway confirmed prefix')
    ack.add_argument('--pod', choices=PODS, required=True)
    ack.add_argument('--request-id', required=True)
    ack.add_argument('--receipt-id', required=True)
    producer = ack.add_mutually_exclusive_group()
    producer.add_argument('--current', action='store_true', help='require a producer of the current process')
    producer.add_argument('--historical', action='store_true', help='require a retained producer of an older process')


def add_takeover_inputs(parser):
    parser.add_argument('--before-file', type=Path, help='retained old-holder observation')
    parser.add_argument('--takeover-file', type=Path, help='reviewed local-kind operator approval')
    parser.add_argument('--takeover-sha256', help='approval SHA-256 obtained from the trusted operator channel')


class Cutover:
    def __init__(self, wal, out):
        self.wal = wal
        self.require = wal.require
        self.out = out.resolve(strict=True)
        self.profile = wal.load_json(PROFILE)
        self.layout = wal.ManagementLayout(**self.profile['management'])
        self.reload = self.profile['reload']
        self.v1 = wal.AUTHORITY_KEY
        self.v2 = wal.LIVE_AUTHORITY_KEY
        self.checkpoint = self.reload['checkpoint_file']
        for env, field in [('KUBE_CONTEXT', 'context'), ('NS', 'namespace'), ('WORKSPACE', 'workspace')]:
            self.require(os.environ[env] == self.profile[field], f'{env} does not match the local kind profile')

    @contextlib.contextmanager
    def lock(self, name):
        import fcntl

        fd = os.open(self.out / name, os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW | os.O_NONBLOCK, 0o600)
        with os.fdopen(fd, 'rb') as lock:
            try:
                fcntl.flock(lock.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError as error:
                raise self.wal.RegistrationError('another local WAL operation owns this lock') from error
            yield

    def management_mounts(self, spec, state_claim):
        container = self.wal.named(spec['containers'], 'management')
        for name, path, source, volume_name, read_only in (
            (self.layout.authority_volume, '/run/authority', 'configMap', self.wal.AUTHORITY_CONFIGMAP, True),
            ('config', '/run/config', 'configMap', SYNC_MAP, True),
            ('state', '/state', 'persistentVolumeClaim', state_claim, False),
        ):
            mount = self.wal.named(container.get('volumeMounts'), name)
            volume = self.wal.named(spec.get('volumes'), name).get(source, {})
            name_field = 'name' if source == 'configMap' else 'claimName'
            self.require(mount.get('mountPath') == path and bool(mount.get('readOnly')) == read_only
                         and not mount.get('subPath') and not mount.get('subPathExpr')
                         and volume.get(name_field) == volume_name and not volume.get('items')
                         and not volume.get('readOnly') and not volume.get('optional'),
                         f'Management requires the complete {path} mount')

    def read(self, *, initial=False, stopped=False):
        wal = self.wal
        baseline_path = self.out / BASELINE
        self.baseline = wal.load_json(baseline_path) if baseline_path.exists() else None
        self.deployment = wal.get('deployment', DEPLOYMENT)
        template = wal.management_deployment_spec(self.deployment, replicas=0 if stopped else 1)['template']['spec']
        labels = self.deployment['spec']['selector']['matchLabels']
        self.require(self.layout.selector in [f'{k}={v}' for k, v in labels.items()],
                     'Management deployment does not match the local selector')
        self.state_claim = wal.named(template['volumes'], 'state')['persistentVolumeClaim']['claimName']
        wal.require_text(self.state_claim, 'missing Management state claim name')
        self.management_mounts(template, self.state_claim)
        state = wal.get('pvc', self.state_claim)
        self.require(state['status']['phase'] == 'Bound' and not state['metadata'].get('deletionTimestamp'),
                     'Management state PVC is not retained and Bound')
        self.controller = wal.get('statefulset', STATEFULSET)
        spec = self.controller['spec']
        policy = spec.get('persistentVolumeClaimRetentionPolicy', {})
        self.require(spec['replicas'] == 2 and spec['updateStrategy']['type'] == 'OnDelete'
                     and all(policy.get(key, 'Retain') == 'Retain' for key in ('whenScaled', 'whenDeleted')),
                     'Gateway needs OnDelete, two replicas and retained claims')
        self.cm = wal.get('configmap', wal.AUTHORITY_CONFIGMAP)
        self.config = wal.get('configmap', SYNC_MAP)
        self.sync_raw = self.config['data']['sync.json']
        self.sync = json.loads(self.sync_raw, object_pairs_hook=wal.unique_object)
        self.require(self.sync.get('gateway_namespace') == self.profile['namespace']
                     and self.sync.get('gateway_service_account') == 'hiroute-gateway',
                     'Management sync.json Gateway scope differs')
        self.key = {wal.AUTHORITY_DIRECTORY + key: key for key in (self.v1, self.v2)}.get(
            self.sync.get('usage_authority_file'))
        self.require((self.key == self.v1 and 'usage_authority_reload' not in self.sync)
                     or (self.key == self.v2 and self.sync.get('usage_authority_reload') == self.reload),
                     'Management sync.json has an unexpected WAL file or reload configuration')
        if stopped:
            self.require(self.baseline is not None, 'offline recovery requires the anchored preflight baseline')
            self.check_stopped()
            self.epoch = {'workspace_id': self.profile['workspace'],
                          'control_epoch': self.baseline['identity']['epoch']}
        else:
            _, self.epoch = wal.management_epoch(self.profile['workspace'], layout=self.layout)
        _, static, self.static_bindings, _, _ = wal.live_snapshot(self.cm, self.epoch, True)
        self.static = static['registrations']
        self.mounts = {entry['holder']['pod_name']: entry for entry in self.static['mounts']}
        self.require(set(self.mounts) == set(PODS), 'static authority must cover both claim lineages')
        self.identity = {
            'context': self.profile['context'], 'namespace': self.profile['namespace'],
            'workspace': self.profile['workspace'], 'epoch': self.epoch['control_epoch'],
            'resources': {key: value['metadata']['uid'] for key, value in (
                ('statefulset', self.controller), ('deployment', self.deployment),
                ('state-pvc', state), ('authority-configmap', self.cm), ('management-configmap', self.config))},
            'claims': {name: self.mounts[name]['volume']['claim_uid'] for name in PODS},
        }
        if self.baseline is None:
            self.require(initial and self.key == self.v1 and self.v2 not in self.cm['data'],
                         'start with preflight --apply on the original static deployment')
        else:
            self.require(self.baseline['identity'] == self.identity,
                         'deployment, claim, or control epoch differs from preflight')
            self.require(all(self.static_bindings.get(wal.producer_key(b['producer'])) == b
                             for b in self.baseline['producers']),
                         'static authority lost or changed a preflight producer')

    def gateway(self, name, *, pointer=False, inherited_pointers=None):
        wal = self.wal
        pod = wal.get('pod', name)
        all_pods = wal.kube_json(['get', 'pods', '-o', 'json'])['items']
        fingerprint, _, uid, _ = wal.gateway_mount(
            name, pod, self.identity['resources']['statefulset'], self.epoch['workspace_id'], all_pods)
        self.require(uid == self.identity['claims'][name], f'{name}: original PVC UID changed')
        holder = dict(self.mounts[name]['holder'], pod_uid=fingerprint[0])
        if pointer:
            container = wal.named(pod['spec']['containers'], 'gateway')
            declared = [env for env in container.get('env', []) if env.get('name') == POINTER]
            if inherited_pointers is not None and not declared:
                valid = wal.kube(['exec', name, '-c', 'gateway', '--', 'sh', '-ec',
                                  RUNTIME_POINTER_PROBE, 'sh', POINTER, wal.CURRENT_PRODUCER])
                self.require(valid == b'valid\n', f'{name}: running process lacks the expected registration pointer')
                inherited_pointers.append(name)
            else:
                self.require(declared == [{'name': POINTER, 'value': wal.CURRENT_PRODUCER}],
                             f'{name}: live Pod lacks the expected registration pointer environment')
            process, filename, pid1 = wal.live_process(name, holder, self.epoch, include_pid1=True)
            registration = wal.kube(['exec', name, '-c', 'gateway', '--', 'head', '-c', '65537',
                                     wal.WAL_DIRECTORY + '/' + filename])
            self.require(wal.process_status(wal.get('pod', name), 'gateway') == fingerprint,
                         f'{name}: container changed while reading the original registration')
            return holder, fingerprint, (process, filename, pid1), wal.producer_coordinates(name, filename, registration)
        return holder, fingerprint

    def preflight(self, apply):
        self.read(initial=True)
        inherited_pointers = []
        details = {}
        bindings = self.static_bindings
        if self.key == self.v2:
            template = self.wal.named(self.controller['spec']['template']['spec']['containers'], 'gateway')
            self.require([env for env in template.get('env', []) if env.get('name') == POINTER]
                         == [{'name': POINTER, 'value': self.wal.CURRENT_PRODUCER}],
                         'Gateway template lacks the expected registration pointer; preserve it during image updates')
            self.receiver()
            _, bindings, _, revoked = self.active_bindings()
            details['static_binding_mismatches'] = sum(
                bindings.get(key) != row for key, row in self.static_bindings.items())
            holders = {}
            for name in PODS:
                holder, _, _, producers = self.current_gateway(name, inherited_pointers=inherited_pointers)
                self.require(all(self.wal.producer_key(p) not in revoked for p in producers),
                             f'{name}: current producer has been revoked')
                holders[name] = holder
            self.check_sources()
        else:
            holders = {name: self.gateway(name)[0] for name in PODS}
        if self.baseline is None:
            self.require(all(holders[name] == self.mounts[name]['holder'] for name in PODS),
                         'initial Pod holders do not match installed static authority')
            self.require(len(self.static_bindings) >= self.profile['minimum_initial_producers'],
                         'static authority contains fewer producers than the reviewed baseline')
            pod, fingerprint = self.management_pod()
            self.projection(pod)
            self.require(not self.checkpoint_exists(pod), 'a live checkpoint already exists')
            directory = str(Path(self.checkpoint).parent)
            self.wal.kube(['exec', pod['metadata']['name'], '-c', 'management', '--', 'sh', '-ec',
                           'test -d "$1" && test -w "$1" && test "$(readlink -f "$1")" = "$1"',
                           'sh', directory])
            self.check_management(pod, fingerprint)
            if apply:
                self.wal.save_json(self.out / BASELINE, {'identity': self.identity,
                    'holders': holders, 'producers': self.static['producers']})
        if inherited_pointers:
            details['image_pointer_pods'] = inherited_pointers
            details['image_pointer_requirement'] = (
                'Preserve the effective registration pointer during same-Pod image updates. '
                'OnDelete does not apply the template environment to existing Pods.')
        self.report('preflight', mode=self.key, identity=self.identity, holders=holders,
                    producers=len(bindings), baseline_saved=bool(self.baseline or apply), **details)

    def report(self, stage, **values):
        print(json.dumps({'stage': stage, **values}), flush=True)

    def patch(self, stage, kind, name, operations, apply, **changes):
        self.report(stage, action=('apply' if apply else 'preview') if operations else 'unchanged', **changes)
        if apply and operations:
            self.wal.apply_patch(self.out, kind, name, operations)

    def takeover_scope(self):
        self.require(self.key == self.v2 or self.v2 not in self.cm['data'],
                     'finish or roll back the staged v2 transition before transferring a holder')
        return {'identity': self.identity, 'authority_key': self.key,
                'authority_sha256': digest(self.cm['data'][self.key]), 'sync_sha256': digest(self.sync_raw)}

    def bound_volume(self, name, fingerprint):
        wal = self.wal
        pod = wal.get('pod', name)
        self.require(not pod['spec'].get('hostPID') and not pod['spec'].get('shareProcessNamespace'),
                     'WAL takeover requires a container-local PID namespace')
        node = pod['spec'].get('nodeName')
        wal.require_text(node, 'Gateway Pod has no assigned node')
        claim_name = 'wal-' + name
        claim = wal.get('pvc', claim_name)
        uid = self.identity['claims'][name]
        self.require(claim['metadata']['uid'] == uid and claim['status']['phase'] == 'Bound'
                     and not claim['metadata'].get('deletionTimestamp'), 'original WAL PVC is no longer bound')
        pv_name = claim['spec'].get('volumeName')
        wal.require_text(pv_name, 'WAL PVC has no bound PV')
        pv = wal.get('pv', pv_name)
        ref = pv['spec']['claimRef']
        pv_uid = pv['metadata'].get('uid')
        wal.require_text(pv_uid, 'WAL PV UID is missing')
        self.require(not pv['metadata'].get('deletionTimestamp') and pv['status']['phase'] == 'Bound'
                     and (ref['namespace'], ref['name'], ref['uid']) == (self.profile['namespace'], claim_name, uid),
                     'PV claimRef does not match the original WAL PVC')
        self.require(wal.process_status(wal.get('pod', name), 'gateway') == fingerprint,
                     'Gateway container changed while observing its volume')
        return {'claim_name': claim_name, 'claim_uid': uid, 'pv_name': pv_name, 'pv_uid': pv_uid, 'node': node}

    def takeover_before(self, args):
        scope = self.takeover_scope()
        management, management_process, _ = self.receiver(allow_original=True)
        name = args.pod
        holder, fingerprint = self.gateway(name)
        mounts, _, _, _ = self.active_bindings()
        self.require(holder == mounts[name]['holder'], 'capture the authorized old holder before replacement')
        for peer in PODS:
            if peer != name:
                self.require(self.gateway(peer)[0] == mounts[peer]['holder'],
                             f'{peer}: finish the previous handover before capturing this holder')
        pod = self.wal.get('pod', name)
        container = self.wal.named(pod['spec']['containers'], 'gateway')
        if self.key == self.v2 or any(env.get('name') == POINTER for env in container.get('env', [])):
            _, current, process, producers = self.current_gateway(name)
            self.require(current == fingerprint, 'old Gateway changed while capturing its process')
            old_process = registration_evidence(fingerprint, process, producers)
        else:
            old_process = {'container': fingerprint, 'pid1': self.wal.gateway_pid1(name)}
        volume = self.bound_volume(name, fingerprint)
        self.check_management(management, management_process)
        value = {'schema': BEFORE_SCHEMA, 'scope': scope, 'holder': holder, 'process': old_process,
                 'bound_volume': volume, 'management_container': management_process, 'captured_at': int(time.time())}
        raw = encode(value)
        sha = digest(raw)
        filename = f'kind-takeover-before-{sha}.json'
        if args.record:
            self.wal.atomic_write(self.out / filename, raw.encode())
        self.report('takeover-before', observation=value, before_sha256=sha, before_file=filename,
                    recorded=args.record)

    def read_before(self, path):
        raw = self.wal.private_input(path, 65536, 'old-holder observation')
        value = json.loads(raw, object_pairs_hook=self.wal.unique_object)
        self.require(isinstance(value, dict) and value.get('schema') == BEFORE_SCHEMA
                     and type(value.get('captured_at')) is int and value.get('scope') == self.takeover_scope(),
                     'old-holder observation is for another scope or obsolete authority/configuration')
        return value, hashlib.sha256(raw).hexdigest()

    def takeover_subject(self, before, before_sha, volume, old, new, fingerprint, process, producers):
        name = new['pod_name']
        self.require(old == before['holder'] and old != new
                     and dict(old, pod_uid=fingerprint[0]) == new
                     and volume == self.mounts[name]['volume'],
                     'takeover does not match the authorized old and observed replacement holders')
        bound = self.bound_volume(name, fingerprint)
        self.require(all(bound[key] == before['bound_volume'][key]
                         for key in ('claim_name', 'claim_uid', 'pv_name', 'pv_uid')),
                     'replacement is outside the observed original PVC/PV binding')
        pod, management_process = self.management_pod()
        self.check_management(pod, management_process)
        self.check_sources()
        return {'before_sha256': before_sha, 'replacement_holder': new, 'volume': volume,
                'replacement_process': registration_evidence(fingerprint, process, producers),
                'bound_volume': bound, 'management_container': management_process}

    def takeover_preview(self, path):
        before, sha = self.read_before(path)
        self.receiver(allow_original=True)
        mounts, _, _, _ = self.active_bindings()
        name = before['holder']['pod_name']
        mount = mounts[name]
        holder, fingerprint, process, producers = self.gateway(name, pointer=True)
        subject = self.takeover_subject(before, sha, mount['volume'], mount['holder'], holder,
                                        fingerprint, process, producers)
        self.report('takeover-preview', subject=subject, required_records=TAKEOVER_RECORDS)

    def review_takeover(self, args):
        wal = self.wal
        inputs = (args.before_file, args.takeover_file, args.takeover_sha256)
        if not any(inputs):
            return None
        self.require(all(inputs), 'provide --before-file, --takeover-file and the trusted --takeover-sha256')
        before, before_sha = self.read_before(args.before_file)
        raw = wal.private_input(args.takeover_file, 65536, 'operator takeover approval')
        self.require(hashlib.sha256(raw).hexdigest() == args.takeover_sha256,
                     'operator takeover approval differs from its trusted SHA-256')
        approval = json.loads(raw, object_pairs_hook=wal.unique_object)
        self.require(isinstance(approval, dict)
                     and set(approval) == {'schema', 'subject', 'records', 'issued_at', 'expires_at'}
                     and approval['schema'] == APPROVAL_SCHEMA,
                     'local-kind takeover requires a reviewed, time-bound approval')
        records = approval['records']
        self.require(isinstance(records, dict) and set(records) == set(TAKEOVER_RECORDS),
                     'approval must identify the fence, drain and exclusive transfer records')
        for name in TAKEOVER_RECORDS:
            record = wal.private_input(args.takeover_file.parent / (name + '.record'),
                                       wal.MAX_PROJECTION_BYTES, name + ' record')
            self.require(record.strip() and hashlib.sha256(record).hexdigest() == records[name],
                         f'{name}: trusted record is empty or its SHA-256 differs')

        def authorize(volume, old, new, fingerprint, process, producers):
            subject = self.takeover_subject(before, before_sha, volume, old, new, fingerprint, process, producers)
            self.require(approval['subject'] == subject, 'takeover approval does not match the observed subject')
            issued, expires = approval['issued_at'], approval['expires_at']
            self.require(type(issued) is int and type(expires) is int
                         and before['captured_at'] <= issued <= time.time() < expires
                         and expires - issued <= self.profile['takeover_approval_max_seconds'],
                         'takeover approval is expired, premature, or exceeds its validity window')

        return authorize

    def gateway_template(self, apply):
        self.require(self.key == self.v1 and self.v2 not in self.cm['data'], 'initial template stage requires static mode')
        containers = self.controller['spec']['template']['spec']['containers']
        index, container = next((i, c) for i, c in enumerate(containers) if c['name'] == 'gateway')
        desired = {'name': POINTER, 'value': self.wal.CURRENT_PRODUCER}
        existing = [item for item in container.get('env', []) if item.get('name') == POINTER]
        self.require(not existing or existing == [desired], 'conflicting Gateway pointer environment')
        ops = []
        if not existing:
            path = f'/spec/template/spec/containers/{index}/env'
            change = ({'op': 'add', 'path': path + '/-', 'value': desired} if 'env' in container
                      else {'op': 'add', 'path': path, 'value': [desired]})
            ops = self.wal.cas_identity(self.controller) + [change]
        self.patch('gateway-template', 'statefulset', STATEFULSET, ops, apply,
                   env=desired, strategy='OnDelete')

    def register_static(self, args):
        wal = self.wal
        self.require(self.key == self.v1 and self.v2 not in self.cm['data'],
                     'static registration is closed while a v2 candidate is present')
        name = args.pod
        observed = self.gateway(name, pointer=True)
        holder, fingerprint, process, producers = observed
        for peer in PODS:
            if peer != name:
                self.require(self.gateway(peer)[0] == self.mounts[peer]['holder'],
                             f'{peer}: complete its fenced transfer before changing another holder')
        mount = self.mounts[name]
        old, volume = mount['holder'], mount['volume']
        authorize = self.review_takeover(args)
        if old != holder:
            self.require(authorize is not None, f'{name}: holder changed; reviewed takeover approval required')
            self.receiver(allow_original=True)
        else:
            self.require(authorize is None, 'takeover approval is unused; inspect the current receiver')
        added = []
        for producer in producers:
            binding = {'volume': volume, 'producer': producer}
            prior = self.static_bindings.get(wal.producer_key(producer))
            self.require(prior is None or (prior == binding and old == holder),
                         f'{name}: current producer conflicts with retained authority')
            if prior is None:
                added.append(binding)
        ops = []
        if added or old != holder:
            self.require(self.gateway(name, pointer=True) == observed
                         and wal.management_epoch(self.epoch['workspace_id'], layout=self.layout)[1] == self.epoch,
                         'Gateway process, volume, or control epoch changed while staging static authority')
            if authorize:
                authorize(volume, old, holder, fingerprint, process, producers)
            mount['holder'] = holder
            self.static['producers'].extend(added)
            ops = wal.authority_patch(self.cm, self.v1, encode(self.static))
        self.patch('register-static', 'configmap', wal.AUTHORITY_CONFIGMAP, ops, args.apply,
                   pod=name, previous_holder=old, holder=holder, new_producers=len(added),
                   reload_required=bool(ops))

    def live_value(self):
        return self.wal.live_snapshot(self.cm, self.epoch, False, self.v2)[1]

    def active_bindings(self):
        _, value, bindings, sessions, revoked = self.wal.live_snapshot(
            self.cm, self.epoch, self.key == self.v1, self.key)
        mounts = {m['holder']['pod_name']: m for m in value['registrations']['mounts']}
        self.require(set(mounts) == set(PODS)
                     and all(mounts[name]['volume'] == self.mounts[name]['volume'] for name in PODS),
                     'receiver mount lineages differ from the original ordinal bindings')
        return mounts, bindings, sessions, revoked

    def current_gateway(self, name, *, inherited_pointers=None):
        holder, fingerprint, process, producers = self.gateway(name, pointer=True, inherited_pointers=inherited_pointers)
        mounts, bindings, sessions, _ = self.active_bindings()
        mount = mounts[name]
        self.require(mount['holder'] == holder, 'running holder is outside the configured authority')
        claim = mount['volume']['claim_uid']
        self.require(self.key == self.v1 or sessions[claim]['process_epoch'] == process[0],
                     'running process has not been registered in live authority')
        self.require(all(bindings.get(self.wal.producer_key(p)) == {'volume': mount['volume'], 'producer': p}
                         for p in producers), 'current producers are outside the configured claim')
        return holder, fingerprint, process, producers

    def check_sources(self):
        wal = self.wal
        self.require(all(wal.cas_identity(wal.get('configmap', name)) == wal.cas_identity(cm) for name, cm in (
            (wal.AUTHORITY_CONFIGMAP, self.cm), (SYNC_MAP, self.config)))
            and wal.get('statefulset', STATEFULSET)['metadata']['uid'] == self.identity['resources']['statefulset'],
            'authority, Management configuration, or Gateway controller changed during inspection')

    def reconcile_live(self, *, apply, authorize=None):
        wal = self.wal
        self.require(self.key == self.v2, 'reconcile requires the live authority configuration')
        self.receiver()
        raw, value, changed = wal.plan_reconciliation(self.cm, self.epoch, key=self.v2, layout=self.layout,
                                                       authorize_takeover=authorize)
        if changed:
            if authorize is None:
                self.check_sources()
            return wal.publish_authority(self.out, self.cm, raw, value, apply, self.v2)
        result = {'wal_authority': 'unchanged', 'revision': value['revision']}
        print(json.dumps(result))
        return result

    def stage_v2(self, apply):
        self.require(self.key == self.v1, 'stage v2 while Management is configured for static authority')
        self.receiver()
        for name in PODS:
            self.require(self.gateway(name, pointer=True)[0] == self.mounts[name]['holder'],
                         f'{name}: finish fenced static registration first')
        _, candidate, _ = self.wal.plan_reconciliation(self.cm, self.epoch, initialize=True, layout=self.layout)
        self.require(candidate['registrations'] == self.static,
                     'a current process needs register-static and Management reload before staging v2')
        candidate['revision'] = 1
        existing = self.cm['data'].get(self.v2)
        self.require(existing is None or self.live_value() == candidate,
                     'staged v2 differs; inspect rollback and regenerate the candidate')
        ops = self.wal.authority_patch(self.cm, self.v2, encode(candidate)) if existing is None else []
        self.patch('stage-v2', 'configmap', self.wal.AUTHORITY_CONFIGMAP, ops, apply, key=self.v2,
                   revision=1, retained_producers=len(self.static_bindings), sessions=len(candidate['sessions']))

    def management_pod(self):
        wal = self.wal
        pods = wal.kube_json(['get', 'pods', '-l', self.layout.selector, '-o', 'json'])['items']
        self.require(len(pods) == 1, 'expected one Management Pod')
        pod = pods[0]
        fingerprint = wal.process_status(pod, 'management')
        self.management_mounts(pod['spec'], self.state_claim)
        owners = [ref for ref in pod['metadata'].get('ownerReferences', [])
                  if ref.get('controller') and ref['kind'] == 'ReplicaSet']
        self.require(len(owners) == 1, 'Management Pod has no unique ReplicaSet owner')
        rs = wal.get('replicaset', owners[0]['name'])
        self.require(rs['metadata']['uid'] == owners[0]['uid']
                     and any(ref.get('controller') and ref['kind'] == 'Deployment'
                             and ref['uid'] == self.identity['resources']['deployment']
                             for ref in rs['metadata'].get('ownerReferences', [])),
                     'Management Pod is outside the anchored Deployment')
        return pod, fingerprint

    def mounted(self, pod, path):
        return self.wal.kube(['exec', pod['metadata']['name'], '-c', 'management', '--',
                              'cat', path]).decode()

    def checkpoint_exists(self, pod):
        raw = self.wal.kube(['exec', pod['metadata']['name'], '-c', 'management', '--', 'sh', '-ec',
                             'if [ -e "$1" ] || [ -L "$1" ]; then echo present; else echo absent; fi',
                             'sh', self.checkpoint])
        self.require(raw in (b'present\n', b'absent\n'), 'could not verify checkpoint presence')
        return raw == b'present\n'

    def accepted_checkpoint(self, pod):
        raw = self.wal.kube(['exec', pod['metadata']['name'], '-c', 'management', '--', 'sh', '-ec',
                            'test -f "$1" && test ! -L "$1" && test "$(readlink -f "$1")" = "$1" '
                            '&& head -c "$2" "$1"',
                            'sh', self.checkpoint, str(self.wal.MAX_PROJECTION_BYTES + 1)])
        self.require(len(raw) <= self.wal.MAX_PROJECTION_BYTES, 'accepted checkpoint is oversized')
        return raw.decode()

    def activate(self, apply):
        value = self.live_value()
        if self.key == self.v2:
            self.patch('activate', 'configmap', SYNC_MAP, [], apply, authority_file=self.sync['usage_authority_file'])
            return
        self.receiver()
        pod, fingerprint = self.management_pod()
        self.require(not self.checkpoint_exists(pod), 'checkpoint already exists; recover v2 instead')
        self.require(self.mounted(pod, self.wal.AUTHORITY_DIRECTORY + self.v2) == self.cm['data'][self.v2],
                     'wait for the v2 projection before switching configuration')
        self.check_staged_sessions(value)
        self.check_management(pod, fingerprint)
        self.require(self.wal.get('configmap', self.wal.AUTHORITY_CONFIGMAP)['data'].get(self.v2)
                     == self.cm['data'][self.v2], 'staged v2 content changed')
        path = self.wal.AUTHORITY_DIRECTORY + self.v2
        updated = dict(self.sync, usage_authority_file=path, usage_authority_reload=self.reload)
        ops = self.wal.data_patch(self.config, 'sync.json', encode(updated))
        self.patch('activate', 'configmap', SYNC_MAP, ops, apply,
                   previous_authority_file=self.sync['usage_authority_file'], authority_file=path,
                   reload=self.reload, preserved_sync_fields=len(self.sync) - 1)

    def check_staged_sessions(self, value):
        self.require(value['revision'] == 1 and value['registrations'] == self.static
                     and not value['revoked_producers'], 'expected staged revision 1 with all static history')
        sessions = {entry['claim_uid']: entry['process_epoch'] for entry in value['sessions']}
        for name in PODS:
            holder, _, process, producers = self.gateway(name, pointer=True)
            volume = self.mounts[name]['volume']
            self.require(holder == self.mounts[name]['holder'] and process[0] == sessions[volume['claim_uid']]
                         and all(self.static_bindings.get(self.wal.producer_key(p)) == {'volume': volume, 'producer': p}
                                 for p in producers),
                         f'{name}: staged session is stale; roll back the stage and register the current process')

    def stamp(self):
        if self.key == self.v1:
            authority = self.cm['data'][self.key]
        else:
            live = self.live_value()
            active = {s['claim_uid'] for s in live['sessions'] if s['process_epoch'] is not None}
            authority = encode([m for m in live['registrations']['mounts'] if m['volume']['claim_uid'] in active])
        return self.key + ':' + digest(encode([self.sync, authority]))

    def check_management(self, pod, fingerprint):
        self.require(self.wal.process_status(self.wal.get('pod', pod['metadata']['name']), 'management') == fingerprint,
                     'Management process changed while inspecting WAL state')

    def projection(self, pod):
        self.require(self.mounted(pod, SYNC_PATH) == self.sync_raw
                     and self.mounted(pod, self.wal.AUTHORITY_DIRECTORY + self.key) == self.cm['data'][self.key],
                     'wait for Management to see the exact sync and authority projections')

    def restart_management(self, apply):
        pod, fingerprint = self.management_pod()
        self.projection(pod)
        metadata = self.deployment['spec']['template']['metadata']
        annotation = metadata.get('annotations', {})
        stamp = self.stamp()
        ops = []
        if annotation.get(RECEIVER_STAMP) != stamp:
            if self.key == self.v2:
                if self.checkpoint_exists(pod):
                    self.require(self.accepted_checkpoint(pod) == self.cm['data'][self.v2],
                                 'wait for the accepted checkpoint or recover v2 before restarting Management')
                else:
                    self.require(not annotation.get(RECEIVER_STAMP, '').startswith(self.v2 + ':'),
                                 'requested live rollout has no checkpoint; inspect the state PVC')
                    self.check_staged_sessions(self.live_value())
            self.check_sources()
            change = {'op': 'add', 'path': '/spec/template/metadata/annotations',
                      'value': {RECEIVER_STAMP: stamp}}
            if 'annotations' in metadata:
                change.update(path=change['path'] + '/hiroute.io~1wal-receiver', value=stamp)
            ops = self.wal.cas_identity(self.deployment) + [change]
        self.check_management(pod, fingerprint)
        self.patch('restart-management', 'deployment', DEPLOYMENT, ops, apply, receiver_stamp=stamp)

    def receiver(self, *, allow_original=False):
        pod, fingerprint = self.management_pod()
        self.projection(pod)
        status = self.deployment['status']
        annotation = pod['metadata'].get('annotations', {}).get(RECEIVER_STAMP)
        original = (allow_original and self.key == self.v1 and annotation is None
                    and self.deployment['spec']['template']['metadata'].get('annotations', {}).get(RECEIVER_STAMP) is None
                    and len(self.static_bindings) == len(self.baseline['producers'])
                    and all(self.mounts[name]['holder'] == self.baseline['holders'][name] for name in PODS))
        self.require(status.get('observedGeneration') == self.deployment['metadata']['generation']
                     and all(status.get(k) == 1 for k in ('replicas', 'updatedReplicas', 'availableReplicas'))
                     and (original or annotation == self.stamp()),
                     'complete the Management Recreate rollout for the current receiver and Tier 2 holders')
        revision = None
        if self.key == self.v2:
            self.require(self.accepted_checkpoint(pod) == self.cm['data'][self.v2],
                         'live receiver checkpoint differs from the current projection')
            revision = self.live_value()['revision']
            self.active_bindings()
        self.check_management(pod, fingerprint)
        return pod, fingerprint, revision

    def rollback(self, apply):
        stamp = self.deployment['spec']['template']['metadata'].get('annotations', {}).get(RECEIVER_STAMP, '')
        self.require(not stamp.startswith(self.v2 + ':'),
                     'live rollout was requested; finish activation or recover v2')
        pod, fingerprint = self.management_pod()
        self.require(not self.checkpoint_exists(pod), 'v2 checkpoint exists; use recover-v2 and preserve its floor')
        if self.v2 not in self.cm['data']:
            self.require(self.key == self.v1, 'v2 projection missing while live config is selected')
            self.report('rollback', action='unchanged')
            return
        value = self.live_value()
        self.require(value['revision'] == 1 and value['registrations'] == self.static
                     and not value['revoked_producers'], 'unactivated v2 rollback requires the intact staged revision 1')
        self.check_management(pod, fingerprint)
        if self.key == self.v2:
            # Leave the v2 file in place until the static config is projected.
            updated = dict(self.sync, usage_authority_file=self.wal.AUTHORITY_PATH)
            del updated['usage_authority_reload']
            ops = self.wal.data_patch(self.config, 'sync.json', encode(updated))
            self.patch('rollback', 'configmap', SYNC_MAP, ops, apply, authority_file=self.wal.AUTHORITY_PATH)
        else:
            self.projection(pod)
            self.receiver()
            self.require(not self.checkpoint_exists(pod), 'v2 checkpoint exists; use recover-v2 and preserve its floor')
            ops = self.wal.authority_patch(self.cm, self.v2, None)
            self.patch('rollback', 'configmap', self.wal.AUTHORITY_CONFIGMAP, ops, apply, remove_key=self.v2)

    def check_stopped(self):
        deployment = self.wal.get('deployment', DEPLOYMENT)
        self.wal.management_deployment_spec(deployment, replicas=0)
        self.require(deployment['metadata']['uid'] == self.deployment['metadata']['uid']
                     and deployment['status'].get('observedGeneration') == deployment['metadata']['generation']
                     and not deployment['status'].get('replicas')
                     and not self.wal.kube_json(['get', 'pods', '-l', self.layout.selector,
                                                 '-o', 'json'])['items'],
                     'wait for the anchored Management Deployment to stop')

    def recover_v2(self, apply, accepted_file=None, accepted_sha256=None):
        wal = self.wal
        self.require(bool(accepted_file) == bool(accepted_sha256),
                     'offline recovery requires both accepted checkpoint file and SHA-256')
        if accepted_file:
            accepted = wal.private_input(accepted_file, wal.MAX_PROJECTION_BYTES, 'accepted checkpoint').decode()
            self.require(digest(accepted) == accepted_sha256, 'accepted checkpoint SHA-256 differs')
        else:
            pod, fingerprint = self.management_pod()
            accepted = self.accepted_checkpoint(pod)
        trusted = dict(self.cm, data={self.v2: accepted})
        _, value, bindings, _, _ = wal.live_snapshot(trusted, self.epoch, False, self.v2)
        self.require({m['holder']['pod_name']: m['volume'] for m in value['registrations']['mounts']}
                     == {name: self.mounts[name]['volume'] for name in PODS},
                     'checkpoint mount lineages differ from the anchored ordinal bindings')
        self.require(all(bindings.get(key) == item for key, item in self.static_bindings.items()),
                     'checkpoint does not retain the static history')
        current = self.cm['data'].get(self.v2)
        try:
            projected = json.loads(current, object_pairs_hook=wal.unique_object)
        except (TypeError, ValueError, wal.RegistrationError):
            projected = None
        revision = projected.get('revision') if isinstance(projected, dict) else None
        self.require(type(revision) is not int or revision <= value['revision'],
                     'projection has a newer revision; preserve it for vetted forward repair')
        if accepted_file:
            self.check_stopped()
        else:
            self.check_management(pod, fingerprint)
            self.require(self.accepted_checkpoint(pod) == accepted, 'accepted checkpoint changed during recovery')
        self.check_sources()
        if self.key == self.v1 and current == accepted:
            if not accepted_file:
                self.require(self.mounted(pod, wal.AUTHORITY_DIRECTORY + self.v2) == accepted,
                             'wait for the exact accepted v2 projection before restoring live sync config')
                self.check_management(pod, fingerprint)
            updated = dict(self.sync, usage_authority_file=wal.AUTHORITY_DIRECTORY + self.v2,
                           usage_authority_reload=self.reload)
            ops = wal.data_patch(self.config, 'sync.json', encode(updated))
            self.patch('recover-v2', 'configmap', SYNC_MAP, ops, apply, revision=value['revision'],
                       sha256=digest(accepted), authority_file=updated['usage_authority_file'])
            return
        ops = wal.authority_patch(self.cm, self.v2, accepted) if current != accepted else []
        if ops and apply and current is not None:
            wal.atomic_write(self.out / ('kind-rejected-' + digest(current) + '.json'), current.encode())
        self.patch('recover-v2', 'configmap', wal.AUTHORITY_CONFIGMAP, ops, apply,
                   revision=value['revision'], sha256=digest(accepted))

    def ack(self, args):
        wal = self.wal
        pod, management_fingerprint, revision = self.receiver()
        name = args.pod
        holder, fingerprint, process, producers = self.current_gateway(name)
        _, bindings, _, revoked = self.active_bindings()
        claim = self.identity['claims'][name]
        raw = wal.kube(['exec', pod['metadata']['name'], '-c', 'management', '--', 'sh', '-ec',
                        'cd /state/project && exec /usr/local/bin/hiroute sessions receipt "$1" --output json',
                        'sh', args.receipt_id])
        envelope = wal.parse_json(raw, 'management receipt')
        self.require(envelope.get('status') == 'succeeded' and isinstance(envelope.get('data'), dict),
                     'Management CLI did not return a successful receipt')
        receipt = envelope['data']
        self.require(receipt.get('schema') == 'hiroute.routing-receipt/v1'
                     and receipt.get('receipt_id') == args.receipt_id
                     and receipt.get('request_id') == args.request_id
                     and receipt.get('workspace_id') == self.epoch['workspace_id']
                     and receipt.get('outcome') == 'accepted'
                     and receipt.get('facts_completeness') == 'complete',
                     'management did not return the exact complete accepted receipt')
        stream = receipt['producer']['stream']
        producer = {k: stream[k] for k in ('producer_epoch', 'producer_id', 'stream_id')}
        producer['stream'] = 'execution_fact'
        identity = wal.producer_key(producer)
        self.require(identity in bindings and identity not in revoked
                     and bindings[identity] == {'volume': self.mounts[name]['volume'], 'producer': producer},
                     'receipt producer is outside the selected claim')
        if args.current:
            self.require(producer in producers, 'receipt is outside this process registration')
        if args.historical:
            self.require(producer not in producers, 'historical ACK requires a retained producer of an older process')
        sequences = [fact['sequence'] for fact in receipt['ordered_facts']]
        self.require(sequences and all(type(seq) is int and seq > 0 for seq in sequences),
                     'receipt does not contain positive execution sequences')
        prefix = wal.confirmed_prefix(self.out, name, self.epoch['workspace_id'],
                                       self.epoch['control_epoch'], producer['producer_epoch'])
        self.require(max(sequences) <= prefix['through'], 'durable prefix has not covered the receipt sequences')
        self.require(self.gateway(name, pointer=True) == (holder, fingerprint, process, producers),
                     'Gateway process or claim changed while verifying the durable ACK')
        self.check_management(pod, management_fingerprint)
        self.check_sources()
        evidence = dict(prefix, request_id=args.request_id, receipt_id=args.receipt_id,
                        receipt_sha256=hashlib.sha256(raw).hexdigest(), max_sequence=max(sequences),
                        revision=revision, pod_uid=fingerprint[0], process_epoch=process[0], claim_uid=claim,
                        control_epoch=self.epoch['control_epoch'], historical=producer not in producers)
        filename = f'{name}.kind-ack-{digest(encode([args.request_id, args.receipt_id]))}.json'
        wal.save_json(self.out / filename, evidence)
        self.report('ack', evidence_file=filename, **evidence)

    def watch_plist(self):
        # A launchd login job runs as the same trusted, non-workload operator.
        environment = {key: os.environ[key] for key in ('KUBE_CONTEXT', 'NS', 'WORKSPACE', 'PATH')}
        environment['WAL_EVIDENCE'] = str(self.out)
        if os.environ.get('KUBECONFIG'):
            kubeconfig = os.environ['KUBECONFIG']
            self.require(all(Path(item).is_absolute() for item in kubeconfig.split(os.pathsep)),
                         'launchd requires absolute KUBECONFIG entries')
            environment['KUBECONFIG'] = kubeconfig
        self.require(all(Path(item).is_absolute() for item in environment['PATH'].split(os.pathsep)),
                     'launchd requires absolute PATH entries')
        script = Path(__file__).with_name('enterprise-wal-registration.py').resolve(strict=True)
        self.wal.atomic_write(self.out / (WATCH_LABEL + '.plist'), plistlib.dumps({
            'Label': WATCH_LABEL, 'ProgramArguments': [sys.executable, str(script), 'kind', 'watch', '--apply'],
            'EnvironmentVariables': environment, 'RunAtLoad': True, 'KeepAlive': True, 'ThrottleInterval': 30,
        }))
        self.report('watch-plist', label=WATCH_LABEL)

    def watch_round(self):
        self.read()
        result = self.reconcile_live(apply=True)
        return {'state': result['wal_authority'], 'revision': result['revision'],
                'target': self.identity['resources']['authority-configmap']}

    def watch(self):
        with self.lock('kind-watch.lock'):
            self.wal.save_json(self.out / HEARTBEAT, {
                'state': 'blocked', 'reason': 'first reconciliation pending', 'updated_at': time.time()})
            while True:
                heartbeat = {'state': 'blocked'}
                try:
                    with self.lock('kind-operation.lock'):
                        heartbeat.update(self.watch_round())
                except (self.wal.RegistrationError, OSError, AttributeError, IndexError, KeyError, TypeError, ValueError) as error:
                    if isinstance(error, self.wal.RegistrationError):
                        heartbeat['reason'] = str(error)
                    else:
                        heartbeat['reason'] = 'invalid or unavailable input; run preflight and receiver'
                self.wal.save_json(self.out / HEARTBEAT, dict(heartbeat, updated_at=time.time()))
                time.sleep(self.profile['watch_interval_seconds'])

    def health(self):
        pod, _, revision = self.receiver()
        self.require(self.key == self.v2, 'health requires the live receiver')
        value = self.wal.load_json(self.out / HEARTBEAT)
        try:
            with self.lock('kind-watch.lock'):
                stopped = True
        except self.wal.RegistrationError:
            stopped = False
        self.require(not stopped, 'watch process is not holding its supervisor lock')
        age = time.time() - value['updated_at']
        self.require(0 <= age <= 3 * self.profile['watch_interval_seconds'], 'watch heartbeat expired')
        self.require(value['state'] in ('published', 'unchanged'),
                     'watch blocked: ' + value.get('reason', 'unknown reason'))
        self.require(value['target'] == self.identity['resources']['authority-configmap']
                     and value['revision'] == revision, 'watch has not reconciled the current receiver revision')
        self.report('health', revision=revision, watcher=value['state'], heartbeat_age_seconds=int(age),
                    management_pod_uid=pod['metadata']['uid'])


def run(args, wal, out):
    cutover = Cutover(wal, out)
    if args.stage == 'watch':
        cutover.watch()
        return
    if args.stage == 'watch-plist':
        cutover.watch_plist()
        return
    # Read-only health must not contend with the mutation lock: otherwise it
    # would routinely fail while the watcher is making a round.
    if args.stage in ('health', 'receiver', 'ack'):
        cutover.read()
        if args.stage == 'health':
            cutover.health()
        elif args.stage == 'receiver':
            pod, _, revision = cutover.receiver()
            gateway = None
            if args.pod:
                holder, fingerprint, process, producers = cutover.current_gateway(args.pod)
                gateway = {'holder': holder, 'claim_uid': cutover.identity['claims'][args.pod],
                           **registration_evidence(fingerprint, process, producers)}
            tier2 = cutover.sync.get('tier2')
            cutover.report('receiver', mode=cutover.key, revision=revision, pod_uid=pod['metadata']['uid'],
                           gateway=gateway, tier2=('managed' if tier2 and tier2.get('managed_capture')
                                                   else 'static' if tier2 else 'disabled'))
        else:
            cutover.ack(args)
        return
    with cutover.lock('kind-operation.lock'):
        if args.stage == 'preflight':
            cutover.preflight(args.apply)
            return
        if args.stage == 'recover-v2':
            cutover.read(stopped=bool(args.accepted_file))
            cutover.recover_v2(args.apply, args.accepted_file, args.accepted_sha256)
            return
        cutover.read()
        if args.stage == 'reconcile':
            cutover.reconcile_live(apply=args.apply, authorize=cutover.review_takeover(args))
        elif args.stage == 'register-static':
            cutover.register_static(args)
        elif args.stage == 'takeover-before':
            cutover.takeover_before(args)
        elif args.stage == 'takeover-preview':
            cutover.takeover_preview(args.before_file)
        else:
            getattr(cutover, args.stage.replace('-', '_'))(args.apply)
