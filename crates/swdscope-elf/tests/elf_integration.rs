use std::path::PathBuf;
use std::time::Duration;

use swdscope_core::{Endianness, MemoryRegionKind, ScalarSpec, ScalarValue, SymbolTable};
use swdscope_elf::{
    ElfHotReloader, ElfReloadEvent, parse_elf_bytes, parse_elf_file, validate_elf_bytes,
};

fn example_elf_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/mock_foc_motor/foc_motor.elf")
}

#[test]
fn rejects_relocatable_object_header_without_external_toolchain() {
    let mut elf = vec![0u8; 52];
    elf[0..4].copy_from_slice(b"\x7fELF");
    elf[4] = 1; // ELFCLASS32
    elf[5] = 1; // little endian
    elf[6] = 1; // version
    elf[16..18].copy_from_slice(&1u16.to_le_bytes()); // ET_REL
    elf[18..20].copy_from_slice(&40u16.to_le_bytes()); // EM_ARM
    elf[20..24].copy_from_slice(&1u32.to_le_bytes());
    elf[40..42].copy_from_slice(&52u16.to_le_bytes());
    elf[46..48].copy_from_slice(&40u16.to_le_bytes());
    let err = parse_elf_bytes(&elf).expect_err("relocatable ELF header must be rejected");
    assert!(
        err.to_string().to_ascii_lowercase().contains("relocatable"),
        "unexpected error: {err}"
    );
}

#[test]
fn parses_arm_cortex_m_foc_firmware_elf() {
    let path = example_elf_path();
    let table = parse_elf_file(&path).expect("failed to parse foc_motor.elf");
    assert_eq!(table.endian, Endianness::Little);

    // 0. Standard Cortex-M section classification is preserved for 32-bit ARM ELFs.
    let text_region = table
        .memory_regions
        .iter()
        .find(|region| region.name == ".text")
        .expect("missing .text memory region");
    assert_eq!(text_region.kind, MemoryRegionKind::Flash);
    assert!(!text_region.writable);
    let data_region = table
        .memory_regions
        .iter()
        .find(|region| region.name == ".data")
        .expect("missing .data memory region");
    assert_eq!(data_region.kind, MemoryRegionKind::Sram);
    assert!(data_region.writable);

    // 1. Nested struct + array of structs + volatile float
    let iq = table
        .resolve_path("g_motor_ctrl.foc[0].i_q")
        .expect("missing g_motor_ctrl.foc[0].i_q");
    assert_eq!(iq.value_type, ScalarSpec::F32);
    assert!(!iq.read_only);
    assert!(iq.address >= 0x2000_0000 && iq.address < 0x2002_0000);

    let foc1_rpm = table
        .resolve_path("g_motor_ctrl.foc[1].rpm")
        .expect("missing g_motor_ctrl.foc[1].rpm");
    assert_eq!(foc1_rpm.value_type, ScalarSpec::F32);
    assert!(foc1_rpm.address > iq.address);

    let kp = table
        .resolve_path("g_motor_ctrl.id_pid.kp")
        .expect("missing volatile float g_motor_ctrl.id_pid.kp");
    assert_eq!(kp.value_type, ScalarSpec::F32);
    assert!(!kp.read_only);

    // 2. Enum with full enumerator table
    let state = table
        .resolve_path("g_motor_ctrl.state")
        .expect("missing enum g_motor_ctrl.state");
    let variants = state.enum_variants.as_ref().expect("enum variants missing");
    assert!(variants.iter().any(|(v, n)| *v == 0 && n == "MOTOR_IDLE"));
    assert!(
        variants
            .iter()
            .any(|(v, n)| *v == 2 && n == "MOTOR_CLOSED_LOOP")
    );
    assert!(variants.iter().any(|(v, n)| *v == 3 && n == "MOTOR_FAULT"));

    // 3. Bitfields (unsigned & signed)
    let pwm_en = table
        .resolve_path("g_motor_ctrl.flags.pwm_enabled")
        .expect("missing bitfield pwm_enabled");
    assert!(matches!(
        pwm_en.value_type,
        ScalarSpec::Bitfield {
            bit_offset: 0,
            bit_width: 1,
            signed: false,
            ..
        }
    ));

    let fault_code = table
        .resolve_path("g_motor_ctrl.flags.fault_code")
        .expect("missing bitfield fault_code");
    assert!(matches!(
        fault_code.value_type,
        ScalarSpec::Bitfield {
            bit_offset: 4,
            bit_width: 4,
            signed: false,
            ..
        }
    ));

    let trim = table
        .resolve_path("g_motor_ctrl.flags.trim_offset")
        .expect("missing signed bitfield trim_offset");
    assert!(matches!(
        trim.value_type,
        ScalarSpec::Bitfield {
            bit_offset: 8,
            bit_width: 5,
            signed: true,
            ..
        }
    ));
    // Verify decoding the bitfield layout matches C initializers: pwm_enabled=1, hall_ok=1, trim_offset=-3
    let raw_word: u32 = 1 | (1 << 1) | (((-3i32 as u32) & 0x1F) << 8);
    let raw_bytes = raw_word.to_le_bytes();
    assert_eq!(
        trim.value_type
            .decode_from_bytes(&raw_bytes, Endianness::Little)
            .unwrap(),
        ScalarValue::Signed(-3)
    );

    // 4. Lazy array pagination beyond eager index limit (64)
    let high_rx = table
        .resolve_path("g_motor_ctrl.rx_buf[3999]")
        .expect("lazy resolution of rx_buf[3999] failed");
    let base_rx = table
        .resolve_path("g_motor_ctrl.rx_buf[0]")
        .expect("missing rx_buf[0]");
    assert_eq!(high_rx.value_type, ScalarSpec::U8);
    assert_eq!(high_rx.address, base_rx.address + 3999);

    // 5. File-local static variable
    let isr = table
        .resolve_path("s_isr_counter")
        .expect("missing static s_isr_counter");
    assert_eq!(isr.value_type, ScalarSpec::U32);
    assert!(!isr.read_only);

    // 6. Read-only const in Flash (.rodata)
    let max_cur = table
        .resolve_path("g_max_current_limit")
        .expect("missing const g_max_current_limit");
    assert_eq!(max_cur.value_type, ScalarSpec::F32);
    assert!(max_cur.read_only, "const Flash variable must be read_only");
    assert!(max_cur.address >= 0x0800_0000 && max_cur.address < 0x0808_0000);
}

