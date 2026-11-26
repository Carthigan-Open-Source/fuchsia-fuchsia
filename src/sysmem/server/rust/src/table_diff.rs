// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Field-by-field diff logging for `fuchsia.sysmem2.BufferCollectionInfo` and its nested tables.

use fidl_fuchsia_images2 as fimages2;
use fidl_fuchsia_math as fmath;
use fidl_fuchsia_sysmem2 as fsysmem2;

/// Logs field-level differences across allocation fields of `old` and `new` `BufferCollectionInfo`
/// tables via `emit` (each call receives a single formatted diff line, preceded by a
/// `"log_diffs_buffer_collection_info():"` header line). Note that auxiliary/input-only fields such
/// as `buffer_collection_id` and `pixel_format_and_modifiers` (already flattened before settings
/// generation) are not diffed here.
pub fn log_diffs_buffer_collection_info(
    old: &fsysmem2::BufferCollectionInfo,
    new: &fsysmem2::BufferCollectionInfo,
    emit: &mut dyn FnMut(&str),
) {
    emit("log_diffs_buffer_collection_info():");
    old.diff_into("", new, emit);
}

trait Diffable {
    fn diff_into(&self, field_name: &str, other: &Self, emit: &mut dyn FnMut(&str));
}

trait DiffBlank {
    fn blank() -> Self;
}

impl DiffBlank for fimages2::ColorSpace {
    fn blank() -> Self {
        fimages2::ColorSpace::Invalid
    }
}

impl DiffBlank for fmath::SizeU {
    fn blank() -> Self {
        fmath::SizeU { width: 0, height: 0 }
    }
}

impl DiffBlank for fsysmem2::VmoBuffer {
    fn blank() -> Self {
        Self::default()
    }
}

fn diff_optional<T: Diffable>(
    parent_field_name: &str,
    child_field_name: &str,
    old: &Option<T>,
    new: &Option<T>,
    emit: &mut dyn FnMut(&str),
) {
    match (old, new) {
        (Some(o), Some(n)) => {
            let full_name = format!("{parent_field_name}.{child_field_name}");
            o.diff_into(&full_name, n, emit);
        }
        (None, None) => {}
        _ => {
            emit(&format!(
                "o{parent_field_name}.{child_field_name}.is_some(): {} \
                 n{parent_field_name}.{child_field_name}.is_some(): {}",
                old.is_some(),
                new.is_some()
            ));
        }
    }
}

macro_rules! diff_table_fields {
    ($self:ident, $other:ident, $field_name:ident, $emit:ident, $($field:ident),+ $(,)?) => {
        $(
            diff_optional($field_name, stringify!($field), &$self.$field, &$other.$field, $emit);
        )+
    };
}

impl<T: Diffable + DiffBlank> Diffable for Vec<T> {
    fn diff_into(&self, field_name: &str, other: &Self, emit: &mut dyn FnMut(&str)) {
        if self.len() != other.len() {
            emit(&format!(
                "o{field_name}.len(): {} n{field_name}.len(): {}",
                self.len(),
                other.len()
            ));
        }
        let blank = T::blank();
        let count = self.len().max(other.len());
        for i in 0..count {
            let element_field_name = format!("{field_name}[{i}]");
            let o_elem = self.get(i).unwrap_or(&blank);
            let n_elem = other.get(i).unwrap_or(&blank);
            o_elem.diff_into(&element_field_name, n_elem, emit);
        }
    }
}

impl Diffable for bool {
    fn diff_into(&self, field_name: &str, other: &Self, emit: &mut dyn FnMut(&str)) {
        if self != other {
            emit(&format!("o{field_name}: {self} n{field_name}: {other}"));
        }
    }
}

impl Diffable for u32 {
    fn diff_into(&self, field_name: &str, other: &Self, emit: &mut dyn FnMut(&str)) {
        if self != other {
            emit(&format!("o{field_name}: {self} n{field_name}: {other}"));
        }
    }
}

impl Diffable for u64 {
    fn diff_into(&self, field_name: &str, other: &Self, emit: &mut dyn FnMut(&str)) {
        if self != other {
            emit(&format!("o{field_name}: {self} n{field_name}: {other}"));
        }
    }
}

impl Diffable for String {
    fn diff_into(&self, field_name: &str, other: &Self, emit: &mut dyn FnMut(&str)) {
        if self != other {
            emit(&format!("o{field_name}: {self} n{field_name}: {other}"));
        }
    }
}

impl Diffable for fmath::SizeU {
    fn diff_into(&self, field_name: &str, other: &Self, emit: &mut dyn FnMut(&str)) {
        if self.width != other.width || self.height != other.height {
            emit(&format!(
                "o{field_name}: {} x {} n{field_name}: {} x {}",
                self.width, self.height, other.width, other.height
            ));
        }
    }
}

