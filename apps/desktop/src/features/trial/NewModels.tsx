import { readCurrentCatalog } from '../model-feed/catalog-read';
import { useEffect, useState } from 'react';
import { invoke } from '../../host/index.ts';
import type { Plan } from '../../plan-editor';
import type { DesktopSnapshot } from '../../product/home-projections';
import { Disclosure, UiIcon } from '../../ui';
import type { AvailableModel, ModelAvailabilityResult } from '../model-feed/types';
import { ModelMetadataDirectory } from '../model-feed/ModelMetadataDirectory';
import { FeedDisclosure } from '../model-feed/FeedDisclosure';
import { factTags, modelSubtitle, rollingIdentity, shortDate } from '../model-feed/presentation';
import { modelAnnouncements } from '../model-feed/announcements';
import { RecommendationInspection, RecommendationSetup } from './RecommendationSetup';
import { TrialFeedDisclosure } from './TrialFeedDisclosure';
import type { RecommendationReplacement } from './ReplacementRoute';
import type { OperationReference } from '../model-connections/types';
import { referenceModelKey } from './recommendation-connection';
import './trial.css';

type Entry = { key: string; model: AvailableModel; kind: 'new_model' | 'model_update'; headline: string; note: string; includedOn: string };

type NewModelsProps = {
  language: 'zh' | 'en'; active: boolean; refreshVersion: number;
  onOpenPlan?(planId: string): void;
} & ({ browseOnly: true; catalog?: DesktopSnapshot['catalog']; onTry?(intent: { modelId?: string }): Promise<boolean> } | {
  browseOnly?: false; mutable?: boolean; plans: Plan[];
  onTry(intent: { modelId?: string; bindingId?: string }): Promise<boolean>;
  onSaveReplacement(change: RecommendationReplacement): Promise<boolean>;
  onOperation(operation: OperationReference): void;
  onConnectionsChanged(): void;
});

