import { KeyBudgetEditor } from '../key-budgets/KeyBudgetEditor';
import { budgetDraft, type KeyBudgetEdit, type KeyBudgetResult, type BudgetView } from '../key-budgets/types';
import { CreateModelRoute } from './CreateModelRoute';
import type { ModelRouteRequest } from './model-route';
import { NativeSourceNetworkEditor } from '../model-connections/NativeSourceNetworkEditor';
import { ConnectionCheckDetails, type ConnectionCheckEvidence } from '../model-connections/form-support';
import { safeConnectionErrorCode } from '../model-connections/copy';
import { networkFailureText, networkRepairable, type NativeNetworkFailure } from '../model-connections/native-network';
import { ModelDefaultsEditor } from '../model-feed/ModelDefaultsEditor';
import { ModelOriginDetails } from '../model-feed/ModelOriginDetails';
import { ModelFeedPanel } from '../model-feed/ModelFeedPanel';
import { SecretTransportWarning } from '../../host/ConsoleUi';
import { ProviderIcon } from '../../ui/ProviderIcon';
import { connectionName } from '../../ui/provider-identity';
import React, { useEffect, useMemo, useRef, useState } from 'react';
import { invoke } from '../../host/index.ts';
import type { Plan } from '../../plan-editor';
import { activePlanSelections } from './route-mapping';
import { UpstreamTest } from './UpstreamTest';
import { Dialog, Disclosure, UiIcon } from '../../ui';
import { confirmDiscard, useDiscardGuard } from '../../ui/discard-guard';
import type { PriceDisplay } from '../model-reference/types';
import { canEditSavedDeclarations, clientOperationId } from '../model-connections/state';
import { addDraftKey, buildCredentialEdits, buildKeyBudgetEdits, validateDraftBudgets, clearSecrets, createDraft, maskEnteredKey, moveDraftKey, type ModelDraft } from './model-draft';
import { subscriptionAttentionCopy } from './subscription-copy';
import { managementIssueText, managementStatus, savedIssue } from './management-status';
import { ConnectionLifecycleDialog } from './ConnectionLifecycleDialog';
import type {
  ManagedModel,
  ManagedSource,
  ManagementChange,
  ManagementSnapshot,
  ProtectedKeyInput,
  PreparedKeyInput,
  KeyMasks,
  SavePreview,
} from './types';

type Props = {
  renderSubscriptionApi?(source: ManagedSource): React.ReactNode;
  language: 'zh' | 'en';
  snapshot: ManagementSnapshot;
  workstationModelTools?: boolean;
  onlineTest?: boolean;
  initialSourceId?: string | null;
  initialModelRef?: string;
  busy?: boolean;
  onRefresh(): Promise<void>;
  onPrepareKeyInput(sourceId: string, input: ProtectedKeyInput): Promise<PreparedKeyInput>;
  onReadKeyMasks?(source: ManagedSource): Promise<KeyMasks>;
  onPreview(change: ManagementChange, budgetEdits?: KeyBudgetEdit[]): Promise<SavePreview>;
  onApply(preview: SavePreview): Promise<'saved' | 'uncertain'>;
  onDiscardProtectedInputs(): void;
  onCredentialsSaved?(): void;
  plans?: Plan[];
  onOpenPlan?(planId: string): void;
  onCreatePlan?(request: ModelRouteRequest): void;
  onEditPrice?(source: ManagedSource, model: ManagedModel): void;
  priceRefresh?: ReadonlyMap<string, number>;
  onReauthorize?(sourceId: string): void;
  onManageSubscriptionLogin?(): void;
  supportsSavedDirect?(source: ManagedSource): boolean;
  onRecheck?(source: ManagedSource, checkId: string, editRevision: number, continueCheck: (stage?: 'saving') => boolean, onEvidence: (evidence: ConnectionCheckEvidence) => void): Promise<'saved' | 'unverified' | 'uncertain'>;
  onCancelRecheck?(checkId: string): Promise<void>;
  onReconnect?(source: ManagedSource, edit?: { bindingId: string; pricing: boolean }): void;
  onAppend?(source: ManagedSource): void;
  onSourceStateSaved?(enabled: boolean): void;
  mutable: boolean;
};

type Filter = 'all' | 'subscription' | 'api' | 'free';

function sourceAccess(source: ManagedSource): Exclude<Filter, 'all' | 'free'> | 'unknown' {
  if (source.connection_identity?.access_kind === 'subscription') return 'subscription';
  if (source.connection_identity?.access_kind === 'api') return 'api';
  return 'unknown';
}

function modelMatchesFilter(source: ManagedSource, model: ManagedModel | undefined, filter: Filter) {
  if (filter === 'all') return true;
  if (filter === 'free') return model?.presentation?.billing_class === 'free';
  return sourceAccess(source) === filter;
}

function modelAvailability(source: ManagedSource, model: ManagedModel | undefined): NonNullable<ManagedModel['presentation']>['availability'] {
  if (!model) {
    if (source.state === 'disabled') return 'disabled';
    if (source.state === 'needs_credential' || source.state === 'needs_authorization') return 'needs_credentials';
    if (source.models.some(member => member.presentation?.availability === 'available')) return 'available';
    if (source.models.length && source.models.every(member => member.presentation?.availability === 'unavailable')) return 'unavailable';
  }
  if (model?.presentation?.availability) return model.presentation.availability;
  // Source health is not a per-binding readiness proof. Older or partial
  // snapshots keep their saved rows visible, but fail closed until the model
  // presentation is available.
  return 'unknown' as const;
}

function safeErrorCode(error: unknown): string {
  const pending: unknown[] = [error];
  const visited = new Set<object>();
  while (pending.length && visited.size < 8) {
    const current = pending.shift();
    if (!current || typeof current !== 'object' || visited.has(current)) continue;
    visited.add(current);
    const value = current as Record<string, unknown>;
    if (typeof value.code === 'string' && /^[A-Za-z0-9_.\/-]{1,80}$/.test(value.code)) return value.code;
    pending.push(value.error, value.envelope, value.failure);
  }
  if (error instanceof Error && error.message === 'KEY_BUDGET_INVALID') return error.message;
  return 'COMPUTE_MANAGEMENT_SAVE_FAILED';
}

function savedDirectRecheckMessage(code: string, zh: boolean) {
  if (/CONFLICT|STALE|SOURCE_CHANGED|SOURCE_MISMATCH/.test(code)) return zh
    ? '接入配置已变化，请刷新后重新检查。' : 'The connection configuration changed. Refresh before checking again.';
  if (/AUTHENTICATION_REJECTED|KEY_REQUIRED|CREDENTIAL|RECHECK_CONTEXT_UNAVAILABLE|ACTION_REQUIRED/.test(code)) return zh
    ? '无法使用已保存的凭据完成检查。请在「编辑接入」中更新 Key 后重试。' : 'The saved credential could not complete the check. Update the key in Edit connection and retry.';
  if (code.includes('DIRECT_REQUIRED')) return zh
    ? '仅支持重新检查使用直连的已保存 API 接入。' : 'Recheck is available for saved API connections using Direct networking.';
  if (code.includes('MODEL_DIRECTORY') || code === 'SAVED_MODEL_SELECTION_CHANGED') return zh
    ? '模型目录未返回所需结果。请检查服务地址、权限和已接入的模型后重试。' : 'The model directory did not return the expected results. Check the endpoint, access and connected models, then retry.';
  if (code.includes('TRANSPORT_FAILED')) return zh
    ? '集群无法连接模型服务。请检查服务地址和集群网络后重试。' : 'The cluster could not reach the model service. Check the endpoint and cluster network, then retry.';
  return zh ? '接入检查或保存失败。请确认管理服务与模型服务的状态后重试。' : 'The check or save failed. Verify the management and model services before trying again.';
}

