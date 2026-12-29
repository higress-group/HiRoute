import { useEffect, useState } from 'react';
import { safeDiagnosticCode } from '../error-code';
import { invoke } from '../host/index.ts';
import { Disclosure, ProductPage, UiIcon, type Language } from '../ui';
import {
  clusterState, configurationState, readClusterView, rejectionLabel, validVersion,
  type ClusterVersion, type ClusterView, type GatewayInstancesReply, type GatewayObservation,
} from './gateway-cluster';
import './gateway-cluster.css';

function versionLabel(version: ClusterVersion | null, unknown: string, sharedEpoch?: string) {
  if (!version || !validVersion(version)) return unknown;
  return <bdi className="mono">{!sharedEpoch && `${version.controlEpoch} / `}{version.revision}</bdi>;
}

function InstanceRow({ instance, language }: { instance: GatewayObservation; language: Language }) {
  const zh = language === 'zh';
  const unknown = zh ? '未知' : 'Unknown';
  const state = configurationState(instance);
  const epoch = instance.target?.controlEpoch;
  const sharedEpoch = [instance.confirmed, instance.rejected].every(v => !v || v.controlEpoch === epoch)
    ? epoch : undefined;
  const [label, tone] = {
    consistent: [zh ? '配置一致' : 'In sync', 'good'],
    rejected: [zh ? '已拒绝' : 'Rejected', 'bad'],
    pending: [zh ? '待确认' : 'Pending confirmation', 'info'],
    behind: [zh ? '落后' : 'Behind', 'warn'],
    unknown: [unknown, ''],
  }[state];
  const last = instance.lastContactMs == null ? null : new Date(instance.lastContactMs);

  return <li>
    <header>
      <h3><bdi>{instance.instance || unknown}</bdi></h3>
      <span className={`badge ${tone}`}>{label}</span>
    </header>
    {instance.pod && !instance.instance.endsWith(`/${instance.pod}`) && <div className="muted">Pod · <bdi>{instance.pod}</bdi></div>}
    {sharedEpoch && <div className="muted">{zh ? '控制纪元' : 'Control epoch'} · <bdi className="mono">{sharedEpoch}</bdi></div>}
    <dl>
      <div>
        <dt>{zh ? '目标版本' : 'Target version'}</dt>
        <dd>{versionLabel(instance.target, unknown, sharedEpoch)}</dd>
      </div>
      <div>
        <dt>{zh ? '已确认版本' : 'Confirmed version'}</dt>
        <dd>{instance.confirmed ? versionLabel(instance.confirmed, unknown, sharedEpoch) : (zh ? '尚未确认' : 'Unconfirmed')}</dd>
      </div>
      <div>
        <dt>{zh ? '最近联系' : 'Last contact'}</dt>
        <dd>{last && last.getTime() > 0
          ? <time dateTime={last.toISOString()}>{last.toLocaleString(zh ? 'zh-CN' : 'en-US')}</time>
          : unknown}
          {instance.contact === 'stale' && <span className="badge warn">{zh ? '联系超时' : 'Stale contact'}</span>}
        </dd>
      </div>
    </dl>
    {instance.rejected && <p className="gateway-rejection">
      {zh ? '拒绝版本' : 'Rejected version'} {versionLabel(instance.rejected, unknown, sharedEpoch)} · {rejectionLabel(instance.rejectionReason, language)}
    </p>}
  </li>;
}

export function GatewayCluster({ title, language }: { title: string; language: Language }) {
  const [view, setView] = useState<ClusterView>({ state: 'loading' });
  const [refresh, setRefresh] = useState(0);
  useEffect(() => {
    let current = true;
    void invoke<GatewayInstancesReply>('workspace_gateway_instances_read')
      .then(readClusterView)
      .then(next => { if (current) setView(next); })
      .catch(error => {
        if (!current) return;
        const unsupported = safeDiagnosticCode(error, '') === 'COMMAND_UNKNOWN';
        setView({ state: unsupported ? 'disconnected' : 'failed' });
      });
    return () => { current = false; };
  }, [refresh]);
  return <GatewayClusterPage title={title} language={language} view={view} onRefresh={() => {
    setView({ state: 'loading' });
    setRefresh(count => count + 1);
  }} />;
}

export function GatewayClusterPage({ title, language, view, onRefresh }: {
  title: string;
  language: Language;
  view: ClusterView;
  onRefresh?: () => void;
}) {
  const zh = language === 'zh';
  const state = clusterState(view);
  const [historyOpen, setHistoryOpen] = useState(false);
  const rows = view.state === 'ready' ? view.instances : [];
  const recent = rows.filter(row => row.contact === 'recent');
  const history = rows.filter(row => row.contact === 'stale');
  const renderRow = (instance: GatewayObservation) =>
    <InstanceRow key={instance.instance} instance={instance} language={language} />;
  const message = {
    disconnected: zh ? '尚未接入网关实例数据' : 'Gateway instance data is not connected yet',
    loading: zh ? '正在读取网关实例…' : 'Loading gateway instances…',
    failed: zh ? '无法读取网关实例' : 'Could not load gateway instances',
    unknown: zh ? '无法确认网关实例状态' : 'Gateway instance status is unknown',
    observed: zh ? `活跃实例（${recent.length}）` : `Active instances (${recent.length})`,
    empty: zh ? '尚未观测到网关实例' : 'No gateway instances observed yet',
  }[state];
  const refresh = onRefresh && view.state !== 'disconnected' && <button type="button" className="btn btn-quiet"
    disabled={view.state === 'loading'} onClick={onRefresh}>
    <UiIcon name="refresh" />{zh ? '刷新' : 'Refresh'}
  </button>;

  return <ProductPage title={title} className="gateway-cluster" actions={refresh}>
    {view.state === 'ready' && view.instances.length > 0
      ? <section className="surface" aria-labelledby="gateway-instances">
          <header className="surface-header">
            <h2 className="surface-title" id="gateway-instances">{message}</h2>
          </header>
          {recent.length > 0
            ? <p className="muted">{zh
              ? '显示最近 60 秒内成功同步的实例。请在 Kubernetes 中确认 Pod 是否就绪。'
              : 'These instances synced in the last 60 seconds. Check Pod readiness in Kubernetes.'}</p>
            : <p role="status">{zh
              ? '最近 60 秒内没有实例成功同步。请检查网关连接，或展开历史记录查看上次联系时间。'
              : 'No instances synced in the last 60 seconds. Check connectivity or expand history to see the last contact.'}</p>}
          {view.truncated && <p role="status" className="muted">{zh
            ? '仅显示最近联系的 100 个实例。' : 'Showing the 100 most recently contacted instances.'}</p>}
          {recent.length > 0 && <ul>{recent.map(renderRow)}</ul>}
          {history.length > 0 && <Disclosure className="gateway-history" language={language}
            open={historyOpen} onOpenChange={setHistoryOpen}
            label={zh ? `历史记录（${history.length}）· 联系超时` : `History (${history.length}) · Stale contact`}>
            {historyOpen && <ul>{history.map(renderRow)}</ul>}
          </Disclosure>}
        </section>
      : <div className="surface v3-ready" role={view.state === 'failed' ? 'alert' : 'status'}>
          <UiIcon name={view.state === 'failed' ? 'warning' : 'info'} />
          <div>
            <strong>{message}</strong>
            {view.state === 'disconnected' && <p>{zh
              ? '当前管理服务不支持查询网关实例，请检查服务版本。'
              : 'Check the management service version. It does not support gateway instance queries.'}</p>}
          </div>
        </div>}
  </ProductPage>;
}
