import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { stripTypeScriptTypes } from 'node:module';
import test from 'node:test';

const source = readFileSync(new URL('../src/product/ModelManagementPage.tsx', import.meta.url), 'utf8');

function productionBlock(start, end) {
  const first = source.indexOf(start);
  const last = source.indexOf(end, first + start.length);
  assert(first >= 0 && last > first, `Missing production block ${start}`);
  return stripTypeScriptTypes(source.slice(first, last));
}

function connectionNavigation({ reconnectingFrom, appendManual, savedDirectEdit } = {}) {
  const state = {
    adding: true, stage: 'api', notice: 'previous notice',
    reconnect: reconnectingFrom ? { source_id: reconnectingFrom } : null,
    appending: appendManual ? { source_id: 'source/a' } : null,
    manual: Boolean(appendManual), refreshes: 0,
  };
  const dependencies = {
    reconnectingFrom, appendManual, savedDirectEdit,
    setAdding: value => { state.adding = value; },
    setAddStage: value => { state.stage = value; },
    setAddNotice: value => { state.notice = value; },
    setReconnectSnapshot: value => { state.reconnect = value; },
    setAppendingSource: value => { state.appending = value; },
    setAppendManual: value => { state.manual = value; },
    refreshManagement: async () => { state.refreshes += 1; },
  };
  const handlers = new Function(...Object.keys(dependencies),
    productionBlock('  function closeConnectionForm()', '  const connectionForm')
      + '\nreturn { backConnectionForm, closeConnectionForm };')(...Object.values(dependencies));
  return { state, ...handlers };
}

test('Back from reconnect closes the form and clears its captured source', () => {
  const flow = connectionNavigation({ reconnectingFrom: 'source/a', savedDirectEdit: true });
  flow.backConnectionForm();
  assert.deepEqual(flow.state, {
    adding: false, stage: 'choose', notice: '', reconnect: null,
    appending: null, manual: false, refreshes: 1,
  });
  assert.match(source, /onBack=\{backConnectionForm\}/);
});

test('Back and Cancel from manual append clear the form and append state symmetrically', () => {
  for (const exit of ['backConnectionForm', 'closeConnectionForm']) {
    const flow = connectionNavigation({ reconnectingFrom: 'source/a', appendManual: true });
    flow[exit]();
    assert.deepEqual(flow.state, {
      adding: false, stage: 'choose', notice: '', reconnect: null,
      appending: null, manual: false, refreshes: 0,
    });
  }
});

test('Back from a fresh connection returns to the add chooser', () => {
  const flow = connectionNavigation();
  flow.backConnectionForm();
  assert.equal(flow.state.adding, true);
  assert.equal(flow.state.stage, 'choose');
  assert.equal(flow.state.notice, '');
  assert.equal(flow.state.refreshes, 0);
});

function registeredOptionsReader(listConnectionOptions) {
  const state = { options: null, loading: false, error: '', reads: 0 };
  let previousDependencies;
  let cleanup;
  const dependencies = {
    active: true, workstationModelTools: false, trustedAuthority: true,
    backend: { listConnectionOptions: () => { state.reads += 1; return listConnectionOptions(); } },
    setRegisteredOptions: value => { state.options = value; },
    setRegisteredOptionsLoading: value => { state.loading = value; },
    setRegisteredOptionsError: value => { state.error = value; },
    failureCode: cause => cause.code,
    useEffect: (effect, values) => {
      if (previousDependencies && values.every((value, index) => Object.is(value, previousDependencies[index]))) return;
      cleanup?.();
      previousDependencies = values;
      cleanup = effect();
    },
  };
  const run = new Function('management', 'registeredOptionsRetry', ...Object.keys(dependencies),
    productionBlock('  const hasRegisteredSources =', '  function supportsSavedDirect('));
  return {
    state,
    render: (management, retry = 0) => run(management, retry, ...Object.values(dependencies)),
    unmount: () => cleanup?.(),
  };
}

const snapshot = revision => ({ sources: [{ source_id: 'source/a', provenance: 'registered', revision }] });
const settle = () => new Promise(resolve => setImmediate(resolve));

test('management snapshot refreshes retain one registered-options read', async () => {
  const options = { options: [{ connection_option_id: 'option/a' }] };
  const reader = registeredOptionsReader(async () => options);
  reader.render(snapshot(1));
  assert.equal(reader.state.loading, true);
  await settle();
  assert.equal(reader.state.options, options);
  assert.equal(reader.state.loading, false);
  reader.render(snapshot(2));
  reader.render(snapshot(3));
  assert.equal(reader.state.reads, 1);
});

test('registered-options failure reports a retryable error and explicit retry recovers', async () => {
  let fail = true;
  const options = { options: [{ connection_option_id: 'option/a' }] };
  const reader = registeredOptionsReader(async () => {
    if (fail) throw { code: 'OPTIONS_UNAVAILABLE' };
    return options;
  });
  reader.render(snapshot(1));
  await settle();
  assert.equal(reader.state.error, 'OPTIONS_UNAVAILABLE');
  assert.equal(reader.state.loading, false);
  assert.equal(reader.state.options, null);
  reader.render(snapshot(2));
  assert.equal(reader.state.reads, 1);
  fail = false;
  reader.render(snapshot(2), 1);
  assert.equal(reader.state.error, '');
  assert.equal(reader.state.loading, true);
  await settle();
  assert.equal(reader.state.reads, 2);
  assert.equal(reader.state.options, options);
  assert.equal(reader.state.loading, false);
  assert.match(source, /onClick=\{\(\) => setRegisteredOptionsRetry\(current => current \+ 1\)\}/);
});

test('unmounted registered-options reads cannot replace current state', async () => {
  let resolve;
  const reader = registeredOptionsReader(() => new Promise(done => { resolve = done; }));
  reader.render(snapshot(1));
  reader.unmount();
  resolve({ options: [] });
  await settle();
  assert.equal(reader.state.options, null);
});
