#!/usr/bin/env python3
"""Run a loopback HTTP entry across two Ready HiRoute Gateway Pods on kind."""
import argparse
from contextlib import ExitStack, closing
import http.client
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import math
import os
from pathlib import Path
import re
import signal
import socket
import stat
import subprocess
import sys
import threading
import time


PODS = {'a': 'hiroute-gateway-0', 'b': 'hiroute-gateway-1'}
GATEWAY_PORT = 8317
FRESH_SECONDS = 8
CLIENT_IDLE_SECONDS = 180
# Leave time for the Gateway's default 600-second first-byte/stream limits.
BACKEND_FIRST_BYTE_SECONDS = 660
BACKEND_STREAM_IDLE_SECONDS = 660
BUFFER = 64 * 1024
BACKEND_HEADER = 'X-Hiroute-Entry-Backend'
PORT_LINE = re.compile(rb'Forwarding from 127\.0\.0\.1:([0-9]+) -> 8317\s*')
TOKEN = re.compile(r"[!#$%&'*+.^_`|~0-9A-Za-z-]+")
HOP = {'connection', 'keep-alive', 'proxy-authenticate', 'proxy-authorization',
       'proxy-connection', 'te', 'trailer', 'transfer-encoding', 'upgrade'}


class EntryError(Exception):
    pass


def ready_endpoints(slices, service_uid, namespace):
    found = {}
    for resource in slices['items']:
        if not any(owner.get('kind') == 'Service' and owner.get('uid') == service_uid
                   for owner in resource['metadata'].get('ownerReferences', [])):
            continue
        if not any(port.get('port') == GATEWAY_PORT and port.get('protocol', 'TCP') == 'TCP'
                   for port in resource.get('ports', [])):
            continue
        for endpoint in resource['endpoints']:
            ref = endpoint.get('targetRef', {})
            name = ref.get('name')
            if (ref.get('kind') != 'Pod' or ref.get('namespace', namespace) != namespace
                    or name not in PODS.values() or not ref.get('uid')):
                raise EntryError('Service contains an unexpected Gateway endpoint')
            conditions = endpoint.get('conditions', {})
            ready = (conditions.get('ready') is True
                     and conditions.get('serving') is not False
                     and conditions.get('terminating') is not True)
            entry = found.setdefault(name, (ref['uid'], ready))
            if entry != (ref['uid'], ready):
                raise EntryError('EndpointSlices disagree about a Gateway Pod')
    return {label: found[name][0] for label, name in PODS.items()
            if name in found and found[name][1]}


class Kubernetes:
    def __init__(self, args):
        self.prefix = ['kubectl', '--context', args.context, '-n', args.namespace]
        self.namespace = args.namespace
        self.service = args.service
        if args.kubeconfig:
            self.prefix.extend(('--kubeconfig', args.kubeconfig))
        service = json.loads(self.read('service', self.service, '-o', 'json'))
        spec = service['spec']
        if (spec.get('type') != 'ClusterIP' or spec.get('publishNotReadyAddresses')
                or not spec.get('selector') or spec.get('externalIPs')
                or not any(p.get('port') == GATEWAY_PORT and p.get('protocol', 'TCP') == 'TCP'
                           for p in spec.get('ports', []))):
            raise EntryError('expected a selector-based, Ready-only internal Gateway Service on 8317')
        self.service_uid = service['metadata']['uid']
        self.headless = spec.get('clusterIP') == 'None'
        self.selector = spec['selector']

    def read(self, *args):
        try:
            return subprocess.run(self.prefix + ['--request-timeout=3s', 'get', *args],
                                  check=True, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                                  stdin=subprocess.DEVNULL, timeout=4).stdout
        except (OSError, subprocess.SubprocessError):
            raise EntryError('kubectl read failed for the selected context/namespace') from None

    def endpoints(self):
        listing = json.loads(self.read('endpointslices.discovery.k8s.io', '-l',
                            'kubernetes.io/service-name=' + self.service, '-o', 'json'))
        return ready_endpoints(listing, self.service_uid, self.namespace)

    def pod_uid(self, label):
        return self.read('pod', PODS[label], '-o', 'jsonpath={.metadata.uid}').decode()

    def forward(self, label, address, port):
        return self.prefix + ['port-forward', '--address', address, 'pod/' + PODS[label],
                              f'{port}:{GATEWAY_PORT}']


