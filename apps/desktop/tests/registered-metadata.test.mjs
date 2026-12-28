import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';

import { customApiPrefillOptions, metadataProviderCandidates, metadataProviderOption, registeredModelCandidates, sortMetadataProviders, sortRegisteredOptions, templateEndpointForProtocol } from '../src/features/model-connections/registered-metadata.ts';

const bundle = JSON.parse(readFileSync(new URL('../../../assets/release-facts/current/bundle/model-data.json', import.meta.url)));
const registry = JSON.parse(readFileSync(new URL('../../../assets/release-facts/current/bundle/connector-registry.json', import.meta.url)));
const profiles = new Map(registry.endpoint_profiles.map(profile => [profile.endpoint_profile_id, profile]));
const models = new Map(bundle.data.models.map(model => [model.model_configuration_id, model.display_name]));

function option(id) {
  const registered = registry.connection_options.find(item => item.connection_option_id === id);
  const profile = profiles.get(registered.endpoint_profile_id);
  const known_models = Object.fromEntries(bundle.data.model_endpoint_capabilities
    .filter(capability => capability.endpoint_profile_id === registered.endpoint_profile_id)
    .map(capability => [capability.upstream_model_id, models.get(capability.model_configuration_id)]));
  return { ...registered, endpoints: profile.protocol_endpoints, known_models };
}

function ids(id, modifiedOption = null) {
  return registeredModelCandidates(modifiedOption ?? option(id), bundle.metadata_catalog)
    .map(candidate => candidate.upstream_model_id);
}

for (const modelId of ['gpt-6.2-astra', 'gpt-6.2-sol', 'gpt-6.3-astra']) {
  for (const protocol of ['chat_completions', 'responses']) {
    test(`${modelId}/${protocol} prefills limits and reasoning profiles and keeps manual edits`, async () => {
      const { withRegisteredModels, buildCheckDraft } = await import('../src/features/model-connections/state.ts');
      const openai = option('openai.platform.global.v1');
      const endpoint = openai.endpoints.find(value => value.protocol === protocol);
      assert.ok(endpoint);
      const candidate = registeredModelCandidates({ ...openai, endpoints: [endpoint] }, bundle.metadata_catalog)
        .find(value => value.upstream_model_id === modelId);
      assert.ok(candidate);
      assert.deepEqual(candidate.capability_prefill.context_tokens, { value: 922_000, basis: 'user_declared' });
      assert.deepEqual(candidate.capability_prefill.max_output_tokens, { value: 128_000, basis: 'user_declared' });
      const reasoning = { kind: 'discrete', parameter: 'reasoning_effort', profiles: ['low', 'medium', 'high', 'xhigh', 'max'] };
      assert.deepEqual(candidate.capability_prefill.native_reasoning, { value: reasoning, basis: 'user_declared' });
      const models = withRegisteredModels([], [candidate]);
      const automatic = buildCheckDraft({ provenance: { kind: 'user_configured', configuration_revision: 1 }, models });
      assert.equal(automatic.models[0].capabilities.context_tokens.value, 922_000);
      assert.deepEqual(automatic.models[0].capabilities.native_reasoning, candidate.capability_prefill.native_reasoning);
      const edited = { ...models[0], capabilities: { ...models[0].capabilities,
        context_tokens: { value: 800_000, basis: 'user_declared' },
        max_output_tokens: { value: 64_000, basis: 'user_declared' },
        native_reasoning: { value: { ...reasoning, default_profile: 'low' }, basis: 'user_declared' },
      } };
      const refreshed = withRegisteredModels([edited], [candidate]);
      const manual = buildCheckDraft({ provenance: { kind: 'user_configured', configuration_revision: 1 }, models: refreshed });
      assert.deepEqual(manual.models[0].capabilities, edited.capabilities);
      assert.equal(candidate.capability_prefill.context_tokens.value, 922_000);
      assert.equal(bundle.metadata_catalog.canonical_models.find(value => value.model_key === modelId).context_tokens.value, 1_050_000);
    });
  }
}

test('an endpoint input-budget override takes precedence over the canonical input limit', () => {
  const catalog = { ...bundle.metadata_catalog, endpoint_bindings: bundle.metadata_catalog.endpoint_bindings.map(binding =>
    binding.model_key === 'gpt-6.2-astra' ? { ...binding, capability_overrides: { ...binding.capability_overrides, context_tokens: 824_000 } } : binding) };
  const candidate = registeredModelCandidates(option('openai.platform.global.v1'), catalog)
    .find(value => value.upstream_model_id === 'gpt-6.2-astra');
  assert.equal(candidate.capability_prefill.context_tokens.value, 824_000);
});

test('every built-in API option offers product-scoped metadata or an executable catalog model', () => {
  for (const registered of registry.connection_options.filter(item => item.origin !== 'agent_subscription')) {
    assert.ok(ids(registered.connection_option_id).length > 0, registered.connection_option_id);
  }
});

test('GLM Flash is scoped to both Zhipu and Z.AI API products', () => {
  for (const id of ['zhipu.coding-plan.cn.v1', 'zhipu.general.cn.v1', 'zai.coding-plan.global.v1', 'zai.general.global.v1']) {
    assert.ok(ids(id).includes('glm-5.3-flash'), id);
  }
  assert.ok(ids('zhipu.general.cn.v1').includes('glm-5.3'));
});

