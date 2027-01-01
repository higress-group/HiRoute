import assert from 'node:assert/strict';
import { CdpClient, evaluate, navigate, waitFor } from './cdp-client.mjs';

const panel = `document.querySelector('.upstream-capture-records')`;
const payload = `${panel}?.querySelector('pre')`;
const cursors = `rawRetention.cursors`;
const button = label => `[...document.querySelectorAll('button')].find(node => node.textContent.trim() === ${JSON.stringify(label)})`;
const unavailable = `!${payload} && !${button('Download retained bytes')} && !${button('More upstream attempts')}`;

// The fixture controls the response from the ordinary Run record read path.
function seedViewer(ageDays, retentionDays, language = 'en') {
  const control = window.sessionWindow;
  control.reset();
  control.language = language;
  control.management = true;
  const day = 86_400_000;
  const session = 'observation-session/retention';
  const request = control.makeRequest(session, 0, Date.now() - ageDays * day, { outcome: 'accepted' });
  control.requests[session] = [request];
  const body = text => ({ bytes_base64: btoa(text), observed_bytes: String(text.length), complete: true, truncated: false });
  const state = window.rawRetention = { cursors: [], retentionDays, holdNext: false, failure: '', deleted: false };
  control.handlers.workspace_upstream_capture_attempts = async ({ request_id, after_attempt }) => {
    if (request_id !== request.request_id) throw new Error('Unexpected capture request');
    state.cursors.push(after_attempt);
    const expires = request.started_at_ms + state.retentionDays * day;
    const attempt = ordinal => ({
      capture_id: `retention-${ordinal}`, attempt_ordinal: ordinal, expires_at_ms: expires,
      payload: { request_id, attempt_ordinal: ordinal, upstream_protocol: 'responses', streaming: false,
        request: body(ageDays === 2 ? 'two-day-old body' : 'still-retained body'), response: body('') },
    });
    if (after_attempt !== null) {
      await new Promise(resolve => { state.releaseContinuation = resolve; });
      return { attempts: [attempt(1)], next_after_attempt: null };
    }
    if (state.holdNext) {
      state.holdNext = false;
      await new Promise(resolve => { state.releaseRecheck = resolve; });
    }
    if (state.failure) throw { code: state.failure };
    return !state.deleted && expires > Date.now()
      ? { attempts: [attempt(0)], next_after_attempt: ageDays === 2 ? 0 : null }
      : { attempts: [], next_after_attempt: null };
  };
}