class Tunnel:
    def __init__(self, kube, label, uid):
        self.uid = uid
        self.verified = False
        self.port = None
        self.started = time.monotonic()
        self.process = subprocess.Popen(kube.forward(label, '127.0.0.1', ''),
                                        stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                                        stdin=subprocess.DEVNULL, start_new_session=True)
        threading.Thread(target=self.read_port, daemon=True).start()

    def read_port(self):
        # Continue draining kubectl's stdout after the bind announcement.
        with self.process.stdout as output:
            for line in output:
                match = PORT_LINE.fullmatch(line)
                if match:
                    self.port = int(match[1])

    def alive(self):
        return self.process.poll() is None

    def stale(self, uid):
        return (self.uid != uid or not self.alive()
                or (self.port is None and time.monotonic() - self.started > 10))

    def close(self):
        if self.alive():
            self.process.terminate()
        try:
            self.process.wait(timeout=2)
        except subprocess.TimeoutExpired:
            self.process.kill()
            self.process.wait()

    def ready(self):
        if not self.verified or not self.alive() or self.port is None:
            return False
        with closing(http.client.HTTPConnection('127.0.0.1', self.port, timeout=1)) as client:
            try:
                client.request('GET', '/_hiroute/ready', headers={'Connection': 'close'})
                with client.getresponse() as response:
                    return response.status == 200
            except (OSError, http.client.HTTPException):
                return False


def allowed_labels(path):
    if path is None:
        return set(PODS)
    fd = os.open(path, os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW)
    with os.fdopen(fd, 'rb') as stream:
        info = os.fstat(stream.fileno())
        if not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid() or info.st_mode & 0o077:
            raise EntryError('pool file must be an owner-only regular file')
        data = stream.read(17)
        if len(data) > 16:
            raise EntryError('pool file is too large')
        selector = data.strip()
    choices = {b'both': set(PODS), b'a': {'a'}, b'b': {'b'}, b'none': set()}
    if selector not in choices:
        raise EntryError('pool file must contain both, a, b or none')
    return choices[selector]


class Routes:
    def __init__(self):
        self.lock = threading.Lock()
        self.routes = {}
        self.updated = 0
        self.next = 0
        self.stopping = False

    def publish(self, ready, observed_at):
        with self.lock:
            self.routes = ready
            self.updated = observed_at

    def restrict(self, endpoints):
        with self.lock:
            self.routes = {label: tunnel for label, tunnel in self.routes.items()
                           if endpoints.get(label) == tunnel.uid}

    def available(self):
        if self.stopping or time.monotonic() - self.updated > FRESH_SECONDS:
            return {}
        return self.routes

    def candidates(self, forced):
        with self.lock:
            routes = self.available()
            if forced:
                return [(forced, routes[forced])] if forced in routes else []
            ready = list(routes.items())
            if len(ready) < 2:
                return ready
            self.next = 1 - self.next
            return ready if self.next else ready[::-1]

    def admits(self, label, tunnel):
        with self.lock:
            return self.available().get(label) is tunnel and tunnel.alive()

    def stop(self):
        with self.lock:
            self.stopping = True


class Discovery:
    def __init__(self, kube, routes, pool_file, stopping):
        self.kube = kube
        self.routes = routes
        self.pool_file = pool_file
        self.stopping = stopping
        self.tunnels = {}

    def refresh(self):
        enabled = allowed_labels(self.pool_file)
        ready = {}
        endpoints = self.kube.endpoints()
        self.routes.restrict({label: uid for label, uid in endpoints.items() if label in enabled})
        for label, uid in endpoints.items():
            if self.stopping.is_set():
                break
            try:
                tunnel = self.refresh_tunnel(label, uid, label in enabled)
            except (EntryError, OSError):
                # A disappearing Pod or tunnel must not hide the other Ready Pod.
                tunnel = None
            if tunnel is not None:
                ready[label] = tunnel
        return ready

    def refresh_tunnel(self, label, uid, enabled):
        tunnel = self.tunnels.get(label)
        if tunnel and tunnel.stale(uid):
            tunnel.close()
            del self.tunnels[label]
            tunnel = None
        if not enabled:
            return None
        if tunnel is None:
            self.tunnels[label] = Tunnel(self.kube, label, uid)
            return None
        if tunnel.port is not None and not tunnel.verified:
            # The name-based tunnel must belong to the EndpointSlice incarnation.
            if self.kube.pod_uid(label) != uid:
                tunnel.close()
                del self.tunnels[label]
                return None
            tunnel.verified = True
        return tunnel if tunnel.ready() else None

    def run(self):
        previous = None
        while not self.stopping.is_set():
            observed_at = time.monotonic()
            try:
                ready = self.refresh()
                state = ','.join(ready) or 'none'
            except (EntryError, OSError, ValueError, KeyError, TypeError):
                ready = {}
                state = 'none (discovery unavailable)'
            self.routes.publish(ready, observed_at)
            if previous != state:
                print('entry eligible:', state, file=sys.stderr, flush=True)
                previous = state
            self.stopping.wait(1)


