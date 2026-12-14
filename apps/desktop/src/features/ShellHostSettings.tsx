import { useEffect, useState } from 'react';
import { hostCapabilities, invoke } from '../host/index.ts';
import { safeDiagnosticCode } from '../error-code';
import type { Language } from '../ui/preferences';
import { Dialog } from '../ui/Dialog';
import { agentDisplayName } from './agents/ecosystems';

type RemovalReview = { agents: string[]; confirmation: string };

export function ShellHostSettings({ active, language }: { active: boolean; language: Language }) {
  const text = (zh: string, en: string) => language === 'zh' ? zh : en;
  const host = hostCapabilities();
  const shell = host.host === 'shell-console';
  const windows = host.platform === 'windows';
  const login = shell && windows && host.login_start === true;
  const browser = shell && (host.open_in_browser === true || (windows && host.open_in_browser === undefined));
  const restart = shell && (host.restart_service === true || (windows && host.restart_service === undefined));
  const remove = shell && host.platform === 'linux' && host.remove_runtime === true;
  const showUnavailable = host.host === 'console';
  const [enabled, setEnabled] = useState<boolean | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const [confirmation, setConfirmation] = useState<'restart_service' | 'remove_runtime' | null>(null);
  const [removalReview, setRemovalReview] = useState<RemovalReview | null>(null);
  const removing = confirmation === 'remove_runtime';
  const confirmTitle = removing
    ? text('移除后台服务？', 'Remove the background service?')
    : text('重启后台服务？', 'Restart the background service?');
  const confirmLabel = removing
    ? busy ? text('正在移除…', 'Removing…') : text('确认移除', 'Remove service')
    : busy ? text('正在重启…', 'Restarting…') : text('确认重启', 'Restart service');
  useEffect(() => {
    if (!active || !login) return;
    let current = true;
    void invoke<{ enabled: boolean }>('login_start_get').then(value => { if (current) setEnabled(value.enabled); })
      .catch(cause => { if (current) setError(safeDiagnosticCode(cause, 'SHELL_LOGIN_UNAVAILABLE')); });
    return () => { current = false; };
  }, [active, login]);
  function closeConfirmation() {
    setConfirmation(null);
    setRemovalReview(null);
  }
  async function previewRemoval() {
    if (busy) return;
    if (!remove) {
      setConfirmation('remove_runtime');
      return;
    }
    setBusy(true);
    setError('');
    try {
      setRemovalReview(await invoke<RemovalReview>('preview_runtime_removal'));
      setConfirmation('remove_runtime');
    } catch (cause) {
      setError(safeDiagnosticCode(cause, 'RUNTIME_REMOVE_BLOCKED'));
    } finally {
      setBusy(false);
    }
  }
  async function action(command: string, args = {}) {
    if (busy) return;
    if ((command === 'login_start_set' && !login) || (command === 'open_in_browser' && !browser)
      || (command === 'restart_service' && !restart) || (command === 'remove_runtime' && !remove)) return;
    setBusy(true); setError('');
    try {
      const value = await invoke<{ enabled: boolean } | null>(command, args);
      if (command === 'login_start_set' && value) setEnabled(value.enabled);
    } catch (cause) { setError(safeDiagnosticCode(cause, 'SHELL_HOST_UNAVAILABLE')); }
    finally { setBusy(false); closeConfirmation(); }
  }
  if (!showUnavailable && !login && !browser && !restart && !remove) return null;
  return <section className="settings-group"><h2>{windows ? text('Windows 桌面应用', 'Windows Desktop') : text('本机桌面应用', 'Desktop app')}</h2><div className="settings-list">
    {(login || showUnavailable) && <div className="settings-row"><div className="settings-copy"><strong>{text('登录时启动', 'Start at login')}</strong><span>{text('同时管理桌面窗口和当前用户的后台服务', 'Manage the Desktop window and current-user background service together')}</span>{!login && <span>{text('当前 Console 无法管理桌面登录启动；请在支持此功能的桌面应用中设置。', 'This Console cannot manage Desktop login startup. Configure it in a Desktop app that supports this feature.')}</span>}</div>
      <button className="btn" type="button" aria-pressed={enabled === true} disabled={!login || busy || enabled === null} onClick={() => void action('login_start_set', { enabled: !enabled })}>{!login ? text('不可用', 'Unavailable') : enabled === null ? text('读取中…', 'Loading…') : enabled ? text('已开启', 'On') : text('已关闭', 'Off')}</button>
    </div>}
    {(browser || showUnavailable) && <div className="settings-row"><div className="settings-copy"><strong>{text('在浏览器中打开', 'Open in browser')}</strong><span>{text('创建一次性本机入口；浏览器会话需要重新进入', 'Create a one-time local entry; the browser session requires re-entry')}</span>{!browser && <span>{text('当前已在浏览器 Console 中；创建桌面本机入口需要支持此功能的桌面应用。', 'This is already a browser Console. Creating a local Desktop entry requires a Desktop app that supports it.')}</span>}</div><button className="btn" type="button" disabled={!browser || busy} onClick={() => void action('open_in_browser')}>{text('打开', 'Open')}</button></div>}
    {(restart || showUnavailable) && <div className="settings-row"><div className="settings-copy"><strong>{text('重新启动后台服务', 'Restart background service')}</strong><span>{text('桌面窗口可以保留；现有调用可能暂时中断', 'Keep the Desktop window open; current calls may be interrupted')}</span>{!restart && <span>{text('当前 Console 没有桌面后台服务控制；可查看说明，在服务所在设备执行重启。', 'This Console has no Desktop service controls. Review the details and restart on the service device.')}</span>}</div><button className="btn" type="button" disabled={busy} onClick={() => setConfirmation('restart_service')}>{restart ? text('重启服务…', 'Restart service…') : text('查看重启说明', 'View restart details')}</button></div>}
    {(remove || showUnavailable) && <div className="settings-row"><div className="settings-copy"><strong>{text('移除后台服务', 'Remove background service')}</strong><span>{text('停止服务并移除当前用户的 CLI，保留已保存的数据', 'Stop the service and remove this account’s CLI. Saved data is kept.')}</span>{!remove && <span>{text('移除需要支持此功能的 Linux 桌面应用和本机运行时审核；当前 Console 可查看说明。', 'Removal requires a supported Linux Desktop app and a local runtime review. This Console can show the details.')}</span>}</div><button className="btn" type="button" disabled={busy} onClick={() => void previewRemoval()}>{remove ? text('移除服务…', 'Remove service…') : text('查看移除说明', 'View removal details')}</button></div>}
    <Dialog open={confirmation !== null} title={confirmTitle} closeLabel={text('取消', 'Cancel')} closeDisabled={busy} onClose={closeConfirmation}
      footer={<>
        <button className="btn" type="button" disabled={busy} onClick={closeConfirmation}>{text('取消', 'Cancel')}</button>
        <button className={removing ? 'btn btn-danger' : 'btn btn-primary'} type="button" disabled={busy || (removing ? !remove || !removalReview : !restart)}
          onClick={() => {
            if (removing && removalReview) void action('remove_runtime', { confirmation: removalReview.confirmation });
            else if (confirmation === 'restart_service') void action(confirmation);
          }}>{confirmLabel}</button>
      </>}>
      <p>{removing
        ? text('进行中的调用会停止。重新安装服务后可继续使用已保存的路由和历史记录。', 'Current requests will stop. Your saved routes and history will be available after reinstalling the service.')
        : text('现有调用可能暂时中断。请先等待当前调用和 Worker 任务完成，再确认重启。', 'Current calls may be interrupted. Wait for current calls and Worker tasks to finish before restarting.')}</p>
      {(removing ? !remove : !restart) && <p>{removing
        ? text('当前 Console 无法读取本机移除预览或移除运行时。请在支持此功能的 Linux 桌面应用中审核实际影响。', 'This Console cannot read a local removal preview or remove the runtime. Review the actual impact in a supported Linux Desktop app.')
        : text('当前 Console 不提供桌面服务重启。请在服务所在设备使用其服务管理工具。', 'This Console does not provide Desktop service restart. Use the service manager on the service device.')}</p>}
      {removing && !!removalReview?.agents.length && <p>{text('停服务前将恢复以下 Agent 的受管设置。', 'HiRoute will restore managed settings for these agents before stopping the service.')}{' '}
        {removalReview.agents.map(id => agentDisplayName(id, language)).join(' · ')}</p>}
    </Dialog>
    {error && <div className="settings-inline-error" role="status">{error === 'RUNTIME_AGENT_RESTORE_REQUIRED'
      ? text('请在 Agent 中检查并恢复由 HiRoute 管理的设置，然后重试。', 'Review and restore HiRoute-managed settings in Agents, then try again.')
      : error === 'RUNTIME_REMOVE_PREVIEW_CHANGED'
        ? text('Agent 设置在预览后已变化。请重新打开移除确认。', 'Agent settings changed after the review. Open the removal confirmation again.')
      : error === 'RUNTIME_REMOVE_RECOVERY_PENDING'
        ? text('有操作需要恢复。请完成恢复后再移除服务。', 'An operation needs recovery. Complete recovery before removing the service.')
      : error === 'RUNTIME_REMOVE_BLOCKED'
        ? text('无法验证运行时或完成移除。请检查当前用户的服务状态后重试。', 'Could not verify or remove the runtime. Check the current user’s service and try again.')
        : error}</div>}
  </div></section>;
}
