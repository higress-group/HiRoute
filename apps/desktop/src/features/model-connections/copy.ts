import type { ModelConnectionCheckView } from './types';
import type { NativeNetworkEdit } from './native-network';

export function savedDirectCheckError(check: ModelConnectionCheckView, sourceId: string, edit: NativeNetworkEdit): string | null {
  if (check.candidate.existing_source_id !== sourceId
    || check.network?.expected_network_revision !== edit.expected_network_revision
    || check.network?.policy.mode !== 'direct') return 'SOURCE_CHANGED';
  const failure = checkFailureCode(check);
  if (failure) return failure;
  if (check.reachability === 'transport_failed') return 'MODEL_CONNECTION_TRANSPORT_FAILED';
  if (check.directory === 'empty') return 'MODEL_DIRECTORY_EMPTY';
  if (check.directory === 'unavailable' || check.directory === 'invalid' || check.failure?.phase === 'directory') return 'MODEL_DIRECTORY_UNAVAILABLE';
  if (check.candidate.fact_state === 'pending_credential') return 'MODEL_CONNECTION_KEY_REQUIRED';
  return null;
}

export function checkFailureCode(check: Pick<ModelConnectionCheckView, 'authentication' | 'inference' | 'issues'>): string | null {
  if (check.authentication === 'rejected') return 'MODEL_CONNECTION_AUTHENTICATION_REJECTED';
  if (check.inference !== 'failed') return null;
  return check.issues?.some(issue => issue.code === 'TOOL_CALL_NOT_VERIFIED')
    ? 'MODEL_TOOL_CALL_NOT_VERIFIED'
    : 'MODEL_INFERENCE_FAILED';
}

/** Presentation keys may be more specific; retry classification needs the machine code. */
export function safeConnectionErrorCode(error: unknown, machineCode = false): string {
  const pending: unknown[] = [error];
  const visited = new Set<object>();
  while (pending.length > 0 && visited.size < 8) {
    const current = pending.shift();
    if (typeof current !== 'object' || current === null || visited.has(current)) continue;
    visited.add(current);
    const record = current as Record<string, unknown>;
    const fields = machineCode ? [record.code, record.message_key] : [record.message_key, record.code];
    for (const value of fields) {
      if (typeof value === 'string' && /^[A-Za-z0-9_.\/-]{1,80}$/.test(value)) return value;
    }
    pending.push(record.error, record.envelope, record.failure);
  }
  return 'MODEL_CONNECTION_FAILED';
}

export function modelAvailabilityMessage(reason: string | null | undefined, zh: boolean): string {
  if (reason === 'compute.registered_model_unmatched') {
    return zh
      ? '这个模型尚无可信能力资料；请通过高级自定义接入补充。'
      : 'Trusted capability data is unavailable. Add it through Advanced custom connection.';
  }
  if (reason === 'model_connections.capability_required') {
    return zh ? '需要补充模型能力信息。' : 'Model capability details are required.';
  }
  if (reason === 'model_connections.connection_check_required') {
    return zh ? '需要重新读取并核对连接。' : 'Read and verify the connection again.';
  }
  return zh
    ? '当前不可选择，请检查模型能力与接入状态。'
    : 'Unavailable; check model capabilities and connection status.';
}
