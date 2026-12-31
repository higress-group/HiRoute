import { useEffect, useState } from 'react';
import { safeDiagnosticCode } from '../error-code';
import { invoke } from '../host/index.ts';
import { Disclosure, ProductPage, UiIcon, type Language } from '../ui';
import {
  clusterErrorMessage, clusterState, clusterSummary, configurationState, readClusterView,
  nodeIdentity, rejectionLabel, validVersion,
  type ClusterOverviewReply, type ClusterVersion, type ClusterView, type ClusterWorkspace,
  type GatewayInstancesReply, type GatewayObservation,
} from './gateway-cluster';
import './gateway-cluster.css';

function versionLabel(version: ClusterVersion | null, unknown: string, sharedEpoch?: string) {
  if (!version || !validVersion(version)) return unknown;
  return <bdi className="mono">{!sharedEpoch && `${version.controlEpoch} / `}{version.revision}</bdi>;
}

export function InstanceRow({ instance, language }: { instance: GatewayObservation; language: Language }) {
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
  const id = nodeIdentity(instance);
  const last = instance.lastContactMs == null ? null : new Date(instance.lastContactMs);

  return <li>
    <header>
      <h3><bdi>{instance.instance || unknown}</bdi></h3>
      <span className={`badge ${tone}`}>{label}</span>
    </header>
    {id && id !== instance.instance && !instance.instance.endsWith(`/${id}`) && <div className="muted">{zh ? '节点' : 'Node'} · <bdi>{id}</bdi></div>}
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
              ? '显示最近 60 秒内成功同步的节点。请在运行环境中另行确认就绪状态。'
              : 'These nodes synced in the last 60 seconds. Check readiness separately in their runtime environment.'}</p>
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

function WorkspaceCard({
  workspace,
  language,
  mutable,
  onEnter,
  onManageAccess,
  onArchive,
}: {
  workspace: ClusterWorkspace;
  language: Language;
  mutable: boolean;
  onEnter: (workspaceId: string) => void;
  onManageAccess: (workspace: ClusterWorkspace) => void;
  onArchive: (workspace: ClusterWorkspace) => void;
}) {
  const zh = language === 'zh';
  const [expanded, setExpanded] = useState(false);
  const [historyOpen, setHistoryOpen] = useState(false);
  const recent = workspace.instances.filter(row => row.contact === 'recent');
  const history = workspace.instances.filter(row => row.contact === 'stale');
  const archived = workspace.status === 'archived';

  return (
    <section className={`surface cluster-workspace-card${archived ? ' is-archived' : ''}`}>
      <header className="cluster-workspace-head">
        <div className="cluster-workspace-title">
          <div className="cluster-workspace-name-row">
            <h2><bdi>{workspace.displayName}</bdi></h2>
            <Disclosure className="cluster-id-details" language={language} label={zh ? '内部标识' : 'Internal ID'}><code className="mono cluster-workspace-id">{workspace.workspaceId}</code></Disclosure>
            {workspace.isDefault && <span className="badge info">{zh ? '默认' : 'Default'}</span>}
            <span className={`badge ${archived ? '' : 'good'}`}>
              {archived ? (zh ? '已归档 · 只读' : 'Archived · Read-only') : (zh ? '活跃' : 'Active')}
            </span>
          </div>
          <div className="cluster-workspace-sub muted">
            <span>{recent.length > 0
              ? (zh ? `${recent.length} 个节点近期联系` : `${recent.length} recently seen`)
              : (zh ? '暂无近期联系' : 'No recent contact')}</span>
            {workspace.target && <>
              <span>·</span>
              <span>{zh ? '目标版本' : 'Target'} <code className="mono">{workspace.target.revision}</code></span>
            </>}
            <span>·</span>
            <span>{zh ? `${workspace.nodes.filter(node => !node.revoked).length} 个已注册节点` : `${workspace.nodes.filter(node => !node.revoked).length} registered nodes`}</span>
            {workspace.testGatewayOriginConfigured && <>
              <span>·</span>
              <span>{zh ? '可测试网关' : 'Test gateway configured'}</span>
            </>}
          </div>
        </div>
        <div className="cluster-workspace-actions">
          <button type="button" className="btn btn-primary" onClick={() => onEnter(workspace.workspaceId)}>
            {archived ? (zh ? '查看历史' : 'Inspect') : (zh ? '进入管理' : 'Manage')}
            <UiIcon name="chevronRight" />
          </button>
          {!archived && (
            <button type="button" className="btn btn-quiet" onClick={() => onManageAccess(workspace)}>
              {zh ? '接入管理' : 'Access management'}
            </button>
          )}
          {!archived && !workspace.isDefault && mutable && (
            <button type="button" className="btn btn-quiet" onClick={() => onArchive(workspace)}>
              {zh ? '归档' : 'Archive'}
            </button>
          )}
        </div>
      </header>
      {workspace.instances.length > 0 && (
        <Disclosure
          className="gateway-history"
          language={language}
          open={expanded}
          onOpenChange={setExpanded}
          label={zh
            ? `同步记录（近期 ${recent.length} / 历史 ${history.length}）`
            : `Synced instances (${recent.length} recent / ${history.length} stale)`}
        >
          {expanded && <>
            {recent.length > 0
              ? <ul>{recent.map(row => <InstanceRow key={row.instance} instance={row} language={language} />)}</ul>
              : <p className="muted cluster-empty-inline">{zh ? '最近 60 秒内无在线同步实例。' : 'No instances synced in the last 60 seconds.'}</p>}
            {history.length > 0 && (
              <Disclosure
                className="gateway-history"
                language={language}
                open={historyOpen}
                onOpenChange={setHistoryOpen}
                label={zh ? `历史记录（${history.length}）· 联系超时` : `History (${history.length}) · Stale contact`}
              >
                {historyOpen && <ul>{history.map(row => <InstanceRow key={row.instance} instance={row} language={language} />)}</ul>}
              </Disclosure>
            )}
          </>}
        </Disclosure>
      )}
    </section>
  );
}

