import { useEffect, useLayoutEffect, useMemo, useState } from 'react';
import { flushSync } from 'react-dom';
import { safeDiagnosticCode } from '../error-code';
import { listenForContentInvalidation } from './content-invalidation';
import { observationAccessLost } from './observation-failure';
import { invoke } from '../host/index.ts';
import { Disclosure } from '../ui';

const MAX_BODY_BYTES = 1024 * 1024;
const MAX_PREVIEW_BYTES = 256 * 1024;
type WireBody = {
  bytes?: number[]; bytes_base64?: string; observed_bytes: string | number; complete: boolean; truncated: boolean;
};
type Body = {
  bytes: Uint8Array<ArrayBuffer>; observedBytes: string; complete: boolean; truncated: boolean;
};
type Capture<B> = {
  request_id: string;
  attempt_ordinal: number;
  upstream_protocol: string;
  streaming: boolean;
  response_status?: number | null;
  request: B;
  response: B;
};
type Page<B> = {
  attempts: { capture_id: string; attempt_ordinal: number; expires_at_ms?: number; payload: Capture<B> }[];
  next_after_attempt: number | null;
};

function decodeBody(value: WireBody): Body {
  if (!value || typeof value.complete !== 'boolean' || typeof value.truncated !== 'boolean') {
    throw new Error('RESPONSE_DATA_INVALID');
  }
  let bytes: Body['bytes'];
  if (typeof value.bytes_base64 === 'string' && value.bytes === undefined
    && value.bytes_base64.length <= 4 * Math.ceil(MAX_BODY_BYTES / 3)) {
    try {
      bytes = Uint8Array.from(atob(value.bytes_base64), byte => byte.charCodeAt(0));
    } catch {
      throw new Error('RESPONSE_DATA_INVALID');
    }
  } else if (Array.isArray(value.bytes) && value.bytes_base64 === undefined
    && value.bytes.length <= MAX_BODY_BYTES
    && value.bytes.every(byte => Number.isInteger(byte) && byte >= 0 && byte <= 255)) {
    bytes = Uint8Array.from(value.bytes);
  } else {
    throw new Error('RESPONSE_DATA_INVALID');
  }
  const observed = value.observed_bytes;
  if ((typeof observed === 'number' && !Number.isSafeInteger(observed))
    || (typeof observed !== 'string' && typeof observed !== 'number')
    || !/^(0|[1-9][0-9]{0,19})$/u.test(String(observed))) {
    throw new Error('RESPONSE_DATA_INVALID');
  }
  const count = BigInt(observed);
  if (bytes.length > MAX_BODY_BYTES || count > 18446744073709551615n || count < BigInt(bytes.length)
    || (!value.truncated && count !== BigInt(bytes.length))) {
    throw new Error('RESPONSE_DATA_INVALID');
  }
  return { bytes, observedBytes: String(observed), complete: value.complete, truncated: value.truncated };
}

function validatePage(page: Page<WireBody>, request: string, after: number | null): Page<Body> {
  let ordinal = after ?? -1;
  if (!page || !Array.isArray(page.attempts) || page.attempts.length > 3
    || (page.next_after_attempt !== null && !Number.isSafeInteger(page.next_after_attempt))) {
    throw new Error('RESPONSE_DATA_INVALID');
  }
  const attempts = page.attempts.map(record => {
    const value = record?.payload;
    if (!value || typeof record.capture_id !== 'string' || !Number.isSafeInteger(record.attempt_ordinal)
      || record.attempt_ordinal <= ordinal || value.attempt_ordinal !== record.attempt_ordinal
      || value.request_id !== request || typeof value.upstream_protocol !== 'string'
      || typeof value.streaming !== 'boolean'
      || (record.expires_at_ms !== undefined && !Number.isSafeInteger(record.expires_at_ms))
      || (value.response_status != null && (!Number.isInteger(value.response_status) || value.response_status < 100 || value.response_status > 599))) {
      throw new Error('RESPONSE_DATA_INVALID');
    }
    ordinal = record.attempt_ordinal;
    return { ...record, payload: { ...value, request: decodeBody(value.request), response: decodeBody(value.response) } };
  });
  if (page.next_after_attempt !== null && (attempts.length === 0 || page.next_after_attempt !== ordinal)) {
    throw new Error('RESPONSE_DATA_INVALID');
  }
  return { attempts: attempts.filter(record => (record.expires_at_ms ?? Infinity) > Date.now()), next_after_attempt: page.next_after_attempt };
}

