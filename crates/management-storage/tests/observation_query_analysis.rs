//! Compare the production analysis ports using the original Gateway usage.
//! Each adapter must spend its own signed cursors and scope tokens.
use hiroute_domain::*;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

#[path = "observation_query_analysis/fixture.rs"]
mod fixture;
#[path = "observation_query_analysis/lifecycle.rs"]
mod lifecycle;
#[path = "observation_query_analysis/money.rs"]
mod money;
use fixture::Fixture;

#[derive(Default)]
struct Trace {
    pages: Vec<(String, Value)>,
    // Separate namespaces, retained across the entire scenario. A changed E or
    // an incorrectly reused P must change the trace, even if both are non-null.
    ids: BTreeMap<&'static str, BTreeMap<String, usize>>,
}

impl Trace {
    fn page(&mut self, label: &str, page: &ObservationAnalysisPageV1) {
        assert!(
            page.next_cursor.is_none(),
            "{label}: unconsumed continuation"
        );
        self.record(label, page, false);
    }

    /// Compare the continuation edge by its presence here and its actual target
    /// on the next call. The caller passes the untouched token to this adapter.
    fn paged(&mut self, label: &str, page: &mut ObservationAnalysisPageV1) -> Option<String> {
        let cursor = page.next_cursor.take();
        self.record(label, page, cursor.is_some());
        cursor
    }

    fn record(&mut self, label: &str, page: &ObservationAnalysisPageV1, continues: bool) {
        let mut value = serde_json::to_value(page).unwrap();
        for field in [
            "analysis_scope",
            "relation_watermark",
            "numeric_watermark",
            "price_capture_ref",
        ] {
            if !value[field].is_null() {
                let map = self.ids.entry(field).or_default();
                let ordinal = map.len();
                value[field] = json!(map.entry(value[field].to_string()).or_insert(ordinal));
            }
        }
        // This typed continuation is skipped by the public DTO serializer.
        value["price_capture_request"] = json!(page.price_capture_request.as_ref().map(|r| (
            &r.currency,
            &r.plan_id,
            &r.reference_binding_id
        )));
        self.pages.push((
            label.to_owned(),
            json!({"page":value, "continues":continues}),
        ));
    }
}

fn read(f: &Fixture, q: &ObservationAnalysisQueryV1) -> ObservationAnalysisPageV1 {
    let initial = q.analysis_scope.is_none() && q.cursor.is_none();
    f.port()
        .observation_analysis(&f.reader, q, initial.then_some(&f.range), None, f.now)
        .unwrap_or_else(|e| panic!("{:?} query failed: {e:?}", q.view))
}

fn follow(view: AnalysisViewV1, scope: &str) -> ObservationAnalysisQueryV1 {
    let mut q = ObservationAnalysisQueryV1::new(view);
    q.analysis_scope = Some(scope.to_owned());
    q
}