def fields(headers):
    items = headers.items()
    if headers.defects or any(not TOKEN.fullmatch(name)
                              or any((ord(c) < 32 and c != '\t') or ord(c) == 127 for c in value)
                              for name, value in items):
        raise EntryError('invalid HTTP headers')
    removed = HOP | {name.strip().lower() for value in headers.get_all('Connection', [])
                     for name in value.split(',')}
    return [(name, value) for name, value in items if name.lower() not in removed]


def framing(headers):
    lengths = headers.get_all('Content-Length', [])
    encodings = headers.get_all('Transfer-Encoding', [])
    if encodings:
        if lengths or len(encodings) != 1 or encodings[0].lower().strip() != 'chunked':
            raise EntryError('unsupported transfer framing')
        return None, True
    if lengths and (len(lengths) != 1 or not re.fullmatch('[0-9]{1,19}', lengths[0].strip())):
        raise EntryError('ambiguous content length')
    return (int(lengths[0]) if lengths else None), False


def fixed_body(stream, remaining):
    while remaining:
        data = stream.read(min(remaining, BUFFER))
        if not data:
            raise EntryError('incomplete HTTP request body')
        remaining -= len(data)
        yield data


def chunked_body(stream):
    while True:
        line = stream.readline(4096)
        if not line.endswith(b'\r\n') or not re.fullmatch(rb'[0-9a-fA-F]{1,16}', line[:-2].split(b';', 1)[0]):
            raise EntryError('invalid HTTP chunk')
        length = int(line[:-2].split(b';', 1)[0], 16)
        if length == 0:
            if stream.readline(2) != b'\r\n':
                raise EntryError('request trailers are unsupported')
            return
        yield from fixed_body(stream, length)
        if stream.read(2) != b'\r\n':
            raise EntryError('incomplete HTTP chunk')


