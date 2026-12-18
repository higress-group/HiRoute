import { SecretTransportWarning } from './host/ConsoleUi';
import './features/agents/agent-capabilities.css';
import { AgentDiscoveryFeedback } from './features/agents/AgentDiscoveryFeedback';
import { AgentSkillDetails } from './features/agents/AgentSkillDetails';
import { AgentCapabilityRow } from './features/agents/AgentCapabilityRow';
import { AgentUsageDetails } from './features/agents/AgentUsageDetails';
import './features/agents/agent-details.css';
import { loadAgentDiscoveryTargets, saveAgentDiscoveryTargets } from './features/agents/discovery';
import { PreviousRouting } from './features/agents/PreviousRouting';
import { CodexAccessPanel } from './features/agents/CodexAccessPanel';
import { CodexDesktopPanel } from './features/agents/CodexDesktopPanel';
import { codexDesktopLaunchCommand, nativeCodexDesktopLaunch } from './features/agents/codex-desktop-launch';
import { confirmedCodexLaunchCommand, type PendingCodexLaunchCopy } from './features/agents/codex-launch';
import { BrandIcon, Dialog, Disclosure, ProductPage, TabList, UiIcon, copyText } from './ui';
import { confirmDiscard, useDiscardGuard } from './ui/discard-guard';
import React, { useEffect, useRef, useState } from 'react';
import { hostCapabilities, invoke } from './host';
import { agentEditorSeed, withModelSelection, agentModelFormInvalid, editorFingerprint, EMPTY_EDITOR_VALUES, type AgentEditorValues } from './features/agents/editor-state';
import { AgentSettingsFeedback } from './features/agents/AgentSettingsFeedback';
import { AgentModelEditor, modelSelectionSummary } from './features/agents/AgentModelEditor';
import { HermesRootFields } from './features/agents/HermesRootFields';
import { agentBrand, agentDisplayName, agentEcosystem, agentPageEntries, agentSupportsCollaboration, agentSupportsManagement, agentSupportsModelRouting } from './features/agents/ecosystems';
import { managementAgentId, managementContext, sharedManagement } from './features/agents/management-context';
import { agentHasNoModelConnection, agentModelStatus } from './features/agents/status';
import { collaborationCheckFailureMessage } from './features/agents/collaboration-check-feedback';
import { agentSettingsSpec, agentTokenSpec, prerequisiteCheck } from './features/agents/settings-request';
import type {
  Agent, AgentSnapshot, AgentFacet as Facet, AgentCheckScope as CheckScope,
  AgentCollaborationTriggerMode, AgentNativeTarget, ModelStatus, Preview, Outcome,
} from './features/agents/types';
import { AgentTasks, type AgentTask, type AgentTaskRead } from './features/AgentTasks';
import type { OperationReference } from './features/model-connections/types';
import { safeDiagnosticCode } from './error-code';
import {
  agentActionErrorMessage,
  agentSettingsFailureMessage,
  agentDisableMessage,
  classifyAgentMutation,
} from './features/agents/mutation-feedback';

export type {
  Agent, AgentSnapshot, AgentFixedModel, AgentModelSurface, AgentReasoningSelection,
  AgentNativeReasoning, ModelStatus, CollaborationStatus,
} from './features/agents/types';

type Editor = { agentKey: string; context: string | null; facet: Facet };
type ModelReadback = {
  settings: ModelStatus & { context_id: string };
  plans: AgentSnapshot['plans'];
  trusted_authority: boolean;
};

export function desktopErrorCode(error: unknown): string {
  return safeDiagnosticCode(error, 'AGENT_UNAVAILABLE');
}

