import assert from 'node:assert/strict';
import test from 'node:test';
import {
  canViewGatewayCluster,
  clusterErrorMessage,
  clusterState,
  clusterSummary,
  configurationState,
  readClusterOverview,
  readClusterView,
  rejectionLabel,
  validJoinLimits,
  grantState,
  readJoinCredential,
  nodeIdentity,
  validWorkspaceId,
} from '../src/features/gateway-cluster.ts';
import {
  clearConsoleSession,
  consoleTransport,
  getActiveConsoleWorkspace,
  setActiveConsoleWorkspace,
} from '../src/host/console.ts';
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

test('gateway IDs and join limits reject invalid syntax and fractional or excessive limits', () => {
  for (const id of ['enterprise/main', 'dev', 'team_a/prod-1', 'a.b/c_d']) assert.equal(validWorkspaceId(id), true);
  for (const bad of ['', ' ', '/leading', 'trailing/', 'double//slash', 'bad space', 'a'.repeat(129)]) assert.equal(validWorkspaceId(bad), false);
  for (const pair of [[60, 1], [86400, 1000], [3600, 5]]) assert.equal(validJoinLimits(...pair), true);
  for (const pair of [[59, 1], [86401, 1], [60, 0], [60, 1001], [60.5, 1], [60, 1.1], [NaN, 1]]) assert.equal(validJoinLimits(...pair), false);
});

test('cluster overview parsing and summary aggregate active, archived and instance health', () => {
  const raw = {
    defaultWorkspaceId: 'enterprise/main',
    workspaces: [
      {
        workspaceId: 'enterprise/main',
        displayName: '默认网关',
        status: 'active',
        isDefault: true,
        createdAtMs: 1000,
        updatedAtMs: 2000,
        nodes: [{ nodeId: 'node-a', grantId: 'grant-a', createdAtMs: 1500, revoked: false }],
        grants: [{ grantId: 'grant-a', createdAtMs: 1000, expiresAtMs: 61000, maxNodes: 2, usedNodes: 1, revoked: false }],
        target: instances[0].target,
        instances,
        truncated: false,
        testGatewayOriginConfigured: true,
      },
      {
        workspaceId: 'enterprise/legacy',
        displayName: '归档网关',
        status: 'archived',
        isDefault: false,
        createdAtMs: 500,
        updatedAtMs: 1800,
        nodes: [],
        grants: [],
        target: null,
        instances: [],
        truncated: false,
        testGatewayOriginConfigured: false,
      },
    ],
  };
  const overview = readClusterOverview(raw);
  assert.equal(overview.defaultWorkspaceId, 'enterprise/main');
  assert.equal(overview.workspaces.length, 2);
  assert.deepEqual(clusterSummary(overview.workspaces), {
    activeWorkspaces: 1,
    archivedWorkspaces: 1,
    recentInstances: 1,
    staleInstances: 1,
    registeredNodes: 1,
  });

  for (const bad of [
    null,
    {},
    { defaultWorkspaceId: '', workspaces: [] },
    { ...raw, workspaces: [raw.workspaces[0], raw.workspaces[0]] },
    { ...raw, workspaces: [{ ...raw.workspaces[0], testGatewayOriginConfigured: 'false' }] },
    { ...raw, workspaces: [{ ...raw.workspaces[0], isDefault: false }] },
    ...[
      { nodes: [{ ...raw.workspaces[0].nodes[0], nodeId: 123 }] },
      { nodes: [{ ...raw.workspaces[0].nodes[0], revoked: 'false' }] },
      { nodes: [{ ...raw.workspaces[0].nodes[0], createdAtMs: Number.MAX_SAFE_INTEGER }] },
      { createdAtMs: '1000' },
      { nodes: [raw.workspaces[0].nodes[0], raw.workspaces[0].nodes[0]] },
      { grants: [{ ...raw.workspaces[0].grants[0], usedNodes: 3 }] },
      { grants: [{ ...raw.workspaces[0].grants[0], expiresAtMs: 1 }] },
      { grants: [{ ...raw.workspaces[0].grants[0], grantId: 9 }] },
      { grants: [raw.workspaces[0].grants[0], raw.workspaces[0].grants[0]] },
      { nodes: undefined }, { grants: undefined },
    ].map(change => ({ ...raw, workspaces: [{ ...raw.workspaces[0], ...change }] })),
    { defaultWorkspaceId: 'enterprise/main', workspaces: [{ ...raw.workspaces[0], status: 'draining' }] },
    { defaultWorkspaceId: 'enterprise/main', workspaces: [{ ...raw.workspaces[0], truncated: 'false' }] },
  ]) {
    assert.throws(() => readClusterOverview(bad), /RESPONSE_DATA_INVALID/);
  }
});

test('cluster error mapping localizes known codes and falls back safely', () => {
  assert.match(clusterErrorMessage('WORKSPACE_ALREADY_EXISTS', 'zh'), /已存在/);
  assert.match(clusterErrorMessage('WORKSPACE_DEFAULT_PROTECTED', 'en'), /startup default gateway/);
  assert.match(clusterErrorMessage('NODE_REVOKED', 'zh'), /撤销/);
  assert.match(clusterErrorMessage('UNKNOWN_INTERNAL_DETAIL', 'zh'), /操作失败/);
  assert.match(clusterErrorMessage('UNKNOWN_INTERNAL_DETAIL', 'en'), /Operation failed/);
});