class Proxy(BaseHTTPRequestHandler):
    protocol_version = 'HTTP/1.1'
    timeout = CLIENT_IDLE_SECONDS

    def log_message(self, *_args):
        # Avoid recording request paths, credentials and payloads.
        pass

    def error(self, code):
        self.send_response_only(code)
        self.send_header('Content-Length', '0')
        self.send_header('Connection', 'close')
        self.end_headers()

    def connect_backend(self):
        routes = self.server.routes
        for label, tunnel in routes.candidates(self.server.forced):
            if not routes.admits(label, tunnel):
                continue
            conn = http.client.HTTPConnection('127.0.0.1', tunnel.port, timeout=2)
            try:
                conn.connect()
            except OSError:
                conn.close()
                continue
            if routes.admits(label, tunnel):
                conn.sock.settimeout(CLIENT_IDLE_SECONDS)
                conn.auto_open = False
                return label, conn
            conn.close()
        return None, None

    def proxy(self):
        self.close_connection = True
        if (not self.path.startswith('/') or self.path.startswith('//') or '#' in self.path
                or self.headers.get('Upgrade') or self.headers.get('Trailer')):
            self.error(400)
            return
        try:
            length, chunked = framing(self.headers)
            headers = fields(self.headers)
            if len(self.headers.get_all('Host', [])) > 1:
                raise EntryError('ambiguous host')
        except EntryError:
            self.error(400)
            return
        label, conn = self.connect_backend()
        if conn is None:
            self.error(503)
            return
        with closing(conn):
            try:
                # The handoff starts here. There is no retry after this boundary,
                # even when a write or the response fails before we see headers.
                conn.putrequest(self.command, self.path, skip_host=True, skip_accept_encoding=True)
                dropped = {'content-length', 'expect', 'forwarded', BACKEND_HEADER.lower()}
                for name, value in headers:
                    if name.lower() not in dropped and not name.lower().startswith('x-forwarded-'):
                        conn.putheader(name, value)
                if not any(name.lower() == 'host' for name, _ in headers):
                    conn.putheader('Host', 'localhost')
                conn.putheader('Connection', 'close')
                if chunked:
                    conn.putheader('Transfer-Encoding', 'chunked')
                    body = chunked_body(self.rfile)
                else:
                    if length is not None:
                        conn.putheader('Content-Length', str(length))
                    body = fixed_body(self.rfile, length or 0)
                conn.endheaders(body, encode_chunked=chunked)
                backend_socket = conn.sock
                backend_socket.settimeout(self.server.backend_first_byte_seconds)
                response = conn.getresponse()
                # HTTPConnection detaches sockets for Connection: close responses;
                # the response still owns its readable file until relay finishes.
                backend_socket.settimeout(self.server.backend_stream_idle_seconds)
                with response:
                    return self.relay(response, label)
            except (EntryError, OSError, http.client.HTTPException, ValueError):
                self.error(502)

    def relay(self, response, label):
        length, chunked = framing(response.headers)
        headers = fields(response.headers)
        if response.status < 200:
            raise EntryError('unexpected informational response')
        no_body = self.command == 'HEAD' or response.status in (204, 304)
        recode = chunked and not no_body and self.request_version == 'HTTP/1.1'
        self.send_response_only(response.status)
        for name, value in headers:
            if name.lower() not in ('content-length', BACKEND_HEADER.lower()):
                self.send_header(name, value)
        if recode:
            self.send_header('Transfer-Encoding', 'chunked')
        elif length is not None and response.status != 204:
            self.send_header('Content-Length', str(length))
        self.send_header('Connection', 'close')
        self.send_header(BACKEND_HEADER, label)
        try:
            self.end_headers()
            if no_body:
                return
            while data := response.read1(BUFFER):
                if recode:
                    data = f'{len(data):x}\r\n'.encode() + data + b'\r\n'
                self.wfile.write(data)
            if recode:
                self.wfile.write(b'0\r\n\r\n')
        except (OSError, http.client.HTTPException):
            # After response headers are written, signal truncation by closing.
            pass

    do_GET = do_HEAD = do_POST = do_OPTIONS = proxy


class Drain:
    def __init__(self):
        self.pending = 0
        self.change = threading.Condition()

    def enter(self):
        with self.change:
            if self.pending >= 64:
                return False
            self.pending += 1
            return True

    def leave(self):
        with self.change:
            self.pending -= 1
            self.change.notify_all()

    def wait(self, seconds):
        with self.change:
            return self.change.wait_for(lambda: self.pending == 0, seconds)


