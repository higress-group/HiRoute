import assert from 'node:assert/strict';
import test from 'node:test';
import {
  clearConsoleSession, consoleTransport, CONSOLE_EXPIRED_EVENT, CONSOLE_UNAVAILABLE_EVENT,
  exchangeConsoleCredential, getActiveConsoleWorkspace, logoutConsole, sessionBearer, setActiveConsoleWorkspace,
} from '../src/host/console.ts';

function setup(t) {
  const store = new Map([['hiroute.console.session', 'a'.repeat(64)]]);
  globalThis.window = Object.assign(new EventTarget(), { sessionStorage: {
    getItem: key => store.get(key) ?? null,
    setItem: (key, value) => store.set(key, value),
    removeItem: key => store.delete(key),
  } });
  const events = [];
  for (const event of [CONSOLE_EXPIRED_EVENT, CONSOLE_UNAVAILABLE_EVENT]) window.addEventListener(event, () => events.push(event));
  t.after(() => { clearConsoleSession(); delete globalThis.window; });
  return { store, events };
}
function deferred() {
  let resolve, reject;
  const promise = new Promise((yes, no) => { resolve = yes; reject = no; });
  return { promise, resolve, reject };
}
const identity = () => Response.json({ session: { id: 'new' }, transport: 'loopback', assets_available: true, capabilities: {} });

test('sign-out immediately ends local access and polling while old session revocation is pending', async t => {
  const { events } = setup(t);
  const revoke = deferred(), oldRead = deferred(), calls = [];
  t.mock.method(globalThis, 'fetch', (url, init) => {
    calls.push({ url, init });
    return init.method === 'DELETE' ? revoke.promise : oldRead.promise;
  });
  setActiveConsoleWorkspace('enterprise/qa');
  const pending = consoleTransport.call('web_confirmation_snapshot');
  const rejected = assert.rejects(pending, { code: 'CONSOLE_AUTH_REQUIRED' });
  const logout = logoutConsole();
  assert.equal(sessionBearer(), null);
  assert.equal(getActiveConsoleWorkspace(), null);
  assert.deepEqual(events, [CONSOLE_EXPIRED_EVENT]);
  assert.equal(calls[0].init.signal.aborted, true);
  await assert.rejects(consoleTransport.call('web_confirmation_snapshot'), { code: 'CONSOLE_AUTH_REQUIRED' });
  assert.equal(calls.length, 2, 'The poll did not reach the server after sign-out');
  assert.equal(calls[1].init.headers.get('Authorization'), 'Bearer ' + 'a'.repeat(64));
  assert.equal(calls[1].init.headers.get('X-HiRoute-Workspace'), null);
  oldRead.resolve(Response.json({ confirmation_id: 'old' }));
  await rejected;
  revoke.resolve(Response.json(null));
  await logout;
  assert.deepEqual(events, [CONSOLE_EXPIRED_EVENT]);
});

for (const outcome of ['401', 'success', 'network', 'body']) test(`old ${outcome} cannot expire or update a new login`, async t => {
  const { events } = setup(t);
  const old = deferred(), body = deferred();
  let oldStarted = false;
  t.mock.method(globalThis, 'fetch', async (url, init) => {
    if (url.endsWith('/desktop_snapshot') && !oldStarted) {
      oldStarted = true;
      if (outcome === 'body') return { ok: true, json: () => body.promise };
      return old.promise;
    }
    if (url.endsWith('/session/token')) return Response.json({ bearer: 'b'.repeat(64) });
    if (url.endsWith('/session')) return identity();
    return Response.json({ current: true });
  });
  const previous = consoleTransport.call('desktop_snapshot');
  const rejected = assert.rejects(previous, { code: 'CONSOLE_AUTH_REQUIRED' });
  await Promise.resolve();
  await exchangeConsoleCredential('token', 'new-token');
  if (outcome === 'network') old.reject(new TypeError('old connection ended'));
  else if (outcome === 'body') body.resolve({ old: true });
  else old.resolve(Response.json({ old: true }, { status: outcome === '401' ? 401 : 200 }));
  await rejected;
  assert.equal(sessionBearer(), 'b'.repeat(64));
  assert.deepEqual(await consoleTransport.call('desktop_snapshot'), { current: true });
  assert.deepEqual(events, []);
});

test('a delayed revocation failure does not interrupt a new login', async t => {
  const { events } = setup(t);
  const revoke = deferred();
  t.mock.method(globalThis, 'fetch', async (url, init) => {
    if (init.method === 'DELETE') return revoke.promise;
    if (url.endsWith('/session/token')) return Response.json({ bearer: 'b'.repeat(64) });
    return identity();
  });
  const logout = logoutConsole();
  await exchangeConsoleCredential('token', 'new-token');
  revoke.resolve(Response.json({ code: 'CONSOLE_AUTH_REQUIRED' }, { status: 401 }));
  await logout;
  assert.equal(sessionBearer(), 'b'.repeat(64));
  assert.deepEqual(events, [CONSOLE_EXPIRED_EVENT]);
});