test('DeepSeek direct API and Bailian plans retain their own callable IDs', () => {
  assert.ok(ids('deepseek.official.global.v1').includes('deepseek-flash'));
  assert.ok(!ids('deepseek.official.global.v1').includes('deepseek-v4.1-flash'));
  assert.ok(!ids('deepseek.official.global.v1').includes('deepseek-v4-flash'));
  assert.ok(ids('bailian.payg.cn.v1').includes('deepseek-v4.1-flash'));
  assert.ok(ids('bailian.token-plan.cn.v1').includes('deepseek-v4.1-flash'));
  assert.ok(!ids('bailian.coding-plan.cn.v1').includes('deepseek-v4.1-flash'));
});

test('Token Plan OpenAI and Anthropic endpoints resolve to the same plan product', () => {
  const tokenPlan = option('bailian.token-plan.cn.v1');
  const messages = tokenPlan.endpoints.find(endpoint => endpoint.protocol === 'messages');
  assert.ok(messages);
  assert.ok(ids(tokenPlan.connection_option_id, { ...tokenPlan, endpoints: [{ ...messages, stable_preference: 0 }] })
    .includes('deepseek-v4.1-flash'));
  assert.ok(!ids(tokenPlan.connection_option_id, { ...tokenPlan, endpoints: [{ ...messages, base_url: 'https://unmatched.example.test' }] })
    .includes('deepseek-v4.1-flash'));
});

test('switching a Token Plan template to Anthropic selects its documented endpoint', () => {
  const tokenPlan = option('bailian.token-plan.cn.v1');
  const chat = tokenPlan.endpoints.find(endpoint => endpoint.protocol === 'chat_completions');
  assert.ok(chat);
  const draft = {
    display_template_id: tokenPlan.connection_option_id,
    base_url: chat.base_url,
    request_path_override: chat.request_path,
    inventory_path_override: chat.inventory_path ?? null,
    protocol: chat.protocol,
    authentication: chat.authentication_semantics,
  };
  const selected = templateEndpointForProtocol(draft, tokenPlan, 'messages');
  assert.equal(`${selected.base_url}${selected.request_path}`,
    'https://token-plan.cn-beijing.maas.aliyuncs.com/apps/anthropic/v1/messages');
  assert.equal(templateEndpointForProtocol({ ...draft, request_path_override: '/custom/messages' }, tokenPlan, 'messages'), null);
  assert.equal(templateEndpointForProtocol(draft, tokenPlan, 'responses')?.request_path,
    '/compatible-mode/v1/responses');
  assert.equal(templateEndpointForProtocol({ ...draft, authentication: { kind: 'none' } }, tokenPlan, 'messages'), null);
});

test('Kimi protocol switch carries the endpoint authentication semantics', () => {
  const kimi = option('kimi.code.cn.v1');
  const chat = kimi.endpoints.find(endpoint => endpoint.protocol === 'chat_completions');
  const messages = kimi.endpoints.find(endpoint => endpoint.protocol === 'messages');
  assert.ok(chat && messages);
  const draft = {
    display_template_id: kimi.connection_option_id,
    base_url: chat.base_url,
    request_path_override: chat.request_path,
    inventory_path_override: chat.inventory_path ?? null,
    protocol: chat.protocol,
    authentication: chat.authentication_semantics,
  };
  const selected = templateEndpointForProtocol(draft, kimi, 'messages');
  assert.deepEqual(selected?.authentication_semantics, { kind: 'api_key_header', header: 'x-api-key' });
});

const chatOnlyTokenModels = ['glm-5.4', 'qwen4-35b-a3b'];
const personalTokenModels = [
  'deepseek-v4.1-flash-1214',
  'qwen4-max',
  'qwen3.8-max', 'qwen3.8-flash', 'qwen3.7-max', 'qwen3.7-plus', 'qwen3.6-flash',
  'deepseek-v4.1-flash', 'deepseek-v4.1-flash-1017', 'deepseek-v4-pro', 'deepseek-v4-pro-0813', 'deepseek-v4-flash-0731',
  'glm-5.3', 'glm-5.2',
];
const teamTokenModels = [...personalTokenModels,
  'qwen3.6-plus', 'deepseek-v4-flash', 'deepseek-v3.2', 'kimi-k2.7-code',
  'kimi-k2.6', 'kimi-k2.5', 'glm-5.1', 'glm-5', 'MiniMax-M2.5',
];

test('Token Plan includes the documented text catalogs on all three endpoint protocols', () => {
  const tokenPlan = option('bailian.token-plan.cn.v1');
  for (const protocol of ['chat_completions', 'responses', 'messages']) {
    const endpoint = tokenPlan.endpoints.find(value => value.protocol === protocol);
    const selected = { ...tokenPlan, endpoints: [{ ...endpoint, stable_preference: 0 }] };
    const extra = protocol === 'chat_completions' ? chatOnlyTokenModels : [];
    assert.deepEqual(ids(tokenPlan.connection_option_id, selected).sort(), [...teamTokenModels, ...extra].sort());
    for (const [tier, expected] of [['personal', personalTokenModels], ['team', teamTokenModels]]) {
      const catalog = { ...bundle.metadata_catalog, access_products: bundle.metadata_catalog.access_products
        .filter(product => product.product_key === `bailian-token-${tier}-cn-beijing`) };
      assert.deepEqual(registeredModelCandidates(selected, catalog).map(value => value.upstream_model_id).sort(),
        [...expected, ...extra].sort(), `${tier}/${protocol}`);
    }
  }
});

