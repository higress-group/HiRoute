import { invoke } from '../../host/index.ts';
import type { Copy } from './route-mapping';

export const protocolLabels = {
  responses: 'OpenAI Responses', chat_completions: 'OpenAI Chat Completions', messages: 'Anthropic Messages',
};

export function protocolLabel(protocol: string) {
  return Object.hasOwn(protocolLabels, protocol) ? protocolLabels[protocol as keyof typeof protocolLabels] : protocol;
}

export type TestOutcome = {
  reply?: string;
  model?: string;
  inputTokens?: number;
  outputTokens?: number;
  error?: TestError;
};

export type TestError = 'unavailable' | 'stale' | 'authorization' | 'rate' | 'timeout' | 'invalid' | 'transport' | 'inference' | 'budget';

type Target =
  | { kind: 'upstream'; source_id: string; expected_source_revision: number; binding_id: string; expected_model_revision: number }
  | { kind: 'gateway'; agent_plan_id: string; head_revision: number; model_alias: string; protocol: keyof typeof protocolLabels; client_key: string };

export async function sendModelTest(target: Target, message: string, signal: AbortSignal): Promise<TestOutcome> {
  const outcome = await invoke<TestOutcome>('workspace_model_test', { request: { ...target, message }, signal });
  if (outcome?.error) return { error: outcome.error };
  if (typeof outcome?.reply !== 'string' || !outcome.reply.trim()) return { error: 'invalid' };
  const count = (n?: number) => n != null && Number.isSafeInteger(n) && n >= 0 ? n : undefined;
  return {
    reply: outcome.reply, model: typeof outcome.model === 'string' ? outcome.model : undefined,
    inputTokens: count(outcome.inputTokens), outputTokens: count(outcome.outputTokens),
  };
}

export function testErrorMessage(error: TestError, gateway: boolean, t: Copy) {
  switch (error) {
    case 'stale': return t('配置已变化，请关闭测试并刷新页面。', 'Configuration changed. Close the test and refresh the page.');
    case 'authorization': return gateway
      ? t('网关拒绝了请求，请核对客户端 Key、协议和路由授权。', 'The gateway denied the request. Check the client key, protocol and route grant.')
      : t('上游认证失败，请检查已保存的 Key 和模型访问权限。', 'Upstream authentication failed. Check the saved key and model access.');
    case 'rate': return t('请求受限，请检查限流和剩余额度。', 'Request limited. Check rate limits and remaining quota.');
    case 'timeout': return t('等待响应超时。请求可能已计费，请先核对用量。', 'Timed out waiting for a response. Check usage before retrying as the request may have been billed.');
    case 'invalid': return t('未收到有效的模型回复，请检查协议和模型配置。', 'No valid model reply. Check the protocol and model configuration.');
    case 'transport': return t('连接失败，请检查服务地址和网络。', 'Connection failed. Check the endpoint and network.');
    case 'budget': return t('已保存的 Key 不允许本次测试，请检查其额度策略。', 'The saved key does not allow this test. Check its budget policy.');
    case 'inference': return t('推理失败，请检查模型可用性和协议。', 'Inference failed. Check model availability and protocol.');
    default: return t('测试服务暂不可用，请检查管理服务和连接状态。', 'Testing is unavailable. Check the management service and connection.');
  }
}
