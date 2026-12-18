import { readCurrentCatalog } from './catalog-read';
import { useEffect, useState } from 'react';
import { hostCapabilities, invoke } from '../../host/index.ts';
import type { ModelAvailabilityResult, ModelFeedStatus } from './types';
import { rollingIdentity, shortDate } from './presentation';

export function ModelOriginDetails({ modelId, language, workstationModelTools = hostCapabilities().workstation_model_tools !== false }: { modelId?: string; language: 'zh' | 'en'; workstationModelTools?: boolean }) {
  const [result, setResult] = useState<ModelAvailabilityResult | null>(null);
  const [status, setStatus] = useState<ModelFeedStatus | null>(null);
  const [busy, setBusy] = useState(false);
  const [readError, setReadError] = useState(false);
  const [retry, setRetry] = useState(0);
  const [error, setError] = useState(false);
  const zh = language === 'zh';
  useEffect(() => {
    setResult(null); setStatus(null); setReadError(false);
    if (!modelId) return;
    let live = true;
    const refresh = () => { void readCurrentCatalog(() => Promise.all([invoke<ModelAvailabilityResult>('model_availability'), workstationModelTools ? invoke<ModelFeedStatus>('model_feed_status') : Promise.resolve(null)]))
      .then(([models, feed]) => { if (live) { setResult(models); setStatus(feed); setReadError(false); } }).catch(() => { if (live) setReadError(true); }); };
    refresh(); window.addEventListener('model-feed-changed', refresh);
    return () => { live = false; window.removeEventListener('model-feed-changed', refresh); };
  }, [modelId, retry, workstationModelTools]);
  const model = result?.models.find(model => model.model_configuration_id === modelId);
  const retryNotice = readError ? <p className="field-help" role="status">{zh ? '来源信息暂时无法刷新。' : 'Model information could not refresh.'}<button className="btn btn-quiet" onClick={() => setRetry(n => n + 1)}>{zh ? '重试' : 'Retry'}</button></p> : null;
  if (!model && workstationModelTools) return retryNotice;
  if (!model) return <section className="detail-section model-origin-details">
    <h3>{zh ? '模型信息来源' : 'Model information origin'}</h3>
    {retryNotice ?? <p className="field-help">{!modelId ? (zh ? '此模型未记录模型目录来源。' : 'No catalog origin is recorded for this model.') : result ? (zh ? '当前目录未提供此模型的来源信息。' : 'The current directory has no origin information for this model.') : (zh ? '正在读取来源信息…' : 'Loading model origin…')}</p>}
    <dl className="model-feed-facts">
      <div><dt>{zh ? '目录模型标识' : 'Catalog model ID'}</dt><dd>{modelId ?? (zh ? '未知' : 'Unknown')}</dd></div>
      <div><dt>{zh ? '资料来源' : 'Information source'}</dt><dd>{zh ? '未知' : 'Unknown'}</dd></div>
      <div><dt>{zh ? '资料日期' : 'Information date'}</dt><dd>{zh ? '未知' : 'Unknown'}</dd></div>
      <div><dt>{zh ? '更新公告' : 'Update announcements'}</dt><dd>{zh ? '未知' : 'Unknown'}</dd></div>
      <div><dt>{zh ? '模型版本稳定性' : 'Model identity stability'}</dt><dd>{zh ? '未知' : 'Unknown'}</dd></div>
      <div><dt>{zh ? '已发布版本引用' : 'Published revision references'}</dt><dd>{zh ? '未知' : 'Unknown'}</dd></div>
    </dl>
  </section>;
  const updates = result?.featured.filter(entry => entry.model_configuration_id === modelId && entry.kind === 'model_update') ?? [];
  const hasFeedContent = model.origin.kind === 'feed' || updates.length > 0;
  async function acknowledge() {
    if (busy || !workstationModelTools) return;
    setBusy(true); setError(false);
    try { setStatus(await invoke<ModelFeedStatus>('model_feed_settings_apply', { input: { acknowledge_disclosure: true } })); window.dispatchEvent(new Event('model-feed-changed')); }
    catch { setError(true); }
    finally { setBusy(false); }
  }
  return <section className="detail-section model-origin-details">
    <h3>{zh ? '模型信息来源' : 'Model information origin'}</h3>
    {retryNotice}
    <p>{model.origin.kind === 'embedded' ? (zh ? 'HiRoute 内置目录' : 'Built into HiRoute') : model.origin.kind === 'feed' ? (zh ? `来自 hiroute.ai 模型目录 · ${shortDate(model.origin.as_of, language)} 资料日期` : `From the hiroute.ai model directory · information as of ${shortDate(model.origin.as_of, language)}`) : (zh ? '已发布路由中保存的信息' : 'Information saved in published routes')}</p>
    {updates.map(update => <p key={update.id}>{zh ? `更新公告 ${shortDate(update.included_on, language)}` : `Update announced ${shortDate(update.included_on, language)}`} · {update.note[language]}</p>)}
    {rollingIdentity(model.identity_stability) && <p className="field-help">{zh ? '供应商可能更新同一模型名背后的版本。历史评分可能混合多个版本；收录日和公告日都不代表实际执行的模型版本。' : 'The provider may update the model behind this name. Historical scores may mix versions; dates added and announced do not identify the version that executed.'}</p>}
    {(model.published_plan_references ?? 0) > 0 && <p className="field-help">{zh ? `${model.published_plan_references} 个已发布版本引用此模型，保留原来的执行设置。` : `${model.published_plan_references} published revisions reference this model and retain their execution settings.`}</p>}
    {model.availability.kind === 'used_by_published_plans' && <p className="field-help">{zh ? `只在 ${model.availability.count} 个已发布路由中保留，不能用于新发布。` : `Kept only in ${model.availability.count} published routes; unavailable for new publication.`}</p>}
    {hasFeedContent && (!workstationModelTools || (status && !status.disclosure_acknowledged)) && <div className="model-feed-disclosure"><p>{!workstationModelTools ? (zh ? 'hiroute.ai 资料的自动获取不发送账户或使用标识。当前自动获取设置与告知确认状态未知。' : 'Automatic retrieval from hiroute.ai sends no account or usage identifiers. Retrieval settings and disclosure acknowledgement are unknown here.') : zh ? '模型信息由 hiroute.ai 自动提供，不发送账户或使用标识。可在模型页的“官网模型目录”中关闭。' : 'Model information is retrieved automatically from hiroute.ai without account or usage identifiers. Turn it off under Model directory on the Models page.'}</p><button className="btn btn-quiet" disabled={busy || !workstationModelTools || !status} onClick={() => void acknowledge()}>{zh ? '知道了' : 'Got it'}</button>{error && <p role="alert">{zh ? '未能保存，请重试。' : 'Could not save. Try again.'}</p>}</div>}
  </section>;
}
