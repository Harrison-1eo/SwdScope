use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use object::{Object, ObjectSection};
use swdscope_core::{Endianness, ScalarSpec, ScalarValue, SymbolTable, WatchVariable};
use swdscope_elf::{ElfHotReloader, ElfReloadEvent, parse_elf_file};

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name)
}

fn parse_fixture(name: &str) -> SymbolTable {
    parse_elf_file(&fixture(name)).unwrap_or_else(|e| panic!("{name} must parse: {e}"))
}

fn bitfield(table: &SymbolTable, path: &str) -> (u8, u8, u8, bool) {
    let var = table
        .resolve_path(path)
        .unwrap_or_else(|| panic!("missing scalar {path}"));
    match var.value_type {
        ScalarSpec::Bitfield {
            container_bytes,
            bit_offset,
            bit_width,
            signed,
        } => (container_bytes, bit_offset, bit_width, signed),
        other => panic!("{path} is not a bitfield: {other:?}"),
    }
}

fn decode_variable_from_image(path: &PathBuf, var: &WatchVariable) -> ScalarValue {
    let image = std::fs::read(path).unwrap();
    decode_variable_from_bytes(&image, var)
}

fn decode_variable_from_bytes(image: &[u8], var: &WatchVariable) -> ScalarValue {
    let file = object::File::parse(image).unwrap();
    let size = var.value_type.byte_size() as u64;
    let section = file
        .sections()
        .find(|section| {
            var.address >= section.address()
                && var.address.saturating_add(size)
                    <= section.address().saturating_add(section.size())
        })
        .unwrap_or_else(|| panic!("no section for {} @{:#x}", var.canonical_path, var.address));
    let data = section.data().unwrap();
    let offset = (var.address - section.address()) as usize;
    var.value_type
        .decode_from_bytes(&data[offset..offset + size as usize], var.endian)
        .unwrap_or_else(|e| panic!("decode {} failed: {e}", var.canonical_path))
}

fn raw_variable_bytes(image: &[u8], var: &WatchVariable) -> Vec<u8> {
    raw_bytes_at(image, var.address, var.value_type.byte_size() as u64)
}

fn raw_bytes_at(image: &[u8], address: u64, size: u64) -> Vec<u8> {
    let file = object::File::parse(image).unwrap();
    let section = file
        .sections()
        .find(|section| {
            address >= section.address()
                && address.saturating_add(size) <= section.address().saturating_add(section.size())
        })
        .unwrap_or_else(|| panic!("no section for @{address:#x}"));
    let data = section.data().unwrap();
    let offset = (address - section.address()) as usize;
    data[offset..offset + size as usize].to_vec()
}

fn container_value(bytes: &[u8], endian: Endianness) -> u64 {
    let mut padded = [0u8; 8];
    match endian {
        Endianness::Little => {
            padded[..bytes.len()].copy_from_slice(bytes);
            u64::from_le_bytes(padded)
        }
        Endianness::Big => {
            padded[8 - bytes.len()..].copy_from_slice(bytes);
            u64::from_be_bytes(padded)
        }
    }
}

fn decoded_matches_expected(var: &WatchVariable, value: &ScalarValue, expected: i64) -> bool {
    match value {
        // The native helper printed unsigned fields through `%lld`, so values above
        // i64::MAX appear as wrapped negative decimals in the expected file.
        ScalarValue::Unsigned(actual) => *actual == expected as u64,
        ScalarValue::Signed(actual) => i128::from(*actual) == i128::from(expected),
        _ => panic!(
            "{} decoded with unexpected scalar form {value:?} for {:?}",
            var.canonical_path, var.value_type
        ),
    }
}

#[test]
fn packed_bitfields_decode_the_real_compiler_laid_out_values() {
    for (name, endian) in [
        ("packed_layout_le_d4.elf", Endianness::Little),
        ("packed_layout_be_d4.elf", Endianness::Big),
    ] {
        let image_path = fixture(name);
        let table = parse_elf_file(&image_path).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(table.endian, endian);
        let expected = [
            ("g_packed_layout.a", ScalarValue::Unsigned(0xAB)),
            ("g_packed_layout.b", ScalarValue::Unsigned(0x1F)),
            ("g_packed_layout.c", ScalarValue::Unsigned(0xABC)),
            ("g_packed_layout.d", ScalarValue::Unsigned(0x123456789A)),
            ("g_packed_layout.e", ScalarValue::Unsigned(0xCDEF)),
        ];
        for (symbol_path, value) in expected {
            let var = table
                .resolve_path(symbol_path)
                .unwrap_or_else(|| panic!("{name}: missing {symbol_path}"));
            assert_eq!(
                decode_variable_from_image(&image_path, &var),
                value,
                "{name} {symbol_path} decoded at address {:#x} as {:?}",
                var.address,
                var.value_type
            );
        }
    }
}