class EntryServer(ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_port = False

    def __init__(self, port, family, routes, forced, drain, *,
                 backend_first_byte_seconds=BACKEND_FIRST_BYTE_SECONDS,
                 backend_stream_idle_seconds=BACKEND_STREAM_IDLE_SECONDS):
        self.address_family = family
        self.routes = routes
        self.forced = forced
        self.drain = drain
        self.backend_first_byte_seconds = backend_first_byte_seconds
        self.backend_stream_idle_seconds = backend_stream_idle_seconds
        address = '127.0.0.1' if family == socket.AF_INET else '::1'
        super().__init__((address, port), Proxy)

    def process_request(self, request, client_address):
        if not self.drain.enter():
            self.shutdown_request(request)
            return
        try:
            super().process_request(request, client_address)
        except BaseException:
            self.drain.leave()
            raise

    def process_request_thread(self, request, client_address):
        try:
            super().process_request_thread(request, client_address)
        finally:
            self.drain.leave()

    def handle_error(self, *_args):
        # The stdlib traceback may contain the raw request.
        pass


def serve(kube, args):
    allowed_labels(args.pool_file)
    routes = Routes()
    drain = Drain()
    stopping = threading.Event()
    discovery = Discovery(kube, routes, args.pool_file, stopping)
    worker = threading.Thread(target=discovery.run, daemon=True)
    interrupted = False

    def interrupt(*_args):
        nonlocal interrupted
        interrupted = True

    for sig in (signal.SIGINT, signal.SIGTERM):
        signal.signal(sig, interrupt)
    with ExitStack() as stack:
        # Claim the complete loopback entry before starting any Pod forwarding.
        servers = [stack.enter_context(EntryServer(args.port, family, routes, None, drain,
                                                  backend_first_byte_seconds=args.backend_first_byte_seconds,
                                                  backend_stream_idle_seconds=args.backend_stream_idle_seconds))
                   for family in (socket.AF_INET, socket.AF_INET6) if not args.ipv4_only
                   or family == socket.AF_INET]
        for label, port in (('a', args.port_a), ('b', args.port_b)):
            if port is not None:
                servers.append(stack.enter_context(EntryServer(
                    port, socket.AF_INET, routes, label, drain,
                    backend_first_byte_seconds=args.backend_first_byte_seconds,
                    backend_stream_idle_seconds=args.backend_stream_idle_seconds)))
        for server in servers:
            threading.Thread(target=server.serve_forever, daemon=True).start()
            stack.callback(server.shutdown)
        worker.start()
        try:
            while not interrupted:
                time.sleep(0.1)
        finally:
            deadline = time.monotonic() + args.drain_seconds
            stopping.set()
            routes.stop()
            for server in servers:
                server.shutdown()
                server.server_close()
            worker.join()
            if not drain.wait(max(0, deadline - time.monotonic())):
                print('entry drain deadline reached', file=sys.stderr)
            for tunnel in discovery.tunnels.values():
                tunnel.close()


def port_number(value):
    port = int(value)
    if not 1024 <= port <= 65535:
        raise argparse.ArgumentTypeError('expected unprivileged port (1024–65535)')
    return port


def timeout_seconds(value):
    seconds = float(value)
    if not math.isfinite(seconds) or not 0 < seconds <= 86400:
        raise argparse.ArgumentTypeError('expected a finite timeout greater than 0 and at most 86400 seconds')
    return seconds


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--context', required=True)
    parser.add_argument('--namespace', required=True)
    parser.add_argument('--service', required=True, help='existing ClusterIP or headless Service')
    parser.add_argument('--kubeconfig', type=Path, help='otherwise use the normal kubectl environment')
    sub = parser.add_subparsers(dest='action', required=True)
    sub.add_parser('preview', help='read Service and EndpointSlices without binding or writing')
    run = sub.add_parser('serve', help='run the dual-Pod HTTP entry in the foreground')
    run.add_argument('--port', type=port_number, default=18317)
    run.add_argument('--port-a', type=port_number)
    run.add_argument('--port-b', type=port_number)
    run.add_argument('--pool-file', type=Path)
    run.add_argument('--backend-first-byte-seconds', type=timeout_seconds,
                     default=BACKEND_FIRST_BYTE_SECONDS,
                     help='backend response-header read timeout (default: 660 seconds)')
    run.add_argument('--backend-stream-idle-seconds', type=timeout_seconds,
                     default=BACKEND_STREAM_IDLE_SECONDS,
                     help='backend response-body idle timeout (default: 660 seconds)')
    run.add_argument('--ipv4-only', action='store_true')
    run.add_argument('--drain-seconds', type=int, choices=range(1, 601), metavar='1..600', default=130)
    legacy = sub.add_parser('legacy', help='restore a foreground loopback forward to one Ready Pod')
    legacy.add_argument('--port', type=port_number, default=18317)
    legacy.add_argument('--backend', choices=PODS, default='a')
    legacy.add_argument('--ipv4-only', action='store_true')
    args = parser.parse_args()
    try:
        kube = Kubernetes(args)
        if args.action == 'serve':
            serve(kube, args)
        else:
            ready = kube.endpoints()
            if args.action == 'preview':
                print(json.dumps({'headless': kube.headless, 'endpoint_ready': list(ready),
                                  'gateway_pdb': {'apiVersion': 'policy/v1', 'kind': 'PodDisruptionBudget',
                                      'metadata': {'name': 'hiroute-gateway', 'namespace': args.namespace},
                                      'spec': {'minAvailable': 1,
                                               'selector': {'matchLabels': kube.selector}}}},
                                 indent=2, sort_keys=True))
            else:
                label = args.backend
                if label not in ready or kube.pod_uid(label) != ready[label]:
                    raise EntryError('selected legacy Pod is not Ready or changed UID')
                address = '127.0.0.1' if args.ipv4_only else '127.0.0.1,::1'
                command = kube.forward(label, address, args.port)
                os.execvp(command[0], command)
    except EntryError as error:
        print(f'entry: {error}', file=sys.stderr)
        return 1
    except (OSError, ValueError, KeyError, TypeError):
        print('entry: listener, kubectl or local pool setup failed', file=sys.stderr)
        return 1
    return 0


if __name__ == '__main__':
    sys.exit(main())
