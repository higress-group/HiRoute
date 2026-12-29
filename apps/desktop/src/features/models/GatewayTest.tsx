import { useState } from 'react';
import type { Plan } from '../../plan-editor';
import type { HermesProtocol } from '../AgentProtocolChoice';
import type { Copy } from './route-mapping';
import { ModelTestDialog } from './ModelTestDialog';
import { protocolLabels, sendModelTest } from './model-test';

type Props = { plan: Plan; t: Copy; disabled: boolean };

export function GatewayTest(props: Props) {
  const [open, setOpen] = useState(false);
  return <>
    <button className="btn" type="button" disabled={props.disabled} onClick={() => setOpen(true)}>{props.t('网关测试', 'Gateway test')}</button>
    {open && <GatewayDialog {...props} onClose={() => setOpen(false)} />}
  </>;
}

function GatewayDialog({ plan, t, onClose, disabled }: Props & { onClose(): void }) {
  const advice = plan.protocol_advice;
  const [protocol, setProtocol] = useState<HermesProtocol>(advice?.native[0] ?? advice?.supported[0] ?? 'chat_completions');
  const [key, setKey] = useState('');
  return <ModelTestDialog t={t} gateway onClose={onClose} ready={!disabled && !!key.trim()}
    run={(message, signal) => sendModelTest({
      kind: 'gateway', agent_plan_id: plan.agent_plan_id, head_revision: plan.head.head_revision,
      model_alias: plan.model_alias, protocol, client_key: key.trim(),
    }, message, signal)}>
    <dl>
      <dt>{t('已发布路由', 'Published route')}</dt><dd>{plan.desired.display_name}</dd>
      <dt>{t('对外模型名称（model）', 'Client-facing model name (model)')}</dt><dd>{plan.model_alias}</dd>
    </dl>
    <div className="model-test-access">
      <label className="field"><span className="field-label">{t('接入协议', 'Client protocol')}</span>
        <select className="select" value={protocol} onChange={event => setProtocol(event.target.value as HermesProtocol)}>
          {(Object.keys(protocolLabels) as HermesProtocol[]).map(id =>
            <option key={id} value={id} disabled={id !== 'chat_completions' && !!advice && !advice.supported.includes(id)}>
              {protocolLabels[id]}
            </option>)}
        </select>
      </label>
      <label className="field">
        <span className="field-label">{t('客户端 Key', 'Client key')}</span>
        <input type="password" className="input" autoComplete="off" spellCheck={false} value={key}
          onChange={event => setKey(event.target.value)} />
      </label>
    </div>
    <div className="field-help">{t('请使用此路由已授权的客户端 Key，关闭窗口即清空。请求计入网关用量，消息和回复可能按现有策略留存。', 'Use a client key authorized for this route. Closing clears the key. Gateway usage and content capture policies apply.')}</div>
  </ModelTestDialog>;
}