#[test]
fn real_compiler_packed_and_cross_container_bitfields_are_accepted() {
    // Real GCC 9.4 / Clang 10 output for packed bitfields that previously rejected
    // the entire ELF, plus negative DWARF4 bit_offset sentinels (-1/-2/0xffff...).
    for name in [
        "packed3_gcc.elf",
        "packed3_clang.elf",
        "packed2_gcc_d4.elf",
        "packed2_clang_d4.elf",
        "packed2_gcc_d5.elf",
        "packed2_clang_d5.elf",
        "packed_be_d4.elf",
        "rich_gcc_d4.elf",
        "rich_gcc_d5.elf",
        "rich_clang_d4.elf",
        "rich_clang_d5.elf",
        "rich2_gcc_d4.elf",
        "rich2_gcc_d5.elf",
        "rich2_clang_d4.elf",
        "rich2_clang_d5.elf",
        "rich2_be_d4.elf",
        "rich2_be_d5.elf",
        "rich2_arm64_d4.elf",
        "rich2_arm64_d5.elf",
        "rich2_elf32_gcc_d4.elf",
        "rich2_elf32_gcc_d5.elf",
        "cpp_member_O0_d4.elf",
        "cpp_member_O0_d5.elf",
    ] {
        let table = parse_fixture(name);
        assert!(!table.roots.is_empty(), "{name} produced no roots");
        assert!(!table.flat_scalars.is_empty(), "{name} produced no scalars");
    }

    for name in ["packed3_gcc.elf", "packed3_clang.elf"] {
        let table = parse_fixture(name);
        // struct P4 { uint8_t a; uint32_t b:5; } is 2 bytes; b starts in byte 1.
        assert_eq!(table.resolve_path("g_p4.b").unwrap().address, 0x402004);
        assert_eq!(bitfield(&table, "g_p4.b"), (1, 0, 5, false));
        assert_eq!(bitfield(&table, "g_p5.b"), (1, 0, 8, false));
    }

    // 24-bit packed field in a 4-byte struct: uint8_t a followed by 24 bits.
    for name in [
        "packed2_gcc_d4.elf",
        "packed2_clang_d4.elf",
        "packed2_gcc_d5.elf",
        "packed2_clang_d5.elf",
    ] {
        let table = parse_fixture(name);
        assert_eq!(bitfield(&table, "g_p3.b"), (4, 8, 24, false));
        // The 33-bit fields whose packed parent is only 5/6 bytes cannot be covered
        // by a 1/2/4/8-byte read window inside the object; they are omitted rather
        // than rejecting the image or reading outside the parent.
        assert!(table.roots.iter().any(|r| r.name == "g_p1"));
        assert!(table.roots.iter().any(|r| r.name == "g_p2"));
        assert!(table.resolve_path("g_p1.b").is_none());
        assert!(table.resolve_path("g_p2.b").is_none());
    }

    for name in ["rich_gcc_d4.elf", "rich_clang_d4.elf"] {
        let table = parse_fixture(name);
        let a = table.resolve_path("g_packed.a").unwrap();
        let d = table.resolve_path("g_packed.d").unwrap();
        assert_eq!(d.address - a.address, 3, "{name}");
        assert_eq!(bitfield(&table, "g_packed.d"), (8, 1, 40, false));
    }
    for name in ["rich2_elf32_gcc_d4.elf", "rich2_elf32_gcc_d5.elf"] {
        let table = parse_fixture(name);
        let a = table.resolve_path("g_weird.a").unwrap();
        let f = table.resolve_path("g_weird.f").unwrap();
        assert_eq!(f.address - a.address, 4, "{name}");
        assert_eq!(bitfield(&table, "g_weird.f"), (8, 9, 33, false));
    }
    let d4 = parse_fixture("rich_gcc_d4.elf");
    let a = d4.resolve_path("g_weird.a").unwrap();
    let f = d4.resolve_path("g_weird.f").unwrap();
    assert_eq!(f.address - a.address, 8);
    assert_eq!(bitfield(&d4, "g_weird.f"), (8, 0, 33, false));

    // Same big-endian bit positions decoded from DWARF4 and DWARF5, including the
    // GCC negative-bit-offset packed field.
    let be4 = parse_fixture("rich2_be_d4.elf");
    let be5 = parse_fixture("rich2_be_d5.elf");
    for path in [
        "g_weird.b",
        "g_weird.c",
        "g_weird.d",
        "g_weird.e",
        "g_weird.f",
        "g_outer.bits2",
        "g_outer.ro_bits",
    ] {
        assert_eq!(bitfield(&be4, path), bitfield(&be5, path), "{path}");
    }
    assert_eq!(bitfield(&be4, "g_weird.b"), (4, 19, 5, false));
    assert_eq!(bitfield(&be4, "g_weird.f"), (8, 31, 33, false));
    let packed_be = parse_fixture("packed_be_d4.elf");
    assert_eq!(bitfield(&packed_be, "g_packed_be.b"), (4, 19, 5, false));
    assert_eq!(bitfield(&packed_be, "g_packed_be.c"), (4, 7, 12, false));
    let a = packed_be.resolve_path("g_packed_be.a").unwrap();
    let d = packed_be.resolve_path("g_packed_be.d").unwrap();
    assert_eq!(d.address - a.address, 3);
    assert_eq!(bitfield(&packed_be, "g_packed_be.d"), (8, 23, 40, false));
}

#[test]
fn clang_fullwidth_packed_bitfields_decode_bytes_and_rmw_preserve_neighbours() {
    // Clang 10 omits DW_AT_bit_size/DW_AT_bit_offset for a packed bitfield whose
    // width equals its storage type (int8_t c:8 below). The member looks like a
    // plain int8_t at byte 0, but physical layout is bits 6..13 of the 2-byte
    // struct. Because Clang also omits unnamed padding DIEs, DWARF alone cannot
    // prove that bits 6..13 have no hidden padding before c: a hidden `:1`
    // padding bit would leave the same DIEs and parent size while moving c to
    // bits 7..14. The conservative parser must therefore skip c rather than
    // risk a wrong value or a destructive read-modify-write.
    for name in ["clang_fullwidth_d4.elf", "clang_fullwidth_d5.elf"] {
        let image = std::fs::read(fixture(name)).unwrap();
        let table = parse_fixture(name);
        assert_eq!(bitfield(&table, "g.a"), (1, 0, 5, false), "{name}");
        assert_eq!(bitfield(&table, "g.b"), (1, 5, 1, false), "{name}");
        assert!(
            table.resolve_path("g.c").is_none(),
            "{name}: c is not provably byte-aligned; it must be skipped, not guessed"
        );
        let a = table.resolve_path("g.a").unwrap();
        let b = table.resolve_path("g.b").unwrap();
        assert_eq!(
            decode_variable_from_bytes(&image, &a),
            ScalarValue::Unsigned(1)
        );
        assert_eq!(
            decode_variable_from_bytes(&image, &b),
            ScalarValue::Unsigned(0)
        );
        let original = raw_bytes_at(&image, a.address, 2);
        assert_eq!(original, vec![0xC1, 0x3F], "{name}: real object bytes");
        assert_eq!(
            container_value(&original, Endianness::Little) & !(0xFF << 6),
            1,
            "{name}: a/b occupy the low six bits"
        );

        // Rewriting a must not disturb b or the physical bits belonging to c,
        // even though c itself is intentionally not exposed as a symbol.
        let modified = a
            .value_type
            .apply_bitfield_rmw(
                &original[..1],
                ScalarValue::Unsigned(0x1F),
                Endianness::Little,
            )
            .unwrap();
        assert_eq!(
            a.value_type
                .decode_from_bytes(&modified, Endianness::Little)
                .unwrap(),
            ScalarValue::Unsigned(0x1F),
            "{name}"
        );
        assert_eq!(
            modified[0] & !0x1F,
            original[0] & !0x1F,
            "{name}: RMW on a changed neighboring bits"
        );
        let reloaded_a = a
            .value_type
            .decode_from_bytes(&modified[..1], Endianness::Little)
            .unwrap();
        assert_eq!(reloaded_a, ScalarValue::Unsigned(0x1F));
        let b_rewritten = b
            .value_type
            .apply_bitfield_rmw(&original[..1], ScalarValue::Unsigned(1), Endianness::Little)
            .unwrap();
        assert_eq!(
            b_rewritten[0] & !(1 << 5),
            original[0] & !(1 << 5),
            "{name}: RMW on b changed neighboring bits"
        );
        assert_eq!(
            b.value_type
                .decode_from_bytes(&b_rewritten[..1], Endianness::Little)
                .unwrap(),
            ScalarValue::Unsigned(1)
        );
    }
}