#[test]
fn rejects_truncated_or_corrupted_elf_bytes() {
    assert!(validate_elf_bytes(b"not an elf").is_err());
    let full = std::fs::read(example_elf_path()).unwrap();
    assert!(validate_elf_bytes(&full).is_ok());
    // Truncated ELF (e.g. linker mid-write) must fail validation
    assert!(validate_elf_bytes(&full[..100]).is_err());
}

#[test]
fn elf_hot_reloader_debounces_and_remaps_symbols() {
    let dir = tempfile::tempdir().unwrap();
    let elf_dst = dir.path().join("firmware.elf");
    let elf_bytes = std::fs::read(example_elf_path()).unwrap();
    std::fs::write(&elf_dst, &elf_bytes).unwrap();

    let reloader = ElfHotReloader::watch(elf_dst.clone(), Duration::from_millis(80))
        .expect("watcher failed to start");

    // Every new watcher emits an initial snapshot so Auto-Reload toggling and the
    // parse-to-subscribe window cannot leave a stale symbol table behind.
    let initial = reloader
        .receiver()
        .recv_timeout(Duration::from_secs(3))
        .expect("did not receive initial ELF snapshot");
    assert!(
        matches!(initial, ElfReloadEvent::Reloaded { .. }),
        "unexpected initial reload error"
    );

    // Simulate linker rewrite after brief pause
    std::thread::sleep(Duration::from_millis(50));
    std::fs::write(&elf_dst, &elf_bytes).unwrap();

    let ev = reloader
        .receiver()
        .recv_timeout(Duration::from_secs(3))
        .expect("did not receive ELF reload event");
    match ev {
        ElfReloadEvent::Reloaded { table, .. } => {
            let report = table.remap_paths(&[
                "g_motor_ctrl.foc[0].i_q".to_string(),
                "g_motor_ctrl.id_pid.kp".to_string(),
                "nonexistent.var".to_string(),
            ]);
            assert_eq!(report.remapped.len(), 2);
            assert_eq!(report.missing.len(), 1);
            assert_eq!(report.summary_line(), "ELF Reloaded (2/3 symbols remapped)");
        }
        ElfReloadEvent::Error(err) => panic!("unexpected reload error: {err}"),
    }
}