export function ClusterOverviewPage({
  language,
  overview,
  loading,
  error,
  mutable,
  onRefresh,
  onOpenCreate,
  onEnterWorkspace,
  onManageAccess,
  onArchiveWorkspace,
}: {
  language: Language;
  overview: ClusterOverviewReply | null;
  loading: boolean;
  error: string;
  mutable: boolean;
  onRefresh: () => void;
  onOpenCreate: () => void;
  onEnterWorkspace: (workspaceId: string) => void;
  onManageAccess: (workspace: ClusterWorkspace) => void;
  onArchiveWorkspace: (workspace: ClusterWorkspace) => void;
}) {
  const zh = language === 'zh';
  const [archivedOpen, setArchivedOpen] = useState(false);
  const workspaces = overview?.workspaces ?? [];
  const active = workspaces.filter(ws => ws.status === 'active');
  const archived = workspaces.filter(ws => ws.status === 'archived');
  const summary = clusterSummary(workspaces);
  const poolMax = overview?.pool?.maxSize ?? overview?.pool?.max_size;
  const poolAvail = overview?.pool?.available;
  const poolSize = overview?.pool?.size;

  const actions = <>
    {mutable && (
      <button type="button" className="btn btn-primary" onClick={onOpenCreate}>
        {zh ? '新建网关' : 'New gateway'}
      </button>
    )}
    <button type="button" className="btn btn-quiet" disabled={loading} onClick={onRefresh}>
      <UiIcon name="refresh" />{zh ? '刷新' : 'Refresh'}
    </button>
  </>;

  return (
    <ProductPage
      title={zh ? '集群管理' : 'Cluster management'}
      subtitle={zh
        ? '每个网关独立管理节点、模型接入和路由。'
        : 'Manage independent gateways, nodes, models and routes.'}
      className="gateway-cluster cluster-overview"
      actions={actions}
    >
      {error && (
        <div className="callout bad" role="alert">
          <UiIcon name="warning" />
          <span>{clusterErrorMessage(error, language)}</span>
        </div>
      )}
      {overview && (
        <div className="cluster-summary-strip">
          <article className="surface cluster-stat-card">
            <span className="muted">{zh ? '活跃网关' : 'Active gateways'}</span>
            <strong>{summary.activeWorkspaces}</strong>
          </article>
          <article className="surface cluster-stat-card">
            <span className="muted">{zh ? '近 60 秒联系' : 'Seen in 60s'}</span>
            <strong>{summary.recentInstances}</strong>
          </article>
          <article className="surface cluster-stat-card">
            <span className="muted">{zh ? '已注册节点' : 'Registered nodes'}</span>
            <strong>{summary.registeredNodes}</strong>
          </article>
          {typeof poolSize === 'number' && typeof poolAvail === 'number' && (
            <article className="surface cluster-stat-card">
              <span className="muted">{zh ? 'PG 连接（可用 / 已建）' : 'PG free / open'}</span>
              <strong>{poolAvail} / {poolSize}{typeof poolMax === 'number' && <small className="cluster-pool-max"> {zh ? '上限' : 'max'} {poolMax}</small>}</strong>
            </article>
          )}
        </div>
      )}
      {loading && !overview && (
        <div className="surface v3-ready" role="status">
          <UiIcon name="info" />
          <div><strong>{zh ? '正在加载网关…' : 'Loading gateways…'}</strong></div>
        </div>
      )}
      {overview && active.length === 0 && (
        <div className="surface v3-ready" role="status">
          <UiIcon name="info" />
          <div><strong>{zh ? '暂无活跃网关' : 'No active gateways'}</strong></div>
        </div>
      )}
      <div className="cluster-workspace-list">
        {active.map(ws => (
          <WorkspaceCard
            key={ws.workspaceId}
            workspace={ws}
            language={language}
            mutable={mutable}
            onEnter={onEnterWorkspace}
            onManageAccess={onManageAccess}
            onArchive={onArchiveWorkspace}
          />
        ))}
      </div>
      {archived.length > 0 && (
        <section className="surface cluster-archived-section">
          <Disclosure
            language={language}
            open={archivedOpen}
            onOpenChange={setArchivedOpen}
            label={zh ? `已归档网关（${archived.length}）· 只读` : `Archived gateways (${archived.length}) · Read-only`}
          >
            {archivedOpen && (
              <div className="cluster-archived-list">
                {archived.map(ws => (
                  <WorkspaceCard
                    key={ws.workspaceId}
                    workspace={ws}
                    language={language}
                    mutable={false}
                    onEnter={onEnterWorkspace}
                    onManageAccess={onManageAccess}
                    onArchive={onArchiveWorkspace}
                  />
                ))}
              </div>
            )}
          </Disclosure>
        </section>
      )}
    </ProductPage>
  );
}

