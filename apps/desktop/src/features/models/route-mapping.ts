import { resolveAssessment } from '../decision-services/native-protocol.ts';
import { isNativeDecision, type Classifier, type Judgment } from '../decision-services/types.ts';
import type { Editor, Plan, Selection } from '../../plan-editor';
import type { ManagementSnapshot } from './types';

export type OpenModel = (sourceId: string, modelRef: string) => void;
export type ModelLink = { sourceId: string; modelRef: string; source: string; upstream: string };

export function modelLinks(sources: ManagementSnapshot['sources']) {
  const counts = new Map<string, number>();
  for (const s of sources) counts.set(s.display_name, (counts.get(s.display_name) ?? 0) + 1);
  const links = new Map<string, ModelLink>();
  for (const s of sources) {
    const source = counts.get(s.display_name)! > 1 ? s.display_name + ' · ' + s.source_id.slice(-8) : s.display_name;
    for (const m of s.models) links.set(m.binding_id, {
      sourceId: s.source_id, modelRef: m.model_ref, upstream: m.upstream_model_id, source,
    });
  }
  return links;
}

export type Copy = (zh: string, en: string) => string;
export function modeLabel(mode: Editor['mode'], t: Copy) {
  return { fixed_model: t('固定模型', 'Fixed model'), smart_saving: t('按难度分流', 'Difficulty routing'),
    free_first: t('免费优先', 'Free first'), custom_branches: t('自定义分支', 'Custom branches') }[mode];
}

// Use only the active strategy. Editors also carry inactive inputs for switching modes.
export function modelGroups(route: Plan | Editor, t: Copy) {
  const live = 'desired' in route;
  const strategy = live ? route.desired.strategy : undefined;
  const group = (label: string, models: Selection[] = []) => ({ label, models });
  const regular = t('常规', 'Regular'), primary = t('主力', 'Primary');
  switch (live ? route.desired.mode : route.mode) {
    case 'custom_branches':
      return (live ? strategy?.routing : route.branch_routing)?.branches.flatMap(b => [
        group(b.name + ' · ' + regular, b.candidates), group(b.name + ' · ' + primary, b.primary_candidates),
      ]) ?? [];
    case 'smart_saving': {
      const s = live ? strategy : route.smart;
      return [group(regular, s?.economy), group(primary, s?.primary)];
    }
    case 'free_first': {
      const s = live ? strategy : route.free;
      return [group(t('免费', 'Free'), s?.candidates), ...(s?.primary_fallback ? [group(primary, s.primary)] : [])];
    }
    default: return [group('', live ? strategy?.candidates : route.candidates)];
  }
}

export function activePlanSelections(plan: Plan) {
  return modelGroups(plan, zh => zh).flatMap(group => group.models);
}

function reasoningLabel(r: Selection['reasoning'], t: Copy) {
  if (!r) return '';
  if (r.kind === 'toggle') return r.enabled ? t('推理开启', 'Reasoning on') : t('推理关闭', 'Reasoning off');
  return r.kind === 'budget' ? r.tokens + ' tokens' : r.profile;
}

function order(route: Plan | Editor, links: Map<string, ModelLink>, t: Copy) {
  return modelGroups(route, t).filter(g => g.models.length).map(g =>
    (g.label ? g.label + ' · ' : '') + g.models.map(m => {
      const link = links.get(m.binding_id);
      return [link ? link.source + ' / ' + link.upstream : m.binding_id, reasoningLabel(m.reasoning, t)].filter(Boolean).join(' · ');
    }).join(' → ')).join('\n');
}

// Compare policy content without rendering classifier configurations or prompts.
function same(a: unknown, b: unknown): boolean {
  if (a === b || (a == null && b == null)) return true;
  if (!a || !b || typeof a !== 'object' || typeof b !== 'object') return false;
  return [...new Set([...Object.keys(a), ...Object.keys(b)])].every(key =>
    same((a as Record<string, unknown>)[key], (b as Record<string, unknown>)[key]));
}

