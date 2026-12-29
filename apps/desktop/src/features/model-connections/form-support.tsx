import { useId } from 'react';
import type {
  ComputeConnectionOption,
  ModelConnectionCheckView,
  ModelDeclaration,
  NativeReasoning,
  TriState,
} from './types';
import { Disclosure } from '../../ui/Disclosure';

export { safeConnectionErrorCode } from './copy';
export { blankModel } from './state';

export type ConnectionCheckEvidence = Pick<ModelConnectionCheckView,
  'reachability' | 'authentication' | 'directory' | 'inference' | 'checked_at_unix_ms'> & {
    inputState: ModelConnectionCheckView['candidate']['input_state'];
    factState: ModelConnectionCheckView['candidate']['fact_state'];
    candidateCount: number;
  };

export function connectionCheckEvidence(check: ModelConnectionCheckView): ConnectionCheckEvidence {
  const { reachability, authentication, directory, inference, checked_at_unix_ms, candidate } = check;
  return { reachability, authentication, directory, inference, checked_at_unix_ms,
    inputState: candidate.input_state, factState: candidate.fact_state, candidateCount: candidate.models.length };
}

export function ConnectionCheckDetails({ language, check }: {
  language: 'zh' | 'en'; check?: ConnectionCheckEvidence | null;
}) {
  const t = (zh: string, en: string) => language === 'zh' ? zh : en;
  const unknown = t('未知', 'Unknown');
  const states: Record<string, string> = {
    not_run: t('未检查', 'Not checked'), reachable: t('可连接', 'Reachable'),
    transport_failed: t('连接失败', 'Connection failed'), not_required: t('无需凭据', 'Not required'),
    provided: t('已提供', 'Provided'), missing: t('缺少凭据', 'Missing'),
    verified: t('已验证', 'Verified'), rejected: t('认证被拒绝', 'Rejected'),
    available: t('已读取', 'Read'), empty: t('目录为空', 'Directory empty'),
    unavailable: t('无法读取', 'Unavailable'), invalid: t('目录无效', 'Invalid directory'),
    partial: t('部分已读取', 'Partially read'), failed: t('验证失败', 'Verification failed'),
    pending_credential: t('待提供凭据', 'Awaiting credentials'),
    pending_approval: t('待确认', 'Awaiting confirmation'), complete: t('资料齐全', 'Complete'),
  };
  return <dl className="connection-check-facts">
    <div><dt>{t('连接状态', 'Connectivity')}</dt><dd>{states[check?.reachability ?? ''] ?? unknown}</dd></div>
    <div><dt>{t('候选凭据', 'Candidate credential')}</dt><dd>{states[check?.inputState ?? ''] ?? unknown}</dd></div>
    <div><dt>{t('认证检查', 'Authentication check')}</dt><dd>{states[check?.authentication ?? ''] ?? unknown}</dd></div>
    <div><dt>{t('模型目录', 'Model directory')}</dt><dd>{states[check?.directory ?? ''] ?? unknown}</dd></div>
    <div><dt>{t('候选模型', 'Candidate models')}</dt><dd>{check?.candidateCount ?? unknown}</dd></div>
    <div><dt>{t('候选资料', 'Candidate details')}</dt><dd>{states[check?.factState ?? ''] ?? unknown}</dd></div>
    <div><dt>{t('推理验证', 'Inference check')}</dt><dd>{states[check?.inference ?? ''] ?? unknown}</dd></div>
    <div><dt>{t('检查时间', 'Checked at')}</dt><dd>{check?.checked_at_unix_ms ? new Date(check.checked_at_unix_ms).toLocaleString(language) : unknown}</dd></div>
  </dl>;
}

export function savedNetworkErrorMessage(code: string, zh: boolean): string {
  if (code === 'SAVED_NATIVE_DIRECT_REQUIRED' || code === 'SOURCE_CHANGED') return savedConnectionErrorMessage(code, zh);
  return zh ? '无法读取集群保存的网络设置，请重试。' : 'Could not read the saved network settings from the cluster. Retry.';
}

