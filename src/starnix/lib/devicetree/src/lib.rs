// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

pub mod parser;
pub mod types;

use mapped_vmo::{ImmutableMapping, ImmutableMappingError};
use std::borrow::Cow;
use std::collections::HashSet;
use std::ops::{ControlFlow, Range};
use std::str::Utf8Error;
use zerocopy::{BigEndian, FromBytes, Immutable, KnownLayout, U32};

/// Magic value expected in `Header::magic`.
const FDT_MAGIC: u32 = 0xd00dfeed;

/// Supported FDT format version (`version >= 17 && last_comp_version <= 17`).
const SUPPORTED_FDT_VERSION: u32 = 17;

/// Marks the beginning of a node's representation, followed by its NUL-terminated unit name.
const FDT_BEGIN_NODE: u32 = 0x00000001;

/// Marks the end of a node's representation.
const FDT_END_NODE: u32 = 0x00000002;

/// Marks the beginning of a property in the devicetree.
const FDT_PROP: u32 = 0x00000003;

/// Token ignored by the parser.
const FDT_NOP: u32 = 0x00000004;

/// Marks the end of the structure block.
const FDT_END: u32 = 0x00000009;

/// Byte alignment of FDT structure-block tokens.
const FDT_TOKEN_ALIGN: usize = 4;

/// Minimum valid `size_dt_struct`: `FDT_BEGIN_NODE` (4) + empty name/pad (4) + `FDT_END_NODE` (4)
/// + `FDT_END` (4).
const MIN_DT_STRUCT_SIZE: usize = 16;

/// Maximum allowed nesting depth for devicetree nodes.
const MAX_NODE_DEPTH: usize = 64;

/// Flattened devicetree blob (FDT) header.
///
/// See https://devicetree-specification.readthedocs.io/en/v0.3/flattened-format.html#header
#[derive(FromBytes, KnownLayout, Immutable)]
#[repr(C)]
struct Header {
    magic: U32<BigEndian>,
    totalsize: U32<BigEndian>,
    off_dt_struct: U32<BigEndian>,
    off_dt_strings: U32<BigEndian>,
    off_mem_rsvmap: U32<BigEndian>,
    version: U32<BigEndian>,
    last_comp_version: U32<BigEndian>,
    boot_cpuid_phys: U32<BigEndian>,
    size_dt_strings: U32<BigEndian>,
    size_dt_struct: U32<BigEndian>,
}

/// Errors returned when mapping or validating a flattened devicetree blob.
#[derive(Debug)]
pub enum ParseError {
    InvalidMagicNumber,
    UnsupportedVersion,
    Utf8(Utf8Error),
    Mapping(ImmutableMappingError),
    Malformed(String),
}

/// Validated 4-byte-aligned `[start, end)` byte range of a node within the FDT structure block.
///
/// `start` points at the node's `FDT_BEGIN_NODE` token and `end` points immediately past its
/// matching `FDT_END_NODE` token, both relative to `dt_struct`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FdtNodeRange {
    start: u32,
    end: u32,
}

/// Handle to a directory node within a [`RawDevicetree`], backed by the FDT structure block,
/// an attached overlay path, or both merged together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NodeRange {
    fdt: Option<FdtNodeRange>,
    overlay_depth: Option<u8>,
    ino_offset: u32,
}

impl NodeRange {
    /// Deterministic inode offset within `[0, fdt.ino_slots())` for this directory node.
    pub fn ino_offset(self) -> u32 {
        self.ino_offset
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileSource {
    Fdt { offset: u32, len: u32, append_nul: bool },
    OverlayName { depth: u8, len: u32 },
    OverlayProp { idx: u32, len: u32 },
}

/// Validated byte range of a regular property file within a [`RawDevicetree`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileRange(FileSource);

impl FileRange {
    /// Total byte length exposed for this property file, including any synthesized trailing NUL.
    pub fn size(self) -> usize {
        match self.0 {
            FileSource::Fdt { len, append_nul, .. } => len as usize + usize::from(append_nul),
            FileSource::OverlayName { len, .. } | FileSource::OverlayProp { len, .. } => {
                len as usize
            }
        }
    }

    /// Returns the property's contents, borrowing directly from `fdt` whenever the bytes are
    /// already NUL-terminated or unmodified in the FDT image or overlay table.
    ///
    /// # Panics
    ///
    /// Panics if `self` was not obtained from `fdt` and its offsets exceed `fdt`'s structure block
    /// or overlay table.
    pub fn read(self, fdt: &RawDevicetree) -> Cow<'_, [u8]> {
        match self.0 {
            FileSource::Fdt { offset, len, append_nul } => {
                let blob = fdt.fdt.as_ref().expect("validated FDT");
                let slice = &blob.struct_block()[offset as usize..][..len as usize];
                if append_nul {
                    let mut owned = Vec::with_capacity(slice.len() + 1);
                    owned.extend_from_slice(slice);
                    owned.push(0);
                    Cow::Owned(owned)
                } else {
                    Cow::Borrowed(slice)
                }
            }
            FileSource::OverlayName { depth, .. } => {
                let overlay = fdt.overlay.as_ref().expect("validated overlay");
                if depth == 0 {
                    return Cow::Borrowed(b"\0");
                }
                let seg = overlay.path[depth as usize - 1];
                let base = seg.split_once('@').map_or(seg, |(base, _)| base);
                let mut owned = Vec::with_capacity(base.len() + 1);
                owned.extend_from_slice(base.as_bytes());
                owned.push(0);
                Cow::Owned(owned)
            }
            FileSource::OverlayProp { idx, .. } => {
                let overlay = fdt.overlay.as_ref().expect("validated overlay");
                Cow::Borrowed(&overlay.properties[idx as usize].1)
            }
        }
    }
}

/// Entry resolved within a devicetree node, paired with its collision-free inode slot offset.
///
/// Within `dt_struct`, each 4-byte token owns its starting word index (`offset / 4`):
/// `FDT_BEGIN_NODE` directories use `start / 4`, synthesized `"name"` files use the immediately
/// following unit-name word `(start + 4) / 4`, and explicit `FDT_PROP` entries use `start / 4`.
/// Overlay-synthesized entries occupy disjoint slots immediately following `dt_struct`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Entry {
    /// Child subnode directory.
    Directory(NodeRange),
    /// Explicit `FDT_PROP`, overlay property, or synthesized FDT v17+ `"name"` property file.
    File { ino_offset: u32, range: FileRange },
}

impl Entry {
    /// Deterministic inode offset within `[0, fdt.ino_slots())` for this entry.
    pub fn ino_offset(self) -> u32 {
        match self {
            Entry::Directory(node) => node.ino_offset(),
            Entry::File { ino_offset, .. } => ino_offset,
        }
    }
}

