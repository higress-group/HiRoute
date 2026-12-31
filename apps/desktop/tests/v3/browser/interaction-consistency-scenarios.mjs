import { blankModel } from '../../../src/features/model-connections/state.ts';
import { scenario } from './scenario-selection.mjs';
import { seedInteractionAudit, openInteractionAudit, loseInteractionAuthority } from './interaction-audit-fixtures.mjs';

const visible = node => Boolean(node?.getClientRects().length);
const all = selector => [...document.querySelectorAll(selector)].filter(visible);
const assert = (value, message) => { if (!value) throw Error(message); };
const pause = () => new Promise(resolve => setTimeout(resolve, 25));
async function until(read, label) { for (let i=0;i<300;i++) { if(read()) return; await pause(); } throw Error(label); }
async function fresh(state, language = 'zh') {
  await seedInteractionAudit(window.productShell, {state, language});
  await until(() => all('.sidebar-health .good').length, 'Ready shell');
  return openInteractionAudit(state, language);
}
const writes = () => window.productShell.commands.filter(({command}) => /save_decision|test_decision|cli_entry_(install|remove)|apply_compute|preview_plan_editor/.test(command));

function setTestInput(field, value) {
  Object.getOwnPropertyDescriptor(Object.getPrototypeOf(field), 'value').set.call(field, value);
  field.dispatchEvent(new Event('input', { bubbles: true }));
}
async function stableTestDialog() {
  const dialog = all('.model-test')[0];
  const input = dialog.querySelector('textarea');
  const output = dialog.querySelector('.model-test-output');
  const form = dialog.querySelector('.model-test-form');
  await Promise.all(dialog.getAnimations().map(animation => animation.finished));
  const bounds = () => [dialog, input, output, dialog.querySelector('.modal-foot')].map(node => {
    const { x, y, width, height } = node.getBoundingClientRect();
    return [x, y, width, height];
  });
  const initial = JSON.stringify(bounds());
  const scroll = form.scrollTop;
  return () => {
    assert(dialog === all('.model-test')[0] && input.isConnected && output.isConnected, 'Dialog or inputs remounted');
    assert(JSON.stringify(bounds()) === initial && form.scrollTop === scroll && !dialog.querySelector('.modal-body').scrollTop,
      'Test dialog moved or scrolled');
  };
}

async function refreshTestDialog(c, stable) {
  const previous = c.handlers.desktop_snapshot;
  const snapshot = structuredClone(c.desktop);
  let release;
  c.handlers.desktop_snapshot = () => new Promise(resolve => { release = resolve; });
  const send = () => all('.model-test .btn-primary')[0];
  try {
    window.dispatchEvent(new Event('focus'));
    await until(() => release && send()?.disabled, 'Sending must wait for current authority');
    stable();
    release(snapshot);
    await until(() => send() && !send().disabled, 'Test did not recover on refresh');
    stable();
  } finally {
    if (previous) c.handlers.desktop_snapshot = previous;
    else delete c.handlers.desktop_snapshot;
    release?.(snapshot);
  }
}

