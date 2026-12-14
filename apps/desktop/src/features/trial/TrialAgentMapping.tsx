import { TrialSessionHandoff } from './TrialSessionHandoff';
import { TrialCodexHandoff, type TrialCodexTarget } from './TrialCodexHandoff';
import { TrialRequiredMark } from './TrialRequiredMark';
import { useEffect, useId, useRef, useState } from 'react';
import { invoke } from '../../host/index.ts';
import type { Outcome, Preview } from '../agents/types';
import { supportsTrialMapping, trialModelChoices, type TrialAgentChoices, type TrialAgentSnapshot } from './agent-read';
import { useTrialAgents } from './useTrialAgents';
import { agentDisplayName, agentEcosystem, agentPageEntries } from '../agents/ecosystems';
import { agentEditorSeed, editorFingerprint } from '../agents/editor-state';
import { agentModelStatus } from '../agents/status';
import { agentSettingsSpec, prerequisiteCheck } from '../agents/settings-request';
import { classifyAgentMutation } from '../agents/mutation-feedback';
import { AgentSettingsFeedback } from '../agents/AgentSettingsFeedback';
import type { OperationReference } from '../model-connections/types';
import type { Plan } from '../../plan-editor';
import { initialTrialMapping, trialMappingValues, type TrialMapping } from './model';

