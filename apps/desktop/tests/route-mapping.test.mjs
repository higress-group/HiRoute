import assert from 'node:assert/strict';
import test from 'node:test';
import { activePlanSelections, modelLinks, routeChanges } from '../src/features/models/route-mapping.ts';

const en = (_, label) => label;
const pick = binding_id => ({ binding_id });
const candidates = [pick('a'), pick('b')];
const live = { model_alias: 'chat', desired: { mode: 'fixed_model', strategy: { candidates }, limits: { request_timeout_ms: 30000 } } };
const editor = { mode: 'fixed_model', candidates, purpose: '', limits: live.desired.limits, smart: { primary: [pick('unused')] } };
const links = modelLinks(['a', 'b'].map(id => ({ source_id: id, display_name: 'Provider',
  models: [{ model_ref: 'ref/' + id, binding_id: id, upstream_model_id: 'same-model' }] })));

test('mapping follows the published mode and excludes inactive free fallback', () => {
  const plan = { desired: { mode: 'free_first', strategy: { candidates, primary: [pick('c')], primary_fallback: false } } };
  assert.deepEqual(activePlanSelections(plan), candidates);
  plan.desired.strategy.primary_fallback = true;
  assert.deepEqual(activePlanSelections(plan), [...candidates, pick('c')]);
  plan.desired = { mode: 'custom_branches', strategy: { routing: { branches: [{ candidates, primary_candidates: [pick('c')] }] } } };
  assert.deepEqual(activePlanSelections(plan), [...candidates, pick('c')]);
});

test('preview distinguishes binding, order, reasoning and limits even for the same upstream ID', () => {
  assert.equal(links.get('b').modelRef, 'ref/b');
  assert.deepEqual(routeChanges(live, editor, 'chat', links, en), []);
  const changes = routeChanges(live, { ...editor, candidates: [pick('b'), { ...pick('a'), reasoning: { kind: 'budget', tokens: 512 } }],
    limits: { request_timeout_ms: 5000 } }, 'chat-v2', links, en);
  assert.deepEqual(changes.map(r => r.label), ['Client-facing model name (model)', 'Candidate order and reasoning', 'Request timeout (ms)']);
  assert.match(changes[1].before, /Provider · a .* → Provider · b/);
  assert.match(changes[1].after, /Provider · b .* → Provider · a .*512 tokens/);
  assert.equal(changes[2].before, '30000');
});

test('decision changes never expose the classifier payload', () => {
  const smart = { economy: candidates, primary: [], classifier: { kind: 'local_rules' } };
  const plan = { ...live, desired: { ...live.desired, mode: 'smart_saving', strategy: smart } };
  const changes = routeChanges(plan, { ...editor, mode: 'smart_saving',
    smart: { ...smart, classifier: { kind: 'decision_service', service: { id: 'private-data' } } } }, 'chat', links, en);
  assert.deepEqual(changes.map(r => r.label), ['Decision model']);
  assert.doesNotMatch(JSON.stringify(changes), /private-data/);
});
