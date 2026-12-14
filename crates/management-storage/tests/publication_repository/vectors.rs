//! Acceptance vectors for the existing synchronous PublicationRepositoryPort.
//! The opener must return a fresh connection to the same isolated repository.

use std::sync::Barrier;
use std::thread;

use hiroute_domain::{
    AliasRegistryV1, GatewayPublicationRevision, GatewayPublicationV1, PortErrorCode, PortResult,
    PreparePublicationOutcome, PublicationRecordV1, PublicationRepositoryPort, WorkspaceId,
};
use serde::Serialize;

#[derive(Debug, Serialize)]
pub struct CaseReceipt {
    pub id: &'static str,
    pub status: &'static str,
    pub assertions: Vec<&'static str>,
    pub observations: Vec<String>,
}

/// Run each case in a separate, initially empty workspace under `namespace`.
/// Errors identify the case and preserve the adapter's closed error code/context.
/// Connection abandonment is exercised after a committed prepare. Process crashes
/// and failures inside a storage transaction require additional host injection.
pub fn run<S, F>(open: &F, namespace: &str) -> Result<Vec<CaseReceipt>, String>
where
    S: PublicationRepositoryPort,
    F: Fn() -> Result<S, String> + Sync,
{
    let cases: [(&'static str, fn(&F, &WorkspaceId) -> Evidence); 5] = [
        ("same-version-same-digest", same_digest::<S, F>),
        ("same-version-different-digest", different_digest::<S, F>),
        ("stale-expected-revision", stale_expected::<S, F>),
        ("prepared-interruption", interrupted::<S, F>),
        ("restart-preserves-heads", restart::<S, F>),
    ];
    let mut receipts = Vec::new();
    for (id, vector) in cases {
        let workspace = WorkspaceId::parse(format!("{namespace}/{id}"))
            .map_err(|error| format!("{id}: {error}"))?;
        let (assertions, observations) =
            vector(open, &workspace).map_err(|error| format!("{id}: {error}"))?;
        receipts.push(CaseReceipt {
            id,
            status: "pass",
            assertions,
            observations,
        });
    }
    Ok(receipts)
}

type Evidence = Result<(Vec<&'static str>, Vec<String>), String>;

fn record(
    workspace: &WorkspaceId,
    revision: u64,
    epoch: u64,
) -> Result<PublicationRecordV1, String> {
    let revision = GatewayPublicationRevision::new(revision).map_err(|error| error.to_string())?;
    let mut publication = GatewayPublicationV1::new(
        workspace.clone(),
        revision,
        AliasRegistryV1::default(),
        Vec::new(),
    )
    .map_err(|error| error.to_string())?;
    // A second valid immutable content value at the same revision. This changes
    // canonical bytes and digest while retaining the workspace/authority identity.
    publication.authority_epoch = epoch;
    PublicationRecordV1::from_publication(workspace.clone(), &publication)
        .map_err(|error| error.to_string())
}

fn require(condition: bool, message: &str) -> Result<(), String> {
    if condition {
        Ok(())
    } else {
        Err(message.to_owned())
    }
}

fn read<T>(result: PortResult<T>) -> Result<T, String> {
    result.map_err(|error| error.to_string())
}

fn exact(
    actual: PortResult<Option<PublicationRecordV1>>,
    expected: Option<&PublicationRecordV1>,
    label: &str,
) -> Result<(), String> {
    let actual = read(actual)?;
    require(actual.as_ref() == expected, label)
}

fn conflict<T: std::fmt::Debug>(result: PortResult<T>, label: &str) -> Result<(), String> {
    match result {
        Err(error) if error.code == PortErrorCode::Conflict => Ok(()),
        other => Err(format!("{label}: expected Conflict, observed {other:?}")),
    }
}

fn activate<S: PublicationRepositoryPort>(
    store: &S,
    record: &PublicationRecordV1,
) -> Result<(), String> {
    read(store.mark_publication_active(
        &record.workspace_id,
        record.publication_revision,
        &record.digest,
    ))
}

fn seed<S: PublicationRepositoryPort>(
    store: &S,
    record: &PublicationRecordV1,
) -> Result<(), String> {
    require(
        read(store.prepare_publication(record, None))? == PreparePublicationOutcome::Created,
        "fresh workspace prepare must return Created",
    )?;
    activate(store, record)
}

/// Both connections finish opening before either operation begins. A failed
/// or panicking open still arrives at the barrier, so both workers can exit.
fn race<S, F, T, W>(open: &F, work: W) -> Result<[T; 2], String>
where
    S: PublicationRepositoryPort,
    F: Fn() -> Result<S, String> + Sync,
    T: Send,
    W: Fn(&S, usize) -> T + Sync,
{
    let barrier = Barrier::new(3);
    let worker = |index: usize| {
        let store = std::panic::catch_unwind(std::panic::AssertUnwindSafe(open));
        barrier.wait();
        let store = store.map_err(|_| "repository opener panicked".to_owned())??;
        Ok::<_, String>(work(&store, index))
    };
    thread::scope(|scope| {
        let first = scope.spawn(|| worker(0));
        let second = scope.spawn(|| worker(1));
        barrier.wait();
        let first = first
            .join()
            .map_err(|_| "first concurrent worker panicked".to_owned())?;
        let second = second
            .join()
            .map_err(|_| "second concurrent worker panicked".to_owned())?;
        Ok([first?, second?])
    })
}

fn same_digest<S, F>(open: &F, workspace: &WorkspaceId) -> Evidence
where
    S: PublicationRepositoryPort,
    F: Fn() -> Result<S, String> + Sync,
{
    let first = record(workspace, 1, 1)?;
    let outcomes = race(open, |store, _| store.prepare_publication(&first, None))?;
    require(
        outcomes
            .iter()
            .filter(|result| matches!(result, Ok(PreparePublicationOutcome::Created)))
            .count()
            == 1,
        "same-content race must create exactly one immutable record",
    )?;
    require(
        outcomes
            .iter()
            .filter(|result| matches!(result, Ok(PreparePublicationOutcome::ExistingSame)))
            .count()
            == 1,
        "same-content race peer must return ExistingSame",
    )?;
    let store = open()?;
    exact(
        store.prepared_publication(workspace),
        Some(&first),
        "prepared bytes differ after same-content race",
    )?;
    exact(
        store.active_publication(workspace),
        None,
        "prepare unexpectedly changed active",
    )?;
    activate(&store, &first)?;
    drop(store);
    let store = open()?;
    activate(&store, &first)?;
    // Existing exact prepared/active identity is checked before CAS in the local
    // owner. Retrying an already active exact record with None is ExistingSame.
    require(
        read(store.prepare_publication(&first, None))? == PreparePublicationOutcome::ExistingSame,
        "exact active retry must return ExistingSame before the stale-expected check",
    )?;
    exact(
        store.active_publication(workspace),
        Some(&first),
        "active bytes changed on retry",
    )?;
    exact(
        store.prepared_publication(workspace),
        None,
        "activation retained a prepared head",
    )?;
    exact(
        store.last_known_good_publication(workspace),
        None,
        "repeated activation invented an LKG",
    )?;
    let second = record(workspace, 2, 1)?;
    require(
        read(store.prepare_publication(&second, Some(first.publication_revision)))?
            == PreparePublicationOutcome::Created,
        "second revision must be prepared before the activation race",
    )?;
    drop(store);
    let activations = race(open, |store, _| {
        store.mark_publication_active(workspace, second.publication_revision, &second.digest)
    })?;
    require(
        activations.iter().all(Result::is_ok),
        &format!("both same-record concurrent activations must succeed: {activations:?}"),
    )?;
    let store = open()?;
    exact(
        store.active_publication(workspace),
        Some(&second),
        "concurrent activation changed exact revision 2 bytes",
    )?;
    exact(
        store.last_known_good_publication(workspace),
        Some(&first),
        "concurrent activation lost previous active revision 1",
    )?;
    exact(
        store.prepared_publication(workspace),
        None,
        "concurrent activation retained a prepared head",
    )?;
    Ok((
        vec![
            "one Created and one ExistingSame from independent concurrent connections",
            "exact active retry precedes expected-head CAS",
            "repeated activation preserves active and empty LKG",
            "two independent concurrent activations succeed and reopen with exact active=2 and LKG=1",
        ],
        vec![
            format!("prepare_outcomes={outcomes:?}"),
            format!("activation_outcomes={activations:?}"),
            format!(
                "reopen=fresh_connection active_revision=2 digest={} lkg_revision=1 digest={}",
                second.digest.as_str(),
                first.digest.as_str()
            ),
        ],
    ))
}

fn different_digest<S, F>(open: &F, workspace: &WorkspaceId) -> Evidence
where
    S: PublicationRepositoryPort,
    F: Fn() -> Result<S, String> + Sync,
{
    let first = record(workspace, 1, 1)?;
    let second = record(workspace, 1, 2)?;
    require(
        first.digest != second.digest && first.bytes != second.bytes,
        "competing inputs must have different authenticated bytes and digests",
    )?;
    let inputs = [&first, &second];
    let outcomes = race(open, |store, index| {
        store.prepare_publication(inputs[index], None)
    })?;
    let winner = match (&outcomes[0], &outcomes[1]) {
        (Ok(PreparePublicationOutcome::Created), Err(error))
            if error.code == PortErrorCode::Conflict =>
        {
            &first
        }
        (Err(error), Ok(PreparePublicationOutcome::Created))
            if error.code == PortErrorCode::Conflict =>
        {
            &second
        }
        _ => {
            return Err(format!(
                "different-content race requires one Created and one Conflict: {outcomes:?}"
            ));
        }
    };
    let loser = if winner == &first { &second } else { &first };
    let store = open()?;
    exact(
        store.prepared_publication(workspace),
        Some(winner),
        "winner's exact bytes were not retained",
    )?;
    conflict(
        store.prepare_publication(loser, None),
        "different-content prepared retry",
    )?;
    conflict(
        store.mark_publication_active(workspace, loser.publication_revision, &loser.digest),
        "activation with losing digest",
    )?;
    exact(
        store.active_publication(workspace),
        None,
        "losing activation changed active",
    )?;
    activate(&store, winner)?;
    conflict(
        store.prepare_publication(loser, None),
        "different-content active retry",
    )?;
    exact(
        store.active_publication(workspace),
        Some(winner),
        "losing retry replaced active bytes",
    )?;
    Ok((
        vec![
            "one Created and one typed Conflict for valid different content at the same revision",
            "losing digest cannot activate or replace immutable bytes",
        ],
        vec![
            format!("prepare_outcomes={outcomes:?}"),
            format!(
                "winner_digest={} loser_digest={}",
                winner.digest.as_str(),
                loser.digest.as_str()
            ),
        ],
    ))
}

fn stale_expected<S, F>(open: &F, workspace: &WorkspaceId) -> Evidence
where
    S: PublicationRepositoryPort,
    F: Fn() -> Result<S, String> + Sync,
{
    let first = record(workspace, 1, 1)?;
    let second = record(workspace, 2, 1)?;
    let third = record(workspace, 3, 1)?;
    let store = open()?;
    seed(&store, &first)?;
    conflict(
        store.prepare_publication(&second, None),
        "missing expected active",
    )?;
    exact(
        store.prepared_publication(workspace),
        None,
        "rejected prepare left a prepared record",
    )?;
    require(
        read(store.prepare_publication(&second, Some(first.publication_revision)))?
            == PreparePublicationOutcome::Created,
        "correct expected head must prepare revision 2",
    )?;
    activate(&store, &second)?;
    conflict(
        store.prepare_publication(&third, Some(first.publication_revision)),
        "stale expected revision 1",
    )?;
    exact(
        store.active_publication(workspace),
        Some(&second),
        "stale prepare changed active revision 2",
    )?;
    exact(
        store.last_known_good_publication(workspace),
        Some(&first),
        "stale prepare changed LKG revision 1",
    )?;
    exact(
        store.prepared_publication(workspace),
        None,
        "stale prepare left revision 3 prepared",
    )?;
    require(
        read(store.prepare_publication(&third, Some(second.publication_revision)))?
            == PreparePublicationOutcome::Created,
        "stale rejection poisoned the immutable revision key",
    )?;
    Ok((vec!["new record rejects missing or stale expected active with Conflict", "failed CAS leaves active/LKG/prepared intact", "retry with current expected head succeeds"],
        vec!["active_revision=2 lkg_revision=1 rejected_expected_revision=1 prepared_retry_revision=3".to_owned()]))
}

/// Set up active=2, LKG=1, prepared=3, then return at the committed prepare
/// boundary. A process driver can terminate immediately before any activation.
pub fn prepare_interruption<S: PublicationRepositoryPort>(
    store: &S,
    workspace: &WorkspaceId,
) -> Result<(), String> {
    let first = record(workspace, 1, 1)?;
    let second = record(workspace, 2, 1)?;
    let third = record(workspace, 3, 1)?;
    seed(store, &first)?;
    require(
        read(store.prepare_publication(&second, Some(first.publication_revision)))?
            == PreparePublicationOutcome::Created,
        "second revision must be newly prepared",
    )?;
    activate(store, &second)?;
    require(
        read(store.prepare_publication(&third, Some(second.publication_revision)))?
            == PreparePublicationOutcome::Created,
        "interruption input must have a committed prepared record",
    )
}

/// Check the durable boundary from a newly opened repository, optionally in a
/// distinct process. Reads authenticate exact records, including their bytes.
pub fn verify_interruption<S: PublicationRepositoryPort>(
    store: &S,
    workspace: &WorkspaceId,
) -> Result<(), String> {
    let first = record(workspace, 1, 1)?;
    let second = record(workspace, 2, 1)?;
    let third = record(workspace, 3, 1)?;
    exact(
        store.active_publication(workspace),
        Some(&second),
        "prepared interruption became active",
    )?;
    exact(
        store.last_known_good_publication(workspace),
        Some(&first),
        "prepared interruption replaced LKG",
    )?;
    exact(
        store.prepared_publication(workspace),
        Some(&third),
        "committed prepare disappeared after reopen",
    )?;
    require(
        read(store.prepare_publication(&third, Some(second.publication_revision)))?
            == PreparePublicationOutcome::ExistingSame,
        "prepared retry after reopen must be idempotent",
    )?;
    let fourth = record(workspace, 4, 1)?;
    conflict(
        store.prepare_publication(&fourth, Some(second.publication_revision)),
        "second pending record",
    )
}

fn interrupted<S, F>(open: &F, workspace: &WorkspaceId) -> Evidence
where
    S: PublicationRepositoryPort,
    F: Fn() -> Result<S, String> + Sync,
{
    let store = open()?;
    prepare_interruption(&store, workspace)?;
    drop(store);
    let store = open()?;
    verify_interruption(&store, workspace)?;
    Ok((vec!["connection abandonment after committed prepare preserves active=2 and LKG=1", "fresh connection sees exact prepared=3 without exposing it as active", "prepared retry is ExistingSame and a second pending record conflicts"],
        vec!["interruption=drop_connection_after_prepare_commit reopen=fresh_connection active_revision=2 lkg_revision=1 prepared_revision=3".to_owned(),
             "process_kill_and_in_transaction_abort=requires_host_injection".to_owned()]))
}

fn restart<S, F>(open: &F, workspace: &WorkspaceId) -> Evidence
where
    S: PublicationRepositoryPort,
    F: Fn() -> Result<S, String> + Sync,
{
    let first = record(workspace, 1, 1)?;
    let second = record(workspace, 2, 1)?;
    let third = record(workspace, 3, 1)?;
    let store = open()?;
    seed(&store, &first)?;
    read(store.prepare_publication(&second, Some(first.publication_revision)))?;
    activate(&store, &second)?;
    drop(store);
    let store = open()?;
    exact(
        store.active_publication(workspace),
        Some(&second),
        "reopened active differs from revision 2",
    )?;
    exact(
        store.last_known_good_publication(workspace),
        Some(&first),
        "reopened LKG differs from revision 1",
    )?;
    exact(
        store.prepared_publication(workspace),
        None,
        "completed publication reopened as prepared",
    )?;
    read(store.prepare_publication(&third, Some(second.publication_revision)))?;
    activate(&store, &third)?;
    drop(store);
    let store = open()?;
    exact(
        store.active_publication(workspace),
        Some(&third),
        "reopened active differs from revision 3",
    )?;
    exact(
        store.last_known_good_publication(workspace),
        Some(&second),
        "LKG did not advance to previous active revision 2",
    )?;
    conflict(
        store.prepare_publication(&first, None),
        "historical exact record replay",
    )?;
    conflict(
        store.prepare_publication(&second, None),
        "LKG exact record replay",
    )?;
    exact(
        store.active_publication(workspace),
        Some(&third),
        "historical replay changed active",
    )?;
    exact(
        store.last_known_good_publication(workspace),
        Some(&second),
        "historical replay changed LKG",
    )?;
    Ok((
        vec![
            "connection reopen preserves exact active and previous recoverable record",
            "third activation advances LKG to previous active",
            "historical/LKG exact retry conflicts under current port implementation",
        ],
        vec![format!(
            "reopen=fresh_connection active_revision=3 digest={} lkg_revision=2 digest={}",
            third.digest.as_str(),
            second.digest.as_str()
        )],
    ))
}
