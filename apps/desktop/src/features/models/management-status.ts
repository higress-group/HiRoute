import type { ManagedModel, ManagedSource } from './types';

type Status = {
  value: NonNullable<ManagedModel['presentation']>['availability'];
  reason?: string | null;
};

function savedIssue(source: ManagedSource): Status | undefined {
  if (source.state === 'disabled') return { value: 'disabled', reason: 'source_disabled' };
  if (source.state === 'needs_authorization') return { value: 'needs_credentials', reason: 'authentication_required' };
  if (source.provenance !== 'connector_owned' && source.authentication.kind !== 'none') {
    if (source.keys.length && source.keys.every(key => !key.enabled)) {
      return { value: 'needs_credentials', reason: 'keys_disabled' };
    }
    if (!source.keys.length) return { value: 'needs_credentials', reason: 'credentials_missing' };
  }
  if (source.state === 'needs_credential') return { value: 'needs_credentials', reason: 'credentials_missing' };
}

export function managementStatus(source: ManagedSource, model?: ManagedModel): Status {
  const issue = savedIssue(source);
  function bindingStatus(member: ManagedModel): Status {
    const presentation = member.presentation;
    // Keep known failures. A missing runtime read can take priority over saved
    // credential facts in the query, so also use those facts when necessary.
    if (presentation && issue?.reason !== 'source_disabled'
      && presentation.availability !== 'unknown' && presentation.availability !== 'available'
      && !(presentation.reason_code === 'credentials_missing' && issue?.reason === 'keys_disabled')) {
      return { value: presentation.availability, reason: presentation.reason_code };
    }
    return issue ?? { value: presentation?.availability ?? 'unknown', reason: presentation?.reason_code };
  }
  if (model) return bindingStatus(model);
  if (issue) return issue;

  const members = source.models.map(bindingStatus);
  const failure = members.find(status => status.value !== 'available' && status.value !== 'unknown');
  if (failure) {
    return members.every(status => status.value === failure.value && status.reason === failure.reason)
      ? failure : { value: 'unavailable', reason: 'model_issues' };
  }
  const first = members[0];
  return first && members.every(status => status.value === first.value && status.reason === first.reason)
    ? first : { value: 'unknown' };
}

export function savedConfigurationLabel(source: ManagedSource, zh: boolean) {
  return {
    ready: zh ? '配置已保存' : 'Configuration saved',
    disabled: zh ? '接入已停用' : 'Connection disabled',
    needs_credential: zh ? '配置缺少凭据' : 'Configuration missing credentials',
    needs_authorization: zh ? '配置需要授权' : 'Configuration requires authorization',
  }[source.state];
}

export function managementIssueText(status: Status, zh: boolean) {
  if (status.value === 'unknown') return null;
  switch (status.reason) {
    case 'source_disabled': return null;
    case 'binding_disabled': return zh ? '此模型绑定已停用。' : 'This model binding is disabled.';
    case 'credentials_missing': return zh ? '此接入缺少所需凭据。' : 'This connection is missing required credentials.';
    case 'keys_disabled': return zh ? '此接入的所有 API Key 均已停用。' : 'All API keys for this connection are disabled.';
    case 'authentication_required': return zh ? '此接入需要授权。' : 'This connection requires authorization.';
    case 'model_not_allowed': return zh ? '当前配置不允许使用此模型。' : 'The current configuration does not allow this model.';
    case 'model_issues': return zh ? '部分模型无法使用，请查看下方各模型的状态。' : 'Some models are unavailable. See their statuses below.';
    case 'binding_not_ready': return zh ? '此模型绑定暂不可用。' : 'This model binding is temporarily unavailable.';
    case 'all_credentials_cooling': return zh ? '此接入的凭据均暂不可用。' : 'All credentials for this connection are temporarily unavailable.';
    case 'subscription_updating': return zh ? '订阅授权正在更新。' : 'Subscription access is being updated.';
    case 'runtime_unavailable': return zh ? '运行服务暂不可用。' : 'The runtime service is unavailable.';
    default: return status.value === 'available'
      ? null : zh ? '当前无法使用。' : 'Currently unavailable.';
  }
}
