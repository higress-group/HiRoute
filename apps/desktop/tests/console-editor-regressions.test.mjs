import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { stripTypeScriptTypes } from 'node:module';
import test from 'node:test';

const read = path => readFileSync(new URL(`../src/${path}`, import.meta.url), 'utf8');
const modelForm = read('features/model-connections/ModelConnectionForm.tsx');

// As in native-network-handlers.test.mjs, exercise the production code with
// injected UI effects because the Node test runner cannot load TSX directly.
function between(source, start, end) {
  const first = source.indexOf(start);
  const last = source.indexOf(end, first + start.length);
  assert(first >= 0 && last > first, `Missing editor code: ${start}`);
  return source.slice(first, last);
}

function bind(source, result, dependencies) {
  return new Function(...Object.keys(dependencies), `${stripTypeScriptTypes(source)}\nreturn ${result}`)(...Object.values(dependencies));
}

test('saved registered Direct connection checks show both option-unavailable alerts', () => {
  const optionUnavailable = between(modelForm, 'const optionUnavailable = ', '  const title = ');
  const guard = between(modelForm, '{error && !busy && (!optionUnavailable', ' && <div ref={errorFeedback}').slice(1);
  const showsAlert = (error, { custom, busy = false, registeredOption = null }) =>
    bind(optionUnavailable, `Boolean(${guard})`, { error, busy, custom, registeredOption });

  for (const code of ['MODEL_CONNECTION_OPTION_UNAVAILABLE', 'MODEL_CONNECTION_OPTIONS_UNAVAILABLE']) {
    // The saved Direct editor uses the custom form and resolves its saved
    // registered option separately from the new-connection picker.
    assert.equal(showsAlert(code, { custom: true }), true);
    assert.equal(showsAlert(code, { custom: true, busy: true }), false);
    assert.equal(showsAlert(code, { custom: false }), false);
    assert.equal(showsAlert(code, { custom: false, registeredOption: {} }), true);
  }
  assert.equal(showsAlert('MODEL_CONNECTION_TRANSPORT_FAILED', { custom: false }), true);
});

function modelExit({ mutable, phase = 'editing', screen = 'manual', append = true, dirty = true, allowDiscard = true }) {
  const events = [];
  const guard = between(modelForm, 'const shouldConfirmDiscard = ', '\n\n  function markCredentialReentry(');
  const close = between(modelForm, 'async function confirmReplacement(', '  async function openDocumentation(');
  const back = between(modelForm, 'function backWithinFlow(', '  function openManual(');
  const actions = bind(guard + '\n' + close + '\n' + back, '{ requestClose, backWithinFlow, confirmReplacement }', {
    props: { mutable, appendTo: append ? {} : undefined }, phase, screen, reviewExisting: append,
    language: 'en', saveCompletedRef: { current: false }, hasUnsavedChanges: () => dirty,
    useDiscardGuard: (_scope, enabled) => events.push(enabled() ? 'guarded' : 'unguarded'),
    confirmDiscard: async () => { events.push('confirm'); return allowDiscard; },
    discardAndClose: kind => events.push(`close:${kind}`), releaseChangedDestinationInput: () => {},
    setError: () => {}, setResult: () => {}, setSelected: () => {}, setScreen: next => events.push(`screen:${next}`),
  });
  return { ...actions, events };
}

test('manual append Back leaves the review form while ordinary manual Back returns to connection', () => {
  const review = modelExit({ mutable: false });
  review.backWithinFlow();
  assert.deepEqual(review.events, ['unguarded', 'close:back']);

  const ordinary = modelExit({ mutable: true, append: false });
  ordinary.backWithinFlow();
  assert.deepEqual(ordinary.events, ['guarded', 'screen:connection']);
});

test('read-only model form closes directly while writable edits and pending saves stay protected', async () => {
  const review = modelExit({ mutable: false });
  await review.requestClose('cancel');
  assert.deepEqual(review.events, ['unguarded', 'close:cancel']);

  const writable = modelExit({ mutable: true, allowDiscard: false });
  assert.equal(await writable.confirmReplacement(), false);
  assert.deepEqual(writable.events, ['guarded', 'confirm']);

  const saving = modelExit({ mutable: false, phase: 'saving' });
  await saving.requestClose('cancel');
  assert.equal(await saving.confirmReplacement(), false);
  assert.deepEqual(saving.events, ['guarded']);
});

for (const form of ['DecisionModelForm', 'DecisionConnectionForm']) {
  test(`${form} only prompts to discard a writable draft`, async () => {
    const source = read(`features/decision-services/${form}.tsx`);
    const guard = between(source, "useDiscardGuard('decisions'", '\n  });') + '\n  });';
    const events = [];
    const register = (mutable, busy = false) => {
      bind(guard, 'undefined', {
        mutable, busy, networkDirty: false, dirty: true, language: 'en', secret: { current: null },
        useDiscardGuard: (_scope, enabled, _language, decide) => { if (enabled) events.push(decide); },
        confirmDiscard: async () => { events.push('confirm'); return true; },
        onCancel: () => events.push('cancel'),
      });
    };
    register(false);
    assert.deepEqual(events, []);
    register(true);
    assert.equal(await events.shift()(), true);
    assert.deepEqual(events.splice(0), ['confirm', 'cancel']);
    register(false, true);
    assert.equal(await events.shift()(), false);
    assert.deepEqual(events, []);
  });
}

test('Agent review changes have no discard guard while local Agent edits remain protected', () => {
  const agents = read('agents.tsx');
  const code = between(agents, 'const dirty = ', '  const queryGeneration = ');
  const dirty = management => bind(code, 'dirty', {
    management, editor: {}, fingerprint: 'changed', baseline: 'saved',
    codexMode: 'profile', baselineCodexMode: 'profile', language: 'en',
    useDiscardGuard: (_scope, enabled) => assert.equal(enabled, !management), confirmEditorReplacement: () => {},
  });
  assert.equal(dirty(true), false);
  assert.equal(dirty(false), true);
});

test('both product model pages receive the same workstation capability derived by the desktop shell', () => {
  const shell = read('product/DesktopApp.tsx');
  const policy = between(shell, 'const workspaceConsole = ', '  const trialInspection = ');
  for (const page of ['ModelManagementPage', 'DecisionServicesPage']) {
    const opening = between(shell, `<${page}\n`, '/>');
    const [, prop] = opening.match(/workstationModelTools=\{([^}]+)\}/) ?? [];
    assert(prop, `${page} must receive the shell's capability`);
    const canUseTools = (management, host) => bind(policy, prop, { management, host });
    assert.equal(canUseTools(true, { workstation_model_tools: true }), false);
    assert.equal(canUseTools(false, { workstation_model_tools: false }), false);
    assert.equal(canUseTools(false, { workstation_model_tools: true }), true);
  }
});
