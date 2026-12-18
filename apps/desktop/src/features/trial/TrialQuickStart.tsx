import { safeDiagnosticCode } from '../../error-code';
import { randomId } from '../../random-id.ts';
import { useEffect, useMemo, useRef, useState } from 'react';
import { invoke } from '../../host/index.ts';
import { Dialog, Disclosure, ProductPage, UiIcon } from '../../ui';
import { requestEditorReplacement } from '../../ui/discard-guard';
import { RouteReasoningPolicy } from '../../ui/RouteReasoningPolicy';
import { type Editor, type Plan, type Selection } from '../../plan-editor';
import type { DesktopOperation, DesktopSnapshot } from '../../product/home-projections';
import type { TrialCatalogSnapshot, TrialManagementSnapshot, TrialMember, TrialRetainedApiConnection, TrialSource } from './types';
import type { ComputeConnectionOptions, ComputeSaveResult, OperationReference } from '../model-connections/types';
import type { AvailableModel, ModelAvailabilityResult } from '../model-feed/types';
import { agentDisplayName } from '../agents/ecosystems';
import { DecisionSelector } from '../decision-services/DecisionSelector';
import { DecisionServicesPage } from '../decision-services/DecisionServicesPage';
import { JudgmentFields, judgmentSummary } from '../decision-services/JudgmentSettings';
import { classifierFor, classifierService, defaultJudgment, emptyService, isCustomExtension, type Classifier, type DecisionService, type Judgment } from '../decision-services/types';
import type { DecisionServiceView, DecisionServices } from '../decision-services/contracts';
import type { DecisionIntent, OpenDecisionConnection } from '../decision-services/presentation';
import { TrustLevelControl } from '../trust/TrustLevelControl';
import { agentEcosystem } from '../agents/ecosystems';
import { TrialConnectModel, type TrialConnectionState } from './TrialConnectModel';
import { TrialConnectionInspection } from './TrialConnectionInspection';
import { TrialCodexHandoffInspection } from './TrialCodexHandoff';
import { readTrialSetup } from './read-setup';
import { TrialReuseConnection } from './TrialReuseConnection';
import type { ReusedTrialBinding } from './reuse-connection';
import { TrialAgentChoice, TrialAgentMapping } from './TrialAgentMapping';
import { TrialReview, TrialReviewActions, type TrialReviewHandle } from './TrialReview';
import { createTrialAlias, currentPrimary, defaultTrialName, initialTrialMapping, trialCriteria, trialSelection, type TrialMapping } from './model';
import { FeedDisclosure } from '../model-feed/FeedDisclosure';
import { TrialFeedDisclosure } from './TrialFeedDisclosure';
import { factTags, publisherName, rollingIdentity, shortDate } from '../model-feed/presentation';
import './trial.css';
import { TrialProtectionExplanation } from './TrialProtectionExplanation';
import { agentEditorSeed } from '../agents/editor-state';
import { useTrialAgents } from './useTrialAgents';
import { ModelManagementPage } from '../../product/ModelManagementPage';
import { modelAnnouncements } from '../model-feed/announcements';
import { readCurrentCatalog } from '../model-feed/catalog-read';
import { ReasoningDialog } from '../../ui/ReasoningDialog';
import { trialReadiness, type TrialBlocker } from './readiness';
import { candidateUnavailableMessage } from '../../plan-candidate-availability';
import type { Options } from '../../plan-editor';
import { TrialConnectedModelSelect, type ConnectedTrialModel } from './TrialConnectedModelSelect';
import { TrialRequiredMark } from './TrialRequiredMark';
import { readRecommendationRequestModelIds, recommendationConnections, referenceModelKey, sameRecommendationSourceRevisions } from './recommendation-connection';
import type { ManagementSnapshot } from '../models/types';

const ignoreRepresentedOperations = (_ids: string[]) => {};

type ReferenceConnectionRead = {
  modelKey: string;
  scope?: { requestModelIds: ReadonlyMap<string, string>; identities: ManagementSnapshot };
};
type TrialConnection = {
  model: AvailableModel;
  requestModelIds?: ReadonlyMap<string, string>;
  reuseRequestModelIds?: ReadonlyMap<string, string>;
};
type ConnectionPickOptions = { alreadyReleased?: boolean; inline?: boolean };

function retainedApiIndex(management?: TrialManagementSnapshot) {
  const index = new Map<string, TrialRetainedApiConnection | null>();
  if (!management) return index;
  const sourceIds = new Set<string>(), bindingIds = new Set<string>();
  for (const source of management.sources) {
    sourceIds.add(source.source_id);
    for (const member of source.models) bindingIds.add(member.binding_id);
  }
  for (const record of management.retained_api_connections) {
    if (index.has(record.binding_id)) { index.set(record.binding_id, null); continue; }
    const valid = !!record.source_id && !!record.display_name && Number.isSafeInteger(record.source_revision) && record.source_revision > 0 && Number.isSafeInteger(record.binding_revision) && record.binding_revision > 0 && !sourceIds.has(record.source_id) && !bindingIds.has(record.binding_id);
    index.set(record.binding_id, valid ? record : null);
  }
  return index;
}

function retainedApiFor(current: TrialCatalogSnapshot | null | undefined, candidate: Options['candidates'][number] | undefined, index?: Map<string, TrialRetainedApiConnection | null>) {
  if (!current || !candidate?.routable) return undefined;
  const record = (index ?? retainedApiIndex(current.management)).get(candidate.binding_id);
  return record?.model_configuration_id === candidate.model_configuration_id ? record : undefined;
}