fn assert_exposed_fields_are_byte_disjoint_and_rmw_safe(
    table: &SymbolTable,
    image: &[u8],
    name: &str,
) {
    let vars: Vec<&WatchVariable> = table.flat_scalars.values().collect();
    for (index, var) in vars.iter().enumerate() {
        if matches!(var.value_type, ScalarSpec::Bitfield { .. }) {
            continue;
        }
        let start = var.address;
        let end = start
            .checked_add(var.value_type.byte_size() as u64)
            .expect("scalar address overflow");
        for (other_index, other) in vars.iter().enumerate() {
            if index == other_index {
                continue;
            }
            let other_start = other.address;
            let other_end = other_start
                .checked_add(other.value_type.byte_size() as u64)
                .expect("scalar address overflow");
            assert!(
                end <= other_start || other_end <= start,
                "{name}: ordinary field {} @[{start:#x},{end:#x}) is not byte-exclusive: overlaps {} @[{other_start:#x},{other_end:#x})",
                var.canonical_path,
                other.canonical_path
            );
        }
    }
    for var in &vars {
        let ScalarSpec::Bitfield {
            container_bytes,
            bit_offset,
            bit_width,
            signed,
        } = var.value_type
        else {
            continue;
        };
        let original = raw_variable_bytes(image, var);
        assert_eq!(
            original.len(),
            container_bytes as usize,
            "{name}: {}",
            var.canonical_path
        );
        let decoded = decode_variable_from_bytes(image, var);
        let target = if signed {
            if decoded == ScalarValue::Signed(0) {
                ScalarValue::Signed(-1)
            } else {
                ScalarValue::Signed(0)
            }
        } else if decoded == ScalarValue::Unsigned(0) {
            ScalarValue::Unsigned(1)
        } else {
            ScalarValue::Unsigned(0)
        };
        let modified = var
            .value_type
            .apply_bitfield_rmw(&original, target, var.endian)
            .unwrap_or_else(|e| panic!("{name}: {} RMW failed: {e}", var.canonical_path));
        let mask = if bit_width == 64 {
            u64::MAX
        } else {
            (1u64 << bit_width) - 1
        };
        let field_mask = mask.checked_shl(u32::from(bit_offset)).unwrap_or(0);
        assert_eq!(
            field_mask.count_ones(),
            u32::from(bit_width),
            "{name}: {}",
            var.canonical_path
        );
        let old_bits = container_value(&original, var.endian);
        let new_bits = container_value(&modified, var.endian);
        assert_eq!(
            old_bits & !field_mask,
            new_bits & !field_mask,
            "{name}: {} RMW corrupted bits outside the field",
            var.canonical_path
        );
        assert_eq!(
            var.value_type
                .decode_from_bytes(&modified, var.endian)
                .unwrap(),
            target,
            "{name}: {} decode after RMW",
            var.canonical_path
        );
    }
}

#[test]
fn clang_plain_members_with_hidden_unnamed_padding_are_never_plain_decoded() {
    // Real Clang 10 output for:
    //   struct __attribute__((packed)) P {
    //       uint8_t a; uint8_t :2; uint8_t x:8;
    //       uint32_t z __attribute__((aligned(4)));
    //   };
    // and P2 with packed on x:8 itself.  Clang emits a@0, x@1, z@4, size 8
    // with no bit_size/bit_offset for x, although x physically starts at
    // bit 10 (P) or bit 12 (P2).  DWARF cannot distinguish this from ordinary
    // byte members.  Only the forced aligned z at byte 4 may remain exposed;
    // x (and a) must be safely skipped.
    let le_p = [0x11u8, 0x88, 0x00, 0x00, 0x44, 0x33, 0x22, 0x11];
    let le_p2 = [0x33u8, 0x10, 0x01, 0x00, 0x88, 0x77, 0x66, 0x55];
    let be_p = [0x11u8, 0x08, 0x80, 0x00, 0x11, 0x22, 0x33, 0x44];
    let be_p2 = [0x33u8, 0x11, 0x00, 0x00, 0x55, 0x66, 0x77, 0x88];
    let cases: [(&str, Endianness, [u8; 8], [u8; 8]); 4] = [
        (
            "clang_plain_padding_le_d4.elf",
            Endianness::Little,
            le_p,
            le_p2,
        ),
        (
            "clang_plain_padding_be_d4.elf",
            Endianness::Big,
            be_p,
            be_p2,
        ),
        (
            "clang_plain_padding_le_d5.elf",
            Endianness::Little,
            le_p,
            le_p2,
        ),
        (
            "clang_plain_padding_be_d5.elf",
            Endianness::Big,
            be_p,
            be_p2,
        ),
    ];
    for (name, endian, raw_p, raw_p2) in cases {
        let image = std::fs::read(fixture(name)).unwrap();
        let table = parse_fixture(name);
        assert_eq!(table.endian, endian, "{name}");
        for (root_path, raw, z_value) in [
            ("g_p", raw_p, 0x1122_3344u32),
            ("g_p2", raw_p2, 0x5566_7788u32),
        ] {
            for forbidden in ["a", "x"] {
                let path = format!("{root_path}.{forbidden}");
                assert!(
                    table.resolve_path(&path).is_none(),
                    "{name}: shifted/ambiguous member {path} must be skipped"
                );
            }
            let root = table
                .roots
                .iter()
                .find(|root| root.canonical_path == root_path)
                .unwrap_or_else(|| panic!("{name}: missing root {root_path}"));
            assert_eq!(
                raw_bytes_at(&image, root.address, 8),
                raw,
                "{name}: native object bytes for {root_path}"
            );
            let z = table
                .resolve_path(&format!("{root_path}.z"))
                .unwrap_or_else(|| panic!("{name}: forced aligned z disappeared"));
            assert_eq!(z.value_type, ScalarSpec::U32, "{name}: {root_path}.z");
            assert_eq!(z.address, root.address + 4, "{name}: {root_path}.z");
            assert_eq!(
                z.value_type.decode_from_bytes(&raw[4..8], endian).unwrap(),
                ScalarValue::Unsigned(u64::from(z_value)),
                "{name}: {root_path}.z native value"
            );
            // A whole-byte write to the only exposed ordinary member touches
            // only bytes 4..8 and cannot destroy hidden padding or x bits in
            // bytes 0..2.
            let mut written = raw.to_vec();
            let new_z = 0xDEAD_BEEFu32;
            match endian {
                Endianness::Little => written[4..8].copy_from_slice(&new_z.to_le_bytes()),
                Endianness::Big => written[4..8].copy_from_slice(&new_z.to_be_bytes()),
            }
            assert_eq!(
                &written[..4],
                &raw[..4],
                "{name}: {root_path}.z ordinary write corrupted hidden-padding bytes"
            );
        }
        assert_exposed_fields_are_byte_disjoint_and_rmw_safe(&table, &image, name);
    }
}

