use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use gimli::{
    AttributeValue, DebuggingInformationEntry, Dwarf, EndianSlice, Operation, RunTimeEndian,
    SectionId, Unit, UnitOffset,
};
use object::{
    Object, ObjectKind, ObjectSection, ObjectSymbol, SectionFlags, SectionKind, SymbolKind,
};
use swdscope_core::{
    Endianness, LazyArrayDesc, MemoryRegion, MemoryRegionKind, Result, ScalarSpec, SwdScopeError,
    SymbolNode, SymbolNodeKind, SymbolTable, WatchVariable,
};

type Reader<'a> = EndianSlice<'a, RunTimeEndian>;
type EnumVariants = Arc<Vec<(i64, String)>>;

const MAX_TYPE_DEPTH: usize = 32;
const DEFAULT_EAGER_ARRAY_INDEX_LIMIT: usize = 64;

/// Fast integrity check before full ELF parsing (prevents reading half-written linker outputs).
pub fn validate_elf_bytes(bytes: &[u8]) -> Result<()> {
    if bytes.len() < 52 {
        return Err(SwdScopeError::ElfParse(
            "file too small to be a valid ELF binary".into(),
        ));
    }
    if &bytes[0..4] != b"\x7fELF" {
        return Err(SwdScopeError::ElfParse("missing ELF magic header".into()));
    }
    let class = bytes[4];
    let data = bytes[5];
    if class != 1 && class != 2 {
        return Err(SwdScopeError::ElfParse(format!(
            "unsupported ELF class {class}"
        )));
    }
    if data != 1 && data != 2 {
        return Err(SwdScopeError::ElfParse(format!(
            "unsupported ELF endianness {data}"
        )));
    }
    let is_le = data == 1;
    let (shoff, shentsize, shnum) = if class == 1 {
        let shoff = read_u32(bytes, 32, is_le) as u64;
        let shentsize = read_u16(bytes, 46, is_le) as u64;
        let shnum = read_u16(bytes, 48, is_le) as u64;
        (shoff, shentsize, shnum)
    } else {
        if bytes.len() < 64 {
            return Err(SwdScopeError::ElfParse("truncated ELF64 header".into()));
        }
        let shoff = read_u64(bytes, 40, is_le);
        let shentsize = read_u16(bytes, 58, is_le) as u64;
        let shnum = read_u16(bytes, 60, is_le) as u64;
        (shoff, shentsize, shnum)
    };
    if shoff > 0 && shnum > 0 {
        let table_end = shoff
            .checked_add(shentsize.saturating_mul(shnum))
            .ok_or_else(|| SwdScopeError::ElfParse("ELF section table overflow".into()))?;
        if table_end > bytes.len() as u64 {
            return Err(SwdScopeError::ElfParse(format!(
                "ELF appears truncated (section table ends at {table_end}, file len {})",
                bytes.len()
            )));
        }
    }
    // Confirm `object` can parse headers and sections cleanly.
    object::File::parse(bytes).map_err(|e| SwdScopeError::ElfParse(e.to_string()))?;
    Ok(())
}

fn read_u16(bytes: &[u8], off: usize, le: bool) -> u16 {
    let a = [bytes[off], bytes[off + 1]];
    if le {
        u16::from_le_bytes(a)
    } else {
        u16::from_be_bytes(a)
    }
}

fn read_u32(bytes: &[u8], off: usize, le: bool) -> u32 {
    let a = [bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]];
    if le {
        u32::from_le_bytes(a)
    } else {
        u32::from_be_bytes(a)
    }
}

fn read_u64(bytes: &[u8], off: usize, le: bool) -> u64 {
    let a: [u8; 8] = bytes[off..off + 8].try_into().unwrap();
    if le {
        u64::from_le_bytes(a)
    } else {
        u64::from_be_bytes(a)
    }
}

/// Parses an ELF file on disk into a hierarchical `SymbolTable`.
pub fn parse_elf_file(path: &Path) -> Result<SymbolTable> {
    let bytes = std::fs::read(path)?;
    let mut table = parse_elf_bytes(&bytes)?;
    table.elf_path = Some(path.to_path_buf());
    Ok(table)
}