// Validate first, then format tokens without round-tripping numbers, string escapes
// or duplicate keys through JavaScript values.
function formatJson(source: string): string | null {
  try { JSON.parse(source); } catch { return null; }
  const tokens = source.match(/"(?:[^"\\]|\\.)*"|[^\s{}\[\],:"]+|[{}\[\],:]/gu) ?? [];
  let depth = 0;
  const line = () => '\n' + '  '.repeat(Math.min(depth, 20));
  return tokens.map((token, index) => {
    const previous = tokens[index - 1];
    const next = tokens[index + 1];
    if (token === '{' || token === '[') {
      depth++;
      return token + (next === '}' || next === ']' ? '' : line());
    }
    if (token === '}' || token === ']') {
      depth--;
      return (previous === '{' || previous === '[' ? '' : line()) + token;
    }
    if (token === ',') return ',' + line();
    return token === ':' ? ': ' : token;
  }).join('');
}

function streamEvents(source: string) {
  return source.replace(/^\uFEFF/u, '').replace(/\r\n?/gu, '\n').split('\n\n').flatMap((frame, index, frames) => {
    const fields = frame.split('\n').flatMap(line => {
      const field = /^(data|event|id)(?:: ?([\s\S]*))?$/u.exec(line);
      return field ? [field] : [];
    });
    const data = fields.filter(field => field[1] === 'data').map(field => field[2] ?? '');
    if (!data.length) return [];
    const name = fields.filter(field => field[1] === 'event').at(-1)?.[2] || 'message';
    const id = fields.filter(field => field[1] === 'id').at(-1)?.[2];
    const payload = data.join('\n');
    return [{ name, id, payload: formatJson(payload) ?? payload, partial: index === frames.length - 1 }];
  });
}

function inspectBody(body: Body, streaming: boolean) {
  let raw: string;
  try {
    const limited = body.bytes.length > MAX_PREVIEW_BYTES;
    raw = new TextDecoder('utf-8', { fatal: true, ignoreBOM: true }).decode(
      body.bytes.subarray(0, MAX_PREVIEW_BYTES), { stream: limited },
    );
    if (!/[\u0000-\u0008\u000b\u000c\u000e-\u001f\u007f]/u.test(raw)) {
      return {
        raw,
        json: limited ? null : formatJson(raw.replace(/^\uFEFF/u, '')),
        events: streaming && !limited ? streamEvents(raw) : [],
        binary: false,
      };
    }
  } catch { /* Invalid UTF-8 uses the same bounded hex preview as binary data. */ }
  raw = Array.from(body.bytes.subarray(0, 256), byte => byte.toString(16).padStart(2, '0')).join(' ');
  if (body.bytes.length > 256) raw += ' …';
  return { raw, json: null, events: [], binary: true };
}

function downloadBody(body: Body, filename: string) {
  const url = URL.createObjectURL(new Blob([body.bytes], { type: 'application/octet-stream' }));
  const anchor = document.createElement('a');
  anchor.href = url;
  anchor.download = filename;
  anchor.click();
  window.setTimeout(() => URL.revokeObjectURL(url), 1000);
}

