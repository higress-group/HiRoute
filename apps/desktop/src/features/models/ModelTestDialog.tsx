import { useEffect, useRef, useState, type ReactNode } from 'react';
import { Dialog, UiIcon } from '../../ui';
import { testErrorMessage, type TestOutcome } from './model-test';
import type { Copy } from './route-mapping';
import './model-test.css';

export function ModelTestDialog({ t, gateway, onClose, children, ready, run }: {
  t: Copy; gateway: boolean; onClose(): void; children: ReactNode; ready: boolean;
  run(message: string, signal: AbortSignal): Promise<TestOutcome>;
}) {
  const current = useRef<AbortController | null>(null);
  const [message, setMessage] = useState(t('请只回复 OK。', 'Reply with OK only.'));
  const canSend = ready && !!message.trim();
  const [busy, setBusy] = useState(false);
  const [result, setResult] = useState<(TestOutcome & { elapsed: number }) | null>(null);
  useEffect(() => () => current.current?.abort(), []);

  async function send() {
    if (!canSend || current.current) return;
    const controller = new AbortController();
    current.current = controller;
    setBusy(true);
    setResult(null);
    const start = performance.now();
    let outcome: TestOutcome;
    try {
      outcome = await run(message, controller.signal);
    } catch (error) {
      // Protocol errors may contain user prompts or credentials. Only show known messages.
      outcome = { error: (error as { code?: string })?.code === 'MODEL_TEST_TIMEOUT' ? 'timeout' : 'unavailable' };
    }
    if (controller.signal.aborted) return;
    current.current = null;
    setBusy(false);
    setResult({ ...outcome, elapsed: Math.round(performance.now() - start) });
  }

  function close() {
    current.current?.abort();
    onClose();
  }

  return <Dialog open className={gateway ? 'model-test model-test-gateway' : 'model-test'} title={gateway ? t('网关测试', 'Gateway test') : t('上游测试', 'Upstream test')}
    closeLabel={t('关闭测试', 'Close test')} onClose={close}
    footer={<>
      <button type="button" className="btn" onClick={close}>{busy ? t('停止等待', 'Stop waiting') : t('关闭', 'Close')}</button>
      <button type="button" className="btn btn-primary" disabled={!canSend || busy} onClick={() => void send()}>
        {busy ? t('测试中…', 'Testing…') : t('发送测试', 'Send test')}
      </button>
    </>}>
    <div className="model-test-form">
      <fieldset disabled={busy} className="model-test-inputs" onChange={() => setResult(null)}>
        {children}
        <label className="field"><span className="field-label">{t('测试消息', 'Test message')}</span>
          <textarea className="input" rows={3} autoComplete="off" value={message} onChange={event => setMessage(event.target.value)} />
        </label>
      </fieldset>
      <div className="field-help">{t('发送测试会发起真实推理，可能产生费用。请勿输入敏感信息。', 'Sending a test runs real inference and may incur charges. Avoid sensitive information.')}</div>
    </div>
    <section className="model-test-output" aria-label={t('测试结果', 'Test result')} aria-busy={busy}>
      <div className="model-test-heading">
        <strong>{t('测试结果', 'Test result')}</strong>
        {result && <span className="test-time">{t('总耗时', 'Elapsed')} {result.elapsed} ms</span>}
      </div>
      {busy ? <div role="status" className="model-test-wait">
        <span className="oc-spinner" />{t('等待响应中。停止等待后，请求仍可能计费。', 'Waiting for a response. Stopping may still incur charges.')}
      </div> : !result ? <p className="field-help">{t('发送后，回复和用量会显示在这里。', 'Send a test to see the reply and usage here.')}</p>
        : <div className="model-test-result" tabIndex={0}>
          {result.error ? <div role="alert" className="callout bad"><UiIcon name="warning" />{testErrorMessage(result.error, gateway, t)}</div>
            : <>
              <strong role="status">{t('测试通过', 'Test passed')}</strong>
              {result.reply && <p className="model-test-reply">{result.reply}</p>}
              <dl>
                {result.model && <><dt>{t('响应中的模型名', 'Response model')}</dt><dd>{result.model}</dd></>}
                {result.inputTokens != null && <><dt>{t('输入 Token', 'Input tokens')}</dt><dd>{result.inputTokens}</dd></>}
                {result.outputTokens != null && <><dt>{t('输出 Token', 'Output tokens')}</dt><dd>{result.outputTokens}</dd></>}
              </dl>
            </>}
        </div>}
    </section>
  </Dialog>;
}
