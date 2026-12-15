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
        var: target_var,
        value: ScalarValue::Float(4.5),
    });
    handle.send_write(WriteCommand {
        var: fault_bf,
        value: ScalarValue::Unsigned(5),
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
        }
    }
    assert!(saw_log, "expected RTT log line from mock");
    assert!(saw_trace, "expected RTOS trace event from mock");

    // Clean shutdown
    handle.send_cmd(ControlCmd::Shutdown);
}
