use super::*;

#[test]
fn an_idle_worker_waits_for_a_fallback_reply_to_be_taken() {
    let host = Counting { completed: AtomicUsize::new(0) };
    let (tasks, queue) = mpsc::channel();
    let (answers, replies) = mpsc::channel();
    let (waiting, waited) = mpsc::channel();
    let pool = Pool {
        queue: &Mutex::new(queue),
        active: &AtomicUsize::new(0),
        outstanding: &AtomicUsize::new(0),
        host: &host,
        deadline: Instant::now() + Duration::from_secs(30),
        cancel: &AtomicBool::new(false),
        stop: &AtomicBool::new(false),
        output_cap: 4096,
        max_reply: 4096,
        max_pending_replies: 1,
    };
    thread::scope(|scope| {
        let sender = answers.clone();
        scope.spawn(move || {
            ON_REPLY_WAIT.set(Some(waiting));
            pool.work(&sender);
        });
        // The worker is blocked in recv. Any room it saw before that is now gone.
        while pool.queue.try_lock().is_ok() {
            assert!(!pool.halted());
            thread::yield_now();
        }
        assert!(pool.try_send_fallback(&answers, 0, "spawn failed", || false));
        pool.active.fetch_add(1, Ordering::SeqCst);
        tasks
            .send(Task {
                id: 1,
                seq: None,
                numbering_failed: false,
                spawn_error: None,
                name: "big".into(),
                args: "{}".into(),
            })
            .unwrap();
        drop(tasks);
        // The old worker also waited, but only after running the call and charging its reply.
        waited.recv_timeout(Duration::from_secs(10)).unwrap();
        let fallback = replies.recv().unwrap();
        assert_eq!(fallback.id, 0);
        let held = pool.outstanding.load(Ordering::SeqCst);
        refund_reply(pool.outstanding, charge(&fallback.text));
        let worker = replies.recv_timeout(Duration::from_secs(10)).unwrap();
        refund_reply(pool.outstanding, charge(&worker.text));
        assert_eq!(worker.id, 1);
        assert_eq!(held, charge(&fallback.text));
    });
    assert_eq!(host.completed.load(Ordering::SeqCst), 1);
}