test('DeepSeek 1017 remains selectable without inheriting rolling-ID budgets or effort defaults', async () => {
  const { withRegisteredModels, buildCheckDraft } = await import('../src/features/model-connections/state.ts');
  const tokenPlan = option('bailian.token-plan.cn.v1');
  for (const protocol of ['chat_completions', 'responses', 'messages']) {
    const endpoint = tokenPlan.endpoints.find(value => value.protocol === protocol);
    assert.ok(endpoint, protocol);
    for (const tier of ['personal', 'team']) {
      const catalog = { ...bundle.metadata_catalog, access_products: bundle.metadata_catalog.access_products
        .filter(product => product.product_key === `bailian-token-${tier}-cn-beijing`) };
      const candidate = registeredModelCandidates({ ...tokenPlan, endpoints: [{ ...endpoint, stable_preference: 0 }] }, catalog)
        .find(value => value.upstream_model_id === 'deepseek-v4.1-flash-1017');
      assert.ok(candidate, `${tier}/${protocol}`);
      // Unknown catalog caps use the existing editable defaults, not rolling-ID facts.
      assert.deepEqual(candidate.capability_prefill.context_tokens, { value: 200_000, basis: 'user_declared' });
      assert.deepEqual(candidate.capability_prefill.max_output_tokens, { value: 32_768, basis: 'user_declared' });
      assert.deepEqual(candidate.capability_prefill.native_reasoning,
        { value: { kind: 'toggle', parameter: 'enable_thinking' }, basis: 'user_declared' });
      const drafts = withRegisteredModels([], [candidate]);
      drafts[0].capabilities.context_tokens = { value: 900_000, basis: 'user_declared' };
      drafts[0].capabilities.max_output_tokens = { value: 131_072, basis: 'user_declared' };
      const wire = buildCheckDraft({ provenance: { kind: 'user_configured', configuration_revision: 1 }, models: drafts });
      assert.equal(wire.models[0].upstream_model_id, 'deepseek-v4.1-flash-1017');
      assert.deepEqual(wire.models[0].capabilities.context_tokens, { value: 900_000, basis: 'user_declared' });
      assert.deepEqual(wire.models[0].capabilities.max_output_tokens, { value: 131_072, basis: 'user_declared' });
    }
  }
});

test('all template models enter the check draft with product facts or editable defaults', async () => {
  const { blankModel, withRegisteredModels, buildCheckDraft } = await import('../src/features/model-connections/state.ts');
  for (const registered of registry.connection_options.filter(value => value.origin !== 'agent_subscription')) {
    const candidates = registeredModelCandidates(option(registered.connection_option_id), bundle.metadata_catalog);
    const models = withRegisteredModels([], candidates);
    assert.deepEqual(models.map(value => value.upstream_model_id), candidates.map(value => value.upstream_model_id));
    for (const model of models) {
      assert.equal(model.membership, 'user_declared');
      assert.equal(model.catalog_configuration_id, null);
      assert.ok(Object.values(model.capabilities).every(fact => fact.value !== null && fact.basis === 'user_declared'));
      assert.ok(model.capabilities.context_tokens.value >= model.capabilities.max_output_tokens.value);
    }
    assert.deepEqual(withRegisteredModels(models, candidates), models, 'recheck does not duplicate models');
  }
  const candidates = registeredModelCandidates(option('bailian.token-plan.cn.v1'), bundle.metadata_catalog);
  const byId = new Map(candidates.map(candidate => [candidate.upstream_model_id, candidate.capability_prefill]));
  assert.deepEqual(byId.get('qwen3.8-flash').context_tokens, { value: 1_000_000, basis: 'user_declared' });
  assert.deepEqual(byId.get('qwen3.8-flash').max_output_tokens, { value: 131_072, basis: 'user_declared' });
  assert.equal(byId.get('qwen3.8-flash').native_reasoning.value.kind, 'discrete');
  assert.equal(byId.get('deepseek-v4-flash').vision.value, false, 'Bailian V4 Flash is text only');
  assert.equal(byId.get('deepseek-v4.1-flash').vision.value, true);
  assert.notEqual(candidates.find(value => value.upstream_model_id === 'deepseek-v4-flash').display_name,
    candidates.find(value => value.upstream_model_id === 'deepseek-v4.1-flash').display_name);
  assert.equal(byId.get('glm-5.3').context_tokens.value, 1_048_576);
  for (const id of ['qwen3-coder-next', 'qwen3-coder-plus']) {
    const coding = registeredModelCandidates(option('bailian.coding-plan.cn.v1'), bundle.metadata_catalog)
      .find(candidate => candidate.upstream_model_id === id);
    assert.equal(coding.capability_prefill.tool.value, true, id);
    assert.equal(coding.capability_prefill.vision.value, false, id);
  }
  const directDeepseek = registeredModelCandidates(option('deepseek.official.global.v1'), bundle.metadata_catalog)
    .find(candidate => candidate.upstream_model_id === 'deepseek-flash');
  assert.deepEqual(directDeepseek.capability_prefill.native_reasoning.value,
    { kind: 'discrete', parameter: 'reasoning_effort',
      profiles: ['low', 'high', 'max'], default_profile: 'high' });
  for (const id of ['deepseek-v4.1-flash', 'deepseek-v4-flash-0731']) {
    assert.deepEqual(byId.get(id).native_reasoning.value,
      { kind: 'discrete', parameter: 'reasoning_effort',
        profiles: ['low', 'high', 'max'], default_profile: 'high' }, id);
  }
  for (const id of ['deepseek-v4-flash', 'deepseek-v4-pro', 'deepseek-v4-pro-0813']) {
    assert.deepEqual(byId.get(id).native_reasoning.value,
      { kind: 'discrete', parameter: 'reasoning_effort',
        profiles: ['high', 'max'], default_profile: 'high' }, id);
  }
  const anthropic = registeredModelCandidates(option('anthropic.platform.global.v1'), bundle.metadata_catalog)
    .find(candidate => candidate.upstream_model_id === 'claude-opus-5-5');
  assert.deepEqual(anthropic.capability_prefill.native_reasoning.value,
    { kind: 'discrete', parameter: 'claude_adaptive_effort',
      profiles: ['low', 'medium', 'high', 'xhigh', 'max'], default_profile: 'medium' });
  const sol = registeredModelCandidates(option('openai.platform.global.v1'), bundle.metadata_catalog)
    .find(candidate => candidate.upstream_model_id === 'gpt-6.1-sol');
  assert.equal(sol.capability_prefill.context_tokens.value, 1_050_000);
  assert.equal(sol.capability_prefill.max_output_tokens.value, 128_000);
  assert.deepEqual(sol.capability_prefill.native_reasoning.value,
    { kind: 'discrete', parameter: 'reasoning_effort',
      profiles: ['low', 'medium', 'high', 'xhigh', 'max'], default_profile: 'medium' });
  const edited = { ...blankModel('glm-5.3', 'My GLM'), capabilities: {
    ...blankModel().capabilities, context_tokens: { value: 1000, basis: 'user_declared' },
  } };
  const custom = blankModel('my-account-model');
  const models = withRegisteredModels([edited, custom], candidates);
  assert.equal(models.filter(model => model.upstream_model_id === 'glm-5.3').length, 1);
  assert.equal(models[0], edited, 'explicit model edits take precedence');
  assert.equal(models[1], custom, 'account-specific manual IDs survive');
  const wire = buildCheckDraft({ provenance: { kind: 'user_configured', configuration_revision: 1 }, models });
  assert.equal(wire.models.length, teamTokenModels.length + chatOnlyTokenModels.length + 1);
  assert.ok(wire.models.every(model => !Object.hasOwn(model, 'client_id')));
});

