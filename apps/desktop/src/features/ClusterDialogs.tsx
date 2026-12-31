import { useState } from 'react';
import { safeDiagnosticCode } from '../error-code';
import { invoke } from '../host/index.ts';
import { Dialog, UiIcon, type Language } from '../ui';
import {
  clusterErrorMessage, validKubeIdentifier, validWorkspaceId,
  type ClusterWorkspace,
} from './gateway-cluster';

export function CreateWorkspaceDialog({
  open,
  language,
  onClose,
  onCreated,
}: {
  open: boolean;
  language: Language;
  onClose: () => void;
  onCreated: (workspaceId: string) => void;
}) {
  const zh = language === 'zh';
  const [displayName, setDisplayName] = useState('');
  const [workspaceId, setWorkspaceId] = useState('');
  const [namespace, setNamespace] = useState('');
  const [serviceAccount, setServiceAccount] = useState('');
  const [submitting, setSubmitting] = useState(false);
  const [error, setError] = useState('');

  const trimmedName = displayName.trim();
  const trimmedId = workspaceId.trim();
  const trimmedNs = namespace.trim();
  const trimmedSa = serviceAccount.trim();
  const hasWorkload = trimmedNs.length > 0 || trimmedSa.length > 0;
  const workloadValid = !hasWorkload || (validKubeIdentifier(trimmedNs) && validKubeIdentifier(trimmedSa));
  const formValid = trimmedName.length > 0 && validWorkspaceId(trimmedId) && workloadValid;

  function resetAndClose() {
    if (submitting) return;
    setDisplayName('');
    setWorkspaceId('');
    setNamespace('');
    setServiceAccount('');
    setError('');
    onClose();
  }

  async function submit(event: React.FormEvent) {
    event.preventDefault();
    if (!formValid || submitting) return;
    setSubmitting(true);
    setError('');
    try {
      await invoke('cluster_workspace_create', {
        workspace_id: trimmedId,
        display_name: trimmedName,
        ...(hasWorkload ? { initial_workload: { namespace: trimmedNs, service_account: trimmedSa } } : {}),
      });
      const createdId = trimmedId;
      setDisplayName('');
      setWorkspaceId('');
      setNamespace('');
      setServiceAccount('');
      onCreated(createdId);
    } catch (err) {
      setError(clusterErrorMessage(safeDiagnosticCode(err, 'CLUSTER_WORKSPACES_UNAVAILABLE'), language));
    } finally {
      setSubmitting(false);
    }
  }

  return (
    <Dialog
      open={open}
      title={zh ? '新建工作区' : 'Create workspace'}
      description={zh
        ? '创建一个空白的业务网关工作区，隔离模型凭据、路由策略、用量与审计。'
        : 'Create an isolated workspace for an independent Gateway deployment, credentials, routes, and sessions.'}
      closeLabel={zh ? '关闭' : 'Close'}
      closeDisabled={submitting}
      onClose={resetAndClose}
      className="cluster-dialog"
      footer={<>
        <button type="button" className="btn btn-quiet" disabled={submitting} onClick={resetAndClose}>
          {zh ? '取消' : 'Cancel'}
        </button>
        <button type="submit" form="create-workspace-form" className="btn btn-primary" disabled={!formValid || submitting}>
          {submitting ? (zh ? '正在创建…' : 'Creating…') : (zh ? '创建工作区' : 'Create workspace')}
        </button>
      </>}
    >
      <form id="create-workspace-form" className="cluster-dialog-form" onSubmit={e => void submit(e)}>
        <label className="cluster-field">
          <span className="cluster-field-label">{zh ? '显示名称' : 'Display name'}</span>
          <input
            className="input"
            type="text"
            data-autofocus
            maxLength={128}
            placeholder={zh ? '例如：研发中心网关' : 'e.g. R&D Gateway'}
            value={displayName}
            disabled={submitting}
            onChange={e => setDisplayName(e.target.value)}
          />
        </label>
        <label className="cluster-field">
          <span className="cluster-field-label">Workspace ID</span>
          <input
            className="input mono"
            type="text"
            maxLength={128}
            placeholder="enterprise/rnd"
            value={workspaceId}
            disabled={submitting}
            onChange={e => setWorkspaceId(e.target.value)}
          />
          <small className="field-help">{zh
            ? '创建后不可修改。可用字母、数字、点、下划线和连字符，支持用 / 分段。须与网关 --sync-workspace 一致。'
            : 'Use letters, digits, dots, underscores and hyphens in each /-separated segment. Must match --sync-workspace and cannot be changed.'}</small>
        </label>
        <fieldset className="cluster-workload-fieldset">
          <legend>{zh ? '初始工作负载 SA 绑定（可选）' : 'Initial workload SA binding (optional)'}</legend>
          <p className="field-help">{zh
            ? '授权使用该服务账号的网关节点接入此工作区。创建工作区不会部署节点。'
            : 'Gateways authenticating with this Kubernetes ServiceAccount will be authorized for this workspace.'}</p>
          <div className="cluster-field-row">
            <label className="cluster-field">
              <span className="cluster-field-label">Namespace</span>
              <input
                className="input mono"
                type="text"
                maxLength={253}
                placeholder="hiroute"
                value={namespace}
                disabled={submitting}
                onChange={e => setNamespace(e.target.value)}
              />
            </label>
            <label className="cluster-field">
              <span className="cluster-field-label">ServiceAccount</span>
              <input
                className="input mono"
                type="text"
                maxLength={253}
                placeholder="hiroute-gw-rnd"
                value={serviceAccount}
                disabled={submitting}
                onChange={e => setServiceAccount(e.target.value)}
              />
            </label>
          </div>
          {hasWorkload && !workloadValid && (
            <small className="cluster-field-error">{zh
              ? 'Namespace 和 ServiceAccount 需同时填写，且仅支持小写字母、数字、- 和 .。'
              : 'Both Namespace and ServiceAccount must use lowercase Kubernetes identifiers.'}</small>
          )}
        </fieldset>
        {error && <div className="callout bad" role="alert"><UiIcon name="warning" /><span>{error}</span></div>}
      </form>
    </Dialog>
  );
}

