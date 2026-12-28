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
  rejectionReason?: string;
  lastContactMs: number | null;
  // The view does not choose a heartbeat timeout or infer membership.
  contact: 'recent' | 'stale' | 'unknown';
};

export type ClusterView =
  | { state: 'disconnected' | 'loading' | 'failed' | 'unknown' }
  | { state: 'ready'; instances: GatewayObservation[] };

export function clusterState(view: ClusterView) {
  if (view.state !== 'ready') return view.state;
  return view.instances.length ? 'observed' : 'empty';
}

export function validVersion(version: ClusterVersion) {
  return version.controlEpoch.trim() !== ''
    && /^[1-9]\d{0,19}$/.test(version.revision)
    && BigInt(version.revision) <= 0xffff_ffff_ffff_ffffn;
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

export function rejectionLabel(reason: string | undefined, language: 'zh' | 'en') {
  return rejectionReasons.get(reason ?? '')?.[language === 'zh' ? 0 : 1]
    ?? (language === 'zh' ? '原因未知' : 'Unknown reason');
}