export function TrialQuickStart({ initialModelId, initialBindingId, language, mutable: canMutate, inspectOnly = false, snapshot, operation, onOperation, onRefresh, onClose, onOpenAgent, onOpenPerformance, onOpenSessions, onOpenModels, active = true, onRepresentedOperations = ignoreRepresentedOperations }: {
  initialModelId?: string; initialBindingId?: string; language: 'zh' | 'en'; mutable: boolean; inspectOnly?: boolean; snapshot: DesktopSnapshot | null; operation: DesktopOperation | null;
  onOpenPerformance?(plan: Plan): void; onOpenSessions?(sessionId?: string): void;
  onOpenModels?(): void; active?: boolean;
  onRepresentedOperations?(ids: string[]): void;
  onOperation(operation: DesktopOperation | null): void; onRefresh(): Promise<void>; onClose(): void; onOpenAgent(id: string): void;
}) {
  const t = (zh: string, en: string) => language === 'zh' ? zh : en;
  const mutable = canMutate && !inspectOnly;
  const [inspectionStep, setInspectionStep] = useState(1);
  const inspectionSteps = useRef<HTMLOListElement>(null);
  const backButton = useRef<HTMLButtonElement>(null);
  const [inspectConnection, setInspectConnection] = useState<'trial' | 'primary' | 'decision' | null>(null);
  const [inspectionCatalog, setInspectionCatalog] = useState<ModelAvailabilityResult>();
  const [inspectionOptions, setInspectionOptions] = useState<Options | null>();
  const [inspectionRead, retryInspectionRead] = useState(0);
  const [inspectionJudgment, setInspectionJudgment] = useState<Judgment>(() => ({
    ...defaultJudgment, competence: { ...defaultJudgment.competence, standard: 'custom',
      criteria: [trialCriteria, defaultJudgment.competence.criteria[1], defaultJudgment.competence.criteria[2]] },
  }));
  const [inspectionPurpose, setInspectionPurpose] = useState('');
  const [inspectionFollowRequest, setInspectionFollowRequest] = useState(false);
  const [data, setData] = useState<TrialCatalogSnapshot | null>(null);
  const retainedApi = useMemo(() => retainedApiIndex(data?.management), [data?.management]);
  const [trialTarget, setTrialTarget] = useState({ modelId: initialModelId ?? '', bindingId: '', unlinked: false });
  const { modelId: trialId, bindingId: trialBinding, unlinked } = trialTarget;
  const [primaryId, setPrimaryId] = useState('');
  const [primarySelection, setPrimarySelection] = useState<Selection>();
  const [trialChosen, setTrialChosen] = useState<Selection>();
  const [reasoningRole, setReasoningRole] = useState<'trial' | 'primary' | null>(null);
  const [primaryBinding, setPrimaryBinding] = useState('');
  const [mapping, setMapping] = useState<TrialMapping>({ agentId: '', presets: ['opus'] });
  const agentRead = useTrialAgents(mapping.agentId, undefined, !inspectOnly);
  const [classifier, setClassifier] = useState<Classifier>(() => ({ kind: 'decision_service', service: emptyService() }));
  const custom = isCustomExtension(classifier);
  const [services, setServices] = useState<DecisionServiceView[]>([]);
  const [servicesLoading, setServicesLoading] = useState(true), [servicesError, setServicesError] = useState(false);
  const [connect, setConnect] = useState<TrialConnection | null>(null), [subscriptions, setSubscriptions] = useState(false);
  const [reuseConnection, setReuseConnection] = useState<{ model: AvailableModel; sourceId: string; epoch: number; options?: ComputeConnectionOptions; requestModelId?: string; requestModelIds?: ReadonlyMap<string, string> } | null>(null);
  const [referenceRead, setReferenceRead] = useState<ReferenceConnectionRead>();
  const [referenceRetry, setReferenceRetry] = useState(0);
  const [inlineConnectionChoice, setInlineConnectionChoice] = useState<'idle' | 'checking' | 'changed'>('idle');
  const [reuseHidden, setReuseHidden] = useState(false);
  const [connectionHidden, setConnectionHidden] = useState(false);
  const [connectionState, setConnectionState] = useState<TrialConnectionState>('editing');
  const [pickerRole, setPickerRole] = useState<'trial' | 'primary' | null>(null);
  const [pickerBusy, setPickerBusy] = useState(false), [pickerError, setPickerError] = useState('');
  const [manageSource, setManageSource] = useState<string | null>(null);
  const [appendIntent, setAppendIntent] = useState(false);
  const [decision, setDecision] = useState<DecisionIntent | null>(null);
  const [decisionSource, setDecisionSource] = useState<string | null>(null), [sourceRefreshKey, setSourceRefreshKey] = useState(0);
  const decisionSelect = useRef<((service: DecisionService) => void) | null>(null);
  const [savedConnections, setSavedConnections] = useState<string[]>([]);
  const [savedReceipt, setSavedReceipt] = useState(false);
  const [persistencePending, setPersistencePending] = useState(false);
  const [review, setReview] = useState<Editor | null>(null), [published, setPublished] = useState<Plan | null>(null);
  const reviewHandle = useRef<TrialReviewHandle>(null);
  const [reviewDraft, setReviewDraft] = useState<Editor | null>(null);
  const [threshold, setThreshold] = useState(900);
  const [attempted, setAttempted] = useState(false);
  const [catalogLoading, setLoading] = useState(true), [error, setError] = useState('');
  const [recommendationState, setRecommendationState] = useState<'loading' | 'ready' | 'error'>('loading');
  const loading = catalogLoading || agentRead.loading || servicesLoading;
  const [name, setName] = useState<string | null>(null);
  const [choosingPrimary, setChoosingPrimary] = useState(false), [allPrimary, setAllPrimary] = useState(false);
  const [mapped, setMapped] = useState(false);
  const initialized = useRef(false);
  const latestData = useRef<TrialCatalogSnapshot | null>(null);
  const descriptive = useRef<ModelAvailabilityResult>({ featured: [], models: [] });
  const inFlight = useRef<Promise<TrialCatalogSnapshot | undefined> | null>(null);
  const recommendationFlight = useRef<Promise<void> | null>(null), recommendationGeneration = useRef(0);
  const replacingConnection = useRef(0);
  const live = useRef(true), selectionEpoch = useRef(0), pickerEpoch = useRef(0), connectionEpoch = useRef(0), nativeInitialized = useRef(false), pickerBusyRef = useRef(false);
  const serviceGeneration = useRef(0), serviceInitialized = useRef(false), serviceTouched = useRef(false);
  const [nonce] = useState(() => randomId().replaceAll('-', '').slice(0, 8));
  async function refreshRecommendations() {
    if (recommendationFlight.current) return recommendationFlight.current;
    const generation = ++recommendationGeneration.current;
    setRecommendationState('loading');
    const reading = (async () => {
      try {
        const read = () => invoke<ModelAvailabilityResult>('model_availability');
        const availability = await (inspectOnly ? readCurrentCatalog(read) : read());
        if (!live.current || generation !== recommendationGeneration.current) return;
        if (inspectOnly) setInspectionCatalog(availability);
        else {
          descriptive.current = availability;
          if (latestData.current) {
            latestData.current = { ...latestData.current, availability };
            setData(latestData.current);
          }
        }
        setRecommendationState('ready');
      } catch {
        if (live.current && generation === recommendationGeneration.current) setRecommendationState('error');
      }
    })();
    recommendationFlight.current = reading;
    try { await reading; } finally { if (recommendationFlight.current === reading) recommendationFlight.current = null; }
  }
  async function refreshServices() {
    const generation = ++serviceGeneration.current;
    setServicesLoading(true); setServicesError(false);
    try {
      const result = await invoke<DecisionServices>('decision_services_v3', {});
      if (!live.current || generation !== serviceGeneration.current) return;
      setServices(result.services);
      if (!serviceInitialized.current) {
        serviceInitialized.current = true;
        if (!inspectOnly && !serviceTouched.current && result.services.length === 1) setClassifier(classifierFor(result.services[0].service));
      }
    } catch { if (live.current && generation === serviceGeneration.current) setServicesError(true); }
    finally { if (live.current && generation === serviceGeneration.current) setServicesLoading(false); }
  }
  async function refresh(rediscover = false, requireFresh = false, receipt?: Pick<ComputeSaveResult, 'source_id' | 'bindings'> & { skipCatalogForNonRegistered?: boolean }): Promise<TrialCatalogSnapshot | undefined> {
    if (inspectOnly) return;
    if (rediscover) { void agentRead.refresh(true); void refreshServices(); if (recommendationState === 'error') void refreshRecommendations(); }
    if (inFlight.current) {
      const previous = await inFlight.current;
      if (!requireFresh || !live.current) return previous;
      return refresh(false, true, receipt);
    }
    const reading = (async () => {
    setLoading(true); setError('');
    try {
      const { options, management } = await readTrialSetup();
      const availability = descriptive.current;
      if (!live.current) return;
      latestData.current = { availability, options, management };
      setData(latestData.current);
      if (!initialized.current) {
        initialized.current = true;
        const requested = options.candidates.find(c => c.binding_id === initialBindingId && c.routable);
        if (requested) setTrialTarget({ modelId: requested.model_configuration_id, bindingId: requested.binding_id, unlinked: false });
      }
      return { availability, options, management };
    } catch { if (live.current) setError(t('试用所需信息暂时无法读取。请重试，已完成的配置仍保留。', 'Trial setup information could not be read. Retry; completed configuration is retained.')); }
    finally { if (live.current) setLoading(false); }
    })();
    inFlight.current = reading;
    try { return await reading; } finally { if (inFlight.current === reading) inFlight.current = null; }
  }
  useEffect(() => {
    live.current = true;
    // Recommendations are descriptive. They neither block saved selection nor prove admission.
    void refreshRecommendations();
    if (!inspectOnly) void refresh();
    void refreshServices();
    return () => { live.current = false; ++selectionEpoch.current; ++pickerEpoch.current; ++serviceGeneration.current; ++recommendationGeneration.current; recommendationFlight.current = null; };
  }, []);
  useEffect(() => {
    if (!inspectOnly) return;
    let current = true;
    setInspectionOptions(undefined);
    void readCurrentCatalog(() => invoke<Options>('plan_editor_options', { input: {} }))
      .then(options => { if (current) setInspectionOptions(options); })
      .catch(() => { if (current) setInspectionOptions(null); });
    return () => { current = false; };
  }, [inspectOnly, inspectionRead]);
  useEffect(() => {
    if (active && initialized.current) void refresh(false, true);
  }, [active]);
  useEffect(() => { if (active && inspectOnly) backButton.current?.focus(); }, [active, inspectOnly]);
  const mappingInitialized = useRef(false);
  const primaryOrigin = useRef<{ kind: 'unset' | 'agent' | 'manual'; agentId: string }>({ kind: 'unset', agentId: '' });
  useEffect(() => {
    const agents = agentRead.snapshot;
    if (!data || !agentRead.ready || !agents) return;
    // Choosing Primary while details load must not suppress the default Agent;
    // choosing an Agent explicitly must not be undone by a late default read.
    if (!mappingInitialized.current) {
      mappingInitialized.current = true;
      setMapping(value => value.agentId ? value : initialTrialMapping(agents));
    }
    const agentId = mapping.agentId || agents.selected?.agent_id || '';
    if (primaryOrigin.current.kind === 'manual' && !primaryOrigin.current.agentId) primaryOrigin.current.agentId = agentId;
    if (primaryOrigin.current.kind !== 'unset' || !agentId || agents.selected?.agent_id !== agentId) return;
    const current = currentPrimary(agents.selected ?? undefined, agents.plans.plans);
    const candidate = data.options.candidates.find(c => c.binding_id === current?.binding_id && c.routable);
    if (candidate && candidate.model_configuration_id !== trialId) {
      primaryOrigin.current = { kind: 'agent', agentId };
      setPrimaryId(candidate.model_configuration_id); setPrimaryBinding(candidate.binding_id); setPrimarySelection(current);
    }
  }, [data, agentRead.ready, agentRead.snapshot, mapping.agentId, trialId]);
  /** Leaving source management keeps the decision draft; only the source state is re-read. */
  async function returnToDecision() { if (await requestEditorReplacement('models')) { setDecisionSource(null); setSourceRefreshKey(key => key + 1); } }
  async function closeDecision() { if (await requestEditorReplacement('decisions')) setDecision(null); }
  const openDecision: OpenDecisionConnection = (kind, select) => { decisionSelect.current = select; setDecision({ key: randomId(), kind }); };
  const operationRef = (value: OperationReference) => onOperation({ ...value, safe_error_code: null });
  type TrialModel = Pick<AvailableModel, 'model_configuration_id' | 'display_name' | 'identity_stability' | 'availability'> & { catalog?: AvailableModel };
  const availability = inspectOnly ? inspectionCatalog : data?.availability;
  const models: TrialModel[] = (availability?.models ?? []).filter(m => inspectOnly || m.origin.kind !== 'published').map(m => ({ ...m, catalog: m }));
  for (const candidate of data?.options.candidates ?? []) {
    if (candidate.routable && !models.some(m => m.model_configuration_id === candidate.model_configuration_id)) models.push({ model_configuration_id: candidate.model_configuration_id, display_name: candidate.display_name, identity_stability: 'unknown', availability: { kind: 'executable' } });
  }
  const trial = models.find(m => m.model_configuration_id === trialId), primary = models.find(m => m.model_configuration_id === primaryId);
  const reference = trial?.catalog && referenceModelKey(trial.catalog);
  const currentReferenceRead = referenceRead?.modelKey === reference ? referenceRead : undefined;
  const readScope = currentReferenceRead?.scope;
  const management = data?.management;
  // Omitting mismatched sources could make a multi-connection model look like a sole match.
  const scope = useMemo(() => readScope && management && sameRecommendationSourceRevisions(management, readScope.identities)
    ? readScope : undefined, [readScope, management]);
  useEffect(() => {
    if (inspectOnly || !active || !reference) return;
    let current = true;
    setReferenceRead(undefined);
    void Promise.all([
      readRecommendationRequestModelIds(reference),
      invoke<ManagementSnapshot>('compute_management_snapshot'),
    ]).then(([requestModelIds, identities]) => {
      if (current) setReferenceRead({ modelKey: reference, scope: { requestModelIds, identities } });
    }).catch(() => { if (current) setReferenceRead({ modelKey: reference }); });
    return () => { current = false; };
  }, [inspectOnly, active, reference, data?.management.revisions.target, referenceRetry]);
  const referenceConnections = useMemo(() => scope && data && trial?.catalog
    ? recommendationConnections(data, trial.catalog, scope.requestModelIds, scope.identities) : undefined, [scope, data, trial?.catalog]);
  const referenceBindings = useMemo(() => new Set(referenceConnections?.ready.map(connection => connection.bindingId)), [referenceConnections]);
  const canConnectTrial = !reference || Boolean(scope?.requestModelIds.size);
  function candidates(id: string) { return data?.options.candidates.filter(c => c.model_configuration_id === id && c.routable) ?? []; }
  const trialCandidates = data?.options.candidates.filter(c => c.routable && (c.model_configuration_id === trialId || referenceBindings.has(c.binding_id))) ?? [];
  // A catalog-scoped product may expose more connections than the exact catalog binding.
  const soleTrial = trialCandidates.length === 1 && (!reference || scope) && inlineConnectionChoice === 'idle' ? trialCandidates[0] : undefined;
  const soleTrialMember = data?.management.sources.flatMap(source => source.models).find(member => member.binding_id === soleTrial?.binding_id);
  const soleTrialCatalogMatch = !!soleTrial && (referenceBindings.has(soleTrial.binding_id) || (soleTrialMember?.catalog_configuration_id === trialId && soleTrialMember.catalog_admitted) || !!retainedApiFor(data, soleTrial, retainedApi));
  const selectedTrial = trialBinding ? trialCandidates.find(c => c.binding_id === trialBinding) : soleTrialCatalogMatch ? soleTrial : undefined;
  const isTrialModel = (modelId?: string) => !!modelId && (modelId === trialId || modelId === selectedTrial?.model_configuration_id);
  const primaryCandidates = isTrialModel(primaryId) ? [] : candidates(primaryId);
  const selectedPrimary = primaryBinding ? primaryCandidates.find(c => c.binding_id === primaryBinding) : primaryCandidates.length === 1 ? primaryCandidates[0] : undefined;
  const actualTrialBinding = selectedTrial?.binding_id ?? trialBinding;
  const actualTrialSource = data?.management.sources.find(source => source.models.some(member => member.binding_id === actualTrialBinding));
  const actualTrialMember = actualTrialSource?.models.find(member => member.binding_id === actualTrialBinding);
  const unlinkedTrial = !!actualTrialBinding && (unlinked || (!!actualTrialMember && (!actualTrialMember.catalog_admitted || actualTrialMember.catalog_configuration_id !== trialId)));
  const explicitUnlinkedTrial = unlinkedTrial && (actualTrialSource?.provenance !== 'registered' || !actualTrialMember?.catalog_configuration_id);
  const trialName = unlinkedTrial ? actualTrialMember?.display_name ?? selectedTrial?.display_name ?? trial?.display_name : trial?.display_name;
  const workspaceCandidates = inspectionOptions?.candidates.filter(candidate => candidate.routable) ?? [];
  const inspectedTrial = workspaceCandidates.find(candidate => candidate.binding_id === trialBinding);
  const inspectedPrimary = workspaceCandidates.find(candidate => candidate.binding_id === primaryBinding && candidate.model_configuration_id !== trialId);
  const trialReasoning = selectedTrial && trialSelection(selectedTrial, trialChosen);
  const primaryReasoning = selectedPrimary && trialSelection(selectedPrimary, primarySelection);
  useEffect(() => {
    if (!trialChosen && trialReasoning?.state === 'selected') setTrialChosen(trialReasoning.selection);
  }, [trialChosen, trialReasoning?.state, selectedTrial?.binding_id]);
  useEffect(() => {
    if (!primarySelection && primaryReasoning?.state === 'selected') setPrimarySelection(primaryReasoning.selection);
  }, [primarySelection, primaryReasoning?.state, selectedPrimary?.binding_id]);
  // The inline connection form owns protected input; its guard confirms, then releases and closes it.
  const releaseConnection = async () => {
    if (!connect) return true;
    replacingConnection.current++;
    try { return await requestEditorReplacement('models'); }
    finally { replacingConnection.current--; }
  };
  const backToSetup = (editor: Editor) => {
    const regular = editor.smart.economy[0], primary = editor.smart.primary[0];
    // A model chosen in review supersedes an earlier connection recovery.
    if (regular?.binding_id !== review?.smart.economy[0]?.binding_id) ++selectionEpoch.current;
    setReviewDraft(editor);
    setInlineConnectionChoice('idle');
    setThreshold(editor.smart.judgment.degree.simple_threshold_millis);
    setName(editor.display_name); setClassifier(editor.smart.classifier);
    if (regular) {
      const candidate = data?.options.candidates.find(value => value.binding_id === regular.binding_id);
      const member = data?.management.sources.flatMap(source => source.models).find(value => value.binding_id === regular.binding_id);
      setTrialTarget({ modelId: candidate?.model_configuration_id ?? '', bindingId: regular.binding_id,
        unlinked: !candidate || !member?.catalog_admitted || member.catalog_configuration_id !== candidate.model_configuration_id });
      setTrialChosen(regular);
    } else {
      setTrialTarget({ modelId: '', bindingId: '', unlinked: false });
      setTrialChosen(undefined);
    }
    if (primary) {
      const candidate = data?.options.candidates.find(value => value.binding_id === primary.binding_id);
      primaryOrigin.current = {kind:'manual', agentId:mapping.agentId};
      setPrimaryId(candidate?.model_configuration_id ?? ''); setPrimaryBinding(primary.binding_id); setPrimarySelection(primary);
    } else { primaryOrigin.current = {kind:'manual', agentId:mapping.agentId}; setPrimaryId(''); setPrimaryBinding(''); setPrimarySelection(undefined); }
    setReview(null);
  };
  const leave = () => void (async () => {
    if (inspectOnly) { onClose(); return; }
    if (reuseConnection) { setReuseHidden(false); return; }
    const current = review ? reviewHandle.current?.currentEditor() : undefined;
    if (current) { backToSetup(current); return; }
    if (connect && (connectionState === 'saving' || connectionState === 'uncertain')) { setConnectionHidden(false); return; }
    if (persistencePending || (await releaseConnection() && await requestEditorReplacement('routing'))) onClose();
  })();
  const trialLabel = inspectedTrial?.display_name ?? trial?.display_name;
  const primaryLabel = inspectedPrimary?.display_name ?? primary?.display_name;
  const defaultName = trialLabel && primaryLabel ? defaultTrialName(trialName ?? trialLabel, primaryLabel, language) : '';
  const criteriaHelp = t('评价已完成阶段的核心结果。用户明确表示不满意可以作为结果未达到要求的证据，不必先诊断技术问题；区分局部偏好、新要求、无关反馈和操纵评分的指令。', trialCriteria);
  const alias = trial && !inspectOnly ? createTrialAlias(trialName ?? trial.display_name, nonce) : '';
  const announcements = availability ? modelAnnouncements(availability).entries : [];
  const featured = announcements.map(entry => entry.model_configuration_id);
  const cards = [...new Set([...(initialModelId ? [initialModelId] : []), ...featured, ...(trialId ? [trialId] : [])])].flatMap(id => models.filter(m => m.catalog && m.model_configuration_id === id
    && (inspectOnly || m.availability.kind !== 'descriptive_only' || referenceModelKey(m.catalog)))).slice(0, 6);
  const primaryOptions = models.filter(m => !isTrialModel(m.model_configuration_id) && candidates(m.model_configuration_id).length > 0);
  const source = (binding?: string) => retainedApiFor(data, data?.options.candidates.find(c => c.binding_id === binding), retainedApi)?.display_name ?? data?.management.sources.find(s => s.models.some(m => m.binding_id === binding))?.display_name;
  const bindingInfo = (binding?: string) => {
    const owner = data?.management.sources.find(s => s.models.some(m => m.binding_id === binding));
    return owner && { owner, member: owner.models.find(m => m.binding_id === binding)! };
  };
  const sourceKind = (binding?: string) => retainedApiFor(data, data?.options.candidates.find(c => c.binding_id === binding), retainedApi) ? 'API' : bindingInfo(binding)?.owner.access_kind === 'subscription' ? t('订阅', 'Subscription') : bindingInfo(binding)?.owner.access_kind === 'api' ? 'API' : t('类型未知', 'Unknown type');
  const exactCatalogBinding = (modelId: string, bindingId: string) => (modelId === trialId && referenceBindings.has(bindingId)) || !!retainedApiFor(data, data?.options.candidates.find(c => c.binding_id === bindingId && c.model_configuration_id === modelId), retainedApi) || (bindingInfo(bindingId)?.member.catalog_configuration_id === modelId && !!bindingInfo(bindingId)?.member.catalog_admitted);
  const sourceLabel = (model: TrialModel) => {
    const connections = model.model_configuration_id === trialId ? trialCandidates : candidates(model.model_configuration_id);
    if (connections.length > 1) return t('多个接入', 'Multiple connections');
    if (connections.length === 1) {
      const label = source(connections[0].binding_id) ?? t('来源未确认', 'Source unconfirmed');
      return model.catalog && !(explicitUnlinkedTrial && model.model_configuration_id === trialId) && !exactCatalogBinding(model.model_configuration_id, connections[0].binding_id) ? `${label} · ${t('目录匹配未确认', 'Catalog match unconfirmed')}` : label;
    }
    return [model.catalog?.facts ? publisherName(model.catalog.facts.publisher_id, language) : t('来源未确认', 'Source unconfirmed'), t('未接入', 'Not connected')].join(' · ');
  };
  const mappedAgent = agentRead.snapshot?.selected;
  const bindingUsable = (owner: TrialSource, member: TrialMember, candidate: typeof selectedTrial, current = data) => {
    if (!current || !candidate || !candidate.routable || owner.state !== 'ready' || member.availability !== 'available') return false;
    if (owner.provenance === 'registered' && member.catalog_configuration_id) {
      return candidate.model_configuration_id === member.catalog_configuration_id && member.catalog_admitted;
    }
    return true;
  };
  const usable = (candidate: typeof selectedTrial) => {
    if (!candidate || !data) return false;
    return !!retainedApiFor(data, candidate, retainedApi) || data.management.sources.some(s => s.models.some(m => m.binding_id === candidate.binding_id && bindingUsable(s, m, candidate)));
  };
  useEffect(() => {
    if (trialBinding || !selectedTrial || !usable(selectedTrial)) return;
    const unlinked = !!actualTrialMember && (!actualTrialMember.catalog_admitted || actualTrialMember.catalog_configuration_id !== selectedTrial.model_configuration_id);
    // A refresh may have found a default for a model the user has just left.
    setTrialTarget(current => current === trialTarget ? { ...current, bindingId: selectedTrial.binding_id, unlinked } : current);
  }, [data, trialTarget, selectedTrial?.binding_id]);
  useEffect(() => {
    if (!primaryBinding && selectedPrimary && usable(selectedPrimary)) setPrimaryBinding(selectedPrimary.binding_id);
  }, [data, primaryBinding, selectedPrimary?.binding_id]);
  const unavailableReason = (owner: TrialSource, member: TrialMember) => {
    const reason = data?.options.unavailable_candidates?.find(candidate => candidate.binding_id === member.binding_id)?.reason;
    if (reason) return candidateUnavailableMessage(reason, language);
    if (owner.state === 'disabled' || member.availability === 'disabled') return t('此接入或模型已停用。', 'This connection or model is disabled.');
    if (owner.state === 'needs_authorization' || member.availability === 'needs_credentials') return t('需要登录或更新凭据。', 'Sign in or update credentials.');
    if (owner.state === 'needs_credential') return t('需要更新凭据。', 'Update the connection credentials.');
    if (member.availability === 'cooling_down') return t('此模型暂时不可用，请稍后重试。', 'This model is cooling down. Try again later.');
    if (member.availability === 'unknown') return t('当前状态尚未确认，请检查接入。', 'Its current state is unconfirmed. Review the connection.');
    return t('此模型当前不能用于路由，请检查接入。', 'This model cannot currently be used for routing. Review the connection.');
  };
  const connectedModels: ConnectedTrialModel[] = (data?.management.sources ?? []).flatMap(owner => owner.models.map(member => ({
    bindingId: member.binding_id, sourceId: owner.source_id, name: member.display_name, source: owner.display_name,
    available: bindingUsable(owner, member, data?.options.candidates.find(candidate => candidate.binding_id === member.binding_id)),
    reason: unavailableReason(owner, member),
  })));
  for (const [bindingId, connection] of retainedApi) {
    const candidate = data?.options.candidates.find(value => value.binding_id === bindingId);
    if (connection && retainedApiFor(data, candidate, retainedApi)) connectedModels.push({
      bindingId, name: candidate!.display_name, source: connection.display_name, available: true,
    });
  }
  const agentMatches = !!mapping.agentId && agentRead.snapshot?.selected?.agent_id === mapping.agentId;
  const readiness = trialReadiness({ language, trialId, trialUsable: inlineConnectionChoice === 'idle' && usable(selectedTrial), trialReasoning: trialReasoning?.state,
    primaryId, primaryUsable: usable(selectedPrimary), primaryReasoning: primaryReasoning?.state, connectionOpen: !!reuseConnection || (!!connect && !connectionHidden && connectionState === 'editing'),
    connectionPending: connect && (connectionState === 'saving' || connectionState === 'uncertain') ? connectionState : null,
    decisionUsable: classifier.kind !== 'local_rules' && !!classifier.service.name && services.some(view => view.service.id === classifier.service.id && view.service.revision === classifier.service.revision),
    agentId: mapping.agentId, agentMatches, agentSeedKnown: !!agentRead.snapshot?.selected && agentEditorSeed(agentRead.snapshot.selected, 'model', []).known,
    claude: agentEcosystem(mapping.agentId) === 'claude', presets: mapping.presets.length,
    name: name ?? (defaultName || (!trial || !primary ? 'pending' : '')), threshold, custom,
    authoring: !!data?.options.authoring, loading, readError: !!error, decisionError: servicesError, agentError: agentRead.error, mutable, authority: !!agentRead.snapshot?.trusted_authority });
  const ready = readiness.canAdvance;
  const missing = (readiness.blockers.find(blocker => blocker.category !== 'user_input') ?? readiness.blockers[0])?.message ?? '';
  const fieldError = (target: TrialBlocker['target']) => attempted ? readiness.blockers.find(blocker => blocker.target === target && blocker.category === 'user_input')?.message : undefined;
  function focusBlocker(blocker: TrialBlocker) {
    if (blocker.target === 'primary') setChoosingPrimary(true);
    requestAnimationFrame(() => {
      const region = document.querySelector<HTMLElement>(`[data-trial-target="${blocker.target}"]`);
      const recovery = blocker.category !== 'user_input' ? region?.querySelector<HTMLElement>('[data-trial-retry]:not(:disabled)') : null;
      const target = recovery ?? region?.querySelector<HTMLElement>('[data-trial-focus]:not(:disabled)') ?? region?.querySelector<HTMLElement>('button:not(:disabled), select:not(:disabled), input:not(:disabled)') ?? region;
      target?.scrollIntoView({ block: 'center', behavior: 'instant' });
      target?.focus({ preventScroll: true });
    });
  }
  function cardState(model: TrialModel) {
    if (model.availability.kind === 'needs_newer_client' && !(unlinkedTrial && model.model_configuration_id === trialId)) return { tone: 'warn', text: t(`需要 HiRoute ${model.availability.version}`, `Requires HiRoute ${model.availability.version}`) };
    if (inspectOnly) return model.catalog?.binding_ids.length
      ? { tone: 'good', text: t('工作区已接入', 'Connected in workspace') }
      : { tone: '', text: t('目录资料 · 接入未核实', 'Catalog information · connection unverified') };
    const available = model.model_configuration_id === trialId ? trialCandidates : candidates(model.model_configuration_id);
    if (model.catalog && !(unlinkedTrial && model.model_configuration_id === trialId) && available.some(usable) && !available.some(candidate => exactCatalogBinding(model.model_configuration_id, candidate.binding_id) && usable(candidate))) return { tone: 'warn', text: t('请选择已保存模型，目录匹配未确认', 'Choose a saved model; catalog match unconfirmed') };
    if (available.some(usable)) return { tone: 'good', text: t('已连接', 'Connected') };
    if (available.length) return { tone: 'warn', text: t('接入当前不可用', 'Connection currently unavailable') };
    return { tone: '', text: t('需要先连接，下面可以直接完成', 'Connect it first, right below') };
  }
  function connectionPicker(role: 'trial' | 'primary') {
    const available = role === 'trial' ? trialCandidates : primaryCandidates;
    const selected = role === 'trial' ? selectedTrial : selectedPrimary;
    const reselect = role === 'trial' && inlineConnectionChoice === 'changed' && available.length > 0;
    if (available.length < 2 && !reselect) return null;
    const disabled = role === 'trial' && (pickerBusy || Boolean(reference && !scope));
    const label = (candidate: typeof available[number]) => `${source(candidate.binding_id) ?? t('来源未确认', 'Source unconfirmed')} · ${candidate.billing_class}`;
    return <label className="field trial-connection-field"><span className="field-label">{t('使用的接入', 'Connection')}</span><select className="input" value={selected?.binding_id ?? ''} disabled={disabled} onChange={e => {
      const element = e.currentTarget, value = element.value;
      if (role === 'primary') { primaryOrigin.current = { kind: 'manual', agentId: mapping.agentId }; setPrimaryBinding(value); setPrimarySelection(undefined); return; }
      if (disabled || pickerBusyRef.current || value === selected?.binding_id) return;
      const generation = selectionEpoch.current;
      void (async () => {
        if (connect && connectionState === 'editing' && !(await releaseConnection())) { element.value = selected?.binding_id ?? ''; return; }
        if (!live.current || generation !== selectionEpoch.current) return;
        if (!value) {
          ++selectionEpoch.current; ++pickerEpoch.current;
          selectTrialBinding(trialId, '', true, true);
          return;
        }
        const owner = bindingInfo(value)?.owner;
        const options = { alreadyReleased: true, inline: true };
        if (owner) await chooseSavedBinding('trial', owner.source_id, value, options);
        else await chooseRetainedBinding('trial', value, options);
      })();
    }}><option value="">{t('请选择', 'Select')}</option>{available.map((c, index) => <option key={c.binding_id} value={c.binding_id} disabled={!usable(c)}>{label(c)}{available.filter(other => label(other) === label(c)).length > 1 ? ` · ${index + 1}` : ''}</option>)}</select></label>;
  }
  function reasoningPicker(role: 'trial' | 'primary') {
    const candidate = role === 'trial' ? inspectedTrial ?? selectedTrial : inspectedPrimary ?? selectedPrimary;
    const result = candidate && trialSelection(candidate, role === 'trial' ? trialChosen : primarySelection);
    if (!candidate || !result) return null;
    const value = result.selection.reasoning;
    const label = value?.kind === 'profile' ? value.profile : value?.kind === 'toggle' ? (value.enabled ? t('开启', 'On') : t('关闭', 'Off')) : value?.kind === 'budget' ? `${value.tokens} tokens` : candidate.reasoning.kind === 'fixed' ? t('固定', 'Fixed') : t('请选择', 'Choose reasoning');
    const hasError = result.state === 'invalid' || (attempted && result.state === 'choice_required');
    return <div className="field trial-reasoning" data-trial-target={`${role}-reasoning`} tabIndex={-1}>
      <span className="field-label" id={`${role}-reasoning-label`}>{candidate.reasoning.kind === 'fixed' ? t('思考设置', 'Reasoning') : <>{t('思考强度', 'Reasoning')}<TrialRequiredMark language={language} /></>}</span>
      {candidate.reasoning.kind === 'fixed' && result.state !== 'invalid' ? <span>{label}</span>
        : candidate.reasoning.kind === 'fixed' ? <button type="button" className="btn" aria-invalid={hasError} aria-describedby={`${role}-reasoning-error`} onClick={() => { const value = { binding_id: candidate.binding_id }; if (role === 'trial') setTrialChosen(value); else setPrimarySelection(value); }}>{t('使用模型固定设置', 'Use the model’s fixed setting')}</button>
          : <button type="button" className="btn trial-reasoning-control" aria-haspopup="dialog" aria-labelledby={`${role}-reasoning-label ${role}-reasoning-value`} aria-invalid={hasError} aria-describedby={hasError ? `${role}-reasoning-error` : undefined} onClick={() => setReasoningRole(role)}>
            <span id={`${role}-reasoning-value`}>{label}</span><UiIcon name="chevron" />
          </button>}
      {hasError && <p id={`${role}-reasoning-error`} className="oc-inline-error">{result.state === 'invalid' ? t('当前思考设置或能力信息无效，请重新选择或检查接入。', 'The current reasoning setting or capability is invalid. Choose again or review the connection.') : t('请选择有效的思考设置。', 'Choose a valid reasoning setting.')}</p>}
    </div>;
  }
  const chooseTrial = (id: string, explicitSavedModel = false) => void (async () => {
    if (inspectOnly) {
      setTrialTarget({ modelId: id, bindingId: '', unlinked: false });
      if (id === inspectedPrimary?.model_configuration_id) setPrimaryBinding('');
      return;
    }
    if (id === trialId || (connect && connectionState === 'editing' && !(await releaseConnection()))) return;
    if (explicitSavedModel) {
      const matches = candidates(id);
      const owner = matches.length === 1 ? data?.management.sources.find(source => source.models.some(member => member.binding_id === matches[0].binding_id)) : undefined;
      const member = owner?.models.find(value => value.binding_id === matches[0]?.binding_id);
      if (owner && member && matches[0] && bindingUsable(owner, member, matches[0])) { await chooseSavedBinding('trial', owner.source_id, matches[0].binding_id, { alreadyReleased: true }); return; }
      if (matches.length === 1 && retainedApiFor(data, matches[0], retainedApi)) { await chooseRetainedBinding('trial', matches[0].binding_id, { alreadyReleased: true }); return; }
    }
    ++selectionEpoch.current; ++pickerEpoch.current;
    setTrialTarget({ modelId: id, bindingId: '', unlinked: false });
    setTrialChosen(undefined);
    setInlineConnectionChoice('idle'); pickerBusyRef.current = false; setPickerBusy(false);
    if (connect && connectionState !== 'editing') setConnectionHidden(true); else { setConnect(null); setConnectionHidden(false); }
    if (id === primaryId) { primaryOrigin.current = { kind: 'unset', agentId: mapping.agentId }; setPrimaryId(''); setPrimaryBinding(''); setPrimarySelection(undefined); }
  })();
  const openPicker = (role: 'trial' | 'primary') => { ++pickerEpoch.current; pickerBusyRef.current = false; setPickerBusy(false); setPickerError(''); setPickerRole(role); };
  const closePicker = () => { ++pickerEpoch.current; pickerBusyRef.current = false; setPickerBusy(false); setPickerError(''); setPickerRole(null); };
  const connectionChanged = t('所选接入已变化或暂时无法读取，请核对后重新选择。', 'The selected connection changed or could not be read. Review it and choose again.');
  function rejectConnectionChoice(role: 'trial' | 'primary', inline: boolean) {
    if (inline) {
      setTrialTarget({ modelId: trialId, bindingId: '', unlinked: false });
      setTrialChosen(undefined);
      setInlineConnectionChoice('changed');
    } else {
      setPickerRole(role); setPickerError(connectionChanged);
    }
  }
  function selectTrialBinding(modelId: string, bindingId: string, linked: boolean, inline: boolean) {
    setTrialTarget({ modelId: inline ? trialId : modelId, bindingId, unlinked: !linked });
    setTrialChosen(undefined);
    setInlineConnectionChoice('idle');
    if (connect && connectionState !== 'editing') setConnectionHidden(true); else { setConnect(null); setConnectionHidden(false); }
    if (bindingId && modelId === primaryId) { setPrimaryId(''); setPrimaryBinding(''); setPrimarySelection(undefined); }
  }
  const chooseSavedBinding = async (role: 'trial' | 'primary', sourceId: string, bindingId: string, { alreadyReleased = false, inline = false }: ConnectionPickOptions = {}) => {
    const source = data?.management.sources.find(s => s.source_id === sourceId);
    const member = source?.models.find(m => m.binding_id === bindingId);
    const candidate = data?.options.candidates.find(c => c.binding_id === bindingId && c.routable);
    if (!source || !member || !candidate || !bindingUsable(source, member, candidate) || pickerBusyRef.current) return;
    if (role === 'trial' && connect && connectionState === 'editing' && !alreadyReleased && !(await releaseConnection())) return;
    const epoch = ++pickerEpoch.current, selection = role === 'trial' ? ++selectionEpoch.current : selectionEpoch.current;
    pickerBusyRef.current = true; setPickerBusy(true); setPickerError('');
    if (inline) setInlineConnectionChoice('checking');
    const current = await refresh(false, true, {source_id: sourceId, bindings:[{binding_id: bindingId, model_ref:member.model_ref, revision:member.revision}], skipCatalogForNonRegistered:true});
    if (!live.current || epoch !== pickerEpoch.current || selection !== selectionEpoch.current) return;
    pickerBusyRef.current = false; setPickerBusy(false);
    const freshSource = current?.management.sources.find(s => s.source_id === sourceId);
    const freshMember = freshSource?.models.find(m => m.binding_id === bindingId && m.model_ref === member.model_ref && m.revision === member.revision && m.catalog_configuration_id === member.catalog_configuration_id);
    const freshCandidate = current?.options.candidates.find(c => c.binding_id === bindingId && c.model_configuration_id === candidate.model_configuration_id);
    if (!freshSource || (inline && freshSource.revision !== source.revision) || !freshMember || !freshCandidate || !bindingUsable(freshSource, freshMember, freshCandidate, current)) {
      rejectConnectionChoice(role, inline);
      return;
    }
    if (role === 'trial') {
      const linked = freshMember.catalog_admitted && freshMember.catalog_configuration_id === (inline ? trialId : freshCandidate.model_configuration_id);
      selectTrialBinding(freshCandidate.model_configuration_id, bindingId, linked, inline);
    } else {
      primaryOrigin.current = {kind:'manual', agentId:mapping.agentId};
      setPrimaryId(freshCandidate.model_configuration_id); setPrimaryBinding(bindingId); setPrimarySelection(undefined); setChoosingPrimary(false);
    }
    setPickerRole(null);
  };
  const chooseRetainedBinding = async (role: 'trial' | 'primary', bindingId: string, { alreadyReleased = false, inline = false }: ConnectionPickOptions = {}) => {
    const candidate = data?.options.candidates.find(value => value.binding_id === bindingId);
    const prior = retainedApiFor(data, candidate, retainedApi);
    if (!candidate || !prior || pickerBusyRef.current) return;
    if (role === 'trial' && connect && connectionState === 'editing' && !alreadyReleased && !(await releaseConnection())) return;
    const epoch = ++pickerEpoch.current, selection = role === 'trial' ? ++selectionEpoch.current : selectionEpoch.current;
    pickerBusyRef.current = true; setPickerBusy(true); setPickerError('');
    if (inline) setInlineConnectionChoice('checking');
    const current = await refresh(false, true);
    if (!live.current || epoch !== pickerEpoch.current || selection !== selectionEpoch.current) return;
    pickerBusyRef.current = false; setPickerBusy(false);
    const freshCandidate = current?.options.candidates.find(value => value.binding_id === bindingId && value.model_configuration_id === candidate.model_configuration_id);
    const fresh = retainedApiFor(current, freshCandidate);
    if (!fresh || !freshCandidate || fresh.source_id !== prior.source_id || fresh.source_revision !== prior.source_revision || fresh.binding_revision !== prior.binding_revision || fresh.display_name !== prior.display_name) {
      rejectConnectionChoice(role, inline);
      return;
    }
    if (role === 'trial') {
      selectTrialBinding(freshCandidate.model_configuration_id, bindingId, true, inline);
    } else {
      primaryOrigin.current = {kind:'manual', agentId:mapping.agentId};
      setPrimaryId(freshCandidate.model_configuration_id); setPrimaryBinding(bindingId); setPrimarySelection(undefined); setChoosingPrimary(false);
    }
    setPickerRole(null);
  };
  const step = inspectOnly ? inspectionStep : mapped ? 4 : published ? 3 : review ? 2 : 1;
  const steps = [t('选择模型', 'Choose models'), t('核对并发布', 'Review and publish'), t('映射 Agent', 'Map the Agent'), t('开始使用', 'Start using it')];
  const inspectionMapping = inspectOnly && <TrialAgentChoice inspectOnly value={mapping} onChange={setMapping} language={language} />;
  const decisionService = classifierService(classifier);
  const inspectedDecision = services.find(view => view.service.id === decisionService?.id
    && view.service.revision === decisionService?.revision)?.service.name;
  const judgment = inspectOnly ? inspectionJudgment : reviewDraft?.smart.judgment ?? data?.options.authoring?.editor.smart.judgment;
  const inspectionReviewJudgment = { ...inspectionJudgment, degree: { ...inspectionJudgment.degree, simple_threshold_millis: threshold } };
  function showInspectionStep(next: number) {
    setInspectionStep(next);
    inspectionSteps.current?.querySelectorAll('button')[next - 1]?.focus();
  }
  function openTrialConnection() {
    if (inspectOnly) { setInspectConnection('trial'); return; }
    const model = trial?.catalog;
    if (!model || !canConnectTrial) return;
    const reuseRequestModelIds = referenceConnections && new Map(referenceConnections.reusable.flatMap(source =>
      source.requestId ? [[source.sourceId, source.requestId] as const] : []));
    connectionEpoch.current = ++selectionEpoch.current;
    setConnectionState('editing');
    setConnectionHidden(false);
    setConnect({ model, requestModelIds: scope?.requestModelIds, reuseRequestModelIds });
  }
  function inspectConnectedModels(role: 'trial' | 'primary') {
    const choices = role === 'trial' ? workspaceCandidates : workspaceCandidates.filter(candidate => candidate.model_configuration_id !== trialId);
    const selection = role === 'trial' ? inspectedTrial : inspectedPrimary;
    const nameCounts = new Map<string, number>();
    for (const { display_name } of choices) nameCounts.set(display_name, (nameCounts.get(display_name) ?? 0) + 1);
    return <label className="field"><span className="field-label">{t('选择已接入模型', 'Choose a connected model')}</span>
      <select className="input" value={selection?.binding_id ?? ''} disabled={!choices.length} onChange={event => {
        const candidate = choices.find(choice => choice.binding_id === event.target.value);
        if (!candidate) return;
        if (role === 'primary') { setPrimarySelection(undefined); setPrimaryBinding(candidate.binding_id); }
        else {
          setTrialChosen(undefined);
          setTrialTarget({ modelId: candidate.model_configuration_id, bindingId: candidate.binding_id, unlinked: false });
          if (candidate.model_configuration_id === inspectedPrimary?.model_configuration_id) setPrimaryBinding('');
        }
      }}>
        <option value="" disabled>{t('选择工作区模型', 'Choose a workspace model')}</option>
        {choices.map((candidate, index) => <option key={candidate.binding_id} value={candidate.binding_id}>{candidate.display_name}{(nameCounts.get(candidate.display_name) ?? 0) > 1 && ` · ${index + 1}`}</option>)}
      </select>
    </label>;
  }

  const setup = (data || inspectOnly) && <div className="trial-setup"><fieldset disabled={!inspectOnly && (catalogLoading || !mutable)} className="trial-fields">
    <p className="field-help trial-required-hint">{t('* 表示需要完成的项目', '* marks required items')}</p>
    {inspectOnly && (featured.length > 0 || inspectionCatalog?.models.some(model => model.origin.kind === 'feed')) && <TrialFeedDisclosure language={language} />}
    <section className="trial-card" data-trial-target="trial" tabIndex={-1}>
      <div className="trial-card-head"><h3>{t('要试用的模型', 'Model to try')}<TrialRequiredMark language={language} /></h3>{featured.length > 0 && <span>{t('由 hiroute.ai 维护的推荐', 'Featured by hiroute.ai')}</span>}</div>
      {recommendationState === 'error' && <p role="alert" className="oc-inline-error">{t('推荐模型暂时无法读取。', 'Recommended models could not be read.')} <button type="button" className="btn btn-quiet" onClick={() => void refreshRecommendations()}>{t('重试', 'Retry')}</button></p>}
      {recommendationState === 'loading' && <p role="status" className="field-help">{t('正在读取推荐模型…', 'Reading recommended models…')}</p>}
      <div className="trial-model-grid" role="group" aria-label={t('要试用的模型', 'Model to try')}>{cards.map(model => { const state = cardState(model); const actual = unlinkedTrial && model.model_configuration_id === trialId; const facts = actual ? null : model.catalog?.facts ?? null; return <button type="button" key={model.model_configuration_id} className={`trial-model-card${trialId === model.model_configuration_id ? ' selected' : ''}`} aria-pressed={trialId === model.model_configuration_id} disabled={!inspectOnly && model.availability.kind === 'needs_newer_client' && !actual} onClick={() => chooseTrial(model.model_configuration_id)}>
        <span className="trial-model-title"><strong>{actual ? trialName : model.display_name}</strong>{trialId === model.model_configuration_id && <UiIcon name="check" className="trial-model-check" />}</span>
        <span className="trial-model-meta">{inspectOnly ? model.catalog?.facts && publisherName(model.catalog.facts.publisher_id, language) : sourceLabel(model)}</span>
        {facts && <span className="model-fact-tags">{factTags(facts, language).map(tag => <span key={tag} className="badge no-dot">{tag}</span>)}</span>}
        {!inspectOnly && <span className="trial-model-note new-model-note">{t('从范围明确的小任务开始试用，并观察实际表现。', 'Start with a well-scoped task and observe the results.')}</span>}
        <span className={`trial-model-state ${state.tone}`}>{state.text}</span>
      </button>; })}</div>
      {inspectOnly ? <>
        {models.length > 0 && <label className="trial-other-model"><span>{t('目录中的其他模型', 'Other catalog models')}</span><select className="input" value={trial?.model_configuration_id ?? ''} onChange={event => chooseTrial(event.target.value)}><option value="">{t('选择要查看的模型', 'Select a model to inspect')}</option>{models.map(model => <option key={model.model_configuration_id} value={model.model_configuration_id}>{model.display_name}</option>)}</select></label>}
        {recommendationState === 'ready' && !featured.length && <p className="field-help">{t('暂无推荐。仍可查看已接入模型与新建接入的操作方式。', 'No featured models. You can still inspect how to select a saved model or create a connection.')}</p>}
        {inspectionOptions === undefined && <p className="field-help" role="status">{t('正在读取工作区模型…', 'Reading workspace models…')}</p>}
        {inspectionOptions === null && <p className="field-help" role="alert">{t('暂时无法核实工作区模型。', 'Workspace models could not be verified.')} <button type="button" className="btn btn-quiet" onClick={() => retryInspectionRead(value => value + 1)}>{t('重试', 'Retry')}</button></p>}
        {inspectionOptions && !workspaceCandidates.length && <p className="field-help">{t('工作区暂无可用于路由的模型。', 'The workspace has no routable models.')}</p>}
        {inspectConnectedModels('trial')}
        <button type="button" className="btn trial-inline-action" onClick={openTrialConnection}>{t('查看接入流程', 'Inspect connection setup')}</button>
      </> : <TrialConnectedModelSelect choices={connectedModels} selected={selectedTrial?.binding_id} language={language} busy={pickerBusy} expanded={pickerRole === 'trial' && !manageSource} onOpen={() => openPicker('trial')} />}
      {trial && !unlinkedTrial && <Disclosure className="trial-model-facts" label={t('版本与来源', 'Version and source')} language={language}>
        {trial.catalog?.origin.kind === 'feed' && <p className="field-help">{t(`模型信息来源：hiroute.ai 模型目录（${shortDate(trial.catalog.origin.as_of, language)} 资料日期，内容已校验）。`, `Model information: the hiroute.ai model directory (information as of ${shortDate(trial.catalog.origin.as_of, language)}, content validated).`)}</p>}
        {rollingIdentity(trial.identity_stability) && <p className="field-help">{t('供应商可能更新同名模型；后续证据可能混合多个版本。', 'The provider may update this model alias; later evidence may mix versions.')}</p>}
        <p className="field-help">{t('目录或公告日期不能证明当前接入实际使用的版本。', 'A catalog or announcement date does not prove the version served by this connection.')}</p>
      </Disclosure>}
      {inlineConnectionChoice === 'checking' && <p role="status" className="field-help">{t('正在确认所选接入…', 'Checking the selected connection…')}</p>}
      {inlineConnectionChoice === 'changed' && <p role="alert" className="oc-inline-error">{connectionChanged}</p>}
      {connectionPicker('trial')}
      {!inspectOnly && trialBinding && !selectedTrial && <p className="oc-inline-error" role="alert">{t('所选试用接入当前不可用，请重新选择。', 'The selected trial connection is unavailable. Choose again.')}</p>}
      {selectedTrial && <p className="field-help"><strong>{bindingInfo(selectedTrial.binding_id)?.member.display_name ?? selectedTrial.display_name}</strong> · {source(selectedTrial.binding_id) ?? t('来源未确认', 'Source unconfirmed')} · {sourceKind(selectedTrial.binding_id)}{explicitUnlinkedTrial && <> · {t('使用此接入中的模型，目录版本未核实', 'Using the model from this connection; catalog version unconfirmed')}</>}</p>}
      {!inspectOnly && !connect && reference && !canConnectTrial && (currentReferenceRead && !scope
        ? <p role="alert" className="oc-inline-error">{readScope
          ? t('读取期间接入发生了变化。', 'Connections changed while loading.')
          : t('暂时无法读取此模型的接入方式。', 'Connection options for this model could not be read.')} <button type="button" className="btn btn-quiet" onClick={() => {
            if (readScope) void refresh(false, true);
            setReferenceRetry(value => value + 1);
          }}>{t('重试', 'Retry')}</button></p>
        : <p role="status" className="field-help">{scope ? t('当前版本暂无支持此模型的接入产品。', 'This version has no connection product for this model.') : t('正在读取此模型的接入方式…', 'Reading connection options for this model…')}</p>)}
      {!connect && trial?.catalog && trialCandidates.length > 0 && <button type="button" className="btn btn-quiet trial-inline-action" disabled={!canConnectTrial} onClick={openTrialConnection}>{t('连接其他接入点', 'Connect another source')}</button>}
      {connectionHidden && <button type="button" className="btn btn-quiet trial-inline-action" data-trial-retry onClick={() => setConnectionHidden(false)}>{t('查看接入结果', 'Review connection result')}</button>}
      {reuseConnection && reuseHidden && <button type="button" className="btn" onClick={() => setReuseHidden(false)}>{t('查看接入结果', 'Review connection result')}</button>}
      {fieldError('trial') && <p id="trial-model-error" className="oc-inline-error">{fieldError('trial')}</p>}
      {reasoningPicker('trial')}
      {alias && <p className="field-help">{t('路由别名', 'Route alias')}: <code>{alias}</code></p>}
      {connect && data && <div className="trial-connect-card" hidden={connectionHidden}><TrialConnectModel key={connect.model.model_configuration_id} model={connect.model} language={language} management={data.management}
        requestModelIds={connect.requestModelIds} reuseRequestModelIds={connect.reuseRequestModelIds} onReuseSource={async (sourceId, options) => {
        const requestModelId = connect.reuseRequestModelIds?.get(sourceId);
        if ((connect.requestModelIds && !requestModelId) || !data.management.sources.some(source => source.source_id === sourceId && source.actions.includes('append_models')) || !await releaseConnection() || !live.current) return;
        const epoch = ++selectionEpoch.current;
        setConnect(null); setConnectionHidden(false); setConnectionState('editing');
        setReuseHidden(false); setReuseConnection({ model: connect.model, sourceId, epoch, options, requestModelId, requestModelIds: connect.requestModelIds });
      }} mutable={mutable} onOperation={operationRef} onResolve={receipt => refresh(false, true, receipt)} onReceipt={() => setSavedReceipt(true)} onSelectionIntent={() => { ++pickerEpoch.current; return ++selectionEpoch.current; }} onStateChange={setConnectionState} onBack={recoverable => { if (recoverable) setConnectionHidden(true); else { if (!replacingConnection.current) ++selectionEpoch.current; setConnect(null); setConnectionState('editing'); setConnectionHidden(false); } void refresh(); }} onSaved={(_result, selection, intent) => {
        if (!live.current || (intent ?? connectionEpoch.current) !== selectionEpoch.current) return false;
        setSavedConnections(values => [...new Set([...values, selection.source])]);
        setTrialTarget({ modelId: selection.modelId, bindingId: selection.bindingId, unlinked: !selection.linked });
        setTrialChosen(undefined); setInlineConnectionChoice('idle'); setConnect(null); setConnectionState('editing'); setConnectionHidden(false);
        void onRefresh(); return true;
      }} /></div>}
      {!connect && trial?.catalog && !unlinkedTrial && !trialCandidates.length && trial.availability.kind !== 'needs_newer_client' && data && <div className="trial-connect-card"><div><strong>{t(`先接入 ${trial.display_name}`, `Connect ${trial.display_name} first`)}</strong><p className="field-help">{reference
        ? t('检查会向所选服务发送测试请求，可能产生费用。API Key 保存在本机。', 'The check sends a test request to the selected service and may incur charges. The API key stays on this device.')
        : t('只读取这个服务的模型目录，不会发起付费推理。API Key 保存在本机。', 'Only the service model list is read; no paid inference runs. The API key stays on this device.')}</p></div><button type="button" className="btn btn-primary" disabled={!canConnectTrial} onClick={openTrialConnection}>{t('在此接入', 'Connect here')}</button></div>}
      <TrialProtectionExplanation classifier={classifier} language={language} />
    </section>
    <section className="trial-card trial-card-pair">
      <div className="trial-column" data-trial-target="primary" tabIndex={-1}>
        <h3>{t('主力模型', 'Primary model')}<TrialRequiredMark language={language} /></h3>
        {inspectOnly ? <>{inspectConnectedModels('primary')}{reasoningPicker('primary')}<button type="button" className="btn trial-inline-action" onClick={() => setInspectConnection('primary')}>{t('查看主力模型接入流程', 'Inspect Primary connection setup')}</button></> : <>
        <div className="actions"><button type="button" data-trial-focus className="btn" aria-invalid={!!fieldError('primary')} aria-describedby={fieldError('primary') ? 'trial-primary-error' : undefined} onClick={() => openPicker('primary')}>{t('选择已接入模型', 'Choose a connected model')}</button><button type="button" className="btn btn-quiet" onClick={() => onOpenModels?.()}>{t('添加模型…', 'Add a model…')}</button></div>
        {fieldError('primary') && <p id="trial-primary-error" className="oc-inline-error">{fieldError('primary')}</p>}
        {selectedPrimary && primary && !choosingPrimary ? <button type="button" className="trial-choice selected" aria-expanded={false} onClick={() => setChoosingPrimary(true)}><strong>{bindingInfo(selectedPrimary.binding_id)?.member.display_name ?? primary.display_name}</strong><span>{[source(selectedPrimary.binding_id) ?? t('来源未确认', 'Source unconfirmed'), sourceKind(selectedPrimary.binding_id), exactCatalogBinding(selectedPrimary.model_configuration_id, selectedPrimary.binding_id) ? '' : t('使用此接入中的模型，目录版本未核实', 'Using the model from this connection; catalog version unconfirmed'), primaryOrigin.current.kind === 'agent' && mappedAgent ? t(`来自 ${agentDisplayName(mappedAgent.agent_id, language)} 现在使用的模型`, `What ${agentDisplayName(mappedAgent.agent_id, language)} uses now`) : ''].filter(Boolean).join(' · ')}</span><em>{t('更换', 'Change')}</em></button>
          : <div className="trial-choice-list" role="group" aria-label={t('主力模型', 'Primary model')}>{(allPrimary ? primaryOptions : primaryOptions.slice(0, 4)).map(model => <button type="button" key={model.model_configuration_id} className={`trial-choice${primaryId === model.model_configuration_id ? ' selected' : ''}`} aria-pressed={primaryId === model.model_configuration_id} onClick={() => { primaryOrigin.current = { kind: 'manual', agentId: mapping.agentId }; setPrimaryId(model.model_configuration_id); setPrimaryBinding(''); setPrimarySelection(undefined); setChoosingPrimary(false); }}><strong>{model.display_name}</strong><span>{sourceLabel(model)}</span></button>)}{!allPrimary && primaryOptions.length > 4 && <button type="button" className="btn btn-quiet trial-inline-action" onClick={() => setAllPrimary(true)}>{t(`显示全部 ${primaryOptions.length} 个已连接模型`, `Show all ${primaryOptions.length} connected models`)}</button>}{!primaryOptions.length && <p className="field-help">{t('还没有其他已连接的模型。', 'No other connected model yet.')}</p>}</div>}
        {connectionPicker('primary')}
        {primaryId && !selectedPrimary && <p className="oc-inline-error" role="alert">{t('所选主力接入当前不可用，请重新选择。', 'The selected Primary connection is unavailable. Choose again.')}</p>}
        {reasoningPicker('primary')}
        <p className="field-help">{custom ? t('扩展选择主力组时使用此模型。仅在已保存配置明确指向单个模型时，才自动填入当前主力。', 'This model is used when the extension selects Primary. It is prefilled only when saved settings identify a single model.') : t('负责复杂任务和需要保护的轮次。仅在已保存配置明确指向单个模型时，才自动填入当前主力。', 'It takes complex tasks and turns that need protection. It is prefilled only when saved settings identify a single model.')}</p>
        <button type="button" className="btn btn-quiet trial-inline-action" onClick={() => setSubscriptions(true)}>{t('扫描本机订阅', 'Scan local subscriptions')}</button>
        </>}
      </div>
      <div className="trial-column trial-decision" data-trial-target="decision" tabIndex={-1}>
        <h3>{t('决策连接', 'Decision connection')}<TrialRequiredMark language={language} /></h3>
        <DecisionSelector classifier={classifier} smart allowHeuristic={false} announceError={false} trialFocus error={fieldError('decision')} services={services} language={language} onChange={value => { serviceTouched.current = true; setClassifier(value); }} onOpenServices={inspectOnly ? () => setInspectConnection('decision') : openDecision} />
        {inspectOnly && servicesLoading && <p className="field-help" role="status">{t('正在读取决策连接…', 'Reading decision connections…')}</p>}
        {servicesError && <p role="alert">{t('决策连接暂时无法读取。', 'Decision connections could not be read.')} <button type="button" data-trial-retry className="btn btn-quiet" onClick={() => void refreshServices()}>{t('重试', 'Retry')}</button></p>}
        <p className="field-help">{custom ? t('扩展直接选择执行组，可以提供仅用于观察的评分。', 'The extension selects the execution group directly and may provide scores for observation.') : t('试用需要给每个阶段打胜任分，所以不提供启发式规则。', 'A trial needs a competence score for every stage, so heuristic rules are not offered.')}</p>
      </div>
    </section>
    <section className="trial-card trial-card-pair">
      <div className="trial-column" data-trial-target="agent" tabIndex={-1}><h3>{t('接入的 Agent', 'Agent')}<TrialRequiredMark language={language} /></h3>{inspectionMapping || (agentRead.snapshot && <TrialAgentChoice snapshot={agentRead.snapshot} value={mapping} onChange={value => { mappingInitialized.current = true; if (value.agentId !== mapping.agentId) { ++selectionEpoch.current; ++pickerEpoch.current; primaryOrigin.current = { kind: 'unset', agentId: value.agentId }; setPrimaryId(''); setPrimaryBinding(''); setPrimarySelection(undefined); } setMapping(value); }} language={language} loading={agentRead.loading} presetTarget agentError={fieldError('agent')} presetError={fieldError('presets')} onRetry={() => void agentRead.refresh()} />)}{agentRead.error && <p role="alert">{t('Agent 配置暂时无法读取，请重试。', 'Agent settings could not be read. Retry.')}<button type="button" data-trial-retry className="btn btn-quiet" onClick={() => void agentRead.refresh(true)}>{t('重试', 'Retry')}</button></p>}</div>
      <div className="trial-column">
        <h3>{custom ? t('路由名称', 'Route name') : t('名称与起始信任度', 'Name and starting trust')}</h3>
        <label className="field" data-trial-target="name"><span className="field-label">{t('路由名称', 'Route name')}</span><input className="input" value={name ?? defaultName} placeholder={t('选好模型后自动填写', 'Filled in after choosing models')} aria-invalid={!!fieldError('name')} aria-describedby={fieldError('name') ? 'trial-name-error' : undefined} onChange={e => setName(e.target.value)} />{fieldError('name') && <span id="trial-name-error" className="oc-inline-error">{fieldError('name')}</span>}</label>
        {!custom && judgment && (inspectOnly || data?.options.authoring) && <><div data-trial-target="trust"><TrustLevelControl context="initial-trial" id="trial-initial" language={language} classifier={classifier} value={{ ...judgment, degree: { ...judgment.degree, simple_threshold_millis: threshold } }} onChange={value => setThreshold(value.degree.simple_threshold_millis)} /></div>
        <Disclosure className="trial-criteria" label={t('胜任评分标准', 'Competence criteria')} language={language}><p>{criteriaHelp}</p>{!inspectOnly && <p className="field-help">{t('下一步核对时可以修改实际提示词。', 'You can edit the actual prompt in the next step.')}</p>}</Disclosure></>}
      </div>
    </section>
    </fieldset>
    {attempted && readiness.blockers.length > 0 && <div className="trial-validation-summary callout warn" role="alert"><strong>{t(`还需完成 ${readiness.blockers.length} 项才能继续`, `Complete ${readiness.blockers.length} items before continuing`)}</strong><ul>{readiness.blockers.map(blocker => <li key={blocker.code}><button type="button" className="btn btn-quiet" onClick={() => focusBlocker(blocker)}>{blocker.message}</button></li>)}</ul></div>}
    {inspectOnly ? <div className="trial-footer">
      <button type="button" className="btn" onClick={leave}>{t('返回首页', 'Back to Home')}</button>
      <button type="button" className="btn btn-primary" onClick={() => showInspectionStep(2)}>{t('查看核对步骤', 'Inspect the review step')}</button>
    </div> : <div className="trial-footer" data-trial-target="refresh">
      <button type="button" className="btn" onClick={leave}>{t('取消', 'Cancel')}</button>
      <span className="trial-footer-hint" role="status">{missing}</span>
      <button type="button" data-trial-retry className="btn btn-quiet" disabled={catalogLoading} onClick={() => void refresh(true)}>{t('刷新可用状态', 'Refresh availability')}</button>
      <button type="button" className="btn btn-primary" disabled={catalogLoading || !mutable || readiness.systemBlocked} onClick={() => {
        setAttempted(true);
        if (!ready) { if (readiness.blockers[0]) focusBlocker(readiness.blockers[0]); return; }
        if (!selectedTrial || !selectedPrimary || !trialReasoning || !primaryReasoning || classifier.kind === 'local_rules') return;
        if (!data?.options.authoring) return;
        const editor = structuredClone(reviewDraft ?? data.options.authoring.editor); editor.mode = 'smart_saving';
        if (!reviewDraft || reviewDraft.smart.economy[0]?.binding_id !== trialReasoning.selection.binding_id) editor.custom_alias = alias;
        editor.display_name = name ?? defaultName;
        if (!reviewDraft) editor.purpose = custom ? t('由自定义扩展选择执行组，观察新模型在自己任务中的表现。', 'Let the custom extension choose the execution group and observe the new model on your own tasks.') : t('在主力保护下试用新模型，根据自己的任务证据调整路由。', 'Try a new model with Primary protection and adjust routing using evidence from your own tasks.');
        editor.smart.economy = [trialReasoning.selection, ...(reviewDraft?.smart.economy.slice(1) ?? [])]; editor.smart.primary = [primaryReasoning.selection, ...(reviewDraft?.smart.primary.slice(1) ?? [])];
        editor.smart.classifier = structuredClone(classifier);
        if (!custom) { if (!nativeInitialized.current) { if (!reviewDraft) { editor.smart.judgment.competence.standard = 'custom'; editor.smart.judgment.competence.criteria[0] = trialCriteria; } nativeInitialized.current = true; } editor.smart.judgment.degree.simple_threshold_millis = threshold; }
        setReview(editor);
      }}>{t('检查改动', 'Review changes')}</button>
    </div>}
  </div>;
  return <ProductPage className="trial-page" title={t('试用新模型', 'Try a new model')} subtitle={custom ? t('由自定义扩展选择执行组。发布前会列出全部改动。', 'Your custom extension chooses the execution group. Every change is listed before publishing.') : t('新模型先上，主力兜底。发布前会列出全部改动。', 'The new model goes first and Primary catches what it misses. Every change is listed before publishing.')} actions={<button ref={backButton} type="button" className="btn btn-quiet" onClick={leave}><UiIcon name="arrowLeft" />{t('返回', 'Back')}</button>}>
    <div className="trial-wizard">
      <ol className="trial-steps" ref={inspectionSteps} aria-label={t('试用步骤', 'Trial steps')}>{steps.map((label, i) => inspectOnly
        ? <li key={label}><button type="button" className="btn btn-quiet" aria-current={i + 1 === step ? 'step' : undefined} onClick={() => setInspectionStep(i + 1)}>{i + 1}. {label}</button></li>
        : <li key={label} className={i + 1 < step ? 'done' : i + 1 === step ? 'current' : undefined} aria-current={i + 1 === step ? 'step' : undefined}><span>{i + 1}</span>{label}</li>)}</ol>
      {inspectOnly && <p className="callout" role="note">{t('选择仅用于预览。请在 HiRoute Desktop 完成试用配置、发布和工作站映射。', 'Selections apply to this preview. Complete trial configuration, publication and workstation mapping in HiRoute Desktop.')}</p>}
      {!inspectOnly && data?.availability.models.some(model => model.origin.kind === 'feed') && <FeedDisclosure language={language} mutable={mutable} />}
      {error && <div className="callout warn" role="alert"><p>{error}</p><button className="btn" onClick={() => void refresh()}>{t('重试', 'Retry')}</button></div>}
      {savedConnections.length > 0 ? <p className="trial-saved" role="status">{t('本次已保存接入：', 'Connections saved in this flow: ')}{savedConnections.join(' · ')}</p> : savedReceipt && <p className="trial-saved" role="status">{t('接入已保存；请选择实际可用的模型。', 'Connection saved; choose an available model.')}</p>}
      {setup && <div hidden={inspectOnly ? step !== 1 : !!review || !!published}>{setup}</div>}
      {inspectOnly ? <>
        {step === 2 && <section className="trial-card trial-review-card"><h3>{t('核对改动', 'Review changes')}</h3>
          <label className="field"><span className="field-label">{t('路由名称', 'Route name')}</span><input className="input" value={name ?? defaultName} onChange={event => setName(event.target.value)} /></label>
          <label className="field"><span className="field-label">{t('使用场景（选填）', 'Purpose (optional)')}</span><input className="input" value={inspectionPurpose} onChange={event => setInspectionPurpose(event.target.value)} maxLength={512} /></label>
          <dl className="recommendation-review">
            <div><dt>{t('怎样使用模型', 'How to use models')}</dt><dd>{t('按难度分流', 'Difficulty routing')}</dd></div>
            <div><dt>{t('常规模型', 'Regular model')}</dt><dd>{inspectedTrial?.display_name ?? (trial ? `${trial.display_name} · ${t('接入未核实', 'Connection unverified')}` : t('尚未选择', 'Unselected'))}</dd></div>
            <div><dt>{t('主力模型', 'Primary model')}</dt><dd>{inspectedPrimary?.display_name ?? t('尚未选择', 'Unselected')}</dd></div>
            <div><dt>{t('决策连接', 'Decision connection')}</dt><dd>{custom ? t('自定义扩展', 'Custom extension') : t('决策模型', 'Decision model')} · {inspectedDecision ?? t('尚未选择', 'Unselected')}</dd></div>
            <div><dt>Agent</dt><dd>{mapping.agentId ? agentDisplayName(mapping.agentId, language) : t('尚未选择', 'Unselected')}{agentEcosystem(mapping.agentId) === 'claude' && mapping.presets.length > 0 && ` · ${mapping.presets.join(', ')}`}</dd></div>
          </dl>
          <RouteReasoningPolicy followRequest={inspectionFollowRequest} difficultyRouting language={language} onChange={setInspectionFollowRequest} />
          {!custom && <Disclosure label={t(`判断设置 · ${judgmentSummary(inspectionReviewJudgment, true, language)}`, `Judgment settings · ${judgmentSummary(inspectionReviewJudgment, true, language)}`)} language={language}>
            <JudgmentFields value={inspectionReviewJudgment} onChange={value => {
              setInspectionJudgment(value); setThreshold(value.degree.simple_threshold_millis);
            }} id="trial-inspection-review" native language={language} />
          </Disclosure>}
          <Disclosure label={t('上下文与等待时间', 'Context and wait time')} language={language}>
            <div className="plan-runtime-grid">
              <label className="field"><span className="field-label">{t('上下文窗口', 'Context window')}</span>
                <select className="select" value="" disabled><option value="">{t('在桌面端核实', 'Verify in Desktop')}</option><option value="auto">{t('自动（默认）', 'Automatic (default)')}</option><option value="custom">{t('自定义', 'Custom')}</option></select>
              </label>
              <label className="field"><span className="field-label">{t('单次请求最长等待（秒）', 'Maximum wait per request (seconds)')}</span>
                <input className="input" type="number" placeholder={t('在桌面端设置', 'Set in Desktop')} disabled />
              </label>
            </div>
            <p className="field-help">{t('可用上下文与 Agent 能力取决于实际核实的模型组合。', 'Available context and Agent capabilities depend on the verified model combination.')}</p>
          </Disclosure>
          <TrialReviewActions language={language} onBack={() => showInspectionStep(1)} />
        </section>}
        {step === 3 && <section className="trial-card trial-mapping"><h3>{steps[2]}</h3>
          <p className="field-help">{t('发布路由之后，桌面端会核对 Agent 的实际设置，再写入选定的映射。', 'After publication, Desktop checks the Agent’s current settings before applying the selected mapping.')}</p>
          {inspectionMapping}
          <div className="actions">
            <button type="button" className="btn btn-primary" disabled>{t('检查并映射 Agent', 'Review and map Agent')}</button>
            {mapping.agentId && <button type="button" className="btn btn-quiet" onClick={() => onOpenAgent(mapping.agentId)}>{t('查看 Agent 配置', 'Inspect Agent settings')}</button>}
          </div>
        </section>}
        {step === 4 && <section className="trial-card"><h3>{steps[3]}</h3>
          <p className="field-help">{t('在工作站确认映射后，启动新会话，再从时间线观察路由。', 'After confirming the mapping on the workstation, start a new session and inspect its routing timeline.')}</p>
          {(!mapping.agentId || agentEcosystem(mapping.agentId) === 'codex') && <TrialCodexHandoffInspection desktop={mapping.agentId === 'agent_codex_desktop'} language={language} />}
          <section className="trial-setup" aria-label={t('试用会话与表现', 'Trial session and performance')}>
            <p className="field-help">{t('此预览没有已发布的试用路由或已核实的试用会话。', 'This preview has no published trial route or verified trial session.')}</p>
            <div className="actions">
              <button type="button" className="btn" disabled>{t('观察此会话', 'Watch this session')}</button>
              <button type="button" className="btn" disabled>{t('查看模型表现', 'View model performance')}</button>
              {onOpenSessions && <button type="button" className="btn btn-quiet" onClick={() => onOpenSessions()}>{t('查看会话时间线', 'View session timelines')}</button>}
            </div>
          </section>
        </section>}
      </> : published ? <section className="trial-card"><TrialAgentMapping onConfirmed={() => setMapped(true)} onOpenPerformance={() => onOpenPerformance?.(published)} onOpenSessions={onOpenSessions} plan={published} initial={mapping} initialChoices={agentRead.snapshot} language={language} mutable={mutable} onOperation={operationRef} onChanged={() => void onRefresh()} onOpenAgent={onOpenAgent} /></section>
        : review ? <section className="trial-card trial-review-card"><div className="trial-card-head"><h3>{t('核对改动', 'Review changes')}</h3><span>{t('将映射', 'Mapping to review')}: {agentDisplayName(mapping.agentId, language)}{agentEcosystem(mapping.agentId) === 'claude' ? ` · ${mapping.presets.join(', ')}` : ''}</span></div><TrialReview ref={reviewHandle} editor={review} previewAgentId={mapping.agentId} language={language} mutable={mutable} snapshot={snapshot} operation={operation} onOperation={onOperation} onRefresh={onRefresh} onPublished={setPublished} onPendingChange={setPersistencePending} onRepresentedOperations={onRepresentedOperations} onClose={onClose} onBack={backToSetup} onOpenServices={openDecision} /></section>
        : !setup && !error ? <p role="status">{t('正在读取配置…', 'Reading configuration…')}</p> : null}
    </div>
    {inspectOnly && inspectConnection && <TrialConnectionInspection kind={inspectConnection} modelName={inspectConnection === 'trial' ? trial?.display_name : undefined} customDecision={custom} language={language} onClose={() => setInspectConnection(null)} />}
    {reasoningRole && (() => { const candidate = reasoningRole === 'trial' ? inspectedTrial ?? selectedTrial : inspectedPrimary ?? selectedPrimary; const result = candidate && trialSelection(candidate, reasoningRole === 'trial' ? trialChosen : primarySelection); return candidate && result ? <ReasoningDialog name={candidate.display_name} native={candidate.reasoning} value={result.selection.reasoning} language={language} onClose={() => setReasoningRole(null)} onApply={reasoning => { const selection = { binding_id: candidate.binding_id, reasoning }; if (reasoningRole === 'trial') setTrialChosen(selection); else { primaryOrigin.current = { kind: 'manual', agentId: mapping.agentId }; setPrimarySelection(selection); } setReasoningRole(null); }} /> : null; })()}
    {pickerRole && !manageSource && !subscriptions && data && <Dialog open title={t('选择已接入模型', 'Choose a connected model')} closeLabel={t('返回试用', 'Back to trial')} onClose={closePicker} className="trial-dialog">
      <div className="trial-picker"><p className="field-help">{t('选择此角色使用的实际模型；不会创建接入或发起推理。', 'Choose the actual model for this role. This does not create a connection or run inference.')}</p>{pickerBusy && <p role="status">{t('正在确认所选接入…', 'Checking the selected connection…')}</p>}{pickerError && <p role="alert" className="oc-inline-error">{pickerError}</p>}
        {data.management.sources.map(source => <section className="trial-picker-source" key={source.source_id}>
          <h3>{source.display_name}{data.management.sources.filter(s => s.display_name === source.display_name).length > 1 ? ` · ${data.management.sources.filter(s => s.display_name === source.display_name).indexOf(source) + 1}` : ''} <span className="badge no-dot">{source.access_kind === 'subscription' ? t('订阅', 'Subscription') : source.access_kind === 'api' ? 'API' : t('类型未知', 'Unknown type')}</span></h3>
          {source.models.map(member => { const candidate = data.options.candidates.find(c => c.binding_id === member.binding_id); const sameAsTrial = pickerRole === 'primary' && isTrialModel(candidate?.model_configuration_id); const available = bindingUsable(source, member, candidate) && !sameAsTrial; const recommended = available && exactCatalogBinding(pickerRole === 'trial' ? trialId : primaryId, member.binding_id); return <div className="trial-picker-row" key={member.binding_id}><button type="button" className="trial-choice" disabled={!available} aria-disabled={pickerBusy || !available} onClick={() => void chooseSavedBinding(pickerRole, source.source_id, member.binding_id)}><strong>{member.display_name}</strong><span>{member.upstream_model_id}{recommended ? ` · ${t('与推荐模型匹配', 'Matches recommendation')}` : ` · ${t('其他已接入模型', 'Other connected models')}`}</span>{!available && <span>{sameAsTrial ? t('已选为试用模型，请为主力选择其他模型。', 'Already selected for trial. Choose a different Primary model.') : unavailableReason(source, member)}</span>}</button>{pickerRole === 'primary' && !available && !sameAsTrial && <button type="button" className="btn btn-quiet" disabled={pickerBusy} onClick={() => { setAppendIntent(false); setManageSource(source.source_id); }}>{t('检查接入', 'Review connection')}</button>}</div>; })}
          {pickerRole === 'primary' && source.actions.includes('append_models') && <button type="button" className="btn btn-quiet" disabled={pickerBusy} onClick={() => { setAppendIntent(true); setManageSource(source.source_id); }}>{t('向此接入添加模型', 'Add model to this connection')}</button>}
        </section>)}
        {data.management.retained_api_connections.map(connection => {
          const candidate = data.options.candidates.find(value => value.binding_id === connection.binding_id);
          const exact = retainedApiFor(data, candidate, retainedApi);
          const sameAsTrial = pickerRole === 'primary' && isTrialModel(candidate?.model_configuration_id);
          const available = !!exact && !sameAsTrial;
          return <section className="trial-picker-source" key={`retained-${connection.binding_id}`}>
            <h3>{connection.display_name} <span className="badge no-dot">API</span></h3>
            <div className="trial-picker-row"><button type="button" className="trial-choice" disabled={!available} aria-disabled={pickerBusy || !available} onClick={() => void chooseRetainedBinding(pickerRole, connection.binding_id)}><strong>{candidate?.display_name ?? t('模型不可用', 'Unavailable model')}</strong><span>{available ? t('已保存的 API 模型', 'Saved API model') : sameAsTrial ? t('已选为试用模型，请为主力选择其他模型。', 'Already selected for trial. Choose a different Primary model.') : t('此接入当前不可用。', 'This connection is currently unavailable.')}</span></button></div>
          </section>;
        })}
        {!data.management.sources.length && !data.management.retained_api_connections.length && <p>{t('还没有已保存的接入。', 'No saved connections yet.')}</p>}
        <div className="actions"><button type="button" className="btn" disabled={pickerBusy} onClick={() => { closePicker(); void (async () => { if (!connect || connectionState !== 'editing' || await releaseConnection()) onOpenModels?.(); })(); }}>{t('添加模型…', 'Add a model…')}</button></div>
      </div>
    </Dialog>}
    {pickerRole && manageSource && <Dialog open title={t('管理所选接入', 'Manage selected connection')} closeLabel={t('返回已接入模型', 'Back to connected models')} onClose={() => void (async () => { if (await requestEditorReplacement('models')) { setManageSource(null); setAppendIntent(false); void refresh(false, true); } })()} className="trial-dialog"><ModelManagementPage agents={agentRead.snapshot?.choices} language={language} active trustedAuthority={mutable} initialSourceId={manageSource} startAppending={appendIntent} scanOnMount={false} onOperation={operationRef} onRecoveryRefresh={() => void refresh()} onChanged={() => { void refresh(false, true); void onRefresh(); }} plans={snapshot?.catalog.plans} /></Dialog>}
    {decision && <Dialog open title={decisionSource ? t('管理 API 接入', 'Manage API connection') : t('决策模型', 'Decision model')} closeLabel={decisionSource ? t('返回决策模型', 'Back to decision model') : t('返回试用', 'Back to trial')} onClose={() => void (decisionSource ? returnToDecision() : closeDecision())} className="trial-dialog">
      <div hidden={!!decisionSource}><DecisionServicesPage language={language} active mutable={mutable} intent={decision} plans={snapshot?.catalog.plans} drafts={snapshot?.catalog.drafts} sourceRefreshKey={sourceRefreshKey} returnLabel={t('返回试用', 'Back to trial')} onChanged={() => void refreshServices()} onReturn={() => void closeDecision()} onManageSource={sourceId => setDecisionSource(sourceId)} onUse={service => { serviceTouched.current = true; decisionSelect.current?.(service); setDecision(null); void refreshServices(); }} /></div>
      {decisionSource && <><div className="decision-detour" role="note"><button type="button" className="btn btn-quiet" onClick={() => void returnToDecision()}><UiIcon name="arrowLeft" />{t('返回决策模型 — 草稿已保留', 'Back to decision model — draft retained')}</button></div><ModelManagementPage agents={agentRead.snapshot?.choices} language={language} active trustedAuthority={mutable} initialSourceId={decisionSource} scanOnMount={false} onOperation={operationRef} onRecoveryRefresh={() => void refresh()} onChanged={() => { void refresh(false, true); void onRefresh(); }} plans={snapshot?.catalog.plans} /></>}
    </Dialog>}
    {reuseConnection && <TrialReuseConnection visible={!reuseHidden} key={`${reuseConnection.sourceId}:${reuseConnection.epoch}`} model={reuseConnection.model} sourceId={reuseConnection.sourceId} options={reuseConnection.options} requestModelId={reuseConnection.requestModelId} requestModelIds={reuseConnection.requestModelIds} language={language} mutable={mutable} onOperation={operationRef} onClose={recoverable => { if (recoverable) setReuseHidden(true); else { ++selectionEpoch.current; setReuseConnection(null); } }} onUse={async (selected: ReusedTrialBinding) => {
        const context = reuseConnection;
        const [current, identities] = await Promise.all([
          refresh(false, true),
          context.requestModelIds ? invoke<ManagementSnapshot>('compute_management_snapshot') : undefined,
        ]);
        if (!live.current) return false;
        const source = current?.management.sources.find(source => source.source_id === selected.sourceId);
        const member = source?.models.find(member => member.binding_id === selected.bindingId && member.model_ref === selected.modelRef && member.revision === selected.revision);
        const candidate = current?.options.candidates.find(candidate => candidate.binding_id === selected.bindingId);
        if (!source || !member || !candidate) return false;
        if (context.epoch !== selectionEpoch.current) {
          setSavedConnections(values => [...new Set([...values, source.display_name])]);
          setReuseConnection(active => active?.epoch === context.epoch ? null : active);
          void onRefresh(); return true;
        }
        if (!bindingUsable(source, member, candidate, current)) return false;
        if (current && context.requestModelIds && !recommendationConnections(current, context.model, context.requestModelIds, identities).ready.some(
          connection => connection.bindingId === selected.bindingId && connection.sourceId === selected.sourceId
            && connection.modelRef === selected.modelRef && connection.revision === selected.revision,
        )) return false;
        setTrialTarget({ modelId: candidate.model_configuration_id, bindingId: selected.bindingId,
          unlinked: !member.catalog_admitted || member.catalog_configuration_id !== candidate.model_configuration_id });
        setTrialChosen(undefined);
        setInlineConnectionChoice('idle');
        setSavedConnections(values => [...new Set([...values, source.display_name])]);
        if (candidate.model_configuration_id === primaryId) { setPrimaryId(''); setPrimaryBinding(''); setPrimarySelection(undefined); }
        setReuseConnection(null); void onRefresh(); return true;
      }} />}
    {subscriptions && <Dialog open title={t('复用本机订阅', 'Reuse a local subscription')} closeLabel={t('返回试用', 'Back to trial')} onClose={() => void (async () => { if (await requestEditorReplacement('models')) { setSubscriptions(false); void refresh(); } })()} className="trial-dialog"><ModelManagementPage agents={agentRead.snapshot?.choices} language={language} active trustedAuthority={mutable} startScanning onOperation={operationRef} onRecoveryRefresh={() => void refresh()} onChanged={() => { void refresh(); void onRefresh(); }} plans={snapshot?.catalog.plans} /></Dialog>}
  </ProductPage>;
}
