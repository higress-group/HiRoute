import { useEffect, useState } from 'react';
import { safeDiagnosticCode } from '../error-code';
import { invoke, nativeClipboard } from '../host/index.ts';
import { Dialog, Disclosure, UiIcon, type Language } from '../ui';
import {
  clusterErrorMessage, grantState, readJoinCredential, validJoinLimits, validWorkspaceId,
  type ClusterWorkspace, type JoinGrant,
} from './gateway-cluster';

function newGatewayId() {
  const bytes = crypto.getRandomValues(new Uint8Array(12));
  return 'gateway/' + Array.from(bytes, byte => byte.toString(16).padStart(2, '0')).join('');
}

export function CreateWorkspaceDialog({ open, language, onClose, onCreated }: {
  open: boolean; language: Language; onClose: () => void; onCreated: (workspaceId: string) => void;
}) {
  const zh = language === 'zh';
  const [displayName, setDisplayName] = useState('');
  const [workspaceId, setWorkspaceId] = useState(newGatewayId);
  const [submitting, setSubmitting] = useState(false);
  const [error, setError] = useState('');
  const formValid = !!displayName.trim() && validWorkspaceId(workspaceId.trim());
  function close() {
    if (submitting) return;
    setDisplayName(''); setWorkspaceId(newGatewayId()); setError(''); onClose();
  }
  async function submit(event: React.FormEvent) {
    event.preventDefault();
    if (!formValid || submitting) return;
    setSubmitting(true); setError('');
    try {
      const id = workspaceId.trim();
      await invoke('cluster_workspace_create', { workspace_id: id, display_name: displayName.trim() });
      setDisplayName(''); setWorkspaceId(newGatewayId()); onCreated(id);
    } catch (cause) {
      setError(clusterErrorMessage(safeDiagnosticCode(cause, 'CLUSTER_WORKSPACES_UNAVAILABLE'), language));
    } finally { setSubmitting(false); }
  }
  return <Dialog open={open} title={zh ? '新建网关' : 'New gateway'}
    description={zh ? '独立配置模型、上游端点与路由。创建后，在「接入管理」授权运行节点。' : 'Configure independent models, upstream endpoints and routes. Authorize runtime nodes under Access management after creation.'}
    closeLabel={zh ? '关闭' : 'Close'} closeDisabled={submitting} onClose={close} className="cluster-dialog"
    footer={<>
      <button type="button" className="btn btn-quiet" disabled={submitting} onClick={close}>{zh ? '取消' : 'Cancel'}</button>
      <button type="submit" form="create-workspace-form" className="btn btn-primary" disabled={!formValid || submitting}>
        {submitting ? (zh ? '正在创建…' : 'Creating…') : (zh ? '创建网关' : 'Create gateway')}
      </button>
    </>}>
    <form id="create-workspace-form" className="cluster-dialog-form" onSubmit={event => void submit(event)}>
      <label className="cluster-field"><span className="cluster-field-label">{zh ? '网关名称' : 'Gateway name'}</span>
        <input className="input" type="text" data-autofocus maxLength={128} value={displayName} disabled={submitting}
          placeholder={zh ? '例如：研发中心网关' : 'e.g. R&D Gateway'} onChange={event => setDisplayName(event.target.value)} />
      </label>
      <Disclosure className="cluster-id-details" language={language} label={zh ? '内部标识（自动生成）' : 'Internal ID (generated)'}>
        <label className="cluster-field"><span className="cluster-field-label">{zh ? '网关标识' : 'Gateway ID'}</span>
          <input className="input mono" type="text" maxLength={128} value={workspaceId} disabled={submitting} onChange={event => setWorkspaceId(event.target.value)} />
          <small className="field-help">{zh ? '创建后不可修改。节点归属由接入凭据决定，无需手动填写此标识。' : 'Cannot be changed after creation. Join credentials determine node ownership automatically.'}</small>
        </label>
      </Disclosure>
      <p className="field-help">{zh ? '创建网关不会部署节点。节点可运行于 Kubernetes、Docker 或 Linux 主机。' : 'Creating a gateway does not deploy nodes. Nodes can run on Kubernetes, Docker or Linux hosts.'}</p>
      {error && <div className="callout bad" role="alert"><UiIcon name="warning" /><span>{error}</span></div>}
    </form>
  </Dialog>;
}