export function Models(props: Props) {
  const zh = props.language === 'zh';
  const text = (cn: string, en: string) => zh ? cn : en;
  const workstationModelTools = props.workstationModelTools !== false;
  const [query, setQuery] = useState('');
  const [filter, setFilter] = useState<Filter>('all');
  const [view, setView] = useState<'models' | 'connections'>('models');
  const [lifecycle, setLifecycle] = useState<{ source: ManagedSource; model?: ManagedModel; action: 'rename' | 'remove' | 'delete' } | null>(null);
  const [selectedSourceId, setSelectedSourceId] = useState<string | null>(props.initialSourceId ?? props.snapshot.sources[0]?.source_id ?? null);
  const appliedInitialSource = useRef<string | null>(null);
  const [selectedModelId, setSelectedModelId] = useState<string | null>(props.initialModelRef ?? null);
  const [detailOpen, setDetailOpen] = useState(false);
  const [networkDirty, setNetworkDirty] = useState(false);
  const [networkReveal, setNetworkReveal] = useState(0);
  const [networkFailure, setNetworkFailure] = useState<{ sourceId: string; failure: NativeNetworkFailure } | null>(null);
  const [draft, setDraft] = useState<ModelDraft | null>(null);
  const submittingRef = useRef(false);
  const [submitting, setSubmitting] = useState(false);
  const [errorCode, setErrorCode] = useState('');
  const [credentialEditing, setCredentialEditing] = useState(false);
  const [rechecking, setRechecking] = useState<{ sourceId: string; checkId: string; saving: boolean } | null>(null);
  const [recheckError, setRecheckError] = useState<{ sourceId: string; message: string } | null>(null);
  const [recheckNotice, setRecheckNotice] = useState<{ sourceId: string; message: string } | null>(null);
  const [checkEvidence, setCheckEvidence] = useState<{ sourceId: string; revision: number; evidence: ConnectionCheckEvidence } | null>(null);
  const [stateChangeError, setStateChangeError] = useState('');
  const activeRow = useRef<HTMLButtonElement | null>(null);
  const activeRecheck = useRef<string | null>(null);
  const recheckRevision = useRef(0);

  const needle = query.trim().toLocaleLowerCase();
  const entries = useMemo(() => props.snapshot.sources.flatMap<{ source: ManagedSource; model: ManagedModel | undefined }>(source => {
    const models = view === 'connections' ? [undefined] : source.models.length ? source.models : [undefined];
    return models
      .filter(model => view === 'connections' && filter === 'free' ? source.models.some(member => modelMatchesFilter(source, member, filter)) : modelMatchesFilter(source, model, filter))
      .filter(model => !needle || `${model?.display_name ?? source.models.map(member => member.display_name).join(' ')} ${source.display_name} ${source.connection_identity?.product_label ?? ''}`.toLocaleLowerCase().includes(needle))
      .map(model => ({ source, model }));
  }), [filter, needle, props.snapshot.sources, view]);

  const selectedEntry = entries.find(item => item.source.source_id === selectedSourceId
    && (view === 'connections' || !selectedModelId || item.model?.model_ref === selectedModelId));
  const missingTarget = selectedModelId && selectedModelId === props.initialModelRef && selectedSourceId === props.initialSourceId
    && !props.snapshot.sources.some(item => item.source_id === selectedSourceId && item.models.some(m => m.model_ref === selectedModelId));
  const activeEntry = missingTarget ? undefined : selectedEntry ?? entries[0];
  const source = activeEntry?.source;
  const model = activeEntry?.model;
  const access = source ? sourceAccess(source) : 'unknown';
  const duplicateName = (item: ManagedSource) => props.snapshot.sources.filter(other => other.display_name === item.display_name).length > 1;
  const nameLabel = (item: ManagedSource) => duplicateName(item) ? `${item.display_name} · ${item.source_id.slice(-8)}` : item.display_name;
  const sourceLabel = source ? `${connectionLabel(source, props.language)}${duplicateName(source) ? ` · ${source.source_id.slice(-8)}` : ''}` : '';
  const subscriptionMode = props.snapshot.subscription_modes?.find(item => item.source_id === source?.source_id && item.source_revision === source?.revision)?.mode;
  const connectorManaged = source?.provenance === 'connector_owned';
  const canReviewSource = props.mutable || !workstationModelTools;
  const canChangeSavedSource = props.mutable && workstationModelTools;
  const savedDirect = Boolean(!workstationModelTools && source && props.supportsSavedDirect?.(source));
  const credentialSource = source && !connectorManaged && access !== 'subscription' && source.authentication.kind !== 'none' ? source : null;
  const canManageCredentials = Boolean(props.mutable && credentialSource
    && (workstationModelTools
      ? credentialSource.actions.some(action => action === 'edit' || action === 'add_key' || action === 'enable' || action === 'disable')
      : credentialSource.keys.length && (credentialSource.state === 'ready' || credentialSource.state === 'disabled')));
  const canSaveAllowances = Boolean(draft?.keys.some(key => key.budget) && !draft?.keys.some(key => key.budget?.enabled && key.budget.mode !== 'shared' && !key.budget.existing && key.budget.initial.trim()));
  const canReauthorize = Boolean(props.mutable && source?.actions.includes('reauthorize') && props.onReauthorize);
  const usedPlans = useMemo(() => !model ? [] : (props.plans ?? []).filter(plan => {
    if (plan.head.status === 'deleted') return false;
    const selections = activePlanSelections(plan);
    return selections.some(selection => selection.binding_id === model.binding_id);
  }), [model, props.plans]);

  const pristineDraft = source ? createDraft(source) : null;
  const dirty = networkDirty || Boolean(draft && pristineDraft && JSON.stringify(draft) !== JSON.stringify(pristineDraft));
  useDiscardGuard('models', dirty, props.language, confirmCredentialReplacement);

  useEffect(() => {
    if (networkDirty) return;
    if (!props.initialSourceId) { appliedInitialSource.current = null; return; }
    if (appliedInitialSource.current === props.initialSourceId) return;
    if (!props.initialSourceId || !props.snapshot.sources.some(item => item.source_id === props.initialSourceId)) return;
    appliedInitialSource.current = props.initialSourceId;
    setFilter('all');
    setQuery('');
    setSelectedModelId(props.initialModelRef ?? null);
    setSelectedSourceId(props.initialSourceId);
    setNetworkReveal(0);
    setDetailOpen(true);
  }, [props.initialSourceId, props.initialModelRef, props.snapshot.sources, networkDirty]);

  useEffect(() => {
    function onKeyDown(event: KeyboardEvent) {
      if (event.defaultPrevented || event.key !== 'Escape' || draft || networkDirty || !detailOpen || !window.matchMedia('(max-width: 800px)').matches) return;
      event.preventDefault();
      returnToList();
    }
    window.addEventListener('keydown', onKeyDown);
    return () => window.removeEventListener('keydown', onKeyDown);
  }, [detailOpen, draft, networkDirty]);

  useEffect(() => {
    if (!recheckNotice) return;
    const timer = window.setTimeout(() => setRecheckNotice(null), 4500);
    return () => window.clearTimeout(timer);
  }, [recheckNotice]);

  useEffect(() => () => {
    const checkId = activeRecheck.current;
    activeRecheck.current = null;
    if (checkId) void props.onCancelRecheck?.(checkId).catch(() => undefined);
  }, []);

  function returnToList() {
    if (networkDirty) return;
    setDetailOpen(false);
    requestAnimationFrame(() => activeRow.current?.focus({ preventScroll: true }));
  }

  function discardCredentials() {
    if (draft) setDraft(clearSecrets(draft));
    setDraft(null);
    setErrorCode('');
    setCredentialEditing(false);
    props.onDiscardProtectedInputs();
  }

  async function confirmCredentialReplacement() {
    if (networkDirty) return false;
    if (dirty && !(await confirmDiscard(props.language))) return false;
    discardCredentials();
    return true;
  }

  function cancelCredentials() {
    if (submittingRef.current) return;
    void confirmCredentialReplacement();
  }

  async function saveCredentials() {
    if (!props.mutable || !source || !draft || submittingRef.current || networkDirty || (!workstationModelTools && (!canManageCredentials || !canSaveAllowances))) return;
    if (credentialEditing) {
      setErrorCode('CREDENTIAL_INPUT_PENDING');
      return;
    }
    submittingRef.current = true;
    setSubmitting(true);
    setErrorCode('');
    try {
      validateDraftBudgets(draft);
      const edits = workstationModelTools ? await buildCredentialEdits(source, draft, props.onPrepareKeyInput) : [];
      const change: ManagementChange = {
        schema: 'hiroute.compute-management-change/v2',
        subject: { kind: 'saved_source', source_id: source.source_id },
        expected_revisions: props.snapshot.revisions,
        selected_model_refs: draft.selectedModels,
        intent: draft.enabled ? 'save_ready' : 'save_disabled',
        key_edits: edits,
      };
      const preview = await props.onPreview(change, buildKeyBudgetEdits(draft, edits));
      const outcome = await props.onApply(preview);
      setDraft(clearSecrets(draft));
      setDraft(null);
      setCredentialEditing(false);
      props.onDiscardProtectedInputs();
      await props.onRefresh();
      if (outcome !== 'uncertain') props.onCredentialsSaved?.();
    } catch (cause) {
      props.onDiscardProtectedInputs();
      setErrorCode(safeErrorCode(cause));
    } finally {
      submittingRef.current = false;
      setSubmitting(false);
    }
  }

  function selectEntry(nextSource: ManagedSource, nextModel: ManagedModel | undefined) {
    if (networkDirty) return;
    setNetworkReveal(0);
    setStateChangeError('');
    setSelectedSourceId(nextSource.source_id);
    setSelectedModelId(nextModel?.model_ref ?? null);
    setDetailOpen(true);
  }

  async function recheckSource() {
    if (!canRecheck || !source || !props.onRecheck || activeRecheck.current || submittingRef.current) return;
    const checkId = clientOperationId('saved-model-check');
    const editRevision = ++recheckRevision.current;
    activeRecheck.current = checkId;
    setRechecking({ sourceId: source.source_id, checkId, saving: false });
    setRecheckError(null);
    setRecheckNotice(null);
    setNetworkFailure(null);
    setCheckEvidence(null);
    try {
      const outcome = await props.onRecheck(source, checkId, editRevision, stage => {
        if (activeRecheck.current !== checkId) return false;
        if (stage === 'saving') setRechecking({ sourceId: source.source_id, checkId, saving: true });
        return true;
      }, evidence => {
        if (activeRecheck.current === checkId) setCheckEvidence({ sourceId: source.source_id, revision: source.revision, evidence });
      });
      if (activeRecheck.current !== checkId) return;
      if (outcome === 'unverified') setRecheckNotice({ sourceId: source.source_id, message: text('已保存检查结果。上游连接或凭据仍待验证。', 'Check result saved. Upstream connectivity or credentials remain unverified.') });
      else if (outcome === 'saved') setRecheckNotice({ sourceId: source.source_id, message: text('接入检查已更新。', 'Connection check updated.') });
      else if (!workstationModelTools) setRecheckNotice({ sourceId: source.source_id, message: text('保存结果待确认，请查看原操作的状态。', 'Save result is pending confirmation. Check the status of the original operation.') });
    } catch (cause) {
      if (activeRecheck.current !== checkId) return;
      const failure = (cause as { networkFailure?: NativeNetworkFailure } | null)?.networkFailure;
      if (failure) { setNetworkFailure({ sourceId: source.source_id, failure }); setRecheckError({ sourceId: source.source_id, message: networkFailureText(failure, zh, !workstationModelTools) }); return; }
      const code = safeErrorCode(cause).toLocaleUpperCase();
      if (!workstationModelTools) {
        const detail = safeConnectionErrorCode(cause).toUpperCase();
        setRecheckError({ sourceId: source.source_id, message: savedDirectRecheckMessage(detail, zh) });
        if (/CONFLICT|STALE|SOURCE_CHANGED|SOURCE_MISMATCH/.test(detail)) void props.onRefresh();
        return;
      }
      setRecheckError({ sourceId: source.source_id, message: code.includes('RECHECK_CONTEXT_UNAVAILABLE')
        ? source.authentication.kind === 'none'
          ? text('缺少可重检的接入信息。请使用“重新接入”创建新来源。', 'The saved connection cannot be rechecked. Use Reconnect to create a new source.')
          : text('无法安全复用原凭据检查。请通过“管理凭据”重新保存。', 'The saved credential cannot be safely reused. Save it again through Manage credentials.')
        : code.includes('AUTH') || code.includes('CREDENTIAL') || code.includes('ACTION_REQUIRED')
          ? text('当前凭据无法完成检查。请通过“管理凭据”更新后重试。', 'The saved credential could not complete the check. Update it through Manage credentials and try again.')
          : code.includes('CONFLICT') || code.includes('SOURCE_MISMATCH')
            ? text('接入状态已经变化。请刷新后再试。', 'The connection changed. Refresh and try again.')
            : text('暂时无法检查这个接入。请确认本机服务和网络后重试。', 'This connection could not be checked. Confirm the local service and network, then try again.') });
    } finally {
      if (activeRecheck.current === checkId) {
        activeRecheck.current = null;
        setRechecking(null);
      }
    }
  }

  async function changeSourceState(enabled: boolean) {
    if (!canChangeSavedSource || !source || source.provenance === 'connector_owned' || submittingRef.current || networkDirty) return;
    if (!source.actions.includes(enabled ? 'enable' : 'disable')) return;
    submittingRef.current = true;
    setSubmitting(true);
    setStateChangeError('');
    try {
      const change: ManagementChange = {
        schema: 'hiroute.compute-management-change/v2',
        subject: { kind: 'saved_source', source_id: source.source_id },
        expected_revisions: props.snapshot.revisions,
        selected_model_refs: source.models.map(model => model.model_ref),
        intent: enabled ? 'save_ready' : 'save_disabled',
        key_edits: [],
      };
      const preview = await props.onPreview(change);
      const outcome = await props.onApply(preview);
      await props.onRefresh();
      if (outcome !== 'uncertain') props.onSourceStateSaved?.(enabled);
    } catch (cause) {
      setStateChangeError(safeErrorCode(cause));
    } finally {
      submittingRef.current = false;
      setSubmitting(false);
    }
  }

  function cancelRecheck() {
    const checkId = activeRecheck.current;
    if (!checkId || !rechecking || rechecking.saving) return;
    activeRecheck.current = null;
    setRechecking(null);
    setRecheckError(null);
    setRecheckNotice({ sourceId: rechecking.sourceId, message: text('已取消检查。', 'Check cancelled.') });
    void props.onCancelRecheck?.(checkId).catch(() => undefined);
  }

  const clusterStatus = !workstationModelTools && source ? managementStatus(source, model) : undefined;
  const status = clusterStatus?.value ?? (source ? modelAvailability(source, model) : 'unknown');
  const clusterIssue = clusterStatus ? managementIssueText(clusterStatus, zh) : null;
  const connectionIssue = clusterStatus && model && source ? savedIssue(source) : undefined;
  const extraIssue = connectionIssue && connectionIssue.reason !== clusterStatus?.reason ? managementIssueText(connectionIssue, zh) : null;
  const billing = model?.presentation?.billing_class ?? 'unknown';
  const priceContexts = model?.presentation?.price_contexts ?? [];
  const canEditPrice = access === 'api'
    && canReviewSource
    && !['free', 'subscription'].includes(billing)
    && priceContexts.length > 0
    && Boolean(props.onEditPrice);
  const canRecheck = Boolean((workstationModelTools || savedDirect) && props.mutable && !networkDirty && !draft && !submitting && !rechecking && source?.actions.includes('recheck') && access !== 'subscription' && props.onRecheck);
  const sourceRechecking = Boolean(source && rechecking?.sourceId === source.source_id);
  const otherSourceRechecking = Boolean(rechecking && !sourceRechecking);
  const sourceRecheckError = recheckError?.sourceId === source?.source_id ? recheckError?.message : null;
  const sourceRecheckNotice = recheckNotice?.sourceId === source?.source_id ? recheckNotice?.message : null;
  const sourceNetworkFailure = networkFailure?.sourceId === source?.source_id ? networkFailure?.failure : null;
  const reason = clusterStatus ? clusterStatus.reason : model?.presentation?.reason_code;
  const connectionNote = access === 'subscription'
    ? subscriptionMode === 'cpa_managed'
      ? text('独立登录 · 由 HiRoute 自动刷新登录凭据，不依赖原生客户端。', 'Independent sign-in · HiRoute automatically refreshes credentials without the native client.')
      : subscriptionMode === 'native_borrowed'
        ? text('复用本机登录 · 仅同步当前访问凭据，凭据刷新依赖原生客户端。', 'Local sign-in reuse · Syncs current access; credential refresh depends on the native client.')
        : workstationModelTools ? text('使用订阅连接，无需重复填写 API Key。', 'Uses a subscription; no additional API key is needed.') : null
    : connectorManaged
      ? text('凭据由本机连接器管理，无需在 HiRoute 中填写 API Key。', 'Credentials are managed by the local connector; no API key is entered in HiRoute.')
      : source?.authentication.kind === 'none'
        ? text('此接入不需要用户提供 API Key。', 'No user-provided API key is required.')
        : workstationModelTools ? sourceLabel : null;
  const sourceCheck = checkEvidence?.sourceId === source?.source_id ? checkEvidence : null;
  const providerName = source && connectionName(source.connection_identity?.connection_option_id, props.language, source.connection_identity?.product_label ?? '');
  const disabledKeyCount = !workstationModelTools && source ? source.keys.filter(key => !key.enabled).length : 0;
  const subscriptionAttention = access === 'subscription'
    ? subscriptionAttentionCopy(reason, props.language, subscriptionMode)
    : null;

  return <section className="models-feature" aria-label={workstationModelTools ? text('我的模型', 'My models') : text('工作区模型', 'Workspace models')}>
    {workstationModelTools && <ModelFeedPanel language={props.language} mutable={props.mutable} onChanged={() => { void props.onRefresh(); }} />}
    <div className={`split-view oc-models${detailOpen ? ' oc-model-detail-open' : ''}`}>
      <aside className="master-pane" aria-label={text('模型列表', 'Model list')}>
        <div className="master-toolbar">
          <label className="search-box">
            <span className="sr-only">{text('搜索模型或来源', 'Search models or sources')}</span>
            <UiIcon name="search" />
            <input className="input" value={query} disabled={networkDirty} onChange={event => { setQuery(event.target.value); setDetailOpen(false); }} placeholder={text('搜索模型或来源', 'Search models or sources')} />
          </label>
          <div className="source-tabs" aria-label={text('来源筛选', 'Source filter')}>
            {([
              ['all', text('全部', 'All')],
              ['subscription', text('订阅', 'Subscriptions')],
              ['api', 'API'],
              ['free', text('免费', 'Free')],
            ] as const).map(([value, label]) => <button className={`source-tab${filter === value ? ' active' : ''}`} key={value} type="button" disabled={networkDirty} aria-pressed={filter === value} onClick={() => { setFilter(value); setDetailOpen(false); }}>{label}</button>)}
          </div>
          <div className="segmented model-view-switch" role="group" aria-label={text('查看方式', 'View')}>
            <button className={`segment${view === 'models' ? ' active' : ''}`} type="button" disabled={networkDirty} aria-pressed={view === 'models'} onClick={() => setView('models')}>{text('按模型', 'Models')}</button>
            <button className={`segment${view === 'connections' ? ' active' : ''}`} type="button" disabled={networkDirty} aria-pressed={view === 'connections'} onClick={() => setView('connections')}>{text('按接入', 'Connections')}</button>
          </div>
        </div>
        <nav className="master-list native-list" aria-label={text('模型', 'Models')}>
          {entries.map(item => {
            const active = source?.source_id === item.source.source_id && model?.model_ref === item.model?.model_ref;
            const itemClusterStatus = workstationModelTools ? undefined : managementStatus(item.source, item.model);
            const product = view === 'connections' ? connectionName(item.source.connection_identity?.connection_option_id, props.language, item.source.connection_identity?.product_label ?? '') : '';
            const showProduct = workstationModelTools || (product && product !== item.source.display_name);
            const showMeta = workstationModelTools || view === 'connections';
            const meta = view === 'connections'
              ? `${showProduct ? product + ' · ' : ''}${item.source.models.length} ${text('个模型', 'models')}`
              : `${connectionLabel(item.source, props.language)}${duplicateName(item.source) ? ` · ${item.source.source_id.slice(-8)}` : ''}`;
            const itemStatus = itemClusterStatus?.value ?? modelAvailability(item.source, item.model);
            return <button ref={active ? activeRow : undefined} className={`list-row${active ? ' active' : ''}`} key={item.model?.binding_id ?? item.source.source_id} disabled={networkDirty} aria-current={active ? 'page' : undefined} aria-description={showMeta ? undefined : meta} onClick={() => selectEntry(item.source, item.model)}>
              <ProviderIcon optionId={item.source.display_template_id ?? item.source.connection_identity?.connection_option_id} language={props.language} />
              <span className="row-main">
                <span className="row-title">{item.model?.display_name || nameLabel(item.source)}</span>
                {showMeta && <span className="row-meta">{meta}</span>}
              </span>
              <StatusBadge value={itemStatus} reason={itemClusterStatus ? itemClusterStatus.reason : item.model?.presentation?.reason_code} subscription={sourceAccess(item.source) === 'subscription'} cluster={Boolean(itemClusterStatus)} compact language={props.language} />
            </button>;
          })}
          {!entries.length && <div className="empty-state"><div><div className="empty-icon"><UiIcon name="search" /></div><h3>{text('没有匹配的模型', 'No matching models')}</h3><p>{text('试试其他关键词，或清除筛选。', 'Try another keyword or clear filters.')}</p><button className="btn" type="button" onClick={() => { setQuery(''); setFilter('all'); }}>{text('清除筛选', 'Clear filters')}</button></div></div>}
        </nav>
      </aside>

      <section className="detail-pane">
        <div className="oc-model-back"><button className="btn btn-quiet" type="button" disabled={networkDirty} onClick={returnToList}><UiIcon name="arrowLeft" />{text('返回模型列表', 'Back to models')}</button></div>
        {source ? <div className="detail-inner">
          <div className="detail-hero">
            <div className="detail-identity"><ProviderIcon optionId={source.display_template_id ?? source.connection_identity?.connection_option_id} language={props.language} /><div><h2>{model?.display_name ?? (workstationModelTools ? source.display_name : nameLabel(source))}</h2>{workstationModelTools && <p>{sourceLabel}</p>}</div></div>
            <div className="actions">
              <StatusBadge value={status} reason={reason} subscription={access === 'subscription'} cluster={Boolean(clusterStatus)} language={props.language} />
              {props.onlineTest && model && savedDirect && <UpstreamTest
                key={JSON.stringify([source.source_id, source.revision, model.binding_id, model.revision])}
                source={source} model={model} t={text} disabled={!props.mutable || source.state !== 'ready'
                  || networkDirty || submitting || Boolean(rechecking || draft || props.busy)} />}
              {!workstationModelTools && model && access !== 'subscription' && !connectorManaged && props.onReconnect &&
                <button className="btn" type="button"
                  disabled={submitting || networkDirty || Boolean(rechecking)}
                  onClick={() => props.onReconnect?.(source, { bindingId: model.binding_id, pricing: canEditPrice && props.mutable })}>
                  {props.mutable && (canEditPrice || (savedDirect && (source.provenance === 'registered' || canEditSavedDeclarations(source)))) ? text('编辑模型', 'Edit model') : text('查看模型设置', 'Review model settings')}
                </button>}
            </div>
          </div>

          {model && props.onCreatePlan && <CreateModelRoute key={model.binding_id} model={model} snapshot={props.snapshot} plans={props.plans ?? []} language={props.language} review={!workstationModelTools && !submitting && !networkDirty} disabled={!props.mutable || submitting || networkDirty || status !== 'available'} onCreate={props.onCreatePlan} onOpenPlan={props.onOpenPlan} />}

          {props.renderSubscriptionApi?.(source)}

          {model?.catalog_configuration_id && <ModelOriginDetails modelId={model.catalog_configuration_id} language={props.language} workstationModelTools={workstationModelTools} />}

          {model && <ModelDefaultsEditor source={source} bindingId={model.binding_id} language={props.language} workstationModelTools={workstationModelTools} mutable={props.mutable && !networkDirty} onApply={props.onApply} onSaved={props.onRefresh} />}

          {workstationModelTools && status === 'available' && <p className="field-help">{text('接入就绪仅表示本地路由条件满足，不代表上游推理或工具调用已验证。', 'Connection ready means local routing conditions are met; upstream inference and tool calls are not verified by this status.')}</p>}

          {!props.mutable && (workstationModelTools
            ? <div className="callout warn"><UiIcon name="warning" /><div><strong>{text('模型可以查看，暂时不能修改', 'Models are viewable but cannot be changed')}</strong><p>{text('本机服务尚未就绪，连接恢复后即可修改接入。', 'The local service is not ready. Reconnect before saving.')}</p></div></div>
            : <p className="field-help">{text('修改接入需要可写的管理服务连接。', 'Editing connections requires a writable connection to the management service.')}</p>)}
          {workstationModelTools && props.snapshot.runtime_state === 'partial' && <div className="callout warn" role="status"><UiIcon name="warning" /><div><strong>{text('部分状态暂无法确认', 'Some status is temporarily unavailable')}</strong><p>{text('已保存的模型仍会显示；未知状态不会按可用处理。', 'Saved models remain visible; unknown status is not treated as available.')}</p></div></div>}
          {clusterIssue && <div className="callout warn"><UiIcon name="warning" /><span>{clusterIssue}</span></div>}
          {workstationModelTools && status !== 'available' && <div className="callout warn"><UiIcon name="warning" /><div><strong>{subscriptionAttention?.title ?? (status === 'needs_credentials' ? text('添加 API Key 后即可使用', 'Add an API key to use this model') : text('这个接入需要处理', 'This connection needs attention'))}</strong><p>{sourceRechecking ? text('正在使用已保存的接入信息重新检查。', 'Checking again with the saved connection details.') : subscriptionAttention?.detail ?? text('其他已连接模型不受影响。', 'Other connected models are unaffected.')}</p></div>{sourceRechecking
            ? <button className="btn" type="button" disabled={rechecking?.saving} onClick={cancelRecheck}>{rechecking?.saving ? text('正在保存…', 'Saving…') : text('取消检查', 'Cancel check')}</button>
            : canReauthorize
              ? <button className="btn" type="button" onClick={() => props.onReauthorize?.(source.source_id)}>{access === 'subscription' ? subscriptionMode === 'cpa_managed' ? text('重新独立登录', 'Sign in independently again') : text('重新检查订阅', 'Check subscription again') : text('重新检查接入', 'Check connection again')}</button>
                : status !== 'needs_credentials' && canRecheck
                ? <button className="btn" type="button" onClick={() => void recheckSource()}>{text('检查接入', 'Check connection')}</button>
                : canManageCredentials && <button className="btn" type="button" disabled={networkDirty} onClick={() => setDraft(createDraft(source))}>{text('管理 Key 与额度', 'Manage keys and allowances')}</button>}</div>}
          {otherSourceRechecking && <p className="field-help" role="status">{text('正在检查另一个接入。', 'Another connection is being checked.')}</p>}
          {sourceRecheckError && <div className="callout bad" role="alert"><UiIcon name="warning" /><span>{sourceRecheckError}</span><button className="btn" type="button" disabled={!canRecheck} onClick={() => void recheckSource()}>{text('重试', 'Retry')}</button></div>}
          {sourceRecheckNotice && <div className="toast-stack" aria-live="polite"><div className="toast" role="status">{workstationModelTools && <UiIcon name="check" />}<span>{sourceRecheckNotice}</span></div></div>}

          {!connectorManaged && networkRepairable(sourceNetworkFailure) && <button className="btn" type="button" onClick={() => setNetworkReveal(v => v + 1)}>{text('检查网络设置', 'Review network settings')}</button>}
          {networkDirty && <p className="field-help" role="status">{text('请先保存或放弃网络修改，再切换或修改接入；保存结果未确认时，请刷新原操作。', 'Save or discard the network changes before switching or editing the connection. If a save is unconfirmed, refresh its original operation.')}</p>}
          {!connectorManaged && <NativeSourceNetworkEditor key={source.source_id} sourceId={source.source_id} supported={workstationModelTools} mode={props.snapshot.source_network_modes?.[source.source_id]} models={source.models} language={props.language} mutable={props.mutable && !draft && !rechecking && !submitting} reveal={networkReveal} onDirty={setNetworkDirty} onSaved={async () => { setNetworkFailure(null); setRecheckError(null); setRecheckNotice({ sourceId: source.source_id, message: text('网络设置已更新，请重新检查接入。', 'Network settings changed. Check the connection again.') }); await props.onRefresh(); }} />}
          <section className="detail-section">
            <div className="detail-section-head"><h3>{text('接入来源', 'Connection')}</h3>{(canManageCredentials || (!workstationModelTools && credentialSource)) && <button className="btn btn-quiet" type="button" disabled={networkDirty || (!workstationModelTools && (submitting || Boolean(rechecking)))} onClick={() => setDraft(createDraft(source))}>{canManageCredentials ? text('管理 Key 与额度', 'Manage keys and allowances') : text('查看 Key 与额度', 'Review keys and allowances')}</button>}</div>
            {workstationModelTools ? <>
              <strong>{source.display_name}</strong>
              <p className="field-help">{providerName}</p>
            </> : model ? <strong>{sourceLabel}</strong> : providerName && providerName !== source.display_name && <strong>{providerName}</strong>}
            {extraIssue && <div className="callout warn"><UiIcon name="warning" /><span>{extraIssue}</span></div>}
            {disabledKeyCount > 0 && connectionIssue?.reason !== 'keys_disabled' && reason !== 'keys_disabled' && <p className="field-help">{text(`已停用 ${disabledKeyCount} 个 API Key`, `Disabled API keys: ${disabledKeyCount}`)}</p>}
            <div className="actions"><button className="btn btn-quiet" type="button" disabled={!canReviewSource || submitting || networkDirty} onClick={() => setLifecycle({ source, action: 'rename' })}>{text('重命名', 'Rename')}</button>{props.onAppend && <button className="btn" type="button" disabled={!canReviewSource || submitting || networkDirty} onClick={() => props.onAppend?.(source)}>{text('向此接入添加模型', 'Add models to this connection')}</button>}</div>
            {!workstationModelTools && (savedDirect || sourceRechecking) && <div className="actions">{sourceRechecking
              ? <button className="btn" type="button" disabled={rechecking?.saving} onClick={cancelRecheck}>{rechecking?.saving ? text('正在保存…', 'Saving…') : text('取消检查', 'Cancel check')}</button>
              : <button className="btn" type="button" disabled={!canRecheck} onClick={() => void recheckSource()}>{text('重新检查接入', 'Recheck connection')}</button>}
              {sourceRechecking && <span className="field-help" role="status">{rechecking?.saving ? text('正在保存检查结果。', 'Saving the check result.') : text('正在使用已保存的接入信息检查。', 'Checking with saved connection details.')}</span>}
            </div>}
            {!workstationModelTools && access !== 'subscription' && sourceCheck && <Disclosure key={source.source_id} language={props.language} label={text('连接检查详情', 'Connection check details')}>
              <p className="field-help">{text(`本次查看期间检查的配置版本：${sourceCheck.revision}`, `Configuration revision checked during this visit: ${sourceCheck.revision}`)}</p>
              <ConnectionCheckDetails language={props.language} check={sourceCheck.evidence} />
            </Disclosure>}
            {(workstationModelTools || source.models.length > 1) && <p className="field-help">{text(`此接入包含 ${source.models.length} 个模型。端点、Key 和启停操作作用于这份接入。`, `This connection has ${source.models.length} models. Endpoints, keys and enabled state belong to this connection.`)}</p>}
            {connectionNote && <p className="muted">{connectionNote}</p>}
            {access === 'subscription' && props.onManageSubscriptionLogin && <div className="actions"><button className="btn" type="button" disabled={!canReviewSource} onClick={props.onManageSubscriptionLogin}>{subscriptionMode === 'native_borrowed' ? text('改用独立登录', 'Use independent sign-in') : text('管理订阅登录', 'Manage subscription sign-ins')}</button></div>}
            {(source.provenance === 'user_configured' || (!workstationModelTools && source.provenance === 'registered')) && props.onReconnect && <div className="actions"><button className="btn" type="button" disabled={!canReviewSource || submitting || networkDirty || Boolean(rechecking)} onClick={() => props.onReconnect?.(source)}>{workstationModelTools ? text('编辑端点', 'Edit endpoints') : savedDirect && props.mutable ? text('编辑接入', 'Edit connection') : text('查看端点', 'Review endpoints')}</button><span className="field-help">{text('需要认证的端点共用一个 API Key。', 'Authenticated endpoints share one API key.')}</span></div>}
            {workstationModelTools && source.provenance !== 'connector_owned' && <div className="actions"><button className="btn" type="button" disabled={!canChangeSavedSource || submitting || networkDirty || !source.actions.includes(source.state === 'disabled' ? 'enable' : 'disable')} onClick={() => void changeSourceState(source.state === 'disabled')}>{submitting ? text('正在保存…', 'Saving…') : source.state === 'disabled' ? text('启用接入', 'Enable connection') : text('停用接入', 'Disable connection')}</button></div>}
            {stateChangeError && <div className="callout bad" role="alert" data-error-code={stateChangeError}><UiIcon name="warning" /><span>{text('接入状态未修改；请刷新后重试。', 'The connection state was not changed. Refresh and try again.')}</span></div>}
            {view === 'connections' && <div>{source.models.map(member => {
              const memberStatus = workstationModelTools ? undefined : managementStatus(source, member);
              return <button key={member.binding_id} className="list-row" type="button" disabled={networkDirty} onClick={() => { setView('models'); selectEntry(source, member); }}><span className="row-main">{member.display_name}</span>{memberStatus && <StatusBadge {...memberStatus} cluster compact language={props.language} />}<UiIcon name="chevronRight" /></button>;
            })}</div>}
            <button className="btn btn-quiet" type="button" disabled={!canReviewSource || submitting || networkDirty} onClick={() => setLifecycle({ source, action: 'delete' })}>{text('删除接入', 'Delete connection')}</button>
          </section>

          {model && <section className="detail-section">
            <div className="detail-section-head"><h3>{text('费用', 'Cost')}</h3>{canEditPrice && <button className="btn btn-quiet" type="button" disabled={networkDirty} onClick={() => props.onEditPrice?.(source, model)}>{props.mutable ? text('调整价格', 'Edit pricing') : text('查看价格', 'Review pricing')}</button>}</div>
            <ModelPriceSummary compact={!workstationModelTools} language={props.language} model={model} billing={billing} contexts={priceContexts}
              refreshVersion={props.priceRefresh?.get(JSON.stringify([source.source_id, model.binding_id])) ?? 0} />
          </section>}

          {model && (workstationModelTools || usedPlans.length > 0) && <section className="detail-section">
            <div className="detail-section-head"><h3>{text('用于这些路由', 'Used in these routes')}</h3></div>
            {usedPlans.length ? usedPlans.map(plan => <button className="list-row v3-linked" type="button" key={plan.agent_plan_id} onClick={() => props.onOpenPlan?.(plan.agent_plan_id)} disabled={!props.onOpenPlan || networkDirty}><UiIcon name="route" /><span className="row-main">{plan.desired.display_name}{!workstationModelTools && <small className="mapping-alias">{plan.model_alias}</small>}{plan.head.status === 'disabled' ? text('（已停用）', ' (disabled)') : ''}</span><UiIcon name="chevronRight" /></button>) : <><p className="muted">{text('还没有加入已发布的路由。', 'Not used by a published route yet.')}</p></>}
          </section>}

          {model && <section className="detail-section"><div className="detail-section-head"><h3>{text('移除模型', 'Remove model')}</h3><button className="btn btn-quiet" type="button" disabled={!canReviewSource || submitting || networkDirty} onClick={() => setLifecycle({ source, model, action: 'remove' })}>{text('移除模型', 'Remove model')}</button></div><p className="muted">{text('仅从所属接入移除这个模型。', 'Remove this model from its connection.')}</p></section>}

        </div> : <div className="empty-state"><div><div className="empty-icon"><UiIcon name="models" /></div><h3>{missingTarget ? text('原模型接入已不可用', 'The requested model is unavailable') : text('选择一个模型', 'Select a model')}</h3></div></div>}
      </section>
    </div>

    {lifecycle && <ConnectionLifecycleDialog {...lifecycle} language={props.language} snapshot={props.snapshot} mutable={canChangeSavedSource} previewSupported={workstationModelTools} planNames={Object.fromEntries((props.plans ?? []).map(plan => [plan.agent_plan_id, `${plan.desired.display_name}${plan.head.status === 'disabled' ? text('（已停用）', ' (disabled)') : ''}`]))} onPreview={props.onPreview} onApply={props.onApply} onRefresh={props.onRefresh} onOpenPlan={props.onOpenPlan} onClose={() => setLifecycle(null)} />}
    <Dialog
      open={Boolean(draft && source)}
      title={text('API Key 与额度', 'API keys and allowances')}
      description={sourceLabel}
      closeLabel={text('关闭凭据设置', 'Close credential settings')}
      closeDisabled={submitting}
      onClose={() => { if (!submitting) cancelCredentials(); }}
      footer={<><button className="btn" type="button" disabled={submitting} onClick={cancelCredentials}>{text('取消', 'Cancel')}</button><span className="mc-footer-spacer" /><button className="btn btn-primary" type="button" disabled={submitting || networkDirty || !props.mutable || !draft?.selectedModels.length || (!workstationModelTools && (!canManageCredentials || !canSaveAllowances))} onClick={() => void saveCredentials()}>{submitting ? text('正在保存…', 'Saving…') : text('保存设置', 'Save settings')}</button></>}
    >
      {source && draft && <CredentialEditor language={props.language} source={source} model={model} draft={draft} errorCode={errorCode} onChange={setDraft} onEditingChange={setCredentialEditing} readKeyMasks={props.onReadKeyMasks} disabled={submitting} budgetEditable={canManageCredentials} credentialChangesSupported={workstationModelTools} />}
    </Dialog>
  </section>;
}