test('Bailian Token Plan is first among registered API connections', () => {
  const options = registry.connection_options.filter(value => value.origin !== 'agent_subscription').map(value => option(value.connection_option_id));
  assert.deepEqual(sortRegisteredOptions(options).slice(0, 3).map(value => value.connection_option_id), [
    'bailian.token-plan.cn.v1', 'bailian.coding-plan.cn.v1', 'bailian.payg.cn.v1',
  ]);
  assert.deepEqual(sortRegisteredOptions([...options].reverse()).slice(0, 3).map(value => value.connection_option_id), [
    'bailian.token-plan.cn.v1', 'bailian.coding-plan.cn.v1', 'bailian.payg.cn.v1',
  ]);
});

test('Bailian Token Plan is first among custom API metadata prefills', () => {
  const providers = bundle.metadata_catalog.provider_records.filter(value =>
    value.usable_for.includes('custom-api-endpoint-prefill'));
  assert.deepEqual(sortMetadataProviders(providers).slice(0, 3).map(value => value.provider_record_key), [
    'hermes-agent/alibaba-token-plan-cn',
    'hermes-agent/alibaba-coding-plan-cn',
    'hermes-agent/alibaba-cn',
  ]);
});

test('direct custom API prefill offers every built-in product with its scoped model catalog', () => {
  const options = registry.connection_options.filter(value => value.origin !== 'agent_subscription')
    .map(value => option(value.connection_option_id));
  const providers = bundle.metadata_catalog.provider_records.filter(value =>
    value.usable_for.includes('custom-api-endpoint-prefill')
    && value.base_url_candidates.length > 0 && value.protocol_candidates.length > 0);
  const prefills = customApiPrefillOptions(options, providers);
  const templates = prefills.filter(value => value.kind === 'template');
  assert.equal(templates.length, options.length);
  assert.deepEqual(new Set(templates.map(value => value.option.connection_option_id)),
    new Set(options.map(value => value.connection_option_id)));
  assert.equal(templates[0].option.connection_option_id, 'bailian.token-plan.cn.v1');
  assert.deepEqual(registeredModelCandidates(templates[0].option, bundle.metadata_catalog)
    .map(value => value.upstream_model_id).sort(), [...teamTokenModels, ...chatOnlyTokenModels].sort());
  assert.deepEqual(prefills.filter(value => value.kind === 'provider').map(value => value.provider.provider_record_key),
    sortMetadataProviders(providers).map(value => value.provider_record_key));
});

test('priority providers expose their current scoped model IDs', () => {
  const expected = new Map([
    ['bailian.payg.cn.v1', ['qwen3.8-max', 'deepseek-v4.1-flash', 'deepseek-v4-pro', 'glm-5.3', 'kimi-k3']],
    ['deepseek.official.global.v1', ['deepseek-flash', 'deepseek-v4-pro']],
    ['zhipu.coding-plan.cn.v1', ['glm-5.3', 'glm-5.3-flash']],
    ['zhipu.general.cn.v1', ['glm-5.3', 'glm-5.3-flash']],
    ['kimi.open-platform.cn.v1', ['kimi-k3']],
    ['kimi.code.cn.v1', ['k3', 'k3-256k', 'kimi-for-coding', 'kimi-for-coding-highspeed']],
  ]);
  for (const [id, models] of expected) {
    for (const model of models) assert.ok(ids(id).includes(model), `${id}: ${model}`);
  }
  assert.ok(!ids('kimi.open-platform.cn.v1').includes('kimi-k2.5'));
  assert.ok(!ids('kimi.open-platform.cn.v1').includes('kimi-k2.7'));
  assert.ok(!ids('deepseek.official.global.v1').includes('deepseek-v4-flash'));
  assert.ok(!ids('bailian.coding-plan.cn.v1').includes('deepseek-v4.1-flash'));
});

