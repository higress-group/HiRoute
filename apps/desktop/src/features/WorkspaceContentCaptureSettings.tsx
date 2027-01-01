import { useEffect, useId, useState } from 'react';
import { safeDiagnosticCode } from '../error-code';
import { invoke } from '../host/index.ts';
import type { Language } from '../ui/preferences';
import { CaptureStorageSettings } from './CaptureStorageSettings';

type Policy = {
  enabled: boolean;
  revision: string;
  managed_available: boolean;
  request_limit_kib?: number;
  response_limit_kib?: number;
};

const DEFAULT_LIMIT_KIB = 256;
const MAX_LIMIT_KIB = 1024;
const validLimit = (value: unknown): value is number => typeof value === 'number' && Number.isInteger(value)
  && value >= DEFAULT_LIMIT_KIB && value <= MAX_LIMIT_KIB;

function validatePolicy(value: Policy): Policy {
  if (typeof value?.enabled !== 'boolean' || typeof value.managed_available !== 'boolean'
    || typeof value.revision !== 'string' || !/^(0|[1-9][0-9]{0,19})$/.test(value.revision)
    || ((value.request_limit_kib !== undefined || value.response_limit_kib !== undefined)
      && !(validLimit(value.request_limit_kib) && validLimit(value.response_limit_kib)))) {
    throw new Error('RESPONSE_DATA_INVALID');
  }
  return value;
}

export function WorkspaceContentCaptureSettings({ language, readOnly = false }: { language: Language; readOnly?: boolean }) {
  return <><CapturePolicySettings language={language} readOnly={readOnly} /><CapturePolicySettings language={language} upstream readOnly={readOnly} /><CaptureStorageSettings language={language} readOnly={readOnly} /></>;
}