export function Agents({
  language,
  onMutation,
  onOperation,
  operation = null,
  onUnverifiedOperation,
  initialAgentId = null,
  initialFacet = 'model',
  refreshVersion = 0,
  mutationAllowed = true,
  management = false,
  taskRead = { status: 'unavailable' },
  initialTab = 'configuration',
  initialTaskId = null,
  onTaskCancel,
  onTaskConfirmResidual,
  onOpenTaskSession,
  onOpenTasks,
  onLoadMoreTasks,
  onReadTask,
  onLoadTaskResult,
  onCreatePlan,
  active = true,
}: {
  language: 'zh' | 'en';
  onMutation: () => void;
  onOperation?: (operation: OperationReference, presentation: { kind: 'agent-settings'; target: string }) => void;
  operation?: OperationReference | null;
  onUnverifiedOperation?: (presentation: { kind: 'agent-settings'; target: string }) => void;
  initialAgentId?: string | null;
  initialFacet?: Facet;
  refreshVersion?: number;
  mutationAllowed?: boolean;
  management?: boolean;
  taskRead?: AgentTaskRead;
  initialTab?: 'configuration' | 'tasks';
  initialTaskId?: string | null;
  onTaskConfirmResidual?: (task: AgentTask) => Promise<AgentTask>;
  onTaskCancel?: (task: AgentTask, onAccepted?: (status: AgentTask['status']) => void) => Promise<AgentTask['status']>;
  onOpenTaskSession?: (sessionId: string) => void;
  onOpenTasks?: () => void;
  onLoadMoreTasks?: () => Promise<{ tasks: AgentTask[]; hasMore: boolean }>;
  onReadTask?: (task: AgentTask) => Promise<AgentTask>;
  onLoadTaskResult?: (task: AgentTask) => Promise<AgentTask>;
  onCreatePlan?: () => void;
  active?: boolean;
}) {
  const zh = language === 'zh';
  const text = (cn: string, en: string) => (zh ? cn : en);
  const reviewSettings = text('审阅配置', 'Review settings');
  const [snapshot, setSnapshot] = useState<AgentSnapshot | null>(null);
  const [busy, setBusy] = useState(false);
  const [desktopLaunching, setDesktopLaunching] = useState(false);
  const [desktopFeedback, setDesktopFeedback] = useState<{ code?: string; message: string } | null>(null);
  const [connectionDetailsOpen, setConnectionDetailsOpen] = useState(management);
  const [busyText, setBusyText] = useState('');
  const hermesTargets = useRef<AgentNativeTarget[]>(management ? [] : loadAgentDiscoveryTargets());
  const [scanning, setScanning] = useState(false);
  const [hermesRootOpen, setHermesRootOpen] = useState(false);
  const [hermesRoot, setHermesRoot] = useState('');
  const agentKey = (agent: Agent) => agent.agent_id === 'agent_hermes_default'
    ? `${agent.agent_id}:${agent.native_target?.config_root ?? agent.context_id ?? ''}` : agent.agent_id;
  const [loadError, setLoadError] = useState('');
  const [actionError, setActionErrorCode] = useState('');
  const [actionErrorHint, setActionErrorHint] = useState<string | null>(null);
  function setActionError(code: string) {
    setActionErrorCode(code);
    setActionErrorHint(null);
  }
  function setActionFailure(error: unknown) {
    setActionErrorCode(desktopErrorCode(error));
    setActionErrorHint(agentSettingsFailureMessage(error, language) ?? collaborationCheckFailureMessage(error, language));
  }
  const [notice, setNotice] = useState('');
  const [tokenEditing, setTokenEditing] = useState(false);
  const [tokenDraft, setTokenDraft] = useState('');
  const [selectedAgent, setSelectedAgent] = useState<string | null>(initialAgentId);
  const detailPane = useRef<HTMLElement | null>(null);
  useEffect(() => {
    setConnectionDetailsOpen(management);
    if (detailPane.current) detailPane.current.scrollTop = 0;
  }, [management, selectedAgent]);
  const selectedAgentRef = useRef(selectedAgent);
  selectedAgentRef.current = selectedAgent;
  const [codexMode, setCodexMode] = useState<'profile' | 'root'>('profile');
  const [showAgentList, setShowAgentList] = useState(false);
  const [tab, setTab] = useState<'configuration' | 'tasks'>(initialTab);
  const agentName = (agent: Agent) => agentDisplayName(agent.agent_id, language);
  const [editor, setEditor] = useState<Editor | null>(null);
  const [editorValues, setEditorValues] = useState<AgentEditorValues>(EMPTY_EDITOR_VALUES);
  const [restoreNativeModel, setRestoreNativeModel] = useState('');
  const [selectionKnown, setSelectionKnown] = useState(false);
  const [baselineCodexMode, setBaselineCodexMode] = useState<'profile' | 'root'>('profile');
  const [pendingLaunchCopy, setPendingLaunchCopy] = useState<PendingCodexLaunchCopy | null>(null);
  const [pendingDisable, setPendingDisable] = useState<string | null>(null);
  const [baseline, setBaseline] = useState('');
  const fingerprint = editorFingerprint(editorValues);
  const dirty = !management && !!editor && (fingerprint !== baseline || codexMode !== baselineCodexMode);
  useDiscardGuard('agents', dirty, language, confirmEditorReplacement);
  const queryGeneration = useRef(0);
  const [preview, setPreview] = useState<Preview | null>(null);
  const trigger = useRef<HTMLElement | null>(null);
  const firstField = useRef<HTMLElement | null>(null);
  const initialTargetHandled = useRef(false);

  async function refresh(requestedTarget?: Agent) {
    const target = management ? undefined : requestedTarget;
    const epoch = ++queryGeneration.current;
    setScanning(true);
    try {
      const result = await invoke<AgentSnapshot>('agent_snapshot', {
        nativeTargets: target?.context_id ? (target.native_target ? [target.native_target] : []) : hermesTargets.current,
        ...(target?.context_id ? { contextId: target.context_id } : {}),
      });
      if (epoch === queryGeneration.current) {
        if (target?.context_id) {
          const exact = result.agents.find(agent => agent.context_id === target.context_id
            && agentKey(agent) === agentKey(target));
          if (!exact) throw { code: 'AGENT_STATUS_UNAVAILABLE' };
          setSnapshot(current => ({ ...result, agents: (current?.agents ?? result.agents).map(agent =>
            agentKey(agent) === agentKey(target) ? exact
              : { ...agent, settings: null, status_error: 'AGENT_STATUS_UNVERIFIED' }) }));
        } else setSnapshot(result);
        setLoadError('');
        return target && result.trusted_authority ? result.agents.find(agent => agent.context_id === target.context_id && agentKey(agent) === agentKey(target)) : undefined;
      }
    } catch (caught) {
      if (epoch === queryGeneration.current) setLoadError(desktopErrorCode(caught));
    } finally { if (epoch === queryGeneration.current) setScanning(false); }
  }
  async function refreshModel(target: Agent) {
    // Codex access-mode metadata and Hermes roots still need their full scoped read.
    if (!target.context_id || target.codex_access || target.agent_id === 'agent_codex_default'
      || target.native_target || target.agent_id === 'agent_hermes_default') return refresh(target);
    const epoch = ++queryGeneration.current;
    setScanning(true);
    try {
      // The existing model projection verifies current file/grant/publication and service
      // fences. Discovery metadata is only a retained hint, never save confirmation.
      const result = await invoke<ModelReadback>('trial_agent_model', { contextId: target.context_id });
      if (epoch !== queryGeneration.current) return;
      if (result.settings.context_id !== target.context_id) throw { code: 'AGENT_STATUS_UNAVAILABLE' };
      setSnapshot(current => current && ({ ...current, plans: result.plans, trusted_authority: result.trusted_authority,
        agents: current.agents.map(agent => agentKey(agent) === agentKey(target)
          ? { ...agent, settings: result.settings, settings_scope: 'model', status_error: null }
          : { ...agent, settings: null, status_error: 'AGENT_STATUS_UNVERIFIED' }) }));
      setLoadError('');
    } catch (caught) {
      if (epoch === queryGeneration.current) setLoadError(desktopErrorCode(caught));
    } finally { if (epoch === queryGeneration.current) setScanning(false); }
  }
  async function discoverHermes() {
    if (management || busy || !hermesRoot.trim().startsWith('/')) return;
    setBusy(true); setActionError('');
    try {
      const target: AgentNativeTarget = { kind: 'hermes', config_root: hermesRoot.trim() };
      const targets = [...hermesTargets.current.filter(existing => existing.kind !== target.kind), target];
      const result = await invoke<AgentSnapshot>('agent_snapshot', { nativeTargets: targets });
      const candidate = [...result.agents].reverse().find(agent => agent.agent_id === 'agent_hermes_default' && agent.native_target);
      if (!candidate?.context_id || !candidate.native_target) throw new Error(candidate?.status_error ?? 'AGENT_INPUT_INVALID');
      hermesTargets.current = [...targets.filter(existing => existing.kind !== candidate.native_target!.kind), candidate.native_target];
      if (!saveAgentDiscoveryTargets(hermesTargets.current)) setNotice(text('目录已选择，但无法记住此选择；下次启动可能需要重新选择。', 'Directory selected, but this preference could not be saved. Select it again after restarting.'));
      setSnapshot(result); setSelectedAgent(agentKey(candidate)); setHermesRootOpen(false);
    } catch (error) { setActionFailure(error); }
    finally { setBusy(false); }
  }
  const readConfiguration = active && (!management || tab === 'configuration');
  useEffect(() => {
    if (readConfiguration) void refresh();
    return () => { queryGeneration.current++; };
  }, [readConfiguration, refreshVersion]);
  useEffect(() => {
    if (!pendingLaunchCopy || operation?.operation_id !== pendingLaunchCopy.operationId) return;
    if (['failed', 'cancelled', 'compensated'].includes(operation.state)) { setPendingLaunchCopy(null); return; }
    if (operation.state !== 'succeeded') return;
    let cancelled = false;
    const target = pendingLaunchCopy;
    void (async () => {
      try {
        const current = await invoke<AgentSnapshot>('agent_snapshot', { nativeTargets: [], contextId: target.contextId });
        if (cancelled) return;
        const command = confirmedCodexLaunchCommand(target, operation, current.agents.find(agent => agent.agent_id === 'agent_codex_default'), navigator.platform);
        if (!command) { setPendingLaunchCopy(null); setNotice(text('保存已完成，请在启动区域重新读取并复制命令。', 'Save completed. Read and copy the command in the launch section.')); return; }
        await copyText(command);
        if (!cancelled) { setPendingLaunchCopy(null); setNotice(text('启动命令已复制，粘贴到终端即可使用。', 'Launch command copied. Paste it into a terminal to start.')); }
      } catch {
        if (!cancelled) {
          setPendingLaunchCopy(null);
          setNotice(text('保存已完成，自动复制失败。请使用“复制启动命令”或手动复制。', 'Save completed, but automatic copy failed. Use Copy launch command or copy it manually.'));
        }
      }
    })();
    return () => { cancelled = true; };
  }, [pendingLaunchCopy, operation]);
  useEffect(() => {
    if (pendingDisable && operation?.operation_id === pendingDisable) {
      setNotice(agentDisableMessage(operation.state, language));
      if (['succeeded', 'rolled_back', 'needs_attention'].includes(operation.state)) setPendingDisable(null);
    }
  }, [pendingDisable, operation, language]);
  useEffect(() => {
    if (editor) firstField.current?.focus();
  }, [editor]);
  useEffect(() => {
    if (!notice) return;
    const timeout = window.setTimeout(() => setNotice(''), 4500);
    return () => window.clearTimeout(timeout);
  }, [notice]);
  function discardEditor() {
    setEditor(null);
    setPreview(null);
    setActionError('');
    setNotice('');
    requestAnimationFrame(() => trigger.current?.focus());
  }
  async function confirmEditorReplacement() {
    if (dirty && !(await confirmDiscard(language))) return false;
    discardEditor();
    return true;
  }
  function close() {
    discardEditor();
  }
  function createPlanFromEditor() {
    discardEditor();
    requestAnimationFrame(() => onCreatePlan?.());
  }
  async function open(agent: Agent, facet: Facet, source: HTMLElement) {
    if ((!management && (!mutationAllowed || !snapshot?.trusted_authority || !agent.context_id)) || !agentEcosystem(agent.agent_id)
      || (facet === 'model' && (!agentSupportsModelRouting(agent.agent_id) || agentHasNoModelConnection(agent)))) return;
    if (dirty && !(await confirmDiscard(language))) return;
    if (!management && facet !== 'model' && agent.settings_scope === 'model') {
      const current = await refresh(agent);
      if (!current || selectedAgentRef.current !== agentKey(agent)) return;
      agent = current;
    }
    trigger.current = source;
    if (agent.agent_id === 'agent_codex_desktop') setDesktopFeedback(null);
    setActionError('');
    setNotice('');
    setPreview(null);
    setTokenEditing(false);
    setTokenDraft('');
    setSelectedAgent(agentKey(agent));
    if (!management && !agent.context_id) return;
    setEditor({ agentKey: agentKey(agent), context: agent.context_id, facet });
    const { known, ...seed } = agentEditorSeed(agent, facet, enabledPlans.map(plan => plan.agent_plan_id));
    setSelectionKnown(known);
    setEditorValues(seed);
    const mode = agent.codex_access?.slot_occupied ? agent.codex_access.selected_mode : 'profile';
    setCodexMode(mode);
    setBaselineCodexMode(mode);
    setPendingLaunchCopy(null);
    setBaseline(editorFingerprint(seed));
    return true;
  }
  async function change(agent: Agent, facet: Facet, restore: boolean, source: HTMLElement | null) {
    if (management || busy || !mutationAllowed || !snapshot?.trusted_authority || !agent.context_id || !agentEcosystem(agent.agent_id) || (!restore && !selectionKnown)) return;
    setBusy(true);
    if (agent.agent_id === 'agent_codex_desktop') setDesktopFeedback(null);
    setBusyText(text('正在保存…', 'Saving…'));
    setActionError('');
    setNotice('');
    setPreview(null);
    let blockedByCheck: Preview | null = null;
    try {
      const input = { language, spec: agentSettingsSpec(agent, facet, restore, { values: editorValues, codexMode, restoreNativeModel,
        ...(facet === 'management_skill' ? { managementContextId: managementContext(agent, snapshot.agents) } : {}) }) };
      let result = await invoke<Outcome>('preview_agent_settings', { input });
      const checkScope = !restore && agentEcosystem(agent.agent_id) !== 'hermes' ? prerequisiteCheck(result.preview, facet) : null;
      if (checkScope) {
        blockedByCheck = result.preview;
        setBusyText(text('正在检查并保存…', 'Checking and saving…'));
        const checked = await invoke<boolean>('check_agent_authentication', {
          input: { agent_id: facet === 'management_skill' ? managementAgentId(agent.agent_id) : agent.agent_id, language, scope: checkScope },
        });
        if (!checked) {
          setPreview(blockedByCheck);
          setNotice(text('已取消检查，未提交变更。', 'Check cancelled. No changes were submitted.'));
          return;
        }
        setBusyText(text('正在保存…', 'Saving…'));
        blockedByCheck = null;
        result = await invoke<Outcome>('preview_agent_settings', { input });
      }
      setPreview(result.preview);
      if (result.mutation) {
        const disposition = classifyAgentMutation(result.mutation);
        const presentation = {
          kind: 'agent-settings' as const,
          target: `${agentName(agent)} ${text('配置', 'settings')}`,
        };
        setNotice(disposition === 'cancelled'
          ? text('已取消，未提交变更。', 'Cancelled before submission.')
          : '');
        if (result.mutation.operation) {
          if (restore && facet === 'model') {
            setNotice(agentDisableMessage(result.mutation.operation.state, language));
            if (!['succeeded', 'rolled_back', 'needs_attention'].includes(result.mutation.operation.state)) setPendingDisable(result.mutation.operation.operation_id);
          }
          if (!restore && facet === 'model' && agent.codex_access && activeCodexMode === 'profile' && !agentModelStatus(agent)?.current_selection) {
            setPendingLaunchCopy({ operationId: result.mutation.operation.operation_id, contextId: input.spec.context_id });
          }
          onOperation?.(result.mutation.operation, presentation);
        } else if (disposition === 'unverified') {
          onUnverifiedOperation?.(presentation);
        }
        if (disposition === 'submitted') {
          setBaseline(fingerprint);
          setEditor(null);
        }
      }
      // Complete this editor's exact readback before refreshing other pages.
      // Their independent discovery must not queue ahead of the result being saved.
      await (facet === 'model' ? refreshModel(agent) : refresh(agent));
      if (result.mutation) onMutation();
    } catch (caught) {
      setPreview(blockedByCheck);
      setActionFailure(caught);
      await (facet === 'model' ? refreshModel(agent) : refresh(agent));
      onMutation();
    } finally {
      setBusy(false);
      setBusyText('');
      requestAnimationFrame(() => { if (source?.isConnected) source.focus(); else trigger.current?.focus(); });
    }
  }
  function beginTokenEdit(agent: Agent) {
    if (agent.agent_id === 'agent_codex_desktop') setDesktopFeedback(null);
    setTokenEditing(true);
    setTokenDraft('');
    setActionError('');
    setNotice('');
  }
  async function changeToken(agent: Agent, regenerate: boolean, source: HTMLElement | null) {
    const selection = agentModelStatus(agent)?.current_selection;
    if (management || busy || !mutationAllowed || !snapshot?.trusted_authority || !agent.context_id || !agentEcosystem(agent.agent_id) || !selection || agentModelStatus(agent)?.state !== 'configured') return;
    const custom = regenerate ? undefined : tokenDraft;
    if (custom !== undefined && !/^[A-Za-z0-9._~-]{16,128}$/.test(custom)) {
      setActionError('AGENT_TOKEN_INVALID');
      return;
    }
    setBusy(true);
    setBusyText(text('正在更新令牌…', 'Updating token…'));
    if (agent.agent_id === 'agent_codex_desktop') setDesktopFeedback(null);
    setActionError('');
    setNotice('');
    try {
      const input = {
        language,
        spec: agentTokenSpec(agent, regenerate),
        custom_token: custom,
      };
      const result = await invoke<Outcome>('preview_agent_settings', { input });
      setPreview(result.preview);
      if (result.mutation) {
        const disposition = classifyAgentMutation(result.mutation);
        const presentation = { kind: 'agent-settings' as const, target: `${agentName(agent)} ${text('接入令牌', 'access token')}` };
        if (result.mutation.operation) onOperation?.(result.mutation.operation, presentation);
        else if (disposition === 'unverified') onUnverifiedOperation?.(presentation);
        if (disposition === 'submitted') {
          setTokenEditing(false);
          setTokenDraft('');
          setNotice(agent.agent_id === 'agent_codex_desktop'
            ? text('令牌变更已提交；更新成功后，请退出此独立实例再重新启动。', 'Token change submitted. After it succeeds, quit and restart this separate instance.')
            : text('令牌变更已提交，完成后新请求会使用新令牌。', 'Token change submitted. New requests will use it when the operation completes.'));
        }
      }
      await refreshModel(agent);
      if (result.mutation) onMutation();
    } catch (caught) {
      setActionFailure(caught);
      await refreshModel(agent);
      onMutation();
    } finally {
      setBusy(false);
      setBusyText('');
      requestAnimationFrame(() => { if (source?.isConnected) source.focus(); });
    }
  }
  async function check(agent: Agent, scope: CheckScope, source: HTMLElement) {
    if (management || !mutationAllowed || !snapshot?.trusted_authority) return;
    setBusy(true);
    setBusyText(text('正在检查…', 'Checking…'));
    setActionError('');
    setNotice('');
    try {
      const checked = await invoke<boolean>('check_agent_authentication', {
        input: { agent_id: agent.agent_id, language, scope },
      });
      setNotice(
        !checked
          ? text('已取消检查。', 'Check cancelled.')
          : scope === 'collaboration'
            ? agent.agent_id === 'agent_qoder_default'
              ? agent.settings?.collaboration?.state === 'configured'
                ? text('用户协作技能验证通过；未执行委派任务。', 'Your installed collaboration skill passed verification; no delegated task was executed.')
                : text('协作能力检查通过，可以启用任务协作。', 'Collaboration capability check passed. You can enable task collaboration.')
              : text('任务委派技能检查通过；未调用上游模型。', 'Task delegation skill check passed; no upstream model was called.')
            : text('本机认证兼容性检查通过；尚未验证上游模型调用。', 'Local authentication compatibility passed; upstream model access is not verified.'),
      );
      setPreview(null);
      await refresh(agent);
    } catch (caught) {
      setActionFailure(caught);
    } finally {
      setBusy(false);
      setBusyText('');
      requestAnimationFrame(() => source.isConnected && source.focus());
    }
  }

  async function launchDesktop(agent: Agent) {
    if (management || !agent.context_id || busy || scanning || !snapshot?.trusted_authority) return;
    setBusy(true); setDesktopLaunching(true); setDesktopFeedback(null); setActionError(''); setNotice('');
    try {
      if (!nativeCodexDesktopLaunch(hostCapabilities())) {
        // Copy carries only a context ID. The local CLI rechecks live authority before launch.
        const command = codexDesktopLaunchCommand(agent);
        if (!command) throw { code: 'AGENT_STATUS_UNVERIFIED' };
        try { await copyText(command); }
        catch { setDesktopFeedback({ code: 'CLIPBOARD_UNAVAILABLE', message: text('无法自动复制，请展开“查看启动命令”手动复制。', 'Automatic copy failed. Expand View launch command and copy it manually.') }); return; }
        setDesktopFeedback({ message: text('启动命令已复制。请在 HiRoute 服务所在电脑的桌面终端运行。', 'Launch command copied. Run it in a desktop terminal on the HiRoute service computer.') });
        return;
      }
      const result = await invoke<{ preserved_skills: number }>('launch_codex_desktop', { contextId: agent.context_id });
      setDesktopFeedback({ message: result.preserved_skills > 0
        ? text('已请求启动独立窗口。实例内的同名技能已保留；其他用户技能已共享。', 'Separate window requested. Existing skills with the same name were kept; other user skills are shared.')
        : text('已请求启动独立窗口，用户技能已共享。', 'Separate window requested. User skills are shared.') });
    } catch (error) { const code = desktopErrorCode(error); setDesktopFeedback({ code, message: agentActionErrorMessage(code, language) }); }
    finally { setBusy(false); setDesktopLaunching(false); }
  }

  function setTriggerMode(triggerMode: AgentCollaborationTriggerMode) {
    setEditorValues(value => ({ ...value, triggerMode }));
    setPreview(null);
    setActionError('');
    setNotice('');
  }

  const plans = snapshot?.plans.plans ?? [];
  const enabledPlans = plans.filter(plan => plan.head.status === 'enabled');
  // Profile diagnostics without a context describe the service host, not a workstation.
  const agents = management
    ? agentPageEntries(snapshot?.agents.filter(agent => agent.context_id || !agent.native_target) ?? [])
    : snapshot ? agentPageEntries(snapshot.agents) : [];
  const selected = agents.find(agent => agentKey(agent) === selectedAgent || agent.agent_id === selectedAgent)
    ?? (selectedAgent?.startsWith('agent_hermes_default:')
      ? agents.find(agent => agent.agent_id === 'agent_hermes_default' && !agent.context_id) : undefined)
    ?? (selectedAgent === null ? agents[0] : undefined);
  useEffect(() => {
    if (!snapshot || !initialAgentId || initialTargetHandled.current) return;
    const source = detailPane.current?.querySelector<HTMLElement>(
      `[data-agent-id="${CSS.escape(initialAgentId)}"] [data-agent-facet="${initialFacet}"]`,
    );
    initialTargetHandled.current = true;
    source?.scrollIntoView({ block: 'center' });
    if (source && selected?.agent_id === initialAgentId && (management || (selected.context_id && snapshot.trusted_authority && mutationAllowed))) {
      void open(selected, initialFacet, source);
    } else source?.focus();
  }, [initialAgentId, initialFacet, management, mutationAllowed, selected, snapshot]);
  useEffect(() => {
    setRestoreNativeModel('');
  }, [selected?.agent_id, selected?.context_id]);
  useEffect(() => {
    if (!management && active && !busy && !scanning && !loadError && selected?.context_id
      && selected.status_error === 'AGENT_STATUS_UNVERIFIED') void refresh(selected);
  }, [management, active, busy, scanning, loadError, selected]);
  const skillsUnverified = selected?.settings_scope === 'model';
  const selectedManagement = selected?.settings?.management_skill;
  const selectedCollaboration = selected?.settings?.collaboration;
  const selectedModel = agentModelStatus(selected);
  const supportsModel = Boolean(selected && agentSupportsModelRouting(selected.agent_id) && !agentHasNoModelConnection(selected));
  const modelSelection = selectedModel?.current_selection;
  const taskSelection = selectedCollaboration?.current_selection;
  const needsRecovery = (state?: string | null) => state === 'drift' || state === 'needs_attention';
  const selectedHasDrift = needsRecovery(selectedModel?.state) || needsRecovery(selectedCollaboration?.state) || needsRecovery(selectedManagement?.state);
  const selectedPending = selectedModel?.state === 'pending' || selectedCollaboration?.state === 'pending' || selectedManagement?.state === 'pending';
  const authorityMutable = !management && mutationAllowed && Boolean(snapshot?.trusted_authority);
  const mutable = authorityMutable && !scanning && !loadError
    && selected?.status_error !== 'AGENT_STATUS_UNVERIFIED';
  const canOpenSettings = management || (mutable && Boolean(selected?.context_id));
  const qoderRecoveryOperation = selected?.agent_id === 'agent_qoder_default'
    && !selected.status_error && ['pending', 'needs_attention'].includes(selectedModel?.state ?? '')
    ? selectedModel?.operation_id : undefined;
  const hermesRecoveryOperation = selected?.agent_id === 'agent_hermes_default' && !selected.status_error
    ? [selectedModel, selectedManagement].find(facet => ['pending', 'needs_attention'].includes(facet?.state ?? ''))?.operation_id
    : undefined;
  const settingsRecoveryOperation = qoderRecoveryOperation ?? hermesRecoveryOperation
    ?? (!selected?.status_error ? [selectedModel, selectedManagement, selectedCollaboration]
      .find(facet => ['pending', 'needs_attention'].includes(facet?.state ?? ''))?.operation_id : undefined);
  async function retrySettingsOperation(operationId: string) {
    if (management || !selected?.context_id || busy || !snapshot?.trusted_authority) return;
    setBusy(true); setActionError('');
    try {
      const context = selectedManagement?.operation_id === operationId
        ? managementContext(selected, snapshot?.agents ?? []) : selected.context_id;
      await invoke('retry_agent_settings', { input: { schema: 'hiroute.agent-settings-retry/v1', context_id: context, operation_id: operationId } });
      await refresh(selected);
    } catch (error) { setActionFailure(error); }
    finally { onMutation(); setBusy(false); }
  }

  const executableDiagnostic = (state: string) => {
    switch (state) {
      case 'not_found_in_scope':
        return {
          label: text('未发现入口', 'Entry not found'),
          title: text('当前配置范围内未找到 Agent 入口', 'No Agent entry was found in this configuration scope'),
          detail: text('请确认 Agent 已安装，或重新扫描当前环境。', 'Confirm that the Agent is installed, or scan the current environment again.'),
        };
      case 'executable_not_runnable':
        return {
          label: text('命令不可执行', 'Command not executable'),
          title: text('已定位 Agent，但它当前不可执行', 'The Agent was located but is not executable'),
          detail: text('请检查目标是否为普通可执行文件。安装目录的组写权限本身不会阻止接入。', 'Check that the target is a regular executable file. Group-writable installation directories do not block routing.'),
        };
      case 'executable_probe_unavailable':
        return {
          label: text('命令检查失败', 'Command check failed'),
          title: text('Agent 命令暂时无法检查', 'The Agent command could not be checked'),
          detail: text('路径解析或启动失败；这不表示安装来源不受信任。', 'Path resolution or launch failed. This does not mean the installation source is untrusted.'),
        };
      default:
        return null;
    }
  };
  const selectedExecutableDiagnostic = selected && !management
    ? executableDiagnostic(selected.configuration_state)
    : null;
  const activeCodexMode = selected?.agent_id === 'agent_codex_desktop' ? 'root' : selected?.codex_access?.slot_occupied
    ? selected.codex_access.selected_mode : codexMode;
  const catalogModels = (selected?.native_model_catalog?.models ?? [])
    .map(model => ({ ...model, source_options: model.source_options ?? [] }));
  const nativeRestoreOptions = catalogModels.filter(model =>
    !plans.some(plan => plan.model_alias === model.client_model_id));
  const modelFormInvalid = agentModelFormInvalid(selected, editorValues, enabledPlans.map(plan => plan.agent_plan_id));
  const formInvalid = !selectionKnown || (editor?.facet === 'model' && modelFormInvalid);
  const creatingModelConnection = editor?.facet === 'model' && !modelSelection;
  const submitLabel = creatingModelConnection
    ? selected?.agent_id === 'agent_codex_default' && activeCodexMode === 'profile'
      ? text('启用并复制启动命令', 'Enable and copy launch command')
      : text('启用模型路由', 'Enable model routing')
    : editor?.facet === 'management_skill' ? text('启用 HiRoute 管理', 'Enable HiRoute management') : editor?.facet === 'collaboration' && !taskSelection
      ? text('启用任务路由', 'Enable task routing') : text('保存配置', 'Save settings');

  const brand = (agent: Agent) => agentBrand(agent.agent_id);
  const selectionSummary = modelSelectionSummary(modelSelection, plans, language);
  const connectionScope = management ? text('工作站接入配置', 'Workstation setup') : selected?.agent_id === 'agent_codex_desktop' ? text('独立实例 · 共享用户技能', 'Separate instance · shared user skills')
    : selected?.codex_access ? (selected.codex_access.selected_mode === 'profile' ? text('按需使用 · CLI 独立 profile', 'On demand · separate CLI profile') : text('默认接入 · 共享配置', 'Default connection · shared settings'))
      : text('在原来的客户端中使用 HiRoute', 'Use HiRoute in your existing client');
  const blockedPreview = <AgentSettingsFeedback preview={preview} agent={selected} facet={editor?.facet}
    defaultChoice={editorValues.defaultChoice} language={language} disabled={busy || !mutable}
    onCheck={(scope, source) => { if (selected) void check(selected, scope, source); }} />;
  const executableStatus = (selectedExecutableDiagnostic || management) && <div className={`callout agent-feedback${selectedExecutableDiagnostic ? ' warn' : ''}`} data-agent-executable-state={selectedExecutableDiagnostic ? selected?.configuration_state : 'unknown'} role="status">
    <UiIcon name={selectedExecutableDiagnostic ? 'warning' : 'info'} />
    <div>
      <strong>{selectedExecutableDiagnostic?.title ?? text('可执行文件诊断', 'Executable diagnostics')}</strong>
      <p>{selectedExecutableDiagnostic?.detail ?? text('工作站上的命令路径、版本和可执行状态尚未核实。', 'The workstation command path, version and executable status are unverified.')}</p>
      <button className="btn" type="button" disabled={management} onClick={() => { if (!management) void refresh(); }}>{text('重新扫描', 'Scan again')}</button>
    </div>
  </div>;
  const settingsPending = selectedPending && !settingsRecoveryOperation && !selected?.codex_access?.pending_operation;
  const recoveryFeedback = <>
    {selectedHasDrift && <div className="callout warn"><UiIcon name="warning" /><div><strong>{text('接入配置已变化', 'Connection settings changed')}</strong><p>{management
      ? text('请在工作站上检查配置变化和可用的恢复操作。', 'Review the changed settings and available recovery actions on the workstation.')
      : needsRecovery(selectedModel?.state) && selectedModel?.restore_point_ref && !selectedPending
        ? text('点击“停用”可检查当前配置并确认还原。', 'Click Disable to review and confirm restoration.')
        : text('打开“连接详情与恢复”查看可用操作。', 'Open Connection details and recovery to see available actions.')}</p></div></div>}
    {settingsRecoveryOperation && <div className="callout warn" role="alert" data-qoder-model-recovery={qoderRecoveryOperation ? true : undefined} data-hermes-settings-recovery={hermesRecoveryOperation ? true : undefined}>
      <UiIcon name="warning" /><div>
        <strong>{hermesRecoveryOperation ? text('Hermes 配置尚未完成', 'Hermes configuration is incomplete')
          : management && selectedModel?.operation_id !== settingsRecoveryOperation ? text('Agent 配置尚未完成', 'Agent configuration is incomplete')
            : text('模型路由配置尚未完成', 'Model routing configuration is incomplete')}</strong>
        <p>{hermesRecoveryOperation ? text('请先保存自己的编辑，恢复本次操作开始后发生的文件改动，再继续原操作。HiRoute 不会强制覆盖文件。', 'Save your edits and undo file changes made since this operation started, then resume it. HiRoute will not force an overwrite.') : text('请先保存自己的编辑，恢复本次操作开始后发生的配置文件改动，再继续原操作。HiRoute 不会强制覆盖文件；任务协作保持独立。', 'Save your edits and undo configuration changes made since this operation started, then resume it. HiRoute will not force an overwrite; task collaboration remains independent.')}</p>
        <button className="btn" type="button" disabled={management || busy || Boolean(editor) || !snapshot?.trusted_authority} onClick={() => void retrySettingsOperation(settingsRecoveryOperation)}>{text('重新检查并继续原操作', 'Recheck and resume operation')}</button>
      </div>
    </div>}
    {settingsPending && <div className="oc-status-row" role="status"><span className="oc-spinner" /><p>{management
      ? text('工作站配置正在应用。', 'Workstation settings are being applied.')
      : text('路由配置正在应用，完成后会自动更新。', 'Routing settings are being applied and will update automatically.')}</p></div>}
  </>;

  return <ProductPage title="Agent" subtitle={management ? text('审阅受支持的 Agent 和工作站配置选项', 'Review supported Agents and workstation setup options') : text('在你常用的 Agent 中使用智能路由', 'Use smart routing in your usual Agent')} flush className="agents-page">
    {hermesRootOpen && <Dialog open title={text('选择 Hermes 配置目录', 'Select Hermes configuration directory')} closeLabel={text('取消', 'Cancel')} closeDisabled={busy} onClose={() => setHermesRootOpen(false)} footer={<><button className="btn" type="button" disabled={busy} onClick={() => setHermesRootOpen(false)}>{text('取消', 'Cancel')}</button><button className="btn btn-primary" type="submit" form="hermes-root-selection" disabled={management || busy || !hermesRoot.trim().startsWith('/')}>{busy ? text('读取中…', 'Reading…') : text('读取配置', 'Read configuration')}</button></>}>
      <form id="hermes-root-selection" className="agent-form" onSubmit={event => { event.preventDefault(); void discoverHermes(); }}>
        <HermesRootFields value={hermesRoot} onChange={setHermesRoot} disabled={management || busy} language={language} />
        {management && <p className="field-help">{text('请在工作站上选择并读取 Hermes 配置目录。', 'Select and read the Hermes configuration directory on the workstation.')}</p>}
        {actionError && <p className="oc-inline-error" role="alert">{agentActionErrorMessage(actionError, language)}</p>}
      </form>
    </Dialog>}
    <div className="agents-workspace">
      <div className="agent-discovery-toolbar"><TabList className="agent-tabs" label={text('Agent 视图', 'Agent views')} value={tab}
        items={[{ value: 'configuration', label: management ? text('受支持的 Agent', 'Supported Agents') : text('我的 Agent', 'My Agents') }, { value: 'tasks', label: text('任务记录', 'Task history') }]}
        onChange={next => { setTab(next); setActionError(''); setNotice(''); if (next === 'tasks') onOpenTasks?.(); }} />
        {(!management || tab === 'configuration') && <button className="btn btn-quiet" type="button" data-agent-rescan disabled={busy || scanning} onClick={() => void refresh()}>{management
          ? scanning ? text('读取中…', 'Reading…') : text('刷新配置', 'Refresh settings')
          : scanning ? text('扫描中…', 'Scanning…') : text('重新扫描', 'Scan again')}</button>}</div>
      {!management && !snapshot && !loadError && <div className="empty-state" role="status"><div><span className="oc-spinner" /><p>{text('正在读取本地 Agent…', 'Reading local Agents…')}</p></div></div>}
      {!management && !snapshot && loadError && <div className="empty-state" data-error-code={loadError}><div><span className="empty-icon"><UiIcon name="agent" /></span><h2>{text('暂时无法读取 Agent', 'Agents are temporarily unavailable')}</h2><p>{text('请确认本机服务正在运行，然后重试。', 'Make sure the local service is running, then retry.')}</p><button className="btn btn-primary" type="button" onClick={() => void refresh()}>{text('重试', 'Retry')}</button></div></div>}
      {tab === 'tasks'
        ? <AgentTasks language={language} read={taskRead} initialTaskId={initialTaskId} onCancel={onTaskCancel} onConfirmResidual={onTaskConfirmResidual} onOpenSession={onOpenTaskSession} onBackToAgents={() => setTab('configuration')} onRefresh={onOpenTasks} onLoadMore={onLoadMoreTasks} onReadTask={onReadTask} onLoadTaskResult={onLoadTaskResult} active={active} />
        : snapshot && !agents.length
          ? <div className="empty-state"><div><span className="empty-icon"><UiIcon name="agent" /></span><h2>{text('没有发现可接入的 Agent', 'No compatible Agent found')}</h2><p>{text('安装或启动支持的 Agent 后再返回此页。', 'Install or start a supported Agent, then return here.')}</p><button className="btn" type="button" onClick={() => void refresh()}>{text('重新扫描', 'Scan again')}</button></div></div>
          : tab === 'configuration' && <div className={`split-view oc-agents${showAgentList ? '' : ' oc-agent-detail-open'}`}>
            <aside className="master-pane">
              <nav className="master-list native-list" aria-label={text('Agent 列表', 'Agent list')}>
                {agents.map(agent => {
                  const active = selected ? agentKey(selected) === agentKey(agent) : false;
                  const stateNeedsRecovery = needsRecovery(agentModelStatus(agent)?.state) || needsRecovery(agent.settings?.collaboration?.state);
                  const statePending = agentModelStatus(agent)?.state === 'pending' || agent.settings?.collaboration?.state === 'pending';
                  const executableState = executableDiagnostic(agent.configuration_state);
                  const stateLabel = management && !agent.settings
                    ? text('无法读取工作站状态', 'Workstation status unavailable')
                    : agent.configuration_state === 'profile_not_selected'
                    ? text('未发现本机配置', 'No local configuration found')
                    : agent.status_error
                    ? text('状态待确认', 'Status unverified')
                    : executableState
                      ? executableState.label
                      : stateNeedsRecovery
                      ? text('接入需要处理', 'Connection needs attention')
                      : statePending
                        ? text('正在更新', 'Updating')
                        : agentModelStatus(agent)?.current_selection
                          ? text('路由已配置', 'Routing configured')
                          : agent.settings?.collaboration?.current_selection
                            ? text('任务路由已启用', 'Task routing enabled')
                          : text('已发现 · 尚未接入', 'Detected · not connected');
                  return <button className={`list-row${active ? ' active' : ''}`} key={agentKey(agent)} aria-current={active ? 'page' : undefined} onClick={async () => { if (dirty && !(await confirmDiscard(language))) return; setEditor(null); setPreview(null); setActionError(''); setNotice(''); setTokenEditing(false); setTokenDraft(''); setSelectedAgent(agentKey(agent)); setShowAgentList(false); }}>
                    <BrandIcon kind={brand(agent)} label={`${agentName(agent)} logo`} />
                    <span className="row-main"><span className="row-title">{agentName(agent)}</span>{agent.agent_id === 'agent_codex_desktop' && <span className="row-meta">{text('独立窗口 · 共享技能', 'Separate window · shared skills')}</span>}{!management && agent.agent_id === 'agent_codex_default' && <span className="row-meta">{agent.codex_access?.selected_mode === 'root' && agent.codex_access.slot_occupied ? text('默认配置', 'Default configuration') : text('CLI 独立 profile', 'Separate CLI profile')}</span>}{agent.native_target && <span className="row-meta">{agent.native_target.config_root}</span>}<span className="row-meta">{stateLabel}</span></span>
                  </button>;
                })}
              </nav>
            </aside>
            <section className="detail-pane" ref={detailPane}>
              <div className="oc-model-back"><button className="btn btn-quiet" type="button" onClick={() => setShowAgentList(true)}><UiIcon name="arrowLeft" />{text('返回 Agent 列表', 'Back to Agents')}</button></div>
              {selected && (management || snapshot) && <div className="detail-inner agent-detail" data-agent-id={selected.agent_id}>
                <header className="detail-hero"><div className="detail-identity"><BrandIcon kind={brand(selected)} label={`${agentName(selected)} logo`} /><div><h2>{agentName(selected)}</h2><p>{connectionScope}</p></div></div></header>
                {management && loadError && <div className="callout warn" role="alert" data-error-code={loadError}><UiIcon name="warning" /><span>{text('未能刷新管理服务中的配置和路由。', 'Could not refresh settings and routes from the management service.')}</span></div>}
                {agentEcosystem(selected.agent_id) === 'hermes' && <AgentCapabilityRow data-hermes-profile
                  title={text('配置目录', 'Configuration directory')}
                  summary={selected.native_target?.config_root ?? (management ? text('在工作站上选择 Hermes 配置目录', 'Select the Hermes configuration directory on the workstation') : text('选择 Hermes 实际使用的配置目录', 'Select the directory your Hermes profile uses'))}
                  actions={<button type="button" className="btn btn-quiet" data-hermes-select-root disabled={busy || (!management && scanning)} onClick={() => { setHermesRoot(selected.native_target?.config_root ?? ''); setActionError(''); setHermesRootOpen(true); }}>{management ? text('查看目录选择', 'Review directory selection') : selected.native_target ? text('更改', 'Change') : text('手动选择目录', 'Select directory manually')}</button>}
                />}
                {!management && !authorityMutable && !selected.codex_access?.pending_operation && <div className="callout warn"><UiIcon name="warning" /><div><strong>{text('Agent 配置可以查看，暂时不能修改', 'Agent settings are viewable but cannot be changed')}</strong><p>{text('本机服务尚未就绪，连接恢复后即可保存配置。', 'The local service is not ready. Reconnect before saving.')}</p></div></div>}
                {(selected.codex_access || (management && selected.agent_id === 'agent_codex_default')) && <CodexAccessPanel access={selected.codex_access}
                  language={language} workstationReview={management} retryDisabled={busy || Boolean(editor) || !snapshot?.trusted_authority} onRetry={async () => {
                  const access = selected.codex_access;
                  if (access?.pending_operation) await retrySettingsOperation(access.pending_operation);
                }} />}
                {selected.agent_id === 'agent_codex_desktop' && <CodexDesktopPanel agent={selected} language={language}
                  configured={selectedModel?.state === 'configured'} launching={desktopLaunching}
                  feedback={desktopFeedback}
                  nativeHost={nativeCodexDesktopLaunch(hostCapabilities())}
                  workstationReview={management}
                  disabled={busy || selectedPending || Boolean(editor) || !canOpenSettings || agentHasNoModelConnection(selected)}
                  onLaunch={() => void launchDesktop(selected)} onConfigure={source => void open(selected, 'model', source)} />}
                <AgentDiscoveryFeedback agent={selected} language={language} scanning={scanning} workstationReview={management} onScan={() => void refresh()} />
                {executableStatus}
                {management ? <section className="fact-section" data-agent-settings-recovery>
                  <div className="detail-section-head"><h3>{text('配置变化与恢复', 'Configuration drift and recovery')}</h3></div>
                  {recoveryFeedback}
                  {!selectedHasDrift && !settingsRecoveryOperation && !settingsPending && <p className="field-help">{selected.codex_access?.pending_operation
                    ? text('请在 Codex 接入中查看当前待处理操作。', 'See the pending operation under Codex access.')
                    : text('工作站上的配置变化和待处理操作状态尚未核实。', 'Workstation configuration drift and pending operations are unverified.')}</p>}
                  {!settingsRecoveryOperation && !selected.codex_access?.pending_operation && <button className="btn" type="button" disabled>{text('重新检查并继续原操作', 'Recheck and resume operation')}</button>}
                </section> : recoveryFeedback}
                {supportsModel
                  && (management || selected.agent_id !== 'agent_codex_desktop' || modelSelection || selectedModel?.restore_point_ref) && <AgentCapabilityRow
                    data-agent-model title={text('模型路由', 'Model routing')}
                    summary={modelSelection ? selectionSummary : text('选择模型或智能路由', 'Choose a model or smart route')}
                    actions={<><button className="btn btn-quiet" data-agent-facet="model" disabled={busy || (!management && selectedPending) || !agentEcosystem(selected.agent_id) || !canOpenSettings} onClick={event => open(selected, 'model', event.currentTarget)}>{management ? reviewSettings : modelSelection ? text('调整', 'Edit') : text('启用', 'Enable')}</button>{selectedModel?.restore_point_ref && <button className="btn btn-quiet" disabled={busy || selectedPending || !mutable} onClick={event => void change(selected, 'model', true, event.currentTarget)}>{text('停用', 'Disable')}</button>}</>}
                  />}
                {agentSupportsCollaboration(selected.agent_id) && <AgentCapabilityRow
                  data-agent-collaboration data-agent-skills-unverified={skillsUnverified || undefined}
                  title={text('任务路由', 'Task routing')}
                  summary={management ? text('查看工作站上的任务委派选项', 'Review task delegation options for workstations') : skillsUnverified ? text('打开配置以读取当前状态', 'Open settings to read the current state')
                    : taskSelection?.trigger_mode === 'delegate_by_default' ? text('由 Agent 判断何时委派', 'Let the Agent decide when to delegate')
                      : taskSelection ? text('仅在明确要求时委派', 'Delegate only when requested')
                        : text('将任务交给合适的执行 Agent', 'Delegate tasks to a suitable execution Agent')}
                  actions={<><button className="btn btn-quiet" data-agent-facet="collaboration" disabled={busy || !canOpenSettings} onClick={event => open(selected, 'collaboration', event.currentTarget)}>{management ? reviewSettings : skillsUnverified ? text('查看配置', 'View settings') : taskSelection ? text('调整', 'Edit') : text('启用', 'Enable')}</button>{selectedCollaboration?.restore_point_ref && <button className="btn btn-quiet" data-agent-disable="collaboration" aria-label={text('停用任务路由', 'Disable task routing')} disabled={busy || !mutable} onClick={event => void change(selected, 'collaboration', true, event.currentTarget)}>{text('停用', 'Disable')}</button>}</>}
                />}
                {agentSupportsManagement(selected.agent_id) && <AgentCapabilityRow
                  data-agent-management data-hermes-management={agentEcosystem(selected.agent_id) === 'hermes' ? true : undefined}
                  title={text('HiRoute 管理', 'HiRoute management')}
                  summary={<>{management ? text('查看工作站的管理 Skill 配置', 'Review management Skill setup for workstations') : skillsUnverified ? text('打开配置以读取当前状态', 'Open settings to read the current state')
                    : selectedManagement?.state === 'configured' ? text('管理模型来源和智能路由', 'Manage model sources and smart routes')
                      : selectedManagement?.state === 'restored' ? text('已停用此接入；共享或外部技能可能仍然可用', 'Disabled here; shared or external skills may remain available')
                        : text('让 Agent 帮你配置 HiRoute', 'Let the Agent configure HiRoute for you')}{sharedManagement(selected.agent_id) && <> · {agentEcosystem(selected.agent_id) === 'codex' ? text('CLI 与 Desktop 共享', 'Shared by CLI and Desktop') : text('Web 与 Desktop 共享', 'Shared by Web and Desktop')}</>}</>}
                  actions={<button className="btn btn-quiet" data-agent-facet="management_skill" disabled={busy || !canOpenSettings || (!management && selectedManagement?.state === 'pending')} onClick={event => { if (!management && selectedManagement?.state === 'configured' && selectedManagement.restore_point_ref) void change(selected, 'management_skill', true, event.currentTarget); else open(selected, 'management_skill', event.currentTarget); }}>{management ? reviewSettings : skillsUnverified ? text('查看配置', 'View settings') : selectedManagement?.state === 'configured' ? text('停用', 'Disable') : text('启用', 'Enable')}</button>}
                >
                  {selectedManagement?.restore_point_ref && selectedManagement.state !== 'configured' && <button className="btn btn-quiet" disabled={busy || !mutable} onClick={event => void change(selected, 'management_skill', true, event.currentTarget)}>{text('恢复管理 Skill', 'Restore management Skill')}</button>}
                </AgentCapabilityRow>}
                {selectedModel?.native_adapter && <p className="field-help" data-hermes-resource-state>{selectedModel.native_adapter.resources_installed
                  ? text('配置已准备，请在 Hermes 中重载插件或开启新会话。', 'Settings are prepared. Reload Hermes plugins or start a new session.')
                  : text('适配资源需要修复；请检查自己的文件编辑后重新保存配置。', 'Adapter resources need repair. Review your file edits and save the settings again.')}</p>}
                <Disclosure className="native-details" label={text('连接详情与恢复', 'Connection details and recovery')} language={language} open={connectionDetailsOpen} onOpenChange={setConnectionDetailsOpen}>{connectionDetailsOpen && <AgentUsageDetails agent={selected} language={language} workstationReview={management} disabled={busy || !mutable} onPrepareManagement={source => void open(selected, 'management_skill', source)} />}<dl>{selected.version && !['not-probed', 'unknown', 'not_probed'].includes(selected.version) && <div><dt>{text('版本', 'Version')}</dt><dd>{selected.version}</dd></div>}</dl>{selectedModel?.restore_point_ref && selected.agent_id === 'agent_codex_default' && selected.codex_access?.selected_mode === 'root' && <label className="field-label">{text('恢复时选择原生模型（可选）', 'Native model on restore (optional)')}<input list="codex-native-restore-models" value={restoreNativeModel} onChange={event => { setRestoreNativeModel(event.target.value); setPreview(null); }} placeholder={text('保留原设置', 'Keep original setting')} disabled={busy || !mutable} /><datalist id="codex-native-restore-models">{nativeRestoreOptions.map(model => <option key={model.client_model_id} value={model.client_model_id}>{model.display_name}</option>)}</datalist></label>}{selectedModel?.state === 'configured' && modelSelection && <div className="actions" data-agent-token-controls><button className="btn" disabled={busy || !mutable} onClick={() => beginTokenEdit(selected)}>{text('修改令牌', 'Change token')}</button><button className="btn" disabled={busy || !mutable} onClick={event => void changeToken(selected, true, event.currentTarget)}>{text('重新生成', 'Regenerate')}</button></div>}{tokenEditing && selectedModel?.state === 'configured' && modelSelection && <form className="agent-token-form" onSubmit={event => { event.preventDefault(); void changeToken(selected, false, (event.nativeEvent as SubmitEvent).submitter as HTMLElement | null); }}><SecretTransportWarning language={language} /><label className="field"><span className="field-label">{text('新令牌', 'New token')}</span><input className="input" type="password" autoComplete="new-password" value={tokenDraft} onChange={event => setTokenDraft(event.target.value)} minLength={16} maxLength={128} pattern="[A-Za-z0-9._~\\-]{16,128}" required disabled={busy} /><span className="field-help">{selected.agent_id === 'agent_codex_desktop' ? text('16–128 位英文字母、数字及 . _ ~ -。保存后原令牌立即失效；更新成功后需退出此独立实例再重新启动。', 'Use 16–128 letters, numbers, or . _ ~ -. The old token stops working after save; after a successful update, quit and restart this instance.') : text('16–128 位英文字母、数字及 . _ ~ -；保存后原令牌立即失效，无需重新接入。', 'Use 16–128 letters, numbers, or . _ ~ -. The old token stops working after save; reconnecting is unnecessary.')}</span></label><div className="form-actions"><button className="btn" type="button" disabled={busy} onClick={() => { setTokenEditing(false); setTokenDraft(''); }}>{text('取消', 'Cancel')}</button><button className="btn btn-primary" type="submit" disabled={busy || !mutable}>{text('保存令牌', 'Save token')}</button></div></form>}</Disclosure>
                {!editor && (management ? supportsModel : modelSelection) && <PreviousRouting key={agentKey(selected)} agent={selected.agent_id} language={language}
                  workstationReview={management} disabled={busy || selectedPending || !mutable}
                  onDraft={async (selection, context, source) => {
                    if (context !== selected.context_id || !(await open(selected, 'model', source))) return;
                    setEditorValues(value => withModelSelection(value, selection));
                    setSelectionKnown(true);
                    setNotice(text('已载入之前的映射草稿，请审阅后保存。', 'Earlier mappings loaded as a draft. Review before saving.'));
                  }}
                  onRestore={selectedModel?.restore_point_ref ? source => void change(selected, 'model', true, source) : undefined} />}
                {!management && !editor && loadError && <div className="callout warn agent-feedback agent-inline-feedback" role="alert" data-error-code={loadError}><UiIcon name="warning" /><div><strong>{text('状态刷新失败', 'Status refresh failed')}</strong><p>{text('当前状态尚未核实，请重试后再修改。', 'The current state is unverified. Retry before making changes.')}</p><button className="btn" type="button" disabled={scanning} onClick={() => void refresh(selected)}>{text('重试', 'Retry')}</button></div></div>}
                {!editor && blockedPreview}
                {!editor && notice && <div className="toast-stack" aria-live="polite"><div className="toast" role="status"><UiIcon name="check" /><span>{notice}</span></div></div>}
                {!editor && actionError && <div className="callout bad agent-feedback agent-inline-feedback" role="alert" data-error-code={actionError}><UiIcon name="warning" /><span>{actionErrorHint ?? agentActionErrorMessage(actionError, language)}</span></div>}
                {!management && !selected.context_id && <div className="callout"><UiIcon name="info" /><span>{text('此 Agent 的设置入口尚不可用。', 'Settings for this Agent are not available yet.')}</span></div>}
                {editor?.agentKey === agentKey(selected) && (management || editor.context === selected.context_id) && <Dialog open title={`${agentName(selected)} · ${editor.facet === 'model' ? text('模型路由', 'Model routing') : editor.facet === 'management_skill' ? text('HiRoute 管理', 'HiRoute management') : text('任务路由', 'Task routing')}`} closeLabel={text('关闭配置', 'Close settings')} closeDisabled={busy} onClose={() => { if (!busy) close(); }} footer={<>
                  <button className="btn" type="button" disabled={busy} onClick={close}>{text('取消', 'Cancel')}</button>
                  <button className="btn btn-primary" type="submit" form="hr-agent-settings" disabled={busy || !mutable || Boolean(formInvalid)}>{management ? text('保存配置', 'Save settings') : busy ? busyText || text('正在保存…', 'Saving…') : submitLabel}</button>
                </>}>
                  <form id="hr-agent-settings" className="agent-form" ref={node => { firstField.current = node?.querySelector<HTMLElement>('input:not([disabled]), select:not([disabled]), button:not([disabled])') ?? null; }} onSubmit={event => { event.preventDefault(); void change(selected, editor.facet, false, (event.nativeEvent as SubmitEvent).submitter as HTMLElement | null); }}>
                    {management && <p className="field-help">{selectionKnown
                      ? text('此处的编辑仅用于审阅。请在工作站上保存配置。', 'Edits here are for review. Save settings on the workstation.')
                      : text('工作站设置未核实。此表单用于审阅配置选项，请在工作站上保存。', 'Workstation settings are unverified. Review the available options here and save on the workstation.')}</p>}
                    <fieldset disabled={busy || (!management && !mutable)}>
                      {editor.facet === 'model' && <p className="field-help" data-agent-service-responsibility>{text('使用路由时请保持 HiRoute 运行。启用不会自动设置开机启动。', 'Keep HiRoute running when using routing. Enabling does not set up automatic startup.')}</p>}
                      {editor.facet === 'model' && <AgentModelEditor agent={selected} values={editorValues} plans={plans} language={language} workstationReview={management}
                        disabled={busy || (!management && !mutable)} invalid={!management && modelFormInvalid} codexMode={activeCodexMode}
                        onCodexMode={mode => { setCodexMode(mode); setPreview(null); setActionError(''); }}
                        onChange={setEditorValues}
                        onEdited={(clearNotice = true) => { setPreview(null); setActionError(''); if (clearNotice) setNotice(''); }}
                        onCreatePlan={onCreatePlan ? createPlanFromEditor : undefined} />}
                      {editor.facet === 'management_skill' && <div className="additional-model-editor">{sharedManagement(selected.agent_id) && <p className="field-help" data-agent-management-shared>{agentEcosystem(selected.agent_id) === 'codex' ? text('Codex CLI 与 Desktop 共用此管理技能，启用或停用会同步生效。', 'Codex CLI and Desktop share this management skill. Enabling or disabling applies to both.') : text('同一 DSH_HOME 的 Web 与 Desktop 共用此管理技能，启用或停用会同步生效。', 'Web and Desktop in the same DSH home share this management skill. Enabling or disabling applies to both.')}</p>}<p>{text('准备后，此 Agent 可读取 HiRoute 管理 Skill 并通过本机 CLI 配置 HiRoute。模型路由和任务路由保持当前设置；此操作不调用模型。', 'This Agent can read the management Skill and configure HiRoute through the local CLI. Model and task routing keep their current settings; this operation does not call a model.')}</p><AgentSkillDetails resource={selectedManagement?.resource} language={language} management workstationReview={management} /></div>}
                      {editor.facet === 'collaboration' && <fieldset className="worker-choices"><legend className="field-label">{text('委派时机', 'When to delegate')}</legend><label className="check-row"><input type="radio" name="agent-collaboration-trigger" value="explicit" checked={editorValues.triggerMode === 'explicit'} onChange={() => setTriggerMode('explicit')} /><div><strong>{text('仅在明确要求时', 'Only when explicitly requested')}</strong><span>{text('只有当你要求执行、委派或交给 Worker 时，Agent 才会启动任务。', 'The Agent starts a task only when you ask it to execute, delegate, or hand work to a Worker.')}</span></div></label><label className="check-row"><input type="radio" name="agent-collaboration-trigger" value="delegate_by_default" checked={editorValues.triggerMode === 'delegate_by_default'} onChange={() => setTriggerMode('delegate_by_default')} /><div><strong>{text('默认由 Agent 判断', 'Let the Agent decide by default')}</strong><span>{text('Agent 可以主动委派适合执行的任务；明确要求只回答时不会启动任务。', 'The Agent may proactively delegate suitable work, but will not start a task when you explicitly ask for an answer only.')}</span></div></label><p className="field-help">{text('可委派的任务路由在“智能路由”中管理。', 'Manage routes available for task delegation under Smart routing.')}</p></fieldset>}
                      {!management && !selectionKnown && <div className="callout warn" role="alert"><UiIcon name="warning" /><span>{text('当前配置状态无法核实，不能覆盖保存。请刷新或处理配置变化。', 'The current setting cannot be verified. Refresh or resolve configuration changes before saving.')}</span></div>}
                    </fieldset>
                  </form>
                  {blockedPreview}
                  {selectedExecutableDiagnostic && executableStatus}
                  {notice && <div className="callout agent-feedback" role="status"><UiIcon name="info" /><span>{notice}</span></div>}
                  {actionError && <div className="callout bad agent-feedback" role="alert" data-error-code={actionError}><UiIcon name="warning" /><span>{actionErrorHint ?? agentActionErrorMessage(actionError, language)}</span></div>}
                </Dialog>}
              </div>}
            </section>
          </div>}
    </div>
  </ProductPage>;
}
