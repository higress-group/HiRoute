import { NativeSourceNetworkEditor } from '../model-connections/NativeSourceNetworkEditor';
import { networkFailureText, networkRepairable, type NativeNetworkFailure, type NativeNetworkPolicy } from '../model-connections/native-network';
import { ConnectionCheckDetails } from '../model-connections/form-support';
import { SubscriptionCheckReview } from '../subscriptions/Subscriptions';
import { isLinkedSubscription } from '../subscriptions/api-sync';
import { invoke } from '../../host/index.ts';
import { useDiscardGuard } from '../../ui/discard-guard';
import { useEffect, useRef, useState } from 'react';
import { Dialog, Disclosure } from '../../ui';
import type { ModelConnectionCheckView } from '../model-connections/types';
import type { ManagedSource, ManagementChange, RevisionSet, SavePreview } from './types';

export function AppendConnectionModels(props: {
  source: ManagedSource; language: 'zh' | 'en'; mutable: boolean;
  networkMode?: NativeNetworkPolicy['mode'];
  onLoad?(source: ManagedSource): Promise<{ checked: ModelConnectionCheckView; revisions: RevisionSet }>;
  onPreview(change: ManagementChange): Promise<SavePreview>;
  onApply(preview: SavePreview): Promise<'saved' | 'uncertain'>;
  onRefresh(): Promise<void>; onClose(): void; onManual?(source: ManagedSource): void;
}) {
  const zh = props.language === 'zh';
  const { onLoad } = props;
  const [currentSource, setCurrentSource] = useState(props.source);
  const subscription = currentSource.connection_identity?.access_kind === 'subscription' || isLinkedSubscription(currentSource);
  const [networkFailure, setNetworkFailure] = useState<NativeNetworkFailure | null>(null);
  const [repair, setRepair] = useState(false), [networkDirty, setNetworkDirty] = useState(false);
  const retainedModels = useRef(new Set<string>());
  useDiscardGuard('models', networkDirty, props.language, async () => false);
  const close = () => { if (!networkDirty) props.onClose(); };
  const [result, setResult] = useState<Awaited<ReturnType<NonNullable<typeof onLoad>>> | null>(null);
  const [selected, setSelected] = useState<Set<string>>(new Set());
  const [query, setQuery] = useState('');
  const [loading, setLoading] = useState(Boolean(onLoad));
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState('');
  const [attempt, setAttempt] = useState(0);
  const submitting = useRef(false);
  useEffect(() => {
    if (!onLoad) return;
    let active = true;
    setLoading(true); setError(''); setResult(null); setSelected(new Set()); setNetworkFailure(null);
    onLoad(currentSource).then(value => { if (active) {
      setResult(value);
      setSelected(new Set(value.checked.candidate.models.filter(m => retainedModels.current.has(m.upstream_model_id) && m.selectable).map(m => m.model_ref)));
    } }).catch(cause => {
      const failure = (cause as { networkFailure?: NativeNetworkFailure } | null)?.networkFailure;
      if (active && failure) { setNetworkFailure(failure); setError(networkFailureText(failure, zh)); return; }
      if (active) setError(zh ? '无法读取这份接入的模型。请检查凭据和网络后重试。' : 'Could not read models for this connection. Check credentials and network, then retry.');
    }).finally(() => { if (active) setLoading(false); });
    return () => { active = false; };
  }, [currentSource.source_id, attempt]);
  const existing = new Set(currentSource.models.map(model => model.upstream_model_id));
  const matchesQuery = (model: { display_name: string; upstream_model_id: string }) =>
    `${model.display_name} ${model.upstream_model_id}`.toLocaleLowerCase().includes(query.trim().toLocaleLowerCase());
  const models = result?.checked.candidate.models.filter(matchesQuery) ?? [];
  async function save() {
    if (!onLoad || !result || !selected.size || submitting.current || !props.mutable || networkDirty) return;
    submitting.current = true; setSaving(true); setError('');
    try {
      const preview = await props.onPreview({ schema: 'hiroute.compute-management-change/v2',
        subject: { kind: 'candidate', candidate: result.checked.candidate.candidate },
        expected_revisions: result.revisions, selected_model_refs: [...selected],
        intent: currentSource.state === 'disabled' ? 'save_disabled' : 'save_ready', key_edits: [],
        edit: { action: 'append_models' }, validation: result.checked.candidate.validation });
      await props.onApply(preview);
      props.onClose();
      await props.onRefresh();
    } catch { setError(zh ? '未能添加模型，已有配置未被替换。请重新读取后重试。' : 'Models could not be added. Existing settings were not replaced. Reload and retry.'); setResult(null); }
    finally { submitting.current = false; setSaving(false); }
  }
  return <Dialog open title={zh ? `向「${currentSource.display_name}」添加模型` : `Add models to “${currentSource.display_name}”`} closeLabel={zh ? '关闭' : 'Close'} closeDisabled={saving || networkDirty} onClose={close}
    footer={<><button className="btn" type="button" disabled={saving || networkDirty} onClick={close}>{zh ? '取消' : 'Cancel'}</button><span className="mc-footer-spacer" /><button className="btn btn-primary" type="button" disabled={!onLoad || !props.mutable || loading || saving || networkDirty || !result || !selected.size} onClick={() => void save()}>{!onLoad ? zh ? '添加模型' : 'Add models' : saving ? zh ? '正在添加…' : 'Adding…' : zh ? `添加 ${selected.size} 个模型` : `Add ${selected.size} models`}</button></>}>
    <p>{onLoad ? (zh ? `复用此接入的端点和凭据，保留已有 ${currentSource.models.length} 个模型。` : `Reuse this connection's endpoints and credentials; retain its ${currentSource.models.length} existing models.`)
      : (zh ? `已保存 ${currentSource.models.length} 个模型。` : `${currentSource.models.length} saved models.`)}</p>
    {onLoad && currentSource.state === 'disabled' && <p className="field-help">{zh ? '添加后此接入仍保持停用。' : 'This connection will remain disabled after adding models.'}</p>}
    {networkDirty && <p className="field-help" role="status">{zh ? '请先保存或放弃下方的网络修改；保存结果未确认时，请刷新原操作。' : 'Save or discard the network changes below first. If a save is unconfirmed, refresh its original operation.'}</p>}
    {!onLoad ? <>
      {subscription ? <SubscriptionCheckReview source={currentSource} language={props.language} /> : <>
        <Disclosure language={props.language} label={zh ? '连接检查详情' : 'Connection check details'}><ConnectionCheckDetails language={props.language} /></Disclosure>
        <NativeSourceNetworkEditor sourceId={currentSource.source_id} language={props.language} mode={props.networkMode} models={currentSource.models} mutable={false} supported={false} />
        <p className="field-help" role="status">{zh ? '可添加的模型未知。当前管理服务无法读取此接入的上游目录。' : 'Available candidates are unknown. This management service cannot read this connection’s upstream directory.'}</p>
      </>}
      <button className="btn" type="button" disabled>{zh ? '读取可添加的模型' : 'Read available models'}</button>
      {props.onManual && <button className="btn btn-quiet" type="button" onClick={() => props.onManual?.(currentSource)}>{zh ? '查看手工添加表单' : 'Review manual model entry'}</button>}
    </> : loading ? <p role="status">{zh ? '正在读取可添加的模型…' : 'Reading available models…'}</p> : <>
      {error && <div className="callout warn" role="alert">{error}<button className="btn" type="button" disabled={networkDirty} onClick={() => setAttempt(value => value + 1)}>{zh ? '重新读取' : 'Reload'}</button></div>}
      {networkRepairable(networkFailure) && <button className="btn" type="button" onClick={() => setRepair(true)}>{zh ? '检查网络设置' : 'Review network settings'}</button>}
      {repair && <NativeSourceNetworkEditor sourceId={currentSource.source_id} language={props.language} mutable={props.mutable && !saving} onDirty={setNetworkDirty} reveal={1} onSaved={async () => {
        retainedModels.current = new Set(result?.checked.candidate.models.filter(m => selected.has(m.model_ref)).map(m => m.upstream_model_id) ?? retainedModels.current);
        const management = await invoke<{ sources: ManagedSource[] }>('compute_management_snapshot');
        const updated = management.sources.find(s => s.source_id === currentSource.source_id);
        if (updated) setCurrentSource(updated);
        setResult(null); setNetworkFailure(null); setError(zh ? '网络设置已保存，请点击“重新读取”检测后再添加。' : 'Network settings saved. Reload to check before adding.');
      }} />}
    </>}
    {(result || (!onLoad && !subscription)) && <section aria-label={zh ? '模型选择' : 'Model selection'}>
      <label className="field"><span className="field-label">{zh ? '搜索模型' : 'Search models'}</span><input className="input" value={query} onChange={event => setQuery(event.target.value)} /></label>
      <div className="model-result-list">{onLoad ? models.map(model => <label className="check-row" key={model.model_ref}><input type="checkbox" disabled={saving || existing.has(model.upstream_model_id) || !model.selectable} checked={existing.has(model.upstream_model_id) || selected.has(model.model_ref)} onChange={event => setSelected(current => { const next = new Set(current); if (event.target.checked) next.add(model.model_ref); else next.delete(model.model_ref); return next; })} /><span><strong>{model.display_name}</strong><span className="field-help">{existing.has(model.upstream_model_id) ? zh ? '已添加' : 'Already added' : model.upstream_model_id}</span></span></label>)
        : currentSource.models.filter(matchesQuery).map(model => <label className="check-row" key={model.binding_id}><input type="checkbox" checked disabled /><span><strong>{model.display_name}</strong><span className="field-help">{model.upstream_model_id} · {zh ? '已保存' : 'Saved'}</span></span></label>)}</div>
      {onLoad && !models.length && <p role="status">{zh ? '没有匹配的可添加模型。' : 'No matching models to add.'}</p>}
    </section>}
    {onLoad && !loading && props.onManual && <button className="btn btn-quiet" type="button" disabled={saving || networkDirty} onClick={() => props.onManual?.(currentSource)}>{zh ? '手工添加模型 ID' : 'Add a model ID manually'}</button>}
  </Dialog>;
}