export const interactionConsistencyScenarios = [
  scenario('desktop.interactions.management-home-models', ['interaction-consistency'], 'Management folds empty announcements into workspace actions without hiding errors or recommendations', async () => {
    if (window.fixtureTransport !== 'console') return;
    const c = window.productShell;
    for (const language of ['zh', 'en']) {
      const t = (zh, en) => language === 'zh' ? zh : en;
      await seedInteractionAudit(c, { state: 'home', language });
      c.desktop.service.daemon_role = 'management';
      const actions = () => all('section[aria-labelledby="workspace-models-title"] button');
      const action = label => actions().find(button => button.textContent === label);
      c.handlers.model_availability = () => { throw { code: 'UNAVAILABLE' }; };
      c.remount();
      await until(() => all('.new-models [role="alert"]').length, 'Model catalog error visible');
      c.handlers.model_availability = () => ({ featured: [], models: [] });
      all('.new-models [role="alert"] button')[0].click();
      await until(() => !all('.new-models').length, 'Empty recommendation section removed');
      for (const label of [t('查看模型', 'View models'), t('浏览全部模型资料', 'Browse all model information'), t('查看试用流程', 'Inspect trial setup')]) {
        assert(action(label) && !action(label).disabled, 'Missing workspace action: ' + label);
      }
      action(t('浏览全部模型资料', 'Browse all model information')).click();
      await until(() => all('[role="dialog"]').length, 'Directory opens');
      all('[role="dialog"] button')[0].click();
      await until(() => !all('[role="dialog"]').length, 'Directory closes');
      action(t('查看试用流程', 'Inspect trial setup')).click();
      await until(() => all('.trial-setup').length, 'Trial inspection opens');

      const model = { model_configuration_id: 'example', display_name: 'Example', binding_ids: [], origin: { kind: 'embedded' }, availability: { kind: 'needs_connection' }, facts: null };
      c.handlers.model_availability = () => ({ models: [model], featured: [{
        id: 'news', kind: 'new_model', model_configuration_id: 'example', included_on: '2026-12-01',
        headline: { zh: '推荐示例', en: 'Featured example' }, note: { zh: '', en: '' },
      }] });
      c.remount();
      await until(() => all('.new-model-card h3')[0]?.textContent === t('推荐示例', 'Featured example'), 'Recommendation visible');
      assert(all('#new-models-title')[0]?.textContent === t('新模型', 'New models'), 'Populated section title missing');
      action(t('查看模型', 'View models')).click();
      await until(() => all('.models-feature').length, 'Models open');
    }
  }),
  scenario('desktop.interactions.management-online-test', ['interaction-consistency', 'model-connections'], 'Testing uses the selected saved model and requires an explicit send', async () => {
    if (window.fixtureTransport !== 'console') return;
    const c = window.productShell;
    const button = label => all('button').find(node => node.textContent.trim() === label);
    for (const language of ['zh', 'en']) {
      const t = (zh, en) => language === 'zh' ? zh : en;
      await seedInteractionAudit(c, { state: 'home', language });
      c.desktop.service.daemon_role = 'management';
      const source = c.management.sources.find(item => item.source_id === 'source/bailian/coding');
      c.management.sources = [source];
      c.management.source_network_modes = { [source.source_id]: 'direct' };
      source.provenance = 'user_configured';
      source.target.upstream_protocol = 'responses';
      const original = source.models[0];
      const selected = { ...structuredClone(original), binding_id: 'binding/two', model_ref: 'model-ref/two',
        upstream_model_id: 'group/free-models', display_name: 'Selected model' };
      source.models.push(selected);
      const previous = all('.nav')[0];
      c.remount();
      await until(() => !previous?.isConnected && all('.sidebar-health .good').length, 'Management ready');
      all('.nav button').find(node => node.getAttribute('aria-label') === t('模型', 'Models')).click();
      const open = async model => {
        const row = () => all('.models-feature .master-list .list-row').find(node => node.textContent.includes(model.display_name));
        await until(row, 'Saved model list');
        row().click();
        const test = () => button(t('上游测试', 'Upstream test'));
        await until(() => test() && !test().disabled && all('.detail-identity h2').some(node => node.textContent === model.display_name), 'Ready to test');
        test().click();
        await until(() => all('.model-test').length, 'Test dialog');
        const details = all('.model-test dl')[0].innerText;
        assert(details.includes(model.upstream_model_id) && details.includes('OpenAI Responses'), 'Wrong upstream model or protocol');
        assert(all('.model-test')[0].textContent.includes(t('可能产生费用', 'may incur charges')), 'Missing billing notice');
      };
      const requests = [];
      let resolve;
      c.handlers.workspace_model_test = ({ request }) => {
        requests.push(request);
        return new Promise(done => { resolve = done; });
      };
      await open(original);
      all('.model-test .modal-head button')[0].click();
      await until(() => !all('.model-test').length, 'Dialog dismissed');
      all('.oc-model-back button')[0]?.click();
      await open(selected);
      assert(requests.length === 0, 'Opening sent a request');
      const send = () => all('.model-test .btn-primary')[0];
      const message = () => all('.model-test textarea')[0];
      setTestInput(message(), '  ');
      await until(() => send().disabled, 'Blank message accepted');
      setTestInput(message(), 'custom question');
      await until(() => !send().disabled, 'Send disabled');
      const stable = await stableTestDialog();
      await refreshTestDialog(c, stable);
      assert(message().value === 'custom question', 'Lost question on focus refresh');
      send().click();
      send().click();
      await until(() => requests.length === 1 && send().disabled, 'Repeated or missing request');
      stable();
      const request = requests[0];
      assert(request.kind === 'upstream' && request.source_id === source.source_id
        && request.binding_id === selected.binding_id && request.expected_source_revision === source.revision
        && request.expected_model_revision === selected.revision && request.message === 'custom question'
        && !('client_key' in request) && !('model_alias' in request), 'Incorrect binding or credential scope');
      resolve({ reply: '<b>safe answer</b>', model: 'actual', inputTokens: 0, outputTokens: 3 });
      await until(() => all('.model-test-reply').length, 'Missing result');
      stable();
      const result = all('.model-test-result')[0];
      assert(result.textContent.includes('<b>safe answer</b>') && !result.querySelector('b')
        && result.textContent.includes('actual') && result.textContent.includes('0')
        && result.textContent.includes('3') && all('.model-test .test-time').length, 'Incorrect result');
      send().click();
      await until(() => requests.length === 2 && send().disabled, 'Retry did not start');
      stable();
      resolve({ reply: 'long answer '.repeat(600) });
      await until(() => all('.model-test-reply')[0]?.textContent.startsWith('long answer'), 'No long reply');
      stable();
      const pane = all('.model-test-result')[0];
      assert(pane.scrollHeight > pane.clientHeight && pane.scrollTop === 0, 'Long reply must scroll independently from its start');
      setTestInput(message(), 'second');
      await until(() => !all('.model-test-result').length, 'Stale result retained');
      send().click();
      await until(() => requests.length === 3, 'No send after editing');
      button(t('停止等待', 'Stop waiting')).click();
      resolve({ reply: 'late reply' });
      await until(() => !all('.model-test').length, 'Closed');
    }
  }),
  scenario('desktop.interactions.management-model-edit', ['interaction-consistency', 'model-connections'], 'Editing a saved model checks the selected binding, retains its sibling and keeps pricing separate', async () => {
    if (window.fixtureTransport !== 'console') return;
    const c = window.productShell;
    const button = label => all('button').find(node => node.textContent.trim() === label);
    const input = (field, value) => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set.call(field, value);
      field.dispatchEvent(new Event('input', { bubbles: true }));
    };
    for (const language of ['zh', 'en']) {
      const t = (zh, en) => language === 'zh' ? zh : en;
      await seedInteractionAudit(c, { state: 'home', language });
      c.desktop.service.daemon_role = 'management';
      const source = c.management.sources.find(item => item.source_id === 'source/bailian/coding');
      c.management.sources = [source];
      c.management.source_network_modes = { [source.source_id]: 'direct' };
      source.provenance = 'user_configured';
      const other = source.models[0];
      other.membership = 'user_declared';
      other.capabilities = blankModel().capabilities;
      other.capabilities.vision = { basis: 'unknown', value: null };
      const model = { ...structuredClone(other), binding_id: 'binding/two', model_ref: 'model-ref/two',
        upstream_model_id: 'group/free-models', display_name: 'Original', capabilities: blankModel().capabilities };
      source.models.push(model);
      let submitted, preview, mismatch = true;
      c.handlers.check_model_connection_v2 = payload => {
        submitted = payload.request.request;
        const response = c.fixtureResponse('check_model_connection_v2', payload);
        response.check.candidate.existing_source_id = source.source_id;
        response.check.candidate.models = submitted.draft.models.map((item, index) => ({
          ...item, model_ref: source.models[index].model_ref, selectable: true,
          display_name: mismatch ? 'Wrong model' : item.display_name,
        }));
        return response;
      };
      c.handlers.preview_compute_save_v4 = payload => {
        preview = payload.change;
        return c.fixtureResponse('preview_compute_save_v4', payload);
      };
      c.handlers.get_compute_save_result = payload => {
        c.management = { ...c.management, sources: [{ ...source, models: [other, { ...model, ...submitted.draft.models[1] }] }] };
        return { ...c.fixtureResponse('get_compute_save_result', payload), source_id: source.source_id };
      };
      const previous = document.querySelector('.nav');
      c.remount();
      await until(() => !previous?.isConnected && all('.sidebar-health .good').length, 'Management ready');
      all('.nav button').find(node => node.getAttribute('aria-label') === t('模型', 'Models')).click();
      const row = () => all('.models-feature .master-list .list-row').find(node => node.textContent.includes(model.display_name));
      await until(row, 'Saved model list');
      row().click();
      const edit = () => button(t('编辑模型', 'Edit model'));
      await until(edit, 'Edit model entry');
      const check = () => button(t('检查并继续', 'Check and continue'));
      const open = async () => {
        await until(() => edit() && !edit().disabled && !edit().closest('[inert]') && !all('[role="dialog"]').length, 'Ready to edit');
        edit().click();
        await until(() => check() && !check().disabled, preview ? 'Reopened saved direct editor' : 'Loaded saved direct editor');
      };
      await open();
      const displayName = () => all('.saved-model-fields input')[0];
      const upstream = all('.saved-upstream-fields input')[0];
      assert(upstream.readOnly && upstream.value === model.upstream_model_id, 'Binding ID not retained');
      assert(displayName().value === 'Original', 'Wrong model selected');
      const help = field => document.getElementById(field.getAttribute('aria-describedby'))?.textContent;
      assert(upstream.labels[0].textContent === t('上游模型名称（model）', 'Upstream model name (model)')
        && help(upstream)?.includes(t('网关向上游', 'gateway sends')), 'Upstream request value is unclear');
      assert(displayName().labels[0].textContent === t('模型显示名称', 'Model display name')
        && help(displayName())?.includes(t('仅用于', 'Shown only')), 'Display name lacks scope');
      const endpoint = all('#mc-connection-form input[inputmode="url"]')[0];
      const controls = all('#mc-connection-form input, #mc-connection-form select');
      assert(controls[controls.indexOf(endpoint) + 1] === upstream
        && upstream.getBoundingClientRect().top >= endpoint.getBoundingClientRect().bottom,
        'Upstream model must follow the primary Base URL');
      const url = endpoint.value;
      input(endpoint, 'https://another.example.test');
      check().click();
      await until(() => all('[data-error-code="SAVED_NATIVE_FRESH_KEY_REQUIRED"]').length, 'New destination requires a fresh key');
      assert(!submitted, 'Changed destination checked with saved key');
      input(endpoint, url);
      input(displayName(), 'Renamed');
      all('#mc-connection-form button').find(node => node.textContent === t('调整价格', 'Edit pricing')).click();
      await until(() => all('dialog.discard-dialog').length, 'Unsaved name guarded before switching to pricing');
      button(t('继续编辑', 'Keep editing')).click();
      await until(() => !all('dialog.discard-dialog').length, 'Resume editing');
      assert(displayName().value === 'Renamed', 'Discard cancellation lost edits');
      all('.manual-capability-fields summary')[0].click();
      const tools = all('.manual-capability-fields select')[0];
      tools.value = 'unsupported';
      tools.dispatchEvent(new Event('change', { bubbles: true }));
      check().click();
      await until(() => all('[data-error-code="SAVED_MODEL_DECLARATION_CHANGED"]').length, 'Unexpected model name blocked');
      assert(!preview && !writes().length, 'Mismatch reached save');
      mismatch = false;
      check().click();
      const save = () => button(t('保存模型', 'Save model'));
      await until(save, 'Review checked model');
      assert(all('.model-selection')[0].innerText.includes('Original → Renamed'), 'New name missing from review');
      const { draft } = submitted;
      assert(!submitted.input_candidate && !draft.inference_model_id && draft.expected_source_revision === source.revision, 'Unexpected key, inference or revision');
      assert(draft.models[1].upstream_model_id === model.upstream_model_id && draft.models[1].capabilities.tool.value === false, 'Target declaration lost');
      assert(JSON.stringify(draft.models[0].capabilities) === JSON.stringify(other.capabilities), 'Sibling facts replaced');
      assert(!writes().length, 'Saved before confirmation');
      save().click();
      await until(() => !save() && all('.models-feature .detail-hero')[0]?.innerText.includes('Renamed'), 'Read back renamed binding');
      assert(preview.key_edits.length === 0 && preview.selected_model_refs.join() === source.models.map(item => item.model_ref).join(), 'Binding or key changed');
      assert(writes().length === 1, 'Unexpected writes');
      await open();
      assert(displayName().value === 'Renamed', 'Editor reopened on stale data');
      all('.manual-capability-fields summary')[0].click();
      assert(all('.manual-capability-fields select')[0].value === 'unsupported', 'Stale tool capability');
      all('#mc-connection-form button').find(node => node.textContent === t('调整价格', 'Edit pricing')).click();
      await until(() => !check() && all('[role="dialog"]').some(dialog => dialog.innerText.includes('Renamed')), 'Independent price editor');
      assert(writes().length === 1, 'Price navigation issued a save');
      button(t('取消', 'Cancel')).click();
      await open();
      input(all('#mc-connection-form input[type="password"]')[0], 'synthetic-unsaved-input');
      button(t('新建接入', 'New connection')).click();
      await until(() => button(t('放弃修改', 'Discard changes')), 'New connection guards pending edits');
      button(t('放弃修改', 'Discard changes')).click();
      await until(() => all('#mc-connection-form .connection-manual-entry').length, 'New connection with manual ID entry');
      assert(!all('#mc-connection-form input[type="password"]')[0].value && !all('#mc-connection-form input[inputmode="url"]')[0].value,
        'New connection inherited a secret or destination');
      all('#mc-connection-form .connection-manual-entry')[0].click();
      await until(() => all('.manual-capability-fields input').length, 'Manual ID available');
      const id = all('.manual-capability-fields input')[0];
      assert(!id.readOnly && !id.value && writes().length === 1, 'Opening a new connection modified or copied an existing binding');
    }
  }),
  scenario('desktop.interactions.management-model-summary', ['interaction-consistency', 'model-connections'], 'Management hides missing runtime details but retains model and connection failures', async () => {
    if (window.fixtureTransport !== 'console') return;
    const c = window.productShell;
    const hero = () => all('.models-feature .detail-hero')[0];
    const row = () => all('.models-feature .master-list .list-row')[0];
    const control = (selector, label) => all(selector).find(node => node.textContent.includes(label));
    for (const language of ['zh', 'en']) {
      const t = (zh, en) => language === 'zh' ? zh : en;
      await seedInteractionAudit(c, { state: 'home', language });
      c.desktop.service.daemon_role = 'management';
      c.management.runtime_state = 'partial';
      const source = c.management.sources.find(item => item.source_id === 'source/bailian/coding');
      c.management.sources = [source];
      source.state = 'ready';
      source.connection_identity.product_label = source.display_name = 'Example connection';
      const model = source.models[0];
      model.display_name = 'group/free-models';
      model.catalog_configuration_id = undefined;
      model.presentation = { ...model.presentation, availability: 'unknown', reason_code: 'facts_unavailable' };
      source.keys[0].model_statuses[0].availability = 'unknown';
      const open = async () => {
        const previous = document.querySelector('.nav');
        c.remount();
        await until(() => !previous?.isConnected && all('.sidebar-health .good').length, 'Management ready');
        all('.nav button').find(node => node.getAttribute('aria-label') === t('模型', 'Models')).click();
        await until(row, 'Model list');
        assert(!row().querySelector('.row-meta') && !row().innerText.includes(source.display_name), 'Connection subtitle repeated under model');
        assert(row().getAttribute('aria-description') === source.display_name, 'Missing accessible connection description');
        if (model.presentation.availability === 'unknown' && source.state === 'ready') {
          assert(!row().innerText.includes(t('配置已保存', 'Configuration saved')), 'Saved label repeated in list');
          assert(!row().querySelector('.badge'), 'Unknown list badge');
        }
        row().click();
        await until(() => hero()?.textContent.includes(model.display_name), 'Model details');
      };
      await open();
      assert(all('.models-feature .detail-section').some(section => section.innerText.includes(source.display_name)), 'Connection missing from details');
      assert(hero().querySelector('.detail-identity').innerText.trim() === model.display_name && !hero().querySelector('.badge'), 'Unexpected configuration or runtime placeholder in the header');
      assert(!all('.models-feature .model-origin-details').length, 'Missing metadata displayed as an effective status');
      assert(control('.models-feature button', t('查看路由候选', 'Review routing candidates')), 'Unknown model treated as available');
      for (const selector of ['.model-defaults-editor', '.native-network']) {
        const details = all('.models-feature details' + selector)[0];
        assert(details && !details.open, 'Review form should be collapsed');
        details.querySelector('summary').click();
        await until(() => visible(details.querySelector('fieldset')), 'Review form available');
        details.querySelector('summary').click();
      }
      control('.models-feature .detail-section-head button', t('Key 与额度', 'keys and allowances')).click();
      await until(() => all('.oc-key-row').length, 'Key management');
      assert(!all('.oc-key-row .oc-meta').length, 'Missing key status displayed');
      control('[role="dialog"] button', t('取消', 'Cancel')).click();
      await until(() => !all('.oc-key-row').length, 'Close key management');
      all('.oc-model-back button')[0]?.click();
      await until(row, 'Return to list');
      control('.models-feature .segment', t('按接入', 'Connections')).click();
      await until(() => row()?.querySelector('.row-title')?.textContent === source.display_name, 'Connection list');
      assert(!row().querySelector('.row-meta').textContent.includes(source.display_name), 'Repeated connection name');

      source.state = 'needs_credential';
      source.keys = [];
      await open();
      assert(hero().innerText.includes(t('缺少凭据', 'Credentials missing')), 'Missing credentials badge lost');
      source.state = 'disabled';
      await open();
      assert(hero().innerText.includes(t('已停用', 'Disabled')), 'Disabled connection lost');
      source.state = 'needs_credential';
      model.presentation = { ...model.presentation, availability: 'unavailable', reason_code: 'runtime_unavailable' };
      await open();
      const issues = all('.models-feature .callout.warn').map(node => node.innerText).join(' ');
      assert(issues.includes(t('缺少所需凭据', 'missing required credentials')), 'Missing credential issue lost');
      assert(issues.includes(t('运行服务暂不可用', 'runtime service is unavailable')), 'Runtime failure lost');
      assert(!c.commands.some(({command}) => /^(apply_|save_|preview_compute_save)/.test(command)), 'Review submitted changes');
    }
  }),
  scenario('desktop.interactions.cluster-workspaces', ['interaction-consistency'], 'Gateway access credentials, node revocation and isolated navigation', async () => {
    if (window.fixtureTransport !== 'console') return;
    const c = window.productShell;
    const { getActiveConsoleWorkspace } = await import('../../../src/host/console.ts');
    const { instances } = await import('./gateway-cluster-fixture.mjs');
    for (const language of ['zh', 'en']) {
      const zh = language === 'zh';
      await seedInteractionAudit(c, { state: 'home', language });
      c.desktop.service.daemon_role = 'management';
      const now = Date.now();
      const workspaces = ['team/main', 'team/qa'].map((workspaceId, i) => ({
        workspaceId, displayName: i ? 'QA' : 'Main', isDefault: !i, status: 'active',
        createdAtMs: 1, updatedAtMs: 2, target: instances[0].target,
        instances: instances.map((row, index) => {
          const result = { ...row, nodeId: 'node-' + i + '-' + index }; delete result.pod; return result;
        }), truncated: false, testGatewayOriginConfigured: !i,
        nodes: [{ nodeId: 'node-' + i + '-0', grantId: 'grant-' + i, createdAtMs: now - 1000, revoked: false }],
        grants: [{ grantId: 'grant-' + i, createdAtMs: now - 1000, expiresAtMs: now + 3600000, maxNodes: 2, usedNodes: 1, revoked: false }],
      }));
      let fail = true;
      c.handlers.cluster_workspaces_read = () => {
        if (fail) throw { code: 'CLUSTER_WORKSPACES_UNAVAILABLE' };
        return { defaultWorkspaceId: 'team/main', workspaces };
      };
      c.remount();
      await until(() => all('.cluster-overview [role="alert"]').length, 'Initial cluster failure must allow retry');
      fail = false;
      all('.cluster-overview .btn-quiet')[0].click();
      await until(() => all('.cluster-workspace-card').length === 2, 'Cluster retry');
      assert(!all('.cluster-workspace-card li').length, 'Instance rows initially crowded the overview');
      assert(!document.querySelector('.cluster-overview').textContent.includes('ServiceAccount'), 'Legacy identity still appears');
      const overview = all('.cluster-overview')[0], content = overview.querySelector('.page-content');
      const previousWidth = overview.style.minWidth;
      try {
        overview.style.minWidth = '1280px';
        const styles = getComputedStyle(content);
        const available = content.clientWidth - parseFloat(styles.paddingLeft) - parseFloat(styles.paddingRight);
        for (const card of all('.cluster-summary-strip, .cluster-workspace-card')) {
          assert(Math.abs(card.getBoundingClientRect().width - available) <= 1, 'Cluster overview leaves unused width');
        }
      } finally { overview.style.minWidth = previousWidth; }
      c.handlers.cluster_workspace_create = payload => {
        assert(Object.keys(payload).sort().join(',') === 'display_name,workspace_id', 'Creation contains legacy bindings');
        const empty = { ...workspaces[1], workspaceId: payload.workspace_id, displayName: payload.display_name, target: null, nodes: [], grants: [], instances: [] };
        workspaces.push(empty); return { workspaceId: empty.workspaceId };
      };
      all('.cluster-overview .page-actions .btn-primary, .cluster-overview .page-header .btn-primary, .cluster-overview .oc-page-actions .btn-primary')[0]?.click();
      if (!all('.cluster-dialog').length) all('.cluster-overview button').find(button => button.textContent === (zh ? '新建网关' : 'New gateway')).click();
      await until(() => all('#create-workspace-form').length, 'Create gateway dialog');
      assert(!all('.cluster-dialog input').some(input => input.placeholder?.includes('hiroute-gw')), 'SA inputs remain');
      setTestInput(all('#create-workspace-form input')[0], 'New gateway');
      all('.cluster-dialog .modal-foot .btn-primary')[0].click();
      await until(() => all('.cluster-workspace-card').length === 3 && !all('.cluster-dialog').length, 'Create gateway');
      all('.cluster-workspace-card .btn-primary')[1].click();
      await until(() => all('.sidebar-workspace-back').length && all('.cluster-registered-nodes li').length, 'Workspace initial refresh lost scope');
      assert(getActiveConsoleWorkspace() === 'team/qa' && all('.nav button').length === 5, 'Unexpected gateway scope or navigation');
      assert(document.documentElement.scrollWidth <= innerWidth + 1, 'Gateway exceeds viewport');
      all('.gateway-cluster button').find(button => button.textContent === (zh ? '接入管理' : 'Access management')).click();
      await until(() => all('.cluster-access-form').length, 'Open access management');
      const fields = all('.cluster-access-form input');
      setTestInput(fields[0], '59');
      await until(() => all('.cluster-access-form .btn-primary')[0].disabled, 'Short TTL was accepted');
      setTestInput(fields[0], '180'); setTestInput(fields[1], '2');
      await until(() => !all('.cluster-access-form .btn-primary')[0].disabled, 'Valid access limits rejected');
      let release;
      const secret = 'fixture-join-secret-' + language;
      c.handlers.cluster_join_token_create = payload => new Promise(resolve => {
        release = () => {
          const grant = { grantId: 'issued-' + language, createdAtMs: now, expiresAtMs: now + payload.ttl_seconds * 1000, maxNodes: payload.max_nodes, usedNodes: 0, revoked: false };
          workspaces[1].grants.push(grant); resolve({ grant, token: secret });
        };
      });
      all('.cluster-access-form .btn-primary')[0].click();
      await until(() => !!release, 'Credential creation not sent');
      assert(all('.cluster-access-form .btn-primary')[0].disabled, 'Credential issue permits duplicate submits');
      const issues = c.commands.filter(item => item.command === 'cluster_join_token_create');
      assert(issues.length === 1 && issues[0].payload.workspace_id === 'team/qa' && issues[0].payload.ttl_seconds === 180 && issues[0].payload.max_nodes === 2, 'Wrong gateway or join limits');
      release();
      await until(() => all('.cluster-issued-credential textarea')[0]?.value === secret, 'Issued credential not displayed');
      const copy = navigator.clipboard.writeText;
      navigator.clipboard.writeText = async () => { throw new Error('Clipboard denied'); };
      try {
        all('.cluster-issued-credential .btn-primary')[0].click();
        await until(() => all('.cluster-issued-credential [role="alert"]').length, 'Clipboard failure has no manual fallback');
      } finally { navigator.clipboard.writeText = copy; }
      all('.cluster-issued-credential .btn-primary')[0].click();
      await until(() => c.clipboard.includes(secret), 'Credential copy failed');
      assert(!document.querySelector('.cluster-join-instructions pre').textContent.includes(secret), 'Secret leaked into command');
      assert(document.querySelector('.cluster-join-instructions pre').textContent.includes('--join-token-file'), 'Startup command omits credential file');
      assert(!Object.values(localStorage).includes(secret) && !Object.values(sessionStorage).includes(secret), 'Credential was persisted');
      all('.cluster-dialog .modal-foot button')[0].click();
      await until(() => !all('.cluster-dialog').length, 'Close access management');
      all('.gateway-cluster button').find(button => button.textContent === (zh ? '接入管理' : 'Access management')).click();
      await until(() => all('.cluster-access-form').length, 'Reopen access management');
      assert(!all('.cluster-issued-credential').length && !document.body.textContent.includes(secret), 'Secret could be retrieved after closing');
      const firstGrant = () => all('.cluster-access-row')[0];
      firstGrant().querySelector('button').click();
      await until(() => all('.cluster-revoke-confirm').length, 'Disable credential confirmation missing');
      assert(all('.cluster-revoke-confirm')[0].textContent.includes(zh ? '已经注册的节点仍可同步' : 'Registered nodes can still sync'), 'Disablement is confused with node revocation');
      all('.cluster-revoke-confirm .btn-quiet')[0].click();
      await until(() => !all('.cluster-revoke-confirm').length, 'Cancel disable');
      assert(!c.commands.some(item => item.command === 'cluster_join_token_revoke'), 'Cancel disabled a credential');
      c.handlers.cluster_join_token_revoke = payload => {
        assert(payload.workspace_id === 'team/qa' && payload.grant_id === 'grant-1', 'Wrong credential target');
        workspaces[1].grants[0].revoked = true; return { ok: true };
      };
      firstGrant().querySelector('button').click();
      await until(() => all('.cluster-revoke-confirm .btn-danger').length, 'Disable confirmation');
      all('.cluster-revoke-confirm .btn-danger')[0].click();
      await until(() => firstGrant().textContent.includes(zh ? '已禁用' : 'Disabled'), 'Credential not disabled');
      assert(!workspaces[1].nodes[0].revoked, 'Disabling credential revoked an existing node');
      all('.cluster-dialog .modal-foot button')[0].click();
      await until(() => !all('.cluster-dialog').length, 'Close access management');
      const node = () => all('.cluster-registered-nodes li')[0];
      node().querySelector('button').click();
      await until(() => all('.cluster-revoke-confirm').length, 'Node revocation confirmation missing');
      all('.cluster-revoke-confirm .btn-quiet')[0].click();
      await until(() => !all('.cluster-revoke-confirm').length, 'Cancel node revoke');
      assert(!c.commands.some(item => item.command === 'cluster_node_revoke'), 'Cancel revoked node');
      c.handlers.cluster_node_revoke = () => { throw { code: 'NODE_NOT_FOUND' }; };
      node().querySelector('button').click();
      await until(() => all('.cluster-revoke-confirm .btn-danger').length, 'Node confirmation');
      all('.cluster-revoke-confirm .btn-danger')[0].click();
      await until(() => all('.cluster-registered-nodes > .callout.bad[role="alert"]').length, 'Revoke error missing');
      c.handlers.cluster_node_revoke = payload => {
        assert(payload.workspace_id === 'team/qa' && payload.node_id === 'node-1-0', 'Wrong node target');
        workspaces[1].nodes[0].revoked = true; return { ok: true };
      };
      all('.cluster-revoke-confirm .btn-danger')[0].click();
      await until(() => node().textContent.includes(zh ? '已撤销' : 'Revoked') && !all('.cluster-revoke-confirm').length, 'Node not revoked');
      assert(!workspaces[0].nodes[0].revoked, 'Revocation escaped gateway scope');
      node().querySelector('button').click();
      await until(() => all('.cluster-access-dialog').length, 'Revoked node has no rejoin route');
      all('.cluster-dialog .modal-foot button')[0].click();
      await until(() => !all('.cluster-dialog').length, 'Close rejoin dialog');
      workspaces[1].status = 'archived';
      all('.gateway-cluster button').find(button => button.textContent.includes(zh ? '刷新' : 'Refresh')).click();
      await until(() => !all('.cluster-registered-nodes button').length, 'Archived gateway still permits node changes');
      all('.gateway-cluster button').find(button => button.textContent === (zh ? '接入管理' : 'Access management')).click();
      await until(() => all('.cluster-access-dialog').length, 'Archived access history unavailable');
      assert(!all('.cluster-access-form, .cluster-access-row button, .cluster-issued-credential').length, 'Archived gateway permits issuing or revoking credentials');
      all('.cluster-dialog .modal-foot button')[0].click();
      await until(() => !all('.cluster-dialog').length, 'Close archived access history');
      all('.sidebar-workspace-back')[0].click();
      await until(() => all('.cluster-overview').length && getActiveConsoleWorkspace() === null, 'Return to cluster');
      all('.cluster-archived-section summary')[0].click();
      await until(() => all('.cluster-workspace-card.is-archived .btn-primary').length, 'Archived gateway history entry');
      all('.cluster-workspace-card.is-archived .btn-primary')[0].click();
      await until(() => all('.cluster-registered-nodes').length && getActiveConsoleWorkspace() === 'team/qa', 'Archived gateway lost its read scope');
      assert(!all('.cluster-registered-nodes button').length, 'Reentering an archived gateway enabled node writes');
      all('.gateway-cluster button').find(button => button.textContent === (zh ? '接入管理' : 'Access management')).click();
      await until(() => all('.cluster-access-dialog').length, 'Archived gateway cannot open credential history');
      assert(!all('.cluster-access-form, .cluster-access-row button').length, 'Archived history reenabled writes');
      all('.cluster-dialog .modal-foot button')[0].click();
      await until(() => !all('.cluster-dialog').length, 'Close archive record');
      all('.sidebar-workspace-back')[0].click();
      await until(() => all('.cluster-overview').length && getActiveConsoleWorkspace() === null, 'Return from archived gateway');
    }
  }),
  scenario('desktop.interactions.gateway-cluster', ['interaction-consistency'], 'Gateway cluster requires a trusted management console throughout navigation', async () => {
    const c = window.productShell;
    for (const language of ['zh', 'en']) {
      const label = language === 'zh' ? '网关集群' : 'Gateway cluster';
      const entry = () => all('.nav button').find(button => button.getAttribute('aria-label') === label);
      await seedInteractionAudit(c, { state: 'home', language });
      await until(() => all('.sidebar-health .good').length, 'Ready workstation');
      assert(!entry(), 'Workstation exposed the cluster');
      c.desktop.service.daemon_role = 'management';
      c.handlers.cluster_workspaces_read = () => { throw { code: 'COMMAND_UNKNOWN' }; };
      c.remount();
      await until(() => all('.sidebar-health .good').length, 'Ready management service');
      if (window.fixtureTransport !== 'console') {
        assert(!entry(), 'Native host exposed the cluster');
        continue;
      }
      const { instances } = await import('./gateway-cluster-fixture.mjs');
      const command = 'workspace_gateway_instances_read';
      const refresh = () => all('.gateway-cluster button')[0];
      assert(!c.commands.some(call => call.command === command), 'Cluster read before navigation');
      c.handlers[command] = () => ({ instances, truncated: false });
      await until(entry, 'Cluster entry');
      entry().click();
      const history = () => all('.gateway-cluster summary')[0];
      const rows = () => all('.gateway-cluster li');
      await until(history, 'Stale observations grouped');
      assert(rows().length === 1 && rows()[0].textContent.includes('gateway-a')
        && history().textContent.includes('1'), 'Only recent gateways should be visible initially');
      history().click();
      await until(() => rows().length === 2, 'Expand stale observations');
      assert(all('.gateway-rejection')[0]?.textContent.includes(language === 'zh' ? '摘要不匹配' : 'Digest mismatch'),
        'Rejected configuration reason missing');
      history().click();
      await until(() => rows().length === 1, 'Collapse history');
      c.handlers[command] = () => ({ instances: [instances[1]], truncated: false });
      refresh().click();
      await until(() => history() && !rows().length && all('.gateway-cluster [role="status"]').length,
        'All stale observations must remain accessible with a visible warning');
      c.handlers[command] = () => ({ instances: [{ ...instances[1], contact: 'recent' }], truncated: false });
      refresh().click();
      await until(() => !history() && all('.gateway-rejection').length,
        'A recent rejection must remain visible without an empty history section');
      c.handlers[command] = () => { throw { code: 'GATEWAY_INSTANCES_UNAVAILABLE' }; };
      refresh().click();
      await until(() => all('.gateway-cluster [role="alert"]').length, 'Read failure');
      assert(!all('.gateway-cluster li').length, 'Failure retained previous instances');
      c.handlers[command] = () => ({ instances: [], truncated: false });
      refresh().click();
      await until(() => all('.gateway-cluster [role="status"]')[0]?.textContent.includes(
        language === 'zh' ? '尚未观测到' : 'No gateway instances'), 'Empty response after retry');
      c.handlers[command] = () => { throw { code: 'COMMAND_UNKNOWN' }; };
      refresh().click();
      await until(() => !refresh() && all('.gateway-cluster [role="status"]').length, 'Older management version');
      c.desktop.trusted_authority = false;
      window.dispatchEvent(new Event('focus'));
      await until(() => !entry() && !all('.gateway-cluster').length && all('.home-wrap').length,
        'Refreshed authority did not revoke cluster access');
    }
  }),
  scenario('desktop.interactions.workspace-content-capture', ['interaction-consistency'], 'Management saves policy once and distinguishes persistence from Gateway application', async () => {
    if (window.fixtureTransport !== 'console') return;
    const c = window.productShell;
    const card = () => all('.workspace-content-capture')[0];
    const action = () => card()?.querySelector('button');
    const writes = () => c.commands.filter(({ command }) => command === 'workspace_content_capture_set');
    for (const language of ['zh', 'en']) {
      const t = (zh, en) => language === 'zh' ? zh : en;
      await seedInteractionAudit(c, { state: 'home', language });
      c.desktop.service.daemon_role = 'management';
      let policy = { enabled: false, revision: '9007199254740993', managed_available: false };
      let finish;
      let conflict = true;
      c.handlers.workspace_content_capture_read = () => ({ ...policy });
      c.handlers.workspace_content_capture_set = async ({ expected_revision, enabled }) => {
        assert(expected_revision === policy.revision, 'The UI did not send the revision losslessly');
        if (!enabled && conflict) {
          conflict = false;
          throw { code: 'CONTENT_CAPTURE_CONFLICT' };
        }
        if (enabled) await new Promise(resolve => { finish = resolve; });
        policy = { ...policy, enabled, revision: String(BigInt(policy.revision) + 1n) };
        return { ...policy };
      };
      c.remount();
      const gateway = () => all('.nav button').find(button => button.getAttribute('aria-label') === t('网关配置', 'Gateway configuration'));
      await until(gateway, 'Gateway navigation entry');
      gateway().click();
      await until(() => card()?.textContent.includes(t('此部署不支持动态切换', 'Dynamic switching is unavailable')), 'Legacy status');
      assert(action().disabled && writes().length === 0, 'Legacy deployment can submit capture policy');

      policy = { ...policy, managed_available: true };
      all('.sidebar-settings')[0].click();
      await until(() => !card(), 'Capture hidden outside Gateway configuration');
      gateway().click();
      await until(() => action()?.textContent === t('开启采集', 'Turn capture on') && !action().disabled, 'Managed toggle available');
      action().click();
      await until(() => finish && action()?.disabled, 'Pending save');
      assert(card().textContent.includes(t('正在保存策略', 'Saving policy')) && writes().length === 1, 'Pending save did not lock the action');
      assert(!card().textContent.includes(t('已保存策略：开启', 'Saved policy: On')), 'Pending save reported On');
      finish();
      await until(() => action()?.textContent === t('关闭采集', 'Turn capture off') && !action().disabled, 'Saved On');
      assert(card().textContent.includes(t('应用状态尚未确认', 'Application by individual Gateways is unverified')), 'Saved policy implies confirmed propagation');
      action().click();
      await until(() => action()?.textContent === t('刷新策略', 'Refresh policy'), 'Conflict refresh');
      assert(writes().length === 2, 'Conflict triggered an automatic mutation');
      policy = { ...policy, revision: '9007199254740995' };
      action().click();
      await until(() => action()?.textContent === t('关闭采集', 'Turn capture off') && !action().disabled, 'Current policy restored');
      assert(writes().length === 2, 'Refreshing the policy issued a mutation');
      action().click();
      await until(() => action()?.textContent === t('开启采集', 'Turn capture on') && !action().disabled, 'Saved Off');
      assert(writes().length === 3 && card().textContent.includes(t('已保存策略：关闭', 'Saved policy: Off')), 'One click did not save Off');
    }
  }),
  scenario('desktop.interactions.upstream-capture-limits', ['interaction-consistency'], 'Upstream limits save independently with revision, validation and read-back', async () => {
    if (window.fixtureTransport !== 'console') return;
    const c = window.productShell;
    for (const language of ['zh', 'en']) {
      const t = (zh, en) => language === 'zh' ? zh : en;
      await seedInteractionAudit(c, { state: 'home', language });
      c.desktop.service.daemon_role = 'management';
      let policy = { enabled: false, revision: '9007199254740993', managed_available: true };
      let finish;
      const writes = [];
      c.handlers.workspace_upstream_capture_read = () => ({ ...policy });
      c.handlers.workspace_upstream_capture_set = async payload => {
        writes.push(payload);
        await new Promise(resolve => { finish = resolve; });
        policy = { ...policy, revision: '9007199254740994', request_limit_kib: payload.request_limit_kib, response_limit_kib: payload.response_limit_kib };
        return { ...policy };
      };
      c.remount();
      const gateway = () => all('.nav button').find(node => node.getAttribute('aria-label') === t('网关配置', 'Gateway configuration'));
      const card = () => all('.workspace-upstream-capture')[0];
      const field = direction => card()?.querySelector(`input[name="upstream-${direction}-limit"]`);
      const action = label => [...(card()?.querySelectorAll('button') ?? [])].find(node => node.textContent === label);
      const save = () => action(t('保存正文上限', 'Save body limits'));
      const edit = (direction, value) => {
        const input = field(direction);
        Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set.call(input, value);
        input.dispatchEvent(new Event('input', { bubbles: true }));
      };
      await until(gateway, 'Gateway navigation');
      gateway().click();
      await until(() => card()?.textContent.includes(t('当前管理服务每个方向固定保留', 'This management service uses a fixed limit')), 'Legacy fixed limit');
      assert(!field('request'), 'Older management API offered unsupported limit editing');
      policy = { ...policy, request_limit_kib: 256, response_limit_kib: 256 };
      all('.sidebar-settings')[0].click();
      await until(() => !card(), 'Leave Gateway configuration');
      gateway().click();
      await until(() => field('request')?.value === '256', 'Read both saved defaults');
      edit('request', '1025');
      await until(() => card().querySelector('[role="alert"]'), 'Out-of-range value');
      assert(save().disabled && writes.length === 0, 'Invalid limits were writable');
      action(t('取消修改', 'Cancel changes')).click();
      await until(() => field('request').value === '256' && save().disabled, 'Cancel restores saved values');
      edit('request', '512');
      edit('response', '1024');
      await until(() => !save().disabled, 'Independent limits can be saved');
      save().click();
      await until(() => finish && save().disabled && field('request').disabled, 'Limits locked during save');
      assert(writes.length === 1 && writes[0].expected_revision === '9007199254740993'
        && writes[0].request_limit_kib === 512 && writes[0].response_limit_kib === 1024 && writes[0].enabled === false,
      'Save must preserve the enable state and the precise revision');
      finish();
      await until(() => field('request').value === '512' && field('response').value === '1024'
        && !field('request').disabled && save().disabled, 'Saved values read back');
    }
  }),
  scenario('desktop.interactions.route-save-isolation', ['interaction-consistency'], 'A pending route save locks draft replacement but retains read-only performance navigation', async () => {
    const c=window.productShell;
    await seedInteractionAudit(c,{state:'routing',language:'en'});
    c.desktop.catalog.plans[0].desired.strategy.classifier={kind:'decision_service',service:structuredClone(c.handlers.decision_services_v3().services[0].service)};
    await openInteractionAudit('routing','en');
    all('.quality-view-tabs button').find(n=>n.textContent==='Model performance').click();
    await until(()=>all('.quality-footer-links button').length,'Division entry before save');
    all('.quality-view-tabs button')[0].click();
    const field=()=>all('.plan-identity-fields input')[0];
    await until(()=>field(),'Configuration fields');
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype,'value').set.call(field(),'Route saving first');
    field().dispatchEvent(new Event('input',{bubbles:true}));await pause();
    let release,submitted;
    c.handlers.preview_plan_editor=async({input})=>{
      submitted=input;await new Promise(resolve=>{release=resolve;});
      c.desktop.catalog.drafts.push({draft_id:input.draft_id,plan_id:input.plan_id,base_head_revision:input.expected_head_revision,revision:1,editor:structuredClone(input.editor)});
      return {state:'succeeded',operation:{operation_id:'operation/isolated-save',state:'succeeded',sequence:1,cancellable:false,safe_error_code:null}};
    };
    all('.plan-editor .editor-header button').find(n=>n.textContent==='Save draft').click();await until(()=>release,'Pending save');
    all('.quality-view-tabs button').find(n=>n.textContent==='Model performance').click();
    await until(()=>all('.quality-performance-panel').length,'Read-only performance during save');
    assert(!all('.quality-footer-links button').some(n=>!n.matches(':disabled')),'Pending save allows division replacement');
    const replacement=await (await import('../../../src/ui/discard-guard.ts')).requestEditorReplacement('routing');
    assert(!replacement&&!all('dialog[open]').length,'Pending save allowed editor replacement through a navigation guard');
    assert(!all('.new-plan-workspace').length,'Pending save switched to another editor');
    release();await until(()=>all('.plan-editor .editor-header button').some(n=>!n.disabled),'Save completion');
    all('.quality-view-tabs button')[0].click();
    await until(()=>field(),'Saved configuration fields');
    assert(field().value==='Route saving first'&&submitted.editor.display_name===field().value,'Save readback changed the owned draft');
    assert(writes().length===1,'Viewing performance submitted another mutation');
  }),
  scenario('desktop.interactions.guard-owner-unmount', ['interaction-consistency'], 'Removing a dialog owner releases only its pending confirmation so a new editor can still leave', async () => {
    for(const readonly of [false,true]) {
      await fresh('routing-new');
      const c=window.productShell;
      const name=all('.plan-identity-fields input')[0];
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype,'value').set.call(name,'Unmounted route draft');
      name.dispatchEvent(new Event('input',{bubbles:true}));await pause();
      const helper=await import('../../../src/ui/discard-guard.ts');
      const readonlyDecision=readonly?helper.confirmDiscard('zh'):null;
      if(!readonly) all('.routing-page .toolbar-actions button').find(n=>n.textContent==='取消').click();
      await until(()=>all('dialog[open]').length,'First owner confirmation');
      c.remount();
      await until(()=>!all('dialog[open]').length,'Removed owner dialog');
      if(readonlyDecision) assert(await readonlyDecision===false,'Unmount accepted the old discard');
      await openInteractionAudit('routing-new');
      const next=all('.plan-identity-fields input')[0];
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype,'value').set.call(next,'New owner draft');
      next.dispatchEvent(new Event('input',{bubbles:true}));await pause();
      all('.routing-page .toolbar-actions button').find(n=>n.textContent==='取消').click();
      await until(()=>all('dialog[open]').length,'Previous owner left the shared guard pending');
      all('dialog[open] button').find(n=>n.textContent==='继续编辑').click();await until(()=>!all('dialog[open]').length,'New owner keep');
      assert(next.value==='New owner draft'&&writes().length===0,'Previous owner changed or saved the new draft');
      all('.routing-page .toolbar-actions button').find(n=>n.textContent==='取消').click();await until(()=>all('dialog[open]').length,'New owner discard');
      all('dialog[open] button').find(n=>n.textContent==='不保存').click();await until(()=>!all('dialog[open]').length,'Discard');
    }
  }),
  scenario('desktop.interactions.sidebar-update', ['interaction-consistency'], 'A confirmed update opens and focuses Updates through the existing editor guard', async () => {
    const c = window.productShell;
    await seedInteractionAudit(c, { state: 'home', language: 'zh', theme: 'dark' });
    if (window.fixtureTransport === 'console') {
      all('.sidebar-settings')[0].click();
      await until(() => all('.settings-page').length, 'Console Settings');
      assert(!all('.settings-updates, .sidebar-update-entry').length && !c.commands.some(({ command }) => command.startsWith('update_')),
        'The browser console used a native update capability');
      return;
    }

    const release = { version: '0.5.1', notes: { zh: '更新说明', en: 'Release notes' }, size: 1000 };
    let view = { ...c.fixtureResponse('update_status', {}), phase: 'idle' };
    let finishCheck;
    c.handlers.update_status = () => structuredClone(view);
    c.handlers.update_check = async () => {
      view.phase = 'checking';
      const phase = await new Promise(resolve => { finishCheck = resolve; });
      view = { ...view, phase, available: phase === 'available' ? release : null };
      return structuredClone(view);
    };
    const entry = () => all('.sidebar-update-entry')[0];
    const count = command => c.commands.filter(item => item.command === command).length;
    const updatesFocused = () => {
      const heading = all('.settings-updates h2')[0];
      if (!heading || document.activeElement !== heading) return false;
      const position = heading.getBoundingClientRect();
      const page = heading.closest('.page-content').getBoundingClientRect();
      return position.top >= page.top && position.bottom <= page.bottom
        && all('[role="tab"][aria-selected="true"]').some(tab => tab.textContent === '通用');
    };

    await until(() => all('.home-wrap').length && all('.sidebar-health .good').length, 'Home before update discovery');
    await until(() => finishCheck, 'Background check on Home');
    assert(!entry(), 'An unresolved check advertised an update');
    finishCheck('available');
    await until(entry, 'Confirmed update shortcut');
    const reads = count('update_status');
    await new Promise(resolve => setTimeout(resolve, 1100));
    assert(count('update_check') === 1 && count('update_status') === reads, 'The settled updater kept polling on Home');

    all('.sidebar-settings')[0].click();
    await until(() => all('.settings-tabs button').length, 'Settings tabs');
    all('.settings-tabs button').find(tab => tab.textContent === '服务与接入').click();
    await until(() => all('[data-settings-panel="runtime"]').length, 'Selected non-General tab');
    all('.sidebar button').find(button => button.getAttribute('aria-label') === '首页').click();
    await until(() => all('.home-wrap').length, 'Return to Home');
    entry().click();
    await until(updatesFocused, 'Open General and focus Updates');
    assert(all('.settings-updates').some(group => group.textContent.includes(release.version)),
      'The destination did not use the confirmed version');

    await openInteractionAudit('routing-new');
    const name = all('.plan-identity-fields input')[0];
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set.call(name, 'Unsaved route');
    name.dispatchEvent(new Event('input', { bubbles: true }));
    await pause();
    entry().click();
    await until(() => all('dialog[open]').length, 'Shortcut honors the editor guard');
    all('dialog[open] button').find(button => button.textContent === '继续编辑').click();
    await until(() => !all('dialog[open]').length, 'Keep editing closes the confirmation');
    assert(visible(name) && name.value === 'Unsaved route', 'Keep editing lost the draft');
    entry().click();
    await until(() => all('dialog[open]').length, 'Confirm leaving through the shortcut');
    all('dialog[open] button').find(button => button.textContent === '不保存').click();
    await until(updatesFocused, 'The shortcut works again after confirming');
    assert(count('update_check') === 1 && !count('update_download') && !count('update_install') && !count('update_cancel'),
      'Visiting Updates submitted an updater action');

    finishCheck = undefined;
    all('.settings-updates button').find(button => button.textContent === '检查更新').click();
    await until(() => finishCheck, 'Manual check still works');
    finishCheck('current');
    await until(() => !entry() && all('.settings-updates').some(group => group.textContent.includes('已是最新稳定版本')),
      'A newer check removes the shortcut when the installed version is current');
  }),
  scenario('desktop.interactions.update-status-recovers', ['interaction-consistency', 'native-updates'], 'A successful update status read clears the read error and preserves command errors', async () => {
    const c = window.productShell;
    await seedInteractionAudit(c, { state: 'home', language: 'zh' });
    const view = {
      ...c.fixtureResponse('update_status', {}),
      phase: 'available',
      available: { version: '0.5.1', notes: { zh: '示例更新说明', en: 'Example release notes' }, size: 1000 },
    };
    let reads = 0;
    let recoverRead;
    c.handlers.update_status = () => {
      reads += 1;
      if (reads === 1) throw { code: 'UPGRADE_STATUS_UNAVAILABLE' };
      if (reads === 2) return new Promise(resolve => { recoverRead = () => resolve(structuredClone(view)); });
      return structuredClone(view);
    };

    const updates = () => all('.settings-updates')[0];
    const error = () => updates()?.querySelector('.settings-inline-error')?.textContent ?? '';
    await until(() => reads === 1, 'Failed background status read');
    all('.sidebar-settings')[0].click();
    await until(() => recoverRead && error().includes('UPGRADE_STATUS_UNAVAILABLE'), 'Read error before the retry resolves');
    const readErrorMessage = error();
    recoverRead();
    await until(() => updates()?.textContent.includes('可升级到 0.5.1'), 'Recovered available version');
    assert(!error(), 'The successful status read left a stale error in Settings');
    assert(readErrorMessage.includes('暂时无法读取版本状态'), 'The UI reported a failed status read as an upgrade failure');

    c.handlers.update_download = () => { throw { code: 'UPGRADE_DOWNLOAD_FAILED' }; };
    all('.settings-updates button').find(button => button.textContent === '下载更新').click();
    await until(() => error().includes('UPGRADE_DOWNLOAD_FAILED'), 'Rejected download command');
    view.available.notes.zh = '已重新读取的更新说明';
    await until(() => updates()?.textContent.includes(view.available.notes.zh), 'Fresh status read after the command failure');
    assert(error().includes('UPGRADE_DOWNLOAD_FAILED'), 'Status polling cleared a real command error');
  }),
  scenario('desktop.interactions.update-download-cancel', ['interaction-consistency', 'native-updates'], 'A pending macOS download permits cancellation while duplicate download and cancel requests are blocked', async () => {
    for (const phase of ['downloading','verifying']) {
      await fresh('settings-general');
      const c=window.productShell;
      const view={current_version:'0.5.0',phase:'available',available:{version:'0.5.1',notes:{zh:'更新说明',en:'Release notes'},size:1000},downloaded_bytes:0,active_calls:0,active_tasks:0,error:null,can_install:true,package_ready:false,recovery:null};
      let releaseDownload,releaseCancel,downloads=0,cancels=0,downloadPending=false;
      c.handlers.update_status=()=>structuredClone(view);
      c.handlers.update_download=async()=>{downloads++;downloadPending=true;view.phase=phase;await new Promise(resolve=>{releaseDownload=resolve;});downloadPending=false;return structuredClone(view);};
      c.handlers.update_cancel=async()=>{cancels++;assert(downloadPending,'Cancellation waited for the download command to finish');await new Promise(resolve=>{releaseCancel=resolve;});view.phase='available';return structuredClone(view);};
      const button=copy=>all('.settings-group button').find(n=>n.textContent===copy);
      await until(()=>button('下载更新')&&!button('下载更新').disabled,'Available update');
      button('下载更新').click();button('下载更新')?.click();
      await until(()=>button('取消升级'),'Polled download phase');
      const cancel=button('取消升级');
      assert(downloadPending&&!cancel.disabled,'A pending download disabled its cancel action');
      cancel.click();cancel.click();await until(()=>cancels===1,'Cancel request');
      assert(downloads===1&&cancel.disabled,'Download or cancellation was duplicated');
      releaseCancel();await until(()=>!button('取消升级'),'Cancelled download status');
      assert(button('下载更新').disabled,'Another download started before the original command returned');
      releaseDownload();await until(()=>!button('下载更新').disabled,'Download and cancel flags cleared');
      assert(cancels===1&&downloads===1,'Cancellation replayed a mutation');
    }
  }),
  scenario('desktop.interactions.route-dirty-cancel', ['interaction-consistency'], 'New route Cancel preserves edited input, supports guarded draft save, and keeps read-only exits non-mutating', async () => {
    for(const language of ['zh','en']) {
      const t=(zh,en)=>language==='zh'?zh:en;
      await fresh('routing-new',language);
      const c=window.productShell,field=()=>all('.plan-identity-fields input')[0];
      const cancel=()=>all('.routing-page .toolbar-actions button').find(n=>n.textContent===t('取消','Cancel'));
      const dialog=()=>all('dialog[open]')[0];
      const choose=copy=>[...dialog().querySelectorAll('button')].find(n=>n.textContent===copy).click();
      const edit=(node,value)=>{Object.getOwnPropertyDescriptor(HTMLInputElement.prototype,'value').set.call(node,value);node.dispatchEvent(new Event('input',{bubbles:true}));};
      edit(field(),'Guarded route');await pause();cancel().click();
      await until(()=>dialog(),'Dirty Cancel did not ask before discarding');
      choose(t('继续编辑','Keep editing'));await until(()=>!dialog(),'Keep editing');
      assert(field().value==='Guarded route'&&writes().length===0,'Keep editing lost draft input or saved it');
      cancel().click();await until(()=>dialog(),'Discard choice');choose(t('不保存','Discard'));
      await until(()=>!all('.new-plan-workspace').length,'Discard did not close');
      assert(writes().length===0,'Discard submitted a route mutation');
      await openInteractionAudit('routing-new',language);edit(field(),'Saved on leave');
      edit(all('.plan-identity-fields input')[1],'Review draft');await pause();
      let releaseSave;
      c.handlers.preview_plan_editor=async({input})=>{
        assert(input.action==='save_draft'&&input.editor.display_name==='Saved on leave','Leave changed the submitted intent');
        await new Promise(resolve=>{releaseSave=resolve;});
        c.desktop.catalog.drafts.push({draft_id:input.draft_id,revision:1,editor:structuredClone(input.editor)});
        return {state:'succeeded',operation:{operation_id:'operation/guarded-leave',state:'succeeded',sequence:1,cancellable:false,safe_error_code:null}};
      };
      cancel().click();await until(()=>dialog(),'Save leave choice');choose(t('保存草稿并离开','Save draft and leave'));
      await until(()=>releaseSave,'Draft submission');
      assert([...dialog().querySelectorAll('.modal-foot button')].every(n=>n.disabled),'Pending draft save permits duplicate leave actions');
      releaseSave();await until(()=>!dialog()&&!all('.new-plan-workspace').length,'Confirmed draft did not close');
      assert(c.desktop.catalog.drafts.some(d=>d.editor.display_name==='Saved on leave'),'Leaving lost the saved draft');
      await openInteractionAudit('routing-new',language);edit(field(),'Read-only draft');await pause();
      const before=writes().length;cancel().click();await until(()=>dialog(),'Confirmation before authority loss');
      const staleSave=[...dialog().querySelectorAll('button')].find(n=>n.textContent===t('保存草稿并离开','Save draft and leave'));
      await loseInteractionAuthority(c);
      await until(()=>field().matches(':disabled')&&staleSave.disabled,'Open confirmation did not follow authority loss');
      staleSave.click();await pause();assert(writes().length===before,'Open confirmation used stale write authority');
      choose(t('继续编辑','Keep editing'));await until(()=>!dialog(),'Keep after authority loss');
      cancel().click();await until(()=>dialog(),'Read-only Cancel guard');
      assert(![...dialog().querySelectorAll('button')].some(n=>n.textContent===t('保存草稿并离开','Save draft and leave')),'Read-only exit offers a write');
      choose(t('继续编辑','Keep editing'));await until(()=>!dialog(),'Read-only keep');assert(field().value==='Read-only draft','Read-only keep lost input');
      cancel().click();await until(()=>dialog(),'Read-only discard');choose(t('放弃修改','Discard changes'));
      await until(()=>!all('.new-plan-workspace').length,'Read-only discard did not close');
      assert(writes().length===before,'Read-only cancellation submitted a mutation');
    }
  }),
  scenario('desktop.interactions.tab-focus-return', ['interaction-consistency'], 'Activating a model tab keeps keyboard focus on the newly visible selected tab', async () => {
    for (const language of ['zh','en']) {
      await fresh('decision',language);
      const label=language==='zh'?'通用模型':'General models';
      const target=all('.model-category-tabs button').find(n=>n.textContent===label);
      target.focus();target.click();
      await until(()=>all('.models-feature').length && !all('.decision-models-page').length,'Activated model view');
      const selected=all('.model-category-tabs button').find(n=>n.textContent===label);
      await pause();
      assert(document.activeElement===selected,'Activating a tab lost focus when its former page became hidden');
      assert(writes().length===0,'Activating a model view submitted a mutation');
    }
  }),
  scenario('desktop.interactions.credential-cancel', ['interaction-consistency'], 'Credential Cancel uses the same dirty-draft guard as closing the window and keeps persisted keys unchanged', async () => {
    await fresh('models-credentials-discard');
    const guard=all('dialog[open]')[0];
    assert(guard,'Credential Cancel silently discarded an edited draft');
    const keep=[...guard.querySelectorAll('button')].find(n=>n.textContent==='继续编辑');
    keep.click();await until(()=>!all('dialog[open]').length,'Keep editing did not dismiss guard');
    assert(all('[role="dialog"]').length===1 && !all('.oc-key-row').length,'Keep editing lost the credential draft');
    const cancel=all('[role="dialog"] .modal-foot button').find(n=>n.textContent==='取消');
    cancel.click();await until(()=>all('dialog[open]').length,'Repeated Cancel did not guard draft');
    [...all('dialog[open]')[0].querySelectorAll('button')].find(n=>n.textContent==='放弃修改').click();
    await until(()=>!all('[role="dialog"],dialog[open]').length,'Discard did not close credential editor');
    assert(writes().length===0 && window.productShell.management.sources.find(n=>n.source_id==='source/bailian/coding').keys.length===1,'Discard changed persisted credentials');
  }),
  scenario('desktop.interactions.read-only-exit', ['interaction-consistency'], 'Decision model and extension drafts can be cancelled after authority is lost without saving or testing', async () => {
    for (const state of ['decision-readonly', 'decision-extension-readonly']) {
      await fresh(state);
      const form = all('.decision-connection-form')[0], buttons = [...form.querySelectorAll('.decision-form-actions button')];
      assert(buttons.length===3 && !buttons[0].matches(':disabled'), 'Read-only mode traps the user by disabling Cancel');
      assert(buttons.slice(1).every(node=>node.matches(':disabled')), 'Read-only mode exposes a save action');
      buttons[0].click(); await until(()=>!all('.decision-connection-form').length,'Cancel did not leave read-only draft');
      assert(writes().length===0,'Cancelling a read-only draft wrote or tested configuration');
    }
  }),
  scenario('desktop.interactions.tab-navigation', ['interaction-consistency'], 'View tabs have one keyboard stop; arrow navigation preserves dirty models until explicit activation and discard', async () => {
    await fresh('decision-editor');
    const field=all('[data-native-field="name"]')[0];
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype,'value').set.call(field,'Unsaved decision');
    field.dispatchEvent(new Event('input',{bubbles:true})); await pause();
    const tabs=all('.model-category-tabs [role="tab"]');
    assert(tabs.length===2 && tabs.filter(node=>node.tabIndex===0).length===1,'Model categories lack consistent keyboard tabs');
    const active=tabs.find(node=>node.getAttribute('aria-selected')==='true'); active.focus();
    active.dispatchEvent(new KeyboardEvent('keydown',{key:'Home',bubbles:true}));
    await pause();
    assert(document.activeElement===tabs[0] && all('[data-native-field="name"]')[0]?.value==='Unsaved decision','Focusing another tab changed or lost the draft');
    tabs[0].click();
    await until(()=>all('dialog[open],.route-leave-dialog').length,'Explicit navigation did not guard dirty model');
    const keep=all('button').find(node=>/继续编辑|Keep editing/.test(node.textContent));
    assert(keep,'Discard guard lacks Keep editing'); keep.click();
    await until(()=>all('[data-native-field="name"]')[0]?.value==='Unsaved decision','Keep editing lost the draft');
    assert(writes().length===0,'Keyboard navigation wrote or tested configuration');
    for (const state of ['routing','agent']) {
      await fresh(state);
      const tabs=all(state==='routing'?'.quality-view-tabs [role="tab"]':'.agent-tabs [role="tab"]');
      assert(tabs.length===2,'Equivalent view tabs lack the shared navigation pattern');
      tabs[0].focus();tabs[0].dispatchEvent(new KeyboardEvent('keydown',{key:'End',bubbles:true}));await pause();
      assert(document.activeElement===tabs[1] && tabs[0].getAttribute('aria-selected')==='true','Arrow navigation activated a guarded view or lost focus');
      tabs[1].click(); await until(()=>tabs[1].getAttribute('aria-selected')==='true','Explicit activation failed');
    }
  }),
  scenario('desktop.interactions.unknown-cli', ['interaction-consistency'], 'An unavailable CLI status offers a read retry and never installs an unknown entry', async () => {
    await fresh('settings-error');
    const section=all('.settings-group').find(node=>node.querySelector('h2')?.textContent==='CLI');
    const buttons=[...section.querySelectorAll('button')];
    assert(buttons.length===1 && buttons[0].textContent==='重试' && !buttons[0].disabled,'Unknown CLI status offers a mutation instead of a read retry');
    let reads=0;window.productShell.handlers.cli_entry_status=()=>{reads++;return{state:'missing',entry_path:'/opt/hiroute/bin/hiroute',path_contains_entry_directory:false,command_resolves_to_app_cli:false,daemon_available:true};};
    buttons[0].click(); await until(()=>section.textContent.includes('尚未安装'),'Retry did not read back entry state');
    assert(reads===1 && writes().length===0,'CLI read retry submitted a write or duplicate request');
  }),
  scenario('desktop.interactions.management-mappings', ['interaction-consistency', 'model-connections'], 'Mappings follow exact bindings, current drafts and route access', async () => {
    if (window.fixtureTransport !== 'console') return;
    const c = window.productShell;
    for (const language of ['zh', 'en']) {
      const t = (zh, en) => language === 'zh' ? zh : en;
      await seedInteractionAudit(c, { state: 'home', language });
      c.desktop.service.daemon_role = 'management';
      const plan = c.desktop.catalog.plans.find(p => p.agent_plan_id === 'plan/daily-coding');
      const source = c.management.sources.find(s => s.source_id === 'source/bailian/coding');
      source.models.unshift({ ...source.models[0], binding_id: 'binding/sibling', model_ref: 'ref/sibling', display_name: 'Sibling' });
      const { editor } = c.fixtureResponse('plan_editor_options', { input: { authoring: { plan_id: plan.agent_plan_id } } }).authoring;
      editor.custom_alias = 'pending-name';
      c.desktop.catalog.drafts = [{ draft_id: 'draft/daily', plan_id: plan.agent_plan_id, base_head_revision: plan.head.head_revision, revision: 1, editor }];
      const mappings = async () => {
        const previous = document.querySelector('.nav');
        c.remount();
        await until(() => !previous?.isConnected && all('.nav').length, 'Remount');
        await openInteractionAudit('models', language);
        const tab = all('.model-category-tabs button').find(b => b.textContent === t('模型映射', 'Model mappings'));
        assert(tab, 'Missing mappings tab');
        tab.click();
        await until(() => all('article.mapping-row').length, 'Published mappings');
        const row = all('article.mapping-row').find(r => r.textContent.includes(plan.model_alias));
        assert(row && !row.textContent.includes('pending-name') && row.textContent.includes(t('有草稿', 'Draft')), 'Draft replaced published alias');
        assert(row.scrollWidth <= row.clientWidth + 1, 'Mapping row overflows');
        return row;
      };
      const row = await mappings();
      const test = [...row.querySelectorAll('button')].find(b => b.textContent === t('网关测试', 'Gateway test'));
      assert(test, 'Missing gateway test entry');
      const requests = [];
      c.handlers.workspace_model_test = ({ request }) => {
        requests.push(request);
        return requests.length === 1 ? { error: 'authorization', raw: request.client_key } : { reply: 'ok' };
      };
      test.click();
      const key = () => all('.model-test input[type=password]')[0];
      const send = () => all('.model-test .btn-primary')[0];
      await until(key, 'Missing temporary client credential');
      assert(!key().value && send().disabled && requests.length === 0, 'Unexpected initial credential or request');
      const protocol = all('.model-test select')[0];
      protocol.value = 'chat_completions';
      protocol.dispatchEvent(new Event('change', { bubbles: true }));
      setTestInput(key(), 'ephemeral-fixture');
      await until(() => !send().disabled, 'Missing gateway send');
      const stable = await stableTestDialog();
      await refreshTestDialog(c, stable);
      assert(key().value === 'ephemeral-fixture' && protocol.value === 'chat_completions', 'Gateway inputs lost on focus refresh');
      send().click();
      await until(() => all('.model-test [role=alert]').length, 'Gateway failure missing');
      stable();
      assert(!all('.model-test')[0].innerText.includes('ephemeral-fixture') &&
        requests[0].kind === 'gateway' && requests[0].model_alias === plan.model_alias &&
        requests[0].head_revision === plan.head.head_revision && requests[0].agent_plan_id === plan.agent_plan_id &&
        requests[0].protocol === 'chat_completions' && requests[0].client_key === 'ephemeral-fixture', 'Wrong mapping or key leaked');
      send().click();
      await until(() => all('.model-test-reply')[0]?.innerText === 'ok', 'Gateway retry failed');
      stable();
      all('.model-test .modal-head button')[0].click();
      await until(() => !key(), 'Gateway test did not close');
      test.click();
      await until(key, 'Gateway test did not reopen');
      assert(!key().value && !all('.model-test-result').length && requests.length === 2, 'Leaked test state');
      all('.model-test .modal-head button')[0].click();
      await until(() => !key(), 'Gateway test did not close');
      const edit = r => r.querySelector('.btn');
      assert(edit(row).textContent === t('编辑映射', 'Edit mapping'), 'No edit entry');
      edit(row).click();
      const preview = () => all('.mapping-preview')[0];
      const alias = () => all('.plan-alias-field')[0];
      await until(() => alias()?.value === 'pending-name' && preview()?.textContent.includes(plan.model_alias), 'Draft diff against published route');
      assert(preview().textContent.includes('pending-name') && !alias().matches(':disabled'), 'Missing editable draft');
      const link = () => all('.mapping-review .mapping-link').find(b => b.textContent.includes('qwen3-coder-plus'));
      await until(link, 'Model deep link');
      link().click();
      await until(() => all('.models-feature .detail-identity h2').some(h => h.textContent === 'Qwen3-Coder-Plus'), 'Opened a sibling instead of the selected model');
      const back = () => all('.models-feature .v3-linked').find(b => b.textContent.includes(plan.model_alias));
      await until(back, 'No route alias in model details');
      back().click();
      await until(() => alias()?.value === 'pending-name', 'Lost route draft on return');
      assert(!writes().length, 'Mapping navigation wrote data');
      c.desktop.service.mutation_available = false;
      const readOnly = await mappings();
      assert(!readOnly.innerText.includes(t('网关测试', 'Gateway test')), 'Read-only gateway send exposed');
      assert(edit(readOnly).textContent === t('查看映射', 'View mapping'), 'Read-only action mislabeled');
      edit(readOnly).click();
      await until(() => alias()?.matches(':disabled'), 'Read-only alias editable');
    }
  }),
  scenario('desktop.interactions.rename-model-alias', ['interaction-consistency'], 'Renaming a published model alias keeps the route ID and warns clients before publication', async () => {
    if (window.fixtureTransport !== 'console') return;
    const c = window.productShell;
    for (const language of ['zh', 'en']) {
      const zh = language === 'zh';
      await seedInteractionAudit(c, { state: 'routing', language });
      c.desktop.service.daemon_role = 'management';
      const previous = document.querySelector('.nav');
      c.remount();
      await until(() => !previous?.isConnected && all('.sidebar-health .good').length, 'Management ready');
      await openInteractionAudit('routing', language);
      const alias = () => all('.plan-alias-field')[0];
      await until(() => alias()?.value, 'Published name');
      assert(alias().labels[0].textContent === (zh ? '对外模型名称（model）' : 'Client-facing model name (model)'), 'Client-facing name is unclear');
      const old = alias().value;
      const plan = c.desktop.catalog.plans.find(p => p.model_alias === old);
      assert(plan && !alias().readOnly && !alias().matches(':disabled'), 'Alias is not editable');
      const change = value => {
        Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set.call(alias(), value);
        alias().dispatchEvent(new Event('input', { bubbles: true }));
      };
      const publish = () => all('.routing-page button').find(node => node.textContent.trim() === (zh ? '发布更改' : 'Publish changes'));
      let submitted, cancel;
      c.handlers.preview_plan_editor = async ({ input }) => {
        submitted = input;
        await new Promise(resolve => { cancel = resolve; });
        return { state: 'cancelled_before_apply', operation: null };
      };
      change('fresh-model');
      await until(() => all('.plan-alias [role="status"]')[0]?.textContent.includes(old), 'Previous name and consequence visible');
      const preview = all('.mapping-preview')[0];
      assert(preview?.textContent.includes(old) && preview.textContent.includes('fresh-model'), 'Live preview missing rename');
      assert(preview.querySelectorAll('tbody tr').length === 1, 'Rename preview reported unrelated changes');
      assert(!submitted, 'Editing an alias began publication');
      await until(() => publish() && !publish().disabled, 'Publish alias edit');
      publish().click();
      await until(() => submitted && alias().matches(':disabled'), 'Lock editor while confirming');
      cancel();
      await until(() => !alias().matches(':disabled'), 'Cancelled alias confirmation');
      assert(submitted.action === 'publish' && submitted.editor.custom_alias === 'fresh-model', 'New alias lost');
      assert(submitted.plan_id === plan.agent_plan_id && submitted.expected_head_revision === plan.head.head_revision, 'Wrong route or revision');
      assert(plan.model_alias === old && alias().value === 'fresh-model', 'Cancel changed the route or discarded the edit');
      change(old);
      await until(() => !all('.plan-alias [role="status"]').length, 'Warning disappears on revert');
      c.desktop.service.mutation_available = false;
      const nav = document.querySelector('.nav');
      c.remount();
      await until(() => !nav?.isConnected && all('.nav').length, 'Management read-only session');
      await openInteractionAudit('routing', language);
      await until(() => alias()?.matches(':disabled') && publish()?.disabled, 'Read-only alias and publish');
    }
  }),
  scenario('desktop.interactions.route-actions', ['interaction-consistency'], 'Routing actions are in the page toolbar and create actions follow Cancel, draft, Enable order', async () => {
    await fresh('routing');
    const toolbar=all('.routing-page .toolbar-actions')[0];
    assert(toolbar.textContent.includes('映射 Agent'),'Mapping action breaks the page frame above the route list');
    await openInteractionAudit('routing-new');
    const buttons=all('.routing-page .toolbar-actions button');
    assert(buttons[0].textContent==='取消' && buttons.at(-1).textContent==='启用','Create route actions differ from other editors');
    await until(() => all('.new-plan-workspace .plan-alias-field').length, 'New route editor loaded');
    buttons[0].click(); await until(()=>!all('.new-plan-workspace').length,'Cancel did not close a clean route draft');
    assert(writes().length===0,'Opening and cancelling a route persisted configuration');
  }),
  scenario('desktop.interactions.read-only-routing', ['interaction-consistency'], 'Losing write authority disables route edits and publication while retaining view navigation', async () => {
    await fresh('routing-readonly');
    const fields=all('.plan-identity-fields input');
    assert(fields.length===2 && fields.every(n=>n.matches(':disabled')),'Read-only routing leaves editable fields');
    assert(all('.plan-editor .editor-header button').every(n=>n.matches(':disabled')),'Read-only routing exposes publication');
    const performance=all('.quality-view-tabs button').find(n=>n.textContent==='模型表现');
    assert(performance && !performance.matches(':disabled'),'Read-only routing disables view navigation');
    performance.click(); await until(()=>all('.quality-performance-panel').length,'Read-only performance view did not open');
    assert(writes().length===0,'Read-only view navigation submitted a mutation');
  }),
  scenario('desktop.interactions.diagnostics-save', ['interaction-consistency'], 'One log-level draft saves explicitly with its accepted revision and prevents duplicate submission', async () => {
    await fresh('settings-records');
    const section=all('.settings-group').find(n=>n.querySelector('#diagnostics-heading'));
    assert(section && !section.querySelector('input[type=checkbox]'),'Two controls compete for the same log-level draft');
    const select=section.querySelector('select');
    await until(()=>window.productShell.commands.some(c=>c.command==='diagnostic_status'),'Diagnostic status');
    select.value='debug';select.dispatchEvent(new Event('change',{bubbles:true}));await pause();
    let count=0,release;
    window.productShell.handlers.set_diagnostic_level=async({input})=>{
      count++;assert(input.expected_revision===1 && input.level==='debug','Log save lost its accepted revision or draft');
      await new Promise(resolve=>{release=resolve;});
      return {schema:'hiroute.diagnostics-status/v1',settings:{revision:2,level:'debug'},logs_directory_available:true};
    };
    const save=[...section.querySelectorAll('button')].find(n=>n.textContent==='保存等级');
    await until(()=>!save.disabled,'Changed log level can be saved');
    assert(count===0,'Choosing a log level saved without the explicit action');
    save.click();await until(()=>count===1,'Log save');
    assert(select.disabled && save.disabled,'Pending log save still accepts changes or duplicate submission');
    save.click();assert(count===1,'Log save was duplicated');
    release();await until(()=>!select.disabled && select.value==='debug' && save.disabled,'Saved log level was not retained');
  }),
];
