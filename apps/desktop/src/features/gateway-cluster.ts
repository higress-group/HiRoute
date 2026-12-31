import type { HostKind } from '../host/types.ts';

export function canViewGatewayCluster(role: string | undefined, host: HostKind, mutationAllowed: boolean) {
  return role === 'management' && (host === 'console' || host === 'shell-console') && mutationAllowed === true;
}

// Presentation values only. Revisions stay decimal strings to preserve uint64 precision.
export type ClusterVersion = {
  controlEpoch: string;
  revision: string;
  digest?: string;
};

export type GatewayObservation = {
  instance: string;
  pod: string | null;
  target: ClusterVersion | null;
  confirmed: ClusterVersion | null;
  rejected: ClusterVersion | null;
  rejectionReason?: string | null;
  lastContactMs: number | null;
  // The view does not choose a heartbeat timeout or infer membership.
  contact: 'recent' | 'stale' | 'unknown';
};

export type ClusterView =
  | { state: 'disconnected' | 'loading' | 'failed' | 'unknown' }
  | { state: 'ready'; instances: GatewayObservation[]; truncated?: boolean };

export function clusterState(view: ClusterView) {
  if (view.state !== 'ready') return view.state;
  return view.instances.length ? 'observed' : 'empty';
}

export function validVersion(version: ClusterVersion) {
  return version.controlEpoch.trim() !== ''
    && /^[1-9]\d{0,19}$/.test(version.revision)
    && BigInt(version.revision) <= 0xffff_ffff_ffff_ffffn;
}

function wireVersion(value: ClusterVersion | null) {
  return value === null || (typeof value?.controlEpoch === 'string' && typeof value.revision === 'string'
    && validVersion(value) && typeof value.digest === 'string' && /^[0-9a-f]{64}$/.test(value.digest));
}

export type GatewayInstancesReply = { instances: GatewayObservation[]; truncated: boolean };

export function readClusterView(value: GatewayInstancesReply): ClusterView {
  if (!Array.isArray(value?.instances) || typeof value.truncated !== 'boolean'
    || value.instances.some(row => !row || typeof row.instance !== 'string' || !row.instance
      || typeof row.pod !== 'string' || !row.pod || !wireVersion(row.target)
      || !wireVersion(row.confirmed) || !wireVersion(row.rejected)
      || (row.contact !== 'recent' && row.contact !== 'stale')
      || !Number.isSafeInteger(row.lastContactMs) || (row.lastContactMs ?? 0) <= 0)) {
    throw new Error('RESPONSE_DATA_INVALID');
  }
  return { state: 'ready', instances: value.instances, truncated: value.truncated };
}

function matches(version: ClusterVersion, target: ClusterVersion) {
  return version.controlEpoch === target.controlEpoch && version.revision === target.revision
    && version.digest === target.digest;
}

export function configurationState({ target, confirmed, rejected }: GatewayObservation) {
  if (!target || !validVersion(target)) return 'unknown';
  if (rejected && matches(rejected, target)) return 'rejected';
  if (!confirmed) return 'pending';
  if (!validVersion(confirmed) || confirmed.controlEpoch !== target.controlEpoch) return 'unknown';
  if (matches(confirmed, target)) return 'consistent';
  return BigInt(confirmed.revision) < BigInt(target.revision) ? 'behind' : 'unknown';
}

// Only translate SyncConfig reason codes. Never display an arbitrary diagnostic.
const rejectionReasons = new Map([
  ['INCOMPLETE', ['配置不完整', 'Incomplete configuration']],
  ['DIGEST_MISMATCH', ['摘要不匹配', 'Digest mismatch']],
  ['EXPIRED', ['配置已过期', 'Expired configuration']],
  ['ROLLBACK', ['版本回退', 'Version rollback']],
  ['UNSUPPORTED_SCHEMA', ['不支持的配置格式', 'Unsupported schema']],
]);

export function rejectionLabel(reason: string | null | undefined, language: 'zh' | 'en') {
  return rejectionReasons.get(reason ?? '')?.[language === 'zh' ? 0 : 1]
    ?? (language === 'zh' ? '原因未知' : 'Unknown reason');
}

export type WorkspaceStatus = 'active' | 'archived';

export type WorkloadBinding = {
  namespace: string;
  serviceAccount: string;
  workspaceId: string;
  bindingGeneration: number;
  active: boolean;
  updatedAtMs: number;
};

export type ClusterWorkspace = {
  workspaceId: string;
  displayName: string;
  status: WorkspaceStatus;
  createdAtMs: number;
  updatedAtMs: number;
  isDefault: boolean;
  workloads: WorkloadBinding[];
  target: ClusterVersion | null;
  instances: GatewayObservation[];
  truncated: boolean;
  testGatewayOriginConfigured: boolean;
};