function CapturePolicySettings({ language, upstream = false, readOnly = false }: { language: Language; upstream?: boolean; readOnly?: boolean }) {
  const text = (zh: string, en: string) => language === 'zh' ? zh : en;
  const heading = useId();
  const details = useId();
  const [policy, setPolicy] = useState<Policy | null>(null);
  const [reading, setReading] = useState(true);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState('');
  const [refresh, setRefresh] = useState(0);
  const [requestDraft, setRequestDraft] = useState<string | null>(null);
  const [responseDraft, setResponseDraft] = useState<string | null>(null);

  useEffect(() => {
    let current = true;
    void invoke<Policy>(upstream ? 'workspace_upstream_capture_read' : 'workspace_content_capture_read').then(validatePolicy).then(value => {
      if (current) setPolicy(value);
    }).catch(error => {
      if (current) setError(safeDiagnosticCode(error, 'CONTENT_CAPTURE_UNAVAILABLE'));
    }).finally(() => {
      if (current) setReading(false);
    });
    return () => { current = false; };
  }, [refresh, upstream]);

  const reload = () => {
    setError('');
    setReading(true);
    setRefresh(value => value + 1);
  };

  const requestLimit = policy?.request_limit_kib;
  const responseLimit = policy?.response_limit_kib;
  const requestValue = requestDraft ?? String(requestLimit ?? DEFAULT_LIMIT_KIB);
  const responseValue = responseDraft ?? String(responseLimit ?? DEFAULT_LIMIT_KIB);
  const valid = validLimit(Number(requestValue)) && validLimit(Number(responseValue));
  const dirty = requestValue !== String(requestLimit) || responseValue !== String(responseLimit);
  const locked = readOnly || reading || saving || !policy?.managed_available;
  const resetLimits = () => { setRequestDraft(null); setResponseDraft(null); };

  async function save(enabled: boolean, saveLimits = false) {
    if (!policy || locked || error || (saveLimits && (!valid || !dirty))) return;
    setSaving(true);
    try {
      setPolicy(validatePolicy(await invoke<Policy>(upstream ? 'workspace_upstream_capture_set' : 'workspace_content_capture_set', {
        expected_revision: policy.revision,
        enabled,
        ...(saveLimits ? { request_limit_kib: Number(requestValue), response_limit_kib: Number(responseValue) } : {}),
      })));
      if (saveLimits) resetLimits();
    } catch (error) {
      setError(safeDiagnosticCode(error, 'CONTENT_CAPTURE_UNAVAILABLE'));
    } finally {
      setSaving(false);
    }
  }

  const status = saving
    ? text('正在保存策略…', 'Saving policy…')
    : reading
      ? text('正在读取策略…', 'Reading policy…')
      : error === 'CONTENT_CAPTURE_CONFLICT'
        ? text('已保存的策略版本已变化。请刷新后再修改。', 'The saved policy revision changed. Refresh before editing.')
        : error === 'CONTENT_CAPTURE_UNMANAGED'
          ? text('当前部署无法管理内容采集。请刷新策略状态。', 'This deployment cannot manage capture. Refresh the policy status.')
          : error
            ? text(`无法确认当前策略（${error}）。请刷新查看。`, `Could not confirm the current policy (${error}). Refresh to check.`)
            : !policy?.managed_available
              ? text('此部署不支持动态切换。', 'Dynamic switching is unavailable on this deployment.')
              : text('Gateway 同步策略后应用。各 Gateway 的应用状态尚未确认。', 'Gateways apply the policy after syncing. Application by individual Gateways is unverified.');

  return <section className={`settings-group ${upstream ? 'workspace-upstream-capture' : 'workspace-content-capture'}`} aria-labelledby={heading}>
    <h2 id={heading}>{upstream ? text('上游原始正文采集', 'Upstream raw body capture') : text('工作区内容采集', 'Workspace content capture')}</h2>
    <div className="settings-list"><div className="settings-row">
      <div className="settings-copy">
        <strong>{upstream ? text('持续记录每次上游尝试', 'Continuously record upstream attempts') : text('请求与响应正文', 'Request and response content')}</strong>
        <span id={details}>{upstream ? text('默认关闭，独立于会话内容采集。开启后持续保存发送到上游的请求正文和收到的响应正文（包括回退与 SSE）。每次尝试分别按请求与响应上限保留原始字节，超出会截断并标记。可在运行记录查看；关闭后已有正文仍按保留与删除规则处理。正文可能包含敏感内容。', 'Off by default and independent of conversation capture. While on, saves outbound request and inbound response bodies for each upstream attempt, including fallback and SSE. Each attempt retains original bytes up to the request and response limits and marks larger bodies as truncated. View them in Run records. Turning it off keeps existing bodies subject to retention and deletion. Bodies may contain sensitive content.') : text('适用于此工作区的受管 Gateway。关闭后不会删除已保留内容。', 'Applies to managed Gateways in this workspace. Turning it off keeps previously retained content.')}</span>
        <span role="status">
          {policy && !error && (policy.enabled
            ? text('已保存策略：开启。', 'Saved policy: On.')
            : text('已保存策略：关闭。', 'Saved policy: Off.'))}
          {' '}{status}
        </span>
      </div>
      {error
        ? <button className="btn" type="button" onClick={reload}>{text('刷新策略', 'Refresh policy')}</button>
        : <button className="btn" type="button" aria-describedby={details}
          disabled={locked} onClick={() => policy && void save(!policy.enabled)}>
          {policy?.managed_available
            ? policy.enabled ? text('关闭采集', 'Turn capture off') : text('开启采集', 'Turn capture on')
            : text('采集切换不可用', 'Capture toggle unavailable')}
        </button>}
    </div>
      {upstream && requestLimit !== undefined && responseLimit !== undefined && <>
        <div className="settings-row"><div className="oc-field-grid" style={{ width: '100%' }}>
          <label className="field"><span className="field-label">{text('请求正文上限（KiB）', 'Request body limit (KiB)')}</span>
            <input className="input" name="upstream-request-limit" type="number" min={DEFAULT_LIMIT_KIB} max={MAX_LIMIT_KIB} step="1"
              value={requestValue} disabled={locked || Boolean(error)} onChange={event => setRequestDraft(event.target.value)} />
          </label>
          <label className="field"><span className="field-label">{text('响应正文上限（KiB）', 'Response body limit (KiB)')}</span>
            <input className="input" name="upstream-response-limit" type="number" min={DEFAULT_LIMIT_KIB} max={MAX_LIMIT_KIB} step="1"
              value={responseValue} disabled={locked || Boolean(error)} onChange={event => setResponseDraft(event.target.value)} />
          </label>
        </div><div className="settings-copy">
          <span>{text('每个方向可设为 256 至 1024 KiB，默认 256 KiB。旧版 Gateway 继续使用 256 KiB。', 'Each direction accepts 256–1024 KiB and defaults to 256 KiB. Older Gateways continue to use 256 KiB.')}</span>
          {dirty && !valid && <span role="alert">{text('请输入 256 至 1024 之间的整数。', 'Enter whole numbers between 256 and 1024.')}</span>}
        </div></div>
        <div className="settings-row"><div className="form-actions">
          <button className="btn btn-primary" type="button" disabled={locked || !dirty || !valid || Boolean(error)}
            onClick={() => policy && void save(policy.enabled, true)}>{text('保存正文上限', 'Save body limits')}</button>
          <button className="btn" type="button" disabled={saving || !dirty} onClick={resetLimits}>{text('取消修改', 'Cancel changes')}</button>
        </div></div>
      </>}
      {upstream && policy && requestLimit === undefined && <div className="settings-row"><div className="settings-copy">
        <span>{text('当前管理服务每个方向固定保留 256 KiB。', 'This management service uses a fixed limit of 256 KiB per direction.')}</span>
      </div></div>}
    </div>
  </section>;
}