#[test]
fn symbol_address_resolves_nested_struct_and_array_nodes_from_example_elf() {
    let table = parse_elf_file(&example_elf_path()).expect("failed to parse foc_motor.elf");
    let base = table
        .resolve_path("g_motor_ctrl.foc[0].i_q")
        .expect("missing i_q")
        .address;
    let rx0 = table
        .resolve_path("g_motor_ctrl.rx_buf[0]")
        .expect("missing rx_buf[0]")
        .address;
    assert_eq!(table.symbol_address("g_motor_ctrl"), Some(base));
    assert_eq!(table.symbol_address("g_motor_ctrl.foc"), Some(base));
    assert_eq!(table.symbol_address("g_motor_ctrl.foc[0]"), Some(base));
    assert_eq!(table.symbol_address("g_motor_ctrl.foc[0].i_q"), Some(base));
    assert_eq!(table.symbol_address("g_motor_ctrl.rx_buf"), Some(rx0));
    assert_eq!(
        table.symbol_address("g_motor_ctrl.rx_buf[3999]"),
        Some(rx0 + 3999)
    );
    assert_eq!(
        table.resolve_node_address("g_motor_ctrl.foc[1]"),
        Some(base + 28)
    );
    assert_eq!(table.symbol_address("g_motor_ctrl.no_such_member"), None);
}

fn mutated_example_elf_bytes() -> Vec<u8> {
    let mut bytes = std::fs::read(example_elf_path()).unwrap();
    let needle = b"g_max_current_limit";
    let replacement = b"g_max_current_limiX";
    let pos = bytes
        .windows(needle.len())
        .position(|window| window == needle)
        .expect("example ELF should contain the const symbol name");
    bytes[pos..pos + needle.len()].copy_from_slice(replacement);
    bytes
}

fn table_has_root(table: &SymbolTable, name: &str) -> bool {
    table.roots.iter().any(|root| root.name == name)
}

#[test]
fn elf_hot_reloader_initial_snapshot_and_immediate_rewrite_use_latest_file() {
    let dir = tempfile::tempdir().unwrap();
    let elf_dst = dir.path().join("firmware.elf");
    std::fs::write(&elf_dst, std::fs::read(example_elf_path()).unwrap()).unwrap();
    let reloader = ElfHotReloader::watch(elf_dst.clone(), Duration::from_millis(60)).unwrap();
    let initial = reloader
        .receiver()
        .recv_timeout(Duration::from_secs(3))
        .expect("missing initial reload");
    match initial {
        ElfReloadEvent::Reloaded { table, .. } => {
            assert!(table_has_root(&table, "g_max_current_limit"));
        }
        ElfReloadEvent::Error(err) => panic!("initial snapshot failed: {err}"),
    }

    // Rewrite immediately after subscription; either the initial parse or the queued
    // filesystem event must deliver the new table promptly.
    std::fs::write(&elf_dst, mutated_example_elf_bytes()).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    let mut saw_new = false;
    while std::time::Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        match reloader.receiver().recv_timeout(remaining) {
            Ok(ElfReloadEvent::Reloaded { table, .. }) => {
                if table_has_root(&table, "g_max_current_limiX") {
                    saw_new = true;
                    break;
                }
            }
            Ok(ElfReloadEvent::Error(_)) => continue,
            Err(_) => break,
        }
    }
    assert!(saw_new, "immediate post-subscribe rewrite was not observed");
}

#[cfg(unix)]
fn make_file_symlink(target: &std::path::Path, link: &std::path::Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(windows)]
fn make_file_symlink(target: &std::path::Path, link: &std::path::Path) -> std::io::Result<()> {
    std::os::windows::fs::symlink_file(target, link)
}