/// Optional flat property directory grafted under `path` when absent from the underlying FDT.
#[derive(Debug)]
struct Overlay {
    path: &'static [&'static str],
    properties: Vec<(String, Vec<u8>)>,
}

impl Overlay {
    fn new(path: &'static [&'static str], properties: Vec<(String, Vec<u8>)>) -> Self {
        assert!(
            path.len() < u8::MAX as usize && path.iter().all(|s| is_valid_entry_name(s.as_bytes()))
        );
        Self { path, properties }
    }
}

/// Validated snapshot mapping and block ranges for a flattened devicetree blob.
#[derive(Debug)]
struct FdtBlob {
    mapping: ImmutableMapping,
    struct_range: Range<usize>,
    strings_range: Range<usize>,
    root_range: FdtNodeRange,
}

impl FdtBlob {
    fn struct_block(&self) -> &[u8] {
        &self.mapping[self.struct_range.clone()]
    }

    fn strings_block(&self) -> &[u8] {
        &self.mapping[self.strings_range.clone()]
    }

    fn ino_slots(&self) -> usize {
        self.struct_range.len() / FDT_TOKEN_ALIGN
    }
}

/// Structurally validated flattened devicetree blob backed by a read-only snapshot mapping and an
/// optional startup overlay directory.
///
/// Nodes and properties are scanned directly over the mapped FDT pages without retaining
/// heap-allocated node trees or copying property buffers.
#[derive(Debug)]
pub struct RawDevicetree {
    fdt: Option<FdtBlob>,
    overlay: Option<Overlay>,
}

impl RawDevicetree {
    /// Snapshots and maps `vmo` read-only and validates the FDT structure and strings blocks within
    /// its first `len` bytes.
    pub fn from_vmo(vmo: &zx::Vmo, len: usize) -> Result<Self, ParseError> {
        let mapping = ImmutableMapping::create_from_vmo(vmo, /* immediately_page = */ false)
            .map_err(ParseError::Mapping)?;
        if len > mapping.len() {
            return Err(ParseError::Malformed(format!(
                "Requested FDT length 0x{len:x} exceeds VMO size 0x{:x}",
                mapping.len()
            )));
        }

        let bounded = &mapping[..len];
        let (header, _) = Header::ref_from_prefix(bounded)
            .map_err(|_| ParseError::Malformed("Buffer smaller than FDT header".to_string()))?;
        if header.magic.get() != FDT_MAGIC {
            return Err(ParseError::InvalidMagicNumber);
        }
        if header.version.get() < SUPPORTED_FDT_VERSION
            || header.last_comp_version.get() > SUPPORTED_FDT_VERSION
        {
            return Err(ParseError::UnsupportedVersion);
        }

        let totalsize = header.totalsize.get() as usize;
        if totalsize < std::mem::size_of::<Header>() || totalsize > bounded.len() {
            return Err(ParseError::Malformed(format!(
                "Invalid totalsize 0x{totalsize:x} (buffer len: 0x{:x})",
                bounded.len()
            )));
        }
        let data = &bounded[..totalsize];

        let strings_range = checked_slice_range(
            data.len(),
            header.off_dt_strings.get(),
            header.size_dt_strings.get(),
        )?;
        let off_dt_struct = header.off_dt_struct.get();
        let size_dt_struct = header.size_dt_struct.get();
        if off_dt_struct as usize % FDT_TOKEN_ALIGN != 0
            || (size_dt_struct as usize) < MIN_DT_STRUCT_SIZE
            || size_dt_struct as usize % FDT_TOKEN_ALIGN != 0
        {
            return Err(ParseError::Malformed(format!(
                "Misaligned or undersized structure block (offset: 0x{off_dt_struct:x}, size: 0x{size_dt_struct:x})"
            )));
        }
        let struct_range = checked_slice_range(data.len(), off_dt_struct, size_dt_struct)?;

        let structure_data = &data[struct_range.clone()];
        let strings_data = &data[strings_range.clone()];
        let mut cursor = FdtCursor::new(structure_data, 0..structure_data.len());

        let root_start = match cursor.next_token()? {
            Token::BeginNode { start, .. } => start,
            _ => {
                return Err(ParseError::Malformed(
                    "Expected FDT_BEGIN_NODE at start of structure block".to_string(),
                ));
            }
        };

        let mut depth = 1usize;
        let mut seen_child = [false; MAX_NODE_DEPTH];
        let root_end = loop {
            match cursor.next_token()? {
                Token::BeginNode { .. } => {
                    seen_child[depth - 1] = true;
                    depth += 1;
                    if depth > MAX_NODE_DEPTH {
                        return Err(ParseError::Malformed(
                            "Maximum devicetree node depth exceeded".to_string(),
                        ));
                    }
                    seen_child[depth - 1] = false;
                }
                Token::Prop { name_off, .. } => {
                    // Devicetree Specification §5.4.1 requires all properties of a node to precede
                    // any child subnodes.
                    if seen_child[depth - 1] {
                        return Err(ParseError::Malformed(
                            "FDT_PROP after child FDT_BEGIN_NODE".to_string(),
                        ));
                    }
                    let _ = read_cstr(strings_data, name_off as usize)?;
                }
                Token::EndNode { end } => {
                    depth -= 1;
                    if depth == 0 {
                        break end;
                    }
                }
                Token::End => {
                    return Err(ParseError::Malformed("FDT_END inside of node".to_string()));
                }
            }
        };

        if !matches!(cursor.next_token()?, Token::End) {
            return Err(ParseError::Malformed(
                "Expected FDT_END token at end of structure block".to_string(),
            ));
        }

        Ok(Self {
            fdt: Some(FdtBlob {
                mapping,
                struct_range,
                strings_range,
                root_range: FdtNodeRange { start: root_start, end: root_end },
            }),
            overlay: None,
        })
    }

