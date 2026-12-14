import { hostCapabilities, invoke } from '../host/index.ts';
import { useEffect, useId, useLayoutEffect, useRef, useState } from 'react';
import './settings.css';
import { ObservationStorageSettings } from '../features/ObservationStorageSettings';
import { DiagnosticsSettings } from '../features/diagnostics/DiagnosticsSettings';
import { UpdatesSettings } from '../features/UpdatesSettings';
import { ShellHostSettings } from '../features/ShellHostSettings';
import { safeDiagnosticCode } from '../error-code';
import { Disclosure, ProductPage, TabList } from '../ui';
import type { Language, LanguagePreference, ThemePreference } from '../ui/preferences';
import { listenerApplyRequest, listenerScopeFromAddress, type GatewayListenerScope } from './gateway-listener-scope';

type SettingsPageProps = {
  active: boolean; language: Language; languagePreference: LanguagePreference; theme: ThemePreference;
  serviceLabel: string; serviceReady: boolean; daemonRole?: string | null;
  onServiceChanged: () => Promise<void>;
  onUpdateAvailabilityChange?: (available: boolean) => void;
  openUpdatesRequest?: number;
  onLanguageChange: (language: LanguagePreference) => void;
  onThemeChange: (theme: ThemePreference) => void;
  onOpenSessions: (scope?: 'content_only' | 'facts_and_content') => void;
};

type WorkerSettings = {
  schema: 'hiroute.worker-settings/v1';
  max_concurrent: number;
};

type CliEntryView = {
  state: 'missing' | 'valid' | 'broken' | 'conflict';
  entry_path: string;
  app_cli_path?: string;
  path_contains_entry_directory: boolean;
  resolved_command?: string;
  command_resolves_to_app_cli: boolean;
  daemon_available: boolean;
};

type GatewayListenerView = {
  config: {
    schema_version: 'hiroute.gateway-listener/v1';
    desired: { address: string; port_mode: 'automatic' | 'fixed'; port?: number };
    applied?: { address: string; port: number; applied_at_unix: number };
    operation?: { state: 'submitted' | 'restarting' | 'succeeded' | 'failed'; error_code?: string };
  };
  connect_address?: string;
  suggested_agent_base_url?: string;
  existing_agent_count?: number;
  ready: boolean;
};

function validWorkerSettings(value: WorkerSettings): boolean {
  return value.schema === 'hiroute.worker-settings/v1'
    && Number.isInteger(value.max_concurrent)
    && value.max_concurrent >= 1
    && value.max_concurrent <= 1000;
}