function connectionLabel(source: ManagedSource, language: 'zh' | 'en') {
  const product = connectionName(source.connection_identity?.connection_option_id, language, source.connection_identity?.product_label ?? '');
  const access = sourceAccess(source);
  if (access === 'api' && source.display_name) {
    return product && product !== source.display_name ? `${source.display_name} · ${product}` : source.display_name;
  }
  if (product) {
    if (source.display_name && source.display_name !== product) return `${source.display_name} · ${product}`;
    if (access === 'subscription') return `${source.display_name || product} · OAuth`;
    if (access === 'api') return `${source.display_name || product} · API`;
    return source.display_name || product;
  }
  return source.display_name || (language === 'zh' ? '已保存接入' : 'Saved connection');
}

function StatusBadge({ value, reason, subscription = false, cluster = false, compact = false, language }: { value: ReturnType<typeof modelAvailability>; reason?: string | null; subscription?: boolean; cluster?: boolean; compact?: boolean; language: 'zh' | 'en' }) {
  const zh = language === 'zh';
  if (cluster && value === 'unknown') return null;
  const clusterLabel = cluster ? ({
    authentication_required: zh ? '需要授权' : 'Authorization required',
    binding_disabled: zh ? '绑定已停用' : 'Binding disabled',
    credentials_missing: zh ? '缺少凭据' : 'Credentials missing',
    keys_disabled: zh ? 'Key 已停用' : 'Keys disabled',
    model_not_allowed: zh ? '模型不可用' : 'Model not allowed',
    model_issues: zh ? '模型异常' : 'Model issues',
  } as Record<string, string>)[reason ?? ''] : undefined;
  const subscriptionLabel = subscription ? ({
    subscription_updating: zh ? '更新中' : 'Updating',
    authentication_required: zh ? '需要登录' : 'Sign-in required',
    model_not_allowed: zh ? '当前不可用' : 'Not allowed',
    runtime_unavailable: zh ? '服务不可用' : 'Service unavailable',
  } as Record<string, string>)[reason ?? ''] : undefined;
  const [tone, label] = ({
    available: ['good', cluster ? zh ? '可用' : 'Available' : zh ? '接入就绪' : 'Connection ready'],
    cooling_down: ['warn', zh ? '暂时不可用' : 'Cooling'],
    disabled: ['bad', zh ? '已停用' : 'Disabled'],
    needs_credentials: ['warn', subscription ? zh ? '需要登录' : 'Sign-in required' : zh ? '需要 API Key' : 'API key required'],
    unavailable: ['bad', zh ? '无法使用' : 'Unavailable'],
    unknown: ['warn', zh ? '状态待确认' : 'Status unknown'],
  } as const)[value];
  return <span className={`badge${tone ? ` ${tone}` : ''}${compact ? ' no-dot' : ''}`}>{clusterLabel ?? subscriptionLabel ?? label}</span>;
}