/// Zero-copy parses ELF + DWARF debug info bytes into a `SymbolTable`.
pub fn parse_elf_bytes(bytes: &[u8]) -> Result<SymbolTable> {
    validate_elf_bytes(bytes)?;
    let file = object::File::parse(bytes).map_err(|e| SwdScopeError::ElfParse(e.to_string()))?;
    if file.kind() == ObjectKind::Relocatable {
        return Err(SwdScopeError::ElfParse(
            "relocatable ELF objects (.o) are not supported; link the firmware first".into(),
        ));
    }

    let (rt_endian, endian) = if file.is_little_endian() {
        (RunTimeEndian::Little, Endianness::Little)
    } else {
        (RunTimeEndian::Big, Endianness::Big)
    };

    // Collect memory regions from allocatable ELF sections to distinguish SRAM vs Flash/RO.
    let mut memory_regions = Vec::new();
    let mut ro_ranges: Vec<(u64, u64)> = Vec::new();
    for section in file.sections() {
        let size = section.size();
        let addr = section.address();
        if size == 0 {
            continue;
        }
        let name = section.name().unwrap_or("").to_string();
        let writable = match section.flags() {
            SectionFlags::Elf { sh_flags } => (sh_flags & 0x1) != 0, // SHF_WRITE
            _ => matches!(
                section.kind(),
                SectionKind::Data | SectionKind::UninitializedData
            ),
        };
        let alloc = match section.flags() {
            SectionFlags::Elf { sh_flags } => (sh_flags & 0x2) != 0, // SHF_ALLOC
            _ => matches!(
                section.kind(),
                SectionKind::Text
                    | SectionKind::Data
                    | SectionKind::ReadOnlyData
                    | SectionKind::UninitializedData
            ),
        };
        if !alloc {
            continue;
        }
        let kind = if writable {
            MemoryRegionKind::Sram
        } else {
            ro_ranges.push((addr, addr.saturating_add(size)));
            MemoryRegionKind::Flash
        };
        memory_regions.push(MemoryRegion {
            name,
            start: addr,
            end: addr.saturating_add(size),
            kind,
            writable,
        });
    }

    // Build ELF symbol table map (name -> (address, size)) as fallback / cross-check.
    let mut elf_sym_addrs: HashMap<String, (u64, u64)> = HashMap::new();
    for sym in file.symbols() {
        if (sym.kind() == SymbolKind::Data || sym.kind() == SymbolKind::Unknown)
            && let Ok(name) = sym.name()
            && !name.is_empty()
            && sym.address() != 0
        {
            elf_sym_addrs.insert(name.to_string(), (sym.address(), sym.size()));
        }
    }

    // Load DWARF sections zero-copy. Decompression errors must never silently degrade to
    // the untyped .symtab fallback: that path can mis-type floats as integers and would
    // let live tuning write garbage into the target.
    let load_section = |id: SectionId| -> std::result::Result<Cow<'_, [u8]>, gimli::Error> {
        match file.section_by_name(id.name()) {
            Some(sec) => sec.uncompressed_data().map_err(|_| gimli::Error::Io),
            None => Ok(Cow::Borrowed(&[])),
        }
    };
    let owned_sections = gimli::DwarfSections::load(load_section).map_err(|e| {
        SwdScopeError::ElfParse(format!(
            "DWARF load/decompression error: {e} (try rebuilding without -gz)"
        ))
    })?;
    let dwarf = owned_sections.borrow(|s| EndianSlice::new(s.as_ref(), rt_endian));

    let mut roots: Vec<SymbolNode> = Vec::new();
    let mut seen_key: HashSet<(String, u64)> = HashSet::new();
    let mut name_counts: HashMap<String, usize> = HashMap::new();

    // First pass: parse all compile units.
    let mut units_raw: Vec<(String, SymbolNode)> = Vec::new();
    let mut units = dwarf.units();
    loop {
        let header = units
            .next()
            .map_err(|e| SwdScopeError::ElfParse(format!("corrupt DWARF unit header: {e}")))?;
        let Some(header) = header else {
            break;
        };
        let unit = dwarf
            .unit(header)
            .map_err(|e| SwdScopeError::ElfParse(format!("corrupt DWARF unit: {e}")))?;
        let cu_label = extract_cu_label(&dwarf, &unit);
        let mut ctx = ParseCtx {
            dwarf: &dwarf,
            endian,
            ro_ranges: &ro_ranges,
            elf_sym_addrs: &elf_sym_addrs,
        };
        let cu_vars = ctx.parse_unit_variables(&unit);
        for node in cu_vars {
            let key = (node.canonical_path.clone(), node.address);
            if seen_key.insert(key) {
                *name_counts.entry(node.name.clone()).or_insert(0) += 1;
                units_raw.push((cu_label.clone(), node));
            }
        }
    }

    // Disambiguate colliding file-static names (same name at different addresses across CUs).
    for (cu_label, mut node) in units_raw {
        if name_counts.get(&node.name).copied().unwrap_or(0) > 1 && !cu_label.is_empty() {
            let prefixed = format!("{cu_label}::{}", node.name);
            rename_root_node(&mut node, &prefixed);
        }
        roots.push(node);
    }

    // If ELF had no usable DWARF, expose `.symtab` data symbols as read-only raw values.
    // Sizes alone cannot distinguish float/int/pointers, so these symbols MUST NOT be
    // live-tuned through a type-based write path.
    if roots.is_empty() && !elf_sym_addrs.is_empty() {
        for (name, (addr, size)) in &elf_sym_addrs {
            if name.starts_with('$') || name.starts_with("__") {
                continue;
            }
            let spec = match *size {
                1 => ScalarSpec::U8,
                2 => ScalarSpec::U16,
                4 => ScalarSpec::U32,
                8 => ScalarSpec::U64,
                _ => continue,
            };
            let var = WatchVariable {
                canonical_path: name.clone(),
                address: *addr,
                endian,
                value_type: spec,
                read_only: true,
                enum_variants: None,
                unit: None,
                scale: 1.0,
                offset: 0.0,
            };
            roots.push(SymbolNode {
                name: name.clone(),
                canonical_path: name.clone(),
                type_name: format!("{} (raw, untyped)", spec.type_label()),
                address: *addr,
                kind: SymbolNodeKind::Scalar(var),
            });
        }
    }

    roots.sort_by(|a, b| a.canonical_path.cmp(&b.canonical_path));

    let mut table = SymbolTable {
        elf_path: None,
        endian,
        roots,
        flat_scalars: Default::default(),
        memory_regions,
    };
    table.rebuild_index(DEFAULT_EAGER_ARRAY_INDEX_LIMIT);
    Ok(table)
}

fn is_addr_in_ranges(addr: u64, ranges: &[(u64, u64)]) -> bool {
    ranges
        .iter()
        .any(|(start, end)| addr >= *start && addr < *end)
}

