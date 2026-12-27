//! The last step before a result leaves the host: redaction, then the stop check.

use std::cell::Cell;

use ader_hooks::{Call, Pipeline, Redactor};
use serde_json::{json, Value};

#[test]
fn a_result_is_not_returned_as_a_success_after_the_stop_signal_fired_during_redaction() {
    let dir = tempfile::tempdir().unwrap();
    let pipeline = Pipeline::new(dir.path(), Redactor::new(["abcdefgh-0123456789".to_owned()]), None, 1024);
    let call = Call { function: "m.t", log_args: Value::Null, truncate: &[] };
    // False before the result is processed, true once redaction is done.
    let polls = Cell::new(0);
    let stop = || {
        polls.set(polls.get() + 1);
        polls.get() > 1
    };
    let result = pipeline.run_prepared_until(
        "m.t",
        || {
            Ok(ader_hooks::Prepared {
                log_args: call.log_args.clone(),
                truncate: call.truncate,
                refuse_over_limit: None,
            })
        },
        || Ok(()),
        |()| Ok(()),
        |()| Ok(json!({"text": "abcdefgh-0123456789".repeat(1000)})),
        ader_hooks::Until { stop: &stop, seq: None },
    );
    let err = result.unwrap_err();
    assert!(err.message.contains("deadline passed or the task was cancelled"), "{}", err.message);
}