function ModelPriceSummary({ language, model, billing, contexts, refreshVersion, compact }: {
  compact: boolean;
  language: 'zh' | 'en';
  model: ManagedModel;
  billing: 'free' | 'subscription' | 'paid' | 'unknown';
  contexts: NonNullable<ManagedModel['presentation']>['price_contexts'];
  refreshVersion: number;
}) {
  const zh = language === 'zh';
  // The compact model detail describes estimated usage cost. Prefer that
  // exact server-advertised context when more than one valuation is exposed.
  const context = contexts.find(item => item.valuation_kind === 'usage_estimate') ?? contexts[0];
  const [display, setDisplay] = useState<PriceDisplay | null>(null);
  const [loading, setLoading] = useState(false);
  const [failed, setFailed] = useState(false);
  const [revision, setRevision] = useState(0);
  const target = context ? `${model.binding_id}/${context.currency}/${context.valuation_kind}` : '';
  useEffect(() => {
    if (!context || billing === 'subscription' || billing === 'free') {
      setDisplay(null);
      setLoading(false);
      setFailed(false);
      return;
    }
    let active = true;
    setLoading(true);
    setFailed(false);
    void invoke<PriceDisplay>('effective_price_query', { input: { targets: [{
      query_id: 'model-detail',
      target_locator: { kind: 'binding', binding_id: model.binding_id },
      currency: context.currency,
      valuation_kind: context.valuation_kind,
    }] } }).then(value => {
      if (active) setDisplay(value);
    }).catch(() => {
      if (active) setFailed(true);
    }).finally(() => {
      if (active) setLoading(false);
    });
    return () => { active = false; };
  }, [target, billing, revision, refreshVersion]);
  if (billing === 'subscription') return <div className="v3-price"><strong>{zh ? '订阅权益' : 'Subscription'}</strong><span>{zh ? '使用已有订阅权益，实际费用以供应商账单为准' : 'Uses your existing subscription; actual cost follows the provider bill'}</span></div>;
  if (billing === 'free') return <div className="v3-price"><strong>{zh ? '免费' : 'Free'}</strong><span>{zh ? '免费资格来自当前接入，不由手工费率决定' : 'Free eligibility comes from the connection, not a manual rate'}</span></div>;
  if (!context) return <div className="v3-price"><strong>{zh ? '未计价' : 'Unpriced'}</strong>{!compact && <span>{zh ? '没有可核实的目录价格或人工费率' : 'No verified catalog or manual rate is available'}</span>}</div>;
  if (loading) return <div className="v3-price"><strong>{zh ? '正在读取价格…' : 'Reading pricing…'}</strong><span>{context.currency} · {context.valuation_kind === 'usage_estimate' ? (zh ? '用量估算' : 'Usage estimate') : (zh ? 'API 等价值' : 'API equivalent')}</span></div>;
  const rates = display?.display_rates[0];
  const trim = (value: string | null | undefined) => value ? value.replace(/(?:\.0+|(?:(\.\d*?)0+))$/, '$1') : '—';
  if (!rates || rates[0] == null || rates[1] == null || failed) return <div className="v3-price"><strong>{zh ? '未计价' : 'Unpriced'}</strong>{(failed || !compact) && <span>{failed ? (zh ? '当前价格暂时无法读取' : 'Pricing is temporarily unavailable') : (zh ? '当前口径没有可核实费率' : 'No verified rates are available for this context')}</span>}{failed && <button className="btn" type="button" onClick={() => setRevision(current => current + 1)}>{zh ? '重试' : 'Retry'}</button>}</div>;
  const origin = display?.result.items[0]?.quote.origin;
  const currency = context.currency === 'CNY' ? '¥' : context.currency === 'USD' ? '$' : `${context.currency} `;
  return <div className="v3-price"><strong>{currency}{trim(rates[0])} / {currency}{trim(rates[1])}</strong><span>{zh ? '输入 / 输出 · 每 100 万 tokens' : 'Input / output · per million tokens'} · {context.currency} · {origin === 'manual' ? (zh ? '人工费率' : 'Manual rates') : (zh ? '目录或参考费率' : 'Catalog or reference rates')}</span></div>;
}

