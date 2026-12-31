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
  pod?: string | null;
  nodeId?: string | null;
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
      // Retained pre-enrollment sessions have a display label but no authorized node.
      || (row.nodeId !== null && !nodeIdentity(row)) || !wireVersion(row.target)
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

export type GatewayNode = {
  nodeId: string;
  grantId: string;
  createdAtMs: number;
  revoked: boolean;
};

export type JoinGrant = {
  grantId: string;
  createdAtMs: number;
  expiresAtMs: number;
  maxNodes: number;
  usedNodes: number;
  revoked: boolean;
};

export function nodeIdentity(row: GatewayObservation): string {
  const id = row.nodeId ?? row.pod;
  return typeof id === 'string' ? id.trim() : '';
}

export function validJoinLimits(ttlSeconds: number, maxNodes: number): boolean {
  return Number.isInteger(ttlSeconds) && ttlSeconds >= 60 && ttlSeconds <= 86400
    && Number.isInteger(maxNodes) && maxNodes >= 1 && maxNodes <= 1000;
}

export function grantState(grant: JoinGrant, now = Date.now()): 'revoked' | 'expired' | 'exhausted' | 'available' {
  if (grant.revoked) return 'revoked';
  if (grant.expiresAtMs <= now) return 'expired';
  return grant.usedNodes >= grant.maxNodes ? 'exhausted' : 'available';
}

function validTime(value: number): boolean {
  return Number.isSafeInteger(value) && value >= 0 && value <= 8640000000000000;
}

function validGrant(grant: JoinGrant): boolean {
  return !!grant && typeof grant.grantId === 'string' && !!grant.grantId.trim()
    && validTime(grant.createdAtMs)
    && validTime(grant.expiresAtMs) && grant.expiresAtMs > grant.createdAtMs
    && Number.isInteger(grant.maxNodes) && grant.maxNodes >= 1 && grant.maxNodes <= 1000
    && Number.isInteger(grant.usedNodes) && grant.usedNodes >= 0 && grant.usedNodes <= grant.maxNodes
    && typeof grant.revoked === 'boolean';
}

export function readJoinCredential(value: { grant: JoinGrant; token: string }) {
  if (!value || !validGrant(value.grant) || typeof value.token !== 'string' || !value.token.trim()
    || value.token.length > 4096 || /[\s\x00-\x1f\x7f]/.test(value.token)) throw new Error('RESPONSE_DATA_INVALID');
  return value;
}

export type ClusterWorkspace = {
  workspaceId: string;
  displayName: string;
  status: WorkspaceStatus;
  createdAtMs: number;
  updatedAtMs: number;
  isDefault: boolean;
  nodes: GatewayNode[];
  grants: JoinGrant[];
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
      || typeof ws.displayName !== 'string' || !ws.displayName.trim()
      || !validTime(ws.createdAtMs) || !validTime(ws.updatedAtMs)
      || (ws.status !== 'active' && ws.status !== 'archived')
      || !Array.isArray(ws.nodes) || !Array.isArray(ws.grants)
      || ws.nodes.some(node => !node || typeof node.nodeId !== 'string' || !node.nodeId.trim()
        || typeof node.grantId !== 'string' || !node.grantId.trim() || typeof node.revoked !== 'boolean'
        || !validTime(node.createdAtMs))
      || new Set(ws.nodes.map(node => node.nodeId)).size !== ws.nodes.length
      || ws.grants.some(grant => !validGrant(grant))
      || new Set(ws.grants.map(grant => grant.grantId)).size !== ws.grants.length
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
  let registeredNodes = 0;
  for (const ws of workspaces) {
    if (ws.status === 'active') activeWorkspaces += 1;
    else archivedWorkspaces += 1;
    registeredNodes += ws.nodes.filter(node => !node.revoked).length;
    for (const inst of ws.instances) {
      if (inst.contact === 'recent') recentInstances += 1;
      else if (inst.contact === 'stale') staleInstances += 1;
    }
  }
  return { activeWorkspaces, archivedWorkspaces, recentInstances, staleInstances, registeredNodes };
}

export function clusterErrorMessage(code: string, language: 'zh' | 'en'): string {
  const zh = language === 'zh';
  const map: Record<string, [string, string]> = {
    WORKSPACE_ALREADY_EXISTS: ['该网关标识已存在，请更换标识。', 'A gateway with this ID already exists.'],
    WORKSPACE_NOT_FOUND: ['找不到指定的网关，请刷新列表。', 'Gateway not found. Refresh the list.'],
    WORKSPACE_ARCHIVED: ['该网关已归档，当前仅支持只读查询。', 'This gateway is archived and read-only.'],
    WORKSPACE_DEFAULT_PROTECTED: ['启动默认网关受保护，不能直接归档。', 'The startup default gateway cannot be archived.'],
    JOIN_GRANT_NOT_FOUND: ['找不到接入凭据，请刷新后重试。', 'Join credential not found. Refresh and try again.'],
    NODE_NOT_FOUND: ['找不到节点，请刷新后重试。', 'Node not found. Refresh and try again.'],
    NODE_REVOKED: ['该节点已撤销，需要重新授权接入。', 'This node was revoked and must be authorized to join again.'],
    REQUEST_INVALID: ['输入参数格式不正确，请检查名称或标识符。', 'Invalid input. Check the identifier format and try again.'],
  };
  return map[code]?.[zh ? 0 : 1] ?? (zh ? `操作失败（${code}），请稍后重试。` : `Operation failed (${code}). Try again shortly.`);
}