test('custom API metadata prefill inherits the matching product scope', () => {
  const options = registry.connection_options.filter(value => value.origin !== 'agent_subscription').map(value => option(value.connection_option_id));
  const providers = new Map(bundle.metadata_catalog.provider_records.map(provider => [provider.provider_record_key, provider]));
  const tokenProvider = providers.get('hermes-agent/alibaba-token-plan-cn');
  assert.equal(metadataProviderOption(tokenProvider, options)?.connection_option_id, 'bailian.token-plan.cn.v1');
  const tokenCandidates = metadataProviderCandidates(tokenProvider, bundle.metadata_catalog, options);
  assert.deepEqual(tokenCandidates.map(value => value.upstream_model_id).sort(), [...teamTokenModels, ...chatOnlyTokenModels].sort());
  assert.ok(!tokenCandidates.some(value => value.upstream_model_id === 'qwen3-max-2026-01-23'));
  const deepseekProvider = providers.get('openclaw/deepseek');
  assert.deepEqual(metadataProviderCandidates(deepseekProvider, bundle.metadata_catalog, options)
    .map(value => value.upstream_model_id).sort(), ['deepseek-flash', 'deepseek-v4-pro']);
  const kimiProvider = providers.get('hermes-agent/kimi-coding-cn');
  assert.deepEqual(metadataProviderCandidates(kimiProvider, bundle.metadata_catalog, options)
    .map(value => value.upstream_model_id).sort(), ids('kimi.code.cn.v1').sort());
});


test('Qwen4-Max metadata prepares editable drafts on PAYG and Token Plan', async () => {
  const { withRegisteredModels, buildCheckDraft } = await import('../src/features/model-connections/state.ts');
  for (const connection of ['bailian.payg.cn.v1', 'bailian.token-plan.cn.v1']) {
    const registered = option(connection);
    for (const endpoint of registered.endpoints) {
      const family = registeredModelCandidates({ ...registered, endpoints: [endpoint] }, bundle.metadata_catalog)
        .filter(candidate => candidate.upstream_model_id.startsWith('qwen4'));
      const has35B = connection === 'bailian.payg.cn.v1' || endpoint.protocol === 'chat_completions';
      assert.deepEqual(family.map(candidate => candidate.upstream_model_id).sort(),
        has35B ? ['qwen4-35b-a3b', 'qwen4-max'] : ['qwen4-max']);
      const candidates = family.filter(candidate => candidate.upstream_model_id === 'qwen4-max');
      const [draft] = withRegisteredModels([], candidates);
      assert.equal(draft.membership, 'user_declared');
      assert.equal(draft.catalog_configuration_id, null);
      assert.equal(draft.capabilities.max_output_tokens.value, 262_144);
      assert.ok(draft.capabilities.max_output_tokens.value <= draft.capabilities.context_tokens.value);
      assert.deepEqual(draft.capabilities.native_reasoning.value.profiles, ['low', 'high', 'xhigh']);
      assert.equal(draft.capabilities.native_reasoning.value.default_profile, 'high');
      const edited = { ...draft, capabilities: { ...draft.capabilities,
        context_tokens: { value: 900_000, basis: 'user_declared' },
        max_output_tokens: { value: 120_000, basis: 'user_declared' },
      } };
      const refreshed = withRegisteredModels([edited], candidates);
      assert.equal(refreshed[0], edited, 'metadata refresh preserves explicit manual limits');
      const wire = buildCheckDraft({ provenance: { kind: 'user_configured', configuration_revision: 1 }, models: refreshed });
      const [selected] = wire.models;
      assert.deepEqual(selected.capabilities.context_tokens, edited.capabilities.context_tokens);
      assert.deepEqual(selected.capabilities.max_output_tokens, edited.capabilities.max_output_tokens);
      assert.equal(selected.catalog_configuration_id, null);
    }
  }
  assert.ok(!ids('bailian.coding-plan.cn.v1').includes('qwen4-max'));
});

test('native-only Hydrogen never enters the installed Google OpenAI-compatible picker', () => {
  const google = option('google.gemini-api-paid.global.v1');
  assert.ok(google.endpoints.some(endpoint => endpoint.protocol === 'chat_completions'));
  assert.ok(!ids(google.connection_option_id).includes('gemini-4-hydrogen'));
  const catalog = bundle.metadata_catalog;
  const native = catalog.provider_records.find(provider => provider.provider_record_key === 'official/gemini-api-native');
  assert.ok(native);
  const options = registry.connection_options.map(item => option(item.connection_option_id));
  assert.equal(metadataProviderOption(native, options), null);
  assert.deepEqual(metadataProviderCandidates(native, catalog, options), []);
  assert.ok(!catalog.model_records.some(record => record.provider_record_key === 'official/gemini-api'
    && record.upstream_model_id === 'gemini-4-hydrogen'));
});


