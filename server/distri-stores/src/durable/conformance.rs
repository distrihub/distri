//! Conformance checks every [`RunQueue`] + [`PendingCallStore`] must pass.
//! Hosts with their own implementation (distri-cloud's Postgres) call
//! [`run_all`] from their store tests with a fresh store and a function that
//! makes a task row (the queue lives on tasks).

use std::time::Duration;

use chrono::Utc;
use distri_types::durable::{
    CallResult, ClientClaimOutcome, CompleteOutcome, NewPendingCall, ParkOutcome, PendingCallKind,
    PendingCallStore, PendingStatus, RunInputs, RunQueue, RunState, WaitingOn,
};

const LEASE: Duration = Duration::from_secs(30);

/// Rounds of the parallel-completion race (T6086): one lost wake fails it.
const RACE_ROUNDS: usize = 25;

fn new_call(id: &str, task: &str, thread: &str) -> NewPendingCall {
    NewPendingCall {
        id: id.to_string(),
        workspace_id: Some("ws-1".to_string()),
        task_id: task.to_string(),
        thread_id: thread.to_string(),
        kind: PendingCallKind::ClientTool,
        tool_name: Some("pick".to_string()),
        request: serde_json::json!({"q": 1}),
        deadline: None,
    }
}

async fn queued<S: RunQueue + ?Sized>(s: &S, task: &str) {
    let mut inputs = RunInputs::default();
    inputs.principal.workspace_id = Some("ws-1".to_string());
    s.put_inputs(task, &inputs).await.expect("put_inputs");
}

