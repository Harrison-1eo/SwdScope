# ELF/DWARF regression fixtures

These small linked ELF images are test inputs for `elf_regressions.rs`. They are
compiled from the minimal C/C++ sources in this directory solely to exercise real
GCC/Clang DWARF layouts; none of them is run or shipped in the SwdScope binary.
The source files are covered by the repository's MIT OR Apache-2.0 license.

They were generated in Ubuntu under WSL with GCC 9.4.0 and Clang 10.0.0:

| Fixtures | What they cover |
|---|---|
| `packed3_{gcc,clang}.elf`, `packed2_*.elf` | Packed narrow bitfields in parents smaller than the declared natural container; 33-bit fields that cannot be read safely inside a tiny parent are skipped without rejecting the ELF. |
| `packed_layout_{le,be}_d4.elf` | Initialized packed struct compiled little-endian (GCC `-gdwarf-4 -O0 -fno-pie -no-pie`) and big-endian (`aarch64-linux-gnu-gcc -mbig-endian -ffreestanding -nostdlib -gdwarf-4 -O0`); tests decode the actual bytes at the reported addresses and bit offsets. |
| `packed_be_d4.elf` | Big-endian packed `uint64_t:40` field whose selected 8-byte read window is shifted backward inside the parent object. |
| `rich_gcc_d4.elf`, `rich_clang_d5.elf`, `rich2_*` | Real DWARF4/DWARF5 output with negative GCC/Clang `DW_AT_bit_offset` sentinels, cross-container fields, arrays, enums and multi-architecture layouts (x86-64, i386, aarch64 LE/BE). |
| `enumval_gcc_d4.elf`, `enumval_gcc_d5.elf`, `shortenum_*.elf` | GCC `DW_FORM_data1/2` enumerators above 127 and negative enumerators. |
| `clangblk_4_d4.elf`, `clangblk_100_d4.elf` | Same two Clang block statics before/after address-shifting relink; canonical paths must remain `main::blk` / `main::blk#2`. |
| `collide_4.elf`, `collide_100.elf`, `rich_cpp_d4.elf`, `rich_cpp_d5.elf` | Same-named namespace/class static members and `DW_AT_specification` scope restoration (`A::x`, `B::x`, `ns::C::count`, `Cls::s`). |
| `twocu_b_d4.elf`, `twocu_b_d5.elf` | Optimized-out `static const` in one CU plus a real writable global with the same name in another CU. |
| `bigempty.elf`, `dos_1000000.elf` | Huge arrays whose element template has no scalar leaf; must finish in milliseconds under the probe budget. |
| `split_d4.elf` | `-gsplit-dwarf` skeleton CU; must return an explicit unsupported-split-DWARF error instead of zero symbols. |
| `types_gcc_d4.elf` | GCC `-fdebug-types-section` (`DW_FORM_ref_sig8` into `.debug_types`); must return an explicit unsupported-type-units diagnostic rather than partial symbols. |
| `clang_fullwidth.c`, `clang_fullwidth_d{4,5}.elf` | Clang 10 packed `uint8_t a:5; uint8_t b:1; int8_t c:8;`: the full-storage-width field `c` omits `DW_AT_bit_size`/`DW_AT_bit_offset` yet physically occupies bits 6..13 of the 2-byte object. Because omitted unnamed padding can shift `c` within the same DIEs and parent size, `c` is conservatively skipped; explicit `a`/`b` still decode from the real bytes and their RMW preserves all neighboring bits. |
| `bf_fuzz.c`, `bf_be.c`, `gen_bf.py`, `bf_clang_d{4,5}.elf`, `bf_be_clang_d{4,5}.elf`, `bf_clang_d{4,5}.expected` | 40 real Clang 10 bitfield structs (328 fields), little- and big-endian, DWARF4/5. Expected values are the native program's output; `bf_be.c` has identical initializers. Every supported field is checked for decoded value and read-modify-write bit preservation. Three fields are intentionally skipped: two 60/63-bit fields crossing an 8-byte boundary in a tiny packed parent (`g8.f3`, `g12.f7`), and `g20.f8` (`uint8_t:8`) whose attribute-less start could be shifted by hidden unnamed padding while keeping every emitted DIE and the parent size. |
| `clang_anonpad.c`, `clang_anonpad_{d4,d5}.elf`, `clang_anonpad_be_{d4,d5}.elf` | Clang 10 LE/BE DWARF4/5 anonymous-padding audit: the high-risk `uint8_t a:3; uint8_t :2; uint16_t x:16; int8_t y:8;` packed struct (unnamed padding DIE completely omitted, x/y attribute-less), tail recovery, hidden-padding-only structs, union alternatives, nested packed aggregates, multi-byte hidden padding and a full-width 64-bit field crossing 8 bytes. Tests verify unprovable fields are absent, safe recovered fields decode native-initializer values, physical bytes match the native object, and RMW preserves neighboring bits. |
| `emptyarr_member.c`, `emptyarr_{gcc,clang}_d{4,5}.elf` | GNU zero-length array and 33-dimensional array used as middle struct members; the unsupported arrays stay skipped but ordinary `g_zf.a`/`g_zf.b` and `g_w33.a`/`g_w33.after` keep their correct layout and values. |
| `clang_plain_padding.c`, `clang_plain_padding_{le,be}_d{4,5}.elf` | Real Clang 10 DWARF4/5 LE/BE output for packed `P { uint8_t a; uint8_t :2; uint8_t x:8; uint32_t z aligned(4); }` and variant `P2` with `packed` on `x:8`. Clang emits `a@0,x@1,z@4,size 8` with no bit attributes although `x` physically starts at bit 10/12. The strict layout proof must skip `a`/`x` (never expose a shifted `Plain` byte) and keep only the forced aligned `z`; tests verify native bytes, ordinary-write safety and whole-file bitfield RMW bit preservation. |
| `clang_unsupported_integral.c`, `clang_unsupported_integral.cpp`, `clang_unsupported_integral_{le,be}_d{4,5}.elf`, `clang_unsupported_integral_cpp_{le,be}_d{4,5}.elf` | Hidden-padding triggers with attribute-less full-width `unsigned __int128 x:128`, `char16_t`/`char32_t` (DWARF `DW_ATE_UTF`), `bool:8` and enum storage. Unsupported integer storage is a movable layout candidate (never a fixed byte anchor and never emitted); neighbouring `y` stays safely skipped while explicit 3-bit `a` and the provably byte-aligned `XEnum32.x` decode native values. |
| `clang_explicit128.c`, `clang_explicit128_{le,be}_d{4,5}.elf` | Explicit 127-bit `unsigned __int128` bitfield; the parser must keep fail-closed error or skip the member, never expose it or misread neighbouring `y`. |
| `plain_padding_gcc_le_d{4,5}.elf`, `unsupported_integral_cpp_gcc_le_d{4,5}.elf`, `unsupported_integral_gcc_le_d{4,5}.elf`, `explicit128_gcc_le_d{4,5}.elf` | The same new counterexample sources compiled with real WSL GCC 9.4 / G++ 9.4 (DWARF4/5 LE): GCC emits explicit bit offsets/bit sizes, so exact bitfields decode native values (`x=34/68`, `y=90`, bool/enum/UTF bitfield values) and whole-file RMW/byte-exclusivity checks apply; explicit 128/127-bit `__int128` rejects fail-closed without any wrong value. |
| `bf_be_negative_sentinel_d4.elf` | Defensive derivative of `bf_be_clang_d4.elf`: `S0.f1`'s offset is encoded as `DW_FORM_sdata -1` (signed LEB128 `0x7f`), and the following attribute-less full-width field `f2` must be skipped rather than misread as a plain `int8_t`; decoding resumes at the next explicit bitfield. |
| `cpp_scope.cpp`, `cpp_scope_{gcc,clang}_d{4,5}.elf` | Concrete out-of-line static members with `DW_AT_specification`: GCC's `ns::C::count` and Clang's namespace-local definition must both restore `ns::C::count`; inline/static/template members preserve class/template scopes. |
| `reorder_a.c`, `reorder_b.c`, `reorder_main.c`, `reorder_{ab,ba}.elf` | Same-named file-local `helper::blk` statics in two CUs linked in opposite object orders; identities must be the same CU-qualified set with the correct values independent of which object came first. |
| `arr9.c`, `arr9_{gcc,clang}_d4.elf`, `bigarr.c`, `bigarr.elf`, `hugearr.c`, `hugearr.elf` | Nine-dimensional arrays are supported; a 100M-element array remains lazy and indexable at high indices; a 2^32+1-element array is skipped as unsupported without rejecting the whole ELF. |
| `dyn_only.c`, `dyn_only.so` | Stripped shared object with the data symbol only in `.dynsym`; included in the same symbol budgets as `.symtab` and exposed as read-only untyped fallback. |

`rich2be.c` / `rich2be.dwo` are the split-DWARF source pair; only the skeleton
linked ELF is needed for the negative test. The remaining sources document the
layout variants used to produce the snapshots and can be regenerated with
`-g -gdwarf-{4,5}` plus the architecture flags above.