export function WorkspaceInstancesView({
  workspace,
  loading,
  error,
  language,
  mutable,
  onRefresh,
  onManageAccess,
  onArchive,
  onRenamed,
}: {
  workspace: ClusterWorkspace;
  loading: boolean;
  error: string;
  language: Language;
  mutable: boolean;
  onRefresh: () => void;
  onManageAccess: () => void;
  onArchive: () => void;
  onRenamed: () => void;
}) {
  const zh = language === 'zh';
  const [editingName, setEditingName] = useState(false);
  const [draftName, setDraftName] = useState(workspace.displayName);
  const [savingName, setSavingName] = useState(false);
  const [renameError, setRenameError] = useState('');
  const [historyOpen, setHistoryOpen] = useState(false);
  const recent = workspace.instances.filter(row => row.contact === 'recent');
  const history = workspace.instances.filter(row => row.contact === 'stale');
  const canEdit = mutable && workspace.status === 'active';

  useEffect(() => {
    setDraftName(workspace.displayName);
    setEditingName(false);
    setRenameError('');
  }, [workspace.workspaceId, workspace.displayName]);

  async function saveRename(event: React.FormEvent) {
    event.preventDefault();
    const trimmed = draftName.trim();
    if (!trimmed || savingName) return;
    setSavingName(true);
    setRenameError('');
    try {
      await invoke('cluster_workspace_update', {
        workspace_id: workspace.workspaceId,
        display_name: trimmed,
      });
      setEditingName(false);
      onRenamed();
    } catch (err) {
      setRenameError(clusterErrorMessage(safeDiagnosticCode(err, 'CLUSTER_WORKSPACES_UNAVAILABLE'), language));
    } finally {
      setSavingName(false);
    }
  }

  const actions = <>
    {canEdit && !editingName && (
      <button type="button" className="btn btn-quiet" onClick={() => setEditingName(true)}>
        {zh ? '重命名' : 'Rename'}
      </button>
    )}
    <button type="button" className="btn btn-quiet" onClick={onManageAccess}>
      {zh ? '接入管理' : 'Access management'}
    </button>
    {canEdit && !workspace.isDefault && (
      <button type="button" className="btn btn-quiet" onClick={onArchive}>
        {zh ? '归档' : 'Archive'}
      </button>
    )}
    <button type="button" className="btn btn-quiet" disabled={loading} onClick={onRefresh}>
      <UiIcon name="refresh" />{zh ? '刷新' : 'Refresh'}
    </button>
  </>;

  return (
    <ProductPage
      title={zh ? '节点管理' : 'Node management'}
      subtitle={workspace.displayName}
      className="gateway-cluster"
      actions={actions}
    >
      {error && <div className="callout bad" role="alert">{clusterErrorMessage(error, language)}</div>}
      {canEdit && editingName && (
        <form className="surface cluster-rename-bar" onSubmit={e => void saveRename(e)}>
          <label className="cluster-field">
            <span className="cluster-field-label">{zh ? '网关名称' : 'Gateway name'}</span>
            <div className="inline-input">
              <input
                className="input"
                type="text"
                maxLength={128}
                value={draftName}
                disabled={savingName}
                onChange={e => setDraftName(e.target.value)}
              />
              <button type="submit" className="btn btn-primary" disabled={!draftName.trim() || savingName}>
                {savingName ? (zh ? '保存中…' : 'Saving…') : (zh ? '保存' : 'Save')}
              </button>
              <button type="button" className="btn btn-quiet" disabled={savingName} onClick={() => { setEditingName(false); setDraftName(workspace.displayName); }}>
                {zh ? '取消' : 'Cancel'}
              </button>
            </div>
          </label>
          {renameError && <div className="callout bad" role="alert"><UiIcon name="warning" /><span>{renameError}</span></div>}
        </form>
      )}
      <RegisteredNodes key={workspace.workspaceId} workspace={workspace} language={language} mutable={canEdit} onChanged={onRefresh} onRegister={onManageAccess} />
      <section className="surface">
        <header className="surface-header">
          <h2 className="surface-title">
            {recent.length > 0
              ? (zh ? `近 60 秒联系的节点（${recent.length}）` : `Seen in the last 60s (${recent.length})`)
              : (zh ? '暂无近期联系的节点' : 'No recent gateway contact')}
          </h2>
        </header>
        {workspace.status === 'active' && <p className="muted">
          {workspace.testGatewayOriginConfigured
            ? (zh ? '已配置网关测试端点。可在「模型 → 模型映射」中测试已启用的路由。' : 'Gateway test endpoint configured. Test enabled routes under Models → Model mappings.')
            : (zh ? '未配置网关测试端点。仍可在「模型」中添加和测试上游接入。' : 'No gateway test endpoint. You can still add and test upstream connections in Models.')}
        </p>}
        {recent.length > 0
          ? <ul>{recent.map(row => <InstanceRow key={row.instance} instance={row} language={language} />)}</ul>
          : workspace.status === 'archived'
            ? <p className="muted">{zh ? '已归档，历史同步记录仍可查看。' : 'Archived. Previous sync records remain available.'}</p>
            : <p className="muted">{zh
              ? '近 60 秒没有节点联系。请在「接入管理」生成凭据，并核对 Management 地址、可信 CA 和节点连接。'
              : 'No nodes synced in the last 60 seconds. Generate a join credential under Access management and check the Management address, trusted CA and node connectivity.'}</p>}
        {workspace.truncated && <p role="status" className="muted">{zh
          ? '仅显示最近联系的 100 个实例。' : 'Showing the 100 most recently contacted instances.'}</p>}
        {history.length > 0 && (
          <Disclosure
            className="gateway-history"
            language={language}
            open={historyOpen}
            onOpenChange={setHistoryOpen}
            label={zh ? `历史记录（${history.length}）· 联系超时` : `History (${history.length}) · Stale contact`}
          >
            {historyOpen && <ul>{history.map(row => <InstanceRow key={row.instance} instance={row} language={language} />)}</ul>}
          </Disclosure>
        )}
      </section>
    </ProductPage>
  );
}