export function TrialAgentChoice({ snapshot, inspectOnly, value, onChange, language, disabled = false, loading = false, onRetry, agentError, presetError, presetTarget = false }: {
  value: TrialMapping; onChange(value: TrialMapping): void; language: 'zh' | 'en'; disabled?: boolean; loading?: boolean; onRetry?(): void; agentError?: string; presetError?: string; presetTarget?: boolean;
} & ({ snapshot: TrialAgentSnapshot; inspectOnly?: false } | { snapshot?: never; inspectOnly: true })) {
  const t = (zh: string, en: string) => language === 'zh' ? zh : en;
  const agentErrorId = useId(), presetErrorId = useId();
  const usable = inspectOnly ? agentPageEntries([]).filter(entry => supportsTrialMapping(entry.agent_id)) : trialModelChoices(snapshot.choices);
  const agent = snapshot?.selected?.agent_id === value.agentId ? snapshot?.selected : null;
  const known = !loading && !!agent && agentEditorSeed(agent, 'model', []).known;
  const selection = agent && agentModelStatus(agent)?.current_selection;
  const current = (preset: 'opus' | 'sonnet' | 'haiku') => {
    const choice = selection?.mode === 'claude_launcher' ? selection.preset_mappings[preset] : null;
    if (choice?.kind === 'plan') return snapshot?.plans.plans.find(plan => plan.agent_plan_id === choice.plan_id)?.desired.display_name ?? t('已删除的路由', 'A removed route');
    return t('原生模型', 'Native model');
  };
  return <fieldset disabled={disabled} className="trial-agent-choice">
    {inspectOnly && <p className="field-help">{t('选择一种 Agent 查看映射选项。本机发现与当前设置只在 HiRoute Desktop 中读取。', 'Choose an Agent integration to inspect its mapping options. HiRoute Desktop reads local installations and current settings.')}</p>}
    {usable.length > 1 ? <label className="field"><span className="field-label">Agent<TrialRequiredMark language={language} /></span><select className="input" aria-required="true" aria-invalid={!!agentError} aria-describedby={agentError ? agentErrorId : undefined} value={value.agentId} onChange={e => onChange({ ...value, agentId: e.target.value })}><option value="">{t('选择 Agent', 'Select an Agent')}</option>{usable.map(item => <option key={item.agent_id} value={item.agent_id}>{agentDisplayName(item.agent_id, language)}</option>)}</select></label>
      : !usable.length && <p className="field-help">{t('还没有可以修改模型设置的 Agent。请重新读取或到 Agent 页面接入。', 'No Agent with editable model settings yet. Reload or connect one from Agents.')}{onRetry && <button type="button" className="btn btn-quiet" onClick={onRetry}>{t('重新读取 Agent', 'Reload Agents')}</button>}</p>}
    {agentError && <p id={agentErrorId} className="oc-inline-error">{agentError}</p>}
    {agentEcosystem(value.agentId) === 'claude' ? <div className="trial-presets" role="group" data-trial-target={presetTarget ? 'presets' : undefined} aria-label={t('应用到哪些预设', 'Presets to change')}>
      <span className="trial-presets-title">{t(`${agentDisplayName(value.agentId, language)} 的模型预设`, `${agentDisplayName(value.agentId, language)} model presets`)}<TrialRequiredMark language={language} /></span>
      {(['opus', 'sonnet', 'haiku'] as const).map(preset => <label key={preset} className="trial-preset"><input type="checkbox" disabled={!known && !inspectOnly} aria-invalid={!!presetError} aria-describedby={presetError ? presetErrorId : undefined} checked={value.presets.includes(preset)} onChange={e => onChange({ ...value, presets: e.target.checked ? [...value.presets, preset] : value.presets.filter(p => p !== preset) })} /><strong>{preset[0].toUpperCase() + preset.slice(1)}</strong><span>{t('现在：', 'Now: ')}{known ? current(preset) : t('尚未核实', 'Not yet verified')}</span></label>)}
      {presetError && <p id={presetErrorId} className="oc-inline-error">{presetError}</p>}
    </div> : value.agentId && <p className="field-help">{agentDisplayName(value.agentId, language)} · {agentEcosystem(value.agentId) === 'codex'
      ? inspectOnly ? (value.agentId === 'agent_codex_desktop'
        ? t('在独立 Codex Desktop 中将路由设为默认模型。', 'Make the route the default model in the independent Codex Desktop.')
        : t('将路由设为 HiRoute profile 或默认接入的模型。实际方式取决于本机配置。', 'Make the route the model for the HiRoute profile or the default connection. The actual mode depends on local settings.'))
      : !known ? t('正在核实接入方式…', 'Checking the connection mode…') : value.agentId === 'agent_codex_desktop'
        ? t('将此路由设为独立 Desktop 的默认模型。普通 Codex 与 CLI profile 保持原配置。', 'Use this route as the independent Desktop’s default model. Ordinary Codex and the CLI profile keep their settings.')
        : agent?.codex_access?.selected_mode === 'root'
        ? t('沿用默认接入，将此路由设为默认模型；映射后重新启动对应的 Codex CLI 或 Desktop。', 'Keep the default connection and use this route as the default model. Restart the corresponding Codex CLI or Desktop after mapping.')
        : t('按需使用 · 仅 Codex CLI。将此路由设为 HiRoute profile 的默认模型；映射后用启动命令开启新会话。普通 Codex 和 Desktop 保持原配置。', 'On demand · Codex CLI only. Use this route as the HiRoute profile’s default model, then start a new session with its launch command. Ordinary Codex and Desktop keep their settings.')
      : t('将此路由加入可用路由。', 'Add this route to the allowed routes.')}</p>}
    {loading ? <p role="status">{t('正在读取所选 Agent 的模型配置…', 'Reading the selected Agent model settings…')}</p>
      : value.agentId && !known && !inspectOnly && <p role="alert">{t('所选 Agent 的模型配置尚未确认。请重试或到 Agent 页面处理。', 'The selected Agent model settings are unconfirmed. Retry or inspect the Agent page.')}{onRetry && <button type="button" className="btn btn-quiet" onClick={onRetry}>{t('重试', 'Retry')}</button>}</p>}
    <p className="field-help">{t('只调整选中的模型路由。权限、工具审批和任务协作不变。', 'Only the selected model routing changes. Permissions, tool approval and task collaboration stay unchanged.')}</p>
  </fieldset>;
}