function CredentialEditor({ language, source, model, draft, errorCode, onChange, onEditingChange, readKeyMasks, disabled, budgetEditable, credentialChangesSupported }: {
  language: 'zh' | 'en';
  source: ManagedSource;
  model: ManagedModel | undefined;
  draft: ModelDraft;
  errorCode: string;
  onChange(value: ModelDraft): void;
  onEditingChange(value: boolean): void;
  readKeyMasks?: Props['onReadKeyMasks'];
  disabled?: boolean;
  budgetEditable: boolean;
  credentialChangesSupported: boolean;
}) {
  const zh = language === 'zh';
  const text = (cn: string, en: string) => zh ? cn : en;
  const [editing, setEditing] = useState<{ kind: 'add' } | { kind: 'replace'; draftId: string } | null>(null);
  const [secretError, setSecretError] = useState('');
  const [showSecret, setShowSecret] = useState(false);
  const [masks, setMasks] = useState<KeyMasks['keys']>([]);
  useEffect(() => {
    let active = true;
    setMasks([]);
    void readKeyMasks?.(source).then(value => {
      if (active && value.source_id === source.source_id && value.source_revision === source.revision) setMasks(value.keys);
    }).catch(() => { /* A mask read never changes save authority or blocks editing. */ });
    return () => { active = false; };
  }, [source.source_id, source.revision, readKeyMasks]);
  useEffect(() => { setShowSecret(false); }, [editing]);

  const [allowances, setAllowances] = useState<KeyBudgetResult | null>(null);
  const [shared, setShared] = useState<BudgetView[]>([]);
  const [budgetLoading, setBudgetLoading] = useState(true);
  const [budgetError, setBudgetError] = useState(false);
  const [budgetReload, setBudgetReload] = useState(0);
  const [budgetCursor, setBudgetCursor] = useState<string | null>(null);
  useEffect(() => {
    let active = true; setBudgetLoading(true); setAllowances(null); setBudgetError(false);
    void Promise.all([
      invoke<KeyBudgetResult>('compute_key_budgets', { input: { source_id: source.source_id, cursor: null } }),
      invoke<KeyBudgetResult>('compute_key_budgets', { input: { source_id: null, cursor: null } }),
    ]).then(([owned, available]) => {
      if (!active) return;
      if (!owned || !available) throw new Error('BUDGET_UNAVAILABLE');
      setAllowances(owned); setShared(available.budgets); setBudgetCursor(available.next_cursor);
    }).catch(() => { if (active) setBudgetError(true); }).finally(() => { if (active) setBudgetLoading(false); });
    return () => { active = false; };
  }, [source.source_id, source.revision, budgetReload]);
  async function loadMoreBudgets() {
    try { const page = await invoke<KeyBudgetResult>('compute_key_budgets', { input: { source_id: null, cursor: budgetCursor } });
      setShared(items => [...items, ...page.budgets]); setBudgetCursor(page.next_cursor);
    } catch { setBudgetError(true); }
  }
  const visibleKeys = draft.keys.filter(key => !key.removed);
  function keyLabel(key: ModelDraft['keys'][number]) {
    return key.replacement ? maskEnteredKey(key.replacement)
      : masks.find(item => item.key_id === key.keyId && item.generation === key.expectedGeneration)?.masked_key
        ?? text(`标识 ${key.keyId?.slice(-8) ?? key.draftId.slice(-8)} · 遮罩暂不可用`,
          `ID ${key.keyId?.slice(-8) ?? key.draftId.slice(-8)} · Mask unavailable`);
  }
  const affected = source.models.map(item => item.display_name).join('、');

  function updateKey(draftId: string, update: (key: ModelDraft['keys'][number]) => ModelDraft['keys'][number]) {
    onChange({ ...draft, keys: draft.keys.map(key => key.draftId === draftId ? update(key) : key) });
  }

  function stopEditing() {
    if (credentialChangesSupported && editing?.kind === 'add') onChange({ ...draft, addedSecret: '' });
    if (credentialChangesSupported && editing?.kind === 'replace') updateKey(editing.draftId, key => ({ ...key, replacement: '' }));
    setEditing(null);
    setSecretError('');
    onEditingChange(false);
  }

  function acceptSecret() {
    if (!credentialChangesSupported) return;
    const secret = editing?.kind === 'add'
      ? draft.addedSecret
      : editing?.kind === 'replace'
        ? draft.keys.find(key => key.draftId === editing.draftId)?.replacement ?? ''
        : '';
    if (!secret.trim()) {
      setSecretError(text('请填写 API Key。', 'Enter an API key.'));
      return;
    }
    if (editing?.kind === 'add') onChange(addDraftKey(draft));
    setEditing(null);
    setSecretError('');
    onEditingChange(false);
  }

  function removeKey(draftId: string) {
    const keys = draft.keys.map(key => key.draftId === draftId ? { ...key, removed: true, replacement: '' } : key);
    onChange({ ...draft, keys: [...keys.filter(key => !key.removed), ...keys.filter(key => key.removed)] });
    if (editing?.kind === 'replace' && editing.draftId === draftId) {
      setEditing(null);
      setSecretError('');
      onEditingChange(false);
    }
  }

  return <fieldset disabled={disabled} className="oc-credential-fields">
    {!credentialChangesSupported && <p className="field-help">{budgetEditable
      ? text('可修改已保存 Key 的额度策略。', 'You can edit allowance policies for saved keys.')
      : text('可查看凭据和额度设置。', 'Review credential and allowance settings.')}</p>}
    <p className="v3-select-intro">{text('同一接入的模型共用这组凭据，按下列顺序尝试。', 'Models on this connection share these credentials, tried in order.')}</p>
    <p className="oc-meta">{text('影响模型：', 'Models: ')}{affected || text('暂无模型', 'None')}</p>
    {visibleKeys.map((key, index) => {
      const savedKey = source.keys.find(item => item.key_id === key.keyId);
      const availability = !credentialChangesSupported && savedKey?.enabled === false ? text('已停用', 'Disabled') :
        summarizeAvailability(savedKey?.model_statuses.filter(item => !model || item.binding_id === model.binding_id).map(item => item.availability) ?? [], language, credentialChangesSupported);
      const current = allowances?.budgets.find(item => item.definition.budget_id === allowances.bindings[key.keyId ?? '']);
      return <div className="oc-key-budget" key={key.draftId}><div className="oc-key-row" onKeyDown={event => {
        if (!credentialChangesSupported) return;
        if (event.altKey && event.key === 'ArrowUp') { event.preventDefault(); onChange(moveDraftKey(draft, key.draftId, -1)); }
        if (event.altKey && event.key === 'ArrowDown') { event.preventDefault(); onChange(moveDraftKey(draft, key.draftId, 1)); }
      }}>
        <span className="candidate-index">{index + 1}</span>
        <div className="row-main"><strong>{text(`Key ${index + 1}`, `Key ${index + 1}`)}</strong><p className="oc-key-mask" title={key.keyId ? text(`标识 ${key.keyId.slice(-8)}`, `ID ${key.keyId.slice(-8)}`) : undefined}>{keyLabel(key)}</p>{(!key.keyId || availability) && <p className="oc-meta">{key.keyId ? availability : text('新增，尚未保存', 'New, not saved')}</p>}</div>
        <div className="oc-key-actions">
          {credentialChangesSupported && <button className="icon-btn" type="button" aria-label={text('上移', 'Move up')} disabled={index === 0} onClick={() => onChange(moveDraftKey(draft, key.draftId, -1))}><UiIcon name="arrowUp" /></button>}
          {credentialChangesSupported && <button className="icon-btn" type="button" aria-label={text('下移', 'Move down')} disabled={index === visibleKeys.length - 1} onClick={() => onChange(moveDraftKey(draft, key.draftId, 1))}><UiIcon name="arrowDown" /></button>}
          <button className="icon-btn" type="button" aria-label={credentialChangesSupported ? text('替换 Key', 'Replace key') : text('查看 Key 替换表单', 'Review key replacement')} onClick={() => { setEditing({ kind: 'replace', draftId: key.draftId }); setSecretError(''); if (credentialChangesSupported) { onEditingChange(true); updateKey(key.draftId, item => ({ ...item, replacement: '' })); } }}><UiIcon name="refresh" /></button>
          {credentialChangesSupported && <button className="icon-btn" type="button" aria-label={text('移除', 'Remove')} onClick={() => removeKey(key.draftId)}><UiIcon name="trash" /></button>}
        </div>
      </div>
      {!budgetLoading && !budgetError && <KeyBudgetEditor language={language} value={key.budget ?? budgetDraft(current)} current={current} shared={shared} allowInitial={credentialChangesSupported} disabled={disabled || (!credentialChangesSupported && !budgetEditable)} onChange={budget => updateKey(key.draftId, item => ({ ...item, budget }))} />}
      </div>;
    })}
    {budgetLoading && <p className="field-help" role="status">{text('读取额度…', 'Loading allowances…')}</p>}
    {budgetError && <p className="field-help" role="status">{text('额度暂不可用，已有额度继续生效。', 'Allowances unavailable; existing limits remain active.')} <button type="button" className="btn btn-quiet" onClick={() => setBudgetReload(value => value + 1)}>{text('重试', 'Retry')}</button></p>}
    {budgetCursor && !budgetError && <button type="button" className="btn btn-quiet" onClick={() => void loadMoreBudgets()}>{text('加载更多共用额度', 'Load more shared allowances')}</button>}
    {!visibleKeys.length && <p className="oc-meta">{credentialChangesSupported ? text('还没有凭据，添加后可用于这个接入。', 'No credentials yet. Add one for this connection.') : text('此接入没有已保存的 Key。', 'This connection has no saved keys.')}</p>}
    {draft.keys.some(key => key.removed && key.keyId) && <div className="callout warn">
      <strong>{text('保存后移除', 'Removed on save')}</strong>
      {draft.keys.filter(key => key.removed && key.keyId).map(key => <p key={key.draftId}>{keyLabel(key)}</p>)}
    </div>}
    {editing ? <div className="field">
      <label className="field-label" htmlFor="credential-secret">{editing.kind === 'replace' ? text('替换 API Key', 'Replace API key') : 'API Key'}</label>
      {credentialChangesSupported ? <SecretTransportWarning language={language} /> : <p className="field-help">{text('此表单仅供查看。支持直连编辑的接入可在「编辑接入」中替换 Key。', 'This form is available for review. For eligible Direct connections, use Edit connection to replace the key.')}</p>}
      <input id="credential-secret" data-autofocus className="input" type={showSecret ? 'text' : 'password'} autoComplete="new-password" disabled={!credentialChangesSupported} aria-invalid={Boolean(secretError)} aria-describedby={secretError ? 'credential-secret-error' : undefined} value={editing.kind === 'add' ? draft.addedSecret : draft.keys.find(key => key.draftId === editing.draftId)?.replacement ?? ''} onChange={event => { setSecretError(''); if (editing.kind === 'add') onChange({ ...draft, addedSecret: event.target.value }); else updateKey(editing.draftId, key => ({ ...key, replacement: event.target.value })); }} />
      <button className="btn btn-quiet" type="button" disabled={!credentialChangesSupported} aria-pressed={showSecret} onClick={() => setShowSecret(value => !value)}>{showSecret ? text('隐藏', 'Hide') : text('显示', 'Show')}</button>
      {secretError && <p id="credential-secret-error" className="oc-inline-error" role="alert">{secretError}</p>}
      <div className="task-actions"><button className="btn" type="button" onClick={stopEditing}>{text('取消', 'Cancel')}</button><button className="btn btn-primary" type="button" disabled={!credentialChangesSupported} onClick={acceptSecret}>{text('加入待保存修改', 'Add to changes')}</button></div>
    </div> : (!credentialChangesSupported || source.actions.includes('add_key')) && <button className="btn" type="button" onClick={() => { setEditing({ kind: 'add' }); setSecretError(''); if (credentialChangesSupported) onEditingChange(true); }}><UiIcon name="plus" />{credentialChangesSupported ? text('添加 API Key', 'Add API key') : text('查看 Key 添加表单', 'Review key entry')}</button>}
    {errorCode && <div className="callout bad" role="alert" data-error-code={errorCode}><UiIcon name="warning" /><span>{errorCode === 'CREDENTIAL_INPUT_PENDING'
      ? text('请先加入或取消正在输入的凭据。', 'Add or cancel the credential currently being entered first.')
      : errorCode === 'KEY_BUDGET_INVALID' ? text('请检查额度金额、补充日期、时区和余额上限。', 'Check the allowance amount, renewal date, time zone and balance cap.')
      : text('凭据未保存，修改已保留。请读取当前状态后重试。', 'Credentials were not saved. Your changes are retained; refresh the current state and try again.')}</span></div>}
  </fieldset>;
}

function summarizeAvailability(values: string[], language: 'zh' | 'en', showUnknown: boolean) {
  const zh = language === 'zh';
  if (values.includes('available')) return zh ? '可用' : 'Available';
  if (values.includes('cooling_down')) return zh ? '暂时冷却；可尝试其他可用凭据' : 'Cooling; other available credentials can be tried';
  if (values.includes('unavailable')) return zh ? '不可用' : 'Unavailable';
  if (values.includes('disabled')) return zh ? '已停用' : 'Disabled';
  return showUnknown ? (zh ? '状态待确认' : 'Status unknown') : null;
}