export function savedConnectionErrorMessage(code: string, zh: boolean): string {
  if (/SOURCE_CHANGED|REVISION_CONFLICT|PREVIEW_STALE|SOURCE_MISMATCH/.test(code.toUpperCase())) return zh
    ? '接入配置已变化。请关闭编辑窗口，刷新接入后重新检查。'
    : 'The connection configuration changed. Close this editor, refresh the connection and check again.';
  if (code === 'SAVED_NATIVE_DIRECT_REQUIRED') return zh ? '此操作仅适用于使用直连的已保存接入。' : 'This action is available for saved connections using Direct networking.';
  if (code === 'SAVED_NATIVE_FRESH_KEY_REQUIRED') return zh ? '端点或认证设置已更改。请输入适用于新配置的 API Key。' : 'The endpoint or authentication settings changed. Enter an API key for the new settings.';
  if (code === 'SAVED_NATIVE_AUTH_REMOVAL_UNAVAILABLE') return zh ? '此接入仍保存有 API Key，暂无法在此处移除认证。' : 'This connection has a saved API key. Removing authentication is unavailable here.';
  if (code === 'SAVED_NATIVE_CATALOG_UNAVAILABLE') return zh ? '无法确认此内置接入的当前配置。请重新读取接入目录后重试。' : 'The current settings for this built-in connection could not be confirmed. Reload the catalog and retry.';
  if (code === 'SAVED_MODEL_NAME_INVALID') return zh ? '请输入模型显示名称，长度不能超过 256 字节。' : 'Enter a model display name of at most 256 bytes.';
  if (code === 'SAVED_MODEL_DECLARATION_CHANGED') return zh ? '检查返回的模型信息与提交内容不一致，未保存。请刷新后重试。' : 'The checked models differ from the submitted changes. Nothing was saved. Refresh and retry.';
  if (code === 'SAVED_MODEL_SELECTION_CHANGED') return zh ? '检查结果无法保留全部已接入的模型。请确认端点、权限和模型目录后重试。' : 'The check could not retain all connected models. Verify the endpoint, access and model directory, then retry.';
  if (/RECHECK_CONTEXT_UNAVAILABLE|ACTION_REQUIRED/.test(code.toUpperCase())) return zh
    ? '当前配置或已保存的凭据无法用于检查。请核对端点和认证设置，必要时输入新的 API Key。' : 'The current settings or saved credential could not be used for the check. Review the endpoint and authentication and enter a new API key if needed.';
  return connectionErrorMessage(code, zh);
}

