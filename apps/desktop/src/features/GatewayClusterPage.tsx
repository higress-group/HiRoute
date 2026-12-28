import { ProductPage, UiIcon, type Language } from '../ui';
import {
  clusterState, configurationState, rejectionLabel, validVersion,
  type ClusterVersion, type ClusterView, type GatewayObservation,
} from './gateway-cluster';
import './gateway-cluster.css';

function versionLabel(version: ClusterVersion | null, unknown: string) {
  if (!version || !validVersion(version)) return unknown;
  return <bdi className="mono">{version.controlEpoch} / {version.revision}</bdi>;
}

function InstanceRow({ instance, language }: { instance: GatewayObservation; language: Language }) {
  const zh = language === 'zh';
  const unknown = zh ? '未知' : 'Unknown';
  const state = configurationState(instance);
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
    {instance.pod && <div className="muted">Pod · <bdi>{instance.pod}</bdi></div>}
    <dl>
      <div>
        <dt>{zh ? '目标版本' : 'Target version'}</dt>
        <dd>{versionLabel(instance.target, unknown)}</dd>
      </div>
      <div>
        <dt>{zh ? '已确认版本' : 'Confirmed version'}</dt>
        <dd>{instance.confirmed ? versionLabel(instance.confirmed, unknown) : (zh ? '尚未确认' : 'Unconfirmed')}</dd>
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
      {zh ? '拒绝版本' : 'Rejected version'} {versionLabel(instance.rejected, unknown)} · {rejectionLabel(instance.rejectionReason, language)}
    </p>}
  </li>;
}

export function GatewayClusterPage({ title, language, view, onRefresh }: {
  title: string;
  language: Language;
  view: ClusterView;
  onRefresh?: () => void;
}) {
  const zh = language === 'zh';
  const state = clusterState(view);
  const message = {
    disconnected: zh ? '尚未接入网关实例数据' : 'Gateway instance data is not connected yet',
    loading: zh ? '正在读取网关实例…' : 'Loading gateway instances…',
    failed: zh ? '无法读取网关实例' : 'Could not load gateway instances',
    unknown: zh ? '无法确认网关实例状态' : 'Gateway instance status is unknown',
    observed: zh ? '已观测实例' : 'Observed instances',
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
          <p className="muted">{zh
            ? '版本按「控制纪元 / 修订号」显示。最近联系时间仅反映同步活动，超时的实例仍会保留在列表中。'
            : 'Versions show control epoch / revision. Last contact does not indicate readiness. Instances with stale contact remain listed.'}</p>
          <ul>{view.instances.map(instance => <InstanceRow key={instance.instance} instance={instance} language={language} />)}</ul>
        </section>
      : <div className="surface v3-ready" role={view.state === 'failed' ? 'alert' : 'status'}>
          <UiIcon name={view.state === 'failed' ? 'warning' : 'info'} />
          <div>
            <strong>{message}</strong>
            {view.state === 'disconnected' && <p>{zh
              ? '接入后可查看各实例的配置同步状态和最近联系时间。'
              : 'Once connected, this page will show configuration sync and last contact for each instance.'}</p>}
          </div>
        </div>}
  </ProductPage>;
}