    /// Creates a minimal [`RawDevicetree`] containing only a single overlaid property directory at
    /// `path` (for boards without a `ZBI_TYPE_DEVICETREE` item).
    ///
    /// # Panics
    ///
    /// Panics if `path` contains invalid entry names or exceeds `u8::MAX` depth.
    pub fn from_overlay(path: &'static [&'static str], properties: Vec<(String, Vec<u8>)>) -> Self {
        Self { fdt: None, overlay: Some(Overlay::new(path, properties)) }
    }

    /// Attaches an overlay property directory at `path` if that path does not already exist in
    /// the FDT (and is not blocked by an FDT property or prior overlay).
    ///
    /// Returns `true` if attached, or `false` if left unchanged.
    ///
    /// # Panics
    ///
    /// Panics if `path` contains invalid entry names or exceeds `u8::MAX` depth.
    pub fn attach_overlay(
        &mut self,
        path: &'static [&'static str],
        properties: Vec<(String, Vec<u8>)>,
    ) -> bool {
        let overlay = Overlay::new(path, properties);
        if self.overlay.is_some() {
            return false;
        }
        let mut cur = self.root_node();
        for segment in path {
            match self.lookup_entry(cur, segment.as_bytes()) {
                Some(Entry::Directory(next)) => cur = next,
                Some(Entry::File { .. }) => return false,
                None => {
                    self.overlay = Some(overlay);
                    return true;
                }
            }
        }
        false
    }

    fn fdt_ino_slots(&self) -> usize {
        self.fdt.as_ref().map_or(0, FdtBlob::ino_slots)
    }

    fn overlay_dir_ino(&self, depth: usize) -> u32 {
        (self.fdt_ino_slots() + depth * 2) as u32
    }

    fn overlay_name_ino(&self, depth: usize) -> u32 {
        (self.fdt_ino_slots() + depth * 2 + 1) as u32
    }

    fn overlay_prop_ino(&self, overlay: &Overlay, idx: usize) -> u32 {
        (self.fdt_ino_slots() + (overlay.path.len() + 1) * 2 + idx) as u32
    }

    /// Total number of inode slots required to uniquely address every node, property, and
    /// synthesized `"name"` entry in this devicetree (including any attached overlay).
    pub fn ino_slots(&self) -> usize {
        self.fdt_ino_slots()
            + self.overlay.as_ref().map_or(0, |o| (o.path.len() + 1) * 2 + o.properties.len())
    }

    /// Root directory node handle (`/`).
    pub fn root_node(&self) -> NodeRange {
        let overlay_depth = self.overlay.as_ref().map(|_| 0);
        match self.fdt.as_ref().map(|blob| blob.root_range) {
            Some(fdt) => NodeRange {
                fdt: Some(fdt),
                overlay_depth,
                ino_offset: fdt.start / FDT_TOKEN_ALIGN as u32,
            },
            None => {
                NodeRange { fdt: None, overlay_depth: Some(0), ino_offset: self.overlay_dir_ino(0) }
            }
        }
    }

    /// Returns `/chosen/bootargs` with any trailing NUL byte stripped, if present.
    pub fn bootargs(&self) -> Result<Option<&str>, Utf8Error> {
        let Some(Entry::Directory(chosen)) = self.lookup_entry(self.root_node(), b"chosen") else {
            return Ok(None);
        };
        let Some(Entry::File { range, .. }) = self.lookup_entry(chosen, b"bootargs") else {
            return Ok(None);
        };
        let raw = match range.0 {
            FileSource::Fdt { offset, len, .. } => {
                &self.fdt.as_ref().expect("validated FDT").struct_block()[offset as usize..]
                    [..len as usize]
            }
            FileSource::OverlayProp { idx, .. } => {
                &self.overlay.as_ref().expect("validated overlay").properties[idx as usize].1
            }
            FileSource::OverlayName { .. } => unreachable!("bootargs cannot be an OverlayName"),
        };
        let trimmed = raw.strip_suffix(&[0]).unwrap_or(raw);
        std::str::from_utf8(trimmed).map(Some)
    }

    /// Resolves a single direct entry named `target_name` within `node`.
    ///
    /// Explicit `FDT_PROP` entries take precedence over synthesized `"name"` and child subnodes,
    /// matching [`Self::list_entries`].
    ///
    /// # Panics
    ///
    /// Panics if `node` was not obtained from `self`.
    pub fn lookup_entry(&self, node: NodeRange, target_name: &[u8]) -> Option<Entry> {
        if !is_valid_entry_name(target_name) {
            return None;
        }
        let mut matched = None;
        self.scan_node(node, |name, entry| {
            if name.as_bytes() == target_name {
                matched = Some(entry);
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        });
        matched
    }

    /// Lists all direct entries within `node` for `readdir`, deduplicated with the same precedence
    /// as [`Self::lookup_entry`].
    ///
    /// # Panics
    ///
    /// Panics if `node` was not obtained from `self`.
    pub fn list_entries(&self, node: NodeRange) -> Vec<(&str, Entry)> {
        let mut entries = Vec::new();
        let mut seen = HashSet::new();
        self.scan_node(node, |name, entry| {
            if seen.insert(name) {
                entries.push((name, entry));
            }
            ControlFlow::Continue(())
        });
        entries
    }

    /// Visits direct entries of `node` in precedence order: explicit properties, then synthesized
    /// `"name"` (if no explicit `"name"` property was present), then child subnodes.
    fn scan_node<'a>(
        &'a self,
        node: NodeRange,
        mut visitor: impl FnMut(&'a str, Entry) -> ControlFlow<()>,
    ) {
        let Some(fdt_node) = node.fdt else {
            self.scan_overlay_node(node.overlay_depth.expect("overlay node"), visitor);
            return;
        };

        let overlay_step = node.overlay_depth.and_then(|depth| {
            let overlay = self.overlay.as_ref()?;
            let target = *overlay.path.get(depth as usize)?;
            Some((depth, target))
        });
        let mut saw_overlay_child = false;

        let blob = self.fdt.as_ref().expect("validated FDT");
        let mut cursor =
            FdtCursor::new(blob.struct_block(), fdt_node.start as usize..fdt_node.end as usize);
        let strings_data = blob.strings_block();

        let Token::BeginNode { unit_name_offset, name: unit_name, .. } =
            cursor.next_token().expect("validated FDT")
        else {
            unreachable!("validated node must start with FDT_BEGIN_NODE");
        };

        // Unit names without `@unit-address` are already NUL-terminated in-place inside `dt_struct`,
        // allowing synthesized `"name"` files to borrow directly from the mapped FDT.
        let synth_range = match unit_name.split_once('@') {
            Some((base, _)) => FileRange(FileSource::Fdt {
                offset: unit_name_offset,
                len: base.len() as u32,
                append_nul: true,
            }),
            None => FileRange(FileSource::Fdt {
                offset: unit_name_offset,
                len: unit_name.len() as u32 + 1,
                append_nul: false,
            }),
        };
        let synth_name = Entry::File {
            ino_offset: unit_name_offset / FDT_TOKEN_ALIGN as u32,
            range: synth_range,
        };
        let mut emitted_name = false;

        loop {
            match cursor.next_token().expect("validated FDT") {
                Token::Prop { start, name_off, value_offset, len } => {
                    let prop_name =
                        read_cstr(strings_data, name_off as usize).expect("validated FDT");
                    if is_valid_entry_name(prop_name.as_bytes()) {
                        if prop_name == "name" {
                            emitted_name = true;
                        }
                        if overlay_step.is_some_and(|(_, target)| prop_name == target) {
                            saw_overlay_child = true;
                        }
                        let entry = Entry::File {
                            ino_offset: start / FDT_TOKEN_ALIGN as u32,
                            range: FileRange(FileSource::Fdt {
                                offset: value_offset,
                                len,
                                append_nul: false,
                            }),
                        };
                        if visitor(prop_name, entry).is_break() {
                            return;
                        }
                    }
                }
                Token::BeginNode { start, name: child_name, .. } => {
                    if !emitted_name {
                        emitted_name = true;
                        if visitor("name", synth_name).is_break() {
                            return;
                        }
                    }
                    let child_end = cursor.skip_to_end_node();
                    if is_valid_entry_name(child_name.as_bytes()) {
                        let child_overlay_depth = match overlay_step {
                            Some((depth, target)) if child_name == target && !saw_overlay_child => {
                                saw_overlay_child = true;
                                Some(depth + 1)
                            }
                            _ => None,
                        };
                        let entry = Entry::Directory(NodeRange {
                            fdt: Some(FdtNodeRange { start, end: child_end }),
                            overlay_depth: child_overlay_depth,
                            ino_offset: start / FDT_TOKEN_ALIGN as u32,
                        });
                        if visitor(child_name, entry).is_break() {
                            return;
                        }
                    }
                }
                Token::EndNode { .. } => {
                    if !emitted_name && visitor("name", synth_name).is_break() {
                        return;
                    }
                    if let Some((depth, target)) = overlay_step
                        && !saw_overlay_child
                    {
                        let next_depth = depth + 1;
                        let entry = Entry::Directory(NodeRange {
                            fdt: None,
                            overlay_depth: Some(next_depth),
                            ino_offset: self.overlay_dir_ino(next_depth as usize),
                        });
                        let _ = visitor(target, entry);
                    }
                    return;
                }
                Token::End => unreachable!("FDT_END inside validated node"),
            }
        }
    }

    fn scan_overlay_node<'a>(
        &'a self,
        depth: u8,
        mut visitor: impl FnMut(&'a str, Entry) -> ControlFlow<()>,
    ) {
        let overlay = self.overlay.as_ref().expect("validated overlay");
        let base_name = if depth == 0 {
            ""
        } else {
            let seg = overlay.path[depth as usize - 1];
            seg.split_once('@').map_or(seg, |(base, _)| base)
        };
        let synth_name = Entry::File {
            ino_offset: self.overlay_name_ino(depth as usize),
            range: FileRange(FileSource::OverlayName { depth, len: base_name.len() as u32 + 1 }),
        };

        if let Some(&child_name) = overlay.path.get(depth as usize) {
            if visitor("name", synth_name).is_break() {
                return;
            }
            let next_depth = depth + 1;
            let _ = visitor(
                child_name,
                Entry::Directory(NodeRange {
                    fdt: None,
                    overlay_depth: Some(next_depth),
                    ino_offset: self.overlay_dir_ino(next_depth as usize),
                }),
            );
            return;
        }

        let mut emitted_name = false;
        for (idx, (prop_name, value)) in overlay.properties.iter().enumerate() {
            if !is_valid_entry_name(prop_name.as_bytes()) {
                continue;
            }
            if prop_name == "name" {
                emitted_name = true;
            }
            let entry = Entry::File {
                ino_offset: self.overlay_prop_ino(overlay, idx),
                range: FileRange(FileSource::OverlayProp {
                    idx: idx as u32,
                    len: value.len() as u32,
                }),
            };
            if visitor(prop_name.as_str(), entry).is_break() {
                return;
            }
        }
        if !emitted_name {
            let _ = visitor("name", synth_name);
        }
    }
}