impl Diffable for fimages2::PixelFormat {
    fn diff_into(&self, field_name: &str, other: &Self, emit: &mut dyn FnMut(&str)) {
        self.into_primitive().diff_into(field_name, &other.into_primitive(), emit);
    }
}

impl Diffable for fimages2::PixelFormatModifier {
    fn diff_into(&self, field_name: &str, other: &Self, emit: &mut dyn FnMut(&str)) {
        self.into_primitive().diff_into(field_name, &other.into_primitive(), emit);
    }
}

impl Diffable for fimages2::ColorSpace {
    fn diff_into(&self, field_name: &str, other: &Self, emit: &mut dyn FnMut(&str)) {
        self.into_primitive().diff_into(field_name, &other.into_primitive(), emit);
    }
}

impl Diffable for fsysmem2::CoherencyDomain {
    fn diff_into(&self, field_name: &str, other: &Self, emit: &mut dyn FnMut(&str)) {
        self.into_primitive().diff_into(field_name, &other.into_primitive(), emit);
    }
}

impl Diffable for zx::Vmo {
    fn diff_into(&self, field_name: &str, other: &Self, emit: &mut dyn FnMut(&str)) {
        // We don't expect to call the `zx::Vmo` variant since `vmo` is unset when diffing
        // non-handle allocation results, but if we do get here, complain and print the raw handle
        // values regardless of whether they differ.
        emit(&format!(
            "Why did we call zx::Vmo diff_into? --- o{field_name}: {} n{field_name}: {}",
            self.raw_handle(),
            other.raw_handle()
        ));
    }
}

impl Diffable for zx::EventPair {
    fn diff_into(&self, field_name: &str, other: &Self, emit: &mut dyn FnMut(&str)) {
        // We don't expect to call the `zx::EventPair` variant since `close_weak_asap` is unset
        // when diffing non-handle allocation results, but if we do get here, complain and print
        // the raw handle values regardless of whether they differ.
        emit(&format!(
            "Why did we call zx::EventPair diff_into? --- o{field_name}: {} n{field_name}: {}",
            self.raw_handle(),
            other.raw_handle()
        ));
    }
}

impl Diffable for fsysmem2::Heap {
    fn diff_into(&self, field_name: &str, other: &Self, emit: &mut dyn FnMut(&str)) {
        diff_table_fields!(self, other, field_name, emit, heap_type, id);
    }
}

impl Diffable for fsysmem2::BufferMemorySettings {
    fn diff_into(&self, field_name: &str, other: &Self, emit: &mut dyn FnMut(&str)) {
        diff_table_fields!(
            self,
            other,
            field_name,
            emit,
            size_bytes,
            raw_vmo_size,
            is_physically_contiguous,
            is_secure,
            coherency_domain,
            heap,
        );
    }
}

impl Diffable for fsysmem2::ImageFormatConstraints {
    fn diff_into(&self, field_name: &str, other: &Self, emit: &mut dyn FnMut(&str)) {
        diff_table_fields!(
            self,
            other,
            field_name,
            emit,
            pixel_format,
            pixel_format_modifier,
            color_spaces,
            min_size,
            max_size,
            min_bytes_per_row,
            max_bytes_per_row,
            max_width_times_height,
            size_alignment,
            display_rect_alignment,
            required_min_size,
            required_max_size,
            required_max_size_list,
            bytes_per_row_divisor,
            start_offset_divisor,
            require_bytes_per_row_at_pixel_boundary,
            is_alpha_present,
            pad_for_block_size,
            pad_beyond_image_size_bytes,
        );
    }
}

impl Diffable for fsysmem2::SingleBufferSettings {
    fn diff_into(&self, field_name: &str, other: &Self, emit: &mut dyn FnMut(&str)) {
        diff_table_fields!(
            self,
            other,
            field_name,
            emit,
            buffer_settings,
            image_format_constraints,
        );
    }
}

impl Diffable for fsysmem2::VmoBuffer {
    fn diff_into(&self, field_name: &str, other: &Self, emit: &mut dyn FnMut(&str)) {
        diff_table_fields!(self, other, field_name, emit, vmo, vmo_usable_start, close_weak_asap);
    }
}