export function NewModels(props: NewModelsProps) {
  const { language, active, refreshVersion } = props;
  const workstation = props.browseOnly ? undefined : props;
  const plans = (props.browseOnly ? props.catalog?.plans : props.plans) ?? [];
  const mutable = workstation?.mutable ?? true;
  const t = (zh: string, en: string) => language === 'zh' ? zh : en;
  const [configuring, setConfiguring] = useState<AvailableModel>();
  const [data, setData] = useState<ModelAvailabilityResult | null>(null), [error, setError] = useState(false), [retry, setRetry] = useState(0);
  useEffect(() => {
    if (!active) return;
    let current = true;
    void readCurrentCatalog(() => invoke<ModelAvailabilityResult>('model_availability')).then(result => { if (current) { setData(result); setError(false); } }).catch(() => { if (current) setError(true); });
    return () => { current = false; };
  }, [active, refreshVersion, retry]);
  const users = new Map<string, Plan[]>();
  for (const plan of plans) {
    const s = plan.desired.strategy;
    for (const c of [...s.candidates ?? [], ...s.economy ?? [], ...s.primary ?? [], ...s.routing?.branches.flatMap(b => [...b.candidates, ...b.primary_candidates]) ?? []]) {
      const list = users.get(c.binding_id) ?? [];
      if (!list.includes(plan)) users.set(c.binding_id, [...list, plan]);
    }
  }
  const usedBy = (model: AvailableModel) => [...new Set(model.binding_ids.flatMap(id => users.get(id) ?? []))];
  const announcements = data ? modelAnnouncements(data) : null;
  const entries: Entry[] = announcements?.entries.slice(0, 6).flatMap(entry => {
    const model = data!.models.find(m => m.model_configuration_id === entry.model_configuration_id);
    return model ? [{ key: entry.id, model, kind: entry.kind, headline: entry.headline[language], note: entry.note[language], includedOn: entry.included_on }] : [];
  }) ?? [];
  const fromFeed = announcements?.fromFeed ?? false;
  function state(model: AvailableModel, plansUsing: Plan[]) {
    const configuration = { tone: '', label: t('选择接入', 'Choose a connection'), available: true };
    if (model.availability.kind === 'needs_newer_client') return { tone: 'warn', label: t(`需要 HiRoute ${model.availability.version}`, `Requires HiRoute ${model.availability.version}`), available: false };
    if (model.origin.kind === 'published') return { tone: '', label: t('仅在已发布路由中', 'Only in published routes'), available: false };
    if (model.availability.kind === 'descriptive_only' && !referenceModelKey(model)) return { tone: '', label: t('资料可查看，当前不可执行', 'Information only; unavailable for execution'), available: false };
    if (plansUsing.length) return { ...configuration, tone: 'good', label: plansUsing.length > 1 ? t(`已在 ${plansUsing.length} 个路由中使用`, `Used in ${plansUsing.length} routes`) : t(`已在「${plansUsing[0].desired.display_name}」中使用`, `Used in “${plansUsing[0].desired.display_name}”`) };
    return model.binding_ids.length ? { ...configuration, tone: 'info', label: t('已接入', 'Connected') }
      : props.browseOnly ? { ...configuration, label: model.availability.kind === 'needs_connection'
        ? t('需要接入', 'Connection needed') : t('目录资料 · 接入未核实', 'Catalog information · connection unverified') }
      : configuration;
  }
  return <section className="new-models" aria-labelledby="new-models-title">
    <header className="home-section-head">
      <div><h2 id="new-models-title">{t('新模型', 'New models')}</h2>
        {workstation && fromFeed && <span>{t('由 hiroute.ai 维护 · 内容已校验', 'Maintained by hiroute.ai · Content validated')}</span>}
      </div>
      {props.browseOnly && <div>
        <ModelMetadataDirectory language={language} management />
        {props.onTry && <button type="button" className="btn btn-quiet" onClick={() => void props.onTry?.({})}>{t('查看试用流程', 'Inspect trial setup')}<UiIcon name="chevronRight" /></button>}
      </div>}
      {workstation && <button className="btn btn-quiet" disabled={error || !data} onClick={() => void workstation.onTry({})}>{t('试用其他模型', 'Try another model')}<UiIcon name="chevronRight" /></button>}
    </header>
    {!workstation && !data && !error && <p className="field-help" role="status">{t('正在读取新模型…', 'Loading new models…')}</p>}
    {error && <div className="callout warn" role="alert"><span>{workstation
      ? t('模型目录暂时无法刷新，请重试后开始试用。', 'The model catalog could not refresh. Retry before starting a trial.')
      : t('暂时无法读取新模型。', 'New model information is temporarily unavailable.')}</span><button className="btn" onClick={() => setRetry(n => n + 1)}>{t('重试', 'Retry')}</button></div>}
    {workstation && !!data && fromFeed && <FeedDisclosure language={language} mutable={mutable} />}
    {props.browseOnly && (entries.length > 0 || data?.models.some(model => model.origin.kind === 'feed')) && <TrialFeedDisclosure language={language} />}
    {entries.length > 0 && <div className="new-model-grid">{entries.map(({ key, model, kind, headline, note, includedOn }) => {
      const plansUsing = usedBy(model);
      const [planUsing] = plansUsing;
      const s = state(model, plansUsing);
      const tags = factTags(model.facts, language);
      const description = workstation && !(referenceModelKey(model) && note)
        ? t('从范围明确的小任务开始试用，并观察实际表现。', 'Start with a well-scoped task and observe the results.')
        : note;
      return <article key={key} className="new-model-card">
        <div className="new-model-meta"><span>{modelSubtitle(model, language)} · {t(`公告收录 ${shortDate(includedOn, language)}`, `Announcement added ${shortDate(includedOn, language)}`)}</span><span className="badge info no-dot">{kind === 'model_update' ? t('模型更新', 'Update') : t('新模型', 'New')}</span></div>
        <h3>{headline || model.display_name}</h3>
        {tags.length > 0 && <div className="model-fact-tags">{tags.map(tag => <span key={tag} className="badge no-dot">{tag}</span>)}</div>}
        {description && <p className="new-model-note">{description}</p>}
        <div className="new-model-foot">
          <div className="new-model-status">
            <span className={`badge no-dot ${s.tone}`}>{s.label}</span>
            {props.onOpenPlan && planUsing && <button className="btn btn-quiet" onClick={() => props.onOpenPlan?.(planUsing.agent_plan_id)}>{t('查看模型表现', 'View model performance')}</button>}
          </div>
          {s.available && (workstation || props.onTry) && <button type="button" className="btn btn-primary"
            aria-label={props.browseOnly ? t(`查看配置 · ${model.display_name}`, `Inspect configuration for ${model.display_name}`) : undefined}
            disabled={error || !mutable} onClick={() => setConfiguring(model)}>{props.browseOnly ? t('查看配置', 'Inspect configuration') : t('开始配置', 'Start configuration')}</button>}
        </div>
      </article>;
    })}</div>}
    {entries.length > 0 && <Disclosure className="native-details" label={t('版本与来源', 'Version and source')} language={language}><p className="field-help">{entries.some(e => rollingIdentity(e.model.identity_stability)) ? t('同名模型可能被供应商更新；收录日期不代表实际执行的版本。', 'Providers may update a model behind the same name; the date added does not identify the version that runs.') : t('公告收录日期不代表实际部署的版本。', 'The announcement date does not identify the version actually deployed.')}</p></Disclosure>}
    {workstation && active && configuring && <RecommendationSetup model={configuring} language={language} mutable={mutable} hasRoutes={plans.length > 0}
      onTry={workstation.onTry} onSave={workstation.onSaveReplacement} onOperation={workstation.onOperation} onConnectionsChanged={workstation.onConnectionsChanged}
      onClose={() => setConfiguring(undefined)} />}
    {props.browseOnly && props.onTry && active && configuring && <RecommendationInspection model={configuring} language={language} catalog={props.catalog}
      onTry={props.onTry} onClose={() => setConfiguring(undefined)} />}
    {!error && data && !entries.length && <p className="field-help">{workstation
      ? t('暂无推荐；仍可从目录选择模型试用。', 'No featured models. You can still choose a model from the catalog.')
      : t('当前目录暂无推荐。', 'No featured models in this catalog.')}</p>}
  </section>;
}
