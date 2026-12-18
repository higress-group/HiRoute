import { useId, useState, type ReactNode } from 'react';

export function SubscriptionProxyReview({ editing, language, onCancel, children }: {
  editing: boolean;
  language: 'zh' | 'en';
  writable?: boolean;
  onCancel(): void;
  children(parts: { panel: ReactNode; actions: ReactNode; saving: boolean }): ReactNode;
}) {
  const text = (zh: string, en: string) => language === 'zh' ? zh : en;
  const formId = useId();
  const [mode, setMode] = useState('');
  const [url, setUrl] = useState('');
  const [bypass, setBypass] = useState('');

  return children({
    saving: false,
    actions: <>
      <button className="btn" type="button" onClick={onCancel}>{text('关闭', 'Close')}</button>
      <button className="btn btn-primary" type="submit" form={formId} disabled>{text('保存并重启 HiRoute', 'Save and restart HiRoute')}</button>
    </>,
    panel: editing && <form id={formId} className="subscription-proxy-panel" aria-label={text('订阅连接代理', 'Subscription connection proxy')} onSubmit={event => event.preventDefault()}>
      <strong>{text('订阅连接代理', 'Subscription connection proxy')}</strong>
      <p className="oc-meta">{text('用于 HiRoute 接入的全部订阅及订阅检查。', 'Applies to all subscriptions connected through HiRoute and their checks.')}</p>
      <p className="field-help" role="status">{text('当前保存策略未知。此管理服务不提供订阅代理读取、保存或重启操作。下方字段可供查看，输入仅保留在当前页面。', 'The saved policy is unknown. This management service does not provide subscription proxy reads, saves or restarts. Review the fields below; input stays on this page.')}</p>
      <div className="subscription-proxy-control">
        <label className="field-label">{text('连接方式', 'Connection mode')}
          <select className="select" aria-label={text('订阅代理模式', 'Subscription proxy mode')} value={mode} onChange={event => setMode(event.target.value)}>
            <option value="">{text('选择以查看设置', 'Choose to review settings')}</option>
            <option value="inherit">{text('自动（使用启动时的代理）', 'Automatic (use launch proxy)')}</option>
            <option value="direct">{text('直接连接', 'Direct connection')}</option>
            <option value="manual">{text('手动代理', 'Manual proxy')}</option>
          </select>
        </label>
        {mode === 'manual' && <>
          <label className="field-label">{text('HTTP / HTTPS 代理地址', 'HTTP / HTTPS proxy URL')}<input className="input" type="url" maxLength={2048} aria-label={text('订阅代理地址', 'Subscription proxy URL')} placeholder={text('http://127.0.0.1:端口', 'http://127.0.0.1:port')} value={url} onChange={event => setUrl(event.target.value)} /></label>
          <label className="field-label">{text('绕过代理的地址（可选）', 'Proxy bypass list (optional)')}<input className="input" maxLength={4096} aria-label={text('订阅代理绕过列表', 'Subscription proxy bypass list')} placeholder="example.com,198.51.100.0/24" value={bypass} onChange={event => setBypass(event.target.value)} /></label>
          <span className="field-help">{text('多个地址用逗号分隔；本机地址自动绕过。代理地址暂不支持用户名或密码。', 'Separate entries with commas; local addresses always bypass the proxy. Proxy URLs do not support usernames or passwords.')}</span>
        </>}
        {mode === 'inherit' && <span className="field-help">{text('使用 HiRoute 启动时已有的代理设置。', 'Uses the proxy settings available when HiRoute starts.')}</span>}
        {mode === 'direct' && <span className="field-help">{text('订阅连接不使用代理。', 'Subscription connections bypass the proxy.')}</span>}
      </div>
      <p className="field-help">{text('支持此操作的服务会在保存后重启 HiRoute，正在执行的请求和任务可能中断。', 'On a service that supports this operation, saving restarts HiRoute and may interrupt active requests and tasks.')}</p>
    </form>,
  });
}