#[test]
fn clang_unsupported_integral_storage_is_movable_and_never_emitted_as_plain() {
    for (name, endian) in [
        ("clang_unsupported_integral_le_d4.elf", Endianness::Little),
        ("clang_unsupported_integral_be_d4.elf", Endianness::Big),
        ("clang_unsupported_integral_le_d5.elf", Endianness::Little),
        ("clang_unsupported_integral_be_d5.elf", Endianness::Big),
    ] {
        let image = std::fs::read(fixture(name)).unwrap();
        let table = parse_fixture(name);
        assert_eq!(table.endian, endian, "{name}");
        for forbidden in ["g_x1.y", "g_x1.x"] {
            assert!(
                table.resolve_path(forbidden).is_none(),
                "{name}: unsupported integral x must be a movable barrier, so {forbidden} must be skipped"
            );
        }
        let a = table
            .resolve_path("g_x1.a")
            .unwrap_or_else(|| panic!("{name}: explicit bitfield a disappeared"));
        assert_eq!(
            decode_variable_from_bytes(&image, &a),
            ScalarValue::Unsigned(5),
            "{name}: g_x1.a native value"
        );
        let x1_fields = table
            .flat_scalars
            .keys()
            .filter(|path| path.starts_with("g_x1."))
            .count();
        assert_eq!(
            x1_fields, 1,
            "{name}: only explicit a may remain under g_x1"
        );
        assert_exposed_fields_are_byte_disjoint_and_rmw_safe(&table, &image, name);
    }

    for (name, endian) in [
        (
            "clang_unsupported_integral_cpp_le_d4.elf",
            Endianness::Little,
        ),
        ("clang_unsupported_integral_cpp_be_d4.elf", Endianness::Big),
        (
            "clang_unsupported_integral_cpp_le_d5.elf",
            Endianness::Little,
        ),
        ("clang_unsupported_integral_cpp_be_d5.elf", Endianness::Big),
    ] {
        let image = std::fs::read(fixture(name)).unwrap();
        let table = parse_fixture(name);
        assert_eq!(table.endian, endian, "{name}");
        for forbidden in [
            "g_xutf16.y",
            "g_xutf16.x",
            "g_xutf32.y",
            "g_xutf32.x",
            "g_xutf16bf.y",
            "g_xutf16bf.x",
            "g_xbool8.y",
            "g_xbool8.x",
            "g_xenumbool.y",
            "g_xenumbool.x",
            "g_xenum32.y",
        ] {
            assert!(
                table.resolve_path(forbidden).is_none(),
                "{name}: {forbidden} must be skipped rather than misread"
            );
        }
        for path in [
            "g_xutf16.a",
            "g_xutf32.a",
            "g_xutf16bf.a",
            "g_xbool8.a",
            "g_xenumbool.a",
            "g_xenum32.a",
        ] {
            let a = table
                .resolve_path(path)
                .unwrap_or_else(|| panic!("{name}: explicit bitfield {path} disappeared"));
            assert_eq!(
                decode_variable_from_bytes(&image, &a),
                ScalarValue::Unsigned(5),
                "{name}: {path} native value"
            );
        }
        let x = table
            .resolve_path("g_xenum32.x")
            .unwrap_or_else(|| panic!("{name}: provably byte-aligned enum x disappeared"));
        assert_eq!(x.value_type, ScalarSpec::U32, "{name}: g_xenum32.x");
        assert_eq!(
            decode_variable_from_bytes(&image, &x),
            ScalarValue::Unsigned(1),
            "{name}: g_xenum32.x native value"
        );
        assert_exposed_fields_are_byte_disjoint_and_rmw_safe(&table, &image, name);
    }
}

#[test]
fn clang_explicit_128_bit_bitfield_never_misreads_member_or_neighbours() {
    for name in [
        "clang_explicit128_le_d4.elf",
        "clang_explicit128_be_d4.elf",
        "clang_explicit128_le_d5.elf",
        "clang_explicit128_be_d5.elf",
    ] {
        let image = std::fs::read(fixture(name)).unwrap();
        match parse_elf_file(&fixture(name)) {
            Ok(table) => {
                // Skipping only the unsupported 127-bit member is allowed;
                // fail-closed (Err) is equally allowed.  Misreading is not.
                assert_eq!(
                    table.endian,
                    if name.contains("_be_") {
                        Endianness::Big
                    } else {
                        Endianness::Little
                    },
                    "{name}"
                );
                assert!(
                    table.resolve_path("g_e128.x").is_none(),
                    "{name}: 127-bit __int128 must never be exposed"
                );
                assert!(
                    table.resolve_path("g_e128.y").is_none(),
                    "{name}: y next to unsupported __int128 must be skipped"
                );
                if let Some(a) = table.resolve_path("g_e128.a") {
                    assert_eq!(
                        decode_variable_from_bytes(&image, &a),
                        ScalarValue::Unsigned(5),
                        "{name}: g_e128.a"
                    );
                }
                assert_exposed_fields_are_byte_disjoint_and_rmw_safe(&table, &image, name);
            }
            Err(error) => {
                assert!(
                    error.to_string().contains("exceeds 64 bits"),
                    "{name}: unexpected fail-closed diagnostic: {error}"
                );
            }
        }
    }
}

#[test]
fn gcc_real_probes_decode_only_exact_bits_or_fail_closed() {
    // GCC 9.4 emits explicit bit offsets for P/P2 (x physically at bit 10/12)
    // and explicit bit fields for the C++ bool/UTF/enum probes. Those exact
    // explicit fields are verified against native initialized values.
    for name in ["plain_padding_gcc_le_d4.elf", "plain_padding_gcc_le_d5.elf"] {
        let image = std::fs::read(fixture(name)).unwrap();
        let table = parse_fixture(name);
        for (root_path, x_native, z_native) in [
            ("g_p", 0x22u64, 0x1122_3344u64),
            ("g_p2", 0x44u64, 0x5566_7788u64),
        ] {
            let x = table
                .resolve_path(&format!("{root_path}.x"))
                .unwrap_or_else(|| panic!("{name}: GCC explicit {root_path}.x missing"));
            assert!(
                matches!(x.value_type, ScalarSpec::Bitfield { .. }),
                "{name}: GCC {root_path}.x must be an exact bitfield, got {:?}",
                x.value_type
            );
            assert_eq!(
                decode_variable_from_bytes(&image, &x),
                ScalarValue::Unsigned(x_native),
                "{name}: {root_path}.x native value"
            );
            let z = table
                .resolve_path(&format!("{root_path}.z"))
                .unwrap_or_else(|| panic!("{name}: {root_path}.z missing"));
            assert_eq!(z.value_type, ScalarSpec::U32, "{name}: {root_path}.z");
            assert_eq!(
                decode_variable_from_bytes(&image, &z),
                ScalarValue::Unsigned(z_native),
                "{name}: {root_path}.z native value"
            );
        }
        assert_exposed_fields_are_byte_disjoint_and_rmw_safe(&table, &image, name);
    }

    for name in [
        "unsupported_integral_cpp_gcc_le_d4.elf",
        "unsupported_integral_cpp_gcc_le_d5.elf",
    ] {
        let image = std::fs::read(fixture(name)).unwrap();
        let table = parse_fixture(name);
        for y_path in [
            "g_xutf16.y",
            "g_xutf32.y",
            "g_xutf16bf.y",
            "g_xbool8.y",
            "g_xenumbool.y",
            "g_xenum32.y",
        ] {
            let y = table
                .resolve_path(y_path)
                .unwrap_or_else(|| panic!("{name}: GCC explicit {y_path} missing"));
            assert!(
                matches!(y.value_type, ScalarSpec::Bitfield { .. }),
                "{name}: {y_path} must be an exact bitfield, got {:?}",
                y.value_type
            );
            assert_eq!(
                decode_variable_from_bytes(&image, &y),
                ScalarValue::Unsigned(90),
                "{name}: {y_path} native value"
            );
        }
        assert_eq!(
            decode_variable_from_bytes(&image, &table.resolve_path("g_xbool8.x").unwrap()),
            ScalarValue::Unsigned(1),
            "{name}: g_xbool8.x"
        );
        assert_eq!(
            decode_variable_from_bytes(&image, &table.resolve_path("g_xenumbool.x").unwrap()),
            ScalarValue::Unsigned(1),
            "{name}: g_xenumbool.x"
        );
        assert_eq!(
            decode_variable_from_bytes(&image, &table.resolve_path("g_xutf16bf.x").unwrap()),
            ScalarValue::Unsigned(67),
            "{name}: g_xutf16bf.x"
        );
        assert_eq!(
            decode_variable_from_bytes(&image, &table.resolve_path("g_xenum32.x").unwrap()),
            ScalarValue::Unsigned(1),
            "{name}: g_xenum32.x"
        );
        // GCC emits no bit attributes for the ordinary UTF members; they stay
        // unsupported and are never exposed.
        assert!(table.resolve_path("g_xutf16.x").is_none(), "{name}");
        assert!(table.resolve_path("g_xutf32.x").is_none(), "{name}");
        assert_exposed_fields_are_byte_disjoint_and_rmw_safe(&table, &image, name);
    }

    // GCC emits explicit >64-bit bit_size attrs for __int128; fail-closed
    // rejection is the allowed safe outcome (never a wrong value).
    for name in [
        "unsupported_integral_gcc_le_d4.elf",
        "unsupported_integral_gcc_le_d5.elf",
        "explicit128_gcc_le_d4.elf",
        "explicit128_gcc_le_d5.elf",
    ] {
        let image = std::fs::read(fixture(name)).unwrap();
        match parse_elf_file(&fixture(name)) {
            Ok(table) => {
                assert!(table.resolve_path("g_x1.x").is_none(), "{name}");
                assert!(table.resolve_path("g_x1.y").is_none(), "{name}");
                assert!(table.resolve_path("g_e128.x").is_none(), "{name}");
                assert!(table.resolve_path("g_e128.y").is_none(), "{name}");
                assert_exposed_fields_are_byte_disjoint_and_rmw_safe(&table, &image, name);
            }
            Err(error) => {
                assert!(
                    error.to_string().contains("exceeds 64 bits"),
                    "{name}: unexpected fail-closed diagnostic: {error}"
                );
            }
        }
    }
}