export function routeChanges(plan: Plan | undefined, editor: Editor, alias: string, links: Map<string, ModelLink>, t: Copy) {
  const rows: { label: string; before: string; after: string }[] = [];
  const old = plan?.desired;
  const add = (label: string, a: unknown, b: unknown, changed = !same(a, b)) => {
    if (changed) rows.push({ label, before: String(a ?? '') || '—', after: String(b ?? '') || '—' });
  };
  add(t('对外模型名称（model）', 'Client-facing model name (model)'), plan?.model_alias, alias);
  add(t('路由名称', 'Route name'), old?.display_name, editor.display_name);
  add(t('使用场景', 'Purpose'), old?.purpose ?? '', editor.purpose);
  add(t('策略', 'Strategy'), old && modeLabel(old.mode, t), modeLabel(editor.mode, t));
  const groups = (input: Plan | Editor) => modelGroups(input, t).map(g => [g.label, g.models.map(m => [m.binding_id, m.reasoning])]);
  add(t('候选顺序与推理', 'Candidate order and reasoning'), plan && order(plan, links, t), order(editor, links, t),
    !plan || !same(groups(plan), groups(editor)));
  if (!old) return rows;
  const toggle = (value?: boolean) => value ? t('开', 'On') : t('关', 'Off');
  add(t('跟随请求推理', 'Follow request reasoning'), toggle(old.follow_request_reasoning), toggle(editor.follow_request_reasoning));
  add(t('Worker 委派', 'Worker delegation'), toggle(old.delegation_enabled), toggle(editor.delegation_enabled));
  const limits = { context_window_tokens: t('上下文窗口', 'Context window'), maximum_attempts: t('最多尝试次数', 'Maximum attempts'),
    request_timeout_ms: t('请求超时 (ms)', 'Request timeout (ms)'), attempt_timeout_ms: t('单次超时 (ms)', 'Attempt timeout (ms)'),
    codex_parallel_tool_calls: t('并行工具调用', 'Parallel tool calls') };
  for (const key of Object.keys(limits) as (keyof typeof limits)[]) add(limits[key], old.limits[key], editor.limits[key]);
  const policy = (name: string, a: unknown, b: unknown) => {
    if (!same(a, b)) add(name, t('已发布设置', 'Published settings'), t('已修改，见下方配置', 'Changed, see settings below'));
  };
  policy(t('能力要求', 'Requirements'), old.requirements, editor.requirements);
  policy(t('工作环境', 'Work environment'), old.work, editor.work);
  // Authoring expands the default assessment on read, including legacy implicit defaults.
  const judgment = (value?: Judgment | null, classifier?: Classifier) =>
    value && classifier && isNativeDecision(classifier) ? resolveAssessment(value, true) : undefined;
  if (old.mode === editor.mode && editor.mode === 'smart_saving') {
    policy(t('决策模型', 'Decision model'), old.strategy.classifier, editor.smart.classifier);
    policy(t('判断规则', 'Judgment'), judgment(old.strategy.judgment, old.strategy.classifier),
      judgment(editor.smart.judgment, editor.smart.classifier));
    if (editor.smart.classifier.kind === 'local_rules') {
      policy(t('关键词', 'Keywords'), old.strategy.complex_keywords ?? [], editor.smart.complex_keywords);
    }
  }
  if (old.mode === editor.mode && editor.mode === 'custom_branches') {
    const settings = (r: Editor['branch_routing']) => r && [r.classifier, r.default_branch_id, judgment(r.judgment, r.classifier),
      r.branches.map(b => [b.id, b.name, b.condition, judgment(b.judgment, r.classifier)])];
    policy(t('分支与判断规则', 'Branches and judgment'), settings(old.strategy.routing), settings(editor.branch_routing));
  }
  return rows;
}