fn extract_cu_label(dwarf: &Dwarf<Reader<'_>>, unit: &Unit<Reader<'_>>) -> String {
    let mut entries = unit.entries();
    if let Ok(Some((_, entry))) = entries.next_dfs()
        && let Ok(Some(attr)) = entry.attr_value(gimli::DW_AT_name)
        && let Ok(s) = dwarf.attr_string(unit, attr)
    {
        let raw = s.to_string_lossy();
        if let Some(fname) = Path::new(raw.as_ref()).file_name() {
            // Sanitize dots so CU-disambiguated prefixes (e.g. `motor_c::rx_buf`)
            // never collide with struct-member `.` separators in `resolve_path`.
            return fname.to_string_lossy().replace('.', "_");
        }
    }
    String::new()
}

fn rename_root_node(node: &mut SymbolNode, new_root: &str) {
    let old_prefix = node.canonical_path.clone();
    node.name = new_root.to_string();
    rename_prefix_recursive(node, &old_prefix, new_root);
}

fn rename_prefix_recursive(node: &mut SymbolNode, old_prefix: &str, new_prefix: &str) {
    if let Some(rest) = node.canonical_path.strip_prefix(old_prefix) {
        node.canonical_path = format!("{new_prefix}{rest}");
    }
    match &mut node.kind {
        SymbolNodeKind::Scalar(v) => {
            if let Some(rest) = v.canonical_path.strip_prefix(old_prefix) {
                v.canonical_path = format!("{new_prefix}{rest}");
            }
        }
        SymbolNodeKind::Struct { children } => {
            for c in children {
                rename_prefix_recursive(c, old_prefix, new_prefix);
            }
        }
        SymbolNodeKind::Array(desc) => {
            if let Some(rest) = desc.canonical_path.strip_prefix(old_prefix) {
                desc.canonical_path = format!("{new_prefix}{rest}");
            }
            rename_prefix_recursive(&mut desc.element_template, old_prefix, new_prefix);
        }
    }
}

struct ParseCtx<'a> {
    dwarf: &'a Dwarf<Reader<'a>>,
    endian: Endianness,
    ro_ranges: &'a [(u64, u64)],
    elf_sym_addrs: &'a HashMap<String, (u64, u64)>,
}

impl<'a> ParseCtx<'a> {
    fn parse_unit_variables(&mut self, unit: &Unit<Reader<'a>>) -> Vec<SymbolNode> {
        let mut results = Vec::new();
        let mut tree = match unit.entries_tree(None) {
            Ok(t) => t,
            Err(_) => return results,
        };
        let Ok(root) = tree.root() else {
            return results;
        };
        self.walk_scope_children(unit, root, &[], false, &mut results);
        results
    }

    fn walk_scope_children(
        &mut self,
        unit: &Unit<Reader<'a>>,
        parent: gimli::EntriesTreeNode<Reader<'a>>,
        namespace_stack: &[String],
        in_subprogram: bool,
        out: &mut Vec<SymbolNode>,
    ) {
        let mut children = parent.children();
        while let Ok(Some(child)) = children.next() {
            let entry = child.entry();
            match entry.tag() {
                gimli::DW_TAG_variable => {
                    if let Some(node) =
                        self.extract_static_variable(unit, entry, namespace_stack, in_subprogram)
                    {
                        out.push(node);
                    }
                }
                gimli::DW_TAG_namespace | gimli::DW_TAG_module => {
                    let mut next_ns = namespace_stack.to_vec();
                    if let Some(ns_name) = self.attr_string(unit, entry, gimli::DW_AT_name) {
                        next_ns.push(ns_name);
                    }
                    self.walk_scope_children(unit, child, &next_ns, in_subprogram, out);
                }
                gimli::DW_TAG_subprogram | gimli::DW_TAG_lexical_block => {
                    // Static variables inside C functions also have `DW_OP_addr`,
                    // while stack/register locals must NEVER fall back to global `.symtab`!
                    let mut next_ns = namespace_stack.to_vec();
                    if entry.tag() == gimli::DW_TAG_subprogram
                        && let Some(fn_name) = self.attr_string(unit, entry, gimli::DW_AT_name)
                    {
                        next_ns.push(fn_name);
                    }
                    self.walk_scope_children(unit, child, &next_ns, true, out);
                }
                _ => {}
            }
        }
    }