#[test]
fn clang_omitted_unnamed_padding_never_guesses_shifted_fullwidth_fields() {
    // Real Clang 10 LE/BE DWARF4/DWARF5 output for the high-risk layout:
    // `uint8_t a:3; uint8_t :2; uint16_t x:16; int8_t y:8;`. Clang emits no DIE
    // for the unnamed `:2` padding, and emits x/y without bit_size/bit_offset.
    // The parser must never decode x or y at the shifted positions a cursor-only
    // heuristic would infer; it keeps the explicit fields and only recovers
    // attribute-less members whose byte position is forced by explicit anchors.
    for name in [
        "clang_anonpad_d4.elf",
        "clang_anonpad_d5.elf",
        "clang_anonpad_be_d4.elf",
        "clang_anonpad_be_d5.elf",
    ] {
        let image = std::fs::read(fixture(name)).unwrap();
        let table = parse_fixture(name);
        for forbidden in [
            "g_pad.x",
            "g_pad.y",
            "g_tail.x",
            "g_tail.y",
            "g_slack.c",
            "g_noexp.a",
            "g_noexp.x",
            "g_noexp2.a",
            "g_noexp2.x",
            "g_span.x",
            "g_nest.in.x",
            "g_cross.x",
        ] {
            assert!(
                table.resolve_path(forbidden).is_none(),
                "{name}: unprovable/shifted field {forbidden} must be skipped"
            );
        }
        for (path, expected) in [
            ("g_pad.a", ScalarValue::Unsigned(5)),
            ("g_tail.a", ScalarValue::Unsigned(5)),
            ("g_tail.z", ScalarValue::Signed(0x5A)),
            ("g_slack.a", ScalarValue::Unsigned(1)),
            ("g_slack.b", ScalarValue::Unsigned(0)),
            ("g_noexp.y", ScalarValue::Signed(0x55)),
            ("g_span.a", ScalarValue::Unsigned(5)),
            ("g_union.a", ScalarValue::Unsigned(5)),
            ("g_union.x", ScalarValue::Unsigned(0xABCD)),
            ("g_nest.tag", ScalarValue::Unsigned(0x33)),
            ("g_nest.in.a", ScalarValue::Unsigned(5)),
            ("g_nest.tail", ScalarValue::Signed(0x66)),
            ("g_cross.a", ScalarValue::Unsigned(0x0012_3456_789A_BCDE)),
        ] {
            let var = table
                .resolve_path(path)
                .unwrap_or_else(|| panic!("{name}: safe field {path} disappeared"));
            assert_eq!(
                decode_variable_from_bytes(&image, &var),
                expected,
                "{name}: wrong decoded value for {path} at {:#x} ({:?})",
                var.address,
                var.value_type
            );
        }

        // The physical bytes were verified against the native Clang program
        // (LE: 0x1ef579a5 little-endian, BE: a55e6fb8 big-endian).
        let a = table.resolve_path("g_pad.a").unwrap();
        let raw = raw_bytes_at(&image, a.address, 4);
        match table.endian {
            Endianness::Little => assert_eq!(raw, vec![0xA5, 0x79, 0xF5, 0x1E], "{name}"),
            Endianness::Big => assert_eq!(raw, vec![0xA5, 0x5E, 0x6F, 0xB8], "{name}"),
        }
        // RMW on the only exposed field must touch bits 0..2 only; the bits
        // belonging to padding/x/y (including all other bytes) stay intact.
        let original_container = raw_variable_bytes(&image, &a);
        let rewritten = a
            .value_type
            .apply_bitfield_rmw(&original_container, ScalarValue::Unsigned(0), table.endian)
            .unwrap();
        let field_mask = match table.endian {
            Endianness::Little => 0x07u8,
            Endianness::Big => 0xE0u8,
        };
        assert_eq!(
            rewritten[0] & !field_mask,
            original_container[0] & !field_mask,
            "{name}: RMW corrupted padding or x/y bits"
        );
        assert_eq!(rewritten.len(), 1, "{name}");
        assert_eq!(
            a.value_type
                .decode_from_bytes(&rewritten, table.endian)
                .unwrap(),
            ScalarValue::Unsigned(0)
        );
    }
}

#[test]
fn zero_length_and_overdeep_array_members_do_not_hide_later_ordinary_fields() {
    for name in [
        "emptyarr_gcc_d4.elf",
        "emptyarr_gcc_d5.elf",
        "emptyarr_clang_d4.elf",
        "emptyarr_clang_d5.elf",
    ] {
        let image = std::fs::read(fixture(name)).unwrap();
        let table = parse_fixture(name);
        for (path, expected) in [
            ("g_zf.a", ScalarValue::Unsigned(0x1122_3344)),
            ("g_zf.b", ScalarValue::Unsigned(0x5566_7788)),
            ("g_w33.a", ScalarValue::Unsigned(0x1234_5678)),
            ("g_w33.after", ScalarValue::Unsigned(0x9ABC_DEF0)),
        ] {
            let var = table
                .resolve_path(path)
                .unwrap_or_else(|| panic!("{name}: ordinary field {path} was hidden"));
            assert_eq!(
                decode_variable_from_bytes(&image, &var),
                expected,
                "{name}: wrong value for {path}"
            );
        }
        // The zero-length and >32-dimensional arrays themselves stay skipped,
        // without poisoning the layout of their ordinary siblings.
        assert!(table.resolve_path("g_zf.z").is_none(), "{name}");
        assert!(table.resolve_path("g_w33.w").is_none(), "{name}");
    }
}

