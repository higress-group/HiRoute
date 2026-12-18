import { useState } from 'react';
import { Dialog, UiIcon } from '../../ui';
import type { Plan } from '../../plan-editor';
import type { ManagedModel, ManagementSnapshot } from './types';
import { matchingModelRoutes, matchingModelSources, type ModelRouteRequest } from './model-route';

export function CreateModelRoute({ model, snapshot, plans, language, disabled, review = false, onCreate, onOpenPlan }: {
  model: ManagedModel; snapshot: ManagementSnapshot; plans: Plan[]; language: 'zh' | 'en'; disabled: boolean;
  review?: boolean;
  onCreate(request: ModelRouteRequest): void; onOpenPlan?(planId: string): void;
}) {
  const text = (zh: string, en: string) => language === 'zh' ? zh : en;
  const [choice, setChoice] = useState<{ others: ReturnType<typeof matchingModelSources>; routes: Plan[]; planId?: string; reviewOnly: boolean } | null>(null);
  const selected = choice?.routes.find(plan => plan.agent_plan_id === choice.planId);
  const canAppend = !selected || selected.desired.mode === 'fixed_model';
  const reviewOnly = review && disabled;
  const reviewingChoice = Boolean(choice?.reviewOnly);
  function create() {
    const others = matchingModelSources(snapshot, model, reviewOnly);
    const routes = matchingModelRoutes(model.upstream_model_id, plans);
    if (!reviewOnly && !others.length && !routes.length) {
      onCreate({ modelId: model.upstream_model_id, bindingIds: [model.binding_id] });
    } else setChoice({ others, routes, planId: routes[0]?.agent_plan_id, reviewOnly });
  }
  function continueWith(includeOthers: boolean) {
    if (disabled || reviewingChoice) return;
    if (selected && !canAppend) { onOpenPlan?.(selected.agent_plan_id); setChoice(null); return; }
    const request = { modelId: model.upstream_model_id, bindingIds: [model.binding_id, ...(includeOthers ? choice?.others.map(item => item.model.binding_id) ?? [] : [])], plan: selected };
    setChoice(null);
    onCreate(request);
  }
  return <div className="model-route-action">
    <button className="btn btn-primary" type="button" disabled={disabled && !review} onClick={create}><UiIcon name="plus" />{reviewOnly ? text('查看路由候选', 'Review routing candidates') : text('创建智能路由', 'Create routing')}</button>
    <Dialog open={!!choice} title={reviewingChoice ? text('路由候选', 'Routing candidates') : selected ? text('已有同名路由', 'A matching route exists') : text('发现同名模型', 'Matching models found')}
      closeLabel={text('关闭创建路由', 'Close route creation')} onClose={() => setChoice(null)}
      footer={<><button className="btn" type="button" onClick={() => setChoice(null)}>{text('取消', 'Cancel')}</button>
        {canAppend && !!choice?.others.length && <button className="btn" type="button" disabled={disabled || reviewingChoice} onClick={() => continueWith(false)}>{selected ? text('仅加入当前模型', 'Add current model only') : text('仅用当前模型', 'Use current model only')}</button>}
        <button className="btn btn-primary" type="button" disabled={disabled || reviewingChoice || (!canAppend && !onOpenPlan)} onClick={() => continueWith(true)}>{!canAppend ? text('查看路由', 'View route') : choice?.others.length ? text('一起加入候选', 'Add together as candidates') : !selected ? text('创建智能路由', 'Create routing') : text('编辑已有路由', 'Edit existing route')}</button></>}>
      <p><strong>{model.upstream_model_id}</strong></p>
      {reviewingChoice && <p className="field-help">{text('可查看匹配的已保存配置；当前无法创建路由。', 'Matching saved configurations are available for review. Route creation is currently unavailable.')}</p>}
      {!!choice?.routes.length && <>
        {!reviewingChoice && <p>{text('可加入已有路由，保存后生效。', 'Add to an existing route, then save to apply.')}</p>}
        <label className="field"><span className="field-label">{text('已有路由', 'Existing route')}</span><select className="input" value={choice.planId} onChange={event => setChoice({ ...choice, planId: event.target.value })}>{choice.routes.map(plan => <option key={plan.agent_plan_id} value={plan.agent_plan_id}>{plan.desired.display_name} · {plan.model_alias}</option>)}</select></label>
      </>}
      {reviewingChoice && !choice?.routes.length && <p className="field-help">{text('当前列表无匹配的已保存路由。', 'No matching saved route in the current list.')}</p>}
      {(canAppend || reviewingChoice) && !!choice?.others.length && <>
        <p>{reviewingChoice ? text('这些已保存的接入包含同一模型 ID。', 'These saved connections contain the same model ID.')
          : text('其他接入点也有这个模型，是否一起加入候选？', 'Other connections offer this model. Add them as candidates too?')}</p>
        <ul className="model-route-matches">{choice.others.map(item => <li key={item.model.binding_id}>{item.source.display_name}</li>)}</ul>
        {!reviewingChoice && <p className="field-help">{selected ? text('保留已有候选顺序，新模型排在后面。', 'Existing candidate order is retained; new models are appended.') : text('当前模型优先，其他接入作为备用。', 'The current model comes first; other connections provide fallback.')}</p>}
      </>}
      {reviewingChoice && !choice?.others.length && <p className="field-help">{text('当前列表中其他接入没有相同的模型 ID。', 'No other connection in the current list has the same model ID.')}</p>}
      {!canAppend && <p className="field-help">{text('这条路由使用其他模式，请在配置页调整候选。', 'This route uses another mode. Adjust its candidates in the configuration page.')}</p>}
    </Dialog>
  </div>;
}
