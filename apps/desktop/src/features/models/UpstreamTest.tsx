import { useState } from 'react';
import type { ManagedModel, ManagedSource } from './types';
import type { Copy } from './route-mapping';
import { protocolLabel, sendModelTest } from './model-test';
import { ModelTestDialog } from './ModelTestDialog';

type Props = {
  source: ManagedSource; model: ManagedModel; t: Copy; disabled: boolean;
};

export function UpstreamTest({ source, model, t, disabled }: Props) {
  const [open, setOpen] = useState(false);
  return <>
    <button type="button" className="btn" disabled={disabled} onClick={() => setOpen(true)}>
      {t('上游测试', 'Upstream test')}
    </button>
    {open && <UpstreamDialog disabled={disabled} source={source} model={model} t={t} onClose={() => setOpen(false)} />}
  </>;
}

function UpstreamDialog({ source, model, t, onClose, disabled }: Props & { onClose(): void }) {
  const { target } = source;
  return <ModelTestDialog t={t} gateway={false} onClose={onClose} ready={!disabled}
    run={(message, signal) => sendModelTest({
      kind: 'upstream', source_id: source.source_id, expected_source_revision: source.revision,
      binding_id: model.binding_id, expected_model_revision: model.revision,
    }, message, signal)}>
    <dl>
      <dt>{t('接入来源', 'Connection')}</dt><dd>{source.display_name}</dd>
      <dt>{t('上游模型名称（model）', 'Upstream model name (model)')}</dt><dd>{model.upstream_model_id}</dd>
      <dt>{t('协议', 'Protocol')}</dt><dd>{protocolLabel(target.upstream_protocol)}</dd>
    </dl>
    <div className="field-help">{t('直接请求已保存的上游，跳过网关和路由。', 'Send directly to the saved upstream, bypassing gateway routing.')}</div>
  </ModelTestDialog>;
}
