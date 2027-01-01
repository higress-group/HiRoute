import type { ModelRouteRequest } from '../features/models/model-route';
import type { TrialMapping } from '../features/trial/model';
import { TrialAgentChoice, TrialAgentMapping } from '../features/trial/TrialAgentMapping';
import { Dialog, Disclosure } from '../ui';
import { trustLevelLabel } from '../features/trust/levels';
import { randomId } from '../random-id.ts';
import type { OpenDecisionConnection } from '../features/decision-services/presentation';
import { useEffect, useRef, useState } from 'react';
import { invoke } from '../host/index.ts';
import { PlanEditor, type Draft, type Editor, type Plan, type PlanEditorHandle, type PlanEditorMemory } from '../plan-editor';
import { persistenceTargetWasSuperseded, resolvePersistedEditor, type PersistenceIdentity } from '../plan-editor-persistence';
import { requestEditorReplacement } from '../ui/discard-guard';
import { ProductPage, UiIcon } from '../ui';
import type { DesktopOperation, DesktopSnapshot } from './home-projections';
import type { AgentModelSelection } from '../features/agents/types';
import { agentModelPlanIds } from '../features/agents/status';
import { agentBrand, agentDisplayName, agentEcosystem } from '../features/agents/ecosystems';
import { routingEditorEntries } from '../routing-editor-entries';

export type RoutingEditorIntent = { key: string; plan?: Plan; draft?: Draft; staleDraft?: boolean; focusAlias?: boolean; initialBindingId?: string; initialModelRoute?: ModelRouteRequest; initialContent?: Editor; saveInitialDraft?: boolean; editingMemory?: PlanEditorMemory; initialView?: 'configuration' | 'performance'; initialDivisionBranch?: string };