test('MiniMax China prefill scopes output budgets to the selected current protocol', async () => {
  const { withRegisteredModels, buildCheckDraft } = await import('../src/features/model-connections/state.ts');
  for (const [protocol, base_url, request_path, output] of [
    ['chat_completions', 'https://api.minimax.cn/v1', '/chat/completions', 524_288],
    ['messages', 'https://api.minimax.cn/anthropic', '/v1/messages', 32_768],
    ['responses', 'https://api.minimax.cn/v1', '/responses', 32_768],
  ]) {
    const candidates = registeredModelCandidates({ known_models: {}, endpoints: [
      { protocol, base_url, request_path, stable_preference: 0 },
    ] }, bundle.metadata_catalog);
    assert.deepEqual(candidates.map(value => value.upstream_model_id).sort(),
      ['MiniMax-M2.7', 'MiniMax-M3', 'MiniMax-M3.1-Flash',
        ...(protocol === 'responses' ? [] : ['MiniMax-M4', 'MiniMax-M4-Highspeed'])]);
    if (protocol !== 'responses') {
      for (const id of ['MiniMax-M4', 'MiniMax-M4-Highspeed']) {
        await checkPrefill({ known_models: {}, endpoints: [{ protocol, base_url, request_path, stable_preference: 0 }] },
          id, 967_232, 32_768, discrete(efforts, 'max'));
      }
    }
    const current = candidates.filter(value => value.upstream_model_id.startsWith('MiniMax-M3'));
    const drafts = withRegisteredModels([], current);
    for (const draft of drafts) {
      assert.equal(draft.capabilities.context_tokens.value, 1_000_000, protocol);
      assert.equal(draft.capabilities.max_output_tokens.value, output, protocol);
      assert.equal(draft.membership, 'user_declared');
      assert.equal(draft.catalog_configuration_id, null);
    }
    const edited = { ...drafts[0], capabilities: { ...drafts[0].capabilities,
      max_output_tokens: { value: 8192, basis: 'user_declared' },
    } };
    const refreshed = withRegisteredModels([edited], current);
    const wire = buildCheckDraft({ provenance: { kind: 'user_configured', configuration_revision: 1 }, models: refreshed });
    assert.deepEqual(wire.models[0].capabilities.max_output_tokens, edited.capabilities.max_output_tokens);
  }
  const legacy = registeredModelCandidates({ known_models: {}, endpoints: [
    { protocol: 'chat_completions', base_url: 'https://api.minimaxi.com/v1', request_path: '/chat/completions', stable_preference: 0 },
  ] }, bundle.metadata_catalog);
  assert.ok(legacy.some(value => value.upstream_model_id === 'MiniMax-M2.7'));
  assert.ok(!legacy.some(value => value.upstream_model_id.startsWith('MiniMax-M4')));
  const provider = bundle.metadata_catalog.provider_records.find(value => value.provider_record_key === 'official/minimax-payg-cn');
  assert.deepEqual(metadataProviderCandidates(provider, bundle.metadata_catalog, [])
    .map(value => value.upstream_model_id).sort(), ['MiniMax-M3', 'MiniMax-M3.1-Flash']);
});

test('domestic GLM and Kimi prefills retain product-specific availability and exact limits', () => {
  assert.ok(ids('zhipu.general.cn.v1').includes('glm-5.3-flashx'));
  assert.ok(!ids('zhipu.coding-plan.cn.v1').includes('glm-5.3-flashx'));
  const zaiResponses = registeredModelCandidates({ known_models: {}, endpoints: [
    { protocol: 'responses', base_url: 'https://api.z.ai', request_path: '/api/v1/responses', stable_preference: 0 },
  ] }, bundle.metadata_catalog);
  for (const id of ['glm-5.3', 'glm-5.3-flash']) {
    assert.ok(zaiResponses.some(value => value.upstream_model_id === id), id);
  }
  const platform = registeredModelCandidates(option('kimi.open-platform.cn.v1'), bundle.metadata_catalog);
  assert.ok(!platform.some(value => value.upstream_model_id === 'kimi-k2.6'));
  assert.equal(bundle.metadata_catalog.canonical_models.find(value => value.model_key === 'kimi-k2-6').context_tokens.value, 262_144);
  const code = registeredModelCandidates(option('kimi.code.cn.v1'), bundle.metadata_catalog);
  assert.equal(code.find(value => value.upstream_model_id === 'k3').capability_prefill.context_tokens.value, 1_048_576);
  assert.equal(code.find(value => value.upstream_model_id === 'k3-256k').capability_prefill.context_tokens.value, 262_144);
});

test('direct lifecycle corrections prevent new prefills and preserve manually saved declarations', async () => {
  const { blankModel, withRegisteredModels, buildCheckDraft } = await import('../src/features/model-connections/state.ts');
  for (const [providerKey, removed] of [
    ['openclaw/mistral', ['mistral-medium-3-5']],
    ['hermes-agent/anthropic', ['claude-sonnet-4-5-20250929', 'claude-opus-4-20250514', 'claude-sonnet-4-20250514']],
    ['openclaw/google', ['gemini-2.5-pro', 'gemini-2.5-flash']],
  ]) {
    const provider = bundle.metadata_catalog.provider_records.find(value => value.provider_record_key === providerKey);
    const candidates = metadataProviderCandidates(provider, bundle.metadata_catalog, []);
    for (const id of removed) assert.ok(!candidates.some(value => value.upstream_model_id === id), `${providerKey}/${id}`);
    const saved = blankModel(removed[0], 'My saved model');
    const refreshed = withRegisteredModels([saved], candidates);
    assert.equal(refreshed[0], saved);
    const wire = buildCheckDraft({ provenance: { kind: 'user_configured', configuration_revision: 1 }, models: refreshed });
    assert.equal(wire.models[0].upstream_model_id, removed[0]);
  }
  const hosted = bundle.metadata_catalog.provider_records.find(value => value.provider_record_key === 'hermes-agent/copilot');
  assert.ok(metadataProviderCandidates(hosted, bundle.metadata_catalog, [])
    .some(value => value.upstream_model_id === 'gemini-2.5-pro'));
});