function BodyView({ body, response, streaming, language, filename, expires }: {
  body: Body; response: boolean; streaming: boolean; language: 'zh' | 'en'; filename: string; expires?: number;
}) {
  const text = (zh: string, en: string) => language === 'zh' ? zh : en;
  const [open, setOpen] = useState(false);
  const [rawView, setRawView] = useState(false);
  const preview = useMemo(() => open ? inspectBody(body, response && streaming) : null, [open, body, response, streaming]);
  const readableLabel = preview?.events.length ? text('SSE 事件', 'SSE events')
    : preview?.json != null ? text('格式化 JSON', 'Formatted JSON') : null;
  return <Disclosure className="native-details upstream-capture-body" language={language} open={open} onOpenChange={setOpen}
    label={response ? text('上游响应正文', 'Upstream response body') : text('上游请求正文', 'Upstream request body')}>
    {open && preview && <>
      <p>{text(`保留 ${body.bytes.length} / 已观察 ${body.observedBytes} 字节`, `${body.bytes.length} retained / ${body.observedBytes} observed bytes`)}</p>
      <p>{body.truncated && text('正文已截断。', 'Body truncated.')}
        {body.truncated && !body.complete && ' '}
        {!body.complete ? text('正文采集未完成。', 'Body capture incomplete.')
          : !body.truncated && text('正文采集完整。', 'Body capture complete.')}</p>
      <div className="upstream-capture-actions">
        {readableLabel && <div className="segmented" role="group" aria-label={text('正文视图', 'Body view')}>
          <button className={`segment${rawView ? '' : ' active'}`} type="button" aria-pressed={!rawView} onClick={() => setRawView(false)}>{readableLabel}</button>
          <button className={`segment${rawView ? ' active' : ''}`} type="button" aria-pressed={rawView} onClick={() => setRawView(true)}>{text('原始文本', 'Raw text')}</button>
        </div>}
        <button className="btn" type="button" onClick={() => { if ((expires ?? Infinity) > Date.now()) downloadBody(body, filename); }}>{text('下载保留字节', 'Download retained bytes')}</button>
      </div>
      {!preview.binary && body.bytes.length > MAX_PREVIEW_BYTES && <p>{text(
        '仅预览前 256 KiB。下载可保存全部保留字节。',
        'Preview shows the first 256 KiB. Download includes all retained bytes.',
      )}</p>}
      {preview.binary && <p>{text('二进制（前 256 字节的十六进制预览）', 'Binary (hex preview of the first 256 bytes)')}</p>}
      {!preview.raw ? <p>{text('已保留正文为空。', 'The retained body is empty.')}</p>
        : !rawView && preview.events.length ? <ol className="upstream-capture-events">
          {preview.events.map((event, index) => <li key={index}>
            <strong>{event.name}</strong>{event.id && <span> · ID {event.id}</span>}
            {event.partial && <span> · {text('事件未结束', 'Unterminated event')}</span>}
            <pre className="upstream-capture-text">{event.payload}</pre>
          </li>)}
        </ol> : <pre className="upstream-capture-text">{rawView ? preview.raw : preview.json ?? preview.raw}</pre>}
    </>}
  </Disclosure>;
}

/** Open only in the selected request's management Run record. No browser cache. */
export function UpstreamCaptureRecords({ request, language }: { request: string; language: 'zh' | 'en' }) {
  return <RequestCaptures key={request} request={request} language={language} />;
}

