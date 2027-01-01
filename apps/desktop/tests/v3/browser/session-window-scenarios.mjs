const c = () => window.sessionWindow;
const execution = (group = 'regular') => ({ group, candidate_index: 0, policy: { name: 'Smart saving', floor_millis: 500, criteria_digest: null } });
const tick = () => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
const pause = milliseconds => new Promise(resolve => setTimeout(resolve, milliseconds));
const assert = (condition, message) => { if (!condition) throw new Error(message); };
const text = () => document.body.innerText;
const visible = element => Boolean(element && element.getClientRects().length > 0);
const rows = () => [...document.querySelectorAll('.session-item')];
const button = label => [...document.querySelectorAll('button')].find(element => visible(element) && element.textContent.trim() === label);
const reads = view => c().commands.filter(item => item.command === 'observation_read' && item.payload.request?.intent?.view === view);
const queryOf = call => call.payload.request.intent.query;
const deferred = () => { let resolve; let reject; const promise = new Promise((yes, no) => { resolve = yes; reject = no; }); return { promise, resolve, reject }; };
async function until(predicate, label) {
  const deadline = Date.now() + 5000;
  while (!predicate()) {
    if (Date.now() > deadline) throw new Error(`Timed out: ${label}`);
    await new Promise(resolve => setTimeout(resolve, 20));
  }
  await tick();
}
async function fresh(setup = () => {}) {
  c().reset();
  setup(c());
  await tick();
  await until(() => reads('sessions').length > 0, 'initial sessions query');
  await tick();
}
async function type(value) {
  const input = document.querySelector('.session-filters input.input');
  assert(input, 'Search input missing');
  Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set.call(input, value);
  input.dispatchEvent(new Event('input', { bubbles: true }));
  await pause(340);
}
function seedSimple(control, at = Date.now() - 60_000, overrides = {}) {
  control.requests['observation-session/simple'] = [control.makeRequest('observation-session/simple', 0, at, overrides)];
}
function seedLater(control, at) {
  control.requests['observation-session/later'] = [control.makeRequest('observation-session/later', 0, at)];
}
function seedUserText(control, request, textValue) {
  const contentId = `${request.request_id}/user`;
  control.catalog[request.request_id] = [{ content_id: contentId, role: 'user', kind: 'text', state: 'complete', direction: 'request_input', media_type: 'text/plain', message_occurrence_id: '1', message_ordinal: 1, part_ordinal: 1 }];
  control.inputSelections[request.request_id] = { version: 1, evidence: 'native_matched', message_ordinal: 1, source_unverified: true };
  control.texts[contentId] = textValue;
}

const terminalFact = (outcome, fields = {}) => ({
  event_id: 'terminal', sequence: 3, event_kind: 'request_finished', outcome,
  occurred_at_ms: 1, attempt_ordinal: null, native_model: null, input_tokens: null,
  output_tokens: null, cache_read_tokens: null, cache_write_tokens: null,
  reasoning_tokens: null, sensitive_fields_deleted: false, ...fields,
});
const attemptFact = (ordinal, evidence) => terminalFact(null, {
  event_id: `attempt-${ordinal}`, sequence: ordinal, event_kind: 'attempt_finished',
  attempt_ordinal: ordinal, attempt_failure: evidence,
});
async function openFailureRecord(language, outcome, facts) {
  await fresh(control => {
    control.language = language;
    seedSimple(control, Date.now() - 60_000, { outcome, attempted_model_count: outcome === 'postcommit_transport_failed' ? 2 : 0 });
    seedUserText(control, control.requests['observation-session/simple'][0], 'View request results');
    control.views.facts = facts;
  });
  const label = language === 'zh' ? '运行记录' : 'Run record';
  await until(() => button(label) && !button(label).disabled, 'available run record');
  button(label).click();
  await until(() => reads('facts').length > 0 && document.querySelector('.run-inspector'), 'facts request');
  assert(queryOf(reads('facts')[0]).include_failure_evidence === true, 'Run record did not opt into failure evidence');
}
const factValue = label => [...document.querySelectorAll('.run-inspector .fact-kv dt')]
  .find(element => element.textContent === label)?.nextElementSibling?.textContent;

const emptySummary = { models: [], scored_stage_count: 0, unrated_stage_count: 0, session_count: 0, available_revisions: [] };
const openQuality = () => { const disclosure = document.querySelector('.session-model-performance summary'); if (disclosure && !disclosure.parentElement.open) disclosure.click(); };

function qualityScope(query, activeRevision = 1) {
  const revision = query.revision === 'active' ? activeRevision : query.revision === 'all' ? null : query.revision ?? query.plan_revision;
  const suppressed = revision === 1 ? 0 : 3;
  const counts = { executed: 2, complete: 2, meets_floor: 1, partial: 0, awaiting_assessment: 0, unscored: 0, sessions: 1 };
  const branch = { branch_id: 'smart_saving', threshold_millis: 900, full_history: counts, upward_cohort: counts,
    upward_from_ms: query.from_ms, suggestion: { kind: 'keep', missing: ['complete_stages', 'sessions'] },
    replay: { included: 2, excluded_by_reason: {}, recorded_share_at_current: 1, estimate_only: true, thresholds: [] } };
  const trust = { plan_id: query.plan_id, active_revision: activeRevision, revision: query.revision,
    from_ms: query.from_ms, to_ms: query.to_ms, rows: [{ branch_id: 'smart_saving', group: 'regular',
      model_configuration_id: 'model/flash', reasoning_profile_id: 'low', attribution: 'single', executor: null,
      identity_stability: 'pinned', counts, competence_rate: .5, scoring_coverage: 1, execution_share: 1,
      protections: [], availability_relays: 0, duration_p50_ms: null, duration_p90_ms: null, output_tokens_per_second: null }],
    branches: [branch], sessions: [{ session_id: 'observation-session/simple', stages: 2 }], session_total: 1,
    executors: [], announcements: [], cost: { kind: 'unavailable', reason: 'comparison basis not available' } };
  const routing = { plan_id: query.plan_id, session_id: null, plan_revision: query.plan_revision,
    requested_from_ms: query.from_ms, requested_to_ms: query.to_ms, covered_from_ms: query.from_ms, covered_to_ms: query.to_ms,
    coverage: 'complete', scan_limited: false, retained_decisions: 11, known_non_c_decisions: 0,
    legacy_or_unknown_decisions: 0, unknown_scope_decisions: 0, missing_projection_events: 0,
    cohorts: [{ cohort: { protocol: 'system_one_c', scope_id: 'smart_saving', provider: 'fixture', model: 'jev',
      standard: 'default', content_digest: 'sha256:fixture', bundle_digest: 'sha256:fixture' }, counts: {
      c_decisions: 11, requested: 10, unavailable: 0, no_target_omissions: 1, partial_target_omissions: 0,
      inherited: 0, required_question_missing: 0, gate_opportunities: suppressed, suppressed,
      unavailable_per_requested: 0, suppressed_per_opportunity: suppressed ? 1 : null, suppressed_per_c_decision: suppressed / 11 } }] };
  return { trust, page: { samples: [], summary: { ...emptySummary, scored_stage_count: 2, session_count: 1, available_revisions: [2, 1] },
    routing_observations: routing, next_cursor: null } };
}
const versionSelect = () => [...document.querySelectorAll('.plan-quality select')].find(element => element.querySelector('option[value="current"]'));
const selectVersion = async value => { const select = versionSelect(); assert(select, 'Route version selector missing'); select.value = value; select.dispatchEvent(new Event('change', { bubbles: true })); await tick(); };