const efforts = ['low', 'medium', 'high', 'xhigh', 'max'];
const discrete = (profiles, default_profile, parameter = 'reasoning_effort') =>
  ({ kind: 'discrete', parameter, profiles, default_profile });

async function checkPrefill(registered, id, context, output, reasoning) {
  const { withRegisteredModels, buildCheckDraft } = await import('../src/features/model-connections/state.ts');
  const candidates = registeredModelCandidates(registered, bundle.metadata_catalog).filter(item => item.upstream_model_id === id);
  assert.equal(candidates.length, 1, id);
  const [model] = withRegisteredModels([], candidates);
  const check = models => buildCheckDraft({ provenance: { kind: 'user_configured', configuration_revision: 2 }, models }).models[0];
  const draft = check([model]);
  assert.equal(draft.upstream_model_id, id);
  assert.equal(draft.catalog_configuration_id, null);
  for (const [field, value] of Object.entries({
    context_tokens: context, max_output_tokens: output, native_reasoning: reasoning, vision: true, streaming: true, tool: true,
  })) assert.deepEqual(draft.capabilities[field], { value, basis: 'user_declared' }, id + '/' + field);
  const edited = { ...model, capabilities: { ...model.capabilities,
    context_tokens: { value: 160_000, basis: 'user_declared' },
    max_output_tokens: { value: 8_192, basis: 'user_declared' },
  } };
  const refreshed = withRegisteredModels([edited], candidates);
  assert.equal(refreshed.length, 1);
  assert.deepEqual(check(refreshed).capabilities, edited.capabilities);
}

test('Claude 5.6 Messages and GLM 5.4 declarations retain their own efforts and defaults', async () => {
  for (const id of ['claude-opus-5-6', 'claude-sonnet-5-6']) {
    const model = bundle.metadata_catalog.canonical_models.find(m => m.model_key === id);
    assert.equal(model.context_tokens.value, 1_000_000);
    await checkPrefill(option('anthropic.platform.global.v1'), id, 872_000, 128_000,
      discrete(efforts, 'medium', 'claude_adaptive_effort'));
  }
  for (const id of ['zhipu.general.cn.v1', 'zhipu.coding-plan.cn.v1', 'zai.general.global.v1', 'zai.coding-plan.global.v1']) {
    const registered = option(id);
    for (const endpoint of registered.endpoints) {
      await checkPrefill({ ...registered, endpoints: [endpoint] }, 'glm-5.4', 200_000, 32_768, discrete(['low', 'high', 'max'], 'max'));
    }
  }
});

test('direct rolling Flash and saved Bailian snapshots keep separate identities in Check', async () => {
  const { withRegisteredModels, buildCheckDraft } = await import('../src/features/model-connections/state.ts');
  const direct = option('deepseek.official.global.v1');
  for (const endpoint of direct.endpoints) {
    const selected = { ...direct, endpoints: [endpoint] };
    assert.ok(!ids(null, selected).includes('deepseek-v4.1-flash-1214'));
    await checkPrefill(selected, 'deepseek-flash', 1_000_000, 393_216, discrete(['low', 'high', 'max'], 'high'));
  }
  for (const connection of ['bailian.payg.cn.v1', 'bailian.token-plan.cn.v1']) {
    const snapshots = registeredModelCandidates(option(connection), bundle.metadata_catalog)
      .filter(candidate => ['deepseek-v4.1-flash-1017', 'deepseek-v4.1-flash-1214'].includes(candidate.upstream_model_id));
    const [saved] = withRegisteredModels([], snapshots.filter(candidate => candidate.upstream_model_id.endsWith('1017')));
    saved.capabilities.context_tokens = { value: 120_000, basis: 'user_declared' };
    const models = withRegisteredModels([saved], snapshots);
    const draft = buildCheckDraft({ provenance: { kind: 'user_configured', configuration_revision: 3 }, models });
    assert.deepEqual(draft.models.map(m => m.upstream_model_id), ['deepseek-v4.1-flash-1017', 'deepseek-v4.1-flash-1214']);
    assert.deepEqual(draft.models[0].capabilities, saved.capabilities);
  }
});

test('the complete Bailian PAYG template shares one editable Qwen input budget in Check', async () => {
  const { withRegisteredModels, buildCheckDraft } = await import('../src/features/model-connections/state.ts');
  const registered = option('bailian.payg.cn.v1');
  const candidates = registeredModelCandidates(registered, bundle.metadata_catalog);
  const models = withRegisteredModels([], candidates);
  const [primary, ...additional_endpoints] = [...registered.endpoints]
    .sort((a, b) => a.stable_preference - b.stable_preference);
  assert.equal(primary.protocol, 'chat_completions');
  const check = declarations => {
    const draft = buildCheckDraft({ ...primary, additional_endpoints, models: declarations,
      display_template_id: registered.connection_option_id,
      provenance: { kind: 'user_configured', configuration_revision: 1 } });
    assert.deepEqual(draft.additional_endpoints.map(e => e.protocol).sort(), ['messages', 'responses']);
    const qwen = draft.models.filter(model => model.upstream_model_id === 'qwen4-35b-a3b');
    assert.equal(qwen.length, 1);
    return qwen[0].capabilities;
  };
  const prefill = check(models);
  assert.deepEqual(prefill.context_tokens, { value: 200_000, basis: 'user_declared' });
  assert.deepEqual(prefill.max_output_tokens, { value: 32_768, basis: 'user_declared' });
  const manual = { ...prefill, context_tokens: { value: 420_000, basis: 'user_declared' } };
  const edited = models.map(model => model.upstream_model_id === 'qwen4-35b-a3b'
    ? { ...model, capabilities: manual } : model);
  assert.deepEqual(check(withRegisteredModels(edited, candidates)), manual);
});