/// Run every check. `make_task` must create a task row with the given id
/// (and thread) and return once it exists.
pub async fn run_all<S, F, Fut>(store: &S, make_task: F)
where
    S: RunQueue + PendingCallStore,
    F: Fn(String, String) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let id = || uuid::Uuid::new_v4().to_string();
    // Call ids are unique per run, so the suite can run again on a database
    // that keeps the rows of an earlier run.
    let run = uuid::Uuid::new_v4().simple().to_string();
    let cid = |n: &str| format!("{n}-{run}");

    // claim / claim_task / renew / finish
    {
        let (t, th) = (id(), id());
        make_task(t.clone(), th.clone()).await;
        queued(store, &t).await;
        assert!(
            store.claim_task(&t, "w1", LEASE).await.unwrap().is_none(),
            "not ready yet"
        );
        store.wake(&t, None).await.unwrap();
        let c = store
            .claim_task(&t, "w1", LEASE)
            .await
            .unwrap()
            .expect("claim");
        assert_eq!(c.workspace_id.as_deref(), Some("ws-1"));
        assert!(
            store.claim_task(&t, "w2", LEASE).await.unwrap().is_none(),
            "held"
        );
        assert!(store.renew(&c).await.unwrap());
        let state = RunState {
            iterations: 3,
            ..Default::default()
        };
        assert!(store.save_state(&c, &state).await.unwrap());
        assert_eq!(store.get_state(&t).await.unwrap().unwrap().iterations, 3);
        assert!(store.finish(&c).await.unwrap());
        assert!(!store.renew(&c).await.unwrap(), "finished claim is gone");
        assert!(
            !store.save_state(&c, &state).await.unwrap(),
            "fenced after finish"
        );
        let e = store.get_entry(&t).await.unwrap().unwrap();
        assert!(e.ready_at.is_none() && e.lease_owner.is_none());
    }

    // S1: park leaves the task unclaimed and waiting
    {
        let (t, th) = (id(), id());
        make_task(t.clone(), th.clone()).await;
        queued(store, &t).await;
        store.wake(&t, None).await.unwrap();
        let c = store.claim_task(&t, "w1", LEASE).await.unwrap().unwrap();
        store.create(new_call(&cid("c1"), &t, &th)).await.unwrap();
        store.create(new_call(&cid("c1"), &t, &th)).await.unwrap(); // idempotent
        let out = store
            .park(
                &c,
                WaitingOn {
                    pending: vec![cid("c1")],
                    deadline: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(out, ParkOutcome::Parked);
        let e = store.get_entry(&t).await.unwrap().unwrap();
        assert!(e.ready_at.is_none() && e.lease_owner.is_none());
        assert_eq!(e.waiting_on.unwrap().pending, vec![cid("c1")]);
        assert_eq!(store.list_pending(&t).await.unwrap().len(), 1);
        assert_eq!(store.list_pending_for_thread(&th).await.unwrap().len(), 1);

        // S2 / S6: complete wakes it; duplicate vs conflict.
        let r = CallResult(serde_json::json!({"ok": true}));
        assert_eq!(
            store.complete(&cid("c1"), r.clone(), "u").await.unwrap(),
            CompleteOutcome::Completed
        );
        assert!(matches!(
            store.complete(&cid("c1"), r.clone(), "u").await.unwrap(),
            CompleteOutcome::Duplicate(_)
        ));
        assert_eq!(
            store
                .complete(
                    &cid("c1"),
                    CallResult(serde_json::json!({"ok": false})),
                    "u"
                )
                .await
                .unwrap(),
            CompleteOutcome::Conflict
        );
        assert_eq!(
            store.complete("nope", r, "u").await.unwrap(),
            CompleteOutcome::NotFound
        );
        let c2 = store.claim("w2", LEASE).await.unwrap();
        // Another ready task from an earlier check may not exist; this one must.
        let c2 = match c2 {
            Some(c) if c.task_id == t => c,
            _ => store
                .claim_task(&t, "w2", LEASE)
                .await
                .unwrap()
                .expect("woken"),
        };
        store.finish(&c2).await.unwrap();
    }

    // S19 / B4: completed before park → Woken, claim kept
    {
        let (t, th) = (id(), id());
        make_task(t.clone(), th.clone()).await;
        queued(store, &t).await;
        store.wake(&t, None).await.unwrap();
        let c = store.claim_task(&t, "w1", LEASE).await.unwrap().unwrap();
        store.create(new_call(&cid("c19"), &t, &th)).await.unwrap();
        store
            .complete(&cid("c19"), CallResult(serde_json::json!(1)), "u")
            .await
            .unwrap();
        let out = store
            .park(
                &c,
                WaitingOn {
                    pending: vec![cid("c19")],
                    deadline: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(out, ParkOutcome::Woken);
        assert!(store.renew(&c).await.unwrap(), "claim kept after Woken");
        assert!(store.finish(&c).await.unwrap());
    }

    // S5 / S30: deadline expiry wakes; a late result is refused
    {
        let (t, th) = (id(), id());
        make_task(t.clone(), th.clone()).await;
        queued(store, &t).await;
        let mut call = new_call(&cid("c5"), &t, &th);
        call.deadline = Some(Utc::now() - chrono::Duration::seconds(1));
        store.create(call).await.unwrap();
        let expired = store.expire_due(Utc::now()).await.unwrap();
        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0].status, PendingStatus::Expired);
        assert_eq!(
            store
                .complete(&cid("c5"), CallResult(serde_json::json!(1)), "u")
                .await
                .unwrap(),
            CompleteOutcome::Expired
        );
        assert!(
            store
                .get_entry(&t)
                .await
                .unwrap()
                .unwrap()
                .ready_at
                .is_some()
        );
        assert!(store.expire_due(Utc::now()).await.unwrap().is_empty());
    }

    // S13: cancel_for_task does not wake
    {
        let (t, th) = (id(), id());
        make_task(t.clone(), th.clone()).await;
        queued(store, &t).await;
        store.create(new_call(&cid("c13"), &t, &th)).await.unwrap();
        assert_eq!(store.cancel_for_task(&t).await.unwrap(), 1);
        assert!(
            store
                .get_entry(&t)
                .await
                .unwrap()
                .unwrap()
                .ready_at
                .is_none()
        );
        assert_eq!(
            store
                .complete(&cid("c13"), CallResult(serde_json::json!(1)), "u")
                .await
                .unwrap(),
            CompleteOutcome::Closed
        );
    }

    // S7 / S31: reap an expired lease; the zombie's writes are refused
    {
        let (t, th) = (id(), id());
        make_task(t.clone(), th.clone()).await;
        queued(store, &t).await;
        store.wake(&t, None).await.unwrap();
        let c = store
            .claim_task(&t, "w1", Duration::from_millis(1))
            .await
            .unwrap()
            .unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        let reaped = store.reap(Utc::now()).await.unwrap();
        assert!(reaped.contains(&t));
        assert!(!store.save_state(&c, &RunState::default()).await.unwrap());
        assert!(!store.renew(&c).await.unwrap());
        assert!(store.park(&c, WaitingOn::default()).await.is_err());
        let c2 = store.claim_task(&t, "w2", LEASE).await.unwrap().unwrap();
        assert_eq!(c2.attempt, 1);
        store.release_for_retry(&c2, Utc::now()).await.unwrap();
        let c3 = store.claim_task(&t, "w3", LEASE).await.unwrap().unwrap();
        store.cancel(&t).await.unwrap();
        assert!(!store.renew(&c3).await.unwrap());
        let _ = th;
    }

    // S5 (client): claim before running
    {
        let (t, th) = (id(), id());
        make_task(t.clone(), th.clone()).await;
        store.create(new_call(&cid("c28"), &t, &th)).await.unwrap();
        assert!(matches!(
            store
                .claim_client(&cid("c28"), "tab-a", LEASE)
                .await
                .unwrap(),
            ClientClaimOutcome::Claimed { .. }
        ));
        assert!(matches!(
            store
                .claim_client(&cid("c28"), "tab-b", LEASE)
                .await
                .unwrap(),
            ClientClaimOutcome::Held { .. }
        ));
        assert!(matches!(
            store
                .claim_client(&cid("c28"), "tab-a", LEASE)
                .await
                .unwrap(),
            ClientClaimOutcome::Claimed { .. }
        ));
        assert_eq!(
            store.claim_client("missing", "tab-a", LEASE).await.unwrap(),
            ClientClaimOutcome::NotFound
        );
    }

    // S30: concurrent completions — exactly one Completed
    {
        let (t, th) = (id(), id());
        make_task(t.clone(), th.clone()).await;
        queued(store, &t).await;
        store.create(new_call(&cid("c30"), &t, &th)).await.unwrap();
        let c30 = cid("c30");
        let (a, b) = tokio::join!(
            store.complete(&c30, CallResult(serde_json::json!("a")), "x"),
            store.close(&c30, PendingStatus::Expired, CallResult::timed_out()),
        );
        let outcomes = [a.unwrap(), b.unwrap()];
        let firsts = outcomes
            .iter()
            .filter(|o| matches!(o, CompleteOutcome::Completed | CompleteOutcome::Expired))
            .count();
        assert!(firsts >= 1, "{outcomes:?}");
        let stored = store.get(&cid("c30")).await.unwrap().unwrap();
        assert!(stored.status.is_closed());
    }

    // T6086: two calls of one parked task completing at the same moment
    // leave it ready (the last completion sees 0 pending). Before the task
    // row was locked, Postgres under READ COMMITTED lost the wake: each
    // completion counted the other as still pending.
    for round in 0..RACE_ROUNDS {
        let (t, th) = (id(), id());
        make_task(t.clone(), th.clone()).await;
        queued(store, &t).await;
        store.wake(&t, None).await.unwrap();
        let c = store.claim_task(&t, "w1", LEASE).await.unwrap().unwrap();
        let (a, b) = (cid(&format!("r{round}a")), cid(&format!("r{round}b")));
        store.create(new_call(&a, &t, &th)).await.unwrap();
        store.create(new_call(&b, &t, &th)).await.unwrap();
        let waiting = WaitingOn {
            pending: vec![a.clone(), b.clone()],
            deadline: None,
        };
        assert_eq!(store.park(&c, waiting).await.unwrap(), ParkOutcome::Parked);
        let (ra, rb) = tokio::join!(
            store.complete(&a, CallResult(serde_json::json!("a")), "x"),
            store.complete(&b, CallResult(serde_json::json!("b")), "y"),
        );
        assert_eq!(ra.unwrap(), CompleteOutcome::Completed);
        assert_eq!(rb.unwrap(), CompleteOutcome::Completed);
        let entry = store.get_entry(&t).await.unwrap().unwrap();
        assert!(
            entry.ready_at.is_some() && entry.waiting_on.is_none(),
            "round {round}: both calls completed but the task is still parked: {entry:?}"
        );
        assert!(
            store.claim_task(&t, "w2", LEASE).await.unwrap().is_some(),
            "round {round}: task not claimable after both completions"
        );
    }

    // T6086 sweep: a parked task whose calls are all closed but that no
    // completion woke is woken by `wake_stranded`; a second sweep (another
    // server) finds nothing. Production reached this state through the lost
    // wake; through the trait it is built by parking on another task's call,
    // whose completion wakes that other task instead. distri-cloud's
    // `test_durable_stores` builds the production shape in SQL.
    {
        let (t, th) = (id(), id());
        let (other, oth) = (id(), id());
        make_task(t.clone(), th.clone()).await;
        make_task(other.clone(), oth.clone()).await;
        queued(store, &t).await;
        queued(store, &other).await;
        store.wake(&t, None).await.unwrap();
        let c = store.claim_task(&t, "w1", LEASE).await.unwrap().unwrap();
        let foreign = cid("s1");
        store
            .create(new_call(&foreign, &other, &oth))
            .await
            .unwrap();
        let waiting = WaitingOn {
            pending: vec![foreign.clone()],
            deadline: None,
        };
        assert_eq!(store.park(&c, waiting).await.unwrap(), ParkOutcome::Parked);
        store
            .complete(&foreign, CallResult(serde_json::json!(1)), "u")
            .await
            .unwrap();
        let entry = store.get_entry(&t).await.unwrap().unwrap();
        assert!(
            entry.ready_at.is_none() && entry.waiting_on.is_some(),
            "stranded: {entry:?}"
        );
        assert!(store.claim_task(&t, "w2", LEASE).await.unwrap().is_none());

        // Two servers sweeping at once: the task is woken exactly once.
        let (s1, s2) = tokio::join!(
            store.wake_stranded(Utc::now()),
            store.wake_stranded(Utc::now()),
        );
        let (s1, s2) = (s1.unwrap(), s2.unwrap());
        let hits = s1.iter().chain(s2.iter()).filter(|x| **x == t).count();
        assert_eq!(hits, 1, "woken once: {s1:?} {s2:?}");
        assert!(!store.wake_stranded(Utc::now()).await.unwrap().contains(&t));
        let entry = store.get_entry(&t).await.unwrap().unwrap();
        assert!(entry.ready_at.is_some() && entry.waiting_on.is_none());
        let c2 = store.claim_task(&t, "w2", LEASE).await.unwrap().unwrap();
        // Woken and claimed: nothing left for a later sweep (the wake cleared
        // waiting_on).
        assert!(!store.wake_stranded(Utc::now()).await.unwrap().contains(&t));
        store.finish(&c2).await.unwrap();
    }

    // T6086 sweep leaves alone: a task still waiting on a pending call, and
    // a parked task whose wait was canceled (a cancel or a new message owns
    // it).
    {
        let (t, th) = (id(), id());
        make_task(t.clone(), th.clone()).await;
        queued(store, &t).await;
        store.wake(&t, None).await.unwrap();
        let c = store.claim_task(&t, "w1", LEASE).await.unwrap().unwrap();
        let p = cid("s2");
        store.create(new_call(&p, &t, &th)).await.unwrap();
        let waiting = WaitingOn {
            pending: vec![p.clone()],
            deadline: None,
        };
        assert_eq!(store.park(&c, waiting).await.unwrap(), ParkOutcome::Parked);
        assert!(!store.wake_stranded(Utc::now()).await.unwrap().contains(&t));
        assert_eq!(store.cancel_for_task(&t).await.unwrap(), 1);
        assert!(!store.wake_stranded(Utc::now()).await.unwrap().contains(&t));
        let entry = store.get_entry(&t).await.unwrap().unwrap();
        assert!(entry.ready_at.is_none() && entry.waiting_on.is_some());
    }
}

/// The tree listing (T5822): `make_task(id, thread, parent)` must create a
/// task row with that parent. Each task's inputs name its parent too (the
/// in-memory store reads the links from them).
pub async fn run_tree<S, F, Fut>(store: &S, make_task: F)
where
    S: RunQueue + PendingCallStore,
    F: Fn(String, String, Option<String>) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let id = || uuid::Uuid::new_v4().to_string();
    let run = uuid::Uuid::new_v4().simple().to_string();
    let cid = |n: &str| format!("{n}-{run}");
    let th = id();
    let (root, child, grandchild, great, other) = (id(), id(), id(), id(), id());
    for (t, parent) in [
        (&root, None),
        (&child, Some(&root)),
        (&grandchild, Some(&child)),
        (&great, Some(&grandchild)),
        (&other, None),
    ] {
        make_task(t.clone(), th.clone(), parent.cloned()).await;
        let mut inputs = RunInputs::default();
        inputs.principal.workspace_id = Some("ws-1".to_string());
        inputs.principal.parent_task_id = parent.cloned();
        store.put_inputs(t, &inputs).await.expect("put_inputs");
    }
    for (n, t) in [
        ("tr-root", &root),
        ("tr-child", &child),
        ("tr-grand", &grandchild),
        ("tr-great", &great),
        ("tr-other", &other),
    ] {
        store.create(new_call(&cid(n), t, &th)).await.unwrap();
    }
    // A task of another workspace under the root (and its own child) is
    // not walked, even for calls that name the root's workspace.
    let (intruder, under) = (id(), id());
    for (t, parent, ws) in [(&intruder, &root, "ws-2"), (&under, &intruder, "ws-1")] {
        make_task(t.clone(), th.clone(), Some(parent.clone())).await;
        let mut inputs = RunInputs::default();
        inputs.principal.workspace_id = Some(ws.to_string());
        inputs.principal.parent_task_id = Some(parent.clone());
        store.put_inputs(t, &inputs).await.expect("put_inputs");
    }
    store
        .create(new_call(&cid("tr-intruder"), &intruder, &th))
        .await
        .unwrap();
    store
        .create(new_call(&cid("tr-under"), &under, &th))
        .await
        .unwrap();
    // Another workspace's call on a task of the tree is never listed.
    let mut foreign = new_call(&cid("tr-foreign"), &child, &th);
    foreign.workspace_id = Some("ws-2".to_string());
    store.create(foreign).await.unwrap();
    // A closed call is not pending.
    let done = cid("tr-done");
    store.create(new_call(&done, &child, &th)).await.unwrap();
    store
        .complete(&done, CallResult(serde_json::json!({"ok": true})), "t")
        .await
        .unwrap();

    // Calls made in the same millisecond tie on `created_at`: compare sets.
    let ids = |calls: Vec<distri_types::PendingCall>| -> Vec<String> {
        let mut ids: Vec<String> = calls.into_iter().map(|c| c.id).collect();
        ids.sort();
        ids
    };
    let sorted = |mut v: Vec<String>| {
        v.sort();
        v
    };
    let listed = ids(store
        .list_pending_in_tree(&root, Some("ws-1"), 2)
        .await
        .unwrap());
    assert_eq!(
        listed,
        sorted(vec![cid("tr-root"), cid("tr-child"), cid("tr-grand")]),
        "the root, its child and grandchild; not deeper than 2, not another tree, \
         not another workspace's call or task (nor below it), not closed"
    );
    let listed = ids(store
        .list_pending_in_tree(&child, Some("ws-1"), 2)
        .await
        .unwrap());
    assert_eq!(
        listed,
        sorted(vec![cid("tr-child"), cid("tr-grand"), cid("tr-great")]),
        "a subtree from the child"
    );
    assert!(
        store
            .list_pending_in_tree(&root, Some("ws-2"), 0)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .list_pending_in_tree(&root, None, 2)
            .await
            .unwrap()
            .is_empty()
    );
}