export function connectionErrorMessage(code: string, zh: boolean): string {
  if (code === 'model_connections.invalid_url') return zh
    ? '连接地址无效。请使用完整的 http:// 或 https:// 地址；API Key 请单独填写，不要放在地址中。'
    : 'Enter a complete http:// or https:// endpoint. Enter the API key separately, not in the URL.';
  if (code === 'model_connections.unsafe_path') return zh
    ? '请求路径或模型目录路径无效。请使用以 / 开头的路径，移除查询参数、编码字符和相对路径片段。'
    : 'Check the endpoint, request and model directory paths. Start paths with / and remove queries, encoded characters and relative path segments.';
  if (code === 'model_connections.unsafe_authentication_header') return zh
    ? '认证 Header 无效或不允许使用。请选择 Bearer，或填写允许使用的 Header 名称，例如 x-api-key。'
    : 'The authentication header is invalid or reserved. Select Bearer or use an allowed header name, such as x-api-key.';
  if (code === 'model_connections.unsafe_protocol_header') return zh
    ? '协议 Header 配置无效或冲突。请检查所选协议的 Header，避免覆盖认证或连接控制 Header。'
    : 'Check the selected protocol headers. Do not override authentication or connection control headers.';
  if (['REVISION_CONFLICT', 'CHANGE_PREVIEW_STALE', 'application.error.revision_conflict', 'application.error.change_preview_stale'].includes(code)) return zh ? '配置在保存前发生变化，尚未提交。输入已保留，请再次保存。' : 'Configuration changed before submission. Your input is preserved; save again.';
  if (code === 'MODEL_TOOL_CALL_NOT_VERIFIED') return zh ? '该模型未返回有效工具调用，当前不能作为 Agent 工具模型使用。请更换支持工具调用的模型，或修复服务后重新验证。' : 'The model did not return a valid tool call and cannot currently be used as an Agent tool model. Choose a tool-capable model or repair the service and verify again.';
  if (code === 'MODEL_INFERENCE_FAILED') return zh
    ? '工具调用验证未通过，当前不能作为 Agent 工具模型使用。请检查模型、服务和权限后重新验证。'
    : 'Tool calling was not verified, so this model cannot currently be used as an Agent tool model. Check its ID, service and permissions, then verify again.';
  if (code === 'MODEL_SAVE_RECHECK_REQUIRED') return zh
    ? '本次保存未生效。请重新检查接入后再保存；如使用 API Key，请重新输入。模型选择和非敏感配置已保留。'
    : 'This save did not take effect. Check the connection again before saving; re-enter the API key if used. Model choices and non-sensitive settings are retained.';
  if (code === 'MODEL_CONNECTION_NAME_REQUIRED') return zh ? '请填写连接名称，名称过长时请缩短。' : 'Enter a connection name; shorten it if it is too long.';
  if (code === 'MODEL_CONNECTION_FIELDS_REQUIRED') return zh ? '请填写有效的连接地址。' : 'Enter a valid endpoint.';
  if (code === 'MODEL_CONNECTION_KEY_REQUIRED') return zh ? '请填写 API Key。' : 'Enter an API key.';
  if (code === 'MODEL_CONNECTION_AUTHENTICATION_REJECTED') return zh
    ? '凭据未通过检查。请检查 API Key 后重试，输入已保留。'
    : 'The credential check failed. Check the API key and retry; your input is preserved.';
  if (code === 'MODEL_CONNECTION_TRANSPORT_FAILED') return zh
    ? '无法连接模型服务。请检查地址和服务状态后重试，输入已保留。'
    : 'Could not reach the model service. Check the endpoint and service status; your input is preserved.';
  if (code === 'CHECK_CORRELATION_MISMATCH') return zh
    ? '连接状态已变化，请重新检查。输入已保留。'
    : 'The connection changed while it was being checked. Check it again; your input is preserved.';
  if (code === 'MODEL_CAPABILITIES_REQUIRED') return zh
    ? '请完整填写模型能力；不支持的能力也需要明确选择。'
    : 'Complete every model capability, including capabilities that are not supported.';
  if (code === 'MODEL_ID_DUPLICATE') return zh ? '同一接入中的上游模型名称不能重复。' : 'Upstream model names must be unique within this connection.';
  if (code === 'MODEL_ID_ASCII_REQUIRED') return zh ? '手工填写的上游模型名称只能使用 ASCII 字符（英文字母、数字和符号）。中文名称请填写在“模型显示名称”中。已有或目录提供的模型 ID 可原样保留。' : 'Manually entered upstream model names must use ASCII letters, numbers and symbols. Use Model display name for localized names. Existing or catalog-provided IDs can be kept unchanged.';
  if (code === 'MODEL_ID_INVALID') return zh ? '上游模型名称不能包含控制字符或首尾空白，且不能超过 512 字节。' : 'Upstream model names cannot contain control characters or surrounding whitespace and must fit within 512 UTF-8 bytes.';
  if (code === 'MODEL_ID_REQUIRED') return zh ? '请填写上游模型名称。' : 'Enter the upstream model name.';
  if (code === 'MODEL_LIMITS_INVALID') return zh
    ? '上下文和输出上限需为正整数，且输出不能超过上下文。'
    : 'Use positive integer limits, and keep output within the context limit.';
  if (code === 'MODEL_REASONING_INVALID') return zh
    ? '请填写有效的思考档位或预算范围。'
    : 'Enter valid reasoning levels or a valid budget range.';
  if (code === 'CONNECTION_NAME_CONFLICT') return zh ? '请输入 1–60 个字符的名称，并与其他接入区分。' : 'Use a distinct connection name with 1–60 characters.';
  if (code === 'SUBSCRIPTION_API_MODELS_UNAVAILABLE') return zh ? '此 API 暂无可导入的订阅已选模型。请检查 API 权限或更换服务；订阅选择已保留。' : 'This API has no importable counterpart for the selected subscription models. Check API access or change service; the subscription selection is retained.';
  if (code === 'MODEL_SELECTION_REQUIRED') return zh ? '至少选择一个模型。' : 'Select at least one model.';
  if (code === 'MODEL_DIRECTORY_EMPTY') return zh
    ? '没有读取到可接入的模型。请检查服务地址，或使用自定义 API 补充未知模型。'
    : 'No connectable model was found. Check the endpoint or use Custom API to describe an unknown model.';
  if (code === 'MODEL_DIRECTORY_UNAVAILABLE') return zh
    ? '模型目录暂时无法读取。请稍后重试，当前 API Key 已保留。'
    : 'The model catalog is temporarily unavailable. Try again; your API key is retained.';
  if (code === 'MODEL_CONNECTION_OPTIONS_UNAVAILABLE') return zh
    ? '暂时无法读取受支持的接入方式。请确认本机服务正在运行后重试。'
    : 'Supported connections could not be loaded. Make sure the local service is running and retry.';
  if (code === 'MODEL_CONNECTION_OPTION_UNAVAILABLE' || code === 'compute.registered_option_unavailable') return zh
    ? '这个接入在当前版本中暂不可用。你仍可通过高级自定义接入连接兼容服务。'
    : 'This connection is unavailable in this version. You can still use an advanced custom connection.';
  if (code === 'compute.registered_catalog_changed') return zh
    ? '受支持的接入目录已经更新。请重新检查，当前 API Key 已保留。'
    : 'The supported connection catalog changed. Check again; your API key is retained.';
  if (code === 'compute.registered_source_mismatch') return zh
    ? '当前凭据不属于这个接入。请返回模型页，从对应接入管理凭据。'
    : 'This credential does not belong to the selected connection. Manage it from the matching connection.';
  return zh
    ? '暂时无法完成操作。请重试，当前输入已保留。'
    : 'The operation could not complete. Try again; your entries are retained.';
}