export async function checkSessionDeletion({ sender, port, base, language, scope }) {
  const label = (en, zh) => language === 'en' ? en : zh;
  const openRun = button(label('Run record', '运行记录'));
  const download = button(label('Download retained bytes', '下载保留字节'));
  const more = button(label('More upstream attempts', '更多上游尝试'));
  const cancel = button(label('Cancel', '取消'));
  const confirm = button(label('Continue', '继续'));
  const clear = `[aria-label="${label('Clear this session', '清理此会话')}"]`;
  const dialog = `document.querySelector('[role="dialog"]')`;
  const body = 'two-day-old body';
  const bodyVisible = `${payload}?.textContent === ${JSON.stringify(body)} && !!${download}`;
  const bodyRemoved = `!${panel}?.querySelector('article') && !${payload} && !${download} && !${more} && !getSelection().toString().includes(${JSON.stringify(body)})`;
  const seeEmpty = `${panel}?.textContent.includes(${JSON.stringify(label('No retained upstream raw bodies.', '没有已保留的上游原始正文。'))})`;
  const frames = 'new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)))';
  const { targetId } = await sender.send('Target.createTarget', { url: 'about:blank', newWindow: true });
  let viewer;
  try {
    const targets = await fetch(`http://127.0.0.1:${port}/json/list`).then(response => response.json());
    const target = targets.find(item => item.id === targetId);
    assert.ok(target, 'The separate Console window is missing');
    viewer = new CdpClient(target.webSocketDebuggerUrl);
    await viewer.ready();
    for (const [role, client] of [['sender', sender], ['viewer', viewer]]) {
      const url = new URL(`session-window.html?transport=console&role=${role}&lang=${language}&scope=${scope}`, base).href;
      await navigate(client, url, { width: 1200, height: 813 });
      await waitFor(client, `location.href === ${JSON.stringify(url)} && !!document.querySelector('.sessions-page')`);
      await evaluate(client, `(${seedViewer.toString()})(2, 7, ${JSON.stringify(language)})`);
      await waitFor(client, `${openRun}?.disabled === false`);
    }
    assert.equal(await evaluate(sender, 'location.origin'), await evaluate(viewer, 'location.origin'));
    await evaluate(viewer, `${openRun}.click()`);
    await waitFor(viewer, `!!${panel}?.querySelector('summary')`);
    await evaluate(viewer, `${panel}.querySelector('summary').click()`);
    await waitFor(viewer, bodyVisible);
    await evaluate(viewer, `${more}.click()`);
    await waitFor(viewer, '!!rawRetention.releaseContinuation');
    await evaluate(viewer, `getSelection().selectAllChildren(${payload})`);
    assert.equal(await evaluate(viewer, 'getSelection().toString()'), body);

    for (const client of [sender, viewer]) {
      assert.equal(await evaluate(client, 'document.visibilityState'), 'visible');
      await evaluate(client, `window.visibilityChanges = 0;
        document.addEventListener('visibilitychange', () => window.visibilityChanges++)`);
    }
    await evaluate(viewer, `window.focusEvents = 0; window.addEventListener('focus', () => window.focusEvents++);`);
    await evaluate(sender, `window.deleteSignals = [];
      window.deleteProbe = new BroadcastChannel('hiroute-content-invalidated');
      deleteProbe.onmessage = ({data}) => deleteSignals.push(data);
      window.localInvalidations = 0;
      window.addEventListener('hiroute-content-invalidated', () => window.localInvalidations++);
      sessionWindow.handlers.observation_delete = () => new Promise((resolve, reject) => {
        window.finishDelete = resolve; window.failDelete = reject;
      });`);
    const deletions = `sessionWindow.commands.filter(call => call.command === 'observation_delete').map(call => call.payload.input)`;
    const chooseScope = async () => {
      await evaluate(sender, `document.querySelector(${JSON.stringify(clear)}).click()`);
      await waitFor(sender, `!!${dialog}`);
      await evaluate(sender, `document.querySelector('[name="session-cleanup-scope"][value="${scope}"]').click()`);
    };
    const assertRetained = async () => {
      await evaluate(viewer, frames);
      assert.ok(await evaluate(viewer, bodyVisible), 'The peer lost its preview before successful deletion');
      assert.deepEqual(await evaluate(viewer, cursors), [null, 0]);
      assert.equal(await evaluate(sender, 'localInvalidations'), 0);
      assert.deepEqual(await evaluate(sender, 'deleteSignals'), []);
    };

    await chooseScope();
    await evaluate(sender, `${cancel}.click()`);
    await waitFor(sender, `!${dialog}`);
    assert.deepEqual(await evaluate(sender, deletions), []);

    await chooseScope();
    await evaluate(sender, `${confirm}.click()`);
    await waitFor(sender, `${deletions}.length === 1`);
    await evaluate(sender, 'finishDelete({cancelled: true})');
    await waitFor(sender, `!${dialog}`);
    await assertRetained();

    await chooseScope();
    await evaluate(sender, `${confirm}.click()`);
    await waitFor(sender, `${deletions}.length === 2`);
    await evaluate(sender, `failDelete({code: 'LOCAL_SERVICE_UNAVAILABLE'})`);
    await waitFor(sender, `!!${dialog}?.querySelector('[role="alert"]')`);
    await assertRetained();

    await evaluate(sender, `${confirm}.click()`);
    await waitFor(sender, `${deletions}.length === 3`);
    assert.deepEqual(await evaluate(sender, deletions), Array.from({ length: 3 }, () => ({
      session_id: 'observation-session/retention', data_class: scope, language,
    })));
    await assertRetained();

    // Remove the backing bytes while leaving the peer's session metadata available.
    await evaluate(viewer, 'rawRetention.deleted = true; rawRetention.holdNext = true');
    await evaluate(sender, 'finishDelete({cancelled: false})');
    await waitFor(viewer, '!!rawRetention.releaseRecheck');
    assert.ok(await evaluate(viewer, bodyRemoved), 'The peer retained old data while the recheck was pending');
    await waitFor(sender, `!${dialog}`);
    await evaluate(viewer, 'rawRetention.releaseContinuation()');
    await evaluate(viewer, frames);
    assert.ok(await evaluate(viewer, bodyRemoved), 'An old continuation restored deleted data during the recheck');
    await evaluate(viewer, 'rawRetention.releaseRecheck()');
    await waitFor(viewer, seeEmpty);
    await evaluate(viewer, frames);
    assert.ok(await evaluate(viewer, bodyRemoved));
    assert.deepEqual(await evaluate(viewer, cursors), [null, 0, null]);
    assert.equal(await evaluate(sender, 'localInvalidations'), 1);
    assert.deepEqual(await evaluate(sender, 'deleteSignals'), [null]);
    assert.equal(await evaluate(viewer, 'focusEvents'), 0);
    for (const client of [sender, viewer]) {
      assert.ok(await evaluate(client, `document.visibilityState === 'visible' && visibilityChanges === 0`), 'Both Console windows must stay visible');
    }
  } finally {
    viewer?.close();
    await sender.send('Target.closeTarget', { targetId });
  }
}