test('console transport injects X-HiRoute-Workspace only on workspace-scoped paths and resets on clear', async () => {
  const store = new Map([['hiroute.console.session', 'a'.repeat(64)]]);
  const prevWindow = globalThis.window;
  const prevFetch = globalThis.fetch;
  const seen = [];
  globalThis.window = {
    sessionStorage: {
      getItem: key => store.get(key) ?? null,
      setItem: (key, value) => { store.set(key, String(value)); },
      removeItem: key => { store.delete(key); },
    },
    dispatchEvent() { return true; },
  };
  globalThis.fetch = async (url, init) => {
    const headers = new Headers(init.headers);
    seen.push({ url: String(url), workspace: headers.get('X-HiRoute-Workspace') });
    return new Response(JSON.stringify({ ok: true }), {
      status: 200,
      headers: { 'Content-Type': 'application/json' },
    });
  };
  try {
    setActiveConsoleWorkspace('  dev/team  ');
    assert.equal(getActiveConsoleWorkspace(), 'dev/team');
    await consoleTransport.call('workspace_gateway_instances_read', {});
    await consoleTransport.call('observation_read', {});
    await consoleTransport.call('cluster_workspaces_read', {});
    assert.deepEqual(seen, [
      { url: '/api/console/v1/workspace/gateway-instances/read', workspace: 'dev/team' },
      { url: '/api/console/v1/command/observation_read', workspace: 'dev/team' },
      { url: '/api/console/v1/cluster/workspaces/read', workspace: null },
    ]);
    clearConsoleSession();
    assert.equal(getActiveConsoleWorkspace(), null);
  } finally {
    globalThis.fetch = prevFetch;
    if (prevWindow === undefined) delete globalThis.window;
    else globalThis.window = prevWindow;
  }
});

test('registered nodes remain distinct from recent contacts, and new node IDs support legacy observations', () => {
  const [legacy] = instances;
  const native = { ...legacy, nodeId: 'node-new' }; delete native.pod;
  assert.equal(nodeIdentity(native), 'node-new');
  assert.equal(nodeIdentity(legacy), legacy.pod);
  const historical = { ...native, instance: 'ns/gateway-0', nodeId: null, contact: 'stale' };
  assert.equal(nodeIdentity(historical), '');
  assert.equal(readClusterView({ instances: [native, historical], truncated: false }).state, 'ready');
  assert.equal(readClusterView({ instances: [native], truncated: false }).state, 'ready');
  assert.throws(() => readClusterView({ instances: [{ ...native, nodeId: 4 }], truncated: false }), /RESPONSE_DATA_INVALID/);
});

test('join credential results validate secret data and show expiry, exhaustion and disablement separately', () => {
  const grant = { grantId: 'grant-a', createdAtMs: 1000, expiresAtMs: 61000, maxNodes: 2, usedNodes: 1, revoked: false };
  assert.equal(grantState(grant, 2000), 'available');
  assert.equal(grantState(grant, 61000), 'expired');
  assert.equal(grantState({ ...grant, usedNodes: 2 }, 2000), 'exhausted');
  assert.equal(grantState({ ...grant, revoked: true }, 2000), 'revoked');
  assert.deepEqual(readJoinCredential({ grant, token: 'fixture-secret' }), { grant, token: 'fixture-secret' });
  for (const value of [{ grant, token: '' }, { grant, token: 'token\nsecret' }, { grant: { ...grant, maxNodes: 0 }, token: 'fixture' }]) {
    assert.throws(() => readJoinCredential(value), /RESPONSE_DATA_INVALID/);
  }
});

test('console join and node administration uses cluster endpoints with explicit gateway scope', async t => {
  const store = new Map([['hiroute.console.session', 'a'.repeat(64)]]);
  const previous = globalThis.window;
  const calls = [];
  globalThis.window = Object.assign(new EventTarget(), { sessionStorage: {
    getItem: key => store.get(key) ?? null, setItem: (key, value) => store.set(key, value), removeItem: key => store.delete(key),
  } });
  t.after(() => { clearConsoleSession(); if (previous === undefined) delete globalThis.window; else globalThis.window = previous; });
  t.mock.method(globalThis, 'fetch', async (url, init) => {
    calls.push({ url, method: init.method, headers: init.headers, body: JSON.parse(init.body) });
    return Response.json({ ok: true });
  });
  setActiveConsoleWorkspace('other/gateway');
  const grant = { workspace_id: 'team/qa', grant_id: 'grant-9' };
  const node = { workspace_id: 'team/qa', node_id: 'node-9' };
  const create = { workspace_id: 'team/qa', ttl_seconds: 60, max_nodes: 1 };
  await consoleTransport.call('cluster_join_token_create', create);
  await consoleTransport.call('cluster_join_token_revoke', grant);
  await consoleTransport.call('cluster_node_revoke', node);
  assert.deepEqual(calls.map(call => [call.url, call.body]), [
    ['/api/console/v1/cluster/join-tokens/create', create],
    ['/api/console/v1/cluster/join-tokens/revoke', grant],
    ['/api/console/v1/cluster/nodes/revoke', node],
  ]);
  for (const call of calls) {
    assert.equal(call.method, 'POST');
    assert.equal(call.headers.get('X-HiRoute-Workspace'), null);
    assert.equal(call.headers.get('Authorization'), 'Bearer ' + 'a'.repeat(64));
  }
});
