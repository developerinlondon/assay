mod common;
use common::Backend;
use rstest::rstest;

fn schedule(name: &str, next_run_at: f64) -> common::harness::WorkflowSchedule {
    schedule_in("main", name, next_run_at)
}

fn schedule_in(namespace: &str, name: &str, next_run_at: f64) -> common::harness::WorkflowSchedule {
    common::harness::WorkflowSchedule {
        namespace: namespace.to_string(),
        name: name.to_string(),
        workflow_type: "cron_wf".to_string(),
        cron_expr: "0 0 8 1 1 *".to_string(),
        timezone: "UTC".to_string(),
        input: None,
        task_queue: "main".to_string(),
        overlap_policy: "allow".to_string(),
        paused: false,
        last_run_at: None,
        next_run_at: Some(next_run_at),
        last_workflow_id: None,
        created_at: next_run_at - 3600.0,
    }
}

/// The scheduler loop restarts after a panic. A pass that started a run but
/// died before advancing `next_run_at` leaves the slot due; the next pass must
/// recognise the run it already started rather than start a duplicate.
#[rstest]
#[cfg_attr(
    all(feature = "backend-postgres", target_os = "linux"),
    case::pg(Backend::Postgres)
)]
#[cfg_attr(feature = "backend-sqlite", case::sqlite(Backend::Sqlite))]
#[tokio::test(flavor = "multi_thread")]
async fn a_due_slot_starts_one_run_even_when_the_pass_dies_before_advancing(
    #[case] backend: Backend,
) {
    let h = backend.setup().await.expect("setup");
    let name = format!(
        "sched-refire-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos()
    );
    // Before any run of this test, so the cron's next fire (computed from the
    // wall clock) always lies after it.
    let due = 1_790_000_000.0;
    h.create_schedule(&schedule(&name, due)).await.unwrap();

    h.evaluate_schedules_at(due + 1.0).await.unwrap();
    let first = h.get_schedule("main", &name).await.unwrap().unwrap();
    let run = first.last_workflow_id.clone().expect("the due slot fired");

    // The advance never happened: the slot is due again on the next pass.
    h.update_schedule_last_run("main", &name, 0.0, due, "")
        .await
        .unwrap();
    h.evaluate_schedules_at(due + 30.0).await.unwrap();

    let runs: Vec<_> = h
        .list_workflows("main", None, None, None, 100, 0)
        .await
        .unwrap()
        .into_iter()
        .filter(|w| w.id.starts_with(&name))
        .collect();
    assert_eq!(
        runs.iter().map(|w| w.id.as_str()).collect::<Vec<_>>(),
        vec![run.as_str()],
        "one run per due slot"
    );
    let after = h.get_schedule("main", &name).await.unwrap().unwrap();
    assert_eq!(after.last_workflow_id.as_deref(), Some(run.as_str()));
    assert!(after.next_run_at.unwrap() > due, "the slot advanced");
}

const DUE: f64 = 1_790_000_000.0;

fn suffix() -> u32 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos()
}

/// Each `(namespace, schedule)` pair is due in the same slot; every one must
/// start its own run in its own namespace.
async fn each_schedule_starts_its_own_run(h: &common::harness::Harness, pairs: &[(&str, &str)]) {
    for (ns, name) in pairs {
        h.create_namespace(ns).await.unwrap();
        h.create_schedule(&schedule_in(ns, name, DUE))
            .await
            .unwrap();
    }

    h.evaluate_schedules_at(DUE + 1.0).await.unwrap();

    let mut ids = Vec::new();
    for (ns, name) in pairs {
        let sched = h.get_schedule(ns, name).await.unwrap().unwrap();
        let id = sched
            .last_workflow_id
            .expect("each namespace fired its slot");
        let run = h.get_workflow(&id).await.unwrap().expect("the run exists");
        assert_eq!(
            run.namespace, *ns,
            "a schedule records its own namespace's run"
        );
        assert!(id.starts_with(name));
        ids.push(id);
    }
    assert_ne!(ids[0], ids[1]);
}