enum Token<'a> {
    BeginNode { start: u32, unit_name_offset: u32, name: &'a str },
    Prop { start: u32, name_off: u32, value_offset: u32, len: u32 },
    EndNode { end: u32 },
    End,
}

/// Single-pass FDT structure-block token decoder shared by startup validation and runtime scans.
struct FdtCursor<'a> {
    data: &'a [u8],
    offset: usize,
}

impl<'a> FdtCursor<'a> {
    fn new(base: &'a [u8], range: Range<usize>) -> Self {
        Self { data: &base[..range.end], offset: range.start }
    }

    fn take_bytes(&mut self, len: usize) -> Result<&'a [u8], ParseError> {
        let end = self
            .offset
            .checked_add(len)
            .ok_or_else(|| ParseError::Malformed("Offset overflow".to_string()))?;
        let slice = self.data.get(self.offset..end).ok_or_else(|| {
            ParseError::Malformed("Unexpected EOF in structure block".to_string())
        })?;
        self.offset = end;
        Ok(slice)
    }

    fn take_u32(&mut self) -> Result<u32, ParseError> {
        let bytes: [u8; 4] = self.take_bytes(FDT_TOKEN_ALIGN)?.try_into().unwrap();
        Ok(u32::from_be_bytes(bytes))
    }

    fn align4(&mut self) -> Result<(), ParseError> {
        let aligned = self
            .offset
            .checked_next_multiple_of(FDT_TOKEN_ALIGN)
            .ok_or_else(|| ParseError::Malformed("Offset alignment overflow".to_string()))?;
        if aligned > self.data.len() {
            return Err(ParseError::Malformed("Padding exceeds structure block".to_string()));
        }
        self.offset = aligned;
        Ok(())
    }

    fn take_cstr_aligned(&mut self) -> Result<&'a str, ParseError> {
        let s = read_cstr(self.data, self.offset)?;
        self.offset += s.len() + 1;
        self.align4()?;
        Ok(s)
    }

    /// Reads the next non-`FDT_NOP` token from the structure block.
    fn next_token(&mut self) -> Result<Token<'a>, ParseError> {
        loop {
            let start = self.offset as u32;
            match self.take_u32()? {
                FDT_NOP => continue,
                FDT_BEGIN_NODE => {
                    let unit_name_offset = self.offset as u32;
                    let name = self.take_cstr_aligned()?;
                    return Ok(Token::BeginNode { start, unit_name_offset, name });
                }
                FDT_PROP => {
                    let len = self.take_u32()?;
                    let name_off = self.take_u32()?;
                    let value_offset = self.offset as u32;
                    let _ = self.take_bytes(len as usize)?;
                    self.align4()?;
                    return Ok(Token::Prop { start, name_off, value_offset, len });
                }
                FDT_END_NODE => return Ok(Token::EndNode { end: self.offset as u32 }),
                FDT_END => return Ok(Token::End),
                token => {
                    return Err(ParseError::Malformed(format!(
                        "Unexpected token 0x{token:x} at offset 0x{start:x}"
                    )));
                }
            }
        }
    }

    /// Skips the body of an already-opened validated node up to and including its matching
    /// `FDT_END_NODE`, returning the ending byte offset.
    fn skip_to_end_node(&mut self) -> u32 {
        let mut depth = 1usize;
        loop {
            match self.next_token().expect("validated FDT") {
                Token::BeginNode { .. } => depth += 1,
                Token::Prop { .. } => {}
                Token::EndNode { end } => {
                    depth -= 1;
                    if depth == 0 {
                        return end;
                    }
                }
                Token::End => unreachable!("FDT_END inside validated node"),
            }
        }
    }
}