export function WorkloadBindingsDialog({
  workspace,
  language,
  mutable,
  onClose,
  onChanged,
}: {
  workspace: ClusterWorkspace | null;
  language: Language;
  mutable: boolean;
  onClose: () => void;
  onChanged: () => void;
}) {
  const zh = language === 'zh';
  const [namespace, setNamespace] = useState('');
  const [serviceAccount, setServiceAccount] = useState('');
  const [confirmUnbind, setConfirmUnbind] = useState<string | null>(null);
  const [busyKey, setBusyKey] = useState<string | null>(null);
  const [error, setError] = useState('');

  if (!workspace) return null;
  const activeWorkspace = workspace.status === 'active' && mutable;
  const trimmedNs = namespace.trim();
  const trimmedSa = serviceAccount.trim();
  const bindValid = validKubeIdentifier(trimmedNs) && validKubeIdentifier(trimmedSa);

  async function bind(event: React.FormEvent) {
    event.preventDefault();
    if (!workspace || !activeWorkspace || !bindValid || busyKey || confirmUnbind) return;
    setBusyKey('bind');
    setError('');
    try {
      await invoke('cluster_workload_bind', {
        workspace_id: workspace.workspaceId,
        namespace: trimmedNs,
        service_account: trimmedSa,
      });
      setNamespace('');
      setServiceAccount('');
      onChanged();
    } catch (err) {
      const code = safeDiagnosticCode(err, 'CLUSTER_WORKSPACES_UNAVAILABLE');
      setError(clusterErrorMessage(code, language));
    } finally {
      setBusyKey(null);
    }
  }

  async function unbind(ns: string, sa: string, generation: number) {
    if (!workspace || !activeWorkspace || busyKey || confirmUnbind !== `${ns}/${sa}/${generation}`) return;
    const key = `${ns}/${sa}`;
    setBusyKey(key);
    setError('');
    try {
      await invoke('cluster_workload_unbind', {
        namespace: ns,
        service_account: sa,
        binding_generation: generation,
        workspace_id: workspace.workspaceId,
      });
      setConfirmUnbind(null);
      onChanged();
    } catch (err) {
      const code = safeDiagnosticCode(err, 'CLUSTER_WORKSPACES_UNAVAILABLE');
      setError(clusterErrorMessage(code, language));
      if (code === 'WORKLOAD_BINDING_CHANGED') {
        setConfirmUnbind(null);
        onChanged();
      }
    } finally {
      setBusyKey(null);
    }
  }

  return (
    <Dialog
      open={Boolean(workspace)}
      title={zh ? `工作负载 SA 绑定 · ${workspace.displayName}` : `Workload SA bindings · ${workspace.displayName}`}
      description={zh
        ? '绑定服务账号后，对应的网关节点才能同步此工作区的配置和上报用量。'
        : 'Bind a ServiceAccount so its gateway nodes can sync configuration and report usage for this workspace.'}
      closeLabel={zh ? '关闭' : 'Close'}
      closeDisabled={Boolean(busyKey)}
      onClose={() => { setError(''); onClose(); }}
      className="cluster-dialog"
      footer={<button type="button" className="btn btn-quiet" disabled={Boolean(busyKey)} onClick={() => { setError(''); onClose(); }}>
        {zh ? '完成' : 'Done'}
      </button>}
    >
      <div className="cluster-dialog-form">
        <div className="cluster-binding-list">
          {workspace.workloads.length === 0
            ? <p className="muted">{zh ? '当前没有活跃的 ServiceAccount 绑定。' : 'No active ServiceAccount bindings.'}</p>
            : <ul>
                {workspace.workloads.map(binding => {
                  const key = `${binding.namespace}/${binding.serviceAccount}`;
                  const grant = `${key}/${binding.bindingGeneration}`;
                  return (
                    <li key={grant} className="cluster-binding-row">
                      <div className="cluster-binding-meta">
                        <code className="mono">{binding.namespace}/{binding.serviceAccount}</code>
                        <span className="badge">{zh ? `代数 #${binding.bindingGeneration}` : `Gen #${binding.bindingGeneration}`}</span>
                      </div>
                      {activeWorkspace && (confirmUnbind === grant ? (
                        <div className="cluster-unbind-confirm">
                          <p role="alert">{zh
                            ? '解绑后，使用该账号的节点将无法同步配置和上报用量。请先停止接收新请求并等待在途请求结束。'
                            : 'These nodes will lose configuration sync and usage reporting. Drain requests before unbinding.'}</p>
                          <div className="cluster-inline-actions">
                            <button type="button" className="btn btn-quiet" disabled={!!busyKey}
                              onClick={() => { setConfirmUnbind(null); setError(''); }}>
                              {zh ? '取消' : 'Cancel'}
                            </button>
                            <button type="button" className="btn btn-danger" disabled={!!busyKey}
                              onClick={() => void unbind(binding.namespace, binding.serviceAccount, binding.bindingGeneration)}>
                              {busyKey === key ? (zh ? '解绑中…' : 'Unbinding…') : (zh ? '确认解绑' : 'Confirm unbind')}
                            </button>
                          </div>
                        </div>
                      ) : (
                        <button type="button" className="btn btn-quiet" disabled={!!busyKey || !!confirmUnbind}
                          onClick={() => { setError(''); setConfirmUnbind(grant); }}>
                          {zh ? '解绑' : 'Unbind'}
                        </button>
                      ))}
                    </li>
                  );
                })}
              </ul>}
        </div>
        {activeWorkspace && !confirmUnbind && (
          <form className="cluster-workload-fieldset" onSubmit={e => void bind(e)}>
            <div className="cluster-field-label">{zh ? '新增 ServiceAccount 绑定' : 'Bind ServiceAccount'}</div>
            <div className="cluster-field-row">
              <label className="cluster-field">
                <span className="cluster-field-label">Namespace</span>
                <input
                  className="input mono"
                  type="text"
                  maxLength={253}
                  placeholder="hiroute"
                  value={namespace}
                  disabled={Boolean(busyKey)}
                  onChange={e => setNamespace(e.target.value)}
                />
              </label>
              <label className="cluster-field">
                <span className="cluster-field-label">ServiceAccount</span>
                <input
                  className="input mono"
                  type="text"
                  maxLength={253}
                  placeholder="hiroute-gw"
                  value={serviceAccount}
                  disabled={Boolean(busyKey)}
                  onChange={e => setServiceAccount(e.target.value)}
                />
              </label>
            </div>
            <div className="cluster-inline-actions">
              <button type="submit" className="btn btn-primary" disabled={!bindValid || Boolean(busyKey)}>
                {busyKey === 'bind' ? (zh ? '绑定中…' : 'Binding…') : (zh ? '添加绑定' : 'Bind')}
              </button>
            </div>
          </form>
        )}
        {error && <div className="callout bad" role="alert"><UiIcon name="warning" /><span>{error}</span></div>}
      </div>
    </Dialog>
  );
}