test('Bailian PAYG and Token Plan keep model and protocol qualifications separate in Check', async () => {
  for (const id of ['bailian.payg.cn.v1', 'bailian.token-plan.cn.v1']) {
    const registered = option(id);
    for (const endpoint of registered.endpoints) {
      const selected = { ...registered, endpoints: [endpoint] };
      const available = ids(id, selected);
      assert.ok(!available.includes('decision-model') && !available.includes('decision-model-preview'));
      assert.ok(!available.includes('deepseek-flash'));
      await checkPrefill(selected, 'deepseek-v4.1-flash-1214', 200_000, 32_768, discrete(['high', 'max'], 'high'));
      if (id === 'bailian.payg.cn.v1' || endpoint.protocol === 'chat_completions') {
        await checkPrefill(selected, 'qwen4-35b-a3b', 200_000, 32_768, { kind: 'toggle', parameter: 'enable_thinking' });
      } else assert.ok(!available.includes('qwen4-35b-a3b'));
      if (endpoint.protocol === 'chat_completions') {
        await checkPrefill(selected, 'glm-5.4', 200_000, 32_768, discrete(['low', 'high', 'max'], 'max'));
      } else assert.ok(!available.includes('glm-5.4'));
    }
  }
  const qwen = bundle.metadata_catalog.canonical_models.find(model => model.model_key === 'qwen4-35b-a3b');
  assert.equal(qwen.context_tokens.value, 1_000_000);
  assert.equal(qwen.modalities.video_input, 'conditional');
  assert.deepEqual(qwen.context_variants.map(v => v.tokens), [983_000, 991_000]);
  const responses = bundle.metadata_catalog.endpoint_bindings.find(binding => binding.model_key === qwen.model_key
    && binding.interface_candidates.includes('bailian-payg-cn/openai-responses'));
  assert.equal(responses.protocol_qualification, 'runtime-required');
  assert.match(responses.availability.condition, /truncate.*80%.*does not support input_video/);
});

test('MiniMax respects hosting boundaries and OpenRouter Chat cannot offer Messages-only effort', async () => {
  const scoped = (protocol, base_url, request_path) => ({
    known_models: {}, endpoints: [{ protocol, base_url, request_path, stable_preference: 0 }],
  });
  for (const host of ['https://api.minimax.io', 'https://api-us.minimax.io']) {
    for (const id of ['MiniMax-M4', 'MiniMax-M4-Highspeed']) {
      for (const target of [
        scoped('messages', host + '/anthropic', '/v1/messages'),
        scoped('chat_completions', host + '/v1', '/chat/completions'),
      ]) await checkPrefill(target, id, 967_232, 32_768, discrete(efforts, 'max'));
      assert.ok(!ids(null, scoped('responses', host + '/v1', '/responses')).includes(id));
    }
  }
  const openrouter = 'https://openrouter.ai/api/v1';
  for (const id of ['anthropic/claude-opus-5.6', 'anthropic/claude-sonnet-5.6']) {
    const chat = scoped('chat_completions', openrouter, '/chat/completions');
    assert.ok(bundle.metadata_catalog.canonical_models.some(m => m.upstream_ids.includes(id)));
    const { withRegisteredModels, buildCheckDraft } = await import('../src/features/model-connections/state.ts');
    const candidates = registeredModelCandidates(chat, bundle.metadata_catalog);
    assert.ok(!candidates.some(candidate => candidate.upstream_model_id === id));
    const draft = buildCheckDraft({ provenance: { kind: 'user_configured', configuration_revision: 1 },
      models: withRegisteredModels([], candidates) });
    assert.ok(!draft.models.some(model => model.upstream_model_id === id));
    assert.ok(!ids(null, scoped('responses', openrouter, '/responses')).includes(id));
    assert.ok(!ids('anthropic.platform.global.v1').includes(id));
  }
});

test('blocked direct IDs disappear from new connections while saved declarations survive Check', async () => {
  const { blankModel, withRegisteredModels, buildCheckDraft } = await import('../src/features/model-connections/state.ts');
  for (const [connection, removed] of [
    ['kimi.open-platform.cn.v1', ['kimi-k2.6', 'kimi-k2.7-code', 'kimi-k2.7-code-highspeed']],
    ['google.gemini-api-paid.global.v1', ['gemini-4-argon', 'gemini-helium', 'gemini-4-neon']],
  ]) {
    const registered = option(connection);
    for (const endpoint of registered.endpoints) {
      const candidates = registeredModelCandidates({ ...registered, endpoints: [endpoint] }, bundle.metadata_catalog);
      for (const id of removed) {
        assert.ok(!candidates.some(candidate => candidate.upstream_model_id === id), id);
        const saved = blankModel(id, 'Saved declaration');
        saved.capabilities.context_tokens = { value: 150_000, basis: 'user_declared' };
        const models = withRegisteredModels([saved], candidates);
        const draft = buildCheckDraft({ provenance: { kind: 'user_configured', configuration_revision: 3 }, models });
        assert.equal(draft.models[0].upstream_model_id, id);
        assert.deepEqual(draft.models[0].capabilities, saved.capabilities);
      }
    }
  }
  for (const id of ['kimi-k2.6', 'kimi-k2.7-code']) assert.ok(ids('bailian.payg.cn.v1').includes(id));
});
