import assert from 'node:assert/strict';
import test from 'node:test';
import {
  canViewGatewayCluster, clusterState, configurationState, readClusterView, rejectionLabel,
} from '../src/features/gateway-cluster.ts';
import { deriveHomeServiceStatus } from '../src/features/home/state.ts';
import { instances } from './v3/browser/gateway-cluster-fixture.mjs';

test('requires a confirmed management daemon, authorized session and console host', () => {
  for (const host of ['console', 'shell-console']) {
    assert.equal(canViewGatewayCluster('management', host, true), true);
    for (const role of ['all', 'standalone', 'resident', '', undefined, null]) {
      assert.equal(canViewGatewayCluster(role, host, true), false);
    }
    for (const permission of [false, undefined, null, 'true']) {
      assert.equal(canViewGatewayCluster('management', host, permission), false);
    }
  }
  assert.equal(canViewGatewayCluster('management', 'tauri', true), false);
});

test('neither a cached management snapshot nor a read-only or lost connection grants access', () => {
  const current = { management: true, daemon: 'running', recoveryReady: true, gateway: 'not_composed' };
  for (const read of [
    { status: 'loading', previous: current },
    { status: 'error', previous: current },
    { status: 'ready', data: { ...current, daemon: 'read_only' } },
    { status: 'ready', data: { ...current, nativeConnectionLost: true } },
    { status: 'ready', data: { ...current, recoveryReady: false } },
  ]) {
    assert.equal(canViewGatewayCluster('management', 'console', deriveHomeServiceStatus(read).operational), false);
  }
});

test('a historical rejection does not override a newer target with the same revision number', () => {
  const [first] = instances;
  const target = { ...first.target, digest: 'current' };
  const rejected = { ...target, digest: 'previous' };
  assert.equal(configurationState({ ...first, target, confirmed: target, rejected }), 'consistent');
  assert.equal(configurationState({ ...first, target, confirmed: null, rejected }), 'pending');
});

test('two processes report independent confirmations and rejections for one target', () => {
  const [first, second] = instances;
  assert.equal(clusterState({ state: 'ready', instances }), 'observed');
  assert.deepEqual(instances.map(configurationState), ['consistent', 'rejected']);
  assert.equal(configurationState({ ...second, rejected: null }), 'behind');
  assert.equal(configurationState({ ...first, confirmed: null }), 'pending');
  assert.equal(configurationState({ ...second, rejected: { ...second.target, controlEpoch: 'west' } }), 'behind');
  assert.equal(configurationState({ ...first, rejected: second.confirmed }), 'consistent');
});

test('unknown versions and different epochs cannot be compared by revision alone', () => {
  const [first] = instances;
  const other = { ...first.target, controlEpoch: 'west' };
  for (const confirmed of [other, { ...other, revision: '1' }, { ...first.target, digest: 'different' },
    { ...first.target, revision: '9007199254740994' }, { ...first.target, revision: 'invalid' },
    { ...first.target, revision: '18446744073709551616' }]) {
    assert.equal(configurationState({ ...first, confirmed }), 'unknown');
  }
  assert.equal(configurationState({ ...first, target: null }), 'unknown');
  assert.equal(configurationState({ ...first, confirmed: other, rejected: other }), 'unknown');
  assert.equal(configurationState({ ...first, target: { controlEpoch: '', revision: '1' } }), 'unknown');
});

test('stale contact retains the last reported configuration without implying readiness or deletion', () => {
  const stale = { ...instances[0], contact: 'stale' };
  assert.equal(configurationState(stale), 'consistent');
  assert.equal(clusterState({ state: 'ready', instances: [stale] }), 'observed');
  assert.equal(configurationState({ ...stale, confirmed: null, lastContactMs: null }), 'pending');
});

test('only recognized rejection reasons are shown', () => {
  assert.equal(rejectionLabel('DIGEST_MISMATCH', 'en'), 'Digest mismatch');
  assert.equal(rejectionLabel('EXPIRED', 'zh'), '配置已过期');
  for (const reason of ['Bearer private-value', 'EXPIRED\ninternal details', 'toString', undefined]) {
    assert.equal(rejectionLabel(reason, 'zh'), '原因未知');
    assert.equal(rejectionLabel(reason, 'en'), 'Unknown reason');
  }
});

test('only a successful empty observation is an empty list', () => {
  for (const state of ['disconnected', 'loading', 'failed', 'unknown']) {
    assert.equal(clusterState({ state }), state);
  }
  assert.equal(clusterState({ state: 'ready', instances: [] }), 'empty');
});

test('the console accepts complete observations and rejects malformed versions or contact times', () => {
  const reply = { instances, truncated: true };
  assert.deepEqual(readClusterView(reply), { state: 'ready', ...reply });
  const [first] = instances;
  for (const bad of [null, {}, { ...reply, truncated: 'false' }, ...[
    { confirmed: { ...first.target, revision: 123 } }, { rejected: {} },
    { lastContactMs: 'unknown' }, { target: { ...first.target, digest: 'short' } },
  ].map(patch => ({ ...reply, instances: [{ ...first, ...patch }] }))]) {
    assert.throws(() => readClusterView(bad), /RESPONSE_DATA_INVALID/);
  }
});
