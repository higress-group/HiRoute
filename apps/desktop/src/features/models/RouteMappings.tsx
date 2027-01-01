import { useEffect, useState, type ReactNode } from 'react';
import type { Draft, Editor, Plan } from '../../plan-editor';
import { routingEditorEntries } from '../../routing-editor-entries';
import { ProductPage, UiIcon } from '../../ui';
import { invoke } from '../../host';
import type { ManagementSnapshot } from './types';
import { modeLabel, modelGroups, modelLinks, routeChanges, type Copy, type ModelLink, type OpenModel } from './route-mapping';
import { GatewayTest } from './GatewayTest';
import './route-mappings.css';

type Targets = {
  links: Map<string, ModelLink>;
  onOpenModel: OpenModel;
  t: Copy;
};

function UpstreamModels({ route, links, onOpenModel, t }: Targets & { route: Plan | Editor }) {
  const groups = modelGroups(route, t).filter(g => g.models.length);
  return <div className="mapping-targets">{groups.length ? groups.map((g, groupIndex) =>
    <div key={groupIndex}>
      {g.label && <span className="muted">{g.label}</span>}
      {g.models.map(({ binding_id }, i) => {
        const link = links.get(binding_id);
        return link ? <button type="button" className="mapping-link" key={binding_id}
          onClick={() => onOpenModel(link.sourceId, link.modelRef)}>
          {g.models.length > 1 && <span>{i + 1}.</span>}
          <span>{link.source} / <strong>{link.upstream}</strong></span><UiIcon name="chevronRight" />
        </button> : <span key={binding_id}>{t('接入信息不可用', 'Connection unavailable')} · {binding_id}</span>;
      })}
    </div>) : <span className="muted">{t('尚未选择模型', 'No models selected')}</span>}</div>;
}

export function RouteMappings({ tabs, language, plans, drafts, catalogError, mutable, onlineTest, onRefresh, onOpenPlan, onOpenModel }: {
  tabs: ReactNode; language: 'zh' | 'en'; plans: Plan[]; drafts: Draft[]; catalogError: boolean; mutable: boolean; onlineTest: boolean;
  onOpenModel: OpenModel; onOpenPlan: (planId: string) => void; onRefresh: () => Promise<void>;
}) {
  const t: Copy = (zh, en) => language === 'zh' ? zh : en;
  const [links, setLinks] = useState<Map<string, ModelLink>>();
  const [error, setError] = useState(false);
  const [request, setRequest] = useState(0);
  useEffect(() => {
    let current = true;
    setError(false);
    setLinks(undefined);
    void invoke<ManagementSnapshot>('compute_management_snapshot').then(snapshot => {
      if (current) setLinks(modelLinks(snapshot.sources));
    }).catch(() => { if (current) setError(true); });
    return () => { current = false; };
  }, [request]);
  const entries = routingEditorEntries(plans, drafts).filter(e => e.plan && !e.staleDraft && e.plan.head.status !== 'deleted');
  return <ProductPage title={t('模型映射', 'Model mappings')} tabs={tabs}
    subtitle={t('客户端填写对外模型名称，网关将上游模型名称发给服务商。修改映射后需发布路由。', 'Clients use the client-facing name. The gateway sends the upstream name to the provider. Publish the route to change this mapping.')}
    actions={<button className="btn" type="button" onClick={() => { void onRefresh(); setRequest(r => r + 1); }}>{t('刷新', 'Refresh')}</button>}>
    {error || catalogError ? <div className="callout warn" role="alert">{t('暂时无法读取映射，请刷新重试。', 'Unable to load mappings. Refresh to retry.')}</div>
      : !links ? <p role="status">{t('正在读取映射…', 'Reading mappings…')}</p>
      : !entries.length ? <p role="status">{t('还没有已发布的路由。请在「智能路由」创建并发布路由。', 'No published routes yet. Create and publish one in Smart routing.')}</p>
      : <div className="mapping-list">
        <div className="mapping-row mapping-head" aria-hidden="true"><span>{t('对外模型名称（model） / 路由', 'Client-facing model name / Route')}</span>
          <span>{t('接入来源 / 上游模型名称（model）', 'Connection / Upstream model name')}</span><span>{t('策略与状态', 'Strategy and status')}</span></div>
        {entries.map(entry => {
          const plan = entry.plan!;
          const enabled = plan.head.status === 'enabled';
          return <article className="mapping-row" key={entry.key}>
            <div><strong>{plan.model_alias}</strong><div className="muted">{plan.desired.display_name}</div></div>
            <UpstreamModels route={plan} links={links} onOpenModel={onOpenModel} t={t} />
            <div><div>{modeLabel(plan.desired.mode, t)}</div>
              <span className={enabled ? 'badge good' : 'badge warn'}>{enabled ? t('已启用', 'Enabled') : t('已停用', 'Disabled')}</span>
              {entry.draft && <span className="badge warn no-dot">{t('有草稿', 'Draft')}</span>}
            </div>
            <div className="mapping-actions">
              <button className="btn" type="button" onClick={() => onOpenPlan(plan.agent_plan_id)}>
                {mutable ? t('编辑映射', 'Edit mapping') : t('查看映射', 'View mapping')}</button>
              {onlineTest && enabled && <GatewayTest disabled={!mutable} key={JSON.stringify([plan.agent_plan_id, plan.head.head_revision, plan.model_alias])} plan={plan} t={t} />}
            </div>
          </article>;
        })}
      </div>}
  </ProductPage>;
}

export function MappingReview({ plan, editor, alias, preview, stale, links, onOpenModel, t }: Targets & {
  plan?: Plan; editor: Editor; alias: string; preview: boolean; stale: boolean;
}) {
  const rows = preview ? routeChanges(plan, editor, alias, links, t) : [];
  return <section className="editor-section mapping-review">
    <h3>{t('上游模型名称（model）', 'Upstream model name (model)')}</h3>
    <UpstreamModels route={editor} links={links} onOpenModel={onOpenModel} t={t} />
    {preview && <div className="mapping-preview">
      <h3>{t('发布影响预览', 'Publication preview')}</h3>
      {stale && <p className="oc-inline-error">{t('版本已变化，请重新读取路由后核对差异。', 'Revision changed. Reload the route to review the changes.')}</p>}
      {!stale && (rows.length ? <table>
        <thead><tr><th>{t('变更项', 'Setting')}</th><th>{t('已发布', 'Published')}</th><th>{t('本次发布', 'Proposed')}</th></tr></thead>
        <tbody>{rows.map(row => <tr key={row.label}><th scope="row">{row.label}</th><td>{row.before}</td><td>{row.after}</td></tr>)}</tbody>
      </table> : <p>{t('映射及主要配置未变化。', 'Mapping and main settings unchanged.')}</p>)}
      <p>{plan?.head.status === 'disabled' ? t('当前路由已停用。', 'This route is currently disabled. ') : null}
        {plan && plan.model_alias !== alias
          ? t(`发布生效后，旧名称「${plan.model_alias}」立即失效且不能复用。请将客户端 model 改为「${alias}」。`,
            `Once published, “${plan.model_alias}” stops working and cannot be reused. Change the client model to “${alias}”.`)
          : t(`影响范围为通过网关调用「${alias}」的新请求。`, `Affects new gateway requests for “${alias}”.`)}</p>
      <p className="muted">{t('仅保存草稿不影响调用。此处无法统计授权客户端和工作站 Agent。', 'Saving a draft has no effect on requests. Counts of authorized clients and workstation Agents are unavailable here.')}</p>
    </div>}
  </section>;
}