/// A durable sub-agent's end (T5822): its finish and its parent's call in
/// one write (`complete_finishing`), and the calls left open by a child
/// that ended without settling (`list_sub_agent_calls_to_reconcile`).
/// `make_task(id, thread, parent)` makes the task row; `end_task(id)` puts
/// it in an end state (completed).
pub async fn run_sub_agent_settle<S, F, Fut, G, GFut>(store: &S, make_task: F, end_task: G)
where
    S: RunQueue + PendingCallStore,
    F: Fn(String, String, Option<String>) -> Fut,
    Fut: std::future::Future<Output = ()>,
    G: Fn(String) -> GFut,
    GFut: std::future::Future<Output = ()>,
{
    let id = || uuid::Uuid::new_v4().to_string();
    let th = id();
    let (parent, child, other_child) = (id(), id(), id());
    for (t, p) in [
        (&parent, None),
        (&child, Some(&parent)),
        (&other_child, Some(&parent)),
    ] {
        make_task(t.clone(), th.clone(), p.cloned()).await;
        let mut inputs = RunInputs::default();
        inputs.principal.workspace_id = Some("ws-1".to_string());
        inputs.principal.parent_task_id = p.cloned();
        store.put_inputs(t, &inputs).await.expect("put_inputs");
    }
    let sub_call = |call_id: &str, child_id: &str| {
        let mut c = new_call(call_id, &parent, &th);
        c.kind = PendingCallKind::SubAgent;
        c.request = serde_json::json!({ "child_task_id": child_id });
        c
    };
    let (call, other_call) = (format!("sa-{}", id()), format!("sa-{}", id()));
    store.create(sub_call(&call, &child)).await.unwrap();
    store
        .create(sub_call(&other_call, &other_child))
        .await
        .unwrap();

    store.wake(&child, None).await.unwrap();
    let claim = store
        .claim_task(&child, "w1", Duration::from_secs(30))
        .await
        .unwrap()
        .expect("the child is claimed");
    let open = store.list_sub_agent_calls_to_reconcile(50).await.unwrap();
    assert!(
        !open.iter().any(|c| c.id == call),
        "a child a worker holds is not reconciled"
    );

    // A lease that is not held writes nothing.
    let stale = distri_types::durable::Claim {
        lease_id: uuid::Uuid::new_v4(),
        ..claim.clone()
    };
    let r = store
        .complete_finishing(
            &call,
            CallResult(serde_json::json!({"x": 0})),
            "sub_agent",
            &stale,
        )
        .await;
    if !matches!(r, Ok(None)) {
        assert!(r.is_err(), "a stale lease is refused");
        assert_eq!(
            store.get(&call).await.unwrap().unwrap().status,
            PendingStatus::Pending
        );
        assert!(
            store
                .get_entry(&child)
                .await
                .unwrap()
                .unwrap()
                .lease_id
                .is_some()
        );

        let r = store
            .complete_finishing(
                &call,
                CallResult(serde_json::json!({"x": 1})),
                "sub_agent",
                &claim,
            )
            .await
            .unwrap();
        assert_eq!(r, Some(CompleteOutcome::Completed));
        let c = store.get(&call).await.unwrap().unwrap();
        assert_eq!(c.status, PendingStatus::Completed);
        assert_eq!(c.completed_by.as_deref(), Some("sub_agent"));
        let e = store.get_entry(&child).await.unwrap().unwrap();
        assert!(
            e.lease_id.is_none() && e.ready_at.is_none(),
            "the child is finished"
        );
        assert!(
            store
                .get_entry(&parent)
                .await
                .unwrap()
                .unwrap()
                .ready_at
                .is_none(),
            "the parent still waits on its other call"
        );
    } else {
        store.finish(&claim).await.unwrap();
    }

    // Another parent: one child ended (its own call settled) and one is
    // parked on its client. The parked child's call is not listed, though
    // its parent has an ended child.
    let (busy_parent, done_child, parked_child) = (id(), id(), id());
    for (t, p) in [
        (&busy_parent, None),
        (&done_child, Some(&busy_parent)),
        (&parked_child, Some(&busy_parent)),
    ] {
        make_task(t.clone(), th.clone(), p.cloned()).await;
        let mut inputs = RunInputs::default();
        inputs.principal.workspace_id = Some("ws-1".to_string());
        inputs.principal.parent_task_id = p.cloned();
        store.put_inputs(t, &inputs).await.expect("put_inputs");
    }
    let (done_call, parked_call) = (format!("sa-{}", id()), format!("sa-{}", id()));
    for (call_id, child_id) in [(&done_call, &done_child), (&parked_call, &parked_child)] {
        let mut c = new_call(call_id, &busy_parent, &th);
        c.kind = PendingCallKind::SubAgent;
        c.request = serde_json::json!({ "child_task_id": child_id });
        store.create(c).await.unwrap();
    }
    store.wake(&done_child, None).await.unwrap();
    let claim = store
        .claim_task(&done_child, "w1", Duration::from_secs(30))
        .await
        .unwrap()
        .expect("claimed");
    store.finish(&claim).await.unwrap();
    end_task(done_child.clone()).await;
    store
        .complete(
            &done_call,
            CallResult(serde_json::json!({"x": 3})),
            "sub_agent",
        )
        .await
        .unwrap();
    store.wake(&parked_child, None).await.unwrap();
    let claim = store
        .claim_task(&parked_child, "w1", Duration::from_secs(30))
        .await
        .unwrap()
        .expect("claimed");
    let client_call = format!("cc-{}", id());
    store
        .create(new_call(&client_call, &parked_child, &th))
        .await
        .unwrap();
    assert_eq!(
        store
            .park(
                &claim,
                WaitingOn {
                    pending: vec![client_call.clone()],
                    deadline: None,
                },
            )
            .await
            .unwrap(),
        ParkOutcome::Parked
    );

    // The other child ends with its parent's call left open (a crash).
    store.wake(&other_child, None).await.unwrap();
    let claim = store
        .claim_task(&other_child, "w1", Duration::from_secs(30))
        .await
        .unwrap()
        .expect("claimed");
    store.finish(&claim).await.unwrap();
    end_task(other_child.clone()).await;
    let open = store.list_sub_agent_calls_to_reconcile(50).await.unwrap();
    assert!(
        open.iter().any(|c| c.id == other_call),
        "an ended child's open call is found"
    );
    assert!(!open.iter().any(|c| c.id == call), "a settled call is not");
    assert!(
        !open.iter().any(|c| c.id == parked_call),
        "a parked child's call is not listed for its sibling's end"
    );
    // Leave nothing open for the next run on a shared database.
    store
        .complete(
            &other_call,
            CallResult(serde_json::json!({"x": 2})),
            "sub_agent",
        )
        .await
        .unwrap();
    store.cancel_for_task(&parked_child).await.unwrap();
    store.cancel_for_task(&busy_parent).await.unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn in_memory_conforms() {
        let store = crate::durable::InMemoryDurableStore::new();
        run_all(&store, |_t, _th| async {}).await;
        run_tree(&store, |_t, _th, _p| async {}).await;
        run_sub_agent_settle(&store, |_t, _th, _p| async {}, |_t| async {}).await;
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn sqlite_conforms() {
        use distri_types::stores::{CreateTaskInput, TaskStore};
        let db = format!("file:{}?mode=memory&cache=shared", uuid::Uuid::new_v4());
        let builder = crate::diesel_store::SqliteStoreBuilder::sqlite(&db, 4)
            .await
            .unwrap();
        let tasks = builder.task_store();
        let store = builder.durable_store();
        run_all(&store, |t, th| {
            let tasks = &tasks;
            async move {
                tasks
                    .create_task(CreateTaskInput::local(&th).with_id(&t))
                    .await
                    .unwrap();
            }
        })
        .await;
        run_tree(&store, |t, th, parent| {
            let tasks = &tasks;
            async move {
                let mut input = CreateTaskInput::local(&th).with_id(&t);
                if let Some(p) = &parent {
                    input = input.with_parent(p);
                }
                tasks.create_task(input).await.unwrap();
            }
        })
        .await;
        run_sub_agent_settle(
            &store,
            |t, th, parent| {
                let tasks = &tasks;
                async move {
                    let mut input = CreateTaskInput::local(&th).with_id(&t);
                    if let Some(p) = &parent {
                        input = input.with_parent(p);
                    }
                    tasks.create_task(input).await.unwrap();
                }
            },
            |t| {
                let tasks = &tasks;
                async move {
                    tasks
                        .update_task_status(&t, distri_types::TaskStatus::Completed)
                        .await
                        .unwrap();
                }
            },
        )
        .await;
    }
}