export function PlaintextHttpWarning({ baseUrl, zh }: { baseUrl: string; zh: boolean }) {
  if (!/^http:\/\//i.test(baseUrl.trim())) return null;
  return <span className="field-help" role="note" data-plaintext-http-warning>{zh
    ? 'HTTP 使用明文传输，API Key 及请求和响应内容可能被读取。建议优先使用 HTTPS。'
    : 'HTTP sends API keys and request and response content in plaintext. Use HTTPS when available.'}</span>;
}

export function registeredConnectionLabel(option: ComputeConnectionOption | null, zh: boolean) {
  return {
    title: option?.display_name ?? (zh ? '受支持的 API' : 'Supported API'),
    detail: zh ? '由 HiRoute 内置目录提供' : 'From the built-in HiRoute catalog',
  };
}

function booleanFact(value: TriState): { value: boolean | null; basis: 'user_declared' | 'unknown' } {
  if (value === 'unknown') return { value: null, basis: 'unknown' };
  return { value: value === 'supported', basis: 'user_declared' };
}

function triState(value: boolean | null): TriState {
  return value === null ? 'unknown' : value ? 'supported' : 'unsupported';
}

function numberFact(value: string): { value: number | null; basis: 'user_declared' | 'unknown' } {
  const parsed = Number(value);
  return value !== '' && Number.isSafeInteger(parsed) && parsed > 0
    ? { value: parsed, basis: 'user_declared' }
    : { value: null, basis: 'unknown' };
}

function reasoningParameter(kind: NativeReasoning['kind']): string {
  if (kind === 'toggle') return 'enable_thinking';
  return kind === 'budget' ? 'thinking_budget' : 'reasoning_effort';
}

export function reasoningValue(
  kind: NativeReasoning['kind'],
  previous?: Exclude<NativeReasoning, { kind: 'unknown' }> | null,
): Exclude<NativeReasoning, { kind: 'unknown' }> | null {
  if (kind === 'unknown') return null;
  if (kind === 'fixed') return { kind, profile: previous?.kind === kind ? previous.profile : 'provider-default' };
  if (kind === 'toggle') return { kind, parameter: previous?.kind === kind ? previous.parameter : reasoningParameter(kind) };
  if (kind === 'discrete') return { kind, parameter: previous?.kind === kind ? previous.parameter : reasoningParameter(kind), profiles: previous?.kind === kind ? previous.profiles : [], ...(previous?.kind === kind && previous.default_profile ? { default_profile: previous.default_profile } : {}) };
  return {
    kind,
    parameter: previous?.kind === kind ? previous.parameter : reasoningParameter(kind),
    minimum_tokens: previous?.kind === kind ? previous.minimum_tokens : 1,
    maximum_tokens: previous?.kind === kind ? previous.maximum_tokens : 1,
    step_tokens: previous?.kind === kind ? previous.step_tokens : 1,
  };
}

export function manualModelIdError(id: string, preservedIds: ReadonlySet<string> = new Set()): string {
  if (!id || /^\p{White_Space}+$/u.test(id)) return 'MODEL_ID_REQUIRED';
  // Keep the backend's byte/control bounds, even for preserved opaque IDs.
  if (/^\p{White_Space}|\p{White_Space}$/u.test(id) || new TextEncoder().encode(id).length > 512 || /[\p{Cc}\uD800-\uDFFF]/u.test(id)) return 'MODEL_ID_INVALID';
  // Temporary Desktop entry policy. This does not narrow the backend contract.
  if (/[^\x00-\x7f]/.test(id) && !preservedIds.has(id)) return 'MODEL_ID_ASCII_REQUIRED';
  return '';
}

export function manualModelError(model: ModelDeclaration | undefined, preservedIds: ReadonlySet<string> = new Set()): string {
  const idError = manualModelIdError(model?.upstream_model_id ?? '', preservedIds);
  if (idError || !model) return idError;
  const context = model.capabilities.context_tokens.value;
  const output = model.capabilities.max_output_tokens.value;
  if ((context !== null && (!Number.isSafeInteger(context) || context <= 0)) || (output !== null && (!Number.isSafeInteger(output) || output <= 0)) || (context !== null && output !== null && output > context)) return 'MODEL_LIMITS_INVALID';
  const reasoning = model.capabilities.native_reasoning.value;
  if (reasoning?.kind === 'discrete' && (
    !reasoning.profiles.length
    || reasoning.profiles.length > 16
    || new Set(reasoning.profiles).size !== reasoning.profiles.length
    || reasoning.profiles.some(profile => !/^[A-Za-z0-9._-]{1,64}$/.test(profile) || profile.toLocaleLowerCase() === 'ultra')
    || (reasoning.default_profile !== undefined && !reasoning.profiles.includes(reasoning.default_profile))
  )) return 'MODEL_REASONING_INVALID';
  if (reasoning?.kind === 'budget' && (
    ![reasoning.minimum_tokens, reasoning.maximum_tokens, reasoning.step_tokens].every(value => Number.isSafeInteger(value) && value > 0 && value <= 0xffff_ffff)
    || reasoning.maximum_tokens < reasoning.minimum_tokens
    || (output !== null && reasoning.maximum_tokens > output)
    || (reasoning.maximum_tokens - reasoning.minimum_tokens) % reasoning.step_tokens !== 0
  )) return 'MODEL_REASONING_INVALID';
  return '';
}

export function validEndpoint(value: string): boolean {
  try {
    const url = new URL(value);
    return (url.protocol === 'https:' || url.protocol === 'http:') && !url.username && !url.password;
  } catch {
    return false;
  }
}

export function ManualModelEditor({ model, language, disabled, catalogManaged = false, saved = false, onChange }: {
  model: ModelDeclaration;
  language: 'zh' | 'en';
  disabled: boolean;
  catalogManaged?: boolean;
  saved?: boolean;
  onChange(next: ModelDeclaration): void;
}) {
  const zh = language === 'zh';
  const displayHintId = useId();
  const updateCapability = <K extends keyof ModelDeclaration['capabilities'],>(key: K, value: ModelDeclaration['capabilities'][K]) =>
    onChange({ ...model, capabilities: { ...model.capabilities, [key]: value } });
  const reasoning = model.capabilities.native_reasoning.value;
  const reasoningKind = reasoning?.kind ?? 'unknown';

  return <fieldset className="connection-fields manual-capability-fields" disabled={disabled}>
    {!saved && <p className="v3-select-intro">{zh
      ? '请填写上游服务要求的 model 参数，手工输入时请使用 ASCII 字符。中文名称可填在“模型显示名称”中。已有或目录提供的 ID 可原样保留。'
      : 'Enter the provider’s model parameter using ASCII characters. Use Model display name for localized names. Existing or catalog-provided IDs can be kept unchanged.'}</p>}
    {!saved && <label className="field"><span className="field-label">{zh ? '上游模型名称（model）' : 'Upstream model name (model)'}</span><input className="input" data-autofocus value={model.upstream_model_id} placeholder="my-model" onChange={event => onChange({ ...model, upstream_model_id: event.target.value, display_name: model.display_name === model.upstream_model_id ? event.target.value : model.display_name })} /></label>}
    {catalogManaged ? <p className="field-help">{zh
      ? '此模型采用内置目录的名称和能力。如需修改，请返回连接信息，选择“自定义此模板的连接配置”。'
      : 'This model uses its catalog name and capabilities. To edit them, return to connection settings and choose “Customize this template connection”.'}</p> : <>
    <div className="field">
      <label className="field-label" htmlFor={displayHintId + '-input'}>{saved
        ? (zh ? '模型显示名称' : 'Model display name')
        : (zh ? '模型显示名称（可选）' : 'Model display name (optional)')}</label>
      <input id={displayHintId + '-input'} className="input" aria-describedby={displayHintId} data-autofocus={saved || undefined}
        required={saved} value={model.display_name} placeholder={model.upstream_model_id} onChange={event => onChange({ ...model, display_name: event.target.value })} />
      <span className="field-help" id={displayHintId}>{zh
        ? '仅用于在 HiRoute 中识别模型。修改后，上游请求和客户端调用的 model 参数都不变。'
        : 'Shown only in HiRoute. Changing it leaves both upstream and client model parameters unchanged.'}</span>
    </div>
    <Disclosure language={language} label={saved ? (zh ? '能力与限制' : 'Capabilities and limits') : (zh ? '能力与限制（可选）' : 'Capabilities and limits (optional)')}>
    <div className="oc-field-grid">
      {([
        ['tool', zh ? '工具调用' : 'Tool calling'],
        ['vision', zh ? '图片输入' : 'Image input'],
        ['streaming', zh ? '流式输出' : 'Streaming'],
      ] as const).map(([key, label]) => <label className="field" key={key}><span className="field-label">{label}</span><select className="select" value={triState(model.capabilities[key].value)} onChange={event => updateCapability(key, booleanFact(event.target.value as TriState))}><option value="unknown">{zh ? '未知' : 'Unknown'}</option><option value="supported">{zh ? '支持' : 'Supported'}</option><option value="unsupported">{zh ? '不支持' : 'Not supported'}</option></select></label>)}
      <label className="field"><span className="field-label">{zh ? '思考能力' : 'Reasoning capability'}</span><select className="select" value={reasoningKind} onChange={event => {
        const value = reasoningValue(event.target.value as NativeReasoning['kind'], reasoning);
        updateCapability('native_reasoning', { value, basis: value ? 'user_declared' : 'unknown' });
      }}><option value="unknown">{zh ? '未知' : 'Unknown'}</option><option value="fixed">{zh ? '供应商固定' : 'Provider fixed'}</option><option value="toggle">{zh ? '开关' : 'On / off'}</option><option value="discrete">{zh ? '可选档位' : 'Discrete levels'}</option><option value="budget">{zh ? 'Token 预算' : 'Token budget'}</option></select></label>
      <label className="field"><span className="field-label">{zh ? '上下文上限 · tokens' : 'Context limit · tokens'}</span><input className="input" type="number" min="1" value={model.capabilities.context_tokens.value ?? ''} onChange={event => updateCapability('context_tokens', numberFact(event.target.value))} /></label>
      <label className="field"><span className="field-label">{zh ? '输出上限 · tokens' : 'Output limit · tokens'}</span><input className="input" type="number" min="1" value={model.capabilities.max_output_tokens.value ?? ''} onChange={event => updateCapability('max_output_tokens', numberFact(event.target.value))} /></label>
    </div>
    {reasoning?.kind === 'discrete' && <label className="field"><span className="field-label">{zh ? '支持的档位 · 从低到高，逗号分隔' : 'Supported levels · low to high, comma separated'}</span><input className="input" value={reasoning.profiles.join(', ')} placeholder="low, medium, high" onChange={event => {
      const profiles = event.target.value.split(',').map(value => value.trim()).filter(Boolean);
      updateCapability('native_reasoning', { value: { ...reasoning, profiles,
        ...(reasoning.default_profile && profiles.includes(reasoning.default_profile) ? { default_profile: reasoning.default_profile } : { default_profile: undefined }),
      }, basis: 'user_declared' });
    }} /></label>}
    {reasoning?.kind === 'budget' && <div className="oc-field-grid">
      {([
        ['minimum_tokens', zh ? '最小思考预算' : 'Minimum reasoning budget'],
        ['maximum_tokens', zh ? '最大思考预算' : 'Maximum reasoning budget'],
        ['step_tokens', zh ? '预算步长' : 'Budget step'],
      ] as const).map(([key, label]) => <label className="field" key={key}><span className="field-label">{label}</span><input className="input" type="number" min="1" value={reasoning[key]} onChange={event => updateCapability('native_reasoning', { value: { ...reasoning, [key]: Number(event.target.value) }, basis: 'user_declared' })} /></label>)}
    </div>}
    </Disclosure>
    </>}
  </fieldset>;
}