function RegisteredNodes({ workspace, language, mutable, onChanged, onRegister }: {
  workspace: ClusterWorkspace; language: Language; mutable: boolean; onChanged: () => void; onRegister: () => void;
}) {
  const zh = language === 'zh';
  const [confirmNode, setConfirmNode] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  async function revoke(nodeId: string) {
    if (!mutable || busy || confirmNode !== nodeId) return;
    setBusy(true); setError('');
    try {
      await invoke('cluster_node_revoke', { workspace_id: workspace.workspaceId, node_id: nodeId });
      setConfirmNode(null); onChanged();
    } catch (cause) {
      setError(clusterErrorMessage(safeDiagnosticCode(cause, 'CLUSTER_WORKSPACES_UNAVAILABLE'), language));
    } finally { setBusy(false); }
  }
  return <section className="surface cluster-registered-nodes">
    <header className="surface-header"><h2 className="surface-title">{zh ? '节点身份' : 'Node identities'}</h2></header>
    <p className="muted">{zh ? '注册状态、最近联系与配置确认分别记录。注册成功不表示节点已就绪。' : 'Registration, recent contact and configuration confirmation are recorded separately. Registration does not imply readiness.'}</p>
    {!workspace.nodes.length ? <p className="muted">{zh ? '尚无已注册节点。请在「接入管理」生成凭据。' : 'No registered nodes. Generate a credential under Access management.'}</p> : <ul>
      {workspace.nodes.map(node => <li key={node.nodeId} data-node-id={node.nodeId}>
        <header><h3 className="mono">{node.nodeId}</h3><span className={`badge ${node.revoked ? 'bad' : 'good'}`}>{node.revoked ? (zh ? '已撤销' : 'Revoked') : (zh ? '已注册' : 'Registered')}</span></header>
        <p className="field-help">{zh ? '注册于' : 'Registered'} <time dateTime={new Date(node.createdAtMs).toISOString()}>{new Date(node.createdAtMs).toLocaleString(zh ? 'zh-CN' : 'en-US')}</time></p>
        <Disclosure className="cluster-id-details" language={language} label={zh ? '接入来源' : 'Registration source'}><code className="mono">{node.grantId}</code></Disclosure>
        {mutable && node.revoked && <><p className="field-help">{zh ? '原身份已撤销。重新接入需新的注册凭据，节点将获得独立的新身份。' : 'This identity was revoked. Rejoining requires a new credential and creates a separate node identity.'}</p><button type="button" className="btn btn-quiet" onClick={onRegister}>{zh ? '重新接入' : 'Join again'}</button></>}
        {mutable && !node.revoked && (confirmNode === node.nodeId ? <div className="cluster-revoke-confirm">
          <p role="alert">{zh ? '撤销后，该节点的控制面调用与身份续期将被拒绝。先从业务入口摘除节点，并排空请求和用量队列。离线节点已有配置不会被远程擦除。' : 'Revocation rejects this node’s control-plane calls and certificate renewal. Remove it from incoming traffic and drain requests and usage first. Existing configuration on an offline node is not erased remotely.'}</p>
          <p className="field-help">{zh ? '如接入凭据泄露，请同时禁用凭据，防止被撤销的节点重新注册。' : 'If the join credential leaked, disable it too to prevent registration as a new node.'}</p>
          <div className="cluster-inline-actions"><button type="button" className="btn btn-quiet" disabled={busy} onClick={() => { setConfirmNode(null); setError(''); }}>{zh ? '取消' : 'Cancel'}</button>
            <button type="button" className="btn btn-danger" disabled={busy} onClick={() => void revoke(node.nodeId)}>{busy ? (zh ? '正在撤销…' : 'Revoking…') : (zh ? '确认撤销节点' : 'Revoke node')}</button></div>
        </div> : <button type="button" className="btn btn-quiet" disabled={busy || !!confirmNode} onClick={() => { setError(''); setConfirmNode(node.nodeId); }}>{zh ? '撤销节点' : 'Revoke node'}</button>)}
      </li>)}
    </ul>}
    {error && <p className="callout bad" role="alert">{error}</p>}
  </section>;
}
