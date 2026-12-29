import test from 'node:test';
import assert from 'node:assert/strict';
import {
  applySourceDefault, chooseProvider, currentBundle, draftFromRecord, editBundle, independentPresets,
  nativeService, newNativeDraft, resetToSuggested,
} from '../src/features/decision-services/form-state.ts';

test('OpenAI authoring uses one complete decision preset and unknown connections require a codec', () => {
  assert.equal(new Set(independentPresets.map(preset => preset.id)).size, independentPresets.length);
  const draft = chooseProvider(newNativeDraft('decision/example'), 'openai');
  assert.deepEqual(currentBundle(draft, null), {
    model: 'gpt-6-luna', endpoint: 'https://api.openai.com/v1/decisions', wire_protocol: 'openai_decisions',
  });
  assert.equal(currentBundle(chooseProvider(draft, 'compatible'), null).wire_protocol, null);
});

test('new Token Plan connections use stable System One without changing saved preview revisions', () => {
  const provider = 'bailian-token-plan';
  const endpoint = 'https://token-plan.cn-beijing.maas.aliyuncs.com/compatible-mode/v1/systemone';
  const workspace = applySourceDefault(newNativeDraft('decision/bailian'), []);
  assert.equal(currentBundle(workspace, null).model, 'decision-model');
  const custom = editBundle(workspace, null, { model: 'manual-workspace-id' });
  const plan = chooseProvider(custom, provider);
  assert.deepEqual(currentBundle(plan, null), { model: 'decision-model', endpoint, wire_protocol: 'system_one' });
  assert.equal(currentBundle(chooseProvider(plan, 'bailian-workspace'), null).model, 'manual-workspace-id');
  const resolved = { request_source: 'fallback', request_window_tokens: 32_000 };
  const fresh = nativeService(plan, null, 1, true, 'en', resolved);
  assert.equal(fresh.connection.model, 'decision-model');
  assert.equal(fresh.connection.provider, provider);
  assert.equal(fresh.connection.endpoint, endpoint);
  const auth_header = { name: 'Authorization', value_secret_ref: 'saved/reference' };
  const original = { provider, model: 'decision-model-preview', endpoint, timeout_ms: 10000 };
  for (const connection of [
    { ...original, kind: 'system_one', auth_header },
    { ...original, kind: 'native', wire_protocol: 'system_one', authentication: { kind: 'independent', auth_header } },
  ]) {
    const saved = { id: plan.id, name: 'Existing decision', revision: 3, connection };
    const before = structuredClone(saved);
    const draft = draftFromRecord(saved);
    const restored = chooseProvider(chooseProvider(draft, 'openai'), provider);
    assert.equal(currentBundle(restored, null).model, original.model);
    const updated = nativeService(resetToSuggested(restored, null), null, 4, false, 'en', resolved);
    assert.equal(updated.revision, 4);
    assert.equal(updated.connection.model, 'decision-model');
    assert.deepEqual(updated.connection.authentication.auth_header, auth_header);
    assert.deepEqual(saved, before);
  }
});
