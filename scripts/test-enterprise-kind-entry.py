#!/usr/bin/env python3
"""Test the kind entry locally, or probe an operator-started loopback entry."""
import argparse
from contextlib import ExitStack, closing, contextmanager
import http.client
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import socket
import tempfile
import threading
import time
from types import SimpleNamespace
import unittest
from unittest.mock import patch

import enterprise_kind_entry as entry


@contextmanager
def running(server):
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        yield server.server_port
    finally:
        server.shutdown()
        server.server_close()
        thread.join()


def endpoint(label='a', uid='uid-a', **conditions):
    return {'targetRef': {'kind': 'Pod', 'namespace': 'ns', 'name': entry.PODS[label], 'uid': uid},
            'conditions': {'ready': True, 'serving': True, **conditions}}


def listing(*endpoints):
    return {'items': [{'metadata': {'ownerReferences': [{'kind': 'Service', 'uid': 'service'}]},
                       'ports': [{'port': 8317, 'protocol': 'TCP'}],
                       'endpoints': list(endpoints)}]}


class DiscoveryTests(unittest.TestCase):
    def endpoints(self, *values):
        return entry.ready_endpoints(listing(*values), 'service', 'ns')

    def test_ready_requires_nonterminating_serving_endpoint(self):
        self.assertEqual(self.endpoints(endpoint(), endpoint('b', 'uid-b')), {'a': 'uid-a', 'b': 'uid-b'})
        for conditions in ({'ready': None}, {'ready': False}, {'serving': False}, {'terminating': True}):
            with self.subTest(conditions=conditions):
                self.assertEqual(self.endpoints(endpoint(**conditions)), {})
        self.assertEqual(entry.ready_endpoints(listing(endpoint()), 'recreated-service', 'ns'), {})
        self.assertEqual(self.endpoints(endpoint(), endpoint()), {'a': 'uid-a'})

    def test_ambiguous_pod_identity_is_rejected(self):
        with self.assertRaises(entry.EntryError):
            self.endpoints(endpoint(), endpoint(uid='new-uid'))

    def test_replacing_uid_and_unready_do_not_keep_old_route(self):
        routes = entry.Routes()
        old = SimpleNamespace(uid='uid-a', port=3, verified=True, ready=lambda: True,
                              alive=lambda: True, stale=lambda uid: uid != 'uid-a',
                              close=lambda: None)
        other = SimpleNamespace(uid='uid-b', port=4, verified=True, ready=lambda: True,
                                alive=lambda: True, stale=lambda uid: False)
        routes.publish({'a': old, 'b': other}, time.monotonic())
        kube = SimpleNamespace(endpoints=lambda: {'b': 'uid-b'})
        discovery = entry.Discovery(kube, routes, None, threading.Event())
        discovery.tunnels = {'a': old, 'b': other}
        self.assertEqual(discovery.refresh(), {'b': other})
        self.assertEqual(discovery.tunnels['a'], old)  # Established stream can still drain.
        self.assertFalse(routes.admits('a', old))
        replacement = SimpleNamespace(uid='new-uid', port=5, verified=False, ready=lambda: True,
                                      stale=lambda uid: False, close=lambda: None)
        kube.endpoints = lambda: {'a': 'new-uid', 'b': 'uid-b'}
        kube.pod_uid = lambda label: 'different-uid'
        with patch.object(entry, 'Tunnel', return_value=replacement):
            self.assertEqual(discovery.refresh(), {'b': other})
        self.assertEqual(discovery.refresh(), {'b': other})
        self.assertNotIn('a', discovery.tunnels)

    def test_stale_snapshot_closes_admission(self):
        routes = entry.Routes()
        routes.publish({'a': object()}, time.monotonic() - entry.FRESH_SECONDS - 1)
        self.assertEqual(routes.candidates(None), [])

    def test_invalid_pool_input_fails_closed(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / 'pool'
            path.write_text('b\n')
            path.chmod(0o600)
            self.assertEqual(entry.allowed_labels(path), {'b'})
            path.write_text('both\na\n')
            with self.assertRaises(entry.EntryError):
                entry.allowed_labels(path)
            path.chmod(0o644)
            with self.assertRaises(entry.EntryError):
                entry.allowed_labels(path)
            path.unlink()
            with self.assertRaises(FileNotFoundError):
                entry.allowed_labels(path)

    def test_backend_timeout_defaults_and_explicit_cli_limits(self):
        self.assertGreater(entry.BACKEND_FIRST_BYTE_SECONDS, 600)
        self.assertGreater(entry.BACKEND_STREAM_IDLE_SECONDS, 600)
        cli = ['entry', '--context', 'kind-test', '--namespace', 'ns',
               '--service', 'hiroute-gateway', 'serve']
        with patch.object(entry, 'Kubernetes'), patch.object(entry, 'serve') as serve, \
                patch('sys.argv', [*cli, '--backend-first-byte-seconds', '720',
                                   '--backend-stream-idle-seconds', '1800']):
            self.assertEqual(entry.main(), 0)
            args = serve.call_args.args[1]
            self.assertEqual(args.backend_first_byte_seconds, 720)
            self.assertEqual(args.backend_stream_idle_seconds, 1800)
        for value in ('0', '-1', 'inf', 'nan', '86401'):
            with self.subTest(value=value), self.assertRaises(argparse.ArgumentTypeError):
                entry.timeout_seconds(value)

    def test_preview_uses_only_kubectl_get_and_legacy_selects_a_pod(self):
        cli = ['--context', 'kind-test', '--namespace', 'ns', '--service', 'hiroute-gateway']
        service = {'metadata': {'uid': 'service'}, 'spec': {
            'type': 'ClusterIP', 'clusterIP': 'None', 'selector': {'app': 'gateway'},
            'ports': [{'port': 8317}]}}
        get = SimpleNamespace(stdout=json.dumps(service).encode())
        slices = SimpleNamespace(stdout=json.dumps(listing(endpoint())).encode())
        with patch.object(entry.subprocess, 'run', side_effect=[get, slices]) as kubectl, \
                patch('sys.argv', ['entry', *cli, 'preview']), patch('sys.stdout'):
            self.assertEqual(entry.main(), 0)
            for call in kubectl.call_args_list:
                self.assertIn('get', call.args[0])
                self.assertNotIn('port-forward', call.args[0])
        with patch.object(entry.subprocess, 'run', side_effect=[get, slices, SimpleNamespace(stdout=b'uid-a')]), \
                patch.object(entry.os, 'execvp') as execute, patch('sys.argv', ['entry', *cli, 'legacy']):
            self.assertEqual(entry.main(), 0)
            self.assertEqual(execute.call_args.args[1][-5:],
                             ['port-forward', '--address', '127.0.0.1,::1', 'pod/hiroute-gateway-0', '18317:8317'])


class Origin(BaseHTTPRequestHandler):
    protocol_version = 'HTTP/1.1'

    def log_message(self, *_args):
        pass

    def do_GET(self):
        body = self.server.label.encode()
        self.send_response(200)
        self.send_header('Content-Length', str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def send_chunk(self, data):
        self.wfile.write(f'{len(data):x}\r\n'.encode() + data + b'\r\n')

    def do_POST(self):
        length, chunked = entry.framing(self.headers)
        body = b''.join(entry.chunked_body(self.rfile) if chunked
                        else entry.fixed_body(self.rfile, length))
        self.server.calls.append((self.path, body))
        # One fixture receipt per actual origin invocation, before sending a reply.
        self.server.bills.append(self.path)
        if self.path == '/lost':
            self.close_connection = True
            return
        if self.path == '/slow-headers':
            time.sleep(0.2)
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        if self.path in ('/slow-headers', '/slow-stream'):
            self.send_header('Connection', 'close')
        self.send_header('Transfer-Encoding', 'chunked')
        self.send_header('X-Hiroute-Entry-Backend', 'forged-by-origin')
        self.end_headers()
        self.send_chunk(b'data: first\n\n')
        if self.path == '/slow-stream':
            time.sleep(0.2)
        if self.path == '/truncated':
            self.close_connection = True
            return
        if self.path == '/held' and not self.server.release.wait(10):
            self.close_connection = True
            return
        self.send_chunk(b'event: response.completed\ndata: done\n\n')
        self.wfile.write(b'0\r\n\r\n')


class EntryTests(unittest.TestCase):
    def setUp(self):
        stack = ExitStack()
        self.addCleanup(stack.close)
        self.origins = {}
        self.tunnels = {}
        for label in entry.PODS:
            origin = ThreadingHTTPServer(('127.0.0.1', 0), Origin)
            origin.label = label
            origin.calls = []
            origin.bills = []
            origin.release = threading.Event()
            port = stack.enter_context(running(origin))
            self.origins[label] = origin
            self.tunnels[label] = SimpleNamespace(uid=label, port=port, alive=lambda: True)
        self.routes = entry.Routes()
        self.drain = entry.Drain()
        self.publish(*entry.PODS)
        self.listeners = {}
        self.servers = {}
        for label in (None, 'a', 'b'):
            server = entry.EntryServer(0, socket.AF_INET, self.routes, label, self.drain)
            self.servers[label] = server
            self.listeners[label] = stack.enter_context(running(server))

    def publish(self, *labels):
        self.routes.publish({label: self.tunnels[label] for label in labels}, time.monotonic())

    def client(self, forced=None):
        return http.client.HTTPConnection('127.0.0.1', self.listeners[forced], timeout=4)

    def get(self, forced=None):
        with closing(self.client(forced)) as conn:
            conn.request('GET', '/v1/models')
            with conn.getresponse() as response:
                return (response.status, response.getheader(entry.BACKEND_HEADER), response.read())

    def test_forced_a_b_and_round_robin(self):
        for label in entry.PODS:
            self.assertEqual(self.get(label), (200, label, label.encode()))
        self.assertEqual([self.get()[1] for _ in range(4)], ['a', 'b', 'a', 'b'])

    def test_held_sse_drains_after_removal_and_post_is_charged_once(self):
        with closing(self.client()) as conn:
            conn.request('POST', '/held', body=b'synthetic fixture')
            with conn.getresponse() as flowing:
                self.assertEqual(flowing.getheader(entry.BACKEND_HEADER), 'a')
                self.assertEqual(flowing.readline(), b'data: first\n')
                try:
                    self.routes.restrict({'b': 'b'})
                    self.assertEqual(self.get('a'), (503, None, b''))
                    self.assertEqual(self.get(), (200, 'b', b'b'))
                    with closing(self.client()) as later:
                        later.request('POST', '/after', body=b'second synthetic fixture')
                        with later.getresponse() as response:
                            self.assertEqual(response.getheader(entry.BACKEND_HEADER), 'b')
                            self.assertIn(b'response.completed', response.read())
                    self.assertEqual(self.origins['a'].bills, ['/held'])
                    self.assertEqual(self.origins['b'].bills, ['/after'])
                finally:
                    self.origins['a'].release.set()
                self.assertIn(b'response.completed', flowing.read())
        self.assertEqual(self.origins['a'].calls, [('/held', b'synthetic fixture')])
        self.assertEqual(self.origins['b'].calls, [('/after', b'second synthetic fixture')])

    def test_slow_headers_use_first_byte_limit_independent_of_stream_idle(self):
        server = self.servers[None]
        server.backend_first_byte_seconds = 0.8
        server.backend_stream_idle_seconds = 0.1
        with closing(self.client()) as conn:
            conn.request('POST', '/slow-headers', body=b'one invocation')
            with conn.getresponse() as response:
                self.assertEqual(response.status, 200)
                self.assertIn(b'response.completed', response.read())
        self.assertEqual(self.origins['a'].bills, ['/slow-headers'])
        self.assertEqual(self.origins['b'].bills, [])

    def test_slow_stream_uses_idle_limit_after_short_header_wait(self):
        server = self.servers[None]
        server.backend_first_byte_seconds = 0.1
        server.backend_stream_idle_seconds = 0.8
        with closing(self.client()) as conn:
            conn.request('POST', '/slow-stream', body=b'one invocation')
            with conn.getresponse() as response:
                self.assertEqual(response.status, 200)
                self.assertEqual(response.readline(), b'data: first\n')
                self.assertIn(b'response.completed', response.read())
        self.assertEqual(self.origins['a'].bills, ['/slow-stream'])
        self.assertEqual(self.origins['b'].bills, [])

    def test_response_header_timeout_does_not_retry_post(self):
        self.servers[None].backend_first_byte_seconds = 0.05
        with closing(self.client()) as conn:
            conn.request('POST', '/slow-headers', body=b'one invocation')
            with conn.getresponse() as response:
                self.assertEqual(response.status, 502)
                self.assertEqual(response.read(), b'')
        self.assertEqual(self.origins['a'].bills, ['/slow-headers'])
        self.assertEqual(self.origins['b'].bills, [])

    def test_response_idle_timeout_closes_stream_without_retry(self):
        self.servers[None].backend_stream_idle_seconds = 0.05
        with closing(self.client()) as conn:
            conn.request('POST', '/slow-stream', body=b'one invocation')
            with conn.getresponse() as response:
                self.assertEqual(response.status, 200)
                with self.assertRaises(http.client.IncompleteRead):
                    response.read()
        self.assertEqual(self.origins['a'].bills, ['/slow-stream'])
        self.assertEqual(self.origins['b'].bills, [])

    def test_post_whose_reply_was_lost_is_not_resent(self):
        with closing(self.client()) as conn:
            conn.request('POST', '/lost', body=b'committed once')
            with conn.getresponse() as response:
                self.assertEqual(response.status, 502)
                self.assertEqual(response.read(), b'')
        self.assertEqual(self.origins['a'].bills, ['/lost'])
        self.assertEqual(self.origins['b'].bills, [])
        self.assertEqual(self.get(), (200, 'b', b'b'))

    def test_preconnect_failure_can_use_other_ready_pod(self):
        with socket.socket() as unavailable:
            unavailable.bind(('127.0.0.1', 0))
            self.tunnels['a'].port = unavailable.getsockname()[1]
            with closing(self.client()) as conn:
                conn.request('POST', '/before-handoff', body=b'one delivery')
                with conn.getresponse() as response:
                    self.assertEqual(response.getheader(entry.BACKEND_HEADER), 'b')
                    self.assertIn(b'response.completed', response.read())
        self.assertEqual(self.origins['a'].bills, [])
        self.assertEqual(self.origins['b'].bills, ['/before-handoff'])

    def test_truncated_sse_propagates_as_incomplete_chunked_body(self):
        with closing(self.client()) as conn:
            conn.request('POST', '/truncated', body=b'committed once')
            with conn.getresponse() as response:
                self.assertEqual(response.status, 200)
                with self.assertRaises(http.client.IncompleteRead):
                    response.read()
        self.assertEqual(self.origins['a'].bills, ['/truncated'])
        self.assertEqual(self.origins['b'].bills, [])

    def test_streamed_request_and_ambiguous_framing(self):
        with closing(self.client()) as conn:
            conn.request('POST', '/chunked', body=iter([b'one', b'two']), encode_chunked=True)
            with conn.getresponse() as response:
                self.assertEqual(response.status, 200)
                self.assertIn(b'response.completed', response.read())
        self.assertEqual(self.origins['a'].calls, [('/chunked', b'onetwo')])
        with closing(self.client('b')) as conn:
            conn.request('POST', '/bad', body=b'bad',
                         headers={'Content-Length': '3', 'Transfer-Encoding': 'chunked'})
            with conn.getresponse() as response:
                self.assertEqual(response.status, 400)
        self.assertEqual(self.origins['b'].calls, [])

    def test_both_unavailable_does_not_send_paid_request(self):
        self.publish()
        with closing(self.client()) as conn:
            conn.request('POST', '/held', body=b'never sent')
            with conn.getresponse() as response:
                self.assertEqual(response.status, 503)
        self.assertEqual(self.origins['a'].calls, [])
        self.assertEqual(self.origins['b'].calls, [])

    def test_port_conflict_leaves_other_listener_alone(self):
        with self.assertRaises(OSError):
            entry.EntryServer(self.listeners[None], socket.AF_INET, self.routes, None, self.drain)
        self.assertEqual(self.get(), (200, 'a', b'a'))


def probe():
    parser = argparse.ArgumentParser(description='Read only the Gateway readiness through a running entry')
    parser.add_argument('--probe', type=entry.port_number, required=True)
    parser.add_argument('--host', choices=('127.0.0.1', '::1'), default='127.0.0.1')
    parser.add_argument('--expect', choices=('ab', 'a', 'b', 'closed', 'legacy'), required=True)
    args = parser.parse_args()
    seen = set()
    try:
        for _ in range(6):
            with closing(http.client.HTTPConnection(args.host, args.probe, timeout=4)) as conn:
                conn.request('GET', '/_hiroute/ready')
                with conn.getresponse() as response:
                    label = response.getheader(entry.BACKEND_HEADER)
                    body = response.read(65536)
                    if args.expect == 'closed':
                        entry_status = response.status == 503 and label is None
                    else:
                        entry_status = (response.status == 200 and json.loads(body).get('status') == 'ready'
                                        and (label is None if args.expect == 'legacy'
                                             else label in set(args.expect)))
                    if not entry_status:
                        raise entry.EntryError('unexpected readiness or selected backend')
                    seen.add(label)
        if args.expect == 'ab' and seen != {'a', 'b'}:
            raise entry.EntryError('public entry did not reach both replicas')
    except (entry.EntryError, OSError, ValueError, http.client.HTTPException):
        parser.exit(1, 'entry readiness probe failed\n')
    print(json.dumps({'port': args.probe, 'host': args.host, 'observed': args.expect, 'requests': 6}))


if __name__ == '__main__':
    import sys
    if '--probe' in sys.argv:
        probe()
    else:
        unittest.main()