impl Diffable for fsysmem2::BufferCollectionInfo {
    fn diff_into(&self, field_name: &str, other: &Self, emit: &mut dyn FnMut(&str)) {
        diff_table_fields!(self, other, field_name, emit, settings, buffers);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_bci(size_bytes: u64, width: u32) -> fsysmem2::BufferCollectionInfo {
        fsysmem2::BufferCollectionInfo {
            settings: Some(fsysmem2::SingleBufferSettings {
                buffer_settings: Some(fsysmem2::BufferMemorySettings {
                    size_bytes: Some(size_bytes),
                    is_physically_contiguous: Some(false),
                    coherency_domain: Some(fsysmem2::CoherencyDomain::Cpu),
                    heap: Some(fsysmem2::Heap {
                        heap_type: Some("SYSTEM_RAM".to_string()),
                        id: Some(0),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                image_format_constraints: Some(fsysmem2::ImageFormatConstraints {
                    pixel_format: Some(fimages2::PixelFormat::B8G8R8A8),
                    min_size: Some(fmath::SizeU { width, height: 100 }),
                    color_spaces: Some(vec![fimages2::ColorSpace::Srgb]),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            buffers: Some(vec![fsysmem2::VmoBuffer {
                vmo_usable_start: Some(0),
                ..Default::default()
            }]),
            ..Default::default()
        }
    }

    #[fuchsia::test]
    fn identical_info_emits_no_diffs() {
        let a = sample_bci(4096, 64);
        let b = sample_bci(4096, 64);
        let mut lines = Vec::new();
        log_diffs_buffer_collection_info(&a, &b, &mut |line| lines.push(line.to_string()));
        assert_eq!(
            lines,
            vec!["log_diffs_buffer_collection_info():"],
            "expected only header line, got {lines:?}"
        );
    }

    #[fuchsia::test]
    fn nested_field_and_vec_diffs_are_reported() {
        let a = sample_bci(4096, 64);
        let mut b = sample_bci(8192, 128);
        b.buffers
            .as_mut()
            .unwrap()
            .push(fsysmem2::VmoBuffer { vmo_usable_start: Some(4096), ..Default::default() });
        let mut lines = Vec::new();
        log_diffs_buffer_collection_info(&a, &b, &mut |line| lines.push(line.to_string()));
        assert_eq!(lines.first().map(String::as_str), Some("log_diffs_buffer_collection_info():"));
        assert!(lines.iter().any(|l| l.contains(".settings.buffer_settings.size_bytes")));
        assert!(lines.iter().any(|l| l.contains(".settings.image_format_constraints.min_size")));
        assert!(lines.iter().any(|l| l.contains(".buffers.len()")));
        assert!(lines.iter().any(|l| l.contains(".buffers[1].vmo_usable_start.is_some()")));
    }

    #[fuchsia::test]
    fn raw_vmo_size_and_padding_and_alpha_diffs_are_reported() {
        let mut a = sample_bci(4096, 64);
        let mut b = sample_bci(4096, 64);
        {
            let bs_a = a.settings.as_mut().unwrap().buffer_settings.as_mut().unwrap();
            bs_a.raw_vmo_size = Some(4096);
            let bs_b = b.settings.as_mut().unwrap().buffer_settings.as_mut().unwrap();
            bs_b.raw_vmo_size = Some(8192);

            let ifc_a = a.settings.as_mut().unwrap().image_format_constraints.as_mut().unwrap();
            ifc_a.require_bytes_per_row_at_pixel_boundary = Some(false);
            ifc_a.is_alpha_present = Some(true);
            ifc_a.pad_for_block_size = Some(fmath::SizeU { width: 4, height: 8 });
            ifc_a.pad_beyond_image_size_bytes = Some(0);

            let ifc_b = b.settings.as_mut().unwrap().image_format_constraints.as_mut().unwrap();
            ifc_b.require_bytes_per_row_at_pixel_boundary = Some(true);
            ifc_b.is_alpha_present = Some(false);
            ifc_b.pad_for_block_size = Some(fmath::SizeU { width: 16, height: 32 });
            ifc_b.pad_beyond_image_size_bytes = Some(4096);
        }
        let mut lines = Vec::new();
        log_diffs_buffer_collection_info(&a, &b, &mut |line| lines.push(line.to_string()));
        assert_eq!(
            lines,
            vec![
                "log_diffs_buffer_collection_info():",
                "o.settings.buffer_settings.raw_vmo_size: 4096 n.settings.buffer_settings.raw_vmo_size: 8192",
                "o.settings.image_format_constraints.require_bytes_per_row_at_pixel_boundary: false n.settings.image_format_constraints.require_bytes_per_row_at_pixel_boundary: true",
                "o.settings.image_format_constraints.is_alpha_present: true n.settings.image_format_constraints.is_alpha_present: false",
                "o.settings.image_format_constraints.pad_for_block_size: 4 x 8 n.settings.image_format_constraints.pad_for_block_size: 16 x 32",
                "o.settings.image_format_constraints.pad_beyond_image_size_bytes: 0 n.settings.image_format_constraints.pad_beyond_image_size_bytes: 4096",
            ]
        );
    }
}