test('an older credential exchange cannot replace the most recent login', async t => {
  const { events } = setup(t);
  const old = deferred();
  let exchanges = 0;
  t.mock.method(globalThis, 'fetch', async url => {
    if (url.endsWith('/session/token')) {
      if (++exchanges === 1) return old.promise;
      return Response.json({ bearer: 'c'.repeat(64) });
    }
    return identity();
  });
  const previous = exchangeConsoleCredential('token', 'first-token');
  const rejected = assert.rejects(previous, { code: 'CONSOLE_AUTH_REQUIRED' });
  await exchangeConsoleCredential('token', 'second-token');
  old.resolve(Response.json({ bearer: 'b'.repeat(64) }));
  await rejected;
  assert.equal(sessionBearer(), 'c'.repeat(64));
  assert.deepEqual(events, []);
});

test('workspace changes discard old scoped responses even on return, without cancelling cluster reads', async t => {
  const { events } = setup(t);
  const first = deferred(), overview = deferred();
  const signals = [];
  t.mock.method(globalThis, 'fetch', async (url, init) => {
    signals.push(init.signal);
    return url.endsWith('/workspaces/read') ? overview.promise : first.promise;
  });
  setActiveConsoleWorkspace('team/a');
  const read = consoleTransport.call('desktop_snapshot');
  const cluster = consoleTransport.call('cluster_workspaces_read');
  const rejected = assert.rejects(read, { code: 'WORKSPACE_CHANGED' });
  setActiveConsoleWorkspace(null);
  setActiveConsoleWorkspace('team/a');
  first.resolve(Response.json({ outdated: true }));
  overview.resolve(Response.json({ current: true }));
  await rejected;
  assert.equal(signals[0].aborted, true);
  assert.equal(signals[1].aborted, false);
  assert.deepEqual(await cluster, { current: true });
  assert.deepEqual(events, []);
});


test('repeated gateway switches ignore old authorization failures and retain the current session', async t => {
  const { events } = setup(t);
  const { setActiveConsoleWorkspace, getActiveConsoleWorkspace } = await import('../src/host/console.ts');
  const pending = [];
  t.mock.method(globalThis, 'fetch', async (_url, init) => {
    const entry = { ...deferred(), workspace: init.headers.get('X-HiRoute-Workspace'), signal: init.signal };
    pending.push(entry); return entry.promise;
  });
  for (let i = 0; i < 12; i++) {
    const previousWorkspace = 'team/' + (i % 2 ? 'main' : 'qa');
    setActiveConsoleWorkspace(previousWorkspace);
    const old = consoleTransport.call('desktop_snapshot');
    const rejected = assert.rejects(old, { code: 'WORKSPACE_CHANGED' });
    const entry = pending.at(-1);
    assert.equal(entry.workspace, previousWorkspace);
    setActiveConsoleWorkspace('team/current');
    assert.equal(entry.signal.aborted, true);
    entry.resolve(Response.json({ code: 'CONSOLE_AUTH_REQUIRED' }, { status: 401 }));
    await rejected;
    assert.equal(getActiveConsoleWorkspace(), 'team/current');
    assert.equal(sessionBearer(), 'a'.repeat(64));
  }
  assert.deepEqual(events, []);
});

for (const [status, code] of [[403, 'WORKSPACE_ARCHIVED'], [404, 'WORKSPACE_NOT_FOUND']]) {
  test(`a current gateway ${status} failure preserves login and remains a scoped failure`, async t => {
    const { events } = setup(t);
    const { setActiveConsoleWorkspace, getActiveConsoleWorkspace } = await import('../src/host/console.ts');
    setActiveConsoleWorkspace('team/missing-or-archived');
    t.mock.method(globalThis, 'fetch', async () => Response.json({ code }, { status }));
    await assert.rejects(consoleTransport.call('desktop_snapshot'), { code });
    assert.equal(getActiveConsoleWorkspace(), 'team/missing-or-archived');
    assert.equal(sessionBearer(), 'a'.repeat(64));
    assert.deepEqual(events, []);
  });
}

test('revoking the current console session stops pending calls and prevents further gateway reads', async t => {
  const { events } = setup(t);
  const { setActiveConsoleWorkspace } = await import('../src/host/console.ts');
  setActiveConsoleWorkspace('team/qa');
  const pending = deferred();
  let calls = 0, oldSignal;
  t.mock.method(globalThis, 'fetch', async (_url, init) => {
    calls++;
    if (calls === 1) { oldSignal = init.signal; return pending.promise; }
    return Response.json({ code: 'CONSOLE_AUTH_REQUIRED' }, { status: 401 });
  });
  const first = consoleTransport.call('desktop_snapshot');
  const rejected = assert.rejects(first, { code: 'CONSOLE_AUTH_REQUIRED' });
  await assert.rejects(consoleTransport.call('workspace_gateway_instances_read'), { code: 'CONSOLE_AUTH_REQUIRED' });
  assert.equal(oldSignal.aborted, true);
  pending.resolve(Response.json({ old: true }));
  await rejected;
  await assert.rejects(consoleTransport.call('desktop_snapshot'), { code: 'CONSOLE_AUTH_REQUIRED' });
  assert.equal(calls, 2);
  assert.equal(sessionBearer(), null);
  assert.deepEqual(events, [CONSOLE_EXPIRED_EVENT]);
});
