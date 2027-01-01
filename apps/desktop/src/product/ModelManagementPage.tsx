import { SubscriptionApiPicker, SavedSubscriptionApi, inlineApiResultText, type SubscriptionApiPickerHandle } from '../features/subscriptions/SubscriptionApiConnection';
import { NEW_SUBSCRIPTION_API, type InlineApiResult } from '../features/subscriptions/new-api';
import { useSubscriptionApi } from '../features/subscriptions/useSubscriptionApi';
import { isLinkedSubscription, candidateSubscriptionProvider, type LinkedSubscriptionProvider } from '../features/subscriptions/api-sync';

import { checkSavedNativeConnection, modelConnectionBackend, readSavedNativeNetwork } from '../features/model-connections/backend';
import { ModelFeedPanel } from '../features/model-feed/ModelFeedPanel';
import { newModelConnectionDraft } from '../features/model-connections/new-draft';
import { savedDirectCheckError } from '../features/model-connections/copy';
import { randomId } from '../random-id.ts';
import { managementLoadFailureCopy, subscriptionFailureCopy } from '../features/models/subscription-copy';
import { requestEditorReplacement } from '../ui/discard-guard';
import { Fragment, useEffect, useMemo, useRef, useState } from 'react';
import { hostCapabilities, invoke } from '../host/index.ts';
import { SubscriptionProxySettings } from '../features/SubscriptionProxySettings';
import { ModelConnectionForm } from '../features/model-connections/ModelConnectionForm';
import { blankModel, connectionCheckEvidence, type ConnectionCheckEvidence } from '../features/model-connections/form-support';
import { canEditSavedDeclarations, checkMatches, clientIdempotencyKey, modelSaveCompleted, savedModelRefsForCheck, savedSourceConnectionFields } from '../features/model-connections/state';
import type {
  ComputeCandidateView,
  ComputeConnectionOptions,
  ComputeManagementChange,
  ComputeConnectionApplyRequest,
  ComputeSaveResult,
  ModelConnectionCheckView,
  ModelConnectionBackend,
  ModelConnectionDraft,
  OperationReference,
  ProtectedInputRegistration,
} from '../features/model-connections/types';
import { SubscriptionSignIn } from '../features/subscriptions/SubscriptionSignIn';
import { SubscriptionCheckReview } from '../features/subscriptions/Subscriptions';
import { SubscriptionProxyReview } from '../features/subscriptions/SubscriptionProxyReview';
import { AppendConnectionModels } from '../features/models/AppendConnectionModels';
import { Models } from '../features/models/Models';
import {
  DeviceScanList,
  type ComputeScanItem,
  type ComputeScanResult,
} from '../features/device-scan/DeviceScanList';
import { PriceEditor } from '../features/model-reference/PriceEditor';
import { HermesRootFields } from '../features/agents/HermesRootFields';
import { agentDisplayName as discoveredAgentName } from '../features/agents/ecosystems';
import type { AgentNativeTarget } from '../features/agents/types';
import type { PriceContext, PriceOutcome } from '../features/model-reference/types';
import { agentBrandFromId, BrandIcon, Dialog, Disclosure, ProductPage, UiIcon } from '../ui';
import type { DeviceScanAgent } from '../features/device-scan/DeviceScanList';
import type {
  CandidateRef,
  ManagedModel,
  ManagedSource,
  ManagementChange,
  ManagementSnapshot,
  ProtectedKeyInput,
  SavePreview,
} from '../features/models/types';
import type { Plan } from '../plan-editor';
import type { ModelRouteRequest } from '../features/models/model-route';
import type {
  SubscriptionCandidate,
  SubscriptionCheckResult,
} from '../features/subscriptions/types';
import { canSave as canSaveSubscription, canSaveRepair, repairSourceAfterLogin, saveFailureDefinitelyPreAdmission, saveIntent, selectionRows, subscriptionSelectionAfterRefresh, validatedSubscriptionCandidate } from '../features/subscriptions/model';
import { safeDiagnosticCode } from '../error-code';

type SubscriptionSaveSelection = {
  candidate: SubscriptionCandidate['candidate'];
  validation?: SubscriptionCandidate['validation'];
  selected_model_refs: string[];
  intent: 'save_ready' | 'save_disabled';
};

type SubscriptionFailure = {
  code: string;
  phase: 'scan' | 'check' | 'save';
};

type SubscriptionScanResult = {
  candidates: SubscriptionCandidate[];
  discovery_state: 'complete' | 'runtime_unavailable';
  reason_code?: string;
};

type DiscoveryAction = 'preparing' | 'saving' | null;

function failureCode(error: unknown): string {
  return safeDiagnosticCode(error, 'CLIENT_ERROR');
}

function subscriptionFailureMessage(failure: SubscriptionFailure, language: 'zh' | 'en'): string {
  const zh = language === 'zh';
  const code = failure.code.toLocaleUpperCase();
  const detail = subscriptionFailureCopy(code, language);
  if (detail) return detail;
  if (code.includes('AUTH') || code.includes('LOGIN') || code.includes('CREDENTIAL') || code.includes('UNAUTHORIZED')) {
    return zh ? '无法使用当前订阅登录。请更新对应的登录，再重新检查。' : 'The current subscription sign-in could not be used. Renew the corresponding sign-in, then check again.';
  }
  if (code.includes('REVISION_CONFLICT') || code.includes('CHANGE_PREVIEW_STALE') || code.includes('SOURCE_CHANGED')) {
    return zh ? '接入状态已经变化。请重新检查订阅后再保存，当前选择已保留。' : 'The connection changed. Check the subscription again before saving; your selection is retained.';
  }
  if (failure.phase === 'scan') {
    return zh ? '暂时无法扫描本机订阅，请确认本机服务正在运行后重试。' : 'Local subscriptions could not be scanned. Confirm the local service is running, then try again.';
  }
  if (failure.phase === 'check') {
    return zh ? '订阅检查未完成。请检查本机服务和网络后重试，也可在设置中开启调试日志帮助排查。' : 'The subscription check did not complete. Check the local service and network, then retry. Debug logs in Settings can help diagnose the failure.';
  }
  return zh ? '订阅接入未保存。请重新检查当前状态后再试，当前选择已保留。' : 'The subscription connection was not saved. Check the current state and try again; your selection is retained.';
}

function discoveryFailureMessage(code: string, language: 'zh' | 'en'): string {
  const zh = language === 'zh';
  switch (code.toLocaleLowerCase()) {
    case 'compute.discovery_changed':
    case 'revision_conflict':
    case 'application.error.revision_conflict':
    case 'change_preview_stale':
    case 'application.error.change_preview_stale':
      return zh ? '本机配置或保存依据已发生变化，请重新扫描后再接入。' : 'The local configuration or save context changed. Scan again before connecting it.';
    case 'compute.discovery_unavailable':
      return zh ? '暂时无法重新读取这项配置，请重新扫描。' : 'This configuration cannot be read right now. Scan again.';
    case 'compute.discovery_not_importable':
      return zh ? '已发现配置，但当前无法安全接入。可以使用“连接 API”手动添加。' : 'The configuration was found, but it cannot be imported safely. Add it manually through Connect an API.';
    case 'registered_option_unavailable':
      return zh ? '当前版本暂不支持接入这项配置。' : 'This configuration is not supported by the current version.';
    default:
      return zh ? '这项配置暂时无法接入，请重试。' : 'This configuration could not be connected. Try again.';
  }
}

export { newModelConnectionDraft } from '../features/model-connections/new-draft';

