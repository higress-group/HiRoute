import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { stripTypeScriptTypes } from 'node:module';
import { budgetDraft } from '../src/features/key-budgets/types.ts';
import { networkFailureText } from '../src/features/model-connections/native-network.ts';

const source = readFileSync(new URL('../src/features/models/Models.tsx', import.meta.url), 'utf8');
const budgetEditor = readFileSync(new URL('../src/features/key-budgets/KeyBudgetEditor.tsx', import.meta.url), 'utf8');

// Exercise production predicates and async handlers using the existing handler-test approach.
function section(start, end) {
  const first = source.indexOf(start), last = source.indexOf(end, first + start.length);
  assert(first >= 0 && last > first, `Missing production section ${start}`);
  return stripTypeScriptTypes(source.slice(first, last));
}
function bind(code, dependencies, result) {
  return new Function(...Object.keys(dependencies), code + '\nreturn ' + result)(...Object.values(dependencies));
}
const allowanceGuard = section('  const canSaveAllowances =', '  const canReauthorize =');
const selectHandler = section('  function selectEntry(', '  async function recheckSource()');
const recheckHandler = section('  async function recheckSource()', '  async function changeSourceState(');
const cancelHandler = section('  function cancelRecheck()', '  const clusterStatus =');
const recheckProjection = section('  const canRecheck =', '  const reason =');
const recheckMessage = section('function savedDirectRecheckMessage(', 'export function Models(');

function canSaveAllowance(budget) {
  return bind(allowanceGuard, { draft: { keys: [{ budget }] } }, 'canSaveAllowances');
}

test('Console allowance saves ignore inactive, shared, and already configured initial amounts', () => {
  const initial = { ...budgetDraft(), enabled: true, mode: 'once', amount: '10', initial: '4' };
  assert.equal(canSaveAllowance(initial), false);
  assert.equal(canSaveAllowance({ ...initial, initial: '' }), true);
  assert.equal(canSaveAllowance({ ...initial, enabled: false }), true);
  assert.equal(canSaveAllowance({ ...initial, mode: 'shared', sharedId: 'budget/shared' }), true);
  assert.equal(canSaveAllowance({ ...initial, existing: { budget_id: 'budget/saved', revision: 2 } }), true);
  assert.equal(canSaveAllowance(undefined), false);
});

