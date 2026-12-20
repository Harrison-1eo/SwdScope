use std::time::Duration;

use swdscope_core::{ActiveVar, ControlCmd, ScalarValue, VariableId, WriteCommand};
use swdscope_transport::{
    AuxEvent, MockFocMotorTarget, TransportWorkerConfig, TransportWorkerHandle,
};

#[test]
fn transport_worker_streams_coalesced_samples_and_applies_live_tuning() {
    let table = MockFocMotorTarget::build_symbol_table();
    let mut mock = MockFocMotorTarget::new();
    mock.set_auto_step_cycle(false);
    mock.set_glitch_enabled(false);

    let iq_var = table.resolve_path("g_motor_ctrl.foc[0].i_q").unwrap();
    let id_var = table.resolve_path("g_motor_ctrl.foc[0].i_d").unwrap();
    let target_var = table.resolve_path("g_motor_ctrl.foc[0].target_iq").unwrap();
    let fault_bf = table.resolve_path("g_motor_ctrl.flags.fault_code").unwrap();

    let watched = vec![
        ActiveVar {
            id: VariableId(0),
            var: iq_var,
        },
        ActiveVar {
            id: VariableId(1),
            var: id_var,
        },
        ActiveVar {
            id: VariableId(2),
            var: target_var.clone(),
        },
        ActiveVar {
            id: VariableId(3),
            var: fault_bf.clone(),
        },
    ];

    let handle = TransportWorkerHandle::spawn(
        Box::new(mock),
        watched,
        TransportWorkerConfig {
            poll_rate_hz: 1000,
            max_coalesce_gap: 64,
            max_coalesce_chunk: 1024,
            memory_regions: table.memory_regions.clone(),
            batch_channel_capacity: 2048,
        },
    )
    .expect("spawn transport worker");

    // Verify all 4 SRAM variables coalesced into 1 or 2 chunks (iq/id/target within 12B, flags at +0x64)
    let stats = handle.stats_snapshot();
    assert_eq!(stats.watched_vars, 4);
    assert!(
        stats.coalesced_chunks <= 2,
        "expected <=2 coalesced chunks, got {}",
        stats.coalesced_chunks
    );

    // Send priority Live Tuning writes: change target_iq to 4.5 A and bitfield fault_code to 5
    handle.send_write(WriteCommand {
        var_id: VariableId(2),
        var: target_var,
        value: ScalarValue::Float(4.5),
        allowed_range: None,
    });
    handle.send_write(WriteCommand {
        var_id: VariableId(3),
        var: fault_bf,
        value: ScalarValue::Unsigned(5),
        allowed_range: None,
    });

    // Collect batches for ~350ms
    let mut batches = 0usize;
    let mut saw_target_4_5 = false;
    let mut saw_fault_5 = false;
    let deadline = std::time::Instant::now() + Duration::from_millis(350);
    while std::time::Instant::now() < deadline {
        if let Ok(batch) = handle
            .batch_receiver()
            .recv_timeout(Duration::from_millis(20))
        {
            batches += 1;
            for pt in &batch.samples {
                if pt.var_id == VariableId(2) && (pt.value - 4.5).abs() < 1e-3 {
                    saw_target_4_5 = true;
                }
                if pt.var_id == VariableId(3) && pt.raw == ScalarValue::Unsigned(5) {
                    saw_fault_5 = true;
                }
            }
        }
    }

    assert!(batches >= 50, "expected >=50 sample batches, got {batches}");
    assert!(
        saw_target_4_5,
        "live tuning write to target_iq did not take effect"
    );
    assert!(
        saw_fault_5,
        "bitfield RMW write to fault_code did not take effect"
    );

    // Verify auxiliary logs and RTOS traces were emitted
    let mut saw_log = false;
    let mut saw_trace = false;
    while let Ok(ev) = handle.aux_receiver().try_recv() {
        match ev {
            AuxEvent::Log(_) => saw_log = true,
            AuxEvent::Trace(_) => saw_trace = true,
            AuxEvent::TargetSdkBytes(_) => {}
            AuxEvent::SessionReset => {}
            AuxEvent::SdkChunkGap => {}
        }
    }
    assert!(saw_log, "expected RTT log line from mock");
    assert!(saw_trace, "expected RTOS trace event from mock");
    let feedback = handle.take_write_feedback();
    assert!(feedback.len() >= 2);
    assert!(
        feedback.iter().all(|f| f.ok),
        "write feedback: {feedback:?}"
    );

    // Clean shutdown
    handle.send_cmd(ControlCmd::Shutdown);
}