export function ModelManagementPage({
  language,
  active,
  trustedAuthority,
  workstationModelTools = hostCapabilities().workstation_model_tools !== false,
  initialSourceId = null,
  initialModelRef,
  onlineTest,
  startAdding = false,
  startScanning = false,
  scanOnMount = true,
  startAppending = false,
  notice,
  onOperation,
  onRecoveryRefresh,
  onChanged,
  refreshVersion = 0,
  plans,
  agents,
  onOpenPlan,
  onCreatePlan,
  tabs,
}: {
  language: 'zh' | 'en';
  active: boolean;
  trustedAuthority: boolean;
  workstationModelTools?: boolean;
  initialSourceId?: string | null;
  initialModelRef?: string;
  onlineTest?: boolean;
  startAdding?: boolean;
  startScanning?: boolean;
  scanOnMount?: boolean;
  startAppending?: boolean;
  notice?: string;
  onOperation(operation: OperationReference): void;
  onRecoveryRefresh(): void;
  onChanged(): void;
  refreshVersion?: number;
  plans?: Plan[];
  agents?: DeviceScanAgent[];
  onOpenPlan?(planId: string): void;
  onCreatePlan?(request: ModelRouteRequest): void;
  tabs?: import('react').ReactNode;
}) {
  const scanWorkstationOnMount = workstationModelTools && scanOnMount;
  const canOpenAdd = trustedAuthority || !workstationModelTools;
  const [management, setManagement] = useState<ManagementSnapshot | null>(null);
  const canOpenConnection = canOpenAdd && (!workstationModelTools || Boolean(management));
  const [focusedSource, setFocusedSource] = useState<string | null>(initialSourceId);
  const [nativeSubscriptions, setNativeSubscriptions] = useState<SubscriptionCandidate[]>([]);
  const [subscriptionChecks, setSubscriptionChecks] = useState<Record<string, SubscriptionCheckResult | undefined>>({});
  const [subscriptionBusy, setSubscriptionBusy] = useState(false);
  const [subscriptionAction, setSubscriptionAction] = useState<'checking' | 'saving' | null>(null);
  const [selectedSubscription, setSelectedSubscription] = useState<SubscriptionCandidate | null>(null);
  const [subscriptionSelections, setSubscriptionSelections] = useState<Record<string, string[]>>({});
  const [repairingSubscriptionSource, setRepairingSubscriptionSource] = useState<string | null>(null);
  const [subscriptionNotice, setSubscriptionNotice] = useState('');
  const [subscriptionLoading, setSubscriptionLoading] = useState(true);
  const [subscriptionError, setSubscriptionError] = useState<SubscriptionFailure | null>(null);
  const [subscriptionDiscoveryState, setSubscriptionDiscoveryState] = useState<'complete' | 'runtime_unavailable'>('complete');
  const [computeScanItems, setComputeScanItems] = useState<ComputeScanItem[]>([]);
  const [computeScanError, setComputeScanError] = useState('');
  const [selectedDiscovery, setSelectedDiscovery] = useState<ComputeScanItem | null>(null);
  const [preparedDiscovery, setPreparedDiscovery] = useState<ComputeCandidateView | null>(null);
  const [discoverySelections, setDiscoverySelections] = useState<string[]>([]);
  const [discoveryAction, setDiscoveryAction] = useState<DiscoveryAction>(null);
  const [discoveryError, setDiscoveryError] = useState('');
  const [adding, setAdding] = useState(startAdding && canOpenAdd);
  const [editingSubscriptionProxy, setEditingSubscriptionProxy] = useState(false);
  const proxyButton = useRef<HTMLButtonElement>(null);
  const scanResumed = useRef(false);
  const appendStarted = useRef(false);
  const [hermesScanRoot, setHermesScanRoot] = useState('');
  const hermesScanTarget = useRef<AgentNativeTarget | null>(null);
  const [hermesScanDiagnostic, setHermesScanDiagnostic] = useState(false);
  const [reconnectSnapshot, setReconnectSnapshot] = useState<Pick<ManagementSnapshot, 'revisions'> & { source: ManagedSource; direct: boolean; modelEdit?: { bindingId: string; pricing: boolean } } | null>(null);
  const reconnectingFrom = reconnectSnapshot?.source.source_id;
  const [registeredOptions, setRegisteredOptions] = useState<ComputeConnectionOptions | null>(null);
  const [registeredOptionsLoading, setRegisteredOptionsLoading] = useState(false);
  const [registeredOptionsError, setRegisteredOptionsError] = useState('');
  const [registeredOptionsRetry, setRegisteredOptionsRetry] = useState(0);
  const [addStage, setAddStage] = useState<'choose' | 'api' | 'scan' | 'subscription-login' | 'existing'>('choose');
  const [scanReviewProvider, setScanReviewProvider] = useState<LinkedSubscriptionProvider>('codex');
  const [scanReviewApi, setScanReviewApi] = useState('');
  const [appendingSource, setAppendingSource] = useState<ManagedSource | null>(null);
  const [appendManual, setAppendManual] = useState(false);
  const [subscriptionApiChoices, setSubscriptionApiChoices] = useState<Record<string, string>>({});
  const subscriptionApiPicker = useRef<SubscriptionApiPickerHandle>(null);
  const [subscriptionCompletion, setSubscriptionCompletion] = useState<{ source: { source_id: string; revision: number }; result?: InlineApiResult } | null>(null);
  const [addNotice, setAddNotice] = useState('');
  const [modelNotice, setModelNotice] = useState('');
  const [priceTarget, setPriceTarget] = useState<{
    source: ManagedSource;
    model: ManagedModel;
    contexts: PriceContext[];
    writable: boolean;
  } | null>(null);
  const [priceRefresh, setPriceRefresh] = useState<ReadonlyMap<string, number>>(() => new Map());
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState('');
  const addButton = useRef<HTMLButtonElement | null>(null);
  const protectedInputs = useRef<CandidateRef[]>([]);
  const initialDraft = useRef<ModelConnectionDraft>(newModelConnectionDraft());
  const checksRef = useRef<Record<string, SubscriptionCheckResult | undefined>>({});
  const subscriptionAttempt = useRef(0);
  const subscriptionInFlight = useRef(false);
  const handedOffValidations = useRef(new Set<string>());
  const wasActive = useRef(active);
  const alive = useRef(true);
  const managementRequest = useRef(0);
  const subscriptionView = useRef(0);
  const subscriptionScan = useRef(0);
  const subscriptionTouched = useRef(scanWorkstationOnMount);
  const discoveryGeneration = useRef(0);
  const discoveryInFlight = useRef(false);

  useEffect(() => {
    if (!subscriptionNotice) return;
    const timer = window.setTimeout(() => setSubscriptionNotice(''), 4500);
    return () => window.clearTimeout(timer);
  }, [subscriptionNotice]);

  useEffect(() => {
    if (!modelNotice) return;
    const timer = window.setTimeout(() => setModelNotice(''), 4500);
    return () => window.clearTimeout(timer);
  }, [modelNotice]);

  async function refreshManagement() {
    const request = ++managementRequest.current;
    setLoading(true);
    setError('');
    try {
      const snapshot = await invoke<ManagementSnapshot>('compute_management_snapshot');
      if (alive.current && managementRequest.current === request) setManagement(snapshot);
    } catch (cause) {
      if (alive.current && managementRequest.current === request) setError(failureCode(cause));
    } finally {
      if (alive.current && managementRequest.current === request) setLoading(false);
    }
  }

  async function refreshSubscriptions() {
    if (!workstationModelTools) return;
    subscriptionTouched.current = true;
    const scan = ++subscriptionScan.current;
    setSubscriptionLoading(true);
    setSubscriptionError(current => current?.phase === 'scan' ? null : current);
    setComputeScanError('');
    const [subscriptionResult, computeResult] = await Promise.allSettled([
      invoke<SubscriptionScanResult>('compute_subscriptions', { nativeOnly: true }),
      invoke<ComputeScanResult>('compute_scan', { nativeTarget: hermesScanTarget.current }),
    ]);
    if (!alive.current || subscriptionScan.current !== scan) return;
    if (subscriptionResult.status === 'fulfilled') {
      setSelectedSubscription(current => subscriptionSelectionAfterRefresh(current, subscriptionResult.value.candidates));
      setNativeSubscriptions(subscriptionResult.value.candidates);
      setSubscriptionDiscoveryState(subscriptionResult.value.discovery_state);
    } else {
      setSubscriptionDiscoveryState('complete');
      setSubscriptionError({ code: failureCode(subscriptionResult.reason), phase: 'scan' });
    }
    if (computeResult.status === 'fulfilled') {
      setComputeScanItems(computeResult.value.connections);
      setHermesScanDiagnostic((computeResult.value.diagnostics ?? []).some(item => item.agent_id === 'agent_hermes_default'));
    }
    else setComputeScanError(failureCode(computeResult.reason));
    setSubscriptionLoading(false);
  }

  function closeSubscriptionView() {
    subscriptionView.current += 1;
    subscriptionScan.current += 1;
    subscriptionAttempt.current += 1;
    subscriptionInFlight.current = false;
    discoveryInFlight.current = false;
    checksRef.current = {};
    setSubscriptionChecks({});
    setSubscriptionBusy(false);
    setSubscriptionAction(null);
    setSelectedSubscription(null);
    setSubscriptionSelections({});
    setSubscriptionApiChoices({});
    setSubscriptionCompletion(null);
    setRepairingSubscriptionSource(null);
    setSubscriptionNotice('');
    setSubscriptionError(null);
    discoveryGeneration.current += 1;
    setSelectedDiscovery(null);
    setPreparedDiscovery(null);
    setDiscoverySelections([]);
    setDiscoveryAction(null);
    setDiscoveryError('');
    if (workstationModelTools) {
      void invoke('close_subscription_check')
        .catch(() => undefined)
        .finally(onRecoveryRefresh);
    }
  }

  function currentSubscriptionAttempt(view: number, attempt: number) {
    return alive.current && subscriptionView.current === view && subscriptionAttempt.current === attempt;
  }

  async function recoverSubscriptionCheck() {
    if (!workstationModelTools || subscriptionInFlight.current || discoveryInFlight.current) return;
    const view = subscriptionView.current;
    const attempt = ++subscriptionAttempt.current;
    try {
      const result = await invoke<SubscriptionCheckResult | null>('recover_subscription_check');
      if (!result || !currentSubscriptionAttempt(view, attempt)) return;
      subscriptionInFlight.current = true;
      setSubscriptionBusy(true);
      setSubscriptionAction('checking');
      setSubscriptionError(null);
      await observeSubscriptionCheck(result.candidate.candidate_ref, result, view, attempt);
    } catch (cause) {
      if (currentSubscriptionAttempt(view, attempt)) setSubscriptionError({ code: failureCode(cause), phase: 'check' });
    } finally {
      if (currentSubscriptionAttempt(view, attempt)) {
        subscriptionInFlight.current = false;
        setSubscriptionBusy(false);
        setSubscriptionAction(null);
      }
    }
  }

  function rememberCheck(candidateRef: string, result: SubscriptionCheckResult) {
    checksRef.current = { ...checksRef.current, [candidateRef]: result };
    setSubscriptionChecks(checksRef.current);
  }

  async function observeSubscriptionCheck(candidateRef: string, initial: SubscriptionCheckResult, view: number, attempt: number) {
    let result = initial;
    rememberCheck(candidateRef, result);
    let delay = 300;
    while (result.status === 'checking') {
      await new Promise(resolve => window.setTimeout(resolve, delay));
      if (!currentSubscriptionAttempt(view, attempt)) return;
      result = await invoke<SubscriptionCheckResult>('get_subscription_check_result', {
        operation: result.approval_operation,
      });
      if (!currentSubscriptionAttempt(view, attempt)) return;
      rememberCheck(candidateRef, result);
      delay = Math.min(2000, delay + 250);
    }
    if (!currentSubscriptionAttempt(view, attempt)) return;
    if (!['verified', 'retained'].includes(result.status)) {
      setSubscriptionError({ code: result.reason || `SUBSCRIPTION_${result.status.toLocaleUpperCase()}`, phase: 'check' });
    }
    // Approval advances the control head even before a save is admitted.
    await Promise.all([refreshManagement(), refreshSubscriptions()]);
    onRecoveryRefresh();
  }

  async function checkSubscription(candidate: SubscriptionCandidate['candidate']) {
    if (subscriptionInFlight.current || discoveryInFlight.current) return;
    if (!trustedAuthority) {
      setSubscriptionError({ code: 'TRUSTED_AUTHORITY_UNAVAILABLE', phase: 'check' });
      return;
    }
    const view = subscriptionView.current;
    const attempt = ++subscriptionAttempt.current;
    subscriptionInFlight.current = true;
    setSubscriptionBusy(true);
    setSubscriptionAction('checking');
    setSubscriptionError(null);
    try {
      const result = await invoke<SubscriptionCheckResult>('check_subscription', { candidate, language });
      if (!currentSubscriptionAttempt(view, attempt)) return;
      await observeSubscriptionCheck(candidate.candidate_ref, result, view, attempt);
    } catch (cause) {
      const code = failureCode(cause);
      if (currentSubscriptionAttempt(view, attempt)) {
        if (code === 'SUBSCRIPTION_CHECK_CANCELLED' || code === 'SUBSCRIPTION_CHECK_CLOSED') {
          setSubscriptionNotice(language === 'zh' ? '已取消检查。' : 'Check cancelled.');
        } else {
          setSubscriptionError({ code, phase: 'check' });
        }
      }
    } finally {
      if (currentSubscriptionAttempt(view, attempt)) {
        subscriptionInFlight.current = false;
        setSubscriptionBusy(false);
        setSubscriptionAction(null);
      }
      onRecoveryRefresh();
    }
  }

  async function saveSubscription(selection: SubscriptionSaveSelection) {
    if (subscriptionInFlight.current || discoveryInFlight.current) return;
    if (!trustedAuthority) {
      setSubscriptionError({ code: 'TRUSTED_AUTHORITY_UNAVAILABLE', phase: 'save' });
      return;
    }
    if (!selection.validation) return;
    if (subscriptionApiChoices[selection.candidate.candidate_ref] === NEW_SUBSCRIPTION_API && !subscriptionApiPicker.current?.validate()) return;
    const view = subscriptionView.current;
    const repairing = repairingSubscriptionSource !== null;
    subscriptionAttempt.current += 1;
    subscriptionInFlight.current = true;
    setSubscriptionBusy(true);
    setSubscriptionAction('saving');
    setSubscriptionError(null);
    const validationKey = selection.validation.validation_ref;
    try {
      // A save must seal the control head that exists when B is submitted. The
      // displayed snapshot can lag behind an operation/recovery refresh, so read
      // the authoritative head again instead of closing over a rendered revision.
      const currentManagement = await invoke<ManagementSnapshot>('compute_management_snapshot');
      if (!alive.current || subscriptionView.current !== view) return;
      setManagement(currentManagement);
      const change: ManagementChange = {
        schema: 'hiroute.compute-management-change/v2',
        subject: { kind: 'candidate', candidate: selection.candidate },
        expected_revisions: currentManagement.revisions,
        selected_model_refs: selection.selected_model_refs,
        intent: selection.intent,
        key_edits: [],
        validation: selection.validation,
      };
      if (appendingSource) {
        if (selectedSubscription?.existing_source_id !== appendingSource.source_id) throw { code: 'SOURCE_CHANGED' };
        change.edit = { action: 'append_models' };
        change.intent = appendingSource.state === 'disabled' ? 'save_disabled' : 'save_ready';
        change.selected_model_refs = change.selected_model_refs.filter(ref => !appendingSource.models.some(model => model.model_ref === ref));
        if (!change.selected_model_refs.length) throw { code: 'MODEL_SELECTION_REQUIRED' };
      }
      const choice = subscriptionApiChoices[selection.candidate.candidate_ref];
      const previousLink = currentManagement.subscription_api_links?.find(link => link.source_id === selectedSubscription?.existing_source_id);
      const supported = candidateSubscriptionProvider(selection.candidate.candidate_ref) !== null;
      const apiLink = supported && choice !== NEW_SUBSCRIPTION_API && choice !== undefined && choice !== (previousLink?.api_source_id ?? '')
        ? choice ? { intent: 'associate', api_source_id: choice } : { intent: 'remove' }
        : undefined;
      const preview = apiLink
        ? await invoke<SavePreview>('preview_compute_save_v3', { change, defaultPreferences: {}, apiLink })
        : await invoke<SavePreview>('preview_compute_save', { change });
      if (!alive.current || subscriptionView.current !== view) return;
      handedOffValidations.current.add(validationKey);
      let accepted: { operation: OperationReference };
      try {
        accepted = await invoke<{ operation: OperationReference }>('apply_compute_save', {
          request: {
            spec: preview.spec,
            accept_digest: preview.accept_digest,
            expected_revisions: preview.expected_revisions,
            idempotency_key: clientIdempotencyKey('subscription-save'),
          },
          language,
        });
      } catch (cause) {
        if (saveFailureDefinitelyPreAdmission(cause) || saveFailureDefinitelyPreAdmission(failureCode(cause))) {
          handedOffValidations.current.delete(validationKey);
          throw cause;
        }
        onRecoveryRefresh();
        if (alive.current && subscriptionView.current === view) closeScan();
        return;
      }
      onOperation(accepted.operation);
      let saved: ComputeSaveResult;
      try {
        saved = await invoke<ComputeSaveResult>('get_compute_save_result', { operation: accepted.operation });
      } catch {
        onRecoveryRefresh();
        if (alive.current && subscriptionView.current === view) closeScan();
        return;
      }
      if (saved.disposition === 'pending') {
        onRecoveryRefresh();
        if (alive.current && subscriptionView.current === view) closeScan();
        return;
      }
      if (!modelSaveCompleted(saved)) {
        if (alive.current && subscriptionView.current === view) setSubscriptionError({ code: saved.reason || `COMPUTE_SAVE_${saved.disposition.toLocaleUpperCase()}`, phase: 'save' });
        onRecoveryRefresh();
        return;
      }
      onChanged();
      if (!alive.current || subscriptionView.current !== view) return;
      // The subscription is durable before the optional API work starts.
      if (choice === NEW_SUBSCRIPTION_API) {
        if (!saved.source_id || saved.saved_revision === undefined) {
          onRecoveryRefresh(); closeScan(); return;
        }
        const source = { source_id: saved.source_id, revision: saved.saved_revision };
        setSubscriptionCompletion({ source });
        const answer = await subscriptionApiPicker.current?.connect(source) ?? { state: 'needs_input' as const, reason: 'key_required' as const };
        if (!alive.current || subscriptionView.current !== view) return;
        setSubscriptionCompletion({ source, result: answer });
        await refreshManagement();
        onChanged();
        if (answer.state !== 'saved') return;
        closeScan(); setFocusedSource(source.source_id);
        setModelNotice(answer.missing_model_ids?.length
          ? (language === 'zh' ? '订阅与 API 已接入；部分 API 模型待同步或不支持，可在详情中查看。' : 'Subscription and API connected. Some API models are pending or unsupported; see connection details.')
          : (language === 'zh' ? '订阅与 API 已接入。可在路由中选择候选组和使用顺序。' : 'Subscription and API connected. Choose candidate groups and their order in routing.'));
        return;
      }
      const apiResult = saved.source_id ? await subscriptionApi.synchronize(saved.source_id) : undefined;
      if (!alive.current || subscriptionView.current !== view) return;
      // No device scan or Check-result reread is needed to finish a confirmed save.
      await refreshManagement();
      if (!alive.current || subscriptionView.current !== view) return;
      onChanged(); closeScan();
      if (saved.source_id) setFocusedSource(saved.source_id);
      setModelNotice(apiResult?.items.some(item => item.state !== 'imported')
        ? (language === 'zh' ? '订阅已接入，关联 API 部分模型待同步或不支持。可在订阅详情中重试。' : 'Subscription connected. Some associated API models are pending or unsupported. Retry in subscription details.')
        : repairing
          ? (language === 'zh' ? '订阅授权已更新。' : 'Subscription access updated.')
          : (language === 'zh' ? '订阅已接入。' : 'Subscription connected.'));

    } catch (cause) {
      if (alive.current && subscriptionView.current === view) setSubscriptionError({ code: failureCode(cause), phase: 'save' });
      onRecoveryRefresh();
    } finally {
      if (alive.current && subscriptionView.current === view) {
        subscriptionInFlight.current = false;
        setSubscriptionBusy(false);
        setSubscriptionAction(null);
      }
    }
  }

  async function finishSubscriptionApi() {
    if (!subscriptionCompletion || subscriptionInFlight.current || !trustedAuthority) return;
    const completion = subscriptionCompletion;
    const view = subscriptionView.current;
    const choice = selectedSubscription ? subscriptionApiChoices[selectedSubscription.candidate.candidate_ref] ?? '' : '';
    if (choice === NEW_SUBSCRIPTION_API && !subscriptionApiPicker.current?.validate()) return;
    subscriptionInFlight.current = true;
    setSubscriptionBusy(true); setSubscriptionAction('saving');
    try {
      let answer: InlineApiResult;
      if (choice === NEW_SUBSCRIPTION_API) {
        answer = await subscriptionApiPicker.current?.connect(completion.source) ?? { state: 'needs_input', reason: 'key_required' };
      } else {
        const result = await subscriptionApi.associate(completion.source.source_id, choice, completion.source.revision, () => alive.current && subscriptionView.current === view);
        answer = { state: result === 'saved' ? 'saved' : 'pending' };
      }
      if (!alive.current || subscriptionView.current !== view) return;
      setSubscriptionCompletion({ ...completion, result: answer });
      await refreshManagement(); onChanged();
      if (!alive.current || subscriptionView.current !== view || answer.state !== 'saved') return;
      closeScan(); setFocusedSource(completion.source.source_id);
      setModelNotice(language === 'zh' ? '接入设置已完成。请在路由候选组中选择使用顺序。' : 'Connection setup complete. Choose the source order in routing candidate groups.');
    } catch {
      if (alive.current && subscriptionView.current === view) setSubscriptionCompletion({ ...completion, result: { state: 'failed', reason: 'link_failed' } });
    } finally {
      if (alive.current && subscriptionView.current === view) { subscriptionInFlight.current = false; setSubscriptionBusy(false); setSubscriptionAction(null); }
    }
  }

  async function prepareDiscoveredConfiguration(item: ComputeScanItem) {
    if (discoveryInFlight.current || subscriptionInFlight.current) return;
    if (!trustedAuthority || !item.discovery) {
      setDiscoveryError('compute.discovery_not_importable');
      return;
    }
    const view = subscriptionView.current;
    const generation = ++discoveryGeneration.current;
    subscriptionAttempt.current += 1;
    discoveryInFlight.current = true;
    setSelectedSubscription(null);
    setSelectedDiscovery(item);
    setPreparedDiscovery(null);
    setDiscoverySelections([]);
    setDiscoveryError('');
    setSubscriptionNotice('');
    setDiscoveryAction('preparing');
    try {
      const candidate = await invoke<ComputeCandidateView>('prepare_discovered_model_connection', {
        discovery: item.discovery,
      });
      if (!alive.current || subscriptionView.current !== view || discoveryGeneration.current !== generation) return;
      setPreparedDiscovery(candidate);
      setDiscoverySelections(candidate.models.filter(model => model.selectable).map(model => model.model_ref));
    } catch (cause) {
      if (alive.current && subscriptionView.current === view && discoveryGeneration.current === generation) {
        setDiscoveryError(failureCode(cause));
      }
    } finally {
      if (alive.current && subscriptionView.current === view && discoveryGeneration.current === generation) {
        discoveryInFlight.current = false;
        setDiscoveryAction(null);
      }
    }
  }

  function returnToScanList() {
    discoveryGeneration.current += 1;
    discoveryInFlight.current = false;
    setSelectedDiscovery(null);
    setPreparedDiscovery(null);
    setDiscoverySelections([]);
    setDiscoveryAction(null);
    setDiscoveryError('');
  }

  function rescanDevice() {
    returnToScanList();
    setSelectedSubscription(null);
    setSubscriptionError(null);
    void refreshSubscriptions();
  }

  function toggleDiscoveryModel(modelRef: string) {
    setDiscoverySelections(current => current.includes(modelRef)
      ? current.filter(item => item !== modelRef)
      : [...current, modelRef]);
  }

  async function saveDiscoveredConfiguration() {
    if (!trustedAuthority || !preparedDiscovery || discoveryFailureNeedsRescan || discoveryInFlight.current || subscriptionInFlight.current) return;
    const selectable = new Set(preparedDiscovery.models.filter(model => model.selectable).map(model => model.model_ref));
    const selectedModelRefs = discoverySelections.filter(modelRef => selectable.has(modelRef));
    if (!selectedModelRefs.length || preparedDiscovery.fact_state !== 'complete'
      || ['missing', 'unavailable'].includes(preparedDiscovery.input_state)) return;
    const view = subscriptionView.current;
    const generation = discoveryGeneration.current;
    discoveryInFlight.current = true;
    setDiscoveryAction('saving');
    setDiscoveryError('');
    try {
      const currentManagement = await invoke<ManagementSnapshot>('compute_management_snapshot');
      if (!alive.current || subscriptionView.current !== view || discoveryGeneration.current !== generation) return;
      setManagement(currentManagement);
      const change: ManagementChange = {
        schema: 'hiroute.compute-management-change/v2',
        subject: { kind: 'candidate', candidate: preparedDiscovery.candidate },
        expected_revisions: currentManagement.revisions,
        selected_model_refs: selectedModelRefs,
        intent: 'save_ready',
        key_edits: [],
      };
      const preview = await invoke<SavePreview>('preview_compute_save', { change });
      if (!alive.current || subscriptionView.current !== view || discoveryGeneration.current !== generation) return;
      let accepted: { operation: OperationReference };
      try {
        accepted = await invoke<{ operation: OperationReference }>('apply_compute_save', {
          request: {
            spec: preview.spec,
            accept_digest: preview.accept_digest,
            expected_revisions: preview.expected_revisions,
            idempotency_key: clientIdempotencyKey('discovered-model-save'),
          },
          language,
        });
      } catch (cause) {
        if (saveFailureDefinitelyPreAdmission(cause) || saveFailureDefinitelyPreAdmission(failureCode(cause))) throw cause;
        onRecoveryRefresh();
        if (alive.current && subscriptionView.current === view && discoveryGeneration.current === generation) closeScan();
        return;
      }
      onOperation(accepted.operation);
      let saved: ComputeSaveResult;
      try {
        saved = await invoke<ComputeSaveResult>('get_compute_save_result', { operation: accepted.operation });
      } catch {
        onRecoveryRefresh();
        if (alive.current && subscriptionView.current === view && discoveryGeneration.current === generation) closeScan();
        return;
      }
      if (saved.disposition === 'pending') {
        onRecoveryRefresh();
        if (alive.current && subscriptionView.current === view && discoveryGeneration.current === generation) closeScan();
        return;
      }
      if (!modelSaveCompleted(saved)) {
        if (alive.current && subscriptionView.current === view && discoveryGeneration.current === generation) setDiscoveryError(saved.reason || `COMPUTE_SAVE_${saved.disposition.toLocaleUpperCase()}`);
        onRecoveryRefresh();
        return;
      }
      onChanged();
      if (!alive.current || subscriptionView.current !== view || discoveryGeneration.current !== generation) return;
      await Promise.all([refreshManagement(), refreshSubscriptions()]);
      if (!alive.current || subscriptionView.current !== view || discoveryGeneration.current !== generation) return;
      setFocusedSource(saved.source_id ?? null);
      closeScan();
      setModelNotice(language === 'zh' ? '模型接入已保存。' : 'Model connection saved.');
    } catch (cause) {
      if (alive.current && subscriptionView.current === view && discoveryGeneration.current === generation) {
        setDiscoveryError(failureCode(cause));
      }
      onRecoveryRefresh();
    } finally {
      if (alive.current && subscriptionView.current === view && discoveryGeneration.current === generation) {
        discoveryInFlight.current = false;
        setDiscoveryAction(null);
      }
    }
  }

  useEffect(() => {
    alive.current = true;
    void Promise.all([refreshManagement(), ...(scanWorkstationOnMount ? [refreshSubscriptions(), recoverSubscriptionCheck()] : [])]);
    return () => {
      alive.current = false;
      managementRequest.current += 1;
      subscriptionView.current += 1;
      subscriptionAttempt.current += 1;
      subscriptionScan.current += 1;
      subscriptionInFlight.current = false;
      discoveryInFlight.current = false;
      if (workstationModelTools && subscriptionTouched.current) void invoke('close_subscription_check')
        .catch(() => undefined)
        .finally(onRecoveryRefresh);
    };
  }, []);

  useEffect(() => {
    const previous = wasActive.current;
    wasActive.current = active;
    if (previous && !active && workstationModelTools) {
      closeSubscriptionView();
    } else if (!previous && active) {
      void Promise.all([refreshManagement(), ...(scanWorkstationOnMount ? [refreshSubscriptions(), recoverSubscriptionCheck()] : [])]);
    }
  }, [active]);

  useEffect(() => { if (refreshVersion > 0) void refreshManagement(); }, [refreshVersion]);

  useEffect(() => {
    if (!startScanning || !canOpenAdd || !active || scanResumed.current) return;
    scanResumed.current = true;
    setAdding(true);
    setAddStage('scan');
  }, [canOpenAdd, startScanning, active]);

  const backend = useMemo(() => modelConnectionBackend(language), [language]);
  const savedDirectBackend = useMemo(() => modelConnectionBackend(language, true), [language]);
  const hasRegisteredSources = Boolean(management?.sources.some(source => source.provenance === 'registered'));
  useEffect(() => {
    if (!active || workstationModelTools || !trustedAuthority || !hasRegisteredSources) return;
    let current = true;
    setRegisteredOptionsLoading(true);
    setRegisteredOptionsError('');
    void backend.listConnectionOptions().then(options => { if (current) setRegisteredOptions(options); })
      .catch(cause => {
        if (current) {
          setRegisteredOptions(null);
          setRegisteredOptionsError(failureCode(cause));
        }
      })
      .finally(() => { if (current) setRegisteredOptionsLoading(false); });
    return () => { current = false; };
  }, [active, hasRegisteredSources, registeredOptionsRetry, workstationModelTools, trustedAuthority, backend]);

  function supportsSavedDirect(snapshot: ManagementSnapshot, source: ManagedSource) {
    if (snapshot.source_network_modes?.[source.source_id] !== 'direct'
      || source.connection_identity?.access_kind === 'subscription'
      || !source.actions.includes('recheck') || !source.models.length) return false;
    if (source.provenance === 'user_configured') return true;
    return source.provenance === 'registered' && Boolean(registeredOptions?.options.some(option =>
      option.connection_option_id === source.connection_identity?.connection_option_id
      && option.registered_check_available && option.origin !== 'agent_subscription'
      && option.billing_class !== 'subscription'));
  }
  const subscriptionApi = useSubscriptionApi({ language, mutable: trustedAuthority && workstationModelTools,
    onOperation, onRefresh: refreshManagement, onUncertain: onRecoveryRefresh });

  function discardProtectedInputs() {
    const inputs = protectedInputs.current.splice(0);
    for (const input of inputs) {
      void backend.releaseProtectedInput(input).catch(() => undefined);
    }
  }

  const readKeyMasks = useMemo(() => (source: ManagedSource) => invoke<import('../features/models/types').KeyMasks>(
    'compute_key_masks', { query: { source_id: source.source_id, expected_source_revision: source.revision } },
  ), []);

  async function prepareKeyInput(sourceId: string, input: ProtectedKeyInput) {
    const registration = await invoke<ProtectedInputRegistration & { key_id: string }>(
      'register_protected_model_input', { secret: input.value, sourceId },
    );
    protectedInputs.current.push(registration.input_candidate);
    return registration;
  }

  async function applyExisting(preview: SavePreview): Promise<'saved' | 'uncertain'> {
    const request: ComputeConnectionApplyRequest = {
      spec: preview.spec as ComputeConnectionApplyRequest['spec'],
      accept_digest: preview.accept_digest as ComputeConnectionApplyRequest['accept_digest'],
      expected_revisions: preview.expected_revisions,
      idempotency_key: clientIdempotencyKey('model-save'),
    };
    let accepted: Awaited<ReturnType<ModelConnectionBackend['applyComputeSave']>>;
    try {
      accepted = await backend.applyComputeSave(request);
    } catch (cause) {
      if (saveFailureDefinitelyPreAdmission(cause) || saveFailureDefinitelyPreAdmission(failureCode(cause))) throw cause;
      // Native recovery now owns any protected inputs that may have crossed the
      // admission boundary. Closing prevents a retry with a fresh idempotency key.
      protectedInputs.current = [];
      onRecoveryRefresh();
      return 'uncertain';
    }
    protectedInputs.current = [];
    onOperation(accepted.operation);
    let result: ComputeSaveResult;
    try {
      result = await backend.getComputeSaveResult(accepted.operation);
    } catch {
      onRecoveryRefresh();
      return 'uncertain';
    }
    if (result.disposition === 'pending') {
      onRecoveryRefresh();
      return 'uncertain';
    }
    if (!modelSaveCompleted(result)) {
      throw { code: result.reason || `COMPUTE_SAVE_${result.disposition.toLocaleUpperCase()}` };
    }
    onChanged();
    return 'saved';
  }

  async function recheckSavedSource(
    renderedSource: ManagedSource,
    checkId: string,
    editRevision: number,
    continueCheck: (stage?: 'saving') => boolean,
    onEvidence: (evidence: ConnectionCheckEvidence) => void,
  ): Promise<'saved' | 'unverified' | 'uncertain'> {
    if (!trustedAuthority) throw { code: 'TRUSTED_AUTHORITY_UNAVAILABLE' };
    const current = await invoke<ManagementSnapshot>('compute_management_snapshot');
    if (!continueCheck()) return 'uncertain';
    const source = current.sources.find(item => item.source_id === renderedSource.source_id);
    if (!workstationModelTools && (!source || source.revision !== renderedSource.revision)) throw { code: 'SOURCE_CHANGED' };
    if (!source || !source.actions.includes('recheck')) throw { code: 'RECHECK_CONTEXT_UNAVAILABLE' };
    let directEdit: { policy: { mode: 'direct' }; expected_network_revision: number } | null = null;
    if (!workstationModelTools) {
      if (!supportsSavedDirect(current, source)) throw { code: 'SAVED_NATIVE_DIRECT_REQUIRED' };
      const network = await readSavedNativeNetwork(source.source_id, source.revision);
      if (!continueCheck()) return 'uncertain';
      if (network.policy.mode !== 'direct') throw { code: 'SAVED_NATIVE_DIRECT_REQUIRED' };
      directEdit = { policy: network.policy, expected_network_revision: network.network_revision };
    }
    const checked = await checkSavedNativeConnection({
      source_id: source.source_id,
      expected_source_revision: source.revision,
      edit_revision: editRevision,
      check_id: checkId,
    }, directEdit);
    if (!continueCheck()) return 'uncertain';
    if (!checkMatches(checked, { candidateRef: null, editRevision, checkId })) {
      throw { code: 'CHECK_CORRELATION_MISMATCH' };
    }
    if (!workstationModelTools) onEvidence(connectionCheckEvidence(checked));
    if (checked.failure && checked.failure.phase !== 'directory') throw { code: 'NATIVE_NETWORK_FAILED', networkFailure: checked.failure };
    if (directEdit) {
      const failure = savedDirectCheckError(checked, source.source_id, directEdit);
      if (failure) throw { code: failure };
    } else {
      if (checked.reachability === 'transport_failed') throw { code: 'MODEL_CONNECTION_TRANSPORT_FAILED' };
      if (checked.authentication === 'rejected') throw { code: 'MODEL_CONNECTION_AUTHENTICATION_REJECTED' };
      if (checked.directory === 'empty') throw { code: 'MODEL_DIRECTORY_EMPTY' };
      if (checked.directory === 'unavailable' || checked.directory === 'invalid') throw { code: 'MODEL_DIRECTORY_UNAVAILABLE' };
    }
    const selectedModelRefs = directEdit ? savedModelRefsForCheck(source, checked) : source.models.map(model => model.model_ref);
    const selectable = new Set(checked.candidate.models.filter(model => model.selectable).map(model => model.model_ref));
    if (!selectedModelRefs?.length || (!directEdit && selectedModelRefs.some(ref => !selectable.has(ref)))) {
      throw { code: 'SAVED_MODEL_SELECTION_CHANGED' };
    }
    const change: ComputeManagementChange = {
      schema: 'hiroute.compute-management-change/v2',
      subject: { kind: 'candidate', candidate: checked.candidate.candidate },
      expected_revisions: current.revisions,
      selected_model_refs: selectedModelRefs,
      intent: source.state === 'disabled' ? 'save_disabled' : 'save_ready',
      key_edits: [],
      validation: checked.candidate.validation,
    };
    const preview = directEdit
      ? await savedDirectBackend.previewComputeSave(change, directEdit)
      : await invoke<SavePreview>('preview_compute_save', { change });
    if (!continueCheck('saving')) return 'uncertain';
    const outcome = await applyExisting(preview);
    if (outcome !== 'uncertain') await refreshManagement();
    if (directEdit && outcome === 'saved' && (checked.reachability === 'not_run' || checked.authentication === 'unknown' || checked.authentication === 'not_run')) return 'unverified';
    return outcome;
  }

  const savedDirectEdit = reconnectSnapshot?.direct && !appendManual ? reconnectSnapshot : null;
  const modelEdit = reconnectSnapshot?.modelEdit;
  const editingModel = modelEdit && reconnectSnapshot?.source.models.find(model => model.binding_id === modelEdit.bindingId);
  function closeConnectionForm() {
    setAdding(false);
    setAddStage('choose');
    setAddNotice('');
    setReconnectSnapshot(null);
    setAppendingSource(null);
    setAppendManual(false);
    if (savedDirectEdit) void refreshManagement();
  }
  function backConnectionForm() {
    if (reconnectingFrom || appendManual) {
      closeConnectionForm();
      return;
    }
    setAddStage('choose');
    setAddNotice('');
  }
  const connectionForm = adding && addStage === 'api' && (management || !workstationModelTools) ? <ModelConnectionForm
        key={initialDraft.current.lineage_ref}
        language={language}
        mutable={trustedAuthority && Boolean(management) && (workstationModelTools || !initialDraft.current.existing_source_id || Boolean(savedDirectEdit))}
        directOnly={!workstationModelTools}
        savedDirect={Boolean(savedDirectEdit)}
        modelEdit={editingModel && reconnectSnapshot ? {
          clientId: editingModel.binding_id,
          onNewConnection: trustedAuthority && management ? () => { openConnection('custom'); setAdding(true); } : undefined,
          onEditPrice: modelEdit?.pricing ? () => openPrice(reconnectSnapshot.source, editingModel) : undefined,
        } : undefined}
        initialDraft={initialDraft.current}
        existingNames={management?.sources.filter(source => source.source_id !== initialDraft.current.existing_source_id).map(source => source.display_name)}
        savedSource={savedDirectEdit?.source ?? management?.sources.find(source => source.source_id === initialDraft.current.existing_source_id)}
        savedNetworkMode={reconnectingFrom ? management?.source_network_modes?.[reconnectingFrom] : undefined}
        appendTo={appendManual ? appendingSource ?? undefined : undefined}
        expectedRevisions={savedDirectEdit?.revisions ?? management?.revisions}
        backend={savedDirectEdit ? savedDirectBackend : backend}
        onBack={backConnectionForm}
        onCancel={closeConnectionForm}
        onSaveAccepted={onOperation}
        onSaveResult={(result: ComputeSaveResult) => {
          if (modelSaveCompleted(result)) {
            if (!editingModel) setFocusedSource(result.source_id ?? null);
            setAdding(false);
            setAddStage('choose');
            if (editingModel) setModelNotice(language === 'zh' ? '模型设置已保存，原有绑定保持不变。' : 'Model settings saved. Existing bindings are retained.');
            else if (reconnectingFrom) setModelNotice(language === 'zh'
              ? '接入配置已保存，原有模型绑定保持不变。'
              : 'Connection settings saved. Existing model bindings are retained.');
            setReconnectSnapshot(null);
            setAppendingSource(null);
            setAppendManual(false);
            requestAnimationFrame(() => addButton.current?.focus());
          }
          void refreshManagement();
          if (!savedDirectEdit || modelSaveCompleted(result)) onChanged();
        }}
        onSaveUncertain={() => {
          if (savedDirectEdit) setModelNotice(language === 'zh' ? '保存结果待确认，请查看原操作的状态。' : 'Save result is pending confirmation. Check the status of the original operation.');
          onRecoveryRefresh();
        }}
        restoreFocus={() => addButton.current?.focus()}
      /> : null;

  const text = language === 'zh'
    ? {
        title: '模型', detail: '管理已连接的模型与接入',
        add: '添加模型', loading: '正在读取模型来源…',
      }
    : {
        title: 'Models', detail: 'Manage connected models and connections',
        add: 'Add models', loading: 'Reading model sources…',
      };

  function openAdd() {
    if (!canOpenAdd) return;
    void requestEditorReplacement('models').then(allowed => {
      if (!allowed) return;
      setAddNotice('');
      setReconnectSnapshot(null);
      setAppendingSource(null);
      setAppendManual(false);
      setAddStage('choose');
      setAdding(true);
    });
  }

  function openConnection(kind: 'known' | 'custom' | 'free') {
    if (!canOpenConnection) return;
    setReconnectSnapshot(null);
    setAppendingSource(null);
    setAppendManual(false);
    initialDraft.current = newModelConnectionDraft(kind);
    setAddNotice('');
    setAddStage('api');
  }

  async function appendModels(source: ManagedSource) {
    if (!canOpenAdd || !await requestEditorReplacement('models')) return;
    setAppendingSource(source); setAppendManual(false); setAdding(false);
    if (workstationModelTools && source.provenance === 'connector_owned') {
      subscriptionTouched.current = true;
      setRepairingSubscriptionSource(null); setSelectedSubscription(null);
      setAddStage('scan'); setAdding(true); setSubscriptionLoading(true);
      try {
        const result = await invoke<SubscriptionScanResult>('compute_subscriptions', {
          sourceId: source.source_id, expectedSourceRevision: source.revision,
        });
        if (!alive.current) return;
        const candidate = result.candidates.find(item => item.existing_source_id === source.source_id);
        if (!candidate) throw { code: 'SUBSCRIPTION_NOT_FOUND' };
        openSubscription(candidate);
      } catch (cause) { if (alive.current) setSubscriptionError({ code: failureCode(cause), phase: 'scan' }); }
      finally { if (alive.current) setSubscriptionLoading(false); }
    }
  }

  useEffect(() => {
    if (!startAppending || appendStarted.current || !initialSourceId || !management || !canOpenAdd) return;
    const source = management.sources.find(item => item.source_id === initialSourceId && (!workstationModelTools || item.actions.includes('append_models')));
    if (source) { appendStarted.current = true; void appendModels(source); }
  }, [startAppending, initialSourceId, management, canOpenAdd, workstationModelTools]);

  async function loadAppendModels(source: ManagedSource) {
    const current = await invoke<ManagementSnapshot>('compute_management_snapshot');
    if (!current.sources.some(item => item.source_id === source.source_id && item.revision === source.revision)) throw { code: 'SOURCE_CHANGED' };
    const checkId = `append/${randomId()}`;
    const checked = await checkSavedNativeConnection({
      source_id: source.source_id, expected_source_revision: source.revision, edit_revision: 1, check_id: checkId,
    });
    if (checked.failure && checked.failure.phase !== 'directory') throw { code: 'NATIVE_NETWORK_FAILED', networkFailure: checked.failure };
    if (!checkMatches(checked, { candidateRef: null, editRevision: 1, checkId }) || checked.reachability === 'transport_failed' || checked.authentication === 'rejected') throw { code: 'MODEL_CONNECTION_FAILED' };
    return { checked, revisions: current.revisions };
  }

  function canReviewEndpoints(source: ManagedSource) {
    return source.provenance === 'user_configured' || (!workstationModelTools && source.provenance === 'registered');
  }

  function reconnectSource(source: ManagedSource, forAppend = false, modelEdit?: { bindingId: string; pricing: boolean }) {
    if (!canOpenAdd || !canReviewEndpoints(source) || !management) return;
    const draft = newModelConnectionDraft('custom');
    initialDraft.current = {
      ...draft,
      display_name: source.display_name,
      existing_source_id: source.source_id,
      expected_source_revision: source.revision,
      ...savedSourceConnectionFields(source),
      models: source.models.map(model => ({
        client_id: modelEdit ? model.binding_id : randomId(), upstream_model_id: model.upstream_model_id,
        display_name: model.display_name, catalog_configuration_id: null,
        membership: 'user_declared' as const,
        capabilities: model.capabilities ?? blankModel(model.upstream_model_id, model.display_name).capabilities,
      })),
    };
    const direct = !workstationModelTools && trustedAuthority && !forAppend && supportsSavedDirect(management, source)
      && (!modelEdit || source.provenance === 'registered' || canEditSavedDeclarations(source));
    setReconnectSnapshot({ source, modelEdit, revisions: management.revisions, direct });
    setAppendManual(forAppend);
    if (!forAppend) setAppendingSource(null);
    setAdding(true);
    setAddStage('api');
  }

  function openPrice(source: ManagedSource, model: ManagedModel) {
    const contexts: PriceContext[] = (model.presentation?.price_contexts ?? []).map(item => ({
      target_locator: { kind: 'binding', binding_id: model.binding_id },
      currency: item.currency,
      valuation_kind: item.valuation_kind,
    }));
    if (!contexts.length) return;
    setModelNotice('');
    setPriceTarget({
      source,
      model,
      contexts,
      // GetEffectivePrices returns the exact edit context, including a real
      // server-observed zero revision when no override exists yet.
      writable: true,
    });
  }

  const hasSources = Boolean(management?.sources.length);
  const appendableSources = management?.sources ?? [];
  const savedSubscriptions = workstationModelTools ? [] : appendableSources.filter(source =>
    source.connection_identity?.access_kind === 'subscription' || isLinkedSubscription(source));
  const repairingSource = repairingSubscriptionSource
    ? management?.sources.find(source => source.source_id === repairingSubscriptionSource) ?? null
    : null;
  const repairingSelectedSubscription = Boolean(repairingSource
    && selectedSubscription?.existing_source_id === repairingSource.source_id);
  const selectedSubscriptionCheck = selectedSubscription
    ? subscriptionChecks[selectedSubscription.candidate.candidate_ref]
    : undefined;
  const validatedSubscription = selectedSubscription
    ? validatedSubscriptionCandidate(selectedSubscription, selectedSubscriptionCheck)
    : null;
  const effectiveSubscription = validatedSubscription ?? selectedSubscription;
  const selectableSubscriptionModels = effectiveSubscription?.models.filter(model => model.selectable) ?? [];
  const selectedSubscriptionModels = new Set(effectiveSubscription
    ? (subscriptionSelections[effectiveSubscription.candidate.candidate_ref]
      ?? (repairingSelectedSubscription
        ? repairingSource?.models.map(model => model.model_ref) ?? []
        : selectableSubscriptionModels.map(model => model.model_ref)))
    : []);
  const savedSubscriptionSource = management?.sources.find(source => source.source_id === selectedSubscription?.existing_source_id);
  const subscriptionModels = effectiveSubscription
    ? selectionRows(effectiveSubscription, selectedSubscriptionModels, savedSubscriptionSource?.models)
    : [];
  const subscriptionChecking = subscriptionAction === 'checking';
  const subscriptionWorking = subscriptionLoading || subscriptionChecking || subscriptionAction === 'saving';
  const subscriptionReady = Boolean(validatedSubscription);
  const selectableDiscoveryModels = preparedDiscovery?.models.filter(model => model.selectable) ?? [];
  const selectedDiscoveryModels = new Set(discoverySelections);
  const discoveryReady = Boolean(preparedDiscovery
    && preparedDiscovery.fact_state === 'complete'
    && !['missing', 'unavailable'].includes(preparedDiscovery.input_state)
    && selectableDiscoveryModels.length
    && discoverySelections.length);

  function toggleSubscriptionModel(modelRef: string) {
    if (!effectiveSubscription || repairingSelectedSubscription || appendingSource?.models.some(model => model.model_ref === modelRef)) return;
    const next = new Set(selectedSubscriptionModels);
    if (next.has(modelRef)) next.delete(modelRef); else next.add(modelRef);
    setSubscriptionSelections(current => ({
      ...current,
      [effectiveSubscription.candidate.candidate_ref]: [...next],
    }));
    setSubscriptionError(null);
  }

  function openSubscription(candidate: SubscriptionCandidate) {
    returnToScanList();
    setSelectedSubscription(candidate);
    const savedSource = management?.sources.find(source => source.source_id === candidate.existing_source_id);
    if (savedSource) {
      setSubscriptionSelections(current => ({
        ...current,
        [candidate.candidate.candidate_ref]: savedSource.models.map(model => model.model_ref),
      }));
    }
    setSubscriptionError(null);
    setSubscriptionNotice('');
  }

  function repairSubscription(sourceId: string) {
    if (!trustedAuthority) return;
    setSelectedSubscription(null);
    setRepairingSubscriptionSource(sourceId);
    setSubscriptionError(null);
    setSubscriptionNotice('');
    const source = management?.sources.find(item => item.source_id === sourceId);
    const mode = management?.subscription_modes?.find(item => item.source_id === sourceId && item.source_revision === source?.revision)?.mode;
    setAddStage(mode === 'cpa_managed' ? 'subscription-login' : 'scan');
    setAdding(true);
    void Promise.all([refreshSubscriptions(), recoverSubscriptionCheck()]);
  }

  function viewConnectedSubscription(candidate: SubscriptionCandidate) {
    if (candidate.existing_source_id) setFocusedSource(candidate.existing_source_id);
    setAdding(false);
    closeSubscriptionView();
  }

  function closeScan() {
    setEditingSubscriptionProxy(false);
    setAppendingSource(null);
    setAppendManual(false);
    setAdding(false);
    closeSubscriptionView();
    requestAnimationFrame(() => addButton.current?.focus());
  }

  function cancelSubscriptionProxy() {
    setEditingSubscriptionProxy(false);
    requestAnimationFrame(() => proxyButton.current?.focus());
  }

  const subscriptionSaving = subscriptionAction === 'saving';
  const discoverySaving = discoveryAction === 'saving';
  const scanWorking = workstationModelTools && (subscriptionWorking || discoveryAction !== null);
  const discoveryFailureNeedsRescan = ['compute.discovery_changed', 'compute.discovery_unavailable', 'revision_conflict', 'application.error.revision_conflict', 'change_preview_stale', 'application.error.change_preview_stale']
    .includes(discoveryError.toLocaleLowerCase());
  const discoveryFailureCanRetry = Boolean(discoveryError
    && !['compute.discovery_not_importable', 'registered_option_unavailable'].includes(discoveryError.toLocaleLowerCase()));
  const repairSelectionValid = repairingSelectedSubscription && canSaveRepair(effectiveSubscription, repairingSource, selectedSubscriptionModels);
  const scanFooter = !workstationModelTools
    ? <><button type="button" className="btn" onClick={() => setAddStage('choose')}>{language === 'zh' ? '返回' : 'Back'}</button><button type="button" className="btn btn-primary" disabled>{language === 'zh' ? '扫描本机' : 'Scan this device'}</button></>
    : scanWorking
    ? <button type="button" className="btn" disabled={subscriptionSaving || discoverySaving} onClick={closeScan}>{subscriptionSaving || discoverySaving
      ? (language === 'zh' ? '正在保存…' : 'Saving…')
      : subscriptionChecking
        ? (language === 'zh' ? '取消检查' : 'Cancel check')
        : (language === 'zh' ? '关闭' : 'Close')}</button>
    : subscriptionCompletion
      ? <><button type="button" className="btn" onClick={closeScan}>{language === 'zh' ? '稍后完成 API' : 'Finish API later'}</button><button type="button" className="btn btn-primary" disabled={!trustedAuthority} onClick={() => void finishSubscriptionApi()}>{subscriptionCompletion.result?.state === 'pending' ? (language === 'zh' ? '刷新 API 结果' : 'Refresh API result') : (language === 'zh' ? '完成 API 设置' : 'Complete API setup')}</button></>
      : selectedDiscovery
      ? <>
          <button type="button" className="btn" onClick={returnToScanList}>{language === 'zh' ? '返回' : 'Back'}</button>
          {discoveryFailureNeedsRescan
            ? <button type="button" className="btn btn-primary" disabled={!trustedAuthority} onClick={rescanDevice}>{language === 'zh' ? '重新扫描' : 'Scan again'}</button>
            : preparedDiscovery
            ? <button type="button" className="btn btn-primary" disabled={!trustedAuthority || !discoveryReady} onClick={() => void saveDiscoveredConfiguration()}>{language === 'zh' ? '保存接入' : 'Save connection'}</button>
            : discoveryFailureCanRetry && <button type="button" className="btn btn-primary" disabled={!trustedAuthority} onClick={() => discoveryFailureNeedsRescan ? rescanDevice() : void prepareDiscoveredConfiguration(selectedDiscovery)}>{discoveryFailureNeedsRescan ? (language === 'zh' ? '重新扫描' : 'Scan again') : (language === 'zh' ? '重试' : 'Try again')}</button>}
        </>
      : !selectedSubscription
      ? <>
          <button type="button" className="btn" onClick={closeScan}>{language === 'zh' ? '完成' : 'Done'}</button>
          {(subscriptionError?.phase === 'scan' || computeScanError || subscriptionDiscoveryState === 'runtime_unavailable') && <button type="button" className="btn btn-primary" onClick={rescanDevice}>{language === 'zh' ? '重新扫描' : 'Scan again'}</button>}
        </>
      : <>
          <button type="button" className="btn" onClick={rescanDevice}>{language === 'zh' ? '返回' : 'Back'}</button>
          {subscriptionReady
            ? <button type="button" className="btn btn-primary" disabled={!trustedAuthority || subscriptionBusy || !effectiveSubscription || (repairingSelectedSubscription ? !repairSelectionValid : !canSaveSubscription(effectiveSubscription, true, selectedSubscriptionModels))} onClick={() => effectiveSubscription && void saveSubscription({ candidate: effectiveSubscription.candidate, validation: effectiveSubscription.validation, selected_model_refs: [...selectedSubscriptionModels], intent: saveIntent(true) })}>{repairingSelectedSubscription ? (language === 'zh' ? '更新订阅' : 'Update subscription') : (language === 'zh' ? '保存并接入' : 'Save and connect')}</button>
            : selectedSubscriptionCheck?.status === 'checking'
              ? <button type="button" className="btn btn-primary" disabled={subscriptionBusy} onClick={() => void recoverSubscriptionCheck()}>{language === 'zh' ? '重新查询检查结果' : 'Retry check status'}</button>
              : <button type="button" className="btn btn-primary" disabled={!trustedAuthority || subscriptionBusy || !selectedSubscription} onClick={() => selectedSubscription && void checkSubscription(selectedSubscription.candidate)}>{language === 'zh' ? '检查订阅' : 'Check subscription'}</button>}
        </>;

  const SubscriptionProxy = workstationModelTools ? SubscriptionProxySettings : SubscriptionProxyReview;

  return <ProductPage
    title={text.title}
    tabs={tabs}
    subtitle={text.detail}
    flush
    className="hr-models-page"
    actions={hasSources || (!workstationModelTools && !management) ? <button ref={addButton} className="btn btn-primary" disabled={!canOpenAdd || (workstationModelTools && loading)} onClick={openAdd}><UiIcon name="plus" />{text.add}</button> : undefined}
  >
    {connectionForm}
    {priceTarget && <PriceEditor
      modelName={priceTarget.model.display_name}
      sourceName={priceTarget.source.display_name}
      contexts={priceTarget.contexts}
      language={language}
      writable={priceTarget.writable && trustedAuthority}
      onRefresh={async () => { await refreshManagement(); onChanged(); }}
      onOperation={(outcome: PriceOutcome) => { if (outcome.operation) onOperation(outcome.operation); }}
      onClose={() => setPriceTarget(null)}
      onSaved={() => {
        // Each binding keeps its token when another price save completes.
        const key = JSON.stringify([priceTarget.source.source_id, priceTarget.model.binding_id]);
        setPriceRefresh(current => {
          const next = new Map(current);
          next.set(key, (next.get(key) ?? 0) + 1);
          return next;
        });
        setPriceTarget(null);
        setModelNotice(language === 'zh' ? '价格已保存。' : 'Pricing saved.');
      }}
    />}
    <Dialog
      open={adding && addStage === 'choose'}
      title={text.add}
      description={language === 'zh' ? '连接你已有的模型资源' : 'Connect your existing model resources'}
      closeLabel={language === 'zh' ? '关闭添加模型' : 'Close add models'}
      onClose={closeConnectionForm}
    >
      <div className="v3-add-choices">
        {(!workstationModelTools || !!appendableSources.length) && <button className="add-choice" type="button" disabled={!canOpenAdd} onClick={() => setAddStage('existing')}><span className="choice-icon"><UiIcon name="plus" /></span><div><strong>{language === 'zh' ? '向已有接入添加模型' : 'Add models to an existing connection'}</strong><span>{language === 'zh' ? '复用已保存的端点和凭据' : 'Reuse saved endpoints and credentials'}</span></div><UiIcon name="chevronRight" /></button>}
        <button data-autofocus className="add-choice" type="button" disabled={!canOpenConnection} onClick={() => openConnection('known')}>
          <span className="choice-icon"><UiIcon name="plug" /></span>
          <div><strong>{language === 'zh' ? '新建 API 接入' : 'New API connection'}</strong><span>{language === 'zh' ? '从模板开始，使用独立的名称、端点和凭据' : 'Start from a template with a separate name, endpoints and credentials'}</span></div>
          <UiIcon name="chevronRight" />
        </button>
        <button className="add-choice" type="button" disabled={!canOpenAdd} onClick={() => setAddStage('subscription-login')}>
          <span className="choice-icon"><UiIcon name="plug" /></span>
          <div><strong>{language === 'zh' ? '连接订阅' : 'Connect subscription'}</strong><span>{language === 'zh' ? '独立登录 Codex / Claude Code，自动刷新登录凭据' : 'Sign in independently to Codex / Claude Code with automatic credential refresh'}</span></div>
          <UiIcon name="chevronRight" />
        </button>
        <button className="add-choice" type="button" disabled={!canOpenAdd} onClick={() => { returnToScanList(); setSelectedSubscription(null); setRepairingSubscriptionSource(null); setSubscriptionNotice(''); setAddStage('scan'); if (workstationModelTools) void Promise.all([refreshSubscriptions(), recoverSubscriptionCheck()]); }}>
          <span className="choice-icon"><UiIcon name="scan" /></span>
          <div><strong>{language === 'zh' ? '扫描本机' : 'Scan this device'}</strong><span>{language === 'zh' ? '发现已有的 Agent、Codex / Claude Code 订阅和模型配置' : 'Find local agents, Codex / Claude Code subscriptions, and model configurations'}</span></div>
          <UiIcon name="chevronRight" />
        </button>
        <button className="add-choice" type="button" disabled={!canOpenConnection} onClick={() => openConnection('free')}>
          <span className="choice-icon"><UiIcon name="sparkles" /></span><div><strong>{language === 'zh' ? '浏览免费模型' : 'Browse free models'}</strong><span>{language === 'zh' ? '查看免费条件和获取 Key 指引' : 'Explore free conditions and API key guides'}</span></div><UiIcon name="chevronRight" />
        </button>
      </div>
      <Disclosure className="oc-advanced" label={language === 'zh' ? '高级接入' : 'Advanced connection'} language={language}><p className="oc-meta">{language === 'zh' ? '使用自己的兼容服务；未知模型需要补充能力信息。' : 'Use a compatible endpoint. Unknown models require capability details.'}</p><button className="btn" type="button" disabled={!canOpenConnection} onClick={() => openConnection('custom')}>{language === 'zh' ? '自定义 API' : 'Custom API'}</button></Disclosure>
      {addNotice && <div className="callout" role="status">{addNotice}</div>}
    </Dialog>
    <Dialog open={adding && addStage === 'existing'} title={language === 'zh' ? '选择已有接入' : 'Choose a connection'} closeLabel={language === 'zh' ? '关闭' : 'Close'} onClose={closeConnectionForm}>
      {!workstationModelTools && <p className="field-help">{language === 'zh' ? '可查看已保存的接入。此管理服务暂不支持从这些接入读取或追加模型。' : 'Review saved connections here. This management service cannot read additional models from those connections or append them.'}</p>}
      {!appendableSources.length && <p role="status">{loading ? text.loading : error ? managementLoadFailureCopy(error, language).detail : language === 'zh' ? '还没有已保存的接入。' : 'There are no saved connections yet.'}</p>}
      <div className="v3-add-choices">{appendableSources.map(source => <button className="add-choice" type="button" key={source.source_id} disabled={workstationModelTools && !trustedAuthority} onClick={() => void appendModels(source)}><div><strong>{source.display_name}</strong><span>{source.connection_identity?.product_label ?? source.provenance} · {source.models.length} {language === 'zh' ? '个模型' : 'models'}</span></div><UiIcon name="chevronRight" /></button>)}</div>
    </Dialog>
    {appendingSource && (!workstationModelTools || appendingSource.provenance !== 'connector_owned') && !appendManual && <AppendConnectionModels source={appendingSource} language={language} mutable={trustedAuthority} networkMode={management?.source_network_modes?.[appendingSource.source_id]} onLoad={workstationModelTools ? loadAppendModels : undefined} onPreview={change => invoke<SavePreview>('preview_compute_save', { change })} onApply={applyExisting} onRefresh={refreshManagement} onClose={closeConnectionForm} onManual={canReviewEndpoints(appendingSource) ? currentSource => { setAppendingSource(currentSource); reconnectSource(currentSource, true); } : undefined} />}
    <Dialog open={adding && addStage === 'subscription-login'} title={language === 'zh' ? '连接订阅' : 'Connect subscription'} closeLabel={language === 'zh' ? '关闭订阅登录' : 'Close subscription sign-in'} onClose={() => setAdding(false)}>
      {adding && addStage === 'subscription-login' && <SubscriptionSignIn language={language} trustedAuthority={trustedAuthority} workstationModelTools={workstationModelTools}
        onReuseNative={() => { setAddStage('scan'); returnToScanList(); if (workstationModelTools) void Promise.all([refreshSubscriptions(), recoverSubscriptionCheck()]); }}
        onConnect={async candidateRef => {
          if (!workstationModelTools) return;
          const result = await invoke<SubscriptionScanResult>('compute_subscriptions');
          const candidate = result.candidates.find(item => item.candidate.candidate_ref === candidateRef.candidate_ref && item.candidate.candidate_revision === candidateRef.candidate_revision);
          if (!candidate) throw new Error('SUBSCRIPTION_LOGIN_STALE');
          setSubscriptionDiscoveryState(result.discovery_state);
          setSubscriptionLoading(false);
          setRepairingSubscriptionSource(current => repairSourceAfterLogin(current, candidate));
          openSubscription(candidate);
          setAddStage('scan');
        }} />}
    </Dialog>
    <SubscriptionProxy
      language={language}
      editing={adding && addStage === 'scan' && editingSubscriptionProxy}
      writable={trustedAuthority && workstationModelTools}
      onCancel={cancelSubscriptionProxy}
    >{({ panel, actions, saving }) => <Dialog open={adding && addStage === 'scan'}
      title={selectedSubscription ? (language === 'zh' ? '连接订阅' : 'Connect subscription') : (language === 'zh' ? '扫描本机' : 'Scan this device')}
      closeLabel={editingSubscriptionProxy ? (language === 'zh' ? '取消代理设置' : 'Cancel proxy settings') : subscriptionSaving || discoverySaving ? (language === 'zh' ? '正在保存' : 'Saving') : selectedSubscription ? (language === 'zh' ? '关闭订阅连接' : 'Close subscription connection') : (language === 'zh' ? '关闭扫描' : 'Close scan')}
      closeDisabled={saving || subscriptionSaving || discoverySaving} onClose={editingSubscriptionProxy ? cancelSubscriptionProxy : closeScan} footer={editingSubscriptionProxy ? actions : scanFooter}>
      {!workstationModelTools && <p className="field-help" role="status">{language === 'zh' ? '扫描由桌面端读取本机的 Agent、订阅登录和模型配置。企业控制台无法访问工作站，因此无法运行扫描。' : 'Desktop scans this device for agents, subscription sign-ins and model configurations. Enterprise Console cannot access the workstation to run a scan.'}</p>}
      <p className="oc-meta">{language === 'zh' ? '订阅连接需要代理？' : 'Need a proxy for subscriptions?'} <button ref={proxyButton} className="btn" type="button" aria-expanded={editingSubscriptionProxy} disabled={(workstationModelTools && !trustedAuthority) || scanWorking || editingSubscriptionProxy} onClick={() => setEditingSubscriptionProxy(true)}>{language === 'zh' ? '设置订阅连接代理' : 'Configure subscription proxy'}</button></p>
      {panel}
      <fieldset className="subscription-proxy-scan-content" disabled={editingSubscriptionProxy}>
      {!selectedDiscovery && !selectedSubscription && <Disclosure label={language === 'zh' ? '扫描 Hermes 配置' : 'Scan a Hermes profile'} language={language}>
        <form className="agent-form" data-hermes-source-scope onSubmit={event => {
          event.preventDefault();
          if (!workstationModelTools || !hermesScanRoot.trim().startsWith('/') || scanWorking) return;
          hermesScanTarget.current = { kind: 'hermes', config_root: hermesScanRoot.trim() };
          rescanDevice();
        }}>
          <HermesRootFields value={hermesScanRoot} onChange={setHermesScanRoot} language={language} disabled={!workstationModelTools || scanWorking} />
          <button className="btn" type="submit" disabled={!workstationModelTools || !trustedAuthority || scanWorking || !hermesScanRoot.trim().startsWith('/')}>{language === 'zh' ? '扫描此配置目录' : 'Scan this configuration directory'}</button>
          {hermesScanDiagnostic && <p className="field-help" role="status">{language === 'zh' ? '部分 Hermes 配置无法读取或导入；可用接入点仍会显示。请检查所选目录和原生凭据配置。' : 'Some Hermes configuration could not be read or imported. Available connection points remain visible; check the selected directory and native credential configuration.'}</p>}
        </form>
      </Disclosure>}
      {/* Keep the inline credential owner mounted while saving the subscription and API. */}
      {!workstationModelTools ? <div className="oc-scan-list">
        <h3 className="oc-section-label">{language === 'zh' ? '可复用的订阅' : 'Available subscriptions'}</h3>
        <p className="oc-meta">{language === 'zh' ? '本机订阅登录 · 未知' : 'Local subscription sign-ins · Unknown'}</p>
        <button type="button" className="btn" onClick={() => setAddStage('subscription-login')}>{language === 'zh' ? '连接订阅' : 'Connect subscription'}</button>
        <Disclosure language={language} label={language === 'zh' ? '订阅检查与模型选择' : 'Subscription check and model selection'}>
          <SubscriptionCheckReview language={language} />
        </Disclosure>
        {savedSubscriptions.map(source => <Disclosure key={source.source_id} language={language}
          label={`${language === 'zh' ? '已保存的订阅' : 'Saved subscription'} · ${source.display_name}`}>
          <SubscriptionCheckReview language={language} source={source} />
        </Disclosure>)}
        <Disclosure language={language} label={language === 'zh' ? '订阅与 API 设置' : 'Subscription and API setup'}>
          <label className="field"><span className="field-label">{language === 'zh' ? '订阅产品' : 'Subscription product'}</span>
            <select className="input" value={scanReviewProvider} onChange={event => {
              setScanReviewProvider(event.target.value === 'claude' ? 'claude' : 'codex'); setScanReviewApi('');
            }}><option value="codex">Codex</option><option value="claude">Claude Code</option></select>
          </label>
          <SubscriptionApiPicker key={scanReviewProvider} provider={scanReviewProvider}
            language={language} snapshot={management ?? undefined} mutable={false} workstationModelTools={false}
            value={scanReviewApi} onChange={setScanReviewApi} onAssociate={subscriptionApi.associate}
            onRefresh={refreshManagement} onOperation={onOperation} onUncertain={onRecoveryRefresh} />
        </Disclosure>
        <h3 className="oc-section-label">{language === 'zh' ? 'Agent 中的模型配置' : 'Model configurations in agents'}</h3>
        <p className="oc-meta">{language === 'zh' ? '本机模型配置 · 未知' : 'Local model configurations · Unknown'}</p>
        <h3 className="oc-section-label">{language === 'zh' ? '已发现的 Agent' : 'Detected agents'}</h3>
        <p className="oc-meta">{language === 'zh' ? '本机扫描结果 · 未知' : 'Local scan results · Unknown'}</p>
      </div>
      : scanWorking && !subscriptionSaving ? <div className="oc-status-row" role="status"><span className="oc-spinner" /><div className="row-main"><strong>{discoveryAction === 'preparing'
        ? (language === 'zh' ? '正在读取配置' : 'Reading configuration')
        : discoveryAction === 'saving'
          ? (language === 'zh' ? '正在保存接入' : 'Saving connection')
          : subscriptionLoading
            ? (language === 'zh' ? '正在扫描本机' : 'Scanning this device')
            : (language === 'zh' ? '正在检查订阅' : 'Checking subscription')}</strong><p>{discoveryAction === 'preparing'
          ? (language === 'zh' ? '只读取这项本机配置，不会改动 Agent。' : 'This only reads the local configuration and does not change the agent.')
          : (language === 'zh' ? '完成后会在这里更新状态。' : 'The result will appear here.')}</p></div></div> : selectedDiscovery ? <div className="oc-scan-detail">
        <div className="oc-status-row"><BrandIcon kind={agentBrandFromId(selectedDiscovery.agent_id)} label={discoveredAgentName(selectedDiscovery.agent_id, language)} /><div className="row-main"><strong>{preparedDiscovery?.display_name || selectedDiscovery.display_name || (language === 'zh' ? '已发现的模型配置' : 'Discovered model configuration')}</strong><p>{language === 'zh' ? `已从 ${discoveredAgentName(selectedDiscovery.agent_id, language)} 读取现有配置。保存后作为独立接入，不修改 Agent 当前配置。` : `Read from ${discoveredAgentName(selectedDiscovery.agent_id, language)}. Saving creates an independent connection without changing the agent configuration.`}</p></div>{discoveryReady && !discoveryFailureNeedsRescan && <span className="badge good">{language === 'zh' ? '可保存' : 'Ready to save'}</span>}</div>
        {preparedDiscovery && (selectableDiscoveryModels.length === 1
          ? <p className="oc-meta">{language === 'zh' ? '将接入模型：' : 'Model to connect: '} {selectableDiscoveryModels[0].display_name}</p>
          : selectableDiscoveryModels.length > 1
            ? <><p className="oc-meta">{language === 'zh' ? '选择要加入 HiRoute 的模型。' : 'Choose the models to add to HiRoute.'}</p><div className="v3-catalog">{selectableDiscoveryModels.map(model => <label className="check-row" key={model.model_ref}><input type="checkbox" disabled={!trustedAuthority} checked={selectedDiscoveryModels.has(model.model_ref)} onChange={() => toggleDiscoveryModel(model.model_ref)} /><div><strong>{model.display_name}</strong></div></label>)}</div></>
            : <p className="oc-meta">{language === 'zh' ? '这项配置中没有可接入的模型。' : 'No connectable model was found in this configuration.'}</p>)}
      </div> : selectedSubscription && effectiveSubscription ? <div className="oc-scan-detail">
        <div className="oc-status-row"><BrandIcon kind={agentBrandFromId(effectiveSubscription.display_name)} label={effectiveSubscription.display_name} /><div className="row-main"><strong>{effectiveSubscription.display_name}</strong><p>{subscriptionCompletion ? (language === 'zh' ? '订阅已保存，可独立使用。继续完成下方 API 设置。' : 'The subscription is saved and usable independently. Complete the API setup below.') : (language === 'zh' ? '检查订阅授权并选择模型，保存后才会接入。' : 'Check subscription access and choose models, then save to connect.')}</p></div>{subscriptionReady && <span className="badge good">{language === 'zh' ? '可用' : 'Ready'}</span>}</div>
        {subscriptionCompletion
          ? <p className="callout good" role="status" data-subscription-saved>{language === 'zh' ? '订阅已接入。API 尚未完成时，关闭此窗口也会保留订阅。' : 'Subscription connected. Closing this window keeps the subscription while API setup is incomplete.'}</p>
          : subscriptionReady && repairingSelectedSubscription
          ? <p className="oc-meta">{language === 'zh' ? '将保留原有模型、绑定和路由，仅更新当前订阅授权与可执行资格。' : 'Existing models, bindings, and routes will be retained; only current subscription access and execution eligibility will be updated.'}</p>
          : subscriptionReady ? subscriptionModels.length
            ? <><p className="oc-meta">{language === 'zh' ? '已读取此账号可见的模型。选择资料完整、可接入路由的模型。' : 'Models visible to this account were loaded. Select models with complete routing data.'}</p><div className="v3-catalog">{subscriptionModels.map(model => <label className="check-row" key={model.model_ref}><input type="checkbox" disabled={!trustedAuthority || scanWorking || Boolean(appendingSource?.models.some(saved => saved.model_ref === model.model_ref)) || (!model.selectable && !selectedSubscriptionModels.has(model.model_ref))} checked={selectedSubscriptionModels.has(model.model_ref)} onChange={() => toggleSubscriptionModel(model.model_ref)} /><div><strong>{model.display_name}</strong>{!model.selectable && <span>{model.missing
              ? (language === 'zh' ? '已不在当前订阅目录，可取消选择' : 'No longer in the subscription directory; uncheck to remove')
              : selectedSubscriptionModels.has(model.model_ref)
                ? (language === 'zh' ? '当前不可用，可取消选择' : 'Currently unavailable; uncheck to remove')
                : (language === 'zh' ? '账号可见 · 能力资料待补充，暂不能用于路由' : 'Visible to this account · capability data pending; not yet routable')}</span>}</div></label>)}</div></>
            : <p className="oc-meta">{language === 'zh' ? '检查已完成，但没有可接入的模型。' : 'The check completed, but no connectable model was found.'}</p>
          : <p className="oc-meta">{language === 'zh' ? '检查会使用这项订阅验证连接；保存后才加入模型列表。' : 'The check uses this subscription to verify the connection. Save it to add the model.'}</p>}
        {subscriptionReady && management && candidateSubscriptionProvider(selectedSubscription.candidate.candidate_ref) && <SubscriptionApiPicker ref={subscriptionApiPicker} key={selectedSubscription.candidate.candidate_ref}
          provider={candidateSubscriptionProvider(selectedSubscription.candidate.candidate_ref)!}
          language={language} snapshot={management} mutable={trustedAuthority} busy={subscriptionWorking}
          value={subscriptionApiChoices[selectedSubscription.candidate.candidate_ref] ?? management.subscription_api_links?.find(link => link.source_id === selectedSubscription.existing_source_id)?.api_source_id ?? ''}
          onChange={value => { setSubscriptionApiChoices(previous => ({ ...previous, [selectedSubscription.candidate.candidate_ref]: value })); setSubscriptionCompletion(current => current ? { source: current.source } : null); }}
          onAssociate={subscriptionApi.associate} onRefresh={refreshManagement} onOperation={onOperation} onUncertain={onRecoveryRefresh} />}
        {subscriptionCompletion?.result && subscriptionApiChoices[selectedSubscription.candidate.candidate_ref] !== NEW_SUBSCRIPTION_API && subscriptionCompletion.result.state !== 'saved' && <p className="field-help" role="status">{inlineApiResultText(subscriptionCompletion.result, language === 'zh')}</p>}
      </div> : <DeviceScanList
        language={language}
        subscriptions={nativeSubscriptions}
        computeItems={computeScanItems}
        agents={agents}
        subscriptionScanFailed={subscriptionError?.phase === 'scan'}
        subscriptionRuntimeUnavailable={subscriptionDiscoveryState === 'runtime_unavailable'}
        computeScanFailed={Boolean(computeScanError)}
        repairingSubscriptionSource={repairingSubscriptionSource}
        trustedAuthority={trustedAuthority}
        onConnectSubscription={() => { closeSubscriptionView(); setAppendingSource(null); setAppendManual(false); setAddStage('subscription-login'); }}
        onOpenSubscription={openSubscription}
        onViewConnectedSubscription={viewConnectedSubscription}
        onOpenDiscoveredConfiguration={item => void prepareDiscoveredConfiguration(item)}
      />}
      {subscriptionNotice && !scanWorking && <div className="toast-stack" aria-live="polite"><div className="toast" role="status"><UiIcon name="check" /><span>{subscriptionNotice}</span></div></div>}
      {subscriptionError && subscriptionError.phase !== 'scan' && !scanWorking && <div className="callout bad" role="alert" data-error-code={subscriptionError.code}><UiIcon name="warning" /><span>{subscriptionFailureMessage(subscriptionError, language)}</span></div>}
      {discoveryError && !scanWorking && <div className="callout bad" role="alert" data-error-code={discoveryError}><UiIcon name="warning" /><span>{discoveryFailureMessage(discoveryError, language)}</span></div>}
      </fieldset>
    </Dialog>}</SubscriptionProxy>
    {(notice || modelNotice) && <div className="toast-stack" aria-live="polite"><div className="toast" role="status"><UiIcon name="check" /><span>{notice || modelNotice}</span></div></div>}
    {!workstationModelTools && <ModelFeedPanel language={language} mutable={false} workstationModelTools={false} />}
    {loading && <div className="empty-state" role="status"><div><span className="oc-spinner" /><p>{text.loading}</p></div></div>}
    {error && <div className="callout bad" role="alert" data-error-code={error}><UiIcon name="warning" /><span>{managementLoadFailureCopy(error, language).detail}</span><button className="btn" type="button" onClick={() => void refreshManagement()}>{managementLoadFailureCopy(error, language).retry}</button></div>}
    {!workstationModelTools && trustedAuthority && hasRegisteredSources && (registeredOptionsLoading
      ? <div className="callout" role="status"><span className="oc-spinner" /><span>{language === 'zh' ? '正在读取已注册接入的检查选项…' : 'Loading check options for registered connections…'}</span></div>
      : registeredOptionsError && <div className="callout bad" role="alert" data-error-code={registeredOptionsError}><UiIcon name="warning" /><span>{language === 'zh' ? '无法读取已注册接入的检查选项。请重试以恢复检查和编辑。' : 'Could not load check options for registered connections. Retry to restore checking and editing.'}</span><button className="btn" type="button" onClick={() => setRegisteredOptionsRetry(current => current + 1)}>{language === 'zh' ? '重试' : 'Retry'}</button></div>)}
    {workstationModelTools && management && !management.sources.length && <ModelFeedPanel language={language} mutable={trustedAuthority} onChanged={() => void refreshManagement()} />}
    {management && !management.sources.length && !loading && !error && <div className="empty-state v3-empty"><div>
      <span className="empty-icon"><UiIcon name="models" /></span>
      <h3>{language === 'zh' ? '先连接一个模型' : 'Connect your first model'}</h3>
      <p>{workstationModelTools
        ? language === 'zh' ? '连接 API 或 Codex / Claude Code 订阅。' : 'Connect an API or a Codex / Claude Code subscription.'
        : language === 'zh' ? '连接工作区使用的模型 API。' : 'Connect a model API for this workspace.'}</p>
      <button ref={hasSources ? undefined : addButton} className="btn btn-primary" disabled={!canOpenAdd} onClick={openAdd}><UiIcon name="plus" />{text.add}</button>
      {!trustedAuthority && <p className="oc-meta">{workstationModelTools
        ? language === 'zh' ? '本机服务尚未就绪，连接恢复后即可添加。' : 'The local service is not ready. Reconnect before adding a model.'
        : language === 'zh' ? '保存新模型需要可写的管理服务连接。' : 'Saving a new model requires a writable connection to the management service.'}</p>}
    </div></div>}
    {management && management.sources.length > 0 && <Models
      language={language}
      snapshot={management}
      workstationModelTools={workstationModelTools}
      onlineTest={onlineTest && active}
      initialSourceId={focusedSource}
      initialModelRef={focusedSource === initialSourceId ? initialModelRef : undefined}
      busy={loading}
      onRefresh={refreshManagement}
      onPrepareKeyInput={prepareKeyInput}
      onReadKeyMasks={workstationModelTools ? readKeyMasks : undefined}
      onPreview={(change: ManagementChange, keyBudgetEdits) => keyBudgetEdits?.length ? invoke<SavePreview>('preview_compute_key_budgets', { change, defaultPreferences: {}, networkEdit: null, keyBudgetEdits }) : invoke<SavePreview>('preview_compute_save', { change })}
      onApply={applyExisting}
      onDiscardProtectedInputs={discardProtectedInputs}
      onCredentialsSaved={() => setModelNotice(language === 'zh' ? '接入凭据已保存。' : 'Connection credentials saved.')}
      plans={plans}
      onOpenPlan={onOpenPlan}
      onCreatePlan={onCreatePlan}
      onEditPrice={openPrice}
      priceRefresh={priceRefresh}
      onReauthorize={workstationModelTools ? repairSubscription : undefined}
      onManageSubscriptionLogin={() => { setAdding(true); setAddStage('subscription-login'); }}
      renderSubscriptionApi={source => {
        const linked = isLinkedSubscription(source);
        const review = !workstationModelTools && (linked || source.connection_identity?.access_kind === 'subscription');
        if (!linked && !review) return null;
        return <Fragment key={source.source_id}>
          {review && <Disclosure language={language}
            label={language === 'zh' ? '订阅检查与模型选择' : 'Subscription check and model selection'}>
            <SubscriptionCheckReview language={language} source={source} />
          </Disclosure>}
          {linked && <SavedSubscriptionApi
            language={language} snapshot={management} source={source} mutable={trustedAuthority} workstationModelTools={workstationModelTools}
            busy={subscriptionApi.busy.has(source.source_id)} result={subscriptionApi.results[source.source_id]}
            onAssociate={subscriptionApi.associate}
            onRetry={() => { void subscriptionApi.synchronize(source.source_id); }}
            onRefresh={refreshManagement} onOperation={onOperation} onUncertain={onRecoveryRefresh} />}
        </Fragment>;
      }}
      supportsSavedDirect={source => supportsSavedDirect(management, source)}
      onRecheck={recheckSavedSource}
      onCancelRecheck={checkId => invoke<void>('cancel_model_connection_check', { checkId })}
      onReconnect={(source, edit) => { void requestEditorReplacement('models').then(allowed => { if (allowed) reconnectSource(source, false, edit); }); }}
      onAppend={source => { void appendModels(source); }}
      onSourceStateSaved={enabled => setModelNotice(enabled
        ? language === 'zh' ? '接入已启用。' : 'Connection enabled.'
        : language === 'zh' ? '接入已停用。' : 'Connection disabled.')}
      mutable={trustedAuthority}
    />}
  </ProductPage>;
}