    fn extract_static_variable(
        &self,
        unit: &Unit<Reader<'a>>,
        entry: &DebuggingInformationEntry<Reader<'a>>,
        namespace_stack: &[String],
        in_subprogram: bool,
    ) -> Option<SymbolNode> {
        // Resolve DW_AT_specification / DW_AT_abstract_origin if attributes are split.
        let spec_entry = self
            .resolve_unit_attr_ref(unit, entry, gimli::DW_AT_specification)
            .or_else(|| self.resolve_unit_attr_ref(unit, entry, gimli::DW_AT_abstract_origin))
            .and_then(|off| unit.entry(off).ok());

        // Must have a static address via DW_AT_location containing DW_OP_addr.
        let has_location_attr = entry
            .attr_value(gimli::DW_AT_location)
            .ok()
            .flatten()
            .is_some();
        let addr = self.eval_static_location(unit, entry).or_else(|| {
            // Never alias a stack/register local variable inside a function to a global `.symtab` symbol!
            if in_subprogram || has_location_attr {
                return None;
            }
            let is_decl = matches!(
                entry.attr_value(gimli::DW_AT_declaration),
                Ok(Some(AttributeValue::Flag(true)))
            );
            if is_decl {
                return None;
            }
            let link_name = self
                .attr_string(unit, entry, gimli::DW_AT_linkage_name)
                .or_else(|| self.attr_string(unit, entry, gimli::DW_AT_name))?;
            self.elf_sym_addrs.get(&link_name).map(|(a, _)| *a)
        })?;

        let raw_name = self
            .attr_string(unit, entry, gimli::DW_AT_name)
            .or_else(|| {
                spec_entry
                    .as_ref()
                    .and_then(|e| self.attr_string(unit, e, gimli::DW_AT_name))
            })?;

        let type_ref = self
            .resolve_unit_attr_ref(unit, entry, gimli::DW_AT_type)
            .or_else(|| {
                spec_entry
                    .as_ref()
                    .and_then(|e| self.resolve_unit_attr_ref(unit, e, gimli::DW_AT_type))
            })?;

        let full_name = if namespace_stack.is_empty() {
            raw_name
        } else {
            format!("{}::{raw_name}", namespace_stack.join("::"))
        };

        let in_ro_section = is_addr_in_ranges(addr, self.ro_ranges);
        self.build_node_for_type(
            unit,
            type_ref,
            &full_name,
            &full_name,
            addr,
            in_ro_section,
            0,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn build_node_for_type(
        &self,
        unit: &Unit<Reader<'a>>,
        type_off: UnitOffset,
        name: &str,
        canonical_path: &str,
        base_addr: u64,
        mut read_only: bool,
        depth: usize,
    ) -> Option<SymbolNode> {
        if depth > MAX_TYPE_DEPTH {
            return None;
        }
        let mut current_off = type_off;
        let mut typedef_name: Option<String> = None;

        // Peel transparent qualifiers (typedef, const, volatile, atomic, restrict).
        for _ in 0..MAX_TYPE_DEPTH {
            let entry = unit.entry(current_off).ok()?;
            match entry.tag() {
                gimli::DW_TAG_const_type => {
                    read_only = true;
                    if let Some(next) = self.resolve_unit_attr_ref(unit, &entry, gimli::DW_AT_type)
                    {
                        current_off = next;
                        continue;
                    }
                    return None;
                }
                gimli::DW_TAG_volatile_type
                | gimli::DW_TAG_restrict_type
                | gimli::DW_TAG_atomic_type => {
                    if let Some(next) = self.resolve_unit_attr_ref(unit, &entry, gimli::DW_AT_type)
                    {
                        current_off = next;
                        continue;
                    }
                    return None;
                }
                gimli::DW_TAG_typedef => {
                    if typedef_name.is_none() {
                        typedef_name = self.attr_string(unit, &entry, gimli::DW_AT_name);
                    }
                    if let Some(next) = self.resolve_unit_attr_ref(unit, &entry, gimli::DW_AT_type)
                    {
                        current_off = next;
                        continue;
                    }
                    return None;
                }
                _ => break,
            }
        }

        let entry = unit.entry(current_off).ok()?;
        match entry.tag() {
            gimli::DW_TAG_base_type => {
                let spec = self.decode_base_type_spec(&entry)?;
                let type_name = typedef_name
                    .or_else(|| self.attr_string(unit, &entry, gimli::DW_AT_name))
                    .unwrap_or_else(|| spec.type_label());
                Some(SymbolNode {
                    name: name.to_string(),
                    canonical_path: canonical_path.to_string(),
                    type_name,
                    address: base_addr,
                    kind: SymbolNodeKind::Scalar(WatchVariable {
                        canonical_path: canonical_path.to_string(),
                        address: base_addr,
                        endian: self.endian,
                        value_type: spec,
                        read_only,
                        enum_variants: None,
                        unit: None,
                        scale: 1.0,
                        offset: 0.0,
                    }),
                })
            }
            gimli::DW_TAG_pointer_type => {
                let ptr_size = self
                    .attr_u64(&entry, gimli::DW_AT_byte_size)
                    .unwrap_or(unit.header.address_size() as u64);
                let spec = if ptr_size == 8 {
                    ScalarSpec::U64
                } else {
                    ScalarSpec::U32
                };
                let type_name = typedef_name.unwrap_or_else(|| "ptr".to_string());
                Some(SymbolNode {
                    name: name.to_string(),
                    canonical_path: canonical_path.to_string(),
                    type_name,
                    address: base_addr,
                    kind: SymbolNodeKind::Scalar(WatchVariable {
                        canonical_path: canonical_path.to_string(),
                        address: base_addr,
                        endian: self.endian,
                        value_type: spec,
                        read_only,
                        enum_variants: None,
                        unit: None,
                        scale: 1.0,
                        offset: 0.0,
                    }),
                })
            }
            gimli::DW_TAG_enumeration_type => {
                let (spec, variants) = self.decode_enumeration(unit, current_off, &entry)?;
                let type_name = typedef_name
                    .or_else(|| self.attr_string(unit, &entry, gimli::DW_AT_name))
                    .unwrap_or_else(|| format!("enum({})", spec.type_label()));
                Some(SymbolNode {
                    name: name.to_string(),
                    canonical_path: canonical_path.to_string(),
                    type_name,
                    address: base_addr,
                    kind: SymbolNodeKind::Scalar(WatchVariable {
                        canonical_path: canonical_path.to_string(),
                        address: base_addr,
                        endian: self.endian,
                        value_type: spec,
                        read_only,
                        enum_variants: Some(Arc::new(variants)),
                        unit: None,
                        scale: 1.0,
                        offset: 0.0,
                    }),
                })
            }
            gimli::DW_TAG_structure_type | gimli::DW_TAG_class_type | gimli::DW_TAG_union_type => {
                let type_name = typedef_name
                    .or_else(|| self.attr_string(unit, &entry, gimli::DW_AT_name))
                    .unwrap_or_else(|| "struct".to_string());
                let children = self.decode_struct_members(
                    unit,
                    current_off,
                    canonical_path,
                    base_addr,
                    read_only,
                    depth + 1,
                );
                Some(SymbolNode {
                    name: name.to_string(),
                    canonical_path: canonical_path.to_string(),
                    type_name,
                    address: base_addr,
                    kind: SymbolNodeKind::Struct { children },
                })
            }
            gimli::DW_TAG_array_type => self.decode_array_type(
                unit,
                current_off,
                &entry,
                name,
                canonical_path,
                base_addr,
                read_only,
                depth + 1,
            ),
            _ => None,
        }
    }

    fn decode_base_type_spec(
        &self,
        entry: &DebuggingInformationEntry<Reader<'a>>,
    ) -> Option<ScalarSpec> {
        let byte_size = self.attr_u64(entry, gimli::DW_AT_byte_size)?;
        let encoding = match entry.attr_value(gimli::DW_AT_encoding).ok()? {
            Some(AttributeValue::Encoding(enc)) => enc,
            _ => return None,
        };
        let spec = match (encoding, byte_size) {
            (gimli::DW_ATE_boolean, 1) => ScalarSpec::Bool,
            (gimli::DW_ATE_unsigned | gimli::DW_ATE_unsigned_char, 1) => ScalarSpec::U8,
            (gimli::DW_ATE_signed | gimli::DW_ATE_signed_char, 1) => ScalarSpec::I8,
            (gimli::DW_ATE_unsigned, 2) => ScalarSpec::U16,
            (gimli::DW_ATE_signed, 2) => ScalarSpec::I16,
            (gimli::DW_ATE_unsigned, 4) => ScalarSpec::U32,
            (gimli::DW_ATE_signed, 4) => ScalarSpec::I32,
            (gimli::DW_ATE_unsigned, 8) => ScalarSpec::U64,
            (gimli::DW_ATE_signed, 8) => ScalarSpec::I64,
            (gimli::DW_ATE_float, 4) => ScalarSpec::F32,
            (gimli::DW_ATE_float, 8) => ScalarSpec::F64,
            _ => return None,
        };
        Some(spec)
    }

    fn decode_enumeration(
        &self,
        unit: &Unit<Reader<'a>>,
        enum_off: UnitOffset,
        entry: &DebuggingInformationEntry<Reader<'a>>,
    ) -> Option<(ScalarSpec, Vec<(i64, String)>)> {
        let mut variants = Vec::new();
        if let Ok(mut tree) = unit.entries_tree(Some(enum_off))
            && let Ok(root) = tree.root()
        {
            let mut children = root.children();
            while let Ok(Some(child)) = children.next() {
                let e = child.entry();
                if e.tag() == gimli::DW_TAG_enumerator
                    && let Some(vname) = self.attr_string(unit, e, gimli::DW_AT_name)
                    && let Some(val) = self.attr_i64(e, gimli::DW_AT_const_value)
                {
                    variants.push((val, vname));
                }
            }
        }
        variants.sort_by_key(|(v, _)| *v);

        let spec =
            if let Some(under_ref) = self.resolve_unit_attr_ref(unit, entry, gimli::DW_AT_type) {
                self.resolve_scalar_spec(unit, under_ref, 0)
            } else {
                None
            }
            .unwrap_or_else(|| {
                let sz = self.attr_u64(entry, gimli::DW_AT_byte_size).unwrap_or(4);
                let has_neg = variants.iter().any(|(v, _)| *v < 0);
                match (sz, has_neg) {
                    (1, false) => ScalarSpec::U8,
                    (1, true) => ScalarSpec::I8,
                    (2, false) => ScalarSpec::U16,
                    (2, true) => ScalarSpec::I16,
                    (8, false) => ScalarSpec::U64,
                    (8, true) => ScalarSpec::I64,
                    (_, true) => ScalarSpec::I32,
                    _ => ScalarSpec::U32,
                }
            });
        Some((spec, variants))
    }

    fn resolve_scalar_spec(
        &self,
        unit: &Unit<Reader<'a>>,
        type_off: UnitOffset,
        depth: usize,
    ) -> Option<ScalarSpec> {
        if depth > MAX_TYPE_DEPTH {
            return None;
        }
        let entry = unit.entry(type_off).ok()?;
        match entry.tag() {
            gimli::DW_TAG_base_type => self.decode_base_type_spec(&entry),
            gimli::DW_TAG_typedef
            | gimli::DW_TAG_const_type
            | gimli::DW_TAG_volatile_type
            | gimli::DW_TAG_atomic_type
            | gimli::DW_TAG_restrict_type => {
                let next = self.resolve_unit_attr_ref(unit, &entry, gimli::DW_AT_type)?;
                self.resolve_scalar_spec(unit, next, depth + 1)
            }
            _ => None,
        }
    }

    fn decode_struct_members(
        &self,
        unit: &Unit<Reader<'a>>,
        struct_off: UnitOffset,
        parent_path: &str,
        struct_addr: u64,
        parent_read_only: bool,
        depth: usize,
    ) -> Vec<SymbolNode> {
        let mut members = Vec::new();
        let Ok(mut tree) = unit.entries_tree(Some(struct_off)) else {
            return members;
        };
        let Ok(root) = tree.root() else {
            return members;
        };
        let mut anon_counter = 0usize;
        let mut children = root.children();
        while let Ok(Some(child)) = children.next() {
            let e = child.entry();
            if e.tag() != gimli::DW_TAG_member && e.tag() != gimli::DW_TAG_inheritance {
                continue;
            }
            // Skip C++ static class member declarations (they live in static storage, not at struct offset 0).
            if matches!(
                e.attr_value(gimli::DW_AT_declaration),
                Ok(Some(AttributeValue::Flag(true)))
            ) {
                continue;
            }
            let Some(member_type) = self.resolve_unit_attr_ref(unit, e, gimli::DW_AT_type) else {
                continue;
            };
            let member_name = self
                .attr_string(unit, e, gimli::DW_AT_name)
                .unwrap_or_else(|| {
                    let n = format!("_anon{anon_counter}");
                    anon_counter += 1;
                    n
                });
            let member_path = format!("{parent_path}.{member_name}");

            // Check if this member is a bitfield!
            if let Some(bit_size) = self.attr_u64(e, gimli::DW_AT_bit_size) {
                if let Some(node) = self.decode_bitfield_member(
                    unit,
                    e,
                    member_type,
                    &member_name,
                    &member_path,
                    struct_addr,
                    bit_size as u8,
                    parent_read_only,
                ) {
                    members.push(node);
                }
                continue;
            }

            let byte_off = match self.decode_member_byte_offset(unit, e) {
                MemberOffset::Found(v) => v,
                MemberOffset::Missing => 0,
                // Virtual inheritance and other runtime-computed member locations must
                // never be guessed as offset 0 (that could overwrite a vptr/another field).
                MemberOffset::Unsupported => continue,
            };
            let member_addr = struct_addr.saturating_add(byte_off);
            if let Some(node) = self.build_node_for_type(
                unit,
                member_type,
                &member_name,
                &member_path,
                member_addr,
                parent_read_only,
                depth,
            ) {
                members.push(node);
            }
        }
        members
    }

    #[allow(clippy::too_many_arguments)]
    fn decode_bitfield_member(
        &self,
        unit: &Unit<Reader<'a>>,
        entry: &DebuggingInformationEntry<Reader<'a>>,
        member_type: UnitOffset,
        member_name: &str,
        member_path: &str,
        struct_addr: u64,
        bit_width: u8,
        parent_read_only: bool,
    ) -> Option<SymbolNode> {
        if bit_width == 0 || bit_width > 64 {
            return None;
        }
        let (base_spec, enum_variants) = self.resolve_scalar_or_enum_spec(unit, member_type, 0);
        let signed = matches!(
            base_spec,
            Some(ScalarSpec::I8 | ScalarSpec::I16 | ScalarSpec::I32 | ScalarSpec::I64)
        );
        let is_const = self.type_is_const(unit, member_type, 0);
        let read_only = parent_read_only || is_const;

        let raw_container_bytes = self
            .attr_u64(entry, gimli::DW_AT_byte_size)
            .or_else(|| base_spec.map(|s| s.byte_size() as u64))
            .unwrap_or(4);
        let mut container_bytes: u8 = match raw_container_bytes {
            0..=1 => 1,
            2 => 2,
            3..=4 => 4,
            _ => 8,
        };
        let mut container_bits = (container_bytes as u64) * 8;

        // DWARF 5: DW_AT_data_bit_offset (total bit offset from start of struct)
        let (container_addr, lsb_bit_offset) = if let Some(data_bit_off) =
            self.attr_u64(entry, gimli::DW_AT_data_bit_offset)
        {
            let unit_index = data_bit_off / container_bits;
            let bit_in_unit = data_bit_off % container_bits;
            if bit_in_unit + (bit_width as u64) <= container_bits {
                let addr = struct_addr.saturating_add(unit_index * (container_bytes as u64));
                let lsb_off = match self.endian {
                    Endianness::Little => bit_in_unit as u8,
                    Endianness::Big => (container_bits as u8)
                        .saturating_sub(bit_in_unit as u8)
                        .saturating_sub(bit_width),
                };
                (addr, lsb_off)
            } else {
                // Packed bitfield straddling aligned container boundary: anchor at starting byte!
                let byte_off = data_bit_off / 8;
                let bit_in_byte = (data_bit_off % 8) as u8;
                let needed_bits = bit_in_byte as u16 + bit_width as u16;
                container_bytes = match needed_bits {
                    0..=8 => 1,
                    9..=16 => 2,
                    17..=32 => 4,
                    33..=64 => 8,
                    _ => return None,
                };
                container_bits = (container_bytes as u64) * 8;
                let addr = struct_addr.saturating_add(byte_off);
                let lsb_off = match self.endian {
                    Endianness::Little => bit_in_byte,
                    Endianness::Big => (container_bits as u8)
                        .saturating_sub(bit_in_byte)
                        .saturating_sub(bit_width),
                };
                (addr, lsb_off)
            }
        } else {
            // DWARF 4: DW_AT_data_member_location + DW_AT_bit_offset (from MSB of container)
            let member_byte_off = match self.decode_member_byte_offset(unit, entry) {
                MemberOffset::Found(v) => v,
                MemberOffset::Missing => 0,
                MemberOffset::Unsupported => return None,
            };
            let bit_off_from_msb = self.attr_u64(entry, gimli::DW_AT_bit_offset).unwrap_or(0) as u8;
            let lsb_off = (container_bits as u8)
                .saturating_sub(bit_off_from_msb)
                .saturating_sub(bit_width);
            (struct_addr.saturating_add(member_byte_off), lsb_off)
        };

        if (lsb_bit_offset as u16) + (bit_width as u16) > (container_bytes as u16) * 8 {
            return None;
        }

        let spec = ScalarSpec::Bitfield {
            container_bytes,
            bit_offset: lsb_bit_offset,
            bit_width,
            signed,
        };
        Some(SymbolNode {
            name: member_name.to_string(),
            canonical_path: member_path.to_string(),
            type_name: spec.type_label(),
            address: container_addr,
            kind: SymbolNodeKind::Scalar(WatchVariable {
                canonical_path: member_path.to_string(),
                address: container_addr,
                endian: self.endian,
                value_type: spec,
                read_only,
                enum_variants,
                unit: None,
                scale: 1.0,
                offset: 0.0,
            }),
        })
    }

    fn resolve_scalar_or_enum_spec(
        &self,
        unit: &Unit<Reader<'a>>,
        type_off: UnitOffset,
        depth: usize,
    ) -> (Option<ScalarSpec>, Option<EnumVariants>) {
        if depth > MAX_TYPE_DEPTH {
            return (None, None);
        }
        let Ok(entry) = unit.entry(type_off) else {
            return (None, None);
        };
        match entry.tag() {
            gimli::DW_TAG_base_type => (self.decode_base_type_spec(&entry), None),
            gimli::DW_TAG_enumeration_type => {
                if let Some((spec, variants)) = self.decode_enumeration(unit, type_off, &entry) {
                    (Some(spec), Some(Arc::new(variants)))
                } else {
                    (None, None)
                }
            }
            gimli::DW_TAG_typedef
            | gimli::DW_TAG_const_type
            | gimli::DW_TAG_volatile_type
            | gimli::DW_TAG_atomic_type
            | gimli::DW_TAG_restrict_type => self
                .resolve_unit_attr_ref(unit, &entry, gimli::DW_AT_type)
                .map(|next| self.resolve_scalar_or_enum_spec(unit, next, depth + 1))
                .unwrap_or((None, None)),
            _ => (None, None),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn decode_array_type(
        &self,
        unit: &Unit<Reader<'a>>,
        array_off: UnitOffset,
        entry: &DebuggingInformationEntry<Reader<'a>>,
        name: &str,
        canonical_path: &str,
        base_addr: u64,
        read_only: bool,
        depth: usize,
    ) -> Option<SymbolNode> {
        let elem_type_off = self.resolve_unit_attr_ref(unit, entry, gimli::DW_AT_type)?;

        // Collect all subrange dimensions (handles 1D and multi-D arrays like `a[2][4]`).
        let mut dims: Vec<usize> = Vec::new();
        if let Ok(mut tree) = unit.entries_tree(Some(array_off))
            && let Ok(root) = tree.root()
        {
            let mut children = root.children();
            while let Ok(Some(child)) = children.next() {
                let e = child.entry();
                if e.tag() == gimli::DW_TAG_subrange_type {
                    if let Some(count) = self.attr_u64(e, gimli::DW_AT_count) {
                        dims.push(count as usize);
                    } else if let Some(upper) = self.attr_u64(e, gimli::DW_AT_upper_bound) {
                        let lower = self.attr_u64(e, gimli::DW_AT_lower_bound).unwrap_or(0);
                        dims.push((upper.saturating_sub(lower).saturating_add(1)) as usize);
                    }
                }
            }
        }
        if dims.is_empty() {
            return None;
        }

        let leaf_stride = self
            .attr_u64(entry, gimli::DW_AT_byte_stride)
            .or_else(|| self.compute_type_byte_size(unit, elem_type_off, 0))?;

        // Build innermost element template and wrap from innermost dimension outward.
        let inner_path = {
            let mut p = canonical_path.to_string();
            for _ in 0..dims.len() {
                p.push_str("[0]");
            }
            p
        };
        let mut elem_node = self.build_node_for_type(
            unit,
            elem_type_off,
            "[0]",
            &inner_path,
            base_addr,
            read_only,
            depth,
        )?;
        let mut stride = leaf_stride;

        for (dim_idx, &dim_len) in dims.iter().enumerate().rev() {
            let is_outermost = dim_idx == 0;
            let node_name = if is_outermost {
                name.to_string()
            } else {
                "[0]".to_string()
            };
            let node_path = if is_outermost {
                canonical_path.to_string()
            } else {
                let mut p = canonical_path.to_string();
                for _ in 0..dim_idx {
                    p.push_str("[0]");
                }
                p
            };
            let type_name = format!("{}[{}]", elem_node.type_name, dim_len);
            elem_node = SymbolNode {
                name: node_name,
                canonical_path: node_path.clone(),
                type_name: type_name.clone(),
                address: base_addr,
                kind: SymbolNodeKind::Array(LazyArrayDesc {
                    canonical_path: node_path,
                    element_type_name: elem_node.type_name.clone(),
                    base_address: base_addr,
                    element_stride: stride,
                    len: dim_len,
                    element_template: Box::new(elem_node),
                }),
            };
            stride = stride.saturating_mul(dim_len as u64);
        }

        Some(elem_node)
    }

    fn compute_type_byte_size(
        &self,
        unit: &Unit<Reader<'a>>,
        type_off: UnitOffset,
        depth: usize,
    ) -> Option<u64> {
        if depth > MAX_TYPE_DEPTH {
            return None;
        }
        let entry = unit.entry(type_off).ok()?;
        if let Some(sz) = self.attr_u64(&entry, gimli::DW_AT_byte_size) {
            return Some(sz);
        }
        match entry.tag() {
            gimli::DW_TAG_typedef
            | gimli::DW_TAG_const_type
            | gimli::DW_TAG_volatile_type
            | gimli::DW_TAG_atomic_type
            | gimli::DW_TAG_restrict_type => {
                let next = self.resolve_unit_attr_ref(unit, &entry, gimli::DW_AT_type)?;
                self.compute_type_byte_size(unit, next, depth + 1)
            }
            gimli::DW_TAG_pointer_type => Some(unit.header.address_size() as u64),
            gimli::DW_TAG_array_type => {
                let elem_off = self.resolve_unit_attr_ref(unit, &entry, gimli::DW_AT_type)?;
                let elem_sz = self.compute_type_byte_size(unit, elem_off, depth + 1)?;
                let mut total_elems = 1u64;
                if let Ok(mut tree) = unit.entries_tree(Some(type_off))
                    && let Ok(root) = tree.root()
                {
                    let mut children = root.children();
                    while let Ok(Some(child)) = children.next() {
                        let e = child.entry();
                        if e.tag() == gimli::DW_TAG_subrange_type {
                            if let Some(count) = self.attr_u64(e, gimli::DW_AT_count) {
                                total_elems = total_elems.saturating_mul(count);
                            } else if let Some(upper) = self.attr_u64(e, gimli::DW_AT_upper_bound) {
                                let lower = self.attr_u64(e, gimli::DW_AT_lower_bound).unwrap_or(0);
                                total_elems = total_elems
                                    .saturating_mul(upper.saturating_sub(lower).saturating_add(1));
                            }
                        }
                    }
                }
                Some(elem_sz.saturating_mul(total_elems))
            }
            _ => None,
        }
    }

    fn type_is_const(&self, unit: &Unit<Reader<'a>>, type_off: UnitOffset, depth: usize) -> bool {
        if depth > MAX_TYPE_DEPTH {
            return false;
        }
        let Ok(entry) = unit.entry(type_off) else {
            return false;
        };
        match entry.tag() {
            gimli::DW_TAG_const_type => true,
            gimli::DW_TAG_typedef
            | gimli::DW_TAG_volatile_type
            | gimli::DW_TAG_atomic_type
            | gimli::DW_TAG_restrict_type => self
                .resolve_unit_attr_ref(unit, &entry, gimli::DW_AT_type)
                .is_some_and(|next| self.type_is_const(unit, next, depth + 1)),
            _ => false,
        }
    }

    fn eval_static_location(
        &self,
        unit: &Unit<Reader<'a>>,
        entry: &DebuggingInformationEntry<Reader<'a>>,
    ) -> Option<u64> {
        let attr = entry.attr_value(gimli::DW_AT_location).ok()??;
        let expr = attr.exprloc_value()?;
        let mut ops = expr.operations(unit.encoding());
        let mut addr: Option<u64> = None;
        while let Ok(Some(op)) = ops.next() {
            match op {
                Operation::Address { address } => addr = Some(address),
                Operation::PlusConstant { value } => {
                    addr = addr.map(|a| a.saturating_add(value));
                }
                Operation::AddressIndex { index } => {
                    if let Ok(a) = self.dwarf.address(unit, index) {
                        addr = Some(a);
                    }
                }
                // Any non-static DWARF operation (frame/register/deref/etc.) means NOT a fixed RAM address.
                _ => return None,
            }
        }
        addr
    }

    fn decode_member_byte_offset(
        &self,
        unit: &Unit<Reader<'a>>,
        entry: &DebuggingInformationEntry<Reader<'a>>,
    ) -> MemberOffset {
        let Ok(Some(attr)) = entry.attr_value(gimli::DW_AT_data_member_location) else {
            return MemberOffset::Missing;
        };
        if let Some(u) = attr.udata_value() {
            return MemberOffset::Found(u);
        }
        if let Some(expr) = attr.exprloc_value() {
            let mut ops = expr.operations(unit.encoding());
            let mut offset = 0u64;
            let mut saw_constant = false;
            while let Ok(Some(op)) = ops.next() {
                if let Operation::PlusConstant { value } = op {
                    let Some(next) = offset.checked_add(value) else {
                        return MemberOffset::Unsupported;
                    };
                    offset = next;
                    saw_constant = true;
                } else {
                    // Any dereference/register/dup operation means the location is only
                    // known at runtime (e.g. virtual base) and cannot be used for tuning.
                    return MemberOffset::Unsupported;
                }
            }
            if saw_constant {
                return MemberOffset::Found(offset);
            }
        }
        MemberOffset::Unsupported
    }

    fn resolve_unit_attr_ref(
        &self,
        unit: &Unit<Reader<'a>>,
        entry: &DebuggingInformationEntry<Reader<'a>>,
        attr_name: gimli::DwAt,
    ) -> Option<UnitOffset> {
        match entry.attr_value(attr_name).ok()?? {
            AttributeValue::UnitRef(off) => Some(off),
            AttributeValue::DebugInfoRef(di_off) => di_off.to_unit_offset(&unit.header),
            _ => None,
        }
    }

    fn attr_string(
        &self,
        unit: &Unit<Reader<'a>>,
        entry: &DebuggingInformationEntry<Reader<'a>>,
        attr_name: gimli::DwAt,
    ) -> Option<String> {
        let attr = entry.attr_value(attr_name).ok()??;
        let s = self.dwarf.attr_string(unit, attr).ok()?;
        Some(s.to_string_lossy().into_owned())
    }

    fn attr_u64(
        &self,
        entry: &DebuggingInformationEntry<Reader<'a>>,
        attr_name: gimli::DwAt,
    ) -> Option<u64> {
        let attr = entry.attr_value(attr_name).ok()??;
        attr.udata_value()
            .or_else(|| attr.sdata_value().and_then(|s| u64::try_from(s).ok()))
    }

    fn attr_i64(
        &self,
        entry: &DebuggingInformationEntry<Reader<'a>>,
        attr_name: gimli::DwAt,
    ) -> Option<i64> {
        let attr = entry.attr_value(attr_name).ok()??;
        attr.sdata_value()
            .or_else(|| attr.udata_value().map(|u| u as i64))
    }
}

#[derive(Debug, Clone, Copy)]
enum MemberOffset {
    Found(u64),
    Missing,
    Unsupported,
}