#[test]
fn queued_write_is_cancelled_after_the_watched_variable_is_removed() {
    let table = MockFocMotorTarget::build_symbol_table();
    let target_var = table.resolve_path("g_motor_ctrl.foc[0].target_iq").unwrap();
    let watched = vec![ActiveVar {
        id: VariableId(7),
        var: target_var.clone(),
    }];
    let handle = TransportWorkerHandle::spawn(
        Box::new(MockFocMotorTarget::new()),
        watched,
        TransportWorkerConfig {
            poll_rate_hz: 1000,
            memory_regions: table.memory_regions.clone(),
            ..Default::default()
        },
    )
    .unwrap();

    handle.send_cmd(ControlCmd::Pause);
    let pause_deadline = std::time::Instant::now() + Duration::from_secs(1);
    while !handle.stats_snapshot().paused && std::time::Instant::now() < pause_deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(handle.stats_snapshot().paused);

    handle.send_cmd(ControlCmd::SetWatchedVars(Vec::new()));
    let remove_deadline = std::time::Instant::now() + Duration::from_secs(1);
    while handle.stats_snapshot().watched_vars != 0 && std::time::Instant::now() < remove_deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(handle.stats_snapshot().watched_vars, 0);

    handle.send_write(WriteCommand {
        var_id: VariableId(7),
        var: target_var,
        value: ScalarValue::Float(99.0),
        allowed_range: None,
    });
    let feedback_deadline = std::time::Instant::now() + Duration::from_secs(1);
    let mut rejected = None;
    while std::time::Instant::now() < feedback_deadline {
        if let Some(item) = handle.take_write_feedback().into_iter().find(|f| !f.ok) {
            rejected = Some(item);
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let rejected = rejected.expect("stale write must be rejected with visible feedback");
    // Pause is now linearized at submission time: a write sent while STOP is active is
    // rejected immediately for that reason (and can never be replayed by a later Resume),
    // even when the watched variable has also been removed.
    assert!(rejected.message.contains("paused (STOP)"), "{rejected:?}");
    assert_eq!(handle.stats_snapshot().write_count, 0);
}

#[test]
fn worker_spawned_with_initial_paused_never_emits_or_accepts_writes_before_resume() {
    let table = MockFocMotorTarget::build_symbol_table();
    let target_var = table.resolve_path("g_motor_ctrl.foc[0].target_iq").unwrap();
    let watched = vec![ActiveVar {
        id: VariableId(1),
        var: target_var.clone(),
    }];
    let handle = TransportWorkerHandle::spawn_with_initial_paused(
        Box::new(MockFocMotorTarget::new()),
        watched,
        TransportWorkerConfig {
            poll_rate_hz: 4000,
            max_coalesce_gap: 64,
            max_coalesce_chunk: 1024,
            memory_regions: table.memory_regions.clone(),
            batch_channel_capacity: 1024,
        },
        true,
    )
    .expect("spawn initially paused transport worker");
    // The paused state and closed write gate must be visible immediately, before
    // the worker thread has had any chance to poll or execute a write.
    assert!(handle.stats_snapshot().paused);
    handle.send_write(WriteCommand {
        var_id: VariableId(1),
        var: target_var,
        value: ScalarValue::Float(3.0),
        allowed_range: None,
    });
    let immediate = handle.take_write_feedback();
    assert_eq!(
        immediate.len(),
        1,
        "an initially paused worker must reject writes synchronously: {immediate:?}"
    );
    assert!(
        !immediate[0].ok && immediate[0].message.contains("paused (STOP)"),
        "{immediate:?}"
    );
    std::thread::sleep(Duration::from_millis(60));
    assert!(
        handle.batch_receiver().try_recv().is_err(),
        "an initially paused worker must not emit samples before Resume"
    );
    assert_eq!(handle.stats_snapshot().write_count, 0);
    assert_eq!(handle.stats_snapshot().total_samples, 0);
    assert!(handle.diagnostics_snapshot().write_rejected_paused >= 1);

    handle.send_cmd(ControlCmd::Resume);
    let batch = handle
        .batch_receiver()
        .recv_timeout(Duration::from_secs(2))
        .expect("resumed worker should emit samples");
    assert!(
        batch
            .samples
            .iter()
            .any(|sample| sample.var_id == VariableId(1))
    );
    handle.send_cmd(ControlCmd::Shutdown);
}

#[test]
fn mock_valid_write_is_readback_verified_and_out_of_range_is_rejected() {
    let table = MockFocMotorTarget::build_symbol_table();
    let mut mock = MockFocMotorTarget::new();
    mock.set_auto_step_cycle(false);
    mock.set_glitch_enabled(false);
    let kp_var = table.resolve_path("g_motor_ctrl.iq_pid.kp").unwrap();
    let handle = TransportWorkerHandle::spawn(
        Box::new(mock),
        vec![ActiveVar {
            id: VariableId(4),
            var: kp_var.clone(),
        }],
        TransportWorkerConfig {
            poll_rate_hz: 1000,
            memory_regions: table.memory_regions.clone(),
            ..Default::default()
        },
    )
    .unwrap();

    handle.send_write(WriteCommand {
        var_id: VariableId(4),
        var: kp_var.clone(),
        value: ScalarValue::Float(99.0),
        allowed_range: Some((-10.0, 10.0)),
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let mut rejected = Vec::new();
    while std::time::Instant::now() < deadline {
        rejected = handle.take_write_feedback();
        if !rejected.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    let rejected = rejected.first().expect("out-of-range write feedback");
    assert!(!rejected.ok, "{rejected:?}");
    assert!(
        rejected.message.contains("outside allowed tuning range"),
        "{rejected:?}"
    );

    handle.send_write(WriteCommand {
        var_id: VariableId(4),
        var: kp_var,
        value: ScalarValue::Float(2.5),
        allowed_range: Some((0.0, 5.0)),
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let mut accepted = Vec::new();
    while std::time::Instant::now() < deadline {
        accepted = handle.take_write_feedback();
        if !accepted.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    let accepted = accepted.first().expect("verified write feedback");
    assert!(
        accepted.ok,
        "Mock write must pass strict typed readback: {accepted:?}"
    );
    assert_eq!(accepted.applied_value, Some(2.5));
    assert!(
        accepted
            .message
            .contains("wrote g_motor_ctrl.iq_pid.kp = 2.500000")
    );
}