const scenarios = [
  ['session performance modal pairs active, historical and all-version evidence', async () => {
    let activeRevision = 1;
    await fresh(control => {
      seedSimple(control);
      const request = control.requests['observation-session/simple'][0];
      seedUserText(control, request, 'The actual current question');
      control.views.routing_timeline = () => ({ complete: true, watermark: 'fixture/current', turns: [{
        turn_id: 'turn/current', agent_turn_id: 'turn/current', segment_id: 'stage/current',
        plan_id: 'plan/quality', plan_revision: 1, branch_id: 'smart_saving', model_configuration_id: 'model/flash',
        reasoning_profile_id: 'low', group: 'regular', started_at_ms: request.started_at_ms,
        finished_at_ms: request.started_at_ms + 1, boundary: 'new_user_message', status: 'completed',
        selection: { execution_group: 'regular', simple_probability: 1, simple_threshold_millis: 900, selection_reason: 'simple_task' },
        tool_continuations: 0, relays: [], transitions: [], assessment_state: 'pending', assessment: null,
        competence_floor_millis: 500, protected_turn_ids: [], evidence_partial: false, content_digest: 'fixture',
        requests: [{ request_id: request.request_id, started_at_ms: request.started_at_ms, native_model: 'flash', outcome: 'accepted',
          duration_ms: 1, input_tokens: null, output_tokens: null, cache_read_tokens: null, cache_read_share: null, costs: [] }], cost_by_model: [],
      }] });
      control.views.plan_trust = query => qualityScope(query, activeRevision).trust;
      control.views.plan_quality = query => qualityScope(query, activeRevision).page;
    });
    await until(() => rows().length === 1, 'session performance row');
    rows()[0].click();
    await until(() => button('查看模型表现'), 'actual session timeline performance entry');
    button('查看模型表现').click();
    await until(() => document.querySelector('[role="dialog"] .routing-observations'), 'modal routing evidence');
    const release = () => document.querySelector('[role="dialog"] .trust-release');
    assert(release()?.dataset.releaseState === 'available' && release().textContent.includes('解除 0 次'), 'One-version modal falsely reports a revision mismatch instead of actual zero');
    assert(reads('plan_quality').filter(call => queryOf(call).plan_id === 'plan/quality').every(call => queryOf(call).plan_revision === 1), 'Active modal read all retained revisions');
    activeRevision = 2; c().bumpRefresh();
    await until(() => release()?.dataset.releaseState === 'available' && release().textContent.includes('解除 3 次'), 'refreshed active revision');
    assert(queryOf(reads('plan_quality').at(-1)).plan_revision === 2, 'Active revision change did not reach quality query');
    await selectVersion('1');
    await until(() => release()?.dataset.releaseState === 'available' && release().textContent.includes('解除 0 次'), 'explicit historical revision');
    assert(queryOf(reads('plan_trust').at(-1)).revision === 1 && queryOf(reads('plan_quality').at(-1)).plan_revision === 1, 'Historical reads have different scopes');
    await selectVersion('all');
    await until(() => release()?.dataset.releaseState === 'available' && release().textContent.includes('解除 3 次'), 'explicit retained versions');
    assert(queryOf(reads('plan_trust').at(-1)).revision === 'all' && queryOf(reads('plan_quality').at(-1)).plan_revision === null, 'All-version reads have different scopes');
  }],
  ['known performance revision stays paired and late earlier responses cannot replace it', async () => {
    await fresh(control => {
      seedSimple(control);
      control.views.plan_trust = query => qualityScope(query).trust;
      control.views.plan_quality = query => qualityScope(query).page;
    });
    c().showQualityPlan();
    await until(() => document.querySelector('.trust-release')?.dataset.releaseState === 'available', 'known revision evidence');
    assert(queryOf(reads('plan_trust').at(-1)).revision === 1, 'Known version was paired with a moving active scope');
    const oldTrust = deferred(); let trustQuery;
    c().views.plan_trust = query => { trustQuery = query; return oldTrust.promise; };
    c().bumpRefresh();
    try {
      // Keep one of the two production reader slots free for the replacement.
      await until(() => trustQuery, 'old trust scope read in flight');
      c().views.plan_trust = query => qualityScope(query, 2).trust;
      c().views.plan_quality = query => qualityScope(query, 2).page;
      c().qualityPlanRevision = 2; c().bumpRefresh();
      await until(() => document.querySelector('.trust-release')?.textContent.includes('解除 3 次'), 'new explicit revision');
    } finally { oldTrust.resolve(qualityScope(trustQuery).trust); }
    await tick();
    assert(document.querySelector('.trust-release')?.dataset.releaseState === 'available' && document.querySelector('.trust-release').textContent.includes('解除 3 次'), 'Late older trust scope overwrote paired evidence');
    assert(queryOf(reads('plan_trust').at(-1)).revision === 2 && queryOf(reads('plan_quality').at(-1)).plan_revision === 2, 'Known version refresh drifted');
    const oldQuality = deferred(); let qualityQuery;
    c().views.plan_quality = query => { qualityQuery = query; return oldQuality.promise; };
    c().bumpRefresh();
    try {
      await until(() => qualityQuery, 'old quality scope read in flight');
      c().views.plan_quality = query => qualityScope(query).page;
      c().views.plan_trust = query => qualityScope(query).trust;
      c().qualityPlanRevision = 1; c().bumpRefresh();
      await until(() => document.querySelector('.trust-release')?.dataset.releaseState === 'available' && document.querySelector('.trust-release').textContent.includes('解除 0 次'), 'replacement quality scope');
    } finally { oldQuality.resolve(qualityScope(qualityQuery, 2).page); }
    await tick();
    assert(document.querySelector('.trust-release')?.dataset.releaseState === 'available' && document.querySelector('.trust-release').textContent.includes('解除 0 次'), 'Late older quality scope overwrote paired evidence');
  }],
  ['unresolved performance revision never broadens on lookup failure and retry recovers', async () => {
    let fails = true;
    await fresh(control => {
      seedSimple(control); control.qualityPlanRevision = null;
      control.views.plan_trust = query => { if (fails) throw { code: 'RECOVERY_REQUIRED' }; return qualityScope(query).trust; };
      control.views.plan_quality = query => qualityScope(query).page;
    });
    c().showQualityPlan();
    await until(() => document.querySelector('.plan-quality [data-error-code="RECOVERY_REQUIRED"]'), 'active-version lookup error');
    assert(!reads('plan_quality').some(call => queryOf(call).plan_id === 'plan/quality'), 'Unknown active version silently broadened to all retained data');
    assert(!document.querySelector('.trust-release[data-release-state="available"]'), 'Unknown evidence became zero');
    fails = false;
    document.querySelector('.plan-quality [data-error-code="RECOVERY_REQUIRED"] button').click();
    await until(() => document.querySelector('.trust-release')?.dataset.releaseState === 'available', 'lookup retry without remount');
    assert(document.querySelector('.trust-release').textContent.includes('解除 0 次') && queryOf(reads('plan_quality').at(-1)).plan_revision === 1, 'Recovered active scope failed to show actual zero');
  }],
  ['supported Agent names appear in both the session list and selected heading', async () => {
    const agents = [
      ['codex', 'Codex'], ['claude', 'Claude Code'], ['dsh', 'DeepSeek Harness'],
      ['pi', 'Pi'], ['qoder', 'Qoder'], ['hermes', 'Hermes'], ['opencode', 'OpenCode'],
      ['unknown', null], [null, null],
    ];
    for (const language of ['zh', 'en']) for (const [family, name] of agents) {
      const expected = name ?? (family
        ? language === 'zh' ? '本机 Agent' : 'Local Agent'
        : language === 'zh' ? '未关联 Agent' : 'Unlinked Agent');
      await fresh(control => {
        control.language = language;
        seedSimple(control);
        control.views.sessions = query => {
          const page = control.defaultRead('sessions', query);
          return { ...page, sessions: page.sessions.map(row => ({ ...row,
            agent_id: family ? `agent_${family}_default` : '',
          })) };
        };
      });
      await until(() => rows().length === 1, `${language} ${family} session row`);
      assert(rows()[0].textContent.includes(expected), `${language} ${family} list lacks ${expected}`);
      rows()[0].click();
      await until(() => document.querySelector('.transcript-head p'), 'selected session heading');
      assert(document.querySelector('.transcript-head p').textContent.includes(expected),
        `${language} ${family} heading lacks ${expected}`);
    }
  }],
  ['verified delegated executors appear without inventing a managed Agent association', async () => {
    const executors = [['codex', 'Codex'], ['claude', 'Claude Code'], ['dsh', 'DeepSeek Harness'],
      ['pi', 'Pi'], ['qoder', 'Qoder'], ['opencode', 'OpenCode'], ['future', null], [undefined, null]];
    for (const language of ['zh', 'en']) for (const [executor, name] of executors) {
      const expected = name ? language === 'zh' ? `${name}（委派执行）` : `${name} (delegated)`
        : language === 'zh' ? '委派执行器未确认' : 'Delegated executor unknown';
      await fresh(control => {
        control.language = language;
        control.homeExecutors['observation-session/simple'] = executor ?? null;
        seedSimple(control);
        control.views.sessions = query => {
          const page = control.defaultRead('sessions', query);
          return { ...page, sessions: page.sessions.map(row => ({ ...row, agent_id: '', executor, correlation_kind: 'verified_worker' })) };
        };
      });
      await until(() => rows().length === 1, 'delegated session');
      assert(rows()[0].innerText.includes(expected), `${language} ${executor} executor is hidden as an unlinked Agent`);
      rows()[0].click();
      await until(() => document.querySelector('.transcript-head p'), 'delegated session heading');
      assert(document.querySelector('.transcript-head p').textContent.includes(expected), 'Heading lost the verified executor');
      c().showHome();
      await until(() => document.querySelector('.v3-recent .row-meta')?.textContent.includes(expected), 'Home retains and localizes the executor');
    }
  }],
  ['replayed history keeps attribution while reading skips hidden response pages', async () => {
    await fresh(control => {
      seedSimple(control, Date.now() - 60_000, { final_native_model: 'glm-5.3', within_request_fallback: true });
      const request = control.requests['observation-session/simple'][0];
      const content = (id, role, direction, kind = 'text') => ({ content_id: id, role, direction, kind, state: 'complete', media_type: 'text/plain', message_occurrence_id: id });
      control.catalog[request.request_id] = [
        content('earlier-user', 'user', 'request_input'),
        content('earlier-answer', 'assistant', 'request_input'),
        content('current-user', 'user', 'request_input'),
      ];
      Object.assign(control.texts, {
        'earlier-user': 'Create a draft.', 'earlier-answer': 'DRAFT_ONLY from a previous model.',
        'current-user': 'Verify the draft.', 'current-answer': 'VERIFIED_COMPLETE from this request.',
      });
      control.views.catalog = query => {
        if (query.cursor === 'delivered-response') return {
          contents: [content('private-thought', 'assistant', 'response_delivered', 'reasoning_delta')],
          transcript_roots: [], roots_partial: false, next_cursor: 'response-block',
        };
        if (query.cursor === 'response-block') return {
          contents: [content('stream-control', 'assistant', 'response_delivered', 'content_block_started')],
          transcript_roots: [], roots_partial: false, next_cursor: 'actual-response',
        };
        return {
          contents: query.cursor ? [content('current-answer', 'assistant', 'response_delivered')] : control.catalog[request.request_id],
          transcript_roots: [], roots_partial: false, next_cursor: query.cursor ? null : 'delivered-response',
        };
      };
    });
    await until(() => rows().length === 1, 'session with replayed history');
    rows()[0].click();
    const historical = () => [...document.querySelectorAll('.message')].find(element => element.textContent.includes('DRAFT_ONLY'));
    await until(() => historical(), 'historical assistant response');
    assert(!historical().querySelector('.message-role .badge'), 'Replayed history was signed by the current model');
    assert(!document.querySelector('.switch-marker'), 'Fallback marker was attached to historical input');
    button('继续读取').click();
    const delivered = () => [...document.querySelectorAll('.message')].find(element => element.textContent.includes('VERIFIED_COMPLETE'));
    await until(() => delivered()?.querySelector('.message-role .badge')?.textContent === 'glm-5.3', 'actual delivered response model');
    assert(!historical().querySelector('.message-role .badge'), 'Loading the current response relabeled old history');
    assert(document.querySelector('.switch-marker')?.nextElementSibling === delivered(), 'Fallback marker is not attached to the delivered response');
    assert(!reads('content').some(call => ['private-thought', 'stream-control'].includes(queryOf(call).content_id)), 'Hidden-only page content was unnecessarily read');
  }],
  ['session completeness survives a successful first-title preview and refreshes after recovery', async () => {
    const session = 'observation-session/completeness';
    let completeness = 'partial';
    await fresh(control => {
      control.requests[session] = [control.makeRequest(session, 0, Date.now() - 2000), control.makeRequest(session, 1, Date.now() - 1000)];
      const first = control.requests[session][0].request_id;
      control.catalog[first] = [{ content_id: 'first-title', role: 'user', kind: 'text', state: 'complete', direction: 'request_input', media_type: 'text/plain', message_occurrence_id: 'first' }];
      control.texts['first-title'] = 'The first prompt was saved';
      control.views.sessions = query => {
        const page = control.defaultRead('sessions', query);
        return { ...page, sessions: page.sessions.map(row => ({ ...row, content_completeness: completeness })) };
      };
    });
    await until(() => rows()[0]?.textContent.includes('The first prompt was saved'), 'completed first-title preview');
    assert(rows()[0].textContent.includes('已采集正文不完整'), 'A complete first preview erased a later request gap');
    completeness = 'complete'; c().bumpRefresh();
    await until(() => rows()[0] && !rows()[0].textContent.includes('已采集正文不完整'), 'recovered authoritative summary');
  }],
  ['pending indexes and complete empty searches have distinct outcomes', async () => {
    await fresh(control => {
      seedSimple(control);
      control.views.session_search = query => ({ hits: [], next_cursor: null, index_partial: query.keyword !== 'settled' });
    });
    await type('pending');
    await until(() => text().includes('部分正文暂不可搜索'), 'pending-index outcome');
    assert(text().includes('尚未找到匹配') && !text().includes('没有匹配的会话'), 'An index gap was reported as complete empty');
    assert(!button('加载更多结果'), 'Pending indexing exposed a scan-window action');
    await type('settled');
    await until(() => text().includes('没有匹配的会话'), 'complete empty search');
  }],
  ['a stale search continuation rebuilds the pinned range and keeps the selected match', async () => {
    const [removed, kept, added, later] = ['removed', 'kept', 'added', 'later'].map(id => ({
      session_id: `observation-session/${id}`, request_id: `request/${id}/0`, content_id: id, original_text_offset: 0,
    }));
    const stalePage = deferred(), rebuilding = deferred();
    let stale = false;
    await fresh(control => {
      for (const hit of [removed, kept, added, later]) {
        control.requests[hit.session_id] = [control.makeRequest(hit.session_id, 0, Date.now() - 60_000)];
        control.texts[hit.content_id] = hit.content_id;
      }
      control.views.session_search = query => {
        if (query.cursor === 'stale-cursor') {
          stale = true;
          return stalePage.promise;
        }
        if (query.cursor === 'new-cursor') return { hits: [later], next_cursor: null, index_partial: false };
        if (stale) return rebuilding.promise;
        return { hits: [removed, kept], next_cursor: 'stale-cursor', index_partial: false };
      };
    });
    await type('needle');
    await until(() => button('加载更多结果'), 'first matching session');
    rows()[0].click();
    await until(() => rows()[0]?.getAttribute('aria-current') === 'page', 'first selected match');
    try {
      button('加载更多结果').click();
      await until(() => stale, 'continuation held');
      rows()[1].click();
      await until(() => rows()[1]?.getAttribute('aria-current') === 'page', 'new selection while continuation is pending');
      stalePage.reject({ source: 'backend', envelope: { error: { code: 'CHANGE_PREVIEW_STALE', retryable: false } } });
      await until(() => document.querySelector('[data-error-code]') || reads('session_search').length >= 3, 'automatic first-page rebuild');
      assert(!document.querySelector('[data-error-code]'), 'Stale continuation required manual Retry');
      assert(rows().length === 0 && !button('加载更多结果'), 'Invalidated results or cursor remained visible');
    } finally {
      stalePage.resolve({ hits: [], next_cursor: null, index_partial: false });
      rebuilding.resolve({ hits: [kept, added], next_cursor: 'new-cursor', index_partial: false });
    }
    await until(() => rows().length === 3 && rows()[2].textContent.includes('later'), 'replacement pages visible');
    assert(!rows().some(row => row.textContent.includes('removed')), 'The old generation was appended');
    assert(rows()[0].getAttribute('aria-current') === 'page', 'Rebuilding discarded the valid selection');
    const queries = reads('session_search').map(queryOf);
    assert(queries.map(query => query.cursor).join(',') === ',stale-cursor,,new-cursor', 'Unexpected cursor replay');
    assert(queries.every(query => query.keyword === 'needle' && query.from_ms === queries[0].from_ms && query.to_ms === queries[0].to_ms), 'Rebuilding changed the query range');
  }],
  ['body continuation rebuilds chunks at the same anchor without mixing generations', async () => {
    const freshBody = deferred();
    let rebuilding = false;
    await fresh(control => {
      seedSimple(control);
      control.catalog['request/simple/0'] = [{ content_id: 'paged-body', role: 'assistant', kind: 'text', state: 'complete', direction: 'response_delivered', media_type: 'text/plain', message_occurrence_id: 'response' }];
      const page = (text, offset, next_cursor) => ({ state: 'complete', chunks: [{ text, original_byte_offset: offset }], next_cursor });
      control.views.content = query => {
        assert(query.content_id === 'paged-body' && query.anchor_offset === null, 'Body query changed identity or anchor');
        if (query.cursor === 'old-body') { rebuilding = true; throw { code: 'CHANGE_PREVIEW_STALE' }; }
        if (query.cursor === 'new-body') return page(' second chunk', 15, null);
        return rebuilding ? freshBody.promise : page('Old body first chunk', 0, 'old-body');
      };
    });
    await until(() => text().includes('Old body first chunk') && button('继续读取'), 'first body chunk');
    try {
      button('继续读取').click();
      await until(() => rebuilding && document.querySelector('[data-observation-recovery="rebuilding"]'), 'body scope rebuilding');
      assert(!text().includes('Old body first chunk'), 'Invalidated body remained visible');
    } finally {
      freshBody.resolve({ state: 'complete', chunks: [{ text: 'Fresh body with', original_byte_offset: 0 }], next_cursor: 'new-body' });
    }
    await until(() => text().includes('Fresh body with second chunk'), 'body reassembled');
    assert(!text().includes('Old body first chunk'), 'A stale chunk returned after rebuild');
    assert(reads('content').map(call => queryOf(call).cursor).join(',') === ',old-body,,new-body', 'Unexpected body continuation reads');
  }],
  ['a recovering structured response reports loading before it has a visible message', async () => {
    let attempts = 0;
    await fresh(control => {
      seedSimple(control);
      control.catalog['request/simple/0'] = [{
        content_id: 'structured-answer', role: 'assistant', kind: 'text_delta', state: 'complete', direction: 'response_delivered',
        media_type: 'application/vnd.hiroute.model-stream-event+json;version=1', message_occurrence_id: 'response',
      }];
      control.views.content = () => {
        if (++attempts < 3) throw { code: 'OBSERVATION_UNAVAILABLE', retryable: true,
          details_schema: 'hiroute.observation.read-failure/v1', observation_read: { reason: 'reader_busy', retry_after_ms: 100 } };
        return { state: 'available', chunks: [{ text: JSON.stringify({ schema_version: 'hiroute.model-stream-event/v1', sequence: 1,
          event: { kind: 'text_delta', index: 0, text: 'Structured response recovered' } }), original_byte_offset: 0 }], next_cursor: null };
      };
    });
    await until(() => document.querySelector('.transcript-body [data-observation-recovery="retrying"]'), 'structured body has a visible recovery status');
    assert(!document.querySelector('.transcript-body [role="alert"]'), 'Transient structured read displayed an error');
    await until(() => text().includes('Structured response recovered'), 'structured response body');
    assert(attempts === 3 && !document.querySelector('.transcript-body [data-observation-recovery]'), 'The body did not complete its recovery');
  }],
  ['content invalidation masks a visible body and discards a pending continuation', async () => {
    const lateBody = deferred();
    let deleted = false;
    await fresh(control => {
      seedSimple(control);
      control.views.catalog = () => ({
        contents: [{ content_id: 'removed-body', role: 'assistant', kind: 'text', state: 'complete', direction: 'response_delivered', media_type: 'text/plain', message_occurrence_id: 'response' }],
        transcript_roots: [], roots_partial: false, next_cursor: null,
      });
      control.views.content = query => {
        if (query.cursor) return lateBody.promise;
        if (deleted) throw { source: 'backend', envelope: { error: { code: 'RESOURCE_NOT_FOUND', retryable: false } } };
        return { state: 'complete', chunks: [{ text: 'Cleared body must stay hidden', original_byte_offset: 0 }], next_cursor: 'pending-page' };
      };
    });
    await until(() => text().includes('Cleared body must stay hidden') && button('继续读取'), 'body before cleanup');
    button('继续读取').click();
    await until(() => reads('content').some(call => queryOf(call).cursor === 'pending-page'), 'continuation held');
    try {
      deleted = true;
      window.dispatchEvent(new Event('hiroute-content-invalidated'));
      await tick();
      assert(!text().includes('Cleared body must stay hidden'), 'Cleanup left the old body visible until the IPC returned');
    } finally {
      lateBody.resolve({ state: 'complete', chunks: [{ text: 'Stale continuation text', original_byte_offset: 29 }], next_cursor: null });
    }
    await until(() => document.querySelector('.transcript-body [data-error-code="RESOURCE_NOT_FOUND"]'), 'the former body is unavailable');
    assert(!text().includes('Cleared body must stay hidden') && !text().includes('Stale continuation text'), 'A deleted body was restored');
    assert(!button('继续读取'), 'The deleted body could still page');
    const count = reads('content').length;
    await pause(450);
    assert(reads('content').length === count, 'A missing body kept retrying');
  }],
  ['a rebuilt catalog cancels ancestry from the obsolete catalog', async () => {
    const oldAncestry = deferred();
    let stale = false;
    await fresh(control => {
      seedSimple(control);
      const item = { content_id: 'catalog-part', role: 'assistant', kind: 'text', state: 'complete', direction: 'response_delivered', media_type: 'text/plain', message_occurrence_id: 'response' };
      control.texts[item.content_id] = 'Visible catalog part';
      control.views.catalog = query => {
        if (query.limit !== 20) return { contents: [item], next_cursor: null };
        if (query.cursor === 'old-catalog') { stale = true; throw { code: 'CHANGE_PREVIEW_STALE' }; }
        if (query.cursor === 'new-catalog') return { contents: [], transcript_roots: [], roots_partial: false, next_cursor: null };
        return { contents: [item], transcript_roots: [stale ? 'new-root' : 'old-root'], roots_partial: false, next_cursor: stale ? 'new-catalog' : 'old-catalog' };
      };
      control.views.ancestry = query => query.transcript_root === 'old-root' ? oldAncestry.promise : { roots: [], gap: null };
    });
    try {
      await until(() => reads('ancestry').some(call => queryOf(call).transcript_root === 'old-root') && button('继续读取'), 'first catalog and pending ancestry');
      button('继续读取').click();
      await until(() => reads('ancestry').some(call => queryOf(call).transcript_root === 'new-root'), 'rebuilt catalog ancestry');
      oldAncestry.reject({ code: 'OBSERVATION_UNAVAILABLE', details_schema: 'hiroute.observation.read-failure/v1', retryable: true, observation_read: { reason: 'reader_busy', retry_after_ms: 100 } });
      await pause(450);
      assert(reads('ancestry').filter(call => queryOf(call).transcript_root === 'old-root').length === 1, 'Rebuilt catalog left an old ancestry retry running');
    } finally { oldAncestry.resolve({ roots: [], gap: null }); }
  }],
  ['keyword edits withdraw old results immediately and ignore delayed pages', async () => {
    const slow = deferred();
    const hit = { session_id: 'observation-session/simple', request_id: 'request/simple/0', content_id: 'old-match', original_text_offset: 0 };
    await fresh(control => {
      seedSimple(control); control.texts['old-match'] = 'old needle';
      control.views.session_search = query => query.cursor ? slow.promise : query.keyword === 'old'
        ? { hits: [hit], next_cursor: 'old-page', index_partial: false }
        : { hits: [], next_cursor: null, index_partial: false };
    });
    await type('old'); await until(() => button('加载更多结果'), 'old results');
    button('加载更多结果').click(); await until(() => reads('session_search').length === 2, 'delayed continuation');
    const input = document.querySelector('.session-filters input.input');
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set.call(input, 'new');
    input.dispatchEvent(new Event('input', { bubbles: true })); await tick();
    assert(!button('加载更多结果') && rows().length === 0, 'An edited keyword retained old cursor/results');
    slow.resolve({ hits: [hit], next_cursor: 'old-next', index_partial: true });
    await until(() => reads('session_search').length === 3 && text().includes('没有匹配的会话'), 'new complete search');
    assert(rows().length === 0 && !button('加载更多结果') && !text().includes('部分正文暂不可搜索'), 'The delayed page contaminated the new keyword');
  }],
  ['live pages merge a repeated session once', async () => {
    const hit = { session_id: 'observation-session/simple', request_id: 'request/simple/0', content_id: 'match', original_text_offset: 0 };
    await fresh(control => {
      seedSimple(control); control.texts.match = 'needle';
      control.views.session_search = query => ({ hits: [hit], next_cursor: query.cursor ? null : 'next', index_partial: false });
    });
    await type('needle'); await until(() => button('加载更多结果'), 'first session');
    button('加载更多结果').click(); await until(() => reads('session_search').length === 2 && !button('加载更多结果'), 'last session page');
    assert(rows().length === 1, 'A session appeared more than once after live continuation');
  }],
  ['clearing search resumes automatic selection after an invalidated detail read', async () => {
    for (const searchFails of [false, true]) {
      const slow = deferred();
      let delayedQuery;
      let hold = true;
      await fresh(control => {
        seedSimple(control);
        const request = control.requests['observation-session/simple'][0];
        seedUserText(control, request, 'Recovered automatically after clearing search');
        control.views.timeline = query => {
          if (hold && Object.hasOwn(query, 'request_id')) { delayedQuery = query; return slow.promise; }
          return control.defaultRead('timeline', query);
        };
        control.views.session_search = () => {
          if (searchFails) throw { code: 'DAEMON_UNAVAILABLE' };
          return { hits: [], next_cursor: null, index_partial: false };
        };
      });
      await until(() => delayedQuery && document.querySelector('.session-detail'), 'in-flight detail read');
      await type('new');
      await until(() => searchFails ? document.querySelector('.session-master [role="alert"]') : text().includes('没有匹配的会话'), 'search outcome');
      hold = false; slow.resolve(c().defaultRead('timeline', delayedQuery)); await tick();
      assert(!document.querySelector('.session-detail'), 'An invalidated detail read restored the old selection');
      await type('');
      await until(() => document.querySelector('.session-detail') && text().includes('Recovered automatically after clearing search'), 'automatic selection after clearing search');
      assert(!document.querySelector('[aria-label="清理此会话"]').disabled, 'The invalidated read left the detail busy');
    }
  }],
  ['a quick filter change cancels the queued keyword query', async () => {
    const hit = { session_id: 'observation-session/simple', request_id: 'request/simple/0', content_id: 'match', original_text_offset: 0 };
    await fresh(control => {
      seedSimple(control, Date.now() - 1000, { within_request_fallback: true });
      control.texts.match = 'needle';
      control.views.session_search = query => ({ hits: query.only_model_switch ? [hit] : [], next_cursor: null, index_partial: false });
    });
    const input = document.querySelector('.session-filters input.input');
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set.call(input, 'needle');
    input.dispatchEvent(new Event('input', { bubbles: true })); await tick();
    button('发生过请求内回退').click();
    await until(() => reads('session_search').length > 0 && rows().length === 1, 'immediate filtered search');
    await pause(340);
    assert(reads('session_search').every(call => queryOf(call).only_model_switch === true), 'A queued query restored the previous filter');
    assert(button('发生过请求内回退').getAttribute('aria-pressed') === 'true' && rows().length === 1, 'The selected filter disagreed with the displayed results');
  }],
  ['switching from a filtered 21-stage session resets the filter for a two-stage session', async () => {
    const largeSession = 'observation-session/low-21';
    const smallSession = 'observation-session/high-2';
    const at = Date.now() - 60_000;
    const stages = (session, count) => Array.from({ length: count }, (_, index) => ({
      segment_id: `${session}/stage/${index}`, session_id: session, plan_id: 'plan/quality', plan_revision: 1,
      selected_branch_id: 'smart_saving', executed_branch_id: 'smart_saving', branch_execution: execution(), attribution: 'single',
      native_model: 'qwen3.8-flash', reasoning_profile_id: 'low',
      first_turn_ordinal: index + 1, last_observed_turn_ordinal: index + 1, first_at_ms: at, last_at_ms: at,
      history_partial: false, execution_evidence_available: false,
      assessment: { score: session === largeSession && index === 0 ? .4 : .9, partial: false, target_from_ordinal: index + 1, target_through_ordinal: index + 1, evidence_available: false },
    }));
    await fresh(control => {
      control.requests[largeSession] = [control.makeRequest(largeSession, 0, at + 1)];
      control.requests[smallSession] = [control.makeRequest(smallSession, 0, at)];
      control.views.plan_quality = query => {
        const all = stages(query.session_id, query.session_id === largeSession ? 21 : 2);
        const matched = query.competence === 'below_floor' ? all.filter(stage => stage.assessment.score < .5) : all;
        return { samples: matched.slice(0, 20), summary: { ...emptySummary, scored_stage_count: all.length }, next_cursor: matched.length > 20 ? 'page/two' : null };
      };
    });
    await until(() => rows().length === 2, 'two sessions');
    rows()[0].click(); openQuality();
    await until(() => document.querySelectorAll('.quality-row').length === 20 && document.querySelector('.quality-score-filter'), 'large session first page');
    const filter = document.querySelector('.quality-score-filter');
    filter.value = 'low'; filter.dispatchEvent(new Event('change', { bubbles: true }));
    await until(() => document.querySelectorAll('.quality-row').length === 1, 'low stage filter');
    const beforeRefresh = reads('plan_quality').length;
    document.querySelector('.quality-refresh').click();
    await until(() => reads('plan_quality').length > beforeRefresh && document.querySelectorAll('.quality-row').length === 1, 'same-session filtered refresh');
    assert(queryOf(reads('plan_quality').at(-1)).competence === 'below_floor', 'Same-session refresh cleared the score filter');
    rows()[1].click();
    await until(() => reads('plan_quality').some(call => queryOf(call).session_id === smallSession) && !document.querySelector('.quality-refresh').disabled, 'small session loaded');
    const smallReads = reads('plan_quality').filter(call => queryOf(call).session_id === smallSession);
    assert(smallReads.every(call => queryOf(call).competence == null), 'The new session inherited the previous low-score filter');
    assert(document.querySelectorAll('.quality-row').length === 2, 'The new session hid its two high-score stages');
    assert([...document.querySelectorAll('.quality-score strong')].every(element => element.textContent === '0.90 / 1'), 'The new session displayed stages from the previous session');
    assert(!document.querySelector('.quality-more'), 'The new session inherited the previous pagination');
  }],
  ['plan competence stays full-scope while exact model stages are filtered and paged', async () => {
    const identity = { plan_revision: 1, selected_branch_id: null, executed_branch_id: 'smart_saving', group: 'regular', candidate_index: 0, model_configuration_id: 'model/runtime-fallback/recorded-qwen', profile_digest: 'sha256/profile-low', attribution: 'single' };
    const stats = {
      models: [{ execution: identity, native_model: 'qwen3.8-flash', reasoning_profile_id: 'low', scored_stage_count: 25, unrated_stage_count: 1, average_score: .492 }],
      scored_stage_count: 25, unrated_stage_count: 1, session_count: 2, available_revisions: [2, 1],
    };
    const stage = index => ({
      segment_id: 'bulk/' + index, session_id: 'session/bulk', plan_id: 'plan/quality', plan_revision: 1,
      selected_branch_id: 'smart_saving', executed_branch_id: 'smart_saving', branch_execution: execution(),
      model_configuration_id: identity.model_configuration_id, profile_digest: identity.profile_digest,
      native_model: 'qwen3.8-flash', reasoning_profile_id: 'low', attribution: 'single',
      first_turn_ordinal: index + 1, last_observed_turn_ordinal: index + 1,
      first_at_ms: Date.now() - 60000, last_at_ms: Date.now() - 60000,
      history_partial: false, execution_evidence_available: false,
      assessment: index === 25 ? null : { score: index === 0 ? 0 : .5, target_from_ordinal: index + 1, target_through_ordinal: index + 1, partial: false, evidence_available: false },
    });
    await fresh(control => {
      seedSimple(control);
      control.qualityModels = [
        { plan_revision: 1, model_configuration_id: 'model/qwen', display_name: 'Qwen Flash', reasoning_profile_id: 'low', branch_id: 'smart_saving', group: 'regular', candidate_index: 0 },
        { plan_revision: 1, model_configuration_id: 'model/unused', display_name: 'Unused model', reasoning_profile_id: 'high', branch_id: 'smart_saving', group: 'primary', candidate_index: 0 },
      ];
      control.views.plan_quality = query => ({
        summary: stats,
        samples: query.unrated_only ? [stage(25)] : query.competence === 'below_floor' ? [stage(0)]
          : Array.from({ length: query.cursor ? 6 : 20 }, (_, index) => stage(index + (query.cursor ? 20 : 0))),
        next_cursor: query.unrated_only || query.competence || query.cursor ? null : 'page/two',
      });
    });
    c().showQualityPlan();
    await until(() => document.querySelector('.quality-model-average strong')?.textContent.includes('0.49'), 'full-scope mean');
    const modelRows = [...document.querySelectorAll('.quality-model-row')];
    assert(modelRows.length === 2 && modelRows[0].innerText.includes('Qwen Flash'), 'A refreshed source created a duplicate empty candidate row');
    assert(modelRows[0].innerText.includes('25 完整评分') && modelRows[0].innerText.includes('1 未完整评分'), 'Full-scope sample counts disappeared');
    assert(modelRows[1].innerText.includes('暂无记录') && !modelRows[1].innerText.includes('0.00'), 'Unused candidate was assigned a zero score');
    assert(!document.querySelector('.quality-row'), 'The overview starts with a long stage list');
    modelRows[0].querySelector('button').click();
    await until(() => document.querySelectorAll('.quality-row').length === 20, 'first stage page');
    const first = queryOf(reads('plan_quality').at(-1));
    assert(JSON.stringify(first.execution) === JSON.stringify(identity), 'Drill-down did not send the complete actual execution identity');
    button('加载更多阶段').click();
    await until(() => document.querySelectorAll('.quality-row').length === 26, 'second stage page');
    const second = queryOf(reads('plan_quality').at(-1));
    assert(first.from_ms === second.from_ms && first.to_ms === second.to_ms, 'Stage pagination changed the summary window');
    const select = document.querySelector('.quality-score-filter');
    assert(select.querySelector('option[value="unrated"]').textContent === '未完整评分', 'The incomplete filter implies that partial scores are missing');
    select.value = 'low'; select.dispatchEvent(new Event('change', { bubbles: true }));
    await until(() => document.querySelectorAll('.quality-row').length === 1 && document.querySelector('.quality-score strong')?.textContent === '0.00 / 1', 'zero score remains scored');
    assert(document.querySelector('.quality-model-average strong').textContent.includes('0.49'), 'Low-score filtering recomputed the mean');
    select.value = 'unrated'; select.dispatchEvent(new Event('change', { bubbles: true }));
    await until(() => document.querySelector('.quality-score strong')?.textContent === '未评分', 'unrated stage filter');
    assert(document.querySelector('.quality-model-average strong').textContent.includes('0.49'), 'Unrated filtering erased the mean');
    document.querySelector('[data-model-configuration="model/unused"] .quality-view-stages').click();
    await until(() => document.querySelector('.quality-stage-section') && document.querySelectorAll('.quality-row').length === 0, 'unused candidate has no execution stages');
    const beforeUnusedRefresh = reads('plan_quality').length;
    button('刷新').click();
    await until(() => reads('plan_quality').length > beforeUnusedRefresh && document.querySelector('.quality-model-average strong')?.textContent.includes('0.49'), 'refresh of unused candidate retains full-scope summary');
    assert(!document.querySelector('.quality-row') && !document.querySelector('.quality-more'), 'Unused candidate displayed another model’s stages or pagination');
    assert(document.querySelector('[data-model-configuration="model/qwen"]').innerText.includes('25 完整评分'), 'Unused candidate refresh erased the other model’s counts');
    const beforeUnusedReentry = reads('plan_quality').length;
    c().showHome(); await tick(); c().showQualityPlan();
    await until(() => reads('plan_quality').length > beforeUnusedReentry && document.querySelector('.quality-model-average strong')?.textContent.includes('0.49'), 're-entry with unused candidate retains full-scope summary');
    assert(!document.querySelector('.quality-row'), 'Unused candidate re-entry displayed another model’s stages');
    const version = [...document.querySelectorAll('select')].find(element => element.querySelector('option[value="2"]'));
    assert(version, 'Available retained revision cannot be selected');
    version.value = '2'; version.dispatchEvent(new Event('change', { bubbles: true }));
    await until(() => queryOf(reads('plan_quality').at(-1)).plan_revision === 2, 'exact retained revision');
    assert(!queryOf(reads('plan_quality').at(-1)).execution && !queryOf(reads('plan_quality').at(-1)).unrated_only, 'Revision change retained an incompatible detail filter');
  }],
  ['quality refresh and re-entry pick up assessments and reject stale results', async () => {
    let score = null;
    const page = () => ({
      samples: [{
        segment_id: 'stage/refresh', session_id: 'observation-session/simple', plan_id: 'plan/quality', plan_revision: 1,
        selected_branch_id: 'smart_saving', executed_branch_id: 'smart_saving', branch_execution: execution('primary'), attribution: 'single',
        native_model: 'gpt-6-astra', reasoning_profile_id: 'high',
        first_turn_ordinal: 1, last_observed_turn_ordinal: 1, first_at_ms: Date.now() - 60000, last_at_ms: Date.now() - 60000,
        history_partial: false, execution_evidence_available: false,
        assessment: score == null ? null : { score, partial: false, target_from_ordinal: 1, target_through_ordinal: 1, evidence_available: false },
      }],
      summary: { ...emptySummary, scored_stage_count: score == null ? 0 : 1, unrated_stage_count: score == null ? 1 : 0 },
      next_cursor: null,
    });
    await fresh(control => { seedSimple(control); control.views.plan_quality = page; });
    await until(() => rows().length === 1, 'refresh session');
    rows()[0].click(); openQuality();
    await until(() => document.querySelector('.quality-score strong')?.textContent === '未评分', 'initial unrated stage');
    const initial = queryOf(reads('plan_quality').at(-1));
    score = .78; c().bumpRefresh();
    await until(() => document.querySelector('.quality-score strong')?.textContent === '0.78 / 1', 'new assessment after refresh');
    assert(queryOf(reads('plan_quality').at(-1)).to_ms > initial.to_ms, 'Quality refresh reused a stale upper bound');
    const slow = deferred(); const before = reads('plan_quality').length;
    c().views.plan_quality = () => slow.promise; c().bumpRefresh();
    await until(() => reads('plan_quality').length > before, 'slow assessment query');
    c().views.plan_quality = page; score = .9; c().bumpRefresh();
    await until(() => document.querySelector('.quality-score strong')?.textContent === '0.90 / 1', 'latest assessment query');
    score = .1; slow.resolve(page()); await tick();
    assert(document.querySelector('.quality-score strong')?.textContent === '0.90 / 1', 'An older assessment overwrote a newer result');
    c().showHome(); await tick(); score = .95; c().showSessions();
    await until(() => document.querySelector('.quality-score strong')?.textContent === '0.95 / 1', 'fresh assessment after page re-entry');
  }],
  ['quality assessment coverage distinguishes unrated partial and complete scores', async () => {
    const at = Math.floor(Date.now() / 86_400_000) * 86_400_000;
    await fresh(control => {
      seedSimple(control, at);
      const stages = [
        ['partial', { score: .68, partial: true, target_from_ordinal: 1, target_through_ordinal: 4 }],
        ['unrated', null],
        ['complete', { score: 0, partial: false, target_from_ordinal: 1, target_through_ordinal: 5 }],
        ['evidence', { score: .485, partial: true, target_from_ordinal: 1, target_through_ordinal: 5 }],
      ];
      control.views.plan_quality = () => ({
        samples: stages.map(([name, assessment]) => ({
          segment_id: `stage/coverage/${name}`, session_id: 'observation-session/simple',
          plan_id: 'plan/quality', plan_revision: 1, native_model: 'synthetic-flash',
          attribution: 'single', selected_branch_id: 'smart_saving', executed_branch_id: 'smart_saving',
          selection: { execution_group: 'regular', simple_probability: .95, simple_threshold_millis: 500, selection_reason: 'simple_task',
            routing_observation: { protocol: 'hiroute.system-one-c/v4', content_digest: 'sha256:fixture', bundle_digest: 'sha256:fixture',
              provider: 'fixture', model: 'synthetic-decider', standard: 'default', target_segment: 'segment-' + 'a'.repeat(64),
              target_complete: false, eligibility: 'partial_target', applicability_requested: false, applicability_state: 'not_requested',
              applicability_reason: 'partial_target', applicability_probability: null, protection_action: 'not_considered',
              simple_probability: .95, simple_threshold_millis: 500, score: .485, competence_floor_millis: 500,
              applicability_boundary_millis: 500, request_bytes: 25000, prior_retained: 8, prior_removed: 5, stage_retained: 1, stage_removed: 0 } },
          branch_execution: execution(), first_turn_ordinal: 1, last_observed_turn_ordinal: 5,
          first_at_ms: at, last_at_ms: at, history_partial: false, execution_evidence_available: false,
          assessment: assessment && { ...assessment, assessed_at_ms: at, evidence_available: false },
        })),
        summary: { ...emptySummary, scored_stage_count: 1, unrated_stage_count: 3 }, next_cursor: null,
      });
    });
    await until(() => rows().length === 1, 'coverage session');
    rows()[0].click(); openQuality();
    await until(() => document.querySelectorAll('.quality-row').length === 4, 'coverage stages');
    const stage = name => document.querySelector(`[data-stage-id="stage/coverage/${name}"]`);
    for (const language of ['zh', 'en']) {
      c().language = language; c().bumpRefresh();
      const zh = language === 'zh';
      await until(() => document.querySelector('.quality-refresh')?.textContent.includes(zh ? '刷新' : 'Refresh'), 'localized coverage refresh');
      assert(document.querySelector('.quality-scope-meta').textContent.includes(zh ? '1 完整评分 · 3 未完整评分' : '1 fully assessed · 3 not fully assessed'), 'Partial assessments changed the complete-score count');
      assert(stage('partial').querySelector('.quality-score strong').textContent === '0.68 / 1', 'An existing partial score was hidden as unrated');
      assert(stage('partial').innerText.includes(zh ? '部分已评分' : 'Partially assessed'), 'Partial score lacks its distinct state');
      assert(stage('partial').innerText.includes(zh ? '评分覆盖轮次 1–4' : 'Assessed turns 1–4'), 'Frozen score coverage was broadened');
      assert(stage('partial').innerText.includes(zh ? '待评分轮次 5' : 'Turns awaiting assessment 5'), 'The appended turn was not left awaiting assessment');
      assert(stage('unrated').querySelector('.quality-score strong').textContent === (zh ? '未评分' : 'Unrated'), 'A missing assessment acquired a score');
      assert(stage('unrated').innerText.includes(zh ? '待评分轮次 1–5' : 'Turns awaiting assessment 1–5'), 'Unrated scope is unclear');
      assert(stage('complete').querySelector('.quality-score strong').textContent === '0.00 / 1', 'Zero ceased to be a complete score');
      assert(stage('complete').innerText.includes(zh ? '完整评分' : 'Fully assessed'), 'Complete score lacks its distinct state');
      assert(stage('complete').innerText.includes(zh ? '无待评分轮次' : 'No turns awaiting assessment'), 'A complete score invented pending turns');
      assert(stage('evidence').innerText.includes(zh ? '部分已评分' : 'Partially assessed'), 'Full ordinal coverage concealed partial evidence');
      const details = stage('evidence').querySelector('.quality-assessment-details');
      if (!details.open) details.querySelector('summary').click();
      await tick();
      assert(stage('evidence').innerText.includes(zh ? '评分证据不完整' : 'Partial assessment evidence'), 'Real evidence gaps disappeared');
      assert(stage('evidence').innerText.includes(zh ? '待评分轮次未确认' : 'Turns awaiting assessment are not known'), 'Partial evidence invented a specific missing turn');
    }
  }],
  ['quality stages show their executed models and distinguish evidence coverage', async () => {
    await fresh(control => {
      const session = 'observation-session/quality';
      const at = Date.now() - 60_000;
      const cheap = control.makeRequest(session, 0, at, { final_native_model: 'qwen3.8-flash' });
      const strong = control.makeRequest(session, 1, at + 1000, { final_native_model: 'gpt-6-astra' });
      control.requests[session] = [cheap, strong];
      control.views.plan_quality = () => ({ samples: [cheap, strong].map((request, index) => ({
        segment_id: `stage/${index}`, session_id: session, plan_id: 'plan/quality', plan_revision: 1,
        model_configuration_id: `model/runtime-fallback/opaque-${index}`,
        attribution: 'single', selected_branch_id: 'smart_saving', executed_branch_id: 'smart_saving',
        branch_execution: execution(index ? 'primary' : 'regular'),
        selection: { execution_group: index ? 'primary' : 'regular', simple_probability: .95, simple_threshold_millis: 800, selection_reason: index ? 'availability_relay' : 'simple_task' },
        first_turn_ordinal: index + 1, last_observed_turn_ordinal: index + 1,
        first_at_ms: request.started_at_ms, last_at_ms: request.started_at_ms,
        first_request_id: request.request_id, last_request_id: request.request_id,
        history_partial: index === 0, execution_evidence_available: true,
        assessment: index ? null : { trigger_request_id: strong.request_id, target_from_ordinal: 1, target_through_ordinal: 1, score: 0.485, partial: true, evidence_available: true },
      })), summary: { ...emptySummary, scored_stage_count: 1, unrated_stage_count: 1 }, next_cursor: null });
    });
    await until(() => rows().length === 1, 'quality session');
    rows()[0].click();
    openQuality();
    await until(() => document.querySelectorAll('.quality-row').length === 2, 'quality stages');
    await until(() => document.querySelectorAll('.quality-row-main strong')[1]?.textContent === 'gpt-6-astra', 'recorded model names');
    const names = [...document.querySelectorAll('.quality-row-main strong')].map(element => element.textContent);
    assert(names.join('|') === 'qwen3.8-flash|gpt-6-astra', `Wrong historical names: ${names}`);
    const overview = document.querySelector('.plan-quality').innerText;
    assert(!overview.includes('评分证据不完整') && !overview.includes('历史记录不完整'), 'Diagnostics crowd the overview');
    document.querySelectorAll('.quality-assessment-details summary').forEach(element => element.click());
    await tick();
    const quality = document.querySelector('.plan-quality').innerText;
    assert(names.every(name => !name.includes('model/runtime-fallback/')), 'Internal IDs appear as primary labels');
    assert(quality.includes('历史记录不完整') && quality.includes('评分证据不完整'), 'Distinct evidence gaps are not explained');
    assert(quality.includes('尚未产生该阶段的胜任度评分'), 'Unrated stage lacks an explanation');
    assert(quality.includes('评分覆盖轮次 1–1'), 'Assessment coverage disappeared');
    assert(quality.includes('沿用本轮故障接力') && quality.includes('简单任务'), 'The inherited relay reason replaced or hid the original selection reason');
    button('查看执行过程').click();
    await until(() => reads('timeline').some(call => queryOf(call).request_id === 'request/quality/0' && queryOf(call).limit === 50), 'execution evidence navigation');
  }],
  ['historical stages expose actual group and candidate position without inferring a relay', async () => {
    const positions = [
      ['smart_saving', 'regular', 1, '常规'], ['writing', 'regular', 1, '常规'],
      ['writing', 'primary', 1, '主力'], ['smart_saving', 'primary', 0, '主力'],
    ];
    await fresh(control => {
      seedSimple(control);
      control.views.plan_quality = () => ({ samples: positions.map(([branch, group, index], stage) => ({
        segment_id: `stage/position/${stage}`, session_id: 'observation-session/simple', plan_id: 'plan/quality', plan_revision: 5,
        model_configuration_id: `model/historical-${stage}`, native_model: `Historical model ${stage}`, attribution: 'single',
        selected_branch_id: branch, executed_branch_id: branch,
        branch_execution: { ...execution(group), candidate_index: index },
        selection: stage === 3 ? null : { execution_group: group, simple_probability: group === 'regular' ? .95 : .2, simple_threshold_millis: 800, selection_reason: group === 'regular' ? 'simple_task' : 'complex_task' },
        first_turn_ordinal: stage + 1, last_observed_turn_ordinal: stage + 1,
        first_at_ms: Date.now() - 60000, last_at_ms: Date.now() - 60000,
        history_partial: false, execution_evidence_available: false, assessment: null,
      })), summary: { ...emptySummary, unrated_stage_count: 4 }, next_cursor: null });
    });
    await until(() => rows().length === 1, 'historical execution session');
    rows()[0].click(); openQuality();
    await until(() => document.querySelectorAll('.quality-row').length === positions.length, 'recorded positions');
    for (const [stage, [, , index, label]] of positions.entries()) {
      const row = document.querySelector(`[data-stage-id="stage/position/${stage}"]`);
      assert(row.innerText.includes(`实际执行 · ${label} · 候选 ${index + 1}`), `Historical stage ${stage} omits its actual ${label} candidate ${index + 1}`);
      row.querySelector('summary').click();
    }
    await tick();
    assert(!document.querySelector('.plan-quality').innerText.includes('故障接力'), 'A later candidate index was misrepresented as proof of failover');
  }],
  ['missing model evidence preserves scores without exposing opaque identities', async () => {
    await fresh(control => {
      seedSimple(control);
      control.views.plan_quality = () => ({ samples: [{
        segment_id: 'stage/missing', session_id: 'observation-session/simple', plan_id: 'plan/quality', plan_revision: 1,
        model_configuration_id: 'model/runtime-fallback/opaque-missing', attribution: 'single',
        selected_branch_id: 'smart_saving', executed_branch_id: 'smart_saving', branch_execution: execution(),
        first_turn_ordinal: 1, last_observed_turn_ordinal: 1, first_at_ms: Date.now() - 60000, last_at_ms: Date.now() - 60000,
        history_partial: false, execution_evidence_available: false,
        assessment: { trigger_request_id: 'request/missing', target_from_ordinal: 1, target_through_ordinal: 1, score: 0.6, partial: false, evidence_available: false },
      }], summary: { ...emptySummary, scored_stage_count: 1 }, next_cursor: null });
    });
    await until(() => rows().length === 1, 'missing-evidence session');
    rows()[0].click();
    openQuality();
    await until(() => document.querySelector('.quality-row-main strong')?.textContent === '模型名称不可用', 'readable missing model');
    const quality = document.querySelector('.plan-quality');
    assert(quality.textContent.includes('0.60 / 1'), 'Missing name removed an available score');
    assert(!quality.innerText.includes('opaque-missing'), 'Opaque ID leaked into the primary content');
    assert(quality.querySelector('.quality-evidence-actions button').disabled, 'Missing execution evidence is actionable');
  }],
  ['a session that starts after mount appears on an explicit re-query', async () => {
    await fresh(control => { seedSimple(control); });
    await until(() => rows().length === 1, 'initial row');
    const mountWindow = queryOf(reads('sessions')[0]);
    seedLater(c(), Date.now() + 30);
    await pause(160);
    button('全部').click();
    await until(() => rows().length === 2, 'post-mount session after re-query');
    const latest = queryOf(reads('sessions').at(-1));
    assert(latest.to_ms > mountWindow.to_ms, 'Re-query reused the mount-time upper bound');
  }],
  ['list pagination keeps the pinned window', async () => {
    await fresh(control => {
      for (let index = 0; index < 60; index += 1) control.requests[`observation-session/bulk-${index}`] = [control.makeRequest(`observation-session/bulk-${index}`, 0, Date.now() - 120_000 + index)];
    });
    await until(() => rows().length === 50 && button('加载更多会话'), 'first list page');
    const first = queryOf(reads('sessions')[0]);
    button('加载更多会话').click();
    await until(() => rows().length === 60, 'second list page');
    const second = queryOf(reads('sessions').at(-1));
    assert(second.from_ms === first.from_ms && second.to_ms === first.to_ms, 'Pagination changed the pinned window');
    assert(!document.querySelector('[data-error-code]'), `Pagination surfaced ${document.querySelector('[data-error-code]')?.outerHTML.slice(0, 300)}`);
  }],
  ['keyword search pins its window while pages contain distinct matching sessions', async () => {
    await fresh(control => {
      seedSimple(control);
      control.hits = Array.from({ length: 51 }, (_, index) => {
        const session = `observation-session/hit-${index}`;
        const request = control.makeRequest(session, 0, Date.now() - 60_000 + index);
        control.requests[session] = [request];
        control.texts[`content/hit-${index}`] = '关于路由编译边界的说明';
        return { session_id: session, request_id: request.request_id, content_id: `content/hit-${index}`, original_text_offset: 0 };
      });
    });
    await until(() => rows().length === 50, 'initial list');
    const mountWindow = queryOf(reads('sessions')[0]);
    await type('路由');
    await until(() => reads('session_search').length === 1 && rows().length === 50 && button('加载更多结果'), 'first matching-session page');
    const searchWindow = queryOf(reads('session_search')[0]);
    assert(searchWindow.to_ms > mountWindow.to_ms, 'Search reused the mount-time upper bound');
    button('加载更多结果').click();
    await until(() => reads('session_search').length === 2 && rows().length === 51, 'second matching-session page');
    const second = queryOf(reads('session_search').at(-1));
    assert(second.from_ms === searchWindow.from_ms && second.to_ms === searchWindow.to_ms, 'Pagination recomputed the window');
    assert(!document.querySelector('[data-error-code]'), 'Search pagination surfaced an error');
  }],
  ['refreshVersion re-queries with a fresh window', async () => {
    await fresh(control => { seedSimple(control); });
    const mountWindow = queryOf(reads('sessions')[0]);
    seedLater(c(), Date.now() + 30);
    await pause(160);
    c().bumpRefresh();
    await until(() => rows().length === 2, 'refresh picked up the later session');
    const latest = queryOf(reads('sessions').at(-1));
    assert(latest.to_ms > mountWindow.to_ms, 'Refresh reused the mount-time window');
  }],
  ['a late response cannot replace a newer window result', async () => {
    await fresh(control => { seedSimple(control); });
    const late = deferred();
    const before = reads('sessions').length;
    c().views.sessions = () => late.promise;
    c().bumpRefresh();
    await until(() => reads('sessions').length > before, 'slow cycle entered');
    c().views.sessions = () => ({ next_cursor: null, sessions: [{ session_id: 'observation-session/new', agent_id: '', request_count: 2, fallback_request_count: 0, first_request_at_ms: Date.now() - 5_000, last_request_at_ms: Date.now() - 4_000, unknown_model_request_count: 0, correlation_kind: 'agent_supplied' }] });
    c().bumpRefresh();
    await until(() => rows().length === 1 && text().includes('2 个请求'), 'newer cycle rendered');
    late.resolve({ next_cursor: null, sessions: [{ session_id: 'observation-session/stale', agent_id: '', request_count: 9, fallback_request_count: 0, first_request_at_ms: Date.now() - 9_000, last_request_at_ms: Date.now() - 8_000, unknown_model_request_count: 0, correlation_kind: 'agent_supplied' }] });
    await pause(60);
    assert(rows().length === 1 && !text().includes('9 个请求'), 'Late response replaced the newer result');
    assert(!document.querySelector('[data-error-code]'), 'Late response produced an error');
  }],
  ['session and model performance reads recover from a single busy response', async () => {
    const busy = { source: 'backend', envelope: { error: { code: 'OBSERVATION_UNAVAILABLE', retryable: true,
      details_schema: 'hiroute.observation.read-failure/v1',
      observation_read: { reason: 'reader_busy', retry_after_ms: 100 } } } };
    let listReads = 0, qualityReads = 0;
    await fresh(control => {
      seedSimple(control);
      control.views.sessions = query => {
        if (!query.session_id && ++listReads === 1) throw busy;
        return { next_cursor: null, sessions: [{ session_id: 'observation-session/simple', request_count: 1,
          fallback_request_count: 0, first_request_at_ms: Date.now() - 60000,
          last_request_at_ms: Date.now() - 60000, content_completeness: 'complete' }] };
      };
      control.views.plan_quality = () => {
        if (++qualityReads === 1) throw busy;
        return { samples: [], summary: { ...emptySummary, scored_stage_count: 1 }, next_cursor: null };
      };
    });
    await until(() => rows().length === 1, 'sessions recovered');
    rows()[0].click();
    await until(() => document.querySelector('.session-model-performance summary'), 'session detail');
    openQuality();
    await until(() => document.querySelector('.quality-scope-meta')?.textContent.includes('1 完整评分'), 'model performance recovered');
    assert(listReads === 2 && qualityReads === 2, 'Each busy read needs exactly one extra attempt');
    assert(!document.querySelector('[data-error-code]'), 'Automatic recovery left an error visible');
  }],
  ['a failed refresh keeps loaded rows and retry uses a fresh window', async () => {
    await fresh(control => { seedSimple(control); });
    const mountWindow = queryOf(reads('sessions')[0]);
    c().views.sessions = () => { throw { code: 'DAEMON_UNAVAILABLE' }; };
    c().bumpRefresh();
    await until(() => document.querySelector('[data-error-code="DAEMON_UNAVAILABLE"]'), 'list error shown');
    assert(rows().length === 1, 'Failed refresh dropped the loaded rows');
    delete c().views.sessions;
    seedLater(c(), Date.now() + 30);
    await pause(160);
    button('重试').click();
    await until(() => rows().length === 2, 'retry picked up the later session');
    const latest = queryOf(reads('sessions').at(-1));
    assert(latest.to_ms > mountWindow.to_ms, 'Retry reused the mount-time window');
  }],
  ['a failed session without captured content still renders and lists its requests', async () => {
    await fresh(control => {
      const at = Date.now() - 60_000;
      control.requests['observation-session/complex'] = Array.from({ length: 30 }, (_, index) => control.makeRequest('observation-session/complex', index, at + index * 1000, { outcome: 'failed', attempted_model_count: 0, content_completeness: 'partial' }));
    });
    await until(() => rows().length === 1, 'complex session row');
    await until(() => rows()[0].querySelector('.badge')?.textContent.includes('已采集正文不完整'), 'incomplete-content badge');
    rows()[0].click();
    await until(() => document.querySelector('.request-timeline summary')?.textContent.includes('30'), 'full request list');
    assert(document.querySelectorAll('.request-timeline .list-row').length === 30, 'Failed requests were filtered out');
    assert(!document.querySelector('[data-error-code]'), 'Failed session rendered an error');
  }],
  ['timeline pagination reuses the pinned query instead of recomputing now', async () => {
    await fresh(control => {
      const at = Date.now() - 120_000;
      control.requests['observation-session/long'] = Array.from({ length: 60 }, (_, index) => control.makeRequest('observation-session/long', index, at + index * 1000));
    });
    await until(() => rows().length === 1, 'long session row');
    rows()[0].click();
    await until(() => document.querySelector('.request-timeline summary')?.textContent.includes('50'), 'first timeline page');
    const first = queryOf(reads('timeline').filter(call => !queryOf(call).cursor).at(-1));
    const details = document.querySelector('.request-timeline');
    details.open = true;
    await tick();
    const more = [...details.querySelectorAll('button')].find(element => element.textContent.trim() === '加载更多请求');
    assert(more, 'Timeline load-more control missing');
    more.click();
    await until(() => document.querySelector('.request-timeline summary')?.textContent.includes('60') || Boolean(document.querySelector('[data-error-code]')), 'second timeline page or an error');
    const failure = document.querySelector('[data-error-code]')?.getAttribute('data-error-code');
    assert(!failure, `Timeline pagination surfaced ${failure}`);
    const second = queryOf(reads('timeline').at(-1));
    assert(second.from_ms === first.from_ms && second.to_ms === first.to_ms, 'Timeline pagination recomputed the window');
  }],
  ['an empty window shows first use and recovers on refresh', async () => {
    await fresh();
    await until(() => text().includes('还没有会话记录'), 'empty first-use state');
    assert(!document.querySelector('[data-error-code]'), 'Empty state reported an error');
    seedSimple(c(), Date.now() - 30_000);
    c().bumpRefresh();
    await until(() => rows().length === 1, 'row after refresh');
  }],
  ['a failed list re-query cannot offer its previous cursor for pagination', async () => {
    await fresh(control => {
      for (let index = 0; index < 60; index += 1) control.requests[`observation-session/bulk-${index}`] = [control.makeRequest(`observation-session/bulk-${index}`, 0, Date.now() - 120_000 + index)];
    });
    await until(() => rows().length === 50 && button('加载更多会话'), 'first list page');
    c().views.sessions = () => { throw { code: 'DAEMON_UNAVAILABLE' }; };
    c().bumpRefresh();
    await until(() => document.querySelector('[data-error-code="DAEMON_UNAVAILABLE"]'), 'failed re-query error');
    assert(rows().length === 50, 'Failed re-query dropped the loaded rows');
    delete c().views.sessions;
    const stalePager = button('加载更多会话');
    if (stalePager) {
      stalePager.click();
      await pause(150);
      const failure = document.querySelector('[data-error-code]')?.getAttribute('data-error-code');
      assert(failure !== 'CHANGE_PREVIEW_STALE', `A list cursor from before the failed re-query stayed clickable and surfaced ${failure}`);
    }
    button('重试').click();
    await until(() => !document.querySelector('[data-error-code]') && button('加载更多会话'), 'retry recovered');
    const retried = queryOf(reads('sessions').at(-1));
    button('加载更多会话').click();
    await until(() => rows().length === 60, 'second page after retry');
    const paged = queryOf(reads('sessions').at(-1));
    assert(paged.from_ms === retried.from_ms && paged.to_ms === retried.to_ms, 'Pagination after retry did not reuse the recovered window');
    assert(!document.querySelector('[data-error-code]'), 'Recovered pagination surfaced an error');
  }],
  ['a failed search re-query cannot offer its previous cursor for pagination', async () => {
    await fresh(control => {
      seedSimple(control);
            control.hits = Array.from({ length: 51 }, (_, index) => {
        const session = `observation-session/match-${index}`;
        const request = control.makeRequest(session, 0, Date.now() - 60_000 + index);
        control.requests[session] = [request];
        control.texts[`content/hit-${index}`] = '关于路由编译边界的说明';
        return { session_id: session, request_id: request.request_id, content_id: `content/hit-${index}`, original_text_offset: 0 };
      });
    });
    await until(() => rows().length === 50, 'initial rows');
    await type('路由');
    await until(() => reads('session_search').length === 1, 'search query');
    await until(() => button('加载更多结果'), 'search pagination');
    c().views.session_search = () => { throw { code: 'DAEMON_UNAVAILABLE' }; };
    c().bumpRefresh();
    await until(() => document.querySelector('[data-error-code="DAEMON_UNAVAILABLE"]'), 'failed search re-query error');
    assert(rows().length === 50, 'Failed search re-query dropped the loaded hits');
    delete c().views.session_search;
    assert(!button('加载更多结果'), 'A failed re-query left its old cursor actionable');
    button('重试').click();
    await until(() => !document.querySelector('[data-error-code]') && button('加载更多结果'), 'retry recovered');
    const retried = queryOf(reads('session_search').at(-1));
    button('加载更多结果').click();
    await until(() => rows().length === 51, 'second search page after retry');
    const paged = queryOf(reads('session_search').at(-1));
    assert(paged.from_ms === retried.from_ms && paged.to_ms === retried.to_ms, 'Search pagination after retry did not reuse the recovered window');
    assert(!document.querySelector('[data-error-code]'), 'Recovered search pagination surfaced an error');
  }],
  ['the fallback filter is a fresh server-side window', async () => {
    const filtered = deferred();
    await fresh(control => {
      seedSimple(control, Date.now() - 60_000);
      control.requests['observation-session/fallback'] = [control.makeRequest('observation-session/fallback', 0, Date.now() - 50_000, { within_request_fallback: true })];
      control.views.sessions = query => query.only_model_switch
        ? filtered.promise.then(() => control.defaultRead('sessions', query))
        : control.defaultRead('sessions', query);
    });
    await until(() => rows().length === 2, 'both sessions');
    try {
      button('发生过请求内回退').click();
      await until(() => reads('sessions').some(call => queryOf(call).only_model_switch), 'new filter request');
      assert(rows().length === 0, 'Previous filter rows were selectable during the new read');
    } finally { filtered.resolve(); }
    await until(() => rows().length === 1, 'filtered list');
    const latest = queryOf(reads('sessions').at(-1));
    assert(latest.only_model_switch === true, 'Filter was not applied by the query');
    assert(!text().includes('没有匹配的会话'), 'Filter was reported as an empty search');
  }],
  ['request excerpt distinguishes pending reads from missing or deleted content', async () => {
    const id = 'request/quote-loading';
    const pending = deferred();
    await fresh(control => {
      seedSimple(control);
      control.views.catalog = query => query.request_id === id ? pending.promise : control.defaultRead('catalog', query);
      control.texts['quote-body'] = '后来读取到的真实消息';
    });
    c().showRequestExcerpt(id);
    await until(() => document.querySelector('.routing-quote')?.textContent.includes('正在读取消息'), 'pending quote is not missing or cleared');
    assert(!document.querySelector('.routing-quote').textContent.includes('已清理'), 'Pending quote claimed deletion');
    pending.resolve({ contents: [{ content_id: 'quote-body', role: 'user', kind: 'text', state: 'complete', direction: 'request_input', media_type: 'text/plain', message_occurrence_id: '1', message_ordinal: 1 }], roots_partial: false, next_cursor: null,
      input_selection: { version: 1, evidence: 'native_matched', message_ordinal: 1, source_unverified: true } });
    await until(() => document.querySelector('.routing-quote')?.textContent.includes('后来读取到的真实消息'), 'loaded quote replaces pending state');
  }],
  ['request excerpt requires explicit deletion evidence for a cleared label', async () => {
    for (const state of ['empty', 'failed', 'deleted']) {
      const id = `request/quote-${state}`;
      await fresh(control => {
        seedSimple(control);
        control.views.catalog = query => {
          if (query.request_id !== id) return control.defaultRead('catalog', query);
          if (state === 'failed') throw { code: 'DAEMON_UNAVAILABLE' };
          return { contents: state === 'deleted' ? [{ content_id: 'deleted-quote', role: 'user', kind: 'text', state: 'deleted', direction: 'ingress', media_type: 'text/plain', message_occurrence_id: '1' }] : [], roots_partial: false, next_cursor: null };
        };
      });
      c().showRequestExcerpt(id);
      const expected = state === 'deleted' ? '正文已清理' : state === 'failed' ? '消息暂时无法读取' : '这一轮的消息暂不可用';
      await until(() => document.querySelector('.routing-quote')?.textContent.includes(expected), `quote ${state} state`);
      const contentState = document.querySelector('.routing-quote [data-content-state]')?.dataset.contentState;
      assert(contentState === (state === 'deleted' ? 'cleared' : state === 'failed' ? 'error' : 'pending'), `Quote ${state} lost its distinct content state`);
      if (state !== 'deleted') assert(!document.querySelector('.routing-quote').textContent.includes('已清理'), 'Unavailability claimed deletion');
    }
  }],
  ['session title skips proven auxiliary requests before selecting main title and model', async () => {
    await fresh(control => {
      const id = 'observation-session/aux-title';
      const at = Date.now() - 60_000;
      const auxiliary = control.makeRequest(id, 0, at, { native_auxiliary: true, final_native_model: 'auxiliary-model' });
      const main = control.makeRequest(id, 1, at + 1, { final_native_model: 'main-model' });
      auxiliary.routing_context.display_name = '辅助路由';
      main.routing_context.display_name = '主任务路由';
      control.requests[id] = [auxiliary, main];
      seedUserText(control, auxiliary, 'Generate a session title from this auxiliary prompt');
      seedUserText(control, main, '修复真实任务的路由');
    });
    await until(() => rows()[0]?.querySelector('.session-item-title')?.textContent.includes('修复真实任务的路由'), 'main title after auxiliary');
    assert(rows()[0].textContent.includes('main-model') && rows()[0].textContent.includes('主任务路由'), 'Auxiliary model or route replaced main request metadata');
    assert(!rows()[0].textContent.includes('auxiliary-model'), 'Auxiliary model labelled the session');
  }],
  ['auxiliary-only session has a neutral title and its original request is readable', async () => {
    const prompt = 'Auxiliary title prompt must remain in request details';
    await fresh(control => {
      const id = 'observation-session/only-aux';
      const request = control.makeRequest(id, 0, Date.now() - 60_000, { native_auxiliary: true });
      control.requests[id] = [request];
      seedUserText(control, request, prompt);
    });
    await until(() => rows()[0]?.querySelector('.session-item-title')?.textContent === '会话记录', 'neutral auxiliary-only title');
    assert(!rows()[0].textContent.includes('正文已清理'), 'Auxiliary filtering was misreported as content cleanup');
    rows()[0].click();
    await until(() => [...document.querySelectorAll('.message-content')].some(node => node.textContent.includes(prompt)), 'original auxiliary request details');
    assert(rows()[0].querySelector('.session-item-title').textContent === '会话记录', 'The auxiliary detail prompt became the session title after loading');
  }],
  ['session title skips an auxiliary-only first page without changing the timeline window', async () => {
    const id = 'observation-session/aux-title-paged';
    await fresh(control => {
      const at = Date.now() - 120_000;
      control.requests[id] = Array.from({ length: 51 }, (_, index) => {
        const request = control.makeRequest(id, index, at + index, index < 50 ? { native_auxiliary: true } : {});
        seedUserText(control, request, index < 50 ? 'Auxiliary prompt' : '跨页后的主任务输入');
        return request;
      });
    });
    await until(() => rows()[0]?.querySelector('.session-item-title')?.textContent.includes('跨页后的主任务输入'), 'main title beyond auxiliary page');
    const pages = reads('timeline').filter(call => queryOf(call).session_id === id);
    const second = pages.findIndex(call => queryOf(call).cursor);
    assert(second > 0, 'Title scan did not follow the raw timeline cursor');
    const first = pages.slice(0, second).findLast(call => !queryOf(call).cursor && queryOf(call).to_ms === queryOf(pages[second]).to_ms);
    assert(first && queryOf(first).to_ms === queryOf(pages[second]).to_ms, 'Auxiliary filtering changed the cursor-bound window');
  }],
  ['missing purpose keeps legacy title-like user text visible', async () => {
    const prompt = 'Generate a session title is my actual task';
    await fresh(control => {
      seedSimple(control);
      seedUserText(control, control.requests['observation-session/simple'][0], prompt);
    });
    await until(() => rows()[0]?.querySelector('.session-item-title')?.textContent.includes(prompt), 'unmarked request remains visible');
  }],
  ['auxiliary filtering never calls missing or still loading main content cleared', async () => {
    const id = 'observation-session/aux-main-loading';
    const pending = deferred();
    await fresh(control => {
      const at = Date.now() - 60_000;
      const auxiliary = control.makeRequest(id, 0, at, { native_auxiliary: true });
      const main = control.makeRequest(id, 1, at + 1);
      control.requests[id] = [auxiliary, main];
      seedUserText(control, auxiliary, 'Auxiliary title prompt');
      control.views.catalog = query => query.request_id === main.request_id ? pending.promise : control.defaultRead('catalog', query);
    });
    await until(() => rows().length === 1 && reads('catalog').some(call => queryOf(call).request_id.endsWith('/1')), 'main catalog loading');
    assert(!rows()[0].textContent.includes('正文已清理'), 'Loading was reported as cleanup');
    pending.resolve({ contents: [], roots_partial: true, next_cursor: null });
    await tick();
    await until(() => rows()[0]?.querySelector('.session-item-title')?.textContent === '会话记录', 'neutral missing-main title');
    assert(!rows()[0].textContent.includes('正文已清理'), 'Missing main content was reported as cleanup');
  }],
  ['session title skips an injected environment block and uses later real input', async () => {
    await fresh(control => {
      const sessionId = 'observation-session/title';
      const first = control.makeRequest(sessionId, 0, Date.now() - 60_000);
      const second = control.makeRequest(sessionId, 1, Date.now() - 50_000);
      control.requests[sessionId] = [first, second];
      seedUserText(control, first, '  <environment_context>\nworkspace facts\n</environment_context>\n');
      seedUserText(control, second, '解释缓存命中率');
    });
    await until(() => rows().length === 1 && rows()[0].textContent.includes('解释缓存命中率'), 'real title after injected context');
    assert(!rows()[0].textContent.includes('workspace facts'), 'Injected environment block became the title');
  }],
  ['Claude reminder prelude is folded in the real transcript while the question stays visible', async () => {
    const captured = '<system-reminder>date and rules</system-reminder>\n发布前功能验证';
    await fresh(control => {
      seedSimple(control);
      seedUserText(control, control.requests['observation-session/simple'][0], captured);
    });
    await until(() => document.querySelector('.message-context') && document.querySelector('.message-content')?.innerText.includes('发布前功能验证'), 'readable question and reminder disclosure');
    const disclosure = document.querySelector('.message-context');
    assert(!disclosure.open, 'Agent-added reminder was expanded by default');
    assert(!document.querySelector('.message-content').innerText.includes('date and rules'), 'Agent-added reminder obscured the user question');
    disclosure.querySelector('summary').click();
    await until(() => disclosure.open && document.querySelector('.message-content').innerText.includes('date and rules'), 'original reminder available on expansion');
    assert(disclosure.textContent.includes('date and rules'), 'Captured reminder was lost');
  }],
  ['title refresh adopts a real user input that arrives after setup context', async () => {
    const sessionId = 'observation-session/title-refresh';
    await fresh(control => {
      const first = control.makeRequest(sessionId, 0, Date.now() - 60_000);
      control.requests[sessionId] = [first];
      seedUserText(control, first, '<environment_context>setup only</environment_context>');
    });
    await until(() => rows().length === 1 && rows()[0].textContent.includes('会话记录'), 'neutral title before real input');
    const second = c().makeRequest(sessionId, 1, Date.now() - 30_000);
    c().requests[sessionId].push(second);
    seedUserText(c(), second, '后来输入的真实问题');
    c().bumpRefresh();
    await until(() => rows()[0]?.textContent.includes('后来输入的真实问题'), 'title updated after refresh');
  }],
  ['Sessions manual All refresh replaces an existing neutral title', async () => {
    const sessionId = 'observation-session/title-manual-refresh';
    await fresh(control => {
      const first = control.makeRequest(sessionId, 0, Date.now() - 60_000);
      control.requests[sessionId] = [first];
      seedUserText(control, first, '<environment_context>setup only</environment_context>');
    });
    await until(() => rows().length === 1 && rows()[0].textContent.includes('会话记录'), 'neutral title before manual refresh');
    const next = c().makeRequest(sessionId, 1, Date.now() - 30_000);
    c().requests[sessionId].push(next);
    seedUserText(c(), next, '手动刷新后的真实输入');
    button('全部').click();
    await until(() => rows()[0]?.textContent.includes('手动刷新后的真实输入'), 'manual All refresh re-read existing session title');
  }],
  ['title scan keeps the timeline window while finding real input beyond page one', async () => {
    const sessionId = 'observation-session/title-paged';
    await fresh(control => {
      const at = Date.now() - 120_000;
      control.requests[sessionId] = Array.from({ length: 51 }, (_, index) => {
        const request = control.makeRequest(sessionId, index, at + index);
        seedUserText(control, request, index === 50 ? '第 51 个请求里的真实问题' : '<environment_context>setup</environment_context>');
        return request;
      });
      control.views.timeline = async query => {
        const page = control.defaultRead('timeline', query);
        if (!query.cursor) await pause(20);
        return page;
      };
    });
    await until(() => rows().length === 1 && rows()[0].textContent.includes('第 51 个请求里的真实问题'), 'title from second timeline page');
    const pages = reads('timeline').filter(call => queryOf(call).session_id === sessionId);
    const second = pages.findIndex(call => queryOf(call).cursor);
    assert(second > 0, 'Title scan did not request a second page');
    // The list row and detail title scan independently. Match the cursor to
    // its own frozen window, not whichever scan most recently started.
    const first = pages.slice(0, second).findLast(call => !queryOf(call).cursor && queryOf(call).to_ms === queryOf(pages[second]).to_ms);
    assert(first && queryOf(first).to_ms === queryOf(pages[second]).to_ms, 'Title scan changed the cursor-bound window');
  }],
  ['Home title refreshes after the same session gains a real user request', async () => {
    const sessionId = 'observation-session/home-title-refresh';
    await fresh(control => {
      const first = control.makeRequest(sessionId, 0, Date.now() - 60_000);
      control.requests[sessionId] = [first];
      seedUserText(control, first, '<environment_context>setup only</environment_context>');
    });
    c().showHome();
    await until(() => document.querySelector('.v3-recent .row-title') && reads('timeline').some(call => queryOf(call).session_id === sessionId), 'Home neutral title read');
    assert(!document.querySelector('.v3-recent .row-title').textContent.includes('setup only'), 'Home showed injected context');
    const second = c().makeRequest(sessionId, 1, Date.now() - 30_000);
    c().requests[sessionId].push(second);
    seedUserText(c(), second, 'Home 后续真实输入');
    c().bumpRefresh();
    await until(() => document.querySelector('.v3-recent')?.textContent.includes('Home 后续真实输入'), 'Home title refreshed with activity');
  }],
  ['upstream bodies follow the displayed routing request across delayed and paged reads', async () => {
    const session = 'observation-session/upstream';
    const earlier = 'request/earlier', latest = 'request/latest';
    const timeline = deferred(), delayedAttempt = deferred();
    const json = '{"large":9007199254740993,"large":1,"literal":"<script>"}';
    const sse = ': heartbeat\r\nevent: delta\r\nid: 7\r\ndata: {"delta":\r\ndata: "hi"}\r\n\r\nid:\r\ndata: [DONE]\r\n\r\ndata: pending';
    const binary = [239, 187, 191, 255, 0, 128, 13, 10];
    const bytes = source => [...new TextEncoder().encode(source)];
    const body = (value, truncated = false) => ({
      bytes: value, observed_bytes: value.length + (truncated ? 10 : 0), truncated, complete: !truncated,
    });
    const attempt = (id, ordinal) => ({
      capture_id: `${id}/${ordinal}`, attempt_ordinal: ordinal,
      payload: {
        request_id: id, attempt_ordinal: ordinal, upstream_protocol: 'responses',
        ...(ordinal === 0 ? {} : { response_status: 200 }),
        streaming: true, request: body(id === latest ? bytes(json) : binary),
        response: body(id === latest ? bytes(sse) : [], id === latest),
      },
    });
    const attempts = [], facts = [];
    let failFirstContinuation = true;
    const capture = () => document.querySelector('.upstream-capture-records');
    let releaseTimeline = false, blockRouting = false;
    await fresh(control => {
      control.management = true;
      control.language = 'en';
      const at = Date.now() - 10_000;
      const rows = Array.from({ length: 52 }, (_, i) => control.makeRequest(session, i, at + i, {
        ...(i === 0 ? { request_id: earlier } : i === 51 ? { request_id: latest } : {}), outcome: 'accepted',
      }));
      control.requests[session] = rows;
      control.views.timeline = async query => {
        if (!releaseTimeline) await timeline.promise;
        return control.defaultRead('timeline', query);
      };
      control.views.facts = query => {
        facts.push(query.request_id);
        return control.defaultRead('facts', query);
      };
      control.views.routing_timeline = query => {
        if (blockRouting) throw { code: 'SCOPE_TOO_LARGE' };
        return {
          complete: true, watermark: 'upstream', turns: query.after_watermark ? [] : [rows[0], rows[51]].map(row => ({
            turn_id: row.request_id, agent_turn_id: null, plan_id: null, segment_id: null,
            started_at_ms: row.started_at_ms, boundary: 'unknown', status: 'completed',
            relays: [], transitions: [], protected_turn_ids: [], cost_by_model: [], content_digest: row.request_id,
            requests: (row.request_id === earlier ? [row, rows[1]] : [row]).map(request => ({
              ...request, duration_ms: 1, native_model: 'fixture', input_tokens: 1, output_tokens: 1,
              cache_read_tokens: null, cache_read_share: null, costs: [],
            })),
          })),
        };
      };
      control.handlers.workspace_upstream_capture_attempts = query => {
        attempts.push([query.request_id, query.after_attempt]);
        if (query.request_id === latest && query.after_attempt === 0) {
          if (failFirstContinuation) {
            failFirstContinuation = false;
            throw { code: 'OBSERVATION_QUERY_BUSY' };
          }
          return { attempts: [attempt(latest, 1)], next_after_attempt: 1 };
        }
        if (query.request_id === latest && query.after_attempt === 1) return delayedAttempt.promise;
        return { attempts: [attempt(query.request_id, 0)], next_after_attempt: query.request_id === latest ? 0 : null };
      };
    });
    try {
      await until(() => document.querySelector('.routing-turn-detail strong')?.textContent === 'T2', 'latest routing detail');
      const run = button('Run record');
      assert(run && !run.disabled, 'Displayed routing request could not open its run record while history was loading');
      run.click();
      await until(() => capture()?.querySelector('.upstream-capture-attempt'), 'retained bodies');
      assert(JSON.stringify(attempts) === JSON.stringify([[latest, null]]),
        'Run record queried raw bodies for a request other than the displayed latest request');
      assert(capture().querySelector('h5')?.textContent.includes('No HTTP status received'),
        'An attempt with omitted response_status did not show the missing status label');
      const [request, response] = capture().querySelectorAll('details');
      request.querySelector('summary').click();
      response.querySelector('summary').click();
      await until(() => response.querySelectorAll('li').length === 3 && request.querySelector('pre'), 'formatted JSON and SSE');
      assert(request.querySelector('pre').textContent.includes('\n  "large": 9007199254740993,\n  "large": 1'),
        'Formatted JSON changed the value or dropped a duplicate key');
      assert(response.innerText.includes('delta · ID 7') && response.innerText.includes('Unterminated event')
        && response.innerText.includes('Body truncated.') && response.innerText.includes('Body capture incomplete.')
        && response.innerText.includes(`${bytes(sse).length + 10} observed bytes`),
      'SSE framing or completeness evidence was lost');
      assert(request.innerText.includes('Body capture complete.'), 'Complete request body status was lost');
      const terminalEvent = response.querySelectorAll('li')[1];
      assert(terminalEvent.querySelector('pre').textContent === '[DONE]', 'SSE terminal marker was lost');
      assert(!terminalEvent.innerText.includes('· ID'), 'An empty SSE ID was rendered');
      for (const [disclosure, source] of [[request, json], [response, sse]]) {
        [...disclosure.querySelectorAll('button')].find(node => node.textContent === 'Raw text').click();
        await until(() => disclosure.querySelector('pre')?.textContent === source, 'untouched raw text');
      }

      releaseTimeline = true;
      timeline.resolve();
      // Facts share the two bounded observation reader slots with history/title reads.
      await until(() => facts.length > 0, 'selected request facts after history releases its reader slots');
      assert(facts.every(id => id === latest), 'Run record facts did not follow the displayed request');
      assert(attempts.length === 1, 'Late conversation history changed the capture request');
      button('Conversation').click();
      await until(() => capture()?.dataset.requestId === earlier, 'default conversation request');
      button('Routing timeline').click();
      await until(() => capture()?.dataset.requestId === latest && document.querySelector('.routing-turn-detail strong')?.textContent === 'T2',
        'latest routing turn and run record after viewing conversation');
      await until(() => button('More upstream attempts'), 'latest upstream attempts reloaded');
      button('More upstream attempts').click();
      await until(() => capture().querySelector('[role="alert"]'), 'attempt page read failed');
      assert(capture().querySelectorAll('.upstream-capture-attempt').length === 1, 'Retryable page failure discarded loaded attempts');
      capture().querySelector('[role="alert"] button').click();
      await until(() => capture().querySelectorAll('.upstream-capture-attempt').length === 2, 'retry appended next attempt');
      button('More upstream attempts').click();
      await until(() => attempts.some(([id, cursor]) => id === latest && cursor === 1), 'attempt page in flight');
      document.querySelector('.routing-turn[data-turn-id="request/earlier"]').click();
      await until(() => capture()?.dataset.requestId === earlier && capture().querySelector('details'), 'earlier selection');
      delayedAttempt.resolve({ attempts: [attempt(latest, 2)], next_after_attempt: null });
      await tick();
      assert(capture().querySelectorAll('.upstream-capture-attempt').length === 1 && attempts.at(-1)[1] === null,
        'A late page or cursor crossed into a different request');
      const binaryView = capture().querySelector('details');
      binaryView.querySelector('summary').click();
      await until(() => binaryView.querySelector('pre')?.textContent === 'ef bb bf ff 00 80 0d 0a', 'binary hex preview');

      // Exercise the download action and read its actual object URL before revocation.
      const originalClick = HTMLAnchorElement.prototype.click;
      let download;
      HTMLAnchorElement.prototype.click = function () {
        download = { filename: this.download, bytes: fetch(this.href).then(result => result.arrayBuffer()) };
      };
      try {
        button('Download retained bytes').click();
        assert(download?.filename === 'upstream-attempt-0-request.bin', 'Binary download was missing');
        assert(JSON.stringify([...new Uint8Array(await download.bytes)]) === JSON.stringify(binary),
          'Binary download did not preserve retained bytes');
      } finally {
        HTMLAnchorElement.prototype.click = originalClick;
      }

      button('View conversation').click();
      await until(() => document.querySelector('.request-timeline'), 'conversation request list');
      document.querySelector('.request-timeline summary').click();
      await until(() => button('Load more requests'), 'conversation history pager');
      button('Load more requests').click();
      await until(() => document.querySelectorAll('.request-timeline .list-row').length === 52, 'second history page');
      button('Routing timeline').click();
      await until(() => capture()?.dataset.requestId === earlier, 'pinned routing request after paginating conversation');
      document.querySelectorAll('.routing-turn-detail .routing-request')[1].click();
      await until(() => capture()?.dataset.requestId === 'request/upstream/1' && capture().querySelector('details'), 'second request in the same turn');
      assert(attempts.every(([id, cursor]) => cursor === null || id === latest), 'Capture paging escaped its request');

      blockRouting = true;
      window.dispatchEvent(new Event('hiroute-content-invalidated'));
      await until(() => document.querySelector('[data-error-code="SCOPE_TOO_LARGE"]')
        && button('Routing timeline')?.getAttribute('aria-pressed') === 'true', 'blocked routing timeline');
      assert(!document.querySelector('.run-inspector'), 'Inspector remained open without a run request');
      assert(!document.querySelector('.session-layout.with-inspector'), 'A missing run request left an empty inspector column');
      assert(button('Run record')?.disabled && !button('Hide run record'), 'Run record toggle offered an unavailable inspector');
      assert(visible(document.querySelector('[aria-label="Clear this session"]')), 'Clear session was hidden without an inspector');
    } finally {
      timeline.resolve();
      delayedAttempt.resolve({ attempts: [], next_after_attempt: null });
    }
  }],
  ['raw evidence stays readable after conversation expiry and follows its own expiry and deletion', async () => {
    const raw = 'a'.repeat(500 * 1024 - 1) + 'b';
    const expires = Date.now() + 60_000;
    let deleted = false;
    let reads = 0;
    await fresh(control => {
      control.management = true;
      control.language = 'en';
      seedSimple(control, Date.now() - 60_000, { outcome: 'accepted' });
      control.views.sessions = query => {
        const result = control.defaultRead('sessions', query);
        return { ...result, sessions: result.sessions.map(session => ({ ...session, content_completeness: 'expired' })) };
      };
      control.handlers.workspace_upstream_capture_attempts = ({ request_id }) => {
        reads++;
        return { next_after_attempt: null, attempts: deleted ? [] : [{
          capture_id: 'independent-raw', attempt_ordinal: 1, expires_at_ms: expires, payload: {
            request_id, attempt_ordinal: 1, upstream_protocol: 'responses', streaming: false,
            request: { bytes_base64: btoa(raw), observed_bytes: '9007199254740993', complete: true, truncated: true },
            response: { bytes_base64: '', observed_bytes: '0', complete: true, truncated: false },
          },
        }] };
      };
      control.handlers.observation_delete = ({ input }) => {
        assert(input.data_class === 'content_only', 'Wrong deletion scope');
        deleted = true;
        return { cancelled: false };
      };
    });
    await until(() => button('Run record') && !button('Run record').disabled, 'run record for expired conversation');
    button('Run record').click();
    const panel = () => document.querySelector('.upstream-capture-records');
    const attempt = () => panel()?.querySelector('.upstream-capture-attempt');
    await until(attempt, 'independently retained raw attempt');
    assert(document.querySelector('.run-inspector').textContent.includes('Content cleared'), 'Conversation fixture did not exercise expiry');
    attempt().querySelector('summary').click();
    await until(() => attempt()?.querySelector('pre')?.textContent.length === 256 * 1024, 'bounded preview');
    assert(attempt().textContent.includes('9007199254740993 observed bytes'), 'Observed byte count lost precision');
    const click = HTMLAnchorElement.prototype.click;
    let downloaded;
    HTMLAnchorElement.prototype.click = function () { downloaded = fetch(this.href).then(response => response.text()); };
    try {
      button('Download retained bytes').click();
      assert(await downloaded === raw, 'Download did not include all retained bytes');
    } finally {
      HTMLAnchorElement.prototype.click = click;
    }

    const now = Date.now;
    try {
      Date.now = () => expires + 1;
      document.dispatchEvent(new Event('visibilitychange'));
      await until(() => panel() && !attempt(), 'raw attempt retired at its own deadline');
    } finally {
      Date.now = now;
    }
    window.dispatchEvent(new Event('hiroute-content-invalidated'));
    await until(attempt, 'fixture raw evidence after invalidation');
    button('Clear this session').click();
    await until(() => button('Continue'), 'explicit cleanup dialogue');
    button('Continue').click();
    await until(() => deleted && !panel() && button('Run record') && !button('Run record').disabled, 'cleanup invalidated raw evidence');
    const priorReads = reads;
    button('Run record').click();
    await until(() => reads > priorReads && panel()?.textContent.includes('No retained upstream raw bodies.'), 'cleared request re-read');
    assert(!attempt(), 'Explicitly deleted attempt remained downloadable');
  }],
  ['run record shows tokens and weighted cache hit even when cost is unpriced', async () => {
    await fresh(control => {
      seedSimple(control, Date.now() - 60_000, { outcome: 'accepted' });
      seedUserText(control, control.requests['observation-session/simple'][0], '查看用量统计');
    });
    await until(() => button('运行记录'), 'run record button');
    button('运行记录').click();
    await until(() => text().includes('输入 Token') && text().includes('1,100') && text().includes('17.27%'), 'usage metrics rendered');
    assert(text().includes('尚未计价'), 'Unpriced state was not shown independently');
    assert(text().includes('190 / 1,100'), 'Cache-hit basis was not disclosed');
    assert(text().includes('2 / 2 个 Attempt 可计算'), 'Cache-hit sample coverage was not disclosed');
    assert(text().includes('已排除 1 个连接探针'), 'Excluded probe count was not disclosed');
    assert(text().includes('响应已交付') && !text().includes('已受理'), 'Terminal accepted response was presented as still pending');
  }],
  ['run record localizes recorded failure codes after pagination', async () => {
    await openFailureRecord('zh', 'failed', query => ({
      facts: query.cursor ? [terminalFact('failed', { failure_reason: 'proxy_dns_failed' })] : [],
      projection_partial: false, next_cursor: query.cursor ? null : 'failure-page-2',
    }));
    await until(() => button('下一页记录'), 'failure details continuation');
    assert(!factValue('请求失败原因'), 'A pending facts page was shown as unrecorded');
    button('下一页记录').click();
    await until(() => factValue('失败原因（已记录尝试数为 0）') === '代理 DNS 解析失败', 'localized proxy DNS evidence');
    c().language = 'en'; c().bumpRefresh();
    await until(() => button('Next records'), 'refreshed English failure details continuation');
    assert(!factValue('Request failure reason'), 'A refreshed pending facts page was shown as unrecorded');
    button('Next records').click();
    await until(() => factValue('Failure reason (0 recorded attempts)') === 'Proxy DNS lookup failed', 'English proxy DNS evidence');
    assert(!text().includes('proxy_dns_failed'), 'Raw failure code was shown');
  }],
  ['run record keeps missing and unknown failure evidence neutral', async () => {
    for (const [fields, label] of [
      [{}, 'Not recorded'],
      [{ failure_reason: 'fixture-private-provider-diagnostic' }, 'Unknown failure reason'],
    ]) {
      await openFailureRecord('en', 'failed', () => ({
        facts: [terminalFact('failed', fields)], projection_partial: false, next_cursor: null,
      }));
      await until(() => factValue('Request failure reason') === label, 'neutral failure detail');
      assert(!text().includes('fixture-private-provider-diagnostic'), 'Unrecognized diagnostic text was shown');
      assert(!factValue('Failure reason (0 recorded attempts)'), 'A summary count was treated as failure evidence');
    }
  }],
  ['run record distinguishes upstream HTTP errors from interrupted delivery', async () => {
    await openFailureRecord('en', 'postcommit_transport_failed', () => ({
      facts: [
        attemptFact(1, { upstream_http_status: 404, interrupted_after_send: false, timeout: null }),
        attemptFact(2, { upstream_http_status: null, interrupted_after_send: true, timeout: 'attempt_deadline' }),
        terminalFact('postcommit_transport_failed'),
      ],
      projection_partial: false, next_cursor: null,
    }));
    await until(() => factValue('Attempt 2'), 'attempt failure details');
    assert(factValue('Result') === 'Response delivery interrupted', 'Interrupted delivery lost the request outcome');
    assert(factValue('Attempt 1') === 'Upstream returned HTTP 404', 'HTTP error lost its attempt identity');
    assert(factValue('Attempt 2') === 'Interrupted after sending · Attempt timed out', 'Interruption lost the recorded timeout');
    assert(!factValue('Failure reason (0 recorded attempts)'), 'An attempt failure was shown as a zero-attempt failure');
  }],
  ['returning to the mounted Sessions page reads a newly arrived request-scoped session', async () => {
    await fresh(control => { seedSimple(control); });
    await until(() => rows().length === 1, 'initial row');
    const first = queryOf(reads('sessions')[0]);
    c().showHome();
    seedLater(c(), Date.now() + 30);
    await pause(160);
    c().showSessions();
    await until(() => rows().length === 2, 'new session after navigation');
    const latest = queryOf(reads('sessions').at(-1));
    assert(latest.to_ms > first.to_ms, 'Navigation reused the mounted query window');
  }],
  ['Codex setup envelope is folded while the real prompt titles the session', async () => {
    const prelude = '<recommended_plugins>plugins</recommended_plugins>\n# AGENTS.md instructions\n\n<INSTRUCTIONS>rules</INSTRUCTIONS>\n<environment_context>cwd</environment_context>';
    await fresh(control => {
      const sessionId = 'observation-session/codex-context';
      const first = control.makeRequest(sessionId, 0, Date.now() - 60_000);
      control.requests[sessionId] = [first];
      seedUserText(control, first, prelude);
      const secondId = `${first.request_id}/question`;
      control.catalog[first.request_id].push({ content_id: secondId, role: 'user', kind: 'text', state: 'complete', direction: 'ingress', media_type: 'text/plain', message_occurrence_id: '2', message_ordinal: 2, part_ordinal: 1 });
      control.texts[secondId] = 'Run one tool and reply HIR-TOOL-OK-SEP21';
    });
    await until(() => rows()[0]?.textContent.includes('Run one tool'), 'real user title');
    rows()[0].click();
    await until(() => document.querySelector('.message-context'), 'Codex context disclosure');
    const firstMessage = document.querySelector('.transcript-body .message');
    assert(firstMessage?.querySelector('.message-role')?.textContent.includes('Agent 附加上下文'), 'Context is mislabeled as the user question');
    assert(!firstMessage?.innerText.includes('plugins'), 'Codex context expanded by default');
    assert(document.querySelector('.transcript-body')?.textContent.includes('Run one tool'), 'Real user question missing');
    firstMessage.querySelector('summary').click();
    await until(() => firstMessage.textContent.includes('plugins'), 'original Codex context available on expansion');
  }],
  ['continue reading crosses a tool response into the final assistant request', async () => {
    await fresh(control => {
      const sessionId = 'observation-session/tool-turn';
      const first = control.makeRequest(sessionId, 0, Date.now() - 60_000);
      const second = control.makeRequest(sessionId, 1, Date.now() - 50_000);
      control.requests[sessionId] = [first, second];
      seedUserText(control, first, 'Run one tool and report the result');
      const mediaType = 'application/vnd.hiroute.model-stream-event+json;version=1';
      control.catalog[first.request_id].push({ content_id: `${first.request_id}/tool`, role: 'assistant', kind: 'tool_call_finished', state: 'complete', direction: 'response_delivered', media_type: mediaType, message_occurrence_id: '2', message_ordinal: 2, part_ordinal: 1 });
      control.texts[`${first.request_id}/tool`] = JSON.stringify({ schema_version: 'hiroute.model-stream-event/v1', sequence: 1, event: { kind: 'tool_call_finished', logical_id: 'tool/exec', name: 'exec_command', namespace: '', arguments: { cmd: 'printf ok' } } });
      const input = `${second.request_id}/provider-state`;
      const toolField = `${second.request_id}/tool-name`;
      control.catalog[second.request_id] = [
        { content_id: input, role: 'assistant', kind: 'provider_state', state: 'complete', direction: 'request_input', media_type: 'application/json', message_occurrence_id: '1', message_ordinal: 1, part_ordinal: 0 },
        { content_id: toolField, role: 'assistant', kind: 'tool_call_name', state: 'complete', direction: 'request_input', media_type: 'text/plain', message_occurrence_id: '1', message_ordinal: 1, part_ordinal: 1 },
      ];
      control.texts[input] = '{"type":"thinking","signature":"private-signature-marker"}';
      control.texts[toolField] = 'functions.exec';
      ['HIR', '-', 'TO', 'OL', '-', 'OK', '-', 'SEP', '21'].forEach((fragment, index) => {
        const contentId = `${second.request_id}/delta-${index}`;
        control.catalog[second.request_id].push({ content_id: contentId, role: 'assistant', kind: 'text_delta', state: 'complete', direction: 'response_delivered', media_type: mediaType, message_occurrence_id: '2', message_ordinal: 2, part_ordinal: index });
        control.texts[contentId] = JSON.stringify({ schema_version: 'hiroute.model-stream-event/v1', sequence: index + 1, event: { kind: 'text_delta', index: 0, text: fragment } });
      });
      const finished = `${second.request_id}/finished`;
      control.catalog[second.request_id].push({ content_id: finished, role: 'assistant', kind: 'text_finished', state: 'complete', direction: 'response_delivered', media_type: mediaType, message_occurrence_id: '2', message_ordinal: 2, part_ordinal: 9 });
      control.texts[finished] = JSON.stringify({ schema_version: 'hiroute.model-stream-event/v1', sequence: 10, event: { kind: 'text_finished', index: 0, text: 'HIR-TOOL-OK-SEP21' } });
    });
    await until(() => rows().length === 1, 'tool session row');
    rows()[0].click();
    await until(() => document.querySelector('.transcript-body .tool-block')?.textContent.includes('exec_command'), 'first request tool event');
    const toolBlock = document.querySelector('.transcript-body .tool-block');
    assert(visible(toolBlock), 'Tool-first execution summary is hidden with technical context');
    assert(!toolBlock.closest('.transcript-context'), 'Tool-first execution summary is nested in collapsed context');
    assert(!document.querySelector('.transcript-body')?.textContent.includes('HIR-TOOL-OK-SEP21'), 'final response appeared before reading the next request');
    const next = button('继续读取下一请求');
    assert(next, 'No continuation after the first request body ended');
    next.click();
    await until(() => document.querySelector('.session-detail')?.innerText.includes('HIR-TOOL-OK-SEP21'), 'final assistant response');
    assert(document.querySelector('.session-detail')?.innerText.includes('exec_command'), 'Continuing removed the earlier tool response');
    assert(document.querySelector('.session-detail')?.innerText.match(/HIR-TOOL-OK-SEP21/g)?.length === 1, 'Delta fragments duplicated the finished answer');
    assert(!document.querySelector('.session-detail')?.innerText.includes('private-signature-marker'), 'Provider state leaked into the transcript');
    assert(!document.querySelector('.session-detail')?.innerText.includes('functions.exec'), 'Tool metadata expanded as an answer');
    assert(document.querySelector('.transcript-context'), 'Canonical tool fields lacked a context disclosure');
  }],
  ['turn excerpt follows the retained input position and never a late context envelope', async () => {
    for (const state of ['matched', 'literal-prefix', 'legacy', 'unavailable']) {
      const id = `request/native-position-${state}`;
      const question = state === 'literal-prefix'
        ? 'Time sampled while preparing is text I want you to explain.' : 'Add --since to the export command.';
      await fresh(control => {
        seedSimple(control);
        const item = (content_id, message_ordinal) => ({ content_id, message_ordinal,
          message_occurrence_id: content_id, part_ordinal: 0, role: 'user', kind: 'text',
          state: 'complete', direction: 'request_input', media_type: 'text/plain' });
        const contents = [item('actual-question', 1), item('runtime-supplement', 2), item('time-supplement', 3)];
        Object.assign(control.texts, { 'actual-question': question,
          'runtime-supplement': 'Current runtime context. Current working directory: /work/example',
          'time-supplement': 'Time sampled while preparing turn 1, step 1: Browser time zone: example' });
        control.views.catalog = query => query.request_id !== id ? control.defaultRead('catalog', query) : {
          contents, roots_partial: false, next_cursor: null,
          ...(state === 'legacy' ? {} : { input_selection: { version: 1,
            evidence: state === 'unavailable' ? 'unavailable' : 'native_matched',
            message_ordinal: state === 'unavailable' ? null : 1, source_unverified: true } }),
        };
      });
      c().showRequestExcerpt(id);
      const expected = ['legacy', 'unavailable'].includes(state) ? '本轮输入位置未记录' : question;
      await until(() => document.querySelector('.routing-quote')?.textContent.includes(expected), `excerpt ${state}`);
      const quote = document.querySelector('.routing-quote').textContent;
      assert(!quote.includes('Current runtime context') && !quote.includes('Browser time zone'), 'Supplement became the turn question');
      assert(reads('catalog').some(call => queryOf(call).request_id === id && queryOf(call).include_input_selection === true), 'Position evidence was not explicitly requested');
      assert(!reads('content').some(call => ['runtime-supplement', 'time-supplement'].includes(queryOf(call).content_id)), 'Excerpt read unrelated context bodies');
      assert(c().texts['time-supplement'].startsWith('Time sampled'), 'Original context was rewritten');
    }
  }],
  ['joint quality stays scored without creating an individual model average', async () => {
    await fresh(control => {
      seedSimple(control);
      control.views.plan_quality = () => ({ samples: [], next_cursor: null, summary: {
        models: [{ execution: { plan_revision: 1, selected_branch_id: 'smart_saving',
          executed_branch_id: null, group: null, candidate_index: null,
          model_configuration_id: null, profile_digest: null, attribution: 'mixed' },
          native_model: null, reasoning_profile_id: null, average_score: null,
          scored_stage_count: 1, unrated_stage_count: 0 }],
        scored_stage_count: 1, unrated_stage_count: 0, session_count: 1, available_revisions: [1],
      } });
    });
    c().showQualityPlan();
    await until(() => document.querySelector('.quality-model-average')?.textContent.includes('不归属单模型'), 'joint attribution remains explicit');
    assert(document.querySelector('.quality-scope-meta').textContent.includes('1 完整评分'), 'Joint stage was declared unrated');
    assert(document.querySelector('.quality-model-name').textContent.includes('多个执行模型'), 'One model was invented');
    assert(!document.querySelector('.quality-model-average strong'), 'Joint score became a model capability average');
  }],
  ['initial decision stays Regular after an actual Primary relay and composite grading', async () => {
    const session = 'observation-session/initial-versus-actual';
    await fresh(control => {
      const request = control.makeRequest(session, 0, Date.now() - 1000,
        { final_native_model: 'actual-primary-model', within_request_fallback: true });
      control.requests[session] = [request];
      seedUserText(control, request, 'The real opening question');
      control.views.routing_timeline = () => ({ complete: true, watermark: 'mixed-grade', turns: [{
        turn_id: request.request_id, agent_turn_id: 'turn/mixed', segment_id: 'segment/mixed',
        started_at_ms: request.started_at_ms, finished_at_ms: Date.now(), boundary: 'new_user_message',
        plan_id: 'plan/fixture', plan_revision: 1, branch_id: 'smart_saving', model_configuration_id: null,
        reasoning_profile_id: null, group: null,
        selection: { execution_group: 'regular', simple_probability: 1, simple_threshold_millis: 900,
          selection_reason: 'simple_task', historical_protection: { outcome: 'suppressed', previous_score: 0.11,
            competence_floor_millis: 500, applicability_probability: 0.26, applicability_boundary_millis: 500 } },
        tool_continuations: 0, relays: [{ request_id: request.request_id, from_model: 'initial-regular-model', to_model: 'actual-primary-model' }],
        assessment_state: 'scored', assessment: { score: 0.94, partial: false, target_from_turn_id: 'turn/mixed',
          target_through_turn_id: 'turn/mixed', target_from_ordinal: 1, target_through_ordinal: 1 },
        competence_floor_millis: 500, protected_turn_ids: [], status: 'completed',
        requests: [{ request_id: request.request_id, started_at_ms: request.started_at_ms, duration_ms: 10,
          native_model: 'actual-primary-model', input_tokens: 1, output_tokens: 1, cache_read_tokens: 0,
          cache_read_share: 0, costs: [], outcome: 'accepted' }],
        transitions: [], cost_by_model: [], evidence_partial: false, content_digest: 'mixed-membership',
      }] });
    });
    await until(() => rows().length === 1, 'mixed session'); rows()[0].click();
    await until(() => document.querySelector('.routing-judgments strong'), 'initial decision explanation');
    const arrow = document.querySelector('.routing-judgments strong').textContent;
    assert(arrow.includes('常规') && !arrow.includes('主力') && !arrow.includes('actual-primary-model'), 'Eventual execution overwrote the initial decision');
    assert(document.querySelector('.routing-detail-head').textContent.includes('actual-primary-model'), 'Actual accepted executor was hidden');
    assert(document.querySelector('.routing-detail-facts').textContent.includes('1 次请求内接力'), 'Real relay was removed');
    assert(document.querySelector('.routing-turn-detail').textContent.includes('不计入单模型能力'), 'Composite quality was presented as one model capability');
    document.querySelector('.routing-quote').scrollIntoView({ block: 'center' });
    await until(() => document.querySelector('.routing-quote')?.textContent.includes('The real opening question'), 'actual opening excerpt');
  }],


  ['semantic captures show imported context without attributing it and keep accepted final text', async () => {
    await fresh(control => {
      const session = 'observation-session/semantic-archive';
      const request = control.makeRequest(session, 0, Date.now() - 1000, { final_native_model: 'actual-primary-model' });
      control.requests[session] = [request];
      seedUserText(control, request, 'Current semantic question');
      const item = (id, ordinal, role, kind, direction, media, capture) => ({ content_id: id, message_occurrence_id: String(ordinal), message_ordinal: ordinal, part_ordinal: 0, role, kind, direction, media_type: media, state: 'complete', capture });
      const context = `${request.request_id}/context`;
      const delta = `${request.request_id}/delta`;
      const terminal = `${request.request_id}/terminal`;
      control.catalog[request.request_id].unshift(item(context, 0, 'assistant', 'text', 'request_input', 'text/plain', { context_only: true, boundary_verified: false }));
      control.catalog[request.request_id].push(item(delta, 2, 'assistant', 'text_delta', 'response_delivered', 'application/vnd.hiroute.model-stream-event+json;version=1'));
      control.catalog[request.request_id].push({ ...item(terminal, 2, 'assistant', 'text_finished', 'response_delivered', 'application/vnd.hiroute.semantic-terminal+json;version=1'), part_ordinal: 1 });
      control.texts[context] = 'Imported answer without executor evidence';
      control.texts[delta] = JSON.stringify({ schema_version: 'hiroute.model-stream-event/v1', sequence: 1, event: { kind: 'text_delta', index: 0, text: 'SEMANTIC-ACCEPTED-FINAL' } });
      control.texts[terminal] = JSON.stringify({ schema_version: 'hiroute.semantic-terminal/v1', sequence: 2, text_source: 'accepted_segments', event: { kind: 'text_finished', index: 0, status: 'completed', annotations: [] } });
    });
    await until(() => rows().length === 1, 'semantic archive session'); rows()[0].click();
    await until(() => document.querySelector('.transcript-body')?.innerText.includes('SEMANTIC-ACCEPTED-FINAL'), 'accepted semantic text');
    const messages = [...document.querySelectorAll('.transcript-body .message')];
    const imported = messages.find(item => item.textContent.includes('Imported answer'));
    assert(imported?.textContent.includes('历史上下文 · 执行模型未知'), 'Imported context claims an executing model');
    assert(!imported.querySelector('.badge.info'), 'Current executor leaked onto imported history');
    assert(document.querySelector('.transcript-body').innerText.match(/SEMANTIC-ACCEPTED-FINAL/g)?.length === 1, 'Terminal metadata erased or duplicated accepted text');
    assert(!document.querySelector('.transcript-body').innerText.includes('accepted_segments'), 'Terminal metadata leaked as an answer');
    assert(reads('catalog').some(call => queryOf(call).include_semantic_metadata), 'Reader did not opt in to semantic provenance');
  }],


  ['continuation excerpt reads the proven one-hop input owner without guessing another user message', async () => {
    let source;
    const continuation = 'request/semantic-tool-continuation';
    await fresh(control => {
      seedSimple(control);
      source = control.requests['observation-session/simple'][0].request_id;
      seedUserText(control, control.requests['observation-session/simple'][0], 'The retained opening question');
      const anchor = { source_request_id: source, message_occurrence_id: '1' };
      const [original] = control.catalog[source];
      control.views.catalog = query => {
        if (query.request_id === continuation) return {
          contents: query.cursor ? [] : [{ ...original, content_id: 'carried-user', message_ordinal: 8,
            capture: { context_only: true, boundary_verified: false, input_anchor_id: '1' } }],
          roots_partial: false, next_cursor: query.cursor ? null : 'continuation-page-2', input_anchor: anchor,
          input_selection: { version: 1, evidence: 'unavailable', message_ordinal: null, source_unverified: true },
        };
        if (query.request_id === source) return {
          contents: query.cursor ? [original] : [{ ...original, content_id: 'same-source-ordinal', message_occurrence_id: 'other' }],
          roots_partial: false, next_cursor: query.cursor ? null : 'source-page-2',
          input_anchor: { source_request_id: 'request/second-hop', message_occurrence_id: '1' },
        };
        return control.defaultRead('catalog', query);
      };
    });
    const beforeExcerpt = c().commands.length;
    c().showRequestExcerpt(continuation);
    await until(() => document.querySelector('.routing-quote')?.textContent.includes('The retained opening question'), 'one-hop retained opening excerpt');
    const excerptReads = view => c().commands.slice(beforeExcerpt).filter(call => call.command === 'observation_read' && call.payload.request?.intent?.view === view);
    const calls = excerptReads('catalog').map(queryOf);
    assert(calls.some(query => query.request_id === continuation && query.include_semantic_metadata), 'Continuation lookup omitted semantic metadata');
    assert(calls.some(query => query.request_id === source && query.include_semantic_metadata && query.cursor === 'source-page-2'), 'Source lookup did not page to the retained input');
    assert(!calls.some(query => query.request_id === 'request/second-hop'), 'Excerpt followed a second hop');
    assert(!excerptReads('content').some(call => ['carried-user', 'same-source-ordinal'].includes(queryOf(call).content_id)), 'Excerpt loaded a context copy or ordinal decoy');
  }],

  ['continuation excerpts reject conflicting forks and discard delayed source pages at request switch', async () => {
    const continuation = 'request/anchored-navigation';
    const replacement = 'request/replacement-input';
    const old = deferred();
    let source, sourcePart, conflicting = true;
    await fresh(control => {
      seedSimple(control);
      const original = control.requests['observation-session/simple'][0];
      source = original.request_id;
      seedUserText(control, original, 'Delayed original question');
      [sourcePart] = control.catalog[source];
      seedUserText(control, { ...original, request_id: replacement }, 'Replacement question');
      control.views.catalog = query => {
        if (query.request_id === continuation) return {
          contents: [], roots_partial: false, next_cursor: null,
          input_anchor: { source_request_id: source, message_occurrence_id: '1' },
        };
        if (query.request_id === source && conflicting) return {
          contents: [{ ...sourcePart, fork_id: 'original' }, { ...sourcePart, content_id: 'forked', fork_id: 'forked' }],
          roots_partial: false, next_cursor: null,
        };
        return control.defaultRead('catalog', query);
      };
      // Let the mounted session's title finish before delaying the direct
      // excerpt read. A never-settling background read would block mock IPC.
      control.views.content = query => query.request_id === source && !conflicting ? old.promise : control.defaultRead('content', query);
    });
    const beforeExcerpt = c().commands.length;
    c().showRequestExcerpt(continuation);
    await until(() => document.querySelector('.routing-quote [data-content-state]')?.dataset.contentState === 'pending', 'conflicting source remains unavailable');
    const excerptReads = view => c().commands.slice(beforeExcerpt).filter(call => call.command === 'observation_read' && call.payload.request?.intent?.view === view);
    assert(!excerptReads('content').some(call => queryOf(call).request_id === source), 'An ambiguous source fork was read');
    conflicting = false;
    window.dispatchEvent(new Event('hiroute-content-invalidated'));
    await until(() => excerptReads('content').some(call => queryOf(call).request_id === source), 'pending one-hop body');
    c().showRequestExcerpt(replacement);
    await until(() => document.querySelector('.routing-quote')?.textContent.includes('Replacement question'), 'replacement request excerpt');
    old.resolve(c().defaultRead('content', { request_id: source, content_id: sourcePart.content_id }));
    await tick();
    assert(document.querySelector('.routing-quote')?.textContent.includes('Replacement question'), 'Old request overwrote the replacement');
    assert(!document.querySelector('.routing-quote')?.textContent.includes('Delayed original question'), 'Delayed source appeared under another request');
  }],

  ['referenced partial input stays pending and refreshes until its source is complete', async () => {
    for (const partial of ['root', 'part', 'missing', 'source-race', 'wrong-body', 'deleted-body']) {
      let source, complete = false;
      const continuation = `request/partial-input-${partial}`;
      await fresh(control => {
        seedSimple(control);
        const original = control.requests['observation-session/simple'][0];
        source = original.request_id;
        seedUserText(control, original, 'Retained input prefix');
        control.views.catalog = query => {
          if (query.request_id === continuation) return {
            contents: [{ content_id: 'retry-answer', role: 'assistant', kind: 'text_delta', state: 'complete', direction: 'response_delivered', media_type: 'text/plain', message_occurrence_id: 'reply' }], roots_partial: !complete && partial === 'missing', next_cursor: null,
            input_selection: { version: 1, evidence: 'native_matched', message_ordinal: 8, source_unverified: true },
            ...(!complete && partial === 'missing' ? {} : { input_anchor: { source_request_id: source, message_occurrence_id: '1' } }),
          };
          const page = control.defaultRead('catalog', query);
          if (query.request_id !== source) return page;
          return { ...page, roots_partial: !complete && partial === 'root',
            contents: !complete && partial === 'source-race' ? [] : page.contents.map(item => ({ ...item, state: !complete && partial === 'part' ? 'partial' : item.state })) };
        };
        control.views.content = query => {
          const page = control.defaultRead('content', query);
          if (complete || query.request_id !== source) return page;
          if (partial === 'wrong-body') return { ...page, message_occurrence_id: 'another-message' };
          if (partial === 'deleted-body') return { ...page, state: 'deleted' };
          return page;
        };
      });
      const sourceReads = reads('catalog').filter(call => queryOf(call).request_id === source).length;
      c().showRequestExcerpt(continuation);
      if (partial === 'missing') await until(() => document.querySelector('.routing-quote [data-content-state]')?.dataset.contentState === 'pending', 'unavailable source remains incomplete');
      else await until(() => reads('catalog').filter(call => queryOf(call).request_id === source).length > sourceReads, `${partial} source lookup`);
      if (['root', 'part'].includes(partial)) await until(() => document.querySelector('.routing-quote')?.textContent.includes('Retained input prefix'), `${partial} source prefix`);
      else await until(() => document.querySelector('.routing-quote [data-content-state]')?.dataset.contentState === 'pending', `${partial} source unavailable`);
      assert(document.querySelector('.routing-quote [data-content-state]')?.dataset.contentState === 'pending', `${partial} source was falsely complete`);
      if (['wrong-body', 'deleted-body'].includes(partial)) assert(!document.querySelector('.routing-quote')?.textContent.includes('Retained input prefix'), `${partial} source leaked through a later read`);
      const before = reads('catalog').filter(call => queryOf(call).request_id === continuation).length;
      complete = true;
      await until(() => reads('catalog').filter(call => queryOf(call).request_id === continuation).length > before, `${partial} source refresh`);
      await until(() => document.querySelector('.routing-quote [data-content-state]')?.dataset.contentState === 'ready', `${partial} source resolves after completion`);
    }
  }],

];

export const sessionWindowScenarioCount = scenarios.length;

export function runAssessmentCoverageScenario() {
  const index = scenarios.findIndex(([name]) => name.startsWith('quality assessment coverage distinguishes'));
  if (index < 0) throw new Error('Assessment coverage scenario is missing');
  return runSessionWindowScenarios(index, index + 1);
}

export function runSemanticCaptureScenario() {
  const index = scenarios.findIndex(([name]) => name.startsWith('semantic captures show imported context'));
  if (index < 0) throw new Error('Semantic capture scenario is missing');
  return runSessionWindowScenarios(index, index + 1);
}

export async function runSessionWindowScenarios(start = 0, end = Infinity) {
  const results = [];
  for (const [name, run] of scenarios.slice(start, end)) {
    try { await run(); results.push({ name, state: 'green' }); }
    catch (error) { results.push({ name, state: 'red', error: error.message }); }
  }
  return { evidence: 'React components + mock IPC only; not native/Tauri and not the real daemon', tests: results.length, passed: results.filter(item => item.state === 'green').length, failed: results.filter(item => item.state === 'red').length, results };
}