/// Schedule names are per namespace but workflow ids are global: two
/// namespaces with the same schedule due in the same slot each start their
/// own run and record their own workflow.
#[rstest]
#[cfg_attr(
    all(feature = "backend-postgres", target_os = "linux"),
    case::pg(Backend::Postgres)
)]
#[cfg_attr(feature = "backend-sqlite", case::sqlite(Backend::Sqlite))]
#[tokio::test(flavor = "multi_thread")]
async fn the_same_schedule_in_two_namespaces_starts_two_runs(#[case] backend: Backend) {
    let h = backend.setup().await.expect("setup");
    let s = suffix();
    let (a, b) = (format!("ns-a-{s}"), format!("ns-b-{s}"));
    each_schedule_starts_its_own_run(&h, &[(&a, "nightly-report"), (&b, "nightly-report")]).await;
}

/// Hyphens may appear in both names and namespaces, so joining them with a
/// hyphen alone would give `a-b` in `c` and `a` in `b-c` the same id.
#[rstest]
#[cfg_attr(
    all(feature = "backend-postgres", target_os = "linux"),
    case::pg(Backend::Postgres)
)]
#[cfg_attr(feature = "backend-sqlite", case::sqlite(Backend::Sqlite))]
#[tokio::test(flavor = "multi_thread")]
async fn hyphens_in_names_and_namespaces_cannot_make_two_schedules_share_an_id(
    #[case] backend: Backend,
) {
    let h = backend.setup().await.expect("setup");
    let s = suffix();
    let (c, bc) = (format!("c-{s}"), format!("b-c-{s}"));
    each_schedule_starts_its_own_run(&h, &[(&c, "a-b"), (&bc, "a")]).await;
}

/// A workflow from another namespace already holding the slot's id is an
/// error for that slot only: the schedule moves on to its next fire, so the
/// error is reported once instead of on every scheduler tick.
#[rstest]
#[cfg_attr(
    all(feature = "backend-postgres", target_os = "linux"),
    case::pg(Backend::Postgres)
)]
#[cfg_attr(feature = "backend-sqlite", case::sqlite(Backend::Sqlite))]
#[tokio::test(flavor = "multi_thread")]
async fn a_slot_whose_id_belongs_to_another_namespace_is_skipped_once(#[case] backend: Backend) {
    let h = backend.setup().await.expect("setup");
    let ns = format!("ns-{}", suffix());
    let name = "nightly-report";
    h.create_namespace(&ns).await.unwrap();
    h.create_schedule(&schedule_in(&ns, name, DUE))
        .await
        .unwrap();
    let taken = format!("{name}-{ns}-{}-{}", ns.len(), DUE as u64);
    h.create_workflow(&assay_domain::types::WorkflowRecord {
        id: taken.clone(),
        namespace: "main".to_string(),
        run_id: format!("run-{taken}"),
        workflow_type: "other".to_string(),
        task_queue: "main".to_string(),
        status: "RUNNING".to_string(),
        input: None,
        result: None,
        error: None,
        parent_id: None,
        claimed_by: None,
        search_attributes: None,
        archived_at: None,
        archive_uri: None,
        created_at: DUE,
        updated_at: DUE,
        completed_at: None,
    })
    .await
    .unwrap();

    h.evaluate_schedules_at(DUE + 1.0).await.unwrap();

    let sched = h.get_schedule(&ns, name).await.unwrap().unwrap();
    assert!(
        sched.next_run_at.is_some_and(|next| next > DUE + 1.0),
        "the colliding slot is skipped, not retried every tick"
    );
    assert!(sched.last_workflow_id.unwrap_or_default().is_empty());
    let foreign = h.get_workflow(&taken).await.unwrap().unwrap();
    assert_eq!(
        foreign.namespace, "main",
        "the other namespace's run is untouched"
    );
}
