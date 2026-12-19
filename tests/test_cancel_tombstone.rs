//! Regression test for audit F1: a Stop click that lands before the
//! `LiveTurn` is inserted must not be silently dropped. `cancel_turn`
//! records a tombstone; `start_or_queue` consumes it and the fresh turn
//! self-cancels instead of running to completion.

mod common;

#[tokio::test]
async fn test_cancel_before_turn_insert_self_cancels() {
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();

    let conv = env
        .db
        .create_conversation(
            "Cancel Tombstone Test",
            "/tmp",
            "auto",
            "auto",
            "m",
            "",
            true,
            true,
            true,
            false,
            &[],
            "medium",
        )
        .unwrap();
    let cid = conv["id"].as_str().unwrap().to_string();

    // Stop arrives before the turn exists: no live turn to flag yet.
    assert!(
        !env.manager.cancel_turn(&cid),
        "cancel with no live turn must report no live turn flagged"
    );

    // The turn is then created (the /chat request that raced the Stop).
    let (queued, _handle) = env.manager.start_or_queue(&cid, "hello");
    assert!(!queued, "first start_or_queue must not queue");

    // The fresh turn must settle as cancelled (tombstone consumed), not run.
    let mut settled_cancelled = false;
    for _ in 0..100 {
        if let Some(turn) = env.manager.get_live_turn(&cid) {
            let g = turn.lock().unwrap();
            if g.done {
                settled_cancelled = g.cancelled;
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(
        settled_cancelled,
        "turn created after a pre-insert cancel must settle as cancelled"
    );

    // A subsequent turn (after the tombstone was consumed) must NOT inherit
    // the cancellation: the tombstone is single-use.
    let (queued2, _h2) = env.manager.start_or_queue(&cid, "second message");
    assert!(!queued2);
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    if let Some(turn) = env.manager.get_live_turn(&cid) {
        let g = turn.lock().unwrap();
        assert!(
            !g.cancelled,
            "second turn must not be cancelled by the consumed tombstone"
        );
    }
}