/** A published Plan survives every mapping failure and can be mapped here after reload. */
export function TrialAgentMapping({ plan, initial, initialChoices, language, mutable, onOperation, onChanged, onOpenAgent, onOpenPerformance, onOpenSessions, onConfirmed }: {
  initialChoices?: TrialAgentChoices | null;
  onOpenPerformance?(): void; onOpenSessions?(sessionId?: string): void; onConfirmed?(): void;
  plan: Plan; initial?: TrialMapping; language: 'zh' | 'en'; mutable: boolean;
  onOperation(operation: OperationReference): void; onChanged(): void; onOpenAgent?(id: string): void;
}) {
  const t = (zh: string, en: string) => language === 'zh' ? zh : en;
  const [mapping, setMapping] = useState<TrialMapping | null>(initial ?? null);
  const agentRead = useTrialAgents(mapping?.agentId ?? '', initialChoices);
  const snapshot = agentRead.snapshot;
  const [busy, setBusy] = useState(false), [error, setError] = useState('');
  const [pending, setPending] = useState<OperationReference | 'unverified' | null>(null);
  const [preview, setPreview] = useState<Preview | null>(null);
  const [done, setDone] = useState<number | null>(null);
  const [handoffVersion, setHandoffVersion] = useState(0);
  const requested = useRef<{ context: string; fingerprint: string; codexTarget?: TrialCodexTarget } | null>(null);
  const inFlight = useRef(false);
  async function refresh(observedPending = pending, discover = false) {
    if (inFlight.current) return;
    inFlight.current = true;
    // Explicit refresh also retires any previously read launch instructions.
    if (discover) setHandoffVersion(value => value + 1);
    try {
      const current = await agentRead.refresh(discover);
      if (!current) return;
      // Explicit recovery may discover a different native target. It never
      // submits an intent or relaxes the exact pending-operation comparison.
      if (discover && !observedPending) { setError(''); setPreview(null); }
      setMapping(value => value ?? initialTrialMapping(current));
      if (observedPending && mapping && requested.current) {
        const agent = current.selected?.agent_id === mapping.agentId ? current.selected : null;
        const status = agent && agentModelStatus(agent);
        const exact = agent?.context_id === requested.current.context && status?.state === 'configured'
          && editorFingerprint(agentEditorSeed(agent, 'model', [])) === requested.current.fingerprint;
        // For an unknown submission result the settings are the authority, but no
        // unrelated global operation is treated as this flow's completion.
        if (exact && (observedPending === 'unverified' || status?.operation_id === observedPending.operation_id || observedPending.state === 'succeeded')) {
          setDone(previous => previous ?? Date.now()); setPending(null); setError(''); onChanged();
        } else if (observedPending !== 'unverified' && status?.operation_id === observedPending.operation_id && ['rolled_back', 'failed', 'cancelled', 'compensated'].includes(status.operation_state ?? '')) {
          setPending(null); setError(t('路由已发布，但 Agent 映射未生效。请检查状态后重试。', 'The route is published, but the Agent mapping did not apply. Review its state before retrying.'));
        }
      }
    } catch { setError(t('暂时无法核实 Agent 配置。请刷新结果。', 'Agent settings could not be verified. Refresh the result.')); }
    finally { inFlight.current = false; }
  }
  useEffect(() => { if (!mapping && snapshot && agentRead.ready) setMapping(initialTrialMapping(snapshot)); }, [snapshot, agentRead.ready, mapping]);
  useEffect(() => { if (done !== null) onConfirmed?.(); }, [done]);
  useEffect(() => {
    if (!pending) return;
    const timer = window.setInterval(() => { if (!document.hidden) void refresh(); }, 2000);
    return () => window.clearInterval(timer);
  }, [pending, mapping]);
  async function apply() {
    if (busy || pending || !snapshot || !mapping || !mutable) return;
    setBusy(true); setError(''); setPreview(null);
    let submitted = false;
    try {
      const reviewed = snapshot.selected;
      const current = await agentRead.refresh();
      if (!current) throw Error('AGENT_STATUS_UNAVAILABLE');
      const agent = current.selected?.agent_id === mapping.agentId ? current.selected : null;
      if (!reviewed || !agent || !current.trusted_authority || reviewed.context_id !== agent.context_id
        || editorFingerprint(agentEditorSeed(reviewed, 'model', [])) !== editorFingerprint(agentEditorSeed(agent, 'model', []))) {
        setError(t('Agent 配置已变化。已读入最新配置，请重新核对并确认。', 'Agent settings changed. Review the refreshed configuration and confirm again.')); return;
      }
      const values = trialMappingValues(agent, plan.agent_plan_id, mapping);
      const spec = agentSettingsSpec(agent, 'model', false, { values, codexMode: agent.codex_access?.selected_mode ?? 'profile', restoreNativeModel: '' });
      const fingerprint = editorFingerprint(values);
      requested.current = { context: spec.context_id, fingerprint, ...(agentEcosystem(agent.agent_id) === 'codex'
        ? { codexTarget: { contextId: spec.context_id, fingerprint, nativeTarget: agent.native_target } } : {}) };
      const input = { language, spec };
      submitted = true;
      let result = await invoke<Outcome>('preview_agent_settings', { input });
      submitted = false;
      const check = prerequisiteCheck(result.preview, 'model');
      if (check) {
        setPreview(result.preview);
        const accepted = await invoke<boolean>('check_agent_authentication', { input: { agent_id: agent.agent_id, language, scope: check } });
        if (!accepted) return;
        submitted = true; result = await invoke<Outcome>('preview_agent_settings', { input }); submitted = false;
      }
      setPreview(result.preview);
      if (result.mutation && classifyAgentMutation(result.mutation) !== 'cancelled') {
        setPending(result.mutation.operation ?? 'unverified');
        if (result.mutation.operation) onOperation(result.mutation.operation);
        // Read the exact submitted outcome immediately. The periodic read is only
        // recovery for an operation still in flight, not a minimum completion delay.
        await refresh(result.mutation.operation ?? 'unverified');
      }
    } catch {
      if (submitted) setPending('unverified');
      setError(t('映射尚未确认。已发布路由会保留，请刷新结果或到 Agent 页面处理。', 'Mapping is unconfirmed. The published route is retained; refresh the result or inspect the Agent page.'));
    } finally { setBusy(false); }
  }
  return <section className="trial-mapping"><h3>{done ? t('路由已发布，Agent 已映射', 'Route published and Agent mapped') : t('路由已发布，接下来映射 Agent', 'Route published. Map an Agent next.')}</h3><p className="trial-mapping-note">{plan.desired.display_name}{!done && <> · {t('即使离开，也可从智能路由页面继续映射。', 'You can resume mapping from Routing after leaving this flow.')}</>}</p>
    {(error || (agentRead.error && !snapshot?.choices.length)) && <p role="alert" className="callout warn">{error || t('Agent 配置暂时无法读取，请刷新结果。', 'Agent settings could not be read. Refresh the result.')}</p>}
    {done ? <p role="status" className="callout good"><span>{mapping && <strong>{agentDisplayName(mapping.agentId, language)}{agentEcosystem(mapping.agentId) === 'claude' ? ` · ${mapping.presets.join(', ')}` : ''} — </strong>}{mapping && agentEcosystem(mapping.agentId) === 'codex'
      ? t('映射已确认。按下方启动方式开始使用，再到会话路由时间线观察试用结果。', 'Mapping confirmed. Follow the launch instructions below, then inspect the routing timeline for trial results.')
      : t('映射已确认。回到 Agent 发起新会话，在会话路由时间线中观察试用结果。', 'Mapping confirmed. Start a new session in your Agent and inspect the routing timeline for trial results.')}</span></p> : snapshot && <TrialAgentChoice snapshot={snapshot} value={mapping ?? initialTrialMapping(snapshot)} onChange={setMapping} language={language} disabled={busy || !!pending} loading={agentRead.loading} onRetry={() => void refresh(pending, true)} />}
    {preview && <AgentSettingsFeedback preview={preview} language={language} facet="model" defaultChoice={{ kind: 'plan', plan_id: plan.agent_plan_id }} disabled={busy || !!pending} onCheck={() => void apply()} />}
    {pending && <p role="status">{t('正在核实本次映射；刷新不会重复提交。', 'Verifying this mapping; refresh does not resubmit.')}</p>}
    {done !== null && requested.current?.codexTarget && <TrialCodexHandoff key={handoffVersion} target={requested.current.codexTarget} language={language} mutable={mutable} />}
    {done !== null && <TrialSessionHandoff planId={plan.agent_plan_id} confirmedAt={done} language={language} onWatch={onOpenSessions} />}
    <div className="actions">{done && onOpenPerformance && <button className="btn" onClick={onOpenPerformance}>{t('查看模型表现', 'View model performance')}</button>}{done && onOpenSessions && <button className="btn" onClick={() => onOpenSessions()}>{t('查看会话时间线', 'View session timelines')}</button>}<button className="btn btn-quiet" disabled={busy || agentRead.loading} onClick={() => void refresh(pending, true)}>{t('刷新结果', 'Refresh result')}</button>{!done && <button className="btn btn-primary" disabled={busy || !!pending || !mutable || !agentRead.ready || !snapshot?.selected || !agentEditorSeed(snapshot.selected, 'model', []).known || !snapshot?.trusted_authority || !mapping?.agentId || (agentEcosystem(mapping.agentId) === 'claude' && !mapping.presets.length)} onClick={() => void apply()}>{t('检查并映射 Agent', 'Review and map Agent')}</button>}{mapping?.agentId && onOpenAgent && <button className="btn btn-quiet" onClick={() => onOpenAgent(mapping.agentId)}>{t('查看 Agent 配置', 'Inspect Agent settings')}</button>}</div>
  </section>;
}