#[test]
fn elf_hot_reloader_follows_symlink_retargeting_when_os_allows_symlinks() {
    let dir = tempfile::tempdir().unwrap();
    let target1 = dir.path().join("target1.elf");
    let target2 = dir.path().join("target2.elf");
    let link = dir.path().join("firmware.elf");
    std::fs::write(&target1, std::fs::read(example_elf_path()).unwrap()).unwrap();
    std::fs::write(&target2, mutated_example_elf_bytes()).unwrap();
    if make_file_symlink(&target1, &link).is_err() {
        // Windows without symlink privilege: skip rather than fail the suite.
        return;
    }
    let reloader = ElfHotReloader::watch(link.clone(), Duration::from_millis(60)).unwrap();
    let initial = reloader
        .receiver()
        .recv_timeout(Duration::from_secs(3))
        .expect("missing initial reload for symlink");
    match initial {
        ElfReloadEvent::Reloaded { table, .. } => {
            assert!(table_has_root(&table, "g_max_current_limit"));
        }
        ElfReloadEvent::Error(err) => panic!("symlink initial reload failed: {err}"),
    }

    #[cfg(unix)]
    {
        let next_link = dir.path().join("firmware.next");
        make_file_symlink(&target2, &next_link).unwrap();
        std::fs::rename(&next_link, &link).unwrap(); // atomic symlink retarget
    }
    #[cfg(windows)]
    {
        std::fs::remove_file(&link).unwrap();
        make_file_symlink(&target2, &link).unwrap();
    }

    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    let mut saw_retarget = false;
    while std::time::Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        match reloader.receiver().recv_timeout(remaining) {
            Ok(ElfReloadEvent::Reloaded { table, .. }) => {
                if table_has_root(&table, "g_max_current_limiX") {
                    saw_retarget = true;
                    break;
                }
            }
            Ok(ElfReloadEvent::Error(_)) => continue,
            Err(_) => break,
        }
    }
    assert!(
        saw_retarget,
        "symlink retarget did not reload the new target"
    );
}

#[test]
fn parses_dwarf5_bitfields_and_arrays_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let c_src = repo_root.join("examples/mock_foc_motor/foc_motor_firmware.c");
    let obj = dir.path().join("dwarf5.o");

    let out = std::process::Command::new("clang")
        .args([
            "--target=arm-none-eabi",
            "-mcpu=cortex-m4",
            "-mthumb",
            "-g",
            "-gdwarf-5",
            "-O0",
            "-ffreestanding",
            "-c",
        ])
        .arg(&c_src)
        .arg("-o")
        .arg(&obj)
        .output();

    let Ok(compile) = out else {
        return;
    };
    if !compile.status.success() {
        return;
    }

    // Relocatable object files have unresolved section-relative addresses and must be
    // rejected rather than presented as live target addresses.
    let reloc_err = parse_elf_file(&obj)
        .expect_err("relocatable .o must be rejected; link it into a firmware ELF first");
    assert!(
        reloc_err
            .to_string()
            .to_ascii_lowercase()
            .contains("relocatable"),
        "unexpected relocatable error: {reloc_err}"
    );

    // Link the DWARF-5 object into a fixed-address executable when the toolchain has a
    // usable linker; skip only the DWARF-5 symbol assertions if linking is unavailable.
    let exe = dir.path().join("dwarf5.elf");
    let link = std::process::Command::new("clang")
        .args([
            "--target=arm-none-eabi",
            "-mcpu=cortex-m4",
            "-mthumb",
            "-nostdlib",
            "-fuse-ld=lld",
            "-Wl,-e,0",
            "-Wl,-Ttext=0x08000000",
        ])
        .arg(&obj)
        .arg("-o")
        .arg(&exe)
        .output();
    let Ok(link) = link else { return };
    if !link.status.success() {
        return;
    }

    let table = parse_elf_file(&exe).expect("failed to parse linked DWARF-5 ELF");
    let trim = table
        .resolve_path("g_motor_ctrl.flags.trim_offset")
        .expect("missing DWARF-5 signed bitfield trim_offset");
    assert!(matches!(
        trim.value_type,
        ScalarSpec::Bitfield {
            bit_offset: 8,
            bit_width: 5,
            signed: true,
            ..
        }
    ));
}
