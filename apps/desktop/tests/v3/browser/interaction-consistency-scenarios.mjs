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
      assert(hero().innerText.trim() === model.display_name, 'Unexpected configuration or runtime placeholder in the header');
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
  scenario('desktop.interactions.gateway-cluster', ['interaction-consistency'], 'Gateway cluster requires a trusted management console throughout navigation', async () => {
    const c = window.productShell;
    for (const language of ['zh', 'en']) {
      const label = language === 'zh' ? '网关集群' : 'Gateway cluster';
      const entry = () => all('.nav button').find(button => button.getAttribute('aria-label') === label);
      await seedInteractionAudit(c, { state: 'home', language });
      await until(() => all('.sidebar-health .good').length, 'Ready workstation');
      assert(!entry(), 'Workstation exposed the cluster');
      c.desktop.service.daemon_role = 'management';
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
      await until(() => all('.gateway-cluster li').length === 2, 'Two observed gateways');
      assert(all('.gateway-rejection')[0]?.textContent.includes(language === 'zh' ? '摘要不匹配' : 'Digest mismatch'),
        'Rejected configuration reason missing');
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
  scenario('desktop.interactions.route-actions', ['interaction-consistency'], 'Routing actions are in the page toolbar and create actions follow Cancel, draft, Enable order', async () => {
    await fresh('routing');
    const toolbar=all('.routing-page .toolbar-actions')[0];
    assert(toolbar.textContent.includes('映射 Agent'),'Mapping action breaks the page frame above the route list');
    await openInteractionAudit('routing-new');
    const buttons=all('.routing-page .toolbar-actions button');
    assert(buttons[0].textContent==='取消' && buttons.at(-1).textContent==='启用','Create route actions differ from other editors');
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