fn is_valid_entry_name(name: &[u8]) -> bool {
    !name.is_empty() && name != b"." && name != b".." && !name.contains(&b'/')
}

fn read_cstr(data: &[u8], offset: usize) -> Result<&str, ParseError> {
    let tail = data
        .get(offset..)
        .ok_or_else(|| ParseError::Malformed("String offset out of bounds".to_string()))?;
    let cstr = std::ffi::CStr::from_bytes_until_nul(tail)
        .map_err(|_| ParseError::Malformed("Unterminated string in FDT".to_string()))?;
    cstr.to_str().map_err(ParseError::Utf8)
}

fn checked_slice_range(
    total_len: usize,
    offset: u32,
    size: u32,
) -> Result<Range<usize>, ParseError> {
    let start = offset as usize;
    let end = start.checked_add(size as usize).ok_or_else(|| {
        ParseError::Malformed(format!("Slice offset 0x{offset:x} + size 0x{size:x} overflowed"))
    })?;
    if end > total_len {
        return Err(ParseError::Malformed(format!(
            "Slice 0x{start:x}..0x{end:x} exceeds FDT length 0x{total_len:x}"
        )));
    }
    Ok(start..end)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn from_bytes(bytes: &[u8]) -> Result<RawDevicetree, ParseError> {
        let vmo = zx::Vmo::create(bytes.len() as u64).unwrap();
        if !bytes.is_empty() {
            vmo.write(bytes, 0).unwrap();
        }
        RawDevicetree::from_vmo(&vmo, bytes.len())
    }

    fn build_raw_fdt(
        totalsize: u32,
        off_dt_struct: u32,
        size_dt_struct: u32,
        off_dt_strings: u32,
        size_dt_strings: u32,
        body: &[u8],
    ) -> Vec<u8> {
        let mut buf = Vec::new();
        for word in [
            FDT_MAGIC,
            totalsize,
            off_dt_struct,
            off_dt_strings,
            40, // off_mem_rsvmap
            17, // version
            16, // last_comp_version
            0,  // boot_cpuid_phys
            size_dt_strings,
            size_dt_struct,
        ] {
            buf.extend_from_slice(&word.to_be_bytes());
        }
        buf.extend_from_slice(body);
        buf
    }

    fn build_fdt(dt_struct: &[u8], dt_strings: &[u8]) -> Vec<u8> {
        let mut body = vec![0u8; 16];
        let off_dt_struct = 56u32;
        let size_dt_struct = dt_struct.len() as u32;
        body.extend_from_slice(dt_struct);
        let off_dt_strings = 40 + body.len() as u32;
        let size_dt_strings = dt_strings.len() as u32;
        body.extend_from_slice(dt_strings);
        let totalsize = 40 + body.len() as u32;
        build_raw_fdt(
            totalsize,
            off_dt_struct,
            size_dt_struct,
            off_dt_strings,
            size_dt_strings,
            &body,
        )
    }

    fn push_padded_cstr(buf: &mut Vec<u8>, s: &str) {
        buf.extend_from_slice(s.as_bytes());
        buf.push(0);
        while buf.len() % 4 != 0 {
            buf.push(0);
        }
    }

    fn push_prop(struct_buf: &mut Vec<u8>, strings_buf: &mut Vec<u8>, name: &str, val: &[u8]) {
        let name_off = strings_buf.len() as u32;
        strings_buf.extend_from_slice(name.as_bytes());
        strings_buf.push(0);

        struct_buf.extend_from_slice(&FDT_PROP.to_be_bytes());
        struct_buf.extend_from_slice(&(val.len() as u32).to_be_bytes());
        struct_buf.extend_from_slice(&name_off.to_be_bytes());
        struct_buf.extend_from_slice(val);
        while struct_buf.len() % 4 != 0 {
            struct_buf.push(0);
        }
    }

    fn verify_node_consistency(fdt: &RawDevicetree, node: NodeRange, seen_inos: &mut HashSet<u32>) {
        for (name, entry) in fdt.list_entries(node) {
            assert!((entry.ino_offset() as usize) < fdt.ino_slots());
            assert!(seen_inos.insert(entry.ino_offset()), "duplicate ino_offset for {name}");
            let looked_up = fdt
                .lookup_entry(node, name.as_bytes())
                .unwrap_or_else(|| panic!("missing lookup_entry for {name}"));
            assert_eq!(looked_up, entry, "entry mismatch for {name}");
            match entry {
                Entry::Directory(child) => {
                    verify_node_consistency(fdt, child, seen_inos);
                }
                Entry::File { range, .. } => {
                    assert_eq!(range.read(fdt).len(), range.size());
                }
            }
        }
    }

    #[test]
    fn test_rejects_invalid_headers_and_overflowing_slices() {
        assert!(from_bytes(&[]).is_err());

        // off_dt_struct + size_dt_struct overflowing u32 must return Err.
        let fdt_overflow = build_raw_fdt(64, 56, u32::MAX, 64, 0, &[0u8; 24]);
        assert!(from_bytes(&fdt_overflow).is_err());

        // totalsize larger than actual buffer length must return Err.
        let fdt_truncated = build_raw_fdt(128, 56, 16, 72, 0, &[0u8; 24]);
        assert!(from_bytes(&fdt_truncated).is_err());

        // Offsets beyond totalsize must be rejected even if the caller's slice is larger.
        let mut fdt_oversized_buf = build_raw_fdt(56, 56, 16, 56, 0, &[0u8; 16]);
        fdt_oversized_buf.extend_from_slice(&[0u8; 32]);
        assert!(from_bytes(&fdt_oversized_buf).is_err());

        // Forward-compatible v18 (`last_comp_version <= 17`) is accepted, while an incompatible
        // `last_comp_version > 17` is rejected with `UnsupportedVersion`.
        let minimal_struct: Vec<u8> = [FDT_BEGIN_NODE, 0, FDT_END_NODE, FDT_END]
            .into_iter()
            .flat_map(u32::to_be_bytes)
            .collect();
        let mut future_compat = build_fdt(&minimal_struct, &[]);
        future_compat[20..24].copy_from_slice(&18u32.to_be_bytes());
        future_compat[24..28].copy_from_slice(&16u32.to_be_bytes());
        assert!(from_bytes(&future_compat).is_ok());

        future_compat[24..28].copy_from_slice(&18u32.to_be_bytes());
        assert!(matches!(from_bytes(&future_compat), Err(ParseError::UnsupportedVersion)));
    }

    #[test]
    fn test_rejects_deep_nesting_out_of_order_props_and_missing_fdt_end() {
        // Missing FDT_END after root node must fail.
        let mut struct_no_end = Vec::new();
        for word in [FDT_BEGIN_NODE, 0, FDT_END_NODE, FDT_NOP] {
            struct_no_end.extend_from_slice(&word.to_be_bytes());
        }
        assert!(from_bytes(&build_fdt(&struct_no_end, &[])).is_err());

        // Leading and trailing FDT_NOP tokens around root node must be accepted.
        let mut struct_with_nops = Vec::new();
        for word in [FDT_NOP, FDT_BEGIN_NODE, 0, FDT_END_NODE, FDT_NOP, FDT_END] {
            struct_with_nops.extend_from_slice(&word.to_be_bytes());
        }
        let parsed =
            from_bytes(&build_fdt(&struct_with_nops, &[])).expect("FDT with NOPs should parse");
        let root = parsed.root_node();
        assert!(root.ino_offset() > 0);
        assert!((root.ino_offset() as usize) < parsed.ino_slots());
        verify_node_consistency(&parsed, root, &mut HashSet::from([root.ino_offset()]));
        assert_eq!(parsed.bootargs(), Ok(None));

        // Property appearing after a child node violates Devicetree Spec §5.4.1 and must fail.
        let mut out_of_order_struct = Vec::new();
        let mut out_of_order_strings = Vec::new();
        out_of_order_struct.extend_from_slice(&FDT_BEGIN_NODE.to_be_bytes());
        push_padded_cstr(&mut out_of_order_struct, "");
        out_of_order_struct.extend_from_slice(&FDT_BEGIN_NODE.to_be_bytes());
        push_padded_cstr(&mut out_of_order_struct, "child");
        out_of_order_struct.extend_from_slice(&FDT_END_NODE.to_be_bytes());
        push_prop(&mut out_of_order_struct, &mut out_of_order_strings, "late", b"x\0");
        out_of_order_struct.extend_from_slice(&FDT_END_NODE.to_be_bytes());
        out_of_order_struct.extend_from_slice(&FDT_END.to_be_bytes());
        assert!(matches!(
            from_bytes(&build_fdt(&out_of_order_struct, &out_of_order_strings)),
            Err(ParseError::Malformed(_))
        ));

        // Excessive nesting (> MAX_NODE_DEPTH) must return Err.
        let mut deep_struct = Vec::new();
        for i in 0..70 {
            deep_struct.extend_from_slice(&FDT_BEGIN_NODE.to_be_bytes());
            if i == 0 {
                deep_struct.extend_from_slice(&0u32.to_be_bytes());
            } else {
                deep_struct.extend_from_slice(b"n\0\0\0");
            }
        }
        assert!(from_bytes(&build_fdt(&deep_struct, &[])).is_err());
    }

    #[test]
    fn test_lookup_list_precedence_and_bootargs() {
        let mut dt_struct = Vec::new();
        let mut dt_strings = Vec::new();

        // Root node `/`
        dt_struct.extend_from_slice(&FDT_BEGIN_NODE.to_be_bytes());
        push_padded_cstr(&mut dt_struct, "");
        push_prop(&mut dt_struct, &mut dt_strings, "model", b"test-board\0");
        // Zero-length boolean property.
        push_prop(&mut dt_struct, &mut dt_strings, "empty", b"");
        // Invalid VFS entry name filtered out of lookup and listing.
        push_prop(&mut dt_struct, &mut dt_strings, "bad/name", b"ignored\0");
        // Duplicate property: first value wins.
        push_prop(&mut dt_struct, &mut dt_strings, "dup", b"first\0");
        push_prop(&mut dt_struct, &mut dt_strings, "dup", b"second\0");
        // Property shadowing a child node of the same name.
        push_prop(&mut dt_struct, &mut dt_strings, "collide", b"prop-wins\0");

        // Child `collide` (shadowed by property `collide`).
        dt_struct.extend_from_slice(&FDT_BEGIN_NODE.to_be_bytes());
        push_padded_cstr(&mut dt_struct, "collide");
        dt_struct.extend_from_slice(&FDT_END_NODE.to_be_bytes());

        // Child `name` (shadowed by root's synthesized `"name"` file).
        dt_struct.extend_from_slice(&FDT_BEGIN_NODE.to_be_bytes());
        push_padded_cstr(&mut dt_struct, "name");
        dt_struct.extend_from_slice(&FDT_END_NODE.to_be_bytes());

        // Child `chosen` with `bootargs`.
        dt_struct.extend_from_slice(&FDT_BEGIN_NODE.to_be_bytes());
        push_padded_cstr(&mut dt_struct, "chosen");
        push_prop(&mut dt_struct, &mut dt_strings, "bootargs", b"console=ttyS0\0");
        dt_struct.extend_from_slice(&FDT_END_NODE.to_be_bytes());

        // Duplicate child `dup-child`: first child (with nested grandchild) wins.
        dt_struct.extend_from_slice(&FDT_BEGIN_NODE.to_be_bytes());
        push_padded_cstr(&mut dt_struct, "dup-child");
        push_prop(&mut dt_struct, &mut dt_strings, "which", b"first\0");
        dt_struct.extend_from_slice(&FDT_BEGIN_NODE.to_be_bytes());
        push_padded_cstr(&mut dt_struct, "grandchild");
        push_prop(&mut dt_struct, &mut dt_strings, "leaf", b"ok\0");
        dt_struct.extend_from_slice(&FDT_END_NODE.to_be_bytes());
        dt_struct.extend_from_slice(&FDT_END_NODE.to_be_bytes());
        dt_struct.extend_from_slice(&FDT_BEGIN_NODE.to_be_bytes());
        push_padded_cstr(&mut dt_struct, "dup-child");
        push_prop(&mut dt_struct, &mut dt_strings, "which", b"second\0");
        dt_struct.extend_from_slice(&FDT_END_NODE.to_be_bytes());

        // Invalid child node name filtered out without disrupting subsequent siblings.
        dt_struct.extend_from_slice(&FDT_BEGIN_NODE.to_be_bytes());
        push_padded_cstr(&mut dt_struct, "bad/child");
        dt_struct.extend_from_slice(&FDT_END_NODE.to_be_bytes());

        // Child `memory@80000000` (synthesizes `"memory\0"`).
        dt_struct.extend_from_slice(&FDT_BEGIN_NODE.to_be_bytes());
        push_padded_cstr(&mut dt_struct, "memory@80000000");
        dt_struct.extend_from_slice(&FDT_END_NODE.to_be_bytes());

        // Child `custom` with explicit `name` property overriding synthesized name.
        dt_struct.extend_from_slice(&FDT_BEGIN_NODE.to_be_bytes());
        push_padded_cstr(&mut dt_struct, "custom");
        push_prop(&mut dt_struct, &mut dt_strings, "name", b"explicit\0");
        dt_struct.extend_from_slice(&FDT_END_NODE.to_be_bytes());

        dt_struct.extend_from_slice(&FDT_END_NODE.to_be_bytes());
        dt_struct.extend_from_slice(&FDT_END.to_be_bytes());

        let fdt =
            from_bytes(&build_fdt(&dt_struct, &dt_strings)).expect("synthetic FDT should parse");
        let root = fdt.root_node();
        let mut seen_inos = HashSet::from([root.ino_offset()]);
        verify_node_consistency(&fdt, root, &mut seen_inos);

        assert_eq!(fdt.bootargs(), Ok(Some("console=ttyS0")));
        assert_eq!(fdt.lookup_entry(root, b"bad/name"), None);
        assert_eq!(fdt.lookup_entry(root, b"bad/child"), None);

        // First duplicate property wins.
        let Some(Entry::File { range: dup_range, .. }) = fdt.lookup_entry(root, b"dup") else {
            panic!("expected dup property");
        };
        assert_eq!(dup_range.read(&fdt).as_ref(), b"first\0");

        // Zero-length property reads empty bytes.
        let Some(Entry::File { range: empty_range, .. }) = fdt.lookup_entry(root, b"empty") else {
            panic!("expected empty property");
        };
        assert_eq!(empty_range.read(&fdt).as_ref(), b"");

        // `collide` resolves to the property, shadowing the child node.
        assert!(matches!(fdt.lookup_entry(root, b"collide"), Some(Entry::File { .. })));

        // Root's synthesized `"name"` file shadows the child node named `"name"`.
        let Some(Entry::File { range: root_name, .. }) = fdt.lookup_entry(root, b"name") else {
            panic!("expected root synthesized name file");
        };
        assert_eq!(root_name.read(&fdt).as_ref(), b"\0");

        // First duplicate child wins.
        let Some(Entry::Directory(dup_child)) = fdt.lookup_entry(root, b"dup-child") else {
            panic!("expected dup-child directory");
        };
        let Some(Entry::File { range: which_range, .. }) = fdt.lookup_entry(dup_child, b"which")
        else {
            panic!("expected dup-child/which");
        };
        assert_eq!(which_range.read(&fdt).as_ref(), b"first\0");

        // Non-`@` node `chosen` synthesizes `"chosen\0"`.
        let Some(Entry::Directory(chosen)) = fdt.lookup_entry(root, b"chosen") else {
            panic!("expected chosen child");
        };
        let Some(Entry::File { range: chosen_name, .. }) = fdt.lookup_entry(chosen, b"name") else {
            panic!("expected chosen/name");
        };
        assert_eq!(chosen_name.read(&fdt).as_ref(), b"chosen\0");

        // Unit-addressed `memory@80000000` synthesizes `"memory\0"`.
        let Some(Entry::Directory(mem)) = fdt.lookup_entry(root, b"memory@80000000") else {
            panic!("expected memory@80000000 child");
        };
        let Some(Entry::File { range: mem_name, .. }) = fdt.lookup_entry(mem, b"name") else {
            panic!("expected memory@80000000/name");
        };
        assert_eq!(mem_name.read(&fdt).as_ref(), b"memory\0");

        // Explicit `name` property overrides synthesized name on `custom`.
        let Some(Entry::Directory(custom)) = fdt.lookup_entry(root, b"custom") else {
            panic!("expected custom child");
        };
        let Some(Entry::File { range: custom_name, .. }) = fdt.lookup_entry(custom, b"name") else {
            panic!("expected custom/name");
        };
        assert_eq!(custom_name.read(&fdt).as_ref(), b"explicit\0");

        // Cover `bootargs` missing property, non-NUL-terminated value, and invalid UTF-8.
        for (raw_bootargs, expected) in [
            (None, Ok(None)),
            (Some(&b"no-nul"[..]), Ok(Some("no-nul"))),
            (Some(&[0xffu8, 0][..]), Err(())),
        ] {
            let mut s = Vec::new();
            let mut strs = Vec::new();
            s.extend_from_slice(&FDT_BEGIN_NODE.to_be_bytes());
            push_padded_cstr(&mut s, "");
            s.extend_from_slice(&FDT_BEGIN_NODE.to_be_bytes());
            push_padded_cstr(&mut s, "chosen");
            if let Some(val) = raw_bootargs {
                push_prop(&mut s, &mut strs, "bootargs", val);
            }
            s.extend_from_slice(&FDT_END_NODE.to_be_bytes());
            s.extend_from_slice(&FDT_END_NODE.to_be_bytes());
            s.extend_from_slice(&FDT_END.to_be_bytes());
            let case = from_bytes(&build_fdt(&s, &strs)).expect("chosen FDT should parse");
            assert_eq!(case.bootargs().map_err(|_| ()), expected);
        }
    }

    #[test]
    fn test_from_vmo_bounds_and_snapshot_isolation() {
        let mut dt_struct = Vec::new();
        let mut dt_strings = Vec::new();
        dt_struct.extend_from_slice(&FDT_BEGIN_NODE.to_be_bytes());
        push_padded_cstr(&mut dt_struct, "");
        push_prop(&mut dt_struct, &mut dt_strings, "model", b"immutable\0");
        dt_struct.extend_from_slice(&FDT_END_NODE.to_be_bytes());
        dt_struct.extend_from_slice(&FDT_END.to_be_bytes());

        let raw = build_fdt(&dt_struct, &dt_strings);
        let vmo = zx::Vmo::create(raw.len() as u64).unwrap();
        vmo.write(&raw, 0).unwrap();

        // `len > vmo.get_size()` must be rejected.
        let oversized_len = (vmo.get_size().unwrap() as usize) + 1;
        assert!(matches!(
            RawDevicetree::from_vmo(&vmo, oversized_len),
            Err(ParseError::Malformed(_))
        ));

        // Snapshot mapping must isolate `RawDevicetree` from subsequent writes to the source VMO.
        let fdt = RawDevicetree::from_vmo(&vmo, raw.len()).expect("valid VMO should parse");
        vmo.write(&vec![0xffu8; raw.len()], 0).unwrap();

        let root = fdt.root_node();
        let Some(Entry::File { range, .. }) = fdt.lookup_entry(root, b"model") else {
            panic!("expected model property");
        };
        assert_eq!(range.read(&fdt).as_ref(), b"immutable\0");
    }

    #[test]
    fn test_overlay_alone_without_fdt() {
        let fdt = RawDevicetree::from_overlay(
            &["chosen", "plat"],
            vec![
                ("product".to_string(), vec![0, 0, 0, 0x80]),
                ("stage".to_string(), vec![0, 0, 0, 7]),
                ("bad/prop".to_string(), vec![1]),
            ],
        );
        let root = fdt.root_node();
        let mut seen_inos = HashSet::from([root.ino_offset()]);
        verify_node_consistency(&fdt, root, &mut seen_inos);
        assert_eq!(fdt.bootargs(), Ok(None));

        let Some(Entry::File { range: root_name, .. }) = fdt.lookup_entry(root, b"name") else {
            panic!("expected root name");
        };
        assert_eq!(root_name.read(&fdt).as_ref(), b"\0");

        let Some(Entry::Directory(chosen)) = fdt.lookup_entry(root, b"chosen") else {
            panic!("expected chosen dir");
        };
        let Some(Entry::File { range: chosen_name, .. }) = fdt.lookup_entry(chosen, b"name") else {
            panic!("expected chosen/name");
        };
        assert_eq!(chosen_name.read(&fdt).as_ref(), b"chosen\0");

        let Some(Entry::Directory(plat)) = fdt.lookup_entry(chosen, b"plat") else {
            panic!("expected chosen/plat dir");
        };
        let Some(Entry::File { range: plat_name, .. }) = fdt.lookup_entry(plat, b"name") else {
            panic!("expected chosen/plat/name");
        };
        assert_eq!(plat_name.read(&fdt).as_ref(), b"plat\0");

        let Some(Entry::File { range: product, .. }) = fdt.lookup_entry(plat, b"product") else {
            panic!("expected chosen/plat/product");
        };
        assert_eq!(product.read(&fdt).as_ref(), &[0, 0, 0, 0x80]);
        assert_eq!(fdt.lookup_entry(plat, b"bad/prop"), None);
    }

    #[test]
    fn test_attach_overlay_merges_and_preserves_existing_target() {
        // 1. FDT with no `/chosen` node gets synthetic `chosen/plat`.
        let mut s = Vec::new();
        let mut strs = Vec::new();
        s.extend_from_slice(&FDT_BEGIN_NODE.to_be_bytes());
        push_padded_cstr(&mut s, "");
        push_prop(&mut s, &mut strs, "model", b"no-chosen\0");
        s.extend_from_slice(&FDT_END_NODE.to_be_bytes());
        s.extend_from_slice(&FDT_END.to_be_bytes());
        let mut fdt_no_chosen = from_bytes(&build_fdt(&s, &strs)).unwrap();
        assert!(
            fdt_no_chosen.attach_overlay(
                &["chosen", "plat"],
                vec![("product".to_string(), vec![0, 0, 0, 1])],
            )
        );
        let root = fdt_no_chosen.root_node();
        verify_node_consistency(&fdt_no_chosen, root, &mut HashSet::from([root.ino_offset()]));
        let Some(Entry::Directory(chosen)) = fdt_no_chosen.lookup_entry(root, b"chosen") else {
            panic!("expected synthetic chosen");
        };
        assert!(matches!(fdt_no_chosen.lookup_entry(chosen, b"plat"), Some(Entry::Directory(_))));

        // 2. FDT with `/chosen/bootargs` keeps `bootargs` and merges `chosen/plat`.
        let mut s = Vec::new();
        let mut strs = Vec::new();
        s.extend_from_slice(&FDT_BEGIN_NODE.to_be_bytes());
        push_padded_cstr(&mut s, "");
        s.extend_from_slice(&FDT_BEGIN_NODE.to_be_bytes());
        push_padded_cstr(&mut s, "chosen");
        push_prop(&mut s, &mut strs, "bootargs", b"console=ttyS0\0");
        s.extend_from_slice(&FDT_END_NODE.to_be_bytes());
        s.extend_from_slice(&FDT_END_NODE.to_be_bytes());
        s.extend_from_slice(&FDT_END.to_be_bytes());
        let mut fdt_with_chosen = from_bytes(&build_fdt(&s, &strs)).unwrap();
        assert!(
            fdt_with_chosen.attach_overlay(
                &["chosen", "plat"],
                vec![("product".to_string(), vec![0, 0, 0, 2])],
            )
        );
        let root = fdt_with_chosen.root_node();
        verify_node_consistency(&fdt_with_chosen, root, &mut HashSet::from([root.ino_offset()]));
        assert_eq!(fdt_with_chosen.bootargs(), Ok(Some("console=ttyS0")));
        let Some(Entry::Directory(chosen)) = fdt_with_chosen.lookup_entry(root, b"chosen") else {
            panic!("expected merged chosen");
        };
        let Some(Entry::Directory(plat)) = fdt_with_chosen.lookup_entry(chosen, b"plat") else {
            panic!("expected overlaid plat");
        };
        let Some(Entry::File { range, .. }) = fdt_with_chosen.lookup_entry(plat, b"product") else {
            panic!("expected overlaid product");
        };
        assert_eq!(range.read(&fdt_with_chosen).as_ref(), &[0, 0, 0, 2]);

        // 3. FDT that already has `/chosen/plat` rejects attaching another `/chosen/plat` overlay.
        let mut s = Vec::new();
        let mut strs = Vec::new();
        s.extend_from_slice(&FDT_BEGIN_NODE.to_be_bytes());
        push_padded_cstr(&mut s, "");
        s.extend_from_slice(&FDT_BEGIN_NODE.to_be_bytes());
        push_padded_cstr(&mut s, "chosen");
        s.extend_from_slice(&FDT_BEGIN_NODE.to_be_bytes());
        push_padded_cstr(&mut s, "plat");
        push_prop(&mut s, &mut strs, "product", &[0, 0, 0, 9]);
        s.extend_from_slice(&FDT_END_NODE.to_be_bytes());
        s.extend_from_slice(&FDT_END_NODE.to_be_bytes());
        s.extend_from_slice(&FDT_END_NODE.to_be_bytes());
        s.extend_from_slice(&FDT_END.to_be_bytes());
        let mut fdt_existing_plat = from_bytes(&build_fdt(&s, &strs)).unwrap();
        assert!(
            !fdt_existing_plat.attach_overlay(
                &["chosen", "plat"],
                vec![("product".to_string(), vec![0, 0, 0, 5])],
            )
        );
        let root = fdt_existing_plat.root_node();
        let Some(Entry::Directory(chosen)) = fdt_existing_plat.lookup_entry(root, b"chosen") else {
            panic!("expected chosen");
        };
        let Some(Entry::Directory(plat)) = fdt_existing_plat.lookup_entry(chosen, b"plat") else {
            panic!("expected existing plat");
        };
        let Some(Entry::File { range, .. }) = fdt_existing_plat.lookup_entry(plat, b"product")
        else {
            panic!("expected existing product");
        };
        assert_eq!(range.read(&fdt_existing_plat).as_ref(), &[0, 0, 0, 9]);
    }
}