function dateText(value: number, zh: boolean) {
  return new Date(value).toLocaleString(zh ? 'zh-CN' : 'en-US');
}

export function NodeAccessDialog({ workspace, language, mutable, onClose, onChanged }: {
  workspace: ClusterWorkspace | null; language: Language; mutable: boolean; onClose: () => void; onChanged: () => void;
}) {
  const zh = language === 'zh';
  const [now, setNow] = useState(Date.now);
  const [ttl, setTtl] = useState('3600');
  const [maxNodes, setMaxNodes] = useState('1');
  const [issued, setIssued] = useState<{ grant: JoinGrant; token: string } | null>(null);
  const [copied, setCopied] = useState(false);
  const [copyFailed, setCopyFailed] = useState(false);
  const [confirmGrant, setConfirmGrant] = useState<string | null>(null);
  const [busy, setBusy] = useState<string | null>(null);
  const [error, setError] = useState('');
  useEffect(() => {
    if (!workspace) return;
    const timer = window.setInterval(() => setNow(Date.now()), 1000);
    return () => window.clearInterval(timer);
  }, [workspace?.workspaceId]);
  useEffect(() => {
    if (!workspace || workspace.status === 'archived' || !mutable) { setIssued(null); setConfirmGrant(null); }
  }, [workspace?.workspaceId, workspace?.status, mutable]);
  if (!workspace) return null;
  const canEdit = workspace.status === 'active' && mutable;
  const grants = issued && !workspace.grants.some(grant => grant.grantId === issued.grant.grantId)
    ? [issued.grant, ...workspace.grants] : workspace.grants;
  function close() {
    if (busy) return;
    setIssued(null); setConfirmGrant(null); setError(''); onClose();
  }
  async function create(event: React.FormEvent) {
    event.preventDefault();
    if (!workspace || !canEdit || busy || issued || !validJoinLimits(Number(ttl), Number(maxNodes))) return;
    setBusy('create'); setError(''); setCopied(false); setCopyFailed(false);
    try {
      const result = readJoinCredential(await invoke<{ grant: JoinGrant; token: string }>('cluster_join_token_create', {
        workspace_id: workspace.workspaceId, ttl_seconds: Number(ttl), max_nodes: Number(maxNodes),
      }));
      setIssued(result); onChanged();
    } catch (cause) {
      setError(clusterErrorMessage(safeDiagnosticCode(cause, 'CLUSTER_WORKSPACES_UNAVAILABLE'), language));
    } finally { setBusy(null); }
  }
  async function copy() {
    if (!issued) return;
    setCopyFailed(false);
    try {
      if (!await nativeClipboard(issued.token)) await navigator.clipboard.writeText(issued.token);
      setCopied(true);
    } catch { setCopyFailed(true); }
  }
  async function revoke(grantId: string) {
    if (!workspace || !canEdit || busy || confirmGrant !== grantId) return;
    setBusy(grantId); setError('');
    try {
      await invoke('cluster_join_token_revoke', { workspace_id: workspace.workspaceId, grant_id: grantId });
      if (issued?.grant.grantId === grantId) setIssued(null);
      setConfirmGrant(null); onChanged();
    } catch (cause) {
      setError(clusterErrorMessage(safeDiagnosticCode(cause, 'CLUSTER_WORKSPACES_UNAVAILABLE'), language));
    } finally { setBusy(null); }
  }
  return <Dialog open title={zh ? `接入管理 · ${workspace.displayName}` : `Access management · ${workspace.displayName}`}
    description={zh ? '接入凭据仅用于注册新节点。每个节点使用自己的密钥与短期证书同步配置和续期。' : 'Join credentials register new nodes. Each node uses its own private key and short-lived certificate to sync and renew.'}
    closeLabel={zh ? '关闭' : 'Close'} closeDisabled={!!busy} onClose={close} className="cluster-dialog cluster-access-dialog"
    footer={<button type="button" className="btn btn-quiet" disabled={!!busy} onClick={close}>{zh ? '完成' : 'Done'}</button>}>
    <div className="cluster-dialog-form">
      {!canEdit && <p className="callout" role="status">{zh ? '当前仅可查看接入记录，无法生成或禁用凭据。' : 'Access records are read-only. Credentials cannot be created or disabled.'}</p>}
      {canEdit && issued && <section className="cluster-issued-credential" aria-label={zh ? '新接入凭据' : 'New join credential'}>
        <strong>{zh ? '凭据只显示这一次' : 'This credential is shown only once'}</strong>
        <p>{zh ? '请复制并通过安全渠道保存到节点的凭据文件。关闭后无法再次查看。' : 'Copy it and securely save it to the node’s credential file. It cannot be viewed again after closing.'}</p>
        <label className="cluster-field"><span className="cluster-field-label">{zh ? '接入凭据' : 'Join credential'}</span>
          <textarea className="input mono" readOnly rows={3} value={issued.token} autoComplete="off" spellCheck={false} />
        </label>
        <button type="button" className="btn btn-primary" onClick={() => void copy()}>{copied ? (zh ? '已复制' : 'Copied') : (zh ? '复制凭据' : 'Copy credential')}</button>
        {copyFailed && <p className="cluster-field-error" role="alert">{zh ? '无法写入剪贴板，请手动复制上方凭据。' : 'Clipboard unavailable. Copy the credential above manually.'}</p>}
        <p className="field-help">{zh ? `有效至 ${dateText(issued.grant.expiresAtMs, zh)}，最多注册 ${issued.grant.maxNodes} 个节点。` : `Valid until ${dateText(issued.grant.expiresAtMs, zh)} for up to ${issued.grant.maxNodes} nodes.`}</p>
      </section>}
      {canEdit && !issued && !confirmGrant && <form className="cluster-access-form" onSubmit={event => void create(event)}>
        <div className="cluster-field-label">{zh ? '生成接入凭据' : 'Generate join credential'}</div>
        <div className="cluster-field-row">
          <label className="cluster-field"><span className="cluster-field-label">{zh ? '有效期（秒）' : 'Lifetime (seconds)'}</span>
            <input className="input" type="number" min={60} max={86400} step={1} value={ttl} disabled={!!busy} onChange={event => setTtl(event.target.value)} />
            <small className="field-help">{zh ? '60 秒至 24 小时。到期后不能注册新节点。' : '60 seconds to 24 hours. Expiry blocks new registrations.'}</small>
          </label>
          <label className="cluster-field"><span className="cluster-field-label">{zh ? '注册名额' : 'Node allowance'}</span>
            <input className="input" type="number" min={1} max={1000} step={1} value={maxNodes} disabled={!!busy} onChange={event => setMaxNodes(event.target.value)} />
            <small className="field-help">{zh ? '1–1000 个节点。单台主机建议使用 1 个名额。' : '1–1000 nodes. Use 1 for a single host.'}</small>
          </label>
        </div>
        <button type="submit" className="btn btn-primary" disabled={!!busy || !validJoinLimits(Number(ttl), Number(maxNodes))}>
          {busy === 'create' ? (zh ? '正在生成…' : 'Generating…') : (zh ? '生成凭据' : 'Generate credential')}
        </button>
      </form>}
      <Disclosure className="cluster-join-instructions" language={language} label={zh ? '如何启动节点' : 'How to start a node'}>
        <p>{zh ? '向部署方取得此集群的 Management 地址，并通过可信渠道获取 CA 文件。将示例地址替换为实际地址，文件路径指向预置的 CA 和接入凭据。' : 'Obtain this cluster’s Management address and CA file from your administrator through a trusted channel. Replace the example address and use the provisioned CA and credential files.'}</p>
        <pre><code>{String.raw`hirouted --role gateway \
  --control-plane https://management.example.com:7443 \
  --control-plane-ca-file /run/hiroute/management-ca.pem \
  --join-token-file /run/hiroute/join.token`}</code></pre>
        <p className="field-help">{zh ? '每个节点保管独立私钥。新副本需要新的注册名额，已有节点被撤销后需重新授权注册。' : 'Keep each node’s private key separate. New replicas require available registrations. Revoked nodes need new authorization to register again.'}</p>
      </Disclosure>
      <section className="cluster-access-records"><h3>{zh ? '凭据记录' : 'Credential records'}</h3>
        {!grants.length ? <p className="muted">{zh ? '尚未生成接入凭据。' : 'No join credentials issued yet.'}</p> : <ul>
          {grants.map(grant => {
            const state = grantState(grant, now);
            const label = { revoked: zh ? '已禁用' : 'Disabled', expired: zh ? '已过期' : 'Expired', exhausted: zh ? '名额已用完' : 'Exhausted', available: zh ? '可注册' : 'Available' }[state];
            return <li key={grant.grantId} className="cluster-access-row">
              <div className="cluster-binding-meta"><code className="mono">{grant.grantId}</code><span className={`badge ${state === 'available' ? 'good' : ''}`}>{label}</span></div>
              <p className="field-help">{zh ? `剩余 ${grant.maxNodes - grant.usedNodes} / ${grant.maxNodes} 个名额 · 有效至 ${dateText(grant.expiresAtMs, zh)}` : `${grant.maxNodes - grant.usedNodes} / ${grant.maxNodes} registrations remaining · Expires ${dateText(grant.expiresAtMs, zh)}`}</p>
              {canEdit && !grant.revoked && (confirmGrant === grant.grantId ? <div className="cluster-revoke-confirm">
                <p role="alert">{zh ? '禁用后，此凭据不能再注册新节点。已经注册的节点仍可同步和续期；如需停止已有节点，请单独撤销节点。' : 'Disabling this credential blocks new registrations. Registered nodes can still sync and renew. Revoke a node separately to stop its access.'}</p>
                <div className="cluster-inline-actions"><button type="button" className="btn btn-quiet" disabled={!!busy} onClick={() => setConfirmGrant(null)}>{zh ? '取消' : 'Cancel'}</button>
                  <button type="button" className="btn btn-danger" disabled={!!busy} onClick={() => void revoke(grant.grantId)}>{busy === grant.grantId ? (zh ? '禁用中…' : 'Disabling…') : (zh ? '确认禁用凭据' : 'Disable credential')}</button></div>
              </div> : <button type="button" className="btn btn-quiet" disabled={!!busy || !!confirmGrant} onClick={() => { setError(''); setConfirmGrant(grant.grantId); }}>{zh ? '禁用凭据' : 'Disable credential'}</button>)}
            </li>;
          })}
        </ul>}
      </section>
      {error && <div className="callout bad" role="alert"><UiIcon name="warning" /><span>{error}</span></div>}
    </div>
  </Dialog>;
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
  const confirmed = confirmText.trim() === workspace.displayName;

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
      title={zh ? `归档网关 · ${workspace.displayName}` : `Archive gateway · ${workspace.displayName}`}
      description={zh
        ? '归档后将禁止新节点注册、配置同步和身份续期，网关转为只读。历史会话、账单与审计记录保留可查。'
        : 'Archiving blocks node registration, configuration sync and certificate renewal. The gateway becomes read-only and its history is preserved.'}
      closeLabel={zh ? '关闭' : 'Close'}
      closeDisabled={submitting}
      onClose={handleClose}
      className="cluster-dialog"
      footer={<>
        <button type="button" className="btn btn-quiet" disabled={submitting} onClick={handleClose}>
          {zh ? '取消' : 'Cancel'}
        </button>
        <button type="submit" form="archive-workspace-form" className="btn btn-danger" disabled={!confirmed || submitting}>
          {submitting ? (zh ? '正在归档…' : 'Archiving…') : (zh ? '确认归档' : 'Archive gateway')}
        </button>
      </>}
    >
      <form id="archive-workspace-form" className="cluster-dialog-form" onSubmit={e => void submit(e)}>
        {recentCount > 0 && (
          <div className="callout warn" role="status">
            <UiIcon name="warning" />
            <div>
              <strong>{zh ? `检测到 ${recentCount} 个近期联系的节点` : `${recentCount} recently contacted nodes detected`}</strong>
              <p>{zh
                ? '请先从业务入口摘除节点，等待在途请求和用量上报排空。离线节点已有配置不会被远程擦除，必要时轮换上游凭据。'
                : 'Remove nodes from incoming traffic and drain requests and usage reports first. Offline nodes retain existing configuration. Rotate upstream credentials when necessary.'}</p>
            </div>
          </div>
        )}
        <label className="cluster-field">
          <span className="cluster-field-label">
            {zh ? <>请输入 <code className="mono">{workspace.displayName}</code> 以确认归档</> : <>Type <code className="mono">{workspace.displayName}</code> to confirm</>}
          </span>
          <input
            className="input mono"
            type="text"
            data-autofocus
            placeholder={workspace.displayName}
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