function RequestCaptures({ request, language }: { request: string; language: 'zh' | 'en' }) {
  const text = (zh: string, en: string) => language === 'zh' ? zh : en;
  const [page, setPage] = useState<Page<Body> | null>(null);
  const [busy, setBusy] = useState(true);
  const [error, setError] = useState('');
  const [query, setQuery] = useState<{ after: number | null } | null>(() => document.hidden ? null : { after: null });
  useLayoutEffect(() => {
    let wasHidden = document.hidden;
    let focused = !wasHidden && document.hasFocus();
    let refreshTimer: number | undefined;
    const invalidate = () => {
      window.clearTimeout(refreshTimer);
      if (!document.hidden) {
        // Coalesce nearby signals before opening a new first-page read.
        refreshTimer = window.setTimeout(() => {
          if (!document.hidden) setQuery({ after: null });
        }, 0);
      }
      // Remove selectable text and download handlers before the tab can be used again.
      flushSync(() => {
        setQuery(null);
        setPage(null);
        setBusy(true);
        setError('');
      });
    };
    const blur = () => { focused = false; };
    const focus = () => {
      if (document.hidden || focused) return;
      focused = true;
      wasHidden = false;
      invalidate();
    };
    const visibility = () => {
      if (document.hidden) {
        if (wasHidden) return;
        wasHidden = true;
        blur();
        invalidate();
      } else if (wasHidden) {
        wasHidden = false;
        focused = document.hasFocus();
        invalidate();
      }
    };
    const unlisten = listenForContentInvalidation(invalidate);
    document.addEventListener('visibilitychange', visibility);
    window.addEventListener('blur', blur);
    window.addEventListener('focus', focus);
    return () => {
      window.clearTimeout(refreshTimer);
      unlisten();
      document.removeEventListener('visibilitychange', visibility);
      window.removeEventListener('blur', blur);
      window.removeEventListener('focus', focus);
    };
  }, []);
  useLayoutEffect(() => {
    if (!query || document.hidden) return;
    let current = true;
    setBusy(true);
    setError('');
    void invoke<Page<WireBody>>('workspace_upstream_capture_attempts', {
      request_id: request, after_attempt: query.after, limit: 3,
    }).then(response => {
      if (!current) return;
      const value = validatePage(response, request, query.after);
      setPage(previous => query.after === null ? value : {
        attempts: [...(previous?.attempts ?? []), ...value.attempts], next_after_attempt: value.next_after_attempt,
      });
    }).catch(reason => {
      if (current) {
        const code = safeDiagnosticCode(reason, 'UPSTREAM_CAPTURE_UNAVAILABLE');
        if (observationAccessLost(reason) || ['UPSTREAM_CAPTURE_DENIED', 'UPSTREAM_CAPTURE_NOT_FOUND',
          'UPSTREAM_CAPTURE_INVALIDATED'].includes(code)) setPage(null);
        setError(code);
      }
    }).finally(() => { if (current) setBusy(false); });
    return () => { current = false; };
  }, [request, query]);
  const expires = page?.attempts.reduce((earliest, record) => Math.min(earliest, record.expires_at_ms ?? Infinity), Infinity) ?? Infinity;
  useEffect(() => {
    if (!Number.isFinite(expires)) return;
    let timer = 0;
    const retireExpired = () => {
      window.clearTimeout(timer);
      const now = Date.now();
      if (expires > now) {
        timer = window.setTimeout(retireExpired, Math.min(expires - now, 0x7fffffff));
        return;
      }
      setPage(previous => previous && {
        ...previous,
        attempts: previous.attempts.filter(record => (record.expires_at_ms ?? Infinity) > now),
      });
    };
    retireExpired();
    document.addEventListener('visibilitychange', retireExpired);
    return () => {
      window.clearTimeout(timer);
      document.removeEventListener('visibilitychange', retireExpired);
    };
  }, [expires]);

  return <section className="fact-section upstream-capture-records" data-request-id={request}>
    <h4>{text('上游原始正文', 'Upstream raw bodies')}</h4>
    <p>{text('仅显示此请求已保留的上游尝试。未显示正文可能因未开启采集、尚未送达、过期或已删除。', 'Retained upstream attempts for this request only. Missing bodies may not have been captured, may still be pending, expired, or deleted.')}</p>
    {busy && <p role="status">{text('正在读取原始正文…', 'Reading raw bodies…')}</p>}
    {error && <div className="callout bad" role="alert"><div><p>{text(`无法读取原始正文（${error}）。`, `Could not read raw bodies (${error}).`)}</p><button type="button" className="btn" onClick={() => setQuery({ after: page ? query?.after ?? null : null })}>{text('重试', 'Retry')}</button></div></div>}
    {!busy && !error && page?.attempts.length === 0 && <p>{text('没有已保留的上游原始正文。', 'No retained upstream raw bodies.')}</p>}
    {page?.attempts.map(record => <article key={record.capture_id} className="upstream-capture-attempt">
      <h5>{text('尝试', 'Attempt')} {record.attempt_ordinal} · {record.payload.upstream_protocol} · {record.payload.response_status == null ? text('未收到 HTTP 状态', 'No HTTP status received') : `HTTP ${record.payload.response_status}`}</h5>
      <BodyView expires={record.expires_at_ms} body={record.payload.request} response={false} streaming={record.payload.streaming} language={language} filename={`upstream-attempt-${record.attempt_ordinal}-request.bin`} />
      <BodyView expires={record.expires_at_ms} body={record.payload.response} response streaming={record.payload.streaming} language={language} filename={`upstream-attempt-${record.attempt_ordinal}-response.bin`} />
    </article>)}
    {page?.next_after_attempt !== null && page?.next_after_attempt !== undefined && <button className="btn" type="button" disabled={busy || Boolean(error)} onClick={() => setQuery({ after: page.next_after_attempt })}>{text('更多上游尝试', 'More upstream attempts')}</button>}
  </section>;
}