#[test]
fn clang_fullwidth_fuzz_decodes_like_native_program_and_supports_rmw() {
    // 40 real packed/unpacked structs, 328 bitfields compiled by Clang 10 in both
    // little- and big-endian object variants. `.expected` was produced by executing
    // the native program compiled from bf_fuzz.c; bf_be.c has the identical
    // initializers and therefore the same expected values.
    let expected_text = std::fs::read_to_string(fixture("bf_clang_d4.expected")).unwrap();
    let expected: Vec<(&str, i64)> = expected_text
        .lines()
        .map(|line| {
            let (path, value) = line.split_once('=').unwrap();
            (path, value.parse::<i64>().unwrap())
        })
        .collect();
    assert_eq!(expected.len(), 328);
    for name in [
        "bf_clang_d4.elf",
        "bf_clang_d5.elf",
        "bf_be_clang_d4.elf",
        "bf_be_clang_d5.elf",
    ] {
        let image = std::fs::read(fixture(name)).unwrap();
        let table = parse_fixture(name);
        let mut decoded_count = 0usize;
        let mut bitfield_count = 0usize;
        for &(path, expected_value) in &expected {
            let Some(var) = table.resolve_path(path) else {
                // g8.f3 and g12.f7 start near the end of a packed struct and cross
                // an 8-byte boundary while being 63/60 bits wide. No 1/2/4/8-byte
                // container wholly inside the parent covers them; they are omitted
                // rather than read/written out of bounds. g20.f8 (uint8_t:8) is
                // attribute-less after f7 and can be shifted by 0..5 bits of hidden
                // unnamed padding while preserving every emitted DIE and the
                // parent size, so it is skipped as unprovable rather than guessed.
                assert!(
                    matches!(path, "g8.f3" | "g12.f7" | "g20.f8"),
                    "{name}: unexpectedly missing {path}"
                );
                continue;
            };
            let decoded = decode_variable_from_bytes(&image, &var);
            assert!(
                decoded_matches_expected(&var, &decoded, expected_value),
                "{name} {path}: decoded {decoded:?} != expected {expected_value} for {:?} at {:#x}",
                var.value_type,
                var.address
            );
            decoded_count += 1;

            if let ScalarSpec::Bitfield {
                container_bytes,
                bit_offset,
                bit_width,
                signed,
            } = var.value_type
            {
                bitfield_count += 1;
                let original = raw_variable_bytes(&image, &var);
                assert_eq!(original.len(), container_bytes as usize, "{name} {path}");
                let target = if signed {
                    if decoded == ScalarValue::Signed(0) {
                        ScalarValue::Signed(-1)
                    } else {
                        ScalarValue::Signed(0)
                    }
                } else if decoded == ScalarValue::Unsigned(0) {
                    ScalarValue::Unsigned(1)
                } else {
                    ScalarValue::Unsigned(0)
                };
                let modified = var
                    .value_type
                    .apply_bitfield_rmw(&original, target, var.endian)
                    .unwrap_or_else(|e| panic!("{name} {path}: RMW failed: {e}"));
                let mask = if bit_width == 64 {
                    u64::MAX
                } else {
                    (1u64 << bit_width) - 1
                };
                let field_mask = mask.checked_shl(u32::from(bit_offset)).unwrap_or(0);
                assert_eq!(
                    field_mask.count_ones(),
                    u32::from(bit_width),
                    "{name} {path}"
                );
                let old_bits = container_value(&original, var.endian);
                let new_bits = container_value(&modified, var.endian);
                assert_eq!(
                    old_bits & !field_mask,
                    new_bits & !field_mask,
                    "{name} {path}: RMW corrupted bits outside the field"
                );
                let target_bits = match target {
                    ScalarValue::Signed(-1) => mask,
                    ScalarValue::Unsigned(1) => 1,
                    ScalarValue::Signed(0) | ScalarValue::Unsigned(0) => 0,
                    other => panic!("unexpected target {other:?}"),
                };
                assert_eq!(
                    (new_bits >> bit_offset) & mask,
                    target_bits,
                    "{name} {path}: RMW wrote wrong field bits"
                );
                assert_eq!(
                    var.value_type
                        .decode_from_bytes(&modified, var.endian)
                        .unwrap(),
                    target,
                    "{name} {path}: decode after RMW"
                );
            }
        }
        assert_eq!(decoded_count, 325, "{name}: expected all provable fields");
        assert_eq!(bitfield_count, 316, "{name}: omitted full-width fields");
    }
}

#[test]
fn big_endian_negative_sentinel_never_guesses_following_attribute_less_members() {
    // Defensive derivative of the real Clang10 big-endian fixture: S0.f1's
    // DW_AT_bit_offset is encoded as DW_FORM_sdata -1 while its following
    // full-width bitfield f2 (omitted attributes) is exactly the pattern we
    // reconstruct for LE. Once f1 is ambiguous, f2 must be skipped, not treated as a
    // plain int8 at byte 0; the next explicit bitfield (f3) recovers synchronization.
    let name = "bf_be_negative_sentinel_d4.elf";
    let image = std::fs::read(fixture(name)).unwrap();
    let table = parse_fixture(name);
    let f0 = table.resolve_path("g0.f0").unwrap();
    assert_eq!(
        decode_variable_from_bytes(&image, &f0),
        ScalarValue::Unsigned(21)
    );
    assert!(
        table.resolve_path("g0.f1").is_none(),
        "{name}: negative BE bit_offset must be skipped"
    );
    assert!(
        table.resolve_path("g0.f2").is_none(),
        "{name}: attribute-less field after ambiguous layout was misread as a plain int8"
    );
    for (path, expected) in [
        ("g0.f3", ScalarValue::Signed(-1)),
        ("g0.f4", ScalarValue::Signed(-1)),
        ("g0.f5", ScalarValue::Signed(-1_234_567)),
        ("g0.f6", ScalarValue::Unsigned(3)),
        ("g0.f7", ScalarValue::Unsigned(162_914)),
    ] {
        let var = table
            .resolve_path(path)
            .unwrap_or_else(|| panic!("{name}: missing {path}"));
        assert_eq!(
            decode_variable_from_bytes(&image, &var),
            expected,
            "{name} {path}"
        );
    }
}

