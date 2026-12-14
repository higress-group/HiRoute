import type { ReactNode } from 'react';
import { Fragment, useEffect, useRef } from 'react';
import { UiIcon } from '../ui';
import { contentStateLabel, type ContentState } from './session-content-status';

export type SafeFact = {
  event_id: string; sequence: number; occurred_at_ms: number | null;
  event_kind: string; attempt_ordinal: number | null; native_model: string | null;
  input_tokens: number | null; output_tokens: number | null;
  cache_read_tokens: number | null; cache_write_tokens: number | null;
  reasoning_tokens: number | null; outcome: string | null; sensitive_fields_deleted: boolean;
  failure_reason?: string | null;
  attempt_failure?: { upstream_http_status: number | null; interrupted_after_send: boolean; timeout: string | null } | null;
};

const failureLabels = new Map<string, [string, string]>([
  ['dns_failed', ['上游 DNS 解析失败', 'Upstream DNS lookup failed']],
  ['proxy_dns_failed', ['代理 DNS 解析失败', 'Proxy DNS lookup failed']],
  ['attempt_deadline', ['尝试超时', 'Attempt timed out']],
  ['credential_unavailable', ['上游凭据不可用', 'Upstream credentials unavailable']],
  ['runtime_state_authority_failed', ['运行状态检查失败', 'Runtime state check failed']],
  ['provider_authority', ['上游供应商授权失败', 'Provider authorization failed']],
  ['provider_protocol', ['上游协议准备失败', 'Upstream protocol preparation failed']],
  ['memory_budget_exceeded', ['超出请求内存预算', 'Request memory budget exceeded']],
  ['body_limit_exceeded', ['超出请求正文大小限制', 'Request body size limit exceeded']],
  ['invalid_body_state', ['请求正文状态无效', 'Invalid request body state']],
  ['invalid_metadata', ['请求元数据无效', 'Invalid request metadata']],
  ['unsupported', ['请求包含不受支持的内容', 'Request contains unsupported input']],
  ['deadline', ['请求超时', 'Request timed out']],
  ['cleanup_timeout', ['清理超时', 'Cleanup timed out']],
  ['operation_panic', ['请求处理发生内部错误', 'Internal error while processing the request']],
  ['attempt_request_filter', ['请求过滤处理失败', 'Request filter failed']],
  ['materialization_failed', ['上游请求准备失败', 'Could not prepare the upstream request']],
  ['request_send_guard_rejected', ['发送前检查未通过', 'Pre-send check did not pass']],
  ['request_send_commit_rejected', ['发送授权提交被拒绝', 'Send authorization commit was rejected']],
  ['other', ['其他已记录故障', 'Other recorded failure']],
]);

const timeoutLabels = new Map<string, [string, string]>([
  ['connect', ['连接超时', 'Connection timed out']],
  ['request_write', ['请求写入超时', 'Request write timed out']],
  ['first_byte', ['等待首字节超时', 'Timed out waiting for the first byte']],
  ['stream_idle', ['响应流空闲超时', 'Response stream timed out while idle']],
  ['attempt_deadline', ['尝试超时', 'Attempt timed out']],
]);