test('the initial amount field follows its host capability and saved-budget state', () => {
  const condition = budgetEditor.match(/\{([^\n{}]+) && <label className="field"><span className="field-label">\{t\('首次可用金额/)[1];
  const visible = (allowInitial, existing) => bind('', { allowInitial, value: { existing } }, condition);
  assert.equal(visible(false, undefined), false);
  assert.equal(visible(true, undefined), true);
  assert.equal(visible(true, { budget_id: 'budget/saved' }), false);
  assert.match(source, /<KeyBudgetEditor[^\n]+allowInitial=\{credentialChangesSupported\}/);
  assert.match(budgetEditor, /allowInitial = true/);
});

function recheckFlow(workstationModelTools = false) {
  let resolve, reject;
  const pending = new Promise((yes, no) => { resolve = yes; reject = no; });
  const state = { selectedSourceId: 'source/a', rechecking: null, recheckError: null, recheckNotice: null, networkFailure: null, evidence: null, calls: 0, cancelled: [] };
  const activeRecheck = { current: null };
  const checkedSource = { source_id: 'source/a', revision: 7, actions: ['recheck'], authentication: { kind: 'api_key' } };
  const props = {
    mutable: true,
    onRecheck: (_source, _checkId, _editRevision, proceed, evidence) => {
      state.calls++;
      state.proceed = proceed;
      state.onEvidence = evidence;
      return pending;
    },
    onCancelRecheck: async checkId => { state.cancelled.push(checkId); },
    onRefresh: async () => {},
  };
  const dependencies = {
    canRecheck: true, source: checkedSource, props, activeRecheck, submittingRef: { current: false },
    clientOperationId: () => 'check/a', recheckRevision: { current: 0 }, workstationModelTools, zh: false,
    text: (_cn, en) => en, networkFailureText, safeErrorCode: error => error.code ?? 'UNKNOWN',
    safeConnectionErrorCode: error => error.code ?? 'UNKNOWN',
    setRechecking: value => { state.rechecking = value; },
    setRecheckError: value => { state.recheckError = value; },
    setRecheckNotice: value => { state.recheckNotice = value; },
    setNetworkFailure: value => { state.networkFailure = value; },
    setCheckEvidence: value => { state.evidence = value; },
  };
  const run = bind(recheckMessage + recheckHandler, dependencies, 'recheckSource');
  const select = bind(selectHandler, {
    ...dependencies, networkDirty: false, setNetworkReveal: () => {}, setStateChangeError: () => {},
    setSelectedSourceId: id => { state.selectedSourceId = id; }, setSelectedModelId: () => {}, setDetailOpen: () => {},
  }, 'selectEntry');
  function view(sourceId = state.selectedSourceId) {
    return bind(recheckProjection, {
      workstationModelTools, savedDirect: true, props, networkDirty: false, draft: null, submitting: false,
      source: { ...checkedSource, source_id: sourceId }, access: 'api', ...state,
    }, '{ canRecheck, sourceRechecking, otherSourceRechecking, sourceRecheckError, sourceRecheckNotice, sourceNetworkFailure }');
  }
  return { state, run, resolve, reject, view, select, cancel: () => bind(cancelHandler, { ...dependencies, rechecking: state.rechecking }, 'cancelRecheck')() };
}

test('switching to another row explains an in-flight check and prevents duplicate checks', async () => {
  const flow = recheckFlow();
  const work = flow.run();
  assert.equal(flow.view('source/a').sourceRechecking, true);
  const other = flow.view('source/b');
  assert.equal(other.sourceRechecking, false);
  assert.equal(other.otherSourceRechecking, true);
  assert.equal(other.canRecheck, false);
  assert.match(source, /\{otherSourceRechecking && <p[^>]+role="status"/);
  assert.match(source, /Another connection is being checked/);
  await flow.run();
  assert.equal(flow.state.calls, 1);
  flow.state.proceed('saving');
  assert.equal(flow.state.rechecking.saving, true);
  flow.resolve('saved');
  await work;
  assert.equal(flow.view('source/b').canRecheck, true);
});

for (const result of ['saved', 'unverified', 'uncertain']) {
  test(`a late ${result} recheck notice stays attached to its original source`, async () => {
    const flow = recheckFlow();
    const work = flow.run();
    flow.select({ source_id: 'source/b' });
    flow.resolve(result);
    await work;
    assert.equal(flow.view().sourceRecheckNotice, null);
    assert.equal(flow.view().sourceRecheckError, null);
    flow.select({ source_id: 'source/a' });
    assert.equal(typeof flow.view().sourceRecheckNotice, 'string');
    assert.equal(flow.state.recheckNotice.sourceId, 'source/a');
  });
}

for (const workstationModelTools of [false, true]) {
  for (const failure of [null, { phase: 'transport_unknown', code: 'NETWORK_FAILED', retryable: true }]) {
    test(`late ${failure ? 'network' : 'credential'} failure stays on its source with workstation tools ${workstationModelTools}`, async () => {
      const flow = recheckFlow(workstationModelTools);
      const work = flow.run();
      flow.reject({ code: 'AUTHENTICATION_REJECTED', networkFailure: failure });
      await work;
      const other = flow.view('source/b');
      assert.equal(other.sourceRecheckError, null);
      assert.equal(other.sourceNetworkFailure, null);
      assert.equal(other.sourceRecheckNotice, null);
      const original = flow.view('source/a');
      assert.equal(typeof original.sourceRecheckError, 'string');
      assert.equal(original.sourceNetworkFailure, failure);
    });
  }
}

test('cancellation keeps the original source and ignores a late completion', async () => {
  const flow = recheckFlow();
  const work = flow.run();
  flow.cancel();
  assert.deepEqual(flow.state.cancelled, ['check/a']);
  assert.equal(flow.state.recheckNotice.sourceId, 'source/a');
  assert.equal(flow.view('source/b').sourceRecheckNotice, null);
  assert.equal(flow.view('source/a').sourceRecheckNotice, 'Check cancelled.');
  flow.resolve('saved');
  await work;
  assert.equal(flow.view('source/a').sourceRecheckNotice, 'Check cancelled.');
});
