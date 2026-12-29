import assert from 'node:assert/strict';
import test from 'node:test';
import { sendModelTest } from '../src/features/models/model-test.ts';
import { CONSOLE_EXPIRED_EVENT, CONSOLE_UNAVAILABLE_EVENT } from '../src/host/console.ts';

test('console test uses session headers, only sends the client key in the body and never retries', async t => {
  const storage = new Map([['hiroute.console.session', 'fixture-session']]);
  globalThis.window = Object.assign(new EventTarget(), { sessionStorage: {
    getItem: key => storage.get(key) ?? null, setItem: (key, value) => storage.set(key, value),
    removeItem: key => storage.delete(key),
  } });
  t.after(() => { delete globalThis.window; });
  const events = [];
  for (const event of [CONSOLE_UNAVAILABLE_EVENT, CONSOLE_EXPIRED_EVENT]) window.addEventListener(event, () => events.push(event));
  const target = { kind: 'gateway', agent_plan_id: 'p', model_alias: 'published', head_revision: 3, protocol: 'messages', client_key: 'client-fixture' };
  const calls = [];
  const results = [{ error: 'authorization', raw: target.client_key }, {}, { reply: 'ok', inputTokens: 0, outputTokens: -1 }];
  t.mock.method(globalThis, 'fetch', async (path, request) => {
    calls.push({ path, request });
    if (!results.length) throw Error('connection dropped');
    return Response.json(results.shift());
  });
  const controller = new AbortController();
  const send = () => sendModelTest(target, 'question', controller.signal);
  assert.deepEqual(await send(), { error: 'authorization' });
  assert.deepEqual(await send(), { error: 'invalid' });
  const result = await send();
  assert.equal(result.reply, 'ok');
  assert.equal(result.inputTokens, 0);
  assert.equal(result.outputTokens, undefined);
  await assert.rejects(send());
  controller.abort();
  assert.equal(calls.length, 4);
  for (const { path, request } of calls) {
    assert.equal(path, '/api/console/v1/workspace/model-test');
    assert.equal(request.headers.get('Authorization'), 'Bearer fixture-session');
    assert.match(request.headers.get('X-HiRoute-Context'), /^[a-f0-9]{32}$/);
    assert.equal(request.credentials, 'omit');
    assert.equal(request.redirect, 'error');
    assert.equal(request.cache, 'no-store');
    assert.equal(request.signal.aborted, true);
    assert.deepEqual(JSON.parse(request.body), { ...target, message: 'question' });
  }
  assert(![...storage.values()].includes(target.client_key));
  assert.deepEqual(events, []);
});