#[test]
fn gcc_enum_values_above_127_keep_their_sign_and_value() {
    let expected: BTreeMap<i64, &str> = [
        (-5, "E_NEG"),
        (0, "E_ZERO"),
        (128, "E_128"),
        (200, "E_200"),
        (255, "E_255"),
        (256, "E_256"),
        (40000, "E_40000"),
    ]
    .into_iter()
    .collect();
    for name in ["enumval_gcc_d4.elf", "enumval_gcc_d5.elf"] {
        let table = parse_fixture(name);
        let var = table.resolve_path("g_e").unwrap();
        let variants = var.enum_variants.expect("enum dictionary missing");
        let actual: BTreeMap<i64, &str> = variants.iter().map(|(v, n)| (*v, n.as_str())).collect();
        assert_eq!(actual, expected, "{name}");
    }
    for name in ["shortenum_gcc_d4.elf", "shortenum_clang_d4.elf"] {
        let table = parse_fixture(name);
        let small = table.resolve_path("g_small").unwrap();
        let variants = small.enum_variants.expect("short enum dictionary missing");
        assert!(
            variants.iter().any(|(v, n)| *v == 200 && n == "S_C"),
            "{name}: {variants:?}"
        );
        let negative = table.resolve_path("g_neg").unwrap();
        assert!(
            negative
                .enum_variants
                .unwrap()
                .iter()
                .any(|(v, n)| *v == -1 && n == "N_A")
        );
    }
}

#[test]
fn canonical_paths_are_address_independent_and_restore_cpp_scopes() {
    let block_static_paths = |name: &str| -> Vec<String> {
        let table = parse_fixture(name);
        let mut keys: Vec<String> = table
            .flat_scalars
            .keys()
            .filter(|k| k.starts_with("main::blk"))
            .cloned()
            .collect();
        keys.sort();
        keys
    };
    for name in ["clangblk_4_d4.elf", "clangblk_100_d4.elf"] {
        assert_eq!(
            block_static_paths(name),
            vec!["main::blk", "main::blk#2"],
            "{name}"
        );
    }
    for name in ["collide_4.elf", "collide_100.elf"] {
        let table = parse_fixture(name);
        assert!(table.resolve_path("A::x").is_some(), "{name}");
        assert!(table.resolve_path("B::x").is_some(), "{name}");
        // The old fallback hashed the address into the path. These symbols must be
        // reachable by their source names instead.
        assert!(
            table
                .flat_scalars
                .keys()
                .all(|k| !k.starts_with("A::x#") && !k.starts_with("B::x#"))
        );
    }
    for name in ["rich_cpp_d4.elf", "rich_cpp_d5.elf"] {
        let table = parse_fixture(name);
        for path in [
            "ns::ns_var",
            "ns::inner::deep",
            "ns::C::count",
            "Cls::s",
            "Cls::sd",
        ] {
            assert!(
                table.resolve_path(path).is_some(),
                "{name} missing semantic path {path}; keys={:?}",
                table.flat_scalars.keys().collect::<Vec<_>>()
            );
        }
    }
}

#[test]
fn concrete_subprogram_local_statics_and_nested_class_scope_are_restored() {
    for name in ["cpp_member_O0_d4.elf", "cpp_member_O0_d5.elf"] {
        let table = parse_fixture(name);
        let c = table
            .resolve_path("S::f::c")
            .unwrap_or_else(|| panic!("{name}: missing S::f::c"));
        let d = table
            .resolve_path("S::g::d")
            .unwrap_or_else(|| panic!("{name}: missing S::g::d"));
        assert_eq!(c.address, 0x404000, "{name}");
        assert_eq!(d.address, 0x404004, "{name}");
        assert_eq!(c.value_type, ScalarSpec::I32, "{name}");
        assert!(
            table.resolve_path("c").is_none(),
            "{name}: bare local leaked"
        );
        assert!(
            table.resolve_path("d").is_none(),
            "{name}: bare local leaked"
        );
    }
    for name in ["rich_cpp_d4.elf", "rich_cpp_d5.elf"] {
        let table = parse_fixture(name);
        let image = std::fs::read(fixture(name)).unwrap();
        let local = table
            .resolve_path("ns::fn::local")
            .unwrap_or_else(|| panic!("{name}: concrete ns::fn local static lost"));
        assert_eq!(
            decode_variable_from_bytes(&image, &local),
            ScalarValue::Unsigned(1)
        );
        assert!(
            table.resolve_path("local").is_none(),
            "{name}: became a root local"
        );
    }
    // GCC emits the Clang-style nested class scope directly; Clang 10 can place the
    // concrete member definition inside `namespace ns` while spelling only `ns` on
    // the concrete DIE. The declaration's more-specific `ns::C` scope must win.
    for name in [
        "cpp_scope_gcc_d4.elf",
        "cpp_scope_gcc_d5.elf",
        "cpp_scope_clang_d4.elf",
        "cpp_scope_clang_d5.elf",
    ] {
        let table = parse_fixture(name);
        for path in [
            "ns::C::count",
            "ns::C::inline_count",
            "S::inl",
            "S::out",
            "Tpl<unsigned int>::tv",
        ] {
            assert!(
                table.resolve_path(path).is_some(),
                "{name}: missing semantic path {path}; keys={:?}",
                table.flat_scalars.keys().collect::<Vec<_>>()
            );
        }
        assert!(
            table.resolve_path("ns::count").is_none(),
            "{name}: class scope was dropped to its enclosing namespace"
        );
    }
}

#[test]
fn link_order_does_not_change_cross_cu_static_identities() {
    let ab_path = fixture("reorder_ab.elf");
    let ba_path = fixture("reorder_ba.elf");
    let ab = parse_fixture("reorder_ab.elf");
    let ba = parse_fixture("reorder_ba.elf");
    let paths = |table: &SymbolTable| -> Vec<String> {
        let mut paths: Vec<String> = table
            .roots
            .iter()
            .map(|r| r.canonical_path.clone())
            .collect();
        paths.sort();
        paths
    };
    assert_eq!(
        paths(&ab),
        paths(&ba),
        "canonical paths depend on link order"
    );
    assert_eq!(paths(&ab).len(), 2);
    let expected = [('a', 111u32), ('b', 222u32)];
    for (name, path, table) in [("ab", ab_path, &ab), ("ba", ba_path, &ba)] {
        for (cu, value) in expected {
            let prefix = format!("reorder_{cu}_");
            let canonical = table
                .roots
                .iter()
                .map(|r| r.canonical_path.clone())
                .find(|p| p.starts_with(&prefix) && p.ends_with("::helper::blk"))
                .unwrap_or_else(|| panic!("{name}: CU {cu} static missing its CU label"));
            assert_ne!(
                canonical, "helper::blk",
                "{name}: bare first-CU path remains"
            );
            let var = table.resolve_path(&canonical).unwrap();
            let bytes = raw_variable_bytes(&std::fs::read(&path).unwrap(), &var);
            assert_eq!(
                u32::from_le_bytes(bytes.try_into().unwrap()),
                value,
                "{name} {canonical}"
            );
        }
    }
    // Swapping object order moves the symbols but not their identities.
    let address_of = |table: &SymbolTable, cu: char| -> u64 {
        table
            .roots
            .iter()
            .find(|r| r.canonical_path.starts_with(&format!("reorder_{cu}_")))
            .unwrap()
            .address
    };
    assert_ne!(address_of(&ab, 'a'), address_of(&ba, 'a'));
    assert_eq!(address_of(&ab, 'a'), address_of(&ba, 'b'));
}