export type ClusterPoolMetrics = {
  size?: number;
  available?: number;
  max_size?: number;
  maxSize?: number;
  timeouts?: number;
};

export type ClusterOverviewReply = {
  defaultWorkspaceId: string;
  pool?: ClusterPoolMetrics;
  workspaces: ClusterWorkspace[];
};

export function validWorkspaceId(value: string): boolean {
  const trimmed = value.trim();
  return trimmed.length > 0
    && trimmed.length <= 128
    && /^[A-Za-z0-9._-]+(\/[A-Za-z0-9._-]+)*$/.test(trimmed);
}

export function validKubeIdentifier(value: string): boolean {
  const trimmed = value.trim();
  return trimmed.length > 0
    && trimmed.length <= 253
    && /^[a-z0-9]([a-z0-9.-]*[a-z0-9])?$/.test(trimmed);
}

export function readClusterOverview(value: ClusterOverviewReply): ClusterOverviewReply {
  if (!value || typeof value.defaultWorkspaceId !== 'string' || !value.defaultWorkspaceId
    || !Array.isArray(value.workspaces)) {
    throw new Error('RESPONSE_DATA_INVALID');
  }
  const seen = new Set<string>();
  for (const ws of value.workspaces) {
    if (!ws || typeof ws.workspaceId !== 'string' || !ws.workspaceId
      || seen.has(ws.workspaceId) || !validWorkspaceId(ws.workspaceId)
      || ws.isDefault !== (ws.workspaceId === value.defaultWorkspaceId)
      || typeof ws.testGatewayOriginConfigured !== 'boolean' || !wireVersion(ws.target)
      || typeof ws.displayName !== 'string'
      || (ws.status !== 'active' && ws.status !== 'archived')
      || !Array.isArray(ws.workloads)
      || ws.workloads.some(binding => !binding || binding.workspaceId !== ws.workspaceId || binding.active !== true
        || !Number.isSafeInteger(binding.bindingGeneration) || binding.bindingGeneration < 1
        || typeof binding.namespace !== 'string' || typeof binding.serviceAccount !== 'string'
        || !validKubeIdentifier(binding.namespace) || !validKubeIdentifier(binding.serviceAccount))
      || !Array.isArray(ws.instances)
      || typeof ws.truncated !== 'boolean') {
      throw new Error('RESPONSE_DATA_INVALID');
    }
    seen.add(ws.workspaceId);
    readClusterView({ instances: ws.instances, truncated: ws.truncated });
  }
  return value;
}

export function clusterSummary(workspaces: ClusterWorkspace[]) {
  let activeWorkspaces = 0;
  let archivedWorkspaces = 0;
  let recentInstances = 0;
  let staleInstances = 0;
  let activeWorkloads = 0;
  for (const ws of workspaces) {
    if (ws.status === 'active') activeWorkspaces += 1;
    else archivedWorkspaces += 1;
    activeWorkloads += ws.workloads.length;
    for (const inst of ws.instances) {
      if (inst.contact === 'recent') recentInstances += 1;
      else if (inst.contact === 'stale') staleInstances += 1;
    }
  }
  return { activeWorkspaces, archivedWorkspaces, recentInstances, staleInstances, activeWorkloads };
}

export function clusterErrorMessage(code: string, language: 'zh' | 'en'): string {
  const zh = language === 'zh';
  const map: Record<string, [string, string]> = {
    WORKSPACE_ALREADY_EXISTS: ['该 Workspace ID 已存在，请更换标识。', 'A workspace with this ID already exists.'],
    WORKSPACE_NOT_FOUND: ['找不到指定的 Workspace，请刷新列表。', 'Workspace not found. Refresh the list.'],
    WORKSPACE_ARCHIVED: ['该 Workspace 已归档，当前仅支持只读查询。', 'This workspace is archived and read-only.'],
    WORKSPACE_DEFAULT_PROTECTED: ['启动默认 Workspace 受保护，不能直接归档。', 'The startup default workspace cannot be archived.'],
    WORKLOAD_BINDING_CHANGED: ['绑定已变更，请核对最新的服务账号后再试。', 'The binding changed. Review the current ServiceAccount and try again.'],
    WORKLOAD_ALREADY_BOUND: ['该 Kubernetes ServiceAccount 已绑定到其他 Workspace，请先解绑。', 'This Kubernetes ServiceAccount is already bound to another workspace.'],
    WORKLOAD_NOT_FOUND: ['找不到对应的工作负载绑定记录。', 'Workload binding not found.'],
    REQUEST_INVALID: ['输入参数格式不正确，请检查名称或标识符。', 'Invalid input. Check the identifier format and try again.'],
  };
  return map[code]?.[zh ? 0 : 1] ?? (zh ? `操作失败（${code}），请稍后重试。` : `Operation failed (${code}). Try again shortly.`);
}