/** occami-settings.js DOM, backed by real persisted preferences and service state. */
export function SettingsPage(props: SettingsPageProps) {
  const text = (zh: string, en: string) => props.language === 'zh' ? zh : en;
  const [section, setSection] = useState<'general' | 'runtime' | 'records'>('general');
  const sectionId = useId();
  const updatesHeading = useRef<HTMLHeadingElement>(null);
  const handledUpdatesRequest = useRef(0);
  const { active, openUpdatesRequest } = props;
  const capabilities = hostCapabilities();
  const cliEnabled = capabilities.cli_entry;
  const management = props.daemonRole === 'management';
  const localServiceSettings = !management && props.daemonRole !== null;
  const showUpdates = capabilities.updates || management;
  const cliPathHelp = text('zsh：将 export PATH="$HOME/.local/bin:$PATH" 加入 ~/.zprofile 后重新打开终端；HiRoute 不会代写。', 'zsh: add export PATH="$HOME/.local/bin:$PATH" to ~/.zprofile, then reopen Terminal. HiRoute does not edit it.');
  const [workerLimit, setWorkerLimit] = useState<number | null>(null);
  const [workerDraft, setWorkerDraft] = useState('');
  const [workerBusy, setWorkerBusy] = useState(false);
  const [workerError, setWorkerError] = useState('');
  const [cliEntry, setCliEntry] = useState<CliEntryView | null>(null);
  const [cliBusy, setCliBusy] = useState(false);
  const [cliError, setCliError] = useState('');
  const [loadedListener, setListener] = useState<GatewayListenerView | null>(null);
  const listener = localServiceSettings ? loadedListener : null;
  const [listenerScope, setListenerScope] = useState<GatewayListenerScope | null>(null);
  const [listenerBusy, setListenerBusy] = useState(false);
  const [listenerError, setListenerError] = useState('');

  useLayoutEffect(() => {
    if (!active || !showUpdates || !openUpdatesRequest || handledUpdatesRequest.current === openUpdatesRequest) return;
    if (section !== 'general') {
      setSection('general');
      return;
    }
    const heading = updatesHeading.current;
    if (!heading) return;
    handledUpdatesRequest.current = openUpdatesRequest;
    heading.scrollIntoView({ block: 'start', behavior: 'instant' });
    heading.focus({ preventScroll: true });
  }, [active, openUpdatesRequest, section, showUpdates]);

  useEffect(() => {
    if (!props.active || !localServiceSettings) return;
    let current = true;
    setWorkerBusy(true);
    setWorkerError('');
    void invoke<WorkerSettings>('worker_settings_get').then(value => {
      if (!current) return;
      if (!validWorkerSettings(value)) throw new Error('RESPONSE_DATA_INVALID');
      setWorkerLimit(value.max_concurrent);
      setWorkerDraft(String(value.max_concurrent));
    }).catch(error => {
      if (current) setWorkerError(safeDiagnosticCode(error, 'WORKER_SETTINGS_UNAVAILABLE'));
    }).finally(() => {
      if (current) setWorkerBusy(false);
    });
    return () => { current = false; };
  }, [props.active, localServiceSettings]);

  useEffect(() => {
    if (!props.active) return;
    let current = true;
    setCliError('');
    setListenerError('');
    if (cliEnabled) {
      setCliBusy(true);
      void invoke<CliEntryView>('cli_entry_status').then(value => {
      if (current) setCliEntry(value);
    }).catch(error => {
      if (current) { setCliEntry(null); setCliError(safeDiagnosticCode(error, 'CLI_ENTRY_UNAVAILABLE')); }
    }).finally(() => { if (current) setCliBusy(false); });
    }
    if (localServiceSettings) void invoke<GatewayListenerView>('gateway_listener_status').then(value => {
      if (!current) return;
      setListener(value);
      setListenerScope(listenerScopeFromAddress(value.config.desired.address));
    }).catch(error => {
      if (current) setListenerError(safeDiagnosticCode(error, 'GATEWAY_LISTENER_CONFIG_UNAVAILABLE'));
    });
    return () => { current = false; };
  }, [props.active, cliEnabled, localServiceSettings]);

  const updateCliEntry = async (command: 'cli_entry_install' | 'cli_entry_remove') => {
    if (!cliEnabled || cliBusy) return;
    setCliBusy(true);
    setCliError('');
    try {
      setCliEntry(await invoke<CliEntryView>(command));
    } catch (error) {
      setCliError(safeDiagnosticCode(error, 'CLI_ENTRY_UNAVAILABLE'));
    } finally {
      setCliBusy(false);
    }
  };

  const retryCliRead = async () => {
    if (!cliEnabled || cliBusy) return;
    setCliBusy(true); setCliError('');
    try { setCliEntry(await invoke<CliEntryView>('cli_entry_status')); }
    catch (error) { setCliEntry(null); setCliError(safeDiagnosticCode(error, 'CLI_ENTRY_UNAVAILABLE')); }
    finally { setCliBusy(false); }
  };

  const saveListener = async () => {
    if (!localServiceSettings || !listener || !listenerScope || listenerBusy) return;
    setListenerBusy(true);
    setListenerError('');
    try {
      await invoke('gateway_listener_apply', { input: listenerApplyRequest(listenerScope) });
    } catch (error) {
      setListenerError(safeDiagnosticCode(error, 'GATEWAY_LISTENER_CONFIG_UNAVAILABLE'));
      setListenerBusy(false);
    }
  };

  const recoverListener = async () => {
    if (!localServiceSettings || listenerBusy) return;
    setListenerBusy(true);
    setListenerError('');
    try {
      await invoke('gateway_listener_recover');
    } catch (error) {
      setListenerError(safeDiagnosticCode(error, 'GATEWAY_LISTENER_CONFIG_UNAVAILABLE'));
      setListenerBusy(false);
    }
  };

  const saveWorkerLimit = async () => {
    if (!localServiceSettings || workerBusy) return;
    const maxConcurrent = Number(workerDraft);
    if (!Number.isInteger(maxConcurrent) || maxConcurrent < 1 || maxConcurrent > 1000) {
      setWorkerError('INVALID_WORKER_CONCURRENCY');
      return;
    }
    setWorkerBusy(true);
    setWorkerError('');
    try {
      const value = await invoke<WorkerSettings>('worker_settings_set', {
        input: { schema: 'hiroute.worker-settings/v1', max_concurrent: maxConcurrent },
      });
      if (!validWorkerSettings(value)) throw new Error('RESPONSE_DATA_INVALID');
      setWorkerLimit(value.max_concurrent);
      setWorkerDraft(String(value.max_concurrent));
    } catch (error) {
      setWorkerError(safeDiagnosticCode(error, 'WORKER_SETTINGS_UNAVAILABLE'));
    } finally {
      setWorkerBusy(false);
    }
  };

  const listenerErrorMessage = (code: string) => {
    if (code === 'REMOTE_LISTENER_CONFIRMATION_REQUIRED') return text('对外开放未获确认，设置没有改变。请重试；若仍出现，请反馈此错误。', 'Network access was not confirmed, so nothing changed. Retry and report this error if it persists.');
    if (code === 'GATEWAY_LISTENER_CONFIG_INVALID') return text('监听器配置无效。可恢复上次已应用的设置后重试。', 'The listener configuration is invalid. Recover the last applied setting and retry.');
    return text(`监听器设置不可用（${code}）`, `Listener settings unavailable (${code})`);
  };

  const groups = [
    { id: 'general', label: text('通用', 'General') },
    { id: 'runtime', label: text('服务与接入', 'Service & access') },
    { id: 'records', label: text('记录与诊断', 'Records & diagnostics') },
  ] as const;
  const tabs = <TabList<'general' | 'runtime' | 'records'> className="settings-tabs" label={text('设置分组', 'Settings areas')} value={section} onChange={setSection} activation="automatic"
    items={groups.map(group => ({ value: group.id, label: group.label, id: `${sectionId}-tab-${group.id}`, controls: `${sectionId}-panel-${group.id}` }))} />;

  return <ProductPage title={text('设置', 'Settings')} subtitle={text('偏好与本机服务', 'Preferences and local service')} className="settings-page" tabs={tabs}>
    <div className="settings-wrap">
      <div role="tabpanel" data-settings-panel="general" id={`${sectionId}-panel-general`} aria-labelledby={`${sectionId}-tab-general`} hidden={section !== 'general'} tabIndex={0}>
        {(capabilities.host === 'shell-console' || (management && capabilities.host === 'console')) && <ShellHostSettings active={props.active} language={props.language} />}
        <section className="settings-group"><h2>{text('偏好', 'Preferences')}</h2><div className="settings-list">
          <div className="settings-row"><div className="settings-copy"><strong>{text('语言', 'Language')}</strong><span>{text('界面与状态文案', 'Interface and status text')}</span></div>
            <div className="segmented">{(['system', 'zh', 'en'] as const).map(language => <button type="button" key={language} className={`segment ${props.languagePreference === language ? 'active' : ''}`} aria-pressed={props.languagePreference === language} onClick={() => props.onLanguageChange(language)}>{language === 'system' ? text('跟随系统', 'System') : language === 'zh' ? '中文' : 'English'}</button>)}</div>
          </div>
          <div className="settings-row"><div className="settings-copy"><strong>{text('外观', 'Appearance')}</strong><span>{text('默认跟随系统，可随时切换', 'Follows the system by default')}</span></div>
            <div className="segmented">{(['system', 'light', 'dark'] as const).map(theme => <button type="button" key={theme} className={`segment ${props.theme === theme ? 'active' : ''}`} aria-pressed={props.theme === theme} onClick={() => props.onThemeChange(theme)}>{theme === 'system' ? text('跟随系统', 'System') : theme === 'light' ? text('浅色', 'Light') : text('深色', 'Dark')}</button>)}</div>
          </div>
        </div></section>
        {showUpdates && <UpdatesSettings active={active} language={props.language} headingRef={updatesHeading}
          onServiceChanged={props.onServiceChanged} onUpdateAvailabilityChange={props.onUpdateAvailabilityChange} />}
      </div>
      <div role="tabpanel" data-settings-panel="runtime" id={`${sectionId}-panel-runtime`} aria-labelledby={`${sectionId}-tab-runtime`} hidden={section !== 'runtime'} tabIndex={0}>
        <section className="settings-group"><h2>{text('任务执行', 'Task execution')}</h2><div className="settings-list"><div className="settings-row">
          <div className="settings-copy"><strong>{text('并发任务上限', 'Concurrent task limit')}</strong><span>{management
            ? text('管理服务没有本机 Worker 运行时。请在执行任务的工作站上设置并发数。', 'The management service has no local Worker runtime. Set concurrency on the workstation that runs the tasks.')
            : workerLimit === null ? text('允许 1–1000 个任务', 'Allows 1–1000 tasks') : text(`当前生效：${workerLimit}`, `Effective now: ${workerLimit}`)}</span></div>
          <div className="worker-settings-control">
            <input className="input worker-settings-input" type="number" min={1} max={1000} step={1} inputMode="numeric" aria-label={text('并发任务上限', 'Concurrent task limit')} value={workerDraft} disabled={(!localServiceSettings && !management) || workerBusy} onChange={event => setWorkerDraft(event.target.value)} />
            <button className="btn" type="button" disabled={!localServiceSettings || workerBusy || workerDraft === '' || workerDraft === String(workerLimit)} onClick={() => void saveWorkerLimit()}>{localServiceSettings && workerBusy ? text('处理中…', 'Working…') : text('保存', 'Save')}</button>
          </div>
        </div>{localServiceSettings && workerError && <div className="settings-inline-error" role="status">{workerError === 'INVALID_WORKER_CONCURRENCY' ? text('请输入 1 到 1000 之间的整数。', 'Enter an integer from 1 to 1000.') : text(`设置暂时不可用（${workerError}）`, `Settings unavailable (${workerError})`)}</div>}</div></section>
        {(cliEnabled || management) && <section className="settings-group"><h2>CLI</h2><div className="settings-list"><div className="settings-row">
          <div className="settings-copy"><strong>{text('终端入口', 'Terminal entry')}</strong><span>{cliEntry === null
            ? !cliEnabled ? text('当前 Console 不提供本机 CLI 入口管理，请在支持终端入口管理的 HiRoute App 中安装。', 'This Console cannot manage a local CLI entry. Use a HiRoute App that supports terminal entry management.') : cliError ? text('暂时无法读取入口状态', 'Entry status is temporarily unavailable') : text('正在检查终端入口…', 'Checking the terminal entry…')
            : ({ missing: text('尚未安装', 'Not installed'), valid: text('已安装', 'Installed'), broken: text('需要修复', 'Repair needed'), conflict: text('与现有入口冲突', 'Conflicts with an existing entry') })[cliEntry.state]}</span>
            {cliEntry && <code className="configuration-path">{cliEntry.entry_path}</code>}
            {cliEntry?.state === 'valid' && !cliEntry.path_contains_entry_directory && <span>{cliPathHelp}</span>}
            {cliEntry?.path_contains_entry_directory && !cliEntry.command_resolves_to_app_cli && <span>{text(`当前被更早的命令遮蔽：${cliEntry.resolved_command ?? 'unknown'}`, `An earlier command shadows this entry: ${cliEntry.resolved_command ?? 'unknown'}`)}</span>}
            {cliEntry && !cliEntry.daemon_available && <span>{text('CLI 入口与服务可用性相互独立；当前本机服务尚未就绪。', 'The CLI entry and daemon availability are independent; the local service is not ready.')}</span>}
          </div>
          {cliEnabled && <div className="worker-settings-control">
            {!cliEntry && <button className="btn" type="button" disabled={cliBusy || !cliError} onClick={() => void retryCliRead()}>{cliBusy || !cliError ? text('正在检查…', 'Checking…') : text('重试', 'Retry')}</button>}
            {cliEntry && cliEntry.state !== 'valid' && <button className="btn" type="button" disabled={cliBusy || cliEntry.state === 'conflict'} onClick={() => void updateCliEntry('cli_entry_install')}>{cliEntry.state === 'broken' ? text('修复', 'Repair') : text('安装', 'Install')}</button>}
            {cliEntry?.state === 'valid' && <button className="btn" type="button" disabled={cliBusy} onClick={() => void updateCliEntry('cli_entry_remove')}>{text('移除', 'Remove')}</button>}
          </div>}
        </div>{!cliEnabled && <Disclosure className="native-details" label={text('终端入口详情', 'Terminal entry details')} language={props.language}>
          <p>{text('macOS 桌面应用为当前用户提供 hiroute 命令入口。安装后，如果终端找不到命令，请检查 PATH。', 'The macOS Desktop app provides a hiroute command entry for the current user. If the terminal cannot find it after installation, check PATH.')}</p>
          <p>{cliPathHelp}</p>
          <p>{text('终端入口、命令解析和本机服务状态需在实际安装的设备上检查。', 'Check the terminal entry, command resolution, and local service status on the device where the CLI is installed.')}</p>
          <div className="editor-actions"><button className="btn" type="button" disabled>{text('安装', 'Install')}</button></div>
        </Disclosure>}{cliError && <div className="settings-inline-error" role="status">{text(`CLI 入口不可用（${cliError}）`, `CLI entry unavailable (${cliError})`)}</div>}</div></section>}
        {(localServiceSettings || management) && <section className="settings-group"><h2>Gateway</h2><div className="settings-list"><div className="settings-row">
          <div className="settings-copy"><strong>{text('监听范围', 'Listener access')}</strong><span>{listener?.config.applied
            ? text(`已应用 ${listener.config.applied.address}:${listener.config.applied.port} · ${listener.ready ? '可用' : '尚未就绪'}`, `Applied ${listener.config.applied.address}:${listener.config.applied.port} · ${listener.ready ? 'ready' : 'not ready'}`)
            : management ? text('可在此查看监听范围选项及说明；实际配置需在 Gateway 所在设备保存。', 'Review listener access options and details here. Save the actual configuration on the Gateway device.') : text('尚无已应用地址', 'No applied address yet')}</span>{listener?.connect_address && <span>{text(`本机连接：${listener.connect_address}`, `Local connect address: ${listener.connect_address}`)}</span>}</div>
          <div className="gateway-listener-control">
            <div className="segmented" role="group" aria-label={text('监听范围', 'Listener access')}>
              {(['local', 'external'] as const).map(scope => <button type="button" key={scope} className={`segment ${listenerScope === scope ? 'active' : ''}`} aria-pressed={listenerScope === scope} disabled={(!listener && !management) || listenerBusy} onClick={() => { setListenerScope(scope); setListenerError(''); }}>{scope === 'local' ? text('仅本机', 'This device') : text('对外开放', 'Network access')}</button>)}
            </div>
            <button className="btn" type="button" disabled={!listener || listenerBusy} onClick={() => void saveListener()}>{localServiceSettings && listenerBusy ? text('正在重启…', 'Restarting…') : text('保存并重启', 'Save and restart')}</button>
            {(listener?.config.operation?.state === 'failed' || (localServiceSettings && listenerError)) && <button className="btn" type="button" disabled={!localServiceSettings || listenerBusy} onClick={() => void recoverListener()}>{text('恢复上次设置', 'Recover previous setting')}</button>}
          </div>
        </div>{listenerScope === 'external' && (listener || management) && <div className="gateway-risk">{text('对外开放会监听所有 IPv4 网卡；点击“保存并重启”即确认扩大网络访问范围。仍需自行配置防火墙、TLS 和 Agent，现有请求鉴权保持启用。', 'Network access listens on all IPv4 interfaces. Save and restart confirms the wider exposure. Firewall, TLS, and Agent setup remain your responsibility; request authorization stays enabled.')}</div>}{listener?.suggested_agent_base_url && (listener.existing_agent_count ?? 0) > 0 && <div className="gateway-risk">{text(`发现 ${listener.existing_agent_count} 个 Agent。监听范围改变后，如需从其他设备使用，请在 Agent 设置中检查连接地址 ${listener.suggested_agent_base_url}；现有配置不会自动覆盖。`, `${listener.existing_agent_count} Agent(s) detected. To use them from another device after changing listener access, check their connection address ${listener.suggested_agent_base_url} in Agent settings. Existing settings are not overwritten.`)}</div>}{listener?.config.operation?.state === 'failed' && <div className="settings-inline-error" role="status">{text(`上次应用失败（${listener.config.operation.error_code ?? 'UNKNOWN'}），已应用地址保持不变。`, `The last apply failed (${listener.config.operation.error_code ?? 'UNKNOWN'}); the applied address is unchanged.`)}</div>}{localServiceSettings && listenerError && <div className="settings-inline-error" role="status">{listenerErrorMessage(listenerError)}</div>}
        {management && <Disclosure className="native-details" label={text('恢复 Gateway 监听设置', 'Recover Gateway listener settings')} language={props.language}>
          <p>{text('在 Gateway 所在设备恢复时，会重新应用上次生效的 IPv4 地址和端口。若没有记录，则使用默认监听设置。恢复会重启 Gateway。', 'Recovery on the Gateway device reapplies the last effective IPv4 address and port. If no address is recorded, it uses the default listener settings. Recovery restarts the Gateway.')}</p>
          <div className="editor-actions"><button className="btn" type="button" disabled>{text('恢复上次设置', 'Recover previous setting')}</button></div>
        </Disclosure>}</div></section>}
        <section className="settings-group"><h2>{text('服务', 'Service')}</h2><div className="settings-list"><div className="settings-row">
          <div className="settings-copy"><strong>{management ? text('管理服务', 'Management service') : text('本机服务', 'Local service')}</strong><span>{management ? text('管理模型连接与路由配置', 'Manages model connections and routing configuration') : text('模型与 Agent 路由使用本机服务', 'Model and agent routing use the local service')}</span></div>
          <span className={`badge ${props.serviceReady ? 'good' : 'warn'}`}>{props.serviceLabel}</span>
        </div></div></section>
      </div>
      <div role="tabpanel" data-settings-panel="records" id={`${sectionId}-panel-records`} aria-labelledby={`${sectionId}-tab-records`} hidden={section !== 'records'} tabIndex={0}>
        <section className="settings-group"><h2>{text('本地记录', 'Local records')}</h2><div className="settings-list"><div className="settings-row">
          <div className="settings-copy"><strong>{text('会话内容', 'Session content')}</strong><span>{text('在会话详情中，可以清理该会话的正文或记录。', 'Clear content or records from each session’s detail view.')}</span></div>
          <button className="btn" type="button" onClick={() => props.onOpenSessions()}>{text('查看会话', 'View sessions')}</button>
        </div><ObservationStorageSettings active={props.active && localServiceSettings} language={props.language}
          unavailableReason={management ? text('企业记录由管理服务的 PostgreSQL 保留策略管理。此处的容量上限仅适用于本地记录存储。', 'Enterprise records follow the management service’s PostgreSQL retention policy. This capacity limit applies to local record storage.') : undefined} /></div></section>
        <DiagnosticsSettings active={props.active} language={props.language} />
      </div>

    </div>
  </ProductPage>;
}