fn browse(f: &mut Fixture, trace: &mut Trace) {
    let expected = f.requests.clone();
    let mut q = ObservationAnalysisQueryV1::new(AnalysisViewV1::Conversations);
    q.limit = 1;
    let mut page = read(f, &q);
    let scope = page.analysis_scope.clone().expect("initial scope");
    let lease = page.expires_at_ms.expect("fixed lease");
    let relation = page.relation_watermark.expect("R");
    let mut cursors = BTreeSet::new();
    for (i, expected_request) in expected.iter().enumerate() {
        assert_eq!(page.analysis_scope.as_deref(), Some(scope.as_str()));
        assert_eq!(page.expires_at_ms, Some(lease));
        assert_eq!(page.relation_watermark, Some(relation));
        assert_eq!(page.conversations.len(), 1);
        let group = &page.conversations[0];
        assert_eq!(group.analysis_session_id, expected_request.session_id);
        assert_eq!((group.request_count, group.member_count), (1, 1));
        assert_eq!(group.members.len(), 1);
        assert_eq!(group.members[0].session_id, expected_request.session_id);

        // Compare continuation by executing it. Both sides must return one
        // item per page, the exact expected order and the same terminal page.
        let cursor = trace.paged(&format!("conversations[{i}]"), &mut page);
        assert_eq!(cursor.is_some(), i + 1 < expected.len());
        if let Some(cursor) = cursor {
            assert!(cursors.insert(cursor.clone()), "repeated cursor");
            q.cursor = Some(cursor);
            if i == 0 {
                f.reopen();
                let mut wrong_view = q.clone();
                wrong_view.view = AnalysisViewV1::Routing;
                assert_eq!(
                    f.port()
                        .observation_analysis(&f.reader, &wrong_view, None, None, f.now)
                        .unwrap_err(),
                    ObservationQueryError::InvalidQuery
                );
            }
            page = read(f, &q);
        }
    }
    for (i, selected) in expected.iter().enumerate() {
        let mut detail = follow(AnalysisViewV1::Conversation, &scope);
        detail.session_id = Some(selected.session_id.clone());
        let page = read(f, &detail);
        assert_eq!(page.analysis_scope.as_deref(), Some(scope.as_str()));
        assert_eq!(page.requests.len(), 1);
        let row = &page.requests[0];
        assert_eq!(row.request.request_id, selected.request_id);
        if i == 0 {
            assert_eq!(row.content.len(), 1);
            assert_eq!(row.content[0].text.as_deref(), Some(fixture::TEXT));
            assert_eq!(row.content_state, "complete");
        } else {
            assert!(row.content.is_empty());
            assert_eq!(row.content_state, "not_observed");
        }
        trace.page(&format!("conversation[{i}]"), &page);
    }

    let mut routing = follow(AnalysisViewV1::Routing, &scope);
    routing.include_decision_failure = true;
    let routes = read(f, &routing);
    let ids = routes
        .transitions
        .iter()
        .map(|t| &t.request_id)
        .collect::<BTreeSet<_>>();
    assert_eq!(ids, expected.iter().map(|r| &r.request_id).collect());
    assert_eq!(
        routes.transition_counts.values().sum::<u64>(),
        routes.transitions.len() as u64
    );
    trace.page("routing", &routes);
    routing.request_id = Some(expected[1].request_id.clone());
    let one = read(f, &routing);
    assert!(!one.transitions.is_empty());
    assert!(
        one.transitions
            .iter()
            .all(|t| t.request_id == expected[1].request_id)
    );
    assert_eq!(one.transition_counts, routes.transition_counts);
    trace.page("routing by request", &one);

    let switches = read(f, &follow(AnalysisViewV1::Switches, &scope));
    assert_eq!(switches.transition_counts, routes.transition_counts);
    assert!(
        switches.transitions.is_empty(),
        "single-attempt requests in independent sessions"
    );
    trace.page("switches before native continuation", &switches);

    let mut search = ObservationAnalysisQueryV1::new(AnalysisViewV1::Conversations);
    search.query = Some(" NeEdLe ".into());
    let matches = read(f, &search);
    assert_eq!(matches.conversations.len(), 1);
    assert_eq!(
        matches.conversations[0].analysis_session_id,
        expected[0].session_id
    );
    trace.page("keyword match", &matches);
    let scope = matches.analysis_scope.unwrap();
    let detail = read(f, &follow(AnalysisViewV1::Conversation, &scope));
    assert_eq!(detail.requests.len(), 1);
    assert_eq!(
        detail.requests[0].request.request_id,
        expected[0].request_id
    );
    trace.page("keyword population drill-down", &detail);
    search.query = Some("absent-from-t95".into());
    let missing = read(f, &search);
    assert!(missing.conversations.is_empty());
    trace.page("keyword miss", &missing);
    search.analysis_scope = Some(scope);
    assert_eq!(
        f.port()
            .observation_analysis(&f.reader, &search, None, None, f.now)
            .unwrap_err(),
        ObservationQueryError::InvalidQuery
    );
}

#[derive(Clone, Copy)]
enum Scenario {
    Browse,
    Money,
    Lease,
    Lifecycle,
}

async fn exercise(mut fixture: Fixture, scenario: Scenario) -> Trace {
    let mut trace = Trace::default();
    match scenario {
        Scenario::Browse => browse(&mut fixture, &mut trace),
        Scenario::Money => money::run(&mut fixture, &mut trace).await,
        Scenario::Lease => lifecycle::run_lease(&mut fixture, &mut trace),
        Scenario::Lifecycle => lifecycle::run(&mut fixture, &mut trace).await,
    }
    assert!(!trace.pages.is_empty());
    trace
}

async fn compare(scenario: Scenario) {
    let local = exercise(Fixture::local(), scenario).await;
    let pg = exercise(Fixture::pg().await, scenario).await;
    assert_eq!(pg.pages.len(), local.pages.len());
    for ((p, actual), (l, expected)) in pg.pages.iter().zip(&local.pages) {
        assert_eq!(p, l);
        assert_eq!(actual, expected, "PG differs from Local at {l}");
    }
}

#[tokio::test]
#[ignore = "requires the retained T95 direct usage capture"]
async fn local_browse() {
    exercise(Fixture::local(), Scenario::Browse).await;
}

#[tokio::test]
#[ignore = "requires the retained T95 direct usage capture"]
async fn local_money() {
    exercise(Fixture::local(), Scenario::Money).await;
}

#[tokio::test]
#[ignore = "requires the retained T95 direct usage capture"]
async fn local_lifecycle() {
    exercise(Fixture::local(), Scenario::Lifecycle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires isolated PostgreSQL and the retained T95 direct usage capture"]
async fn pg_browse() {
    compare(Scenario::Browse).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires isolated PostgreSQL and the retained T95 direct usage capture"]
async fn pg_money() {
    compare(Scenario::Money).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires isolated PostgreSQL and the retained T95 direct usage capture"]
async fn pg_lifecycle() {
    compare(Scenario::Lifecycle).await;
}

#[tokio::test]
#[ignore = "requires the retained T95 direct usage capture"]
async fn local_lease() {
    exercise(Fixture::local(), Scenario::Lease).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires isolated PostgreSQL and the retained T95 direct usage capture"]
async fn pg_lease() {
    compare(Scenario::Lease).await;
}