#[test]
fn deep_supported_and_oversized_unsupported_arrays_do_not_reject_the_elf() {
    for name in ["arr9_gcc_d4.elf", "arr9_clang_d4.elf"] {
        let image = std::fs::read(fixture(name)).unwrap();
        let table = parse_fixture(name);
        let ok = table
            .resolve_path("ok")
            .unwrap_or_else(|| panic!("{name}: unrelated global skipped"));
        assert_eq!(
            decode_variable_from_bytes(&image, &ok),
            ScalarValue::Signed(7)
        );
        for (tail, expected) in [("0", 41u64), ("1", 42u64)] {
            let path = format!("cube9[0][0][0][0][0][0][0][0][{tail}]");
            let var = table
                .resolve_path(&path)
                .unwrap_or_else(|| panic!("{name}: missing 9-dimensional element {path}"));
            assert_eq!(
                decode_variable_from_bytes(&image, &var),
                ScalarValue::Unsigned(expected)
            );
        }
    }
    // A 100M-element array stays lazy, while an unsupported 2^32+1-element array is
    // skipped without turning the whole ELF into a parse error. A utility variable
    // alongside such an array remains usable (covered by arr9 above).
    let big = parse_fixture("bigarr.elf");
    assert_eq!(big.roots.len(), 1);
    let root = &big.roots[0];
    let last = big
        .resolve_path("big_buf[99999999]")
        .expect("lazy index of a supported large array");
    assert_eq!(last.address, root.address + 99_999_999);
    assert_eq!(last.value_type, ScalarSpec::U8);
    assert_eq!(big.flat_scalars.len(), 64);
    let huge = parse_fixture("hugearr.elf");
    assert!(
        huge.roots.is_empty(),
        "unsupported oversized array must be skipped"
    );
}

#[test]
fn dynamic_symbol_table_is_included_in_the_shared_budget() {
    let table = parse_fixture("dyn_only.so");
    let var = table
        .resolve_path("g_dyn_only")
        .expect("stripped shared object exposes .dynsym data symbols");
    assert_eq!(var.value_type, ScalarSpec::U32);
    assert!(var.read_only, "untyped symbol fallback must stay read-only");
    assert_eq!(
        decode_variable_from_image(&fixture("dyn_only.so"), &var),
        ScalarValue::Unsigned(12345)
    );
}

#[test]
fn const_value_variables_do_not_alias_another_cus_writable_global() {
    for name in ["twocu_b_d4.elf", "twocu_b_d5.elf"] {
        let table = parse_fixture(name);
        let cfg = table.resolve_path("cfg").expect("global cfg missing");
        assert_eq!(cfg.address, 0x402000, "{name}");
        assert!(!cfg.read_only, "{name}: global was poisoned by const DIEs");
        assert_eq!(cfg.value_type, ScalarSpec::I32, "{name}");
        assert_eq!(table.flat_scalars.len(), 1, "{name}");
        assert!(
            table
                .flat_scalars
                .values()
                .all(|v| !(v.address == 0x402000 && v.read_only)),
            "{name}"
        );
    }
}

#[test]
fn hostile_scalar_array_and_symbol_fixtures_return_quickly() {
    for name in ["bigempty.elf", "dos_1000000.elf"] {
        let start = Instant::now();
        let table = parse_fixture(name);
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "{name} took {:?}; empty array elements must consume the probe budget",
            start.elapsed()
        );
        assert_eq!(table.roots.len(), 1);
        assert!(table.flat_scalars.is_empty());
    }
    let err = parse_elf_file(&fixture("split_d4.elf"))
        .expect_err("split DWARF must not silently produce an empty table");
    let message = err.to_string();
    assert!(message.contains("split DWARF"), "{message}");
    assert!(message.contains("rich2be.dwo"), "{message}");
    let err = parse_elf_file(&fixture("types_gcc_d4.elf"))
        .expect_err("DWARF type units must fail with an explicit diagnostic, not partial symbols");
    let message = err.to_string();
    assert!(
        message.contains("type units are not supported"),
        "{message}"
    );
    assert!(message.contains("-fdebug-types-section"), "{message}");
}

fn recv_until(
    reloader: &ElfHotReloader,
    timeout: Duration,
    mut predicate: impl FnMut(&ElfReloadEvent) -> bool,
) -> Option<ElfReloadEvent> {
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return None;
        }
        match reloader.receiver().recv_timeout(remaining) {
            Ok(event) if predicate(&event) => return Some(event),
            Ok(_) => continue,
            Err(_) => return None,
        }
    }
}

fn reloaded_roots(reloader: &ElfHotReloader, timeout: Duration, expected: usize) -> bool {
    recv_until(reloader, timeout, |event| {
        matches!(event, ElfReloadEvent::Reloaded { table, .. } if table.roots.len() == expected)
    })
    .is_some()
}

#[test]
fn watcher_reports_deleted_firmware_and_recovers_when_it_reappears() {
    let dir = tempfile::tempdir().unwrap();
    let elf = dir.path().join("firmware.elf");
    std::fs::copy(fixture("rich_gcc_d4.elf"), &elf).unwrap();
    let reloader = ElfHotReloader::watch(elf.clone(), Duration::from_millis(60)).unwrap();
    assert!(reloaded_roots(&reloader, Duration::from_secs(2), 31));

    std::fs::remove_file(&elf).unwrap();
    let removed = recv_until(&reloader, Duration::from_secs(3), |event| {
        matches!(event, ElfReloadEvent::Error(_))
    });
    assert!(
        removed.is_some(),
        "deleting the watched ELF must surface an Error event, not silently keep old symbols"
    );

    std::fs::copy(fixture("packed3_gcc.elf"), &elf).unwrap();
    assert!(
        reloaded_roots(&reloader, Duration::from_secs(3), 2),
        "recreated ELF should reload to the new snapshot"
    );
}

#[test]
fn watcher_recovers_after_build_directory_is_deleted_and_recreated() {
    let root = tempfile::tempdir().unwrap();
    let build = root.path().join("build");
    std::fs::create_dir(&build).unwrap();
    let elf = build.join("firmware.elf");
    std::fs::copy(fixture("rich_gcc_d4.elf"), &elf).unwrap();
    let reloader = ElfHotReloader::watch(elf.clone(), Duration::from_millis(60)).unwrap();
    assert!(reloaded_roots(&reloader, Duration::from_secs(2), 31));

    std::fs::remove_dir_all(&build).unwrap();
    std::thread::sleep(Duration::from_millis(80));
    std::fs::create_dir(&build).unwrap();
    std::fs::copy(fixture("packed3_gcc.elf"), &elf).unwrap();
    assert!(
        reloaded_roots(&reloader, Duration::from_secs(6), 2),
        "watcher did not re-register a recreated build directory"
    );
}

#[cfg(unix)]
#[test]
fn watcher_tolerates_dangling_symlink_until_target_directory_appears() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().unwrap();
    let build = root.path().join("build");
    let link = root.path().join("firmware.elf");
    symlink("build/firmware.elf", &link).unwrap();
    let reloader = ElfHotReloader::watch(link, Duration::from_millis(60)).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    std::fs::create_dir(&build).unwrap();
    std::fs::copy(fixture("packed3_gcc.elf"), build.join("firmware.elf")).unwrap();
    assert!(
        reloaded_roots(&reloader, Duration::from_secs(6), 2),
        "dangling symlink target was not picked up after its directory appeared"
    );
}