export function ArchiveWorkspaceDialog({
  workspace,
  language,
  onClose,
  onArchived,
}: {
  workspace: ClusterWorkspace | null;
  language: Language;
  onClose: () => void;
  onArchived: () => void;
}) {
  const zh = language === 'zh';
  const [confirmText, setConfirmText] = useState('');
  const [submitting, setSubmitting] = useState(false);
  const [error, setError] = useState('');

  if (!workspace) return null;
  const recentCount = workspace.instances.filter(item => item.contact === 'recent').length;
  const confirmed = confirmText.trim() === workspace.workspaceId;

  function handleClose() {
    if (submitting) return;
    setConfirmText('');
    setError('');
    onClose();
  }

  async function submit(event: React.FormEvent) {
    event.preventDefault();
    if (!workspace || !confirmed || submitting) return;
    setSubmitting(true);
    setError('');
    try {
      await invoke('cluster_workspace_archive', { workspace_id: workspace.workspaceId });
      setConfirmText('');
      onArchived();
    } catch (err) {
      setError(clusterErrorMessage(safeDiagnosticCode(err, 'CLUSTER_WORKSPACES_UNAVAILABLE'), language));
    } finally {
      setSubmitting(false);
    }
  }

  return (
    <Dialog
      open={Boolean(workspace)}
      title={zh ? `归档工作区 · ${workspace.displayName}` : `Archive workspace · ${workspace.displayName}`}
      description={zh
        ? '归档后将自动解绑全部活跃工作负载 SA，工作区转为只读，历史会话、账单与审计记录保留可查。'
        : 'Archiving deactivates all active workload SA bindings and switches this workspace to read-only while preserving history.'}
      closeLabel={zh ? '关闭' : 'Close'}
      closeDisabled={submitting}
      onClose={handleClose}
      className="cluster-dialog"
      footer={<>
        <button type="button" className="btn btn-quiet" disabled={submitting} onClick={handleClose}>
          {zh ? '取消' : 'Cancel'}
        </button>
        <button type="submit" form="archive-workspace-form" className="btn btn-danger" disabled={!confirmed || submitting}>
          {submitting ? (zh ? '正在归档…' : 'Archiving…') : (zh ? '确认归档' : 'Archive workspace')}
        </button>
      </>}
    >
      <form id="archive-workspace-form" className="cluster-dialog-form" onSubmit={e => void submit(e)}>
        {recentCount > 0 && (
          <div className="callout warn" role="status">
            <UiIcon name="warning" />
            <div>
              <strong>{zh ? `检测到 ${recentCount} 个近期在线的 Gateway 实例` : `${recentCount} recently active Gateway instance(s) detected`}</strong>
              <p>{zh
                ? '建议先在 Kubernetes 中停止或缩容对应的 Gateway Deployment（等待在线请求排空），再执行归档。归档后现有 Gateway 的后续控制面 RPC 将被拒绝。'
                : 'Scale down or remove the corresponding Gateway Deployment in Kubernetes before archiving. Subsequent control-plane RPCs from those pods will be denied.'}</p>
            </div>
          </div>
        )}
        <label className="cluster-field">
          <span className="cluster-field-label">
            {zh ? <>请输入 <code className="mono">{workspace.workspaceId}</code> 以确认归档</> : <>Type <code className="mono">{workspace.workspaceId}</code> to confirm</>}
          </span>
          <input
            className="input mono"
            type="text"
            data-autofocus
            placeholder={workspace.workspaceId}
            value={confirmText}
            disabled={submitting}
            onChange={e => setConfirmText(e.target.value)}
          />
        </label>
        {error && <div className="callout bad" role="alert"><UiIcon name="warning" /><span>{error}</span></div>}
      </form>
    </Dialog>
  );
}