export function RoutingPage({ language, active = true, refreshVersion = 0, snapshot, operation, loading, busy, mutationAllowed, suggestionPlanIds = [], initialEditor = null, notice, onRefresh, onOperation, onOpenAgent, onOpenSession, onOpenSessions, onOpenServices, onOpenModel }: {
  language: 'zh' | 'en'; snapshot: DesktopSnapshot | null; loading: boolean; busy: boolean;
  active?: boolean; refreshVersion?: number; mutationAllowed: boolean; suggestionPlanIds?: string[];
  operation?: DesktopOperation | null;
  initialEditor?: RoutingEditorIntent | null; notice?: string; onRefresh(): Promise<void>;
  onOperation(operation: DesktopOperation | null): void; onOpenAgent?(agentId: string): void; onOpenSession?(sessionId: string, requestId: string): void; onOpenServices?: OpenDecisionConnection;
  onOpenSessions?(sessionId?: string): void;
  onOpenModel?: import('../features/models/route-mapping').OpenModel;
}) {
  const text = (cn: string, en: string) => language === 'zh' ? cn : en;
  const [editor, setEditor] = useState<RoutingEditorIntent | null>(() => initialEditor ? { ...initialEditor, editingMemory: {} } : null);
  const [associations, setAssociations] = useState<{ planId: string; revision: number; status: 'loading' | 'ready' | 'error'; complete?: boolean; agents?: { agent_id: string; current_selection: AgentModelSelection | null }[] } | null>(null);
  const management = snapshot?.service.daemon_role === 'management';
  const workstationAgentsAvailable = Boolean(snapshot && !management);
  const publishedNotice = management
    ? text('路由已发布。', 'Route published.')
    : text('更改已发布，新请求将使用当前路由。', 'Changes published. New requests will use this routing.');
  const associationPlanId = editor?.plan?.agent_plan_id;
  useEffect(() => {
    if (!active || !associationPlanId || !workstationAgentsAvailable) { setAssociations(null); return; }
    let current = true;
    setAssociations({ planId: associationPlanId, revision: refreshVersion, status: 'loading' });
    void invoke<{ complete: boolean; agents: { agent_id: string; current_selection: AgentModelSelection | null }[] }>('agent_model_associations')
      .then(value => { if (current) setAssociations({ planId: associationPlanId, revision: refreshVersion, status: 'ready', ...value }); })
      .catch(() => { if (current) setAssociations({ planId: associationPlanId, revision: refreshVersion, status: 'error' }); });
    return () => { current = false; };
  }, [active, associationPlanId, workstationAgentsAvailable, refreshVersion]);
  const [mappingChoice, setMappingChoice] = useState<TrialMapping>({ agentId: '', presets: [] });
  const [mappingPlan, setMappingPlan] = useState<Plan | null>(null);
  useEffect(() => { if (!active) setMappingPlan(null); }, [active]);
  const [dirty, setDirty] = useState(false);
  const [showList, setShowList] = useState(false);
  const [localBusy, setLocalBusy] = useState(false);
  const [error, setError] = useState('');
  const [persistedNotice, setPersistedNotice] = useState('');
  const [editorBusy, setEditorBusy] = useState(false);
  const [publicationReady, setPublicationReady] = useState(false);
  const [pendingPersistence, setPendingPersistence] = useState<{ action: 'save_draft' | 'publish'; identity: PersistenceIdentity; operationId: string | null } | null>(null);
  const initialized = useRef(!!initialEditor);
  const trigger = useRef<HTMLElement | null>(null);
  const returnEditor = useRef<RoutingEditorIntent | null>(null);
  const planEditor = useRef<PlanEditorHandle>(null);
  const plans = snapshot?.catalog.plans ?? [];
  const drafts = snapshot?.catalog.drafts ?? [];
  const restoreName = snapshot?.restore_names.find(item => item.plan_id === associationPlanId);
  const canRestoreName = !!restoreName;
  const mutable = mutationAllowed && !!snapshot?.trusted_authority && snapshot.service.mutation_available;
  const modes = { custom_branches: text('自定义分支', 'Custom branches'), fixed_model: text('固定模型', 'Fixed model'), smart_saving: text('按难度分流', 'Difficulty routing'), free_first: text('免费优先', 'Free first') };
  const entries: RoutingEditorIntent[] = routingEditorEntries(plans, drafts);
  const creating = Boolean(editor && !editor.plan && !editor.draft);
  useEffect(() => {
    if (!pendingPersistence || !snapshot) return;
    const pendingScope = pendingPersistence.identity.planId ?? pendingPersistence.identity.draftId;
    const recoveredOperationId = snapshot.pending?.plan_id === pendingScope
      ? snapshot.pending.operation_id
      : null;
    if (!pendingPersistence.operationId && recoveredOperationId
      && operation?.operation_id === recoveredOperationId) {
      setPendingPersistence({ ...pendingPersistence, operationId: recoveredOperationId });
      return;
    }
    const persisted = resolvePersistedEditor(pendingPersistence.action, snapshot.catalog, pendingPersistence.identity, {
      operationId: pendingPersistence.operationId,
      operation,
    });
    if (!persisted && operation?.operation_id === pendingPersistence.operationId
      && operation.state === 'succeeded'
      && persistenceTargetWasSuperseded(pendingPersistence.action, snapshot.catalog, pendingPersistence.identity)) {
      setPendingPersistence(null);
      setError(text('本次更改已完成，但路由随后又被更新。当前输入仍保留，请读取最新状态后决定是否重试。', 'This change completed, but the route was updated again afterward. Your input is retained; review the latest state before retrying.'));
      return;
    }
    if (!persisted) return;
    setEditor(current => ({ ...persisted, editingMemory: current?.editingMemory ?? {} }));
    returnEditor.current = null;
    setDirty(false);
    setPendingPersistence(null);
    setPersistedNotice(pendingPersistence.action === 'save_draft'
      ? text('草稿已保存，可以继续编辑或发布。', 'Draft saved. Continue editing or publish.')
      : publishedNotice);
  }, [operation, pendingPersistence, snapshot]);
  useEffect(() => {
    if (!pendingPersistence?.operationId || operation?.operation_id !== pendingPersistence.operationId) return;
    if (!['rolled_back', 'needs_attention'].includes(operation.state)) return;
    setPendingPersistence(null);
    setError(operation.state === 'rolled_back'
      ? text('更改未生效，当前输入已保留。请读取最新状态后重试。', 'The change was not applied. Your input is retained; refresh the latest state and try again.')
      : text('保存未完成。当前输入已保留，请检查路由实际状态后重试。', 'The save did not complete. Your input is retained; check the current route before retrying.'));
  }, [operation, pendingPersistence]);
  useEffect(() => {
    if (!persistedNotice) return;
    const timer = window.setTimeout(() => setPersistedNotice(''), 4500);
    return () => window.clearTimeout(timer);
  }, [persistedNotice]);
  useEffect(() => {
    if (!initialized.current && snapshot && !snapshot.catalog_error && entries.length) {
      initialized.current = true;
      setEditor({ ...entries[0], editingMemory: {} });
    }
  }, [snapshot]);
  async function choose(next: RoutingEditorIntent, source: HTMLElement) {
    if (busy || localBusy || editorBusy) return;
    if (editor?.key !== next.key && dirty && !(await requestEditorReplacement('routing'))) return;
    trigger.current = source;
    if (editor?.key !== next.key) { setDirty(false); setPendingPersistence(null); setPersistedNotice(''); setEditor({ ...next, editingMemory: {} }); }
    returnEditor.current = null;
    setShowList(false);
  }
  async function restore(planId: string) {
    if (!canRestoreName || busy || localBusy || !mutable) return;
    setLocalBusy(true); setError('');
    try {
      const result = await invoke<{ operation: DesktopOperation | null }>('preview_restore_name', { input: { plan_id: planId, language } });
      onOperation(result.operation); await onRefresh();
    } catch { setError(text('未能恢复名称，请刷新状态后重试。', 'Could not restore the name. Refresh and retry.')); }
    finally { setLocalBusy(false); }
  }
  async function newRoute(source: HTMLElement) {
    if (busy || localBusy || editorBusy) return;
    if (dirty && !(await requestEditorReplacement('routing'))) return;
    returnEditor.current = editor;
    trigger.current = source;
    setDirty(false);
    setPendingPersistence(null);
    setPersistedNotice('');
    setEditor({ key: randomId(), editingMemory: {} });
    setShowList(false);
  }
  const associationCurrent = associations && associations.planId === associationPlanId && associations.revision === refreshVersion ? associations : null;
  const usedBy = editor?.plan ? (associationCurrent?.agents ?? []).flatMap(agent => {
    const model = agent.current_selection;
    const isDefault = model?.mode === 'codex_default'
      && model.default_selection.kind === 'plan'
      && model.default_selection.plan_id === editor.plan!.agent_plan_id;
    const isAllowed = agentModelPlanIds(model).includes(editor.plan!.agent_plan_id);
    return isDefault || isAllowed ? [{ id: agent.agent_id, name: agentDisplayName(agent.agent_id, language), brand: agentBrand(agent.agent_id), isDefault }] : [];
  }) : [];
  const usedByState = management ? 'workstation' : !associationCurrent || associationCurrent.status === 'loading' ? 'loading'
    : associationCurrent.status === 'error' ? 'unavailable' : associationCurrent.complete ? 'complete' : 'partial';
  const pageLocked = busy || localBusy || editorBusy || !mutable;
  const pageActions = creating ? <>
    <button className="btn" type="button" disabled={editorBusy} onClick={() => planEditor.current?.cancel()}>{text('取消', 'Cancel')}</button>
    <button className="btn" type="button" disabled={pageLocked} onClick={() => void planEditor.current?.saveDraft()}>{text('保存草稿', 'Save draft')}</button>
    <button className="btn btn-primary" type="button" disabled={pageLocked || !publicationReady} onClick={() => void planEditor.current?.publish()}>{editor?.initialModelRoute ? text('保存并创建', 'Save and create') : text('启用', 'Enable')}</button>
  </> : entries.length ? <>
    {editor?.plan?.head.status === 'enabled' && <button className="btn" type="button" disabled={!management && pageLocked} onClick={() => { setMappingChoice({ agentId: '', presets: [] }); setMappingPlan(editor.plan!); }}>{text('映射 Agent', 'Map an Agent')}</button>}
    <button className="btn btn-primary" disabled={busy || localBusy || !mutable} onClick={event => void newRoute(event.currentTarget)}><UiIcon name="plus" />{text('新建智能路由', 'New smart routing')}</button>
  </> : undefined;
  const closeEditor = () => {
    const next = creating ? returnEditor.current : null;
    returnEditor.current = null;
    setEditor(next);
    setDirty(false);
    setEditorBusy(false);
    setPendingPersistence(null);
    setPersistedNotice('');
    requestAnimationFrame(() => trigger.current?.isConnected && trigger.current.focus());
  };
  const editorView = editor ? <div className="detail-fieldset">
    {editor.staleDraft && <div className="callout warn" role="status"><UiIcon name="warning" /><div><strong>{text('这是基于旧版本的草稿', 'This draft is based on an older version')}</strong><p>{text('当前生效路由已单独显示在列表中。保留此草稿供查看；如需继续，请先读取当前配置再重新编辑。', 'The active route is listed separately. This draft is retained for inspection; reload the current route before editing further.')}</p></div></div>}
    <PlanEditor ref={planEditor} onOpenModel={management ? onOpenModel : undefined} focusAlias={editor.focusAlias} mutable={mutable && !busy && !localBusy} key={`${editor.key}:${editor.draft?.revision ?? editor.plan?.head.head_revision ?? 'new'}`} creating={creating} plan={editor.plan} draft={editor.draft} initialBindingId={editor.initialBindingId} initialModelRoute={editor.initialModelRoute} initialView={editor.initialView} initialDivisionBranch={editor.initialDivisionBranch} allowLocalWorkers={workstationAgentsAvailable} initialContent={editor.initialContent} saveInitialDraft={editor.saveInitialDraft} onCreateDraft={async initialContent => {
      if (busy || localBusy || editorBusy || !mutable) return false;
      if (dirty && !(await requestEditorReplacement('routing'))) return false;
      returnEditor.current = editor; setPendingPersistence(null); setPersistedNotice(''); setDirty(false); setShowList(false);
      setEditor({ key: randomId(), initialContent, editingMemory: {} });
      return true;
    }} editingMemory={editor.editingMemory} language={language} active={active} refreshVersion={refreshVersion} usedBy={usedBy} usedByState={usedByState} onOpenAgent={onOpenAgent} onOpenSession={onOpenSession} onOpenServices={onOpenServices} onDirty={next => { setDirty(next); if (next) setPersistedNotice(''); }} onEdit={() => setPendingPersistence(null)} onBusyChange={setEditorBusy} onPublicationReady={setPublicationReady} onOperation={onOperation} onPersisted={(next, action, identity, submitted) => { setPendingPersistence(next ? null : { action, identity, operationId: submitted?.operation_id ?? null }); if (next) { returnEditor.current = null; setEditor(current => ({ ...next, editingMemory: current?.editingMemory ?? {} })); setDirty(false); setPersistedNotice(action === 'save_draft' ? text('草稿已保存，可以继续编辑或发布。', 'Draft saved. Continue editing or publish.') : publishedNotice); } }} onDone={onRefresh} onClose={closeEditor} />
  </div> : null;
  return <ProductPage
    title={creating ? text('新建智能路由', 'New smart routing') : text('智能路由', 'Smart routing')}
    subtitle={creating ? text('启用前不会对 Agent 生效。', 'This route does not affect Agents until enabled.') : text('为 Agent 创建可复用的智能路由配置。', 'Create reusable smart routing for Agents.')}
    flush={!creating}
    className="routing-page"
    actions={pageActions}
  >
    {(notice || persistedNotice) && <div className="toast-stack" aria-live="polite"><div className="toast" role="status"><UiIcon name="check" /><span>{notice || persistedNotice}</span></div></div>}
    {error && <div role="alert" className="callout bad"><UiIcon name="warning" /><span>{error}</span></div>}
    {loading && <div className="empty-state" role="status"><div><span className="oc-spinner" /><p>{text('正在读取路由…', 'Reading routes…')}</p></div></div>}
    {!!snapshot?.catalog_error && <div className="callout warn" role="alert"><UiIcon name="warning" /><span>{text('暂时无法刷新路由，当前编辑仍会保留。', 'Unable to refresh routes. Your edits remain available.')}</span><button className="btn" type="button" onClick={() => void onRefresh()}>{text('重试', 'Retry')}</button></div>}
    {!loading && !mutable && snapshot && <div className="callout warn"><UiIcon name="warning" /><div><strong>{text('路由可以查看，暂时不能修改', 'Routes are viewable but cannot be changed')}</strong><p>{text('当前连接暂时不能提交修改。请恢复连接或刷新状态后再保存。', 'The current connection cannot submit changes. Restore the connection or refresh its status before saving.')}</p></div></div>}
    {mappingPlan && <Dialog open title={text('映射 Agent', 'Map an Agent')} closeLabel={text('关闭', 'Close')} onClose={() => setMappingPlan(null)}>
      {workstationAgentsAvailable
        ? <TrialAgentMapping plan={mappingPlan} language={language} mutable={mutable} onOperation={value => onOperation({ ...value, safe_error_code: null })} onChanged={() => void onRefresh()} onOpenAgent={onOpenAgent} onOpenSessions={onOpenSessions} />
        : <section className="trial-mapping">
          <p className="trial-mapping-note">{mappingPlan.desired.display_name}</p>
          <TrialAgentChoice inspectOnly value={mappingChoice} onChange={setMappingChoice} language={language} />
          <Disclosure className="native-details" label={text('检查映射', 'Review mapping')} language={language}>
            <p>{text('路由', 'Route')} · {mappingPlan.desired.display_name}</p>
            <p>Agent · {mappingChoice.agentId ? agentDisplayName(mappingChoice.agentId, language) : text('请选择 Agent', 'Select an Agent')}</p>
            {agentEcosystem(mappingChoice.agentId) === 'claude' && <p>{text('要修改的预设', 'Presets to change')} · {mappingChoice.presets.length ? mappingChoice.presets.join(', ') : text('请选择预设', 'Select presets')}</p>}
            <p className="field-help">{text('在 Agent 所在的工作站上核对实际配置并应用映射。', 'Review the current Agent configuration and apply the mapping on its workstation.')}</p>
            <div className="actions">
              {mappingChoice.agentId && onOpenAgent && <button className="btn btn-quiet" type="button" onClick={() => { setMappingPlan(null); onOpenAgent(mappingChoice.agentId); }}>{text('查看 Agent 配置', 'Inspect Agent settings')}</button>}
              <button className="btn btn-primary" type="button" disabled>{text('应用映射', 'Apply mapping')}</button>
            </div>
          </Disclosure>
        </section>}
    </Dialog>}
    {creating ? <div className="new-plan-workspace">{editorView}</div> : !loading && !entries.length && !editor ? <div className="empty-state routing-empty"><div><span className="empty-icon"><UiIcon name="route" /></span><h3>{text('还没有智能路由', 'No smart routing yet')}</h3><p>{text('创建一份配置，决定 Agent 怎样使用你的模型。', 'Create a plan that determines how Agents use your models.')}</p><button className="btn btn-primary" disabled={busy || localBusy || !mutable} onClick={event => void newRoute(event.currentTarget)}><UiIcon name="plus" />{text('新建智能路由', 'Create smart routing')}</button></div></div> : <div className={`split-view${showList || !editor ? ' show-list' : ''}`}>
      <aside className="master-pane"><nav className="master-list native-list" aria-label={text('路由列表', 'Routing list')}>
        {entries.map(item => {
          const mode = item.draft?.editor.mode ?? item.plan?.desired.mode;
          const active = editor?.key === item.key;
          const published = item.plan?.desired;
          const threshold = published?.mode === 'smart_saving' && published.strategy?.classifier?.kind !== 'local_rules' ? published.strategy?.judgment?.degree.simple_threshold_millis : undefined;
          return <button className={`list-row${active ? ' active' : ''}`} key={item.key} aria-current={active ? 'page' : undefined} onClick={event => void choose(item, event.currentTarget)}>
            <span className="route-avatar" data-mode={mode} aria-hidden="true">{mode === 'smart_saving' ? 'S' : mode === 'free_first' ? 'F' : 'M'}</span>
            <span className="row-main"><span className="row-title">{item.draft?.editor.display_name || item.plan?.desired.display_name || text('未命名草稿', 'Untitled draft')}{item.staleDraft ? ` · ${text('过期草稿', 'Outdated draft')}` : ''}</span><span className="row-meta">{modes[mode!]} · {item.draft?.editor.purpose ?? item.plan?.desired.purpose}</span></span>
            {item.plan && suggestionPlanIds.includes(item.plan.agent_plan_id) && <i className="status-dot warn trust-attention-dot" role="img" aria-label={text('有可选路由建议', 'Optional routing suggestion')} />}
            {threshold !== undefined && <span className="badge no-dot">{trustLevelLabel(threshold, language)}</span>}
            <UiIcon name="chevronRight" />
          </button>;
        })}
      </nav></aside>
      <section className="detail-pane"><div className="oc-model-back"><button className="btn btn-quiet" type="button" onClick={() => setShowList(true)}><UiIcon name="arrowLeft" />{text('返回路由列表', 'Back to routes')}</button></div>
        {editor ? <>{editorView}
          {editor.plan && canRestoreName && <div className="editor-section route-usage">
            {management ? <Disclosure className="native-details" language={language} label={text('恢复先前名称', 'Restore previous name')}>
              <div className="field"><span className="field-label">{text('当前名称', 'Current name')}</span><span>{editor.plan.desired.display_name}</span></div>
              <div className="field"><span className="field-label">{text('先前名称', 'Previous name')}</span><span>{restoreName.previous_name}</span></div>
              <button className="btn" type="button" disabled={!canRestoreName || busy || localBusy || !mutable} onClick={() => void restore(editor.plan!.agent_plan_id)}>{text('恢复先前名称', 'Restore previous name')}</button>
            </Disclosure> : <button className="btn" type="button" disabled={!canRestoreName || busy || localBusy || !mutable} onClick={() => void restore(editor.plan!.agent_plan_id)}>{text('恢复先前名称', 'Restore previous name')}</button>}
          </div>}
        </> : <div className="empty-state"><div><h3>{text('选择一份智能路由', 'Select a route')}</h3><p>{text('从列表继续编辑，或创建新路由。', 'Continue from the list, or create a new route.')}</p></div></div>}
      </section>
    </div>}
  </ProductPage>;
}