export function RuntimeFacts({ language, summary, facts, partial, busy, error, next, contentState, usage, onNext, onClose, onClear }: {
  language: 'zh' | 'en'; facts: SafeFact[]; partial: boolean; busy: boolean; error: string;
  summary?: { outcome: string | null; finalModel: string | null; modelFallback: boolean | null };
  contentState: ContentState;
  usage?: ReactNode;
  next: boolean; onNext(): void; onClose(): void; onClear?(): void;
}) {
  const text = (cn: string, en: string) => language === 'zh' ? cn : en;
  const meaningful = facts.filter(fact => fact.native_model !== null || fact.outcome !== null || [fact.input_tokens, fact.output_tokens, fact.cache_read_tokens, fact.cache_write_tokens, fact.reasoning_tokens].some(value => value !== null));
  const outcomes = new Map<string, string>([
    ['accepted', text('响应已交付', 'Response delivered')],
    ['failed', text('失败', 'Failed')],
    ['cancelled', text('已取消', 'Cancelled')],
    ['completed', text('请求已完成', 'Request completed')],
    ['postcommit_partial', text('响应已部分交付', 'Response partially delivered')],
    ['postcommit_transport_failed', text('响应开始交付后中断', 'Response delivery interrupted')],
  ]);
  const finished = [...facts].reverse().find(fact => fact.event_kind === 'request_finished');
  const outcome = finished?.outcome ?? summary?.outcome;
  const reason = finished?.outcome === 'failed' ? finished.failure_reason : null;
  const failureLabel = reason ? failureLabels.get(reason) : undefined;
  const reasonRead = !busy && !error && !partial && !next;
  const finalModel = summary?.finalModel ?? [...meaningful].reverse().find(fact => fact.native_model)?.native_model ?? null;
  const panel = useRef<HTMLElement>(null);
  const returnTarget = useRef<HTMLElement | null>(null);

  useEffect(() => {
    returnTarget.current = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    const backgrounds: { element: HTMLElement; inert: boolean }[] = [];
    let branch = panel.current?.parentElement;
    while (branch?.parentElement && branch !== document.body) {
      for (const sibling of Array.from(branch.parentElement.children)) {
        if (sibling !== branch && sibling instanceof HTMLElement) {
          backgrounds.push({ element: sibling, inert: sibling.inert });
          sibling.inert = true;
        }
      }
      branch = branch.parentElement;
    }
    const frame = requestAnimationFrame(() => panel.current?.focus());
    return () => {
      cancelAnimationFrame(frame);
      backgrounds.forEach(({ element, inert }) => { element.inert = inert; });
      requestAnimationFrame(() => returnTarget.current?.isConnected && returnTarget.current.focus());
    };
  }, []);

  return <aside ref={panel} className="run-inspector" role="dialog" aria-modal="true" aria-labelledby="run-inspector-title" tabIndex={-1} data-autofocus onKeyDown={event => {
    if (event.key === 'Escape') { event.preventDefault(); onClose(); }
    if (event.key !== 'Tab') return;
    const controls = Array.from(panel.current?.querySelectorAll<HTMLElement>('button:not([disabled]), summary, [tabindex]:not([tabindex="-1"])') ?? []).filter(element => element.getClientRects().length > 0);
    if (!controls.length) return;
    if (event.shiftKey && document.activeElement === controls[0]) { event.preventDefault(); controls.at(-1)?.focus(); }
    else if (!event.shiftKey && document.activeElement === controls.at(-1)) { event.preventDefault(); controls[0].focus(); }
  }}>
    <header className="inspector-head"><div><h3 id="run-inspector-title">{text('运行记录', 'Run record')}</h3><p>{text('仅展示已记录的信息', 'Recorded information only')}</p></div><button className="icon-btn" type="button" aria-label={text('关闭运行记录', 'Close run record')} onClick={onClose}><UiIcon name="close" /></button></header>
    <div className="inspector-body">
      {busy && <div className="oc-status-row" role="status"><span className="oc-spinner" /><p>{text('正在读取运行记录…', 'Reading the run record…')}</p></div>}
      {error && <div className="callout bad" role="alert" data-error-code={error}><UiIcon name="warning" /><div><strong>{text('运行记录暂不可用', 'Run record unavailable')}</strong><button className="btn" type="button" onClick={onNext}>{text('重试', 'Retry')}</button></div></div>}
      {partial && <div className="callout warn" role="status"><UiIcon name="warning" /><span>{text('部分运行记录尚未取得。', 'Some run records are unavailable.')}</span></div>}
      <section className="fact-section"><h4>{text('模型使用', 'Model usage')}</h4><dl className="fact-kv">
        <dt>{text('最终模型', 'Final model')}</dt><dd>{finalModel ?? text('尚未记录', 'Not recorded')}</dd>
        <dt>{text('请求内回退', 'Request fallback')}</dt><dd>{summary?.modelFallback === true ? text('已发生', 'Observed') : summary?.modelFallback === false ? text('未发生', 'None') : text('尚未记录', 'Not recorded')}</dd>
        <dt>{text('结果', 'Result')}</dt><dd>{outcome ? outcomes.get(outcome) ?? text('结果已记录', 'Result recorded') : text('尚未记录', 'Not recorded')}</dd>
        {outcome === 'failed' && (reason || reasonRead) && <>
          <dt>{failureLabel ? text('失败原因（已记录尝试数为 0）', 'Failure reason (0 recorded attempts)') : text('请求失败原因', 'Request failure reason')}</dt>
          <dd>{failureLabel ? text(...failureLabel) : reason ? text('未知失败原因', 'Unknown failure reason') : text('尚未记录', 'Not recorded')}</dd>
        </>}
        {facts.map(({ event_id, event_kind, attempt_ordinal, attempt_failure }) => {
          if (event_kind !== 'attempt_finished' || !attempt_ordinal || !attempt_failure) return null;
          const status = attempt_failure.upstream_http_status;
          const http = Number.isInteger(status) && status !== null && status >= 400 && status <= 599
            ? text(`上游返回 HTTP ${status}`, `Upstream returned HTTP ${status}`) : null;
          const timeout = attempt_failure.timeout ? timeoutLabels.get(attempt_failure.timeout) : undefined;
          const interrupted = attempt_failure.interrupted_after_send === true
            ? text('发送后中断', 'Interrupted after sending') : null;
          const detail = [http, interrupted, interrupted && timeout && text(...timeout)].filter(Boolean).join(' · ');
          return detail ? <Fragment key={event_id}>
            <dt>{text(`尝试 ${attempt_ordinal}`, `Attempt ${attempt_ordinal}`)}</dt><dd>{detail}</dd>
          </Fragment> : null;
        })}
      </dl></section>
      {usage}
      <section className="fact-section"><h4>{text('记录状态', 'Record status')}</h4><dl className="fact-kv"><dt>{text('本次请求正文', 'Request content')}</dt><dd>{contentStateLabel(contentState, language)}</dd></dl></section>
      {next && <button className="btn" type="button" disabled={busy} onClick={onNext}>{text('下一页记录', 'Next records')}</button>}
      {onClear && <button className="btn inspector-clear" type="button" onClick={onClear}><UiIcon name="trash" />{text('清理此会话', 'Clear this session')}</button>}
    </div>
  </aside>;
}