export async function checkCaptureRetention({ settings, port, base, changeDays, save, click, shot }) {
  const { targetId } = await settings.send('Target.createTarget', { url: 'about:blank' });
  let viewer;
  try {
    const targets = await fetch(`http://127.0.0.1:${port}/json/list`).then(response => response.json());
    const target = targets.find(item => item.id === targetId);
    assert.ok(target, 'The second Console tab is missing');
    viewer = new CdpClient(target.webSocketDebuggerUrl);
    await viewer.ready();
    await navigate(viewer, new URL('session-window.html?transport=console', base).href, { width: 1200, height: 813 });
    await viewer.send('Page.bringToFront');
    await waitFor(viewer, '!!document.querySelector(".sessions-page") && !document.hidden && document.hasFocus()');

    const seed = async (age, days) => {
      await evaluate(viewer, `(${seedViewer.toString()})(${age}, ${days})`);
      await waitFor(viewer, `${button('Run record')}?.disabled === false`);
      await evaluate(viewer, `${button('Run record')}.click()`);
      await waitFor(viewer, `!!${panel}?.querySelector('summary')`);
      await evaluate(viewer, `${panel}.querySelector('summary').click()`);
      await waitFor(viewer, `!!${payload}`);
    };
    await seed(2, 7);
    assert.equal(await evaluate(viewer, `${payload}.textContent`), 'two-day-old body');
    await shot('retention-two-day-body', viewer);
    await evaluate(viewer, `${button('More upstream attempts')}.click()`);
    await waitFor(viewer, '!!rawRetention.releaseContinuation');
    await evaluate(viewer, `getSelection().selectAllChildren(${payload})`);
    assert.equal(await evaluate(viewer, 'getSelection().toString()'), 'two-day-old body');

    await evaluate(settings, `window.retentionInvalidations = 0;
      window.addEventListener('hiroute-content-invalidated', () => window.retentionInvalidations++);
      captureStorageFixture.conflict(true)`);
    await evaluate(viewer, `window.retentionSignals = [];
      window.retentionProbe = new BroadcastChannel('hiroute-content-invalidated');
      retentionProbe.onmessage = ({data}) => retentionSignals.push(data)`);
    await changeDays('1');
    await save();
    await waitFor(settings, `!!document.querySelector('[role="dialog"]')`);
    await click('Save and remove expired content');
    await waitFor(settings, `document.querySelector('[role="alert"]')?.textContent.includes('revision changed')`);
    assert.equal(await evaluate(settings, 'retentionInvalidations'), 0);
    await evaluate(settings, 'captureStorageFixture.conflict(false); captureStorageFixture.hold(true)');
    await click('Refresh storage status');
    await waitFor(settings, `${button('Save capacity and retention')}?.disabled === false`);
    await save();
    await waitFor(settings, `!!document.querySelector('[role="dialog"]')`);
    await click('Save and remove expired content');
    await waitFor(settings, `captureStorageFixture.trace.filter(item => item.command.endsWith('_set')).length === 2`);
    assert.equal(await evaluate(settings, 'retentionInvalidations'), 0);
    const beforeSave = await evaluate(viewer, cursors);
    assert.deepEqual(beforeSave, [null, 0]);
    assert.equal(await evaluate(viewer, `${payload}.textContent`), 'two-day-old body');

    await evaluate(viewer, 'rawRetention.retentionDays = 1; rawRetention.holdNext = true');
    await evaluate(settings, 'captureStorageFixture.release()');
    await waitFor(settings, 'retentionInvalidations === 1');
    await waitFor(viewer, 'retentionSignals.length && !!rawRetention.releaseRecheck');
    assert.deepEqual(await evaluate(viewer, 'retentionSignals'), [null]);
    assert.deepEqual(await evaluate(viewer, cursors), [null, 0, null]);
    assert.ok(await evaluate(viewer, `${unavailable} && !getSelection().toString().includes('two-day-old body')`));
    await shot('retention-rechecking', viewer);
    await evaluate(viewer, 'rawRetention.releaseRecheck()');
    const empty = `${panel}?.textContent.includes('No retained upstream raw bodies.')`;
    await waitFor(viewer, empty);
    await evaluate(viewer, 'rawRetention.releaseContinuation()');
    await evaluate(viewer, 'new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)))');
    assert.ok(await evaluate(viewer, `${empty} && ${unavailable} && !${panel}.querySelector('article')`), 'Late continuation returned an expired attempt');
    assert.deepEqual(await evaluate(viewer, cursors), [null, 0, null]);
    await shot('retention-expired-body', viewer);

    await viewer.send('Page.navigate', { url: new URL('session-window.html?transport=console&recent', base).href });
    await waitFor(viewer, '!!document.querySelector(".sessions-page") && location.search.includes("recent")');
    await evaluate(viewer, `window.expiryDelay = null;
      window.originalSetTimeout = window.setTimeout;
      window.setTimeout = (callback, delay, ...args) => {
        if (delay >= 0x7fffffff && expiryDelay === null) expiryDelay = delay;
        return originalSetTimeout(callback, delay, ...args);
      }`);
    await seed(0.5, 30);
    await evaluate(viewer, 'window.setTimeout = originalSetTimeout');
    assert.equal(await evaluate(viewer, 'expiryDelay'), 0x7fffffff);
    await evaluate(viewer, `rawRetention.failure = 'UPSTREAM_CAPTURE_UNAVAILABLE'; rawRetention.holdNext = true;
      window.dispatchEvent(new Event('blur')); window.dispatchEvent(new Event('focus')); window.dispatchEvent(new Event('focus'))`);
    await waitFor(viewer, '!!rawRetention.releaseRecheck');
    assert.ok(await evaluate(viewer, unavailable));
    await evaluate(viewer, 'rawRetention.releaseRecheck()');
    await waitFor(viewer, `${panel}?.querySelector('[role="alert"]')?.textContent.includes('UPSTREAM_CAPTURE_UNAVAILABLE')`);
    assert.ok(await evaluate(viewer, unavailable));
    assert.deepEqual(await evaluate(viewer, cursors), [null, null]);
    await evaluate(viewer, `rawRetention.failure = ''; ${panel}.querySelector('[role="alert"] button').click()`);
    await waitFor(viewer, `!!${panel}?.querySelector('summary')`);

    await settings.send('Page.bringToFront');
    await waitFor(viewer, `document.hidden && ${unavailable}`);
    await evaluate(viewer, `rawRetention.failure = 'UPSTREAM_CAPTURE_DENIED';
      window.dispatchEvent(new Event('hiroute-content-invalidated'));
      window.dispatchEvent(new Event('hiroute-content-invalidated'))`);
    assert.deepEqual(await evaluate(viewer, cursors), [null, null, null]);
    await viewer.send('Page.bringToFront');
    await waitFor(viewer, `${panel}?.querySelector('[role="alert"]')?.textContent.includes('UPSTREAM_CAPTURE_DENIED')`);
    assert.ok(await evaluate(viewer, unavailable));
    assert.deepEqual(await evaluate(viewer, cursors), [null, null, null, null]);

    await evaluate(viewer, `rawRetention.failure = ''; ${panel}.querySelector('[role="alert"] button').click()`);
    await waitFor(viewer, `!!${panel}?.querySelector('summary')`);
    await evaluate(viewer, `${panel}.querySelector('summary').click()`);
    await waitFor(viewer, `${payload}?.textContent === 'still-retained body'`);
    const download = await evaluate(viewer, `(async () => {
      const originalClick = HTMLAnchorElement.prototype.click;
      let result;
      HTMLAnchorElement.prototype.click = function () { result = Promise.all([this.download, fetch(this.href).then(reply => reply.text())]); };
      try { ${button('Download retained bytes')}.click(); return await result; }
      finally { HTMLAnchorElement.prototype.click = originalClick; }
    })()`);
    assert.deepEqual(download, ['upstream-attempt-0-request.bin', 'still-retained body']);

    await evaluate(viewer, `window.cleanupSignals = [];
      window.cleanupProbe = new BroadcastChannel('hiroute-content-invalidated');
      cleanupProbe.onmessage = ({data}) => cleanupSignals.push(data)`);
    const cleanupNotice = size => `document.querySelector('.capture-storage-settings').textContent.includes('Ran expired-content cleanup and released ${size}')`;
    await evaluate(settings, 'captureStorageFixture.set({retained_bytes: 0})');
    await click('Clean up expired content');
    await waitFor(settings, cleanupNotice('0 MiB'));
    assert.equal(await evaluate(settings, 'retentionInvalidations'), 1);
    assert.equal(await evaluate(viewer, `${payload}.textContent`), 'still-retained body');

    await evaluate(settings, 'captureStorageFixture.set({retained_bytes: 32 * 1024 * 1024})');
    await evaluate(viewer, 'rawRetention.retentionDays = 0; rawRetention.holdNext = true');
    await click('Clean up expired content');
    await waitFor(settings, cleanupNotice('32 MiB'));
    assert.equal(await evaluate(settings, 'retentionInvalidations'), 2);
    await waitFor(viewer, 'cleanupSignals.length && !!rawRetention.releaseRecheck');
    assert.deepEqual(await evaluate(viewer, 'cleanupSignals'), [null]);
    assert.ok(await evaluate(viewer, unavailable));
    await shot('cleanup-rechecking', viewer);
    await evaluate(viewer, 'rawRetention.releaseRecheck()');
    await waitFor(viewer, empty);
  } finally {
    viewer?.close();
    await settings.send('Target.closeTarget', { targetId });
  }
}
