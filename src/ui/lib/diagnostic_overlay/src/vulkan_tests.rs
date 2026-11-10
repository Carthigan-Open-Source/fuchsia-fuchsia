// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#![allow(dead_code)]

mod debug_font;

use anyhow::{Error, anyhow};
use ash::vk;
use debug_font::{ATLAS_WIDTH, Color, DebugFont, FENCE_WAIT_TIMEOUT_NS, find_memory_type_index};
use std::ffi::{CStr, CString, c_void};
use std::sync::atomic::{AtomicUsize, Ordering};

const VALIDATION_LAYER_NAME: &CStr = c"VK_LAYER_KHRONOS_validation";

unsafe extern "system" fn vulkan_debug_callback(
    message_severity: vk::DebugUtilsMessageSeverityFlagsEXT,
    _message_type: vk::DebugUtilsMessageTypeFlagsEXT,
    p_callback_data: *const vk::DebugUtilsMessengerCallbackDataEXT<'_>,
    p_user_data: *mut c_void,
) -> vk::Bool32 {
    if !p_callback_data.is_null() {
        // SAFETY: `p_callback_data` is valid for the duration of the callback per
        // `VK_EXT_debug_utils`.
        let data = unsafe { &*p_callback_data };
        if !data.p_message.is_null() {
            // SAFETY: `p_message` is a NUL-terminated UTF-8 string provided by the loader/layers.
            let msg = unsafe { CStr::from_ptr(data.p_message) }.to_string_lossy();
            eprintln!("[VulkanValidation] {msg}");
        }
    }
    if message_severity.contains(vk::DebugUtilsMessageSeverityFlagsEXT::ERROR)
        && !p_user_data.is_null()
    {
        // SAFETY: `p_user_data` points to `validation_errors: AtomicUsize`, which outlives
        // `destroy_debug_utils_messenger`.
        let error_count = unsafe { &*(p_user_data as *const AtomicUsize) };
        error_count.fetch_add(1, Ordering::SeqCst);
    }
    vk::FALSE
}

struct VulkanTestHarness {
    _entry: ash::Entry,
    instance: ash::Instance,
    debug_utils: ash::ext::debug_utils::Instance,
    debug_messenger: vk::DebugUtilsMessengerEXT,
    validation_errors: Box<AtomicUsize>,
    physical_device: vk::PhysicalDevice,
    queue_family_index: u32,
    device: ash::Device,
    queue: vk::Queue,
    command_pool: vk::CommandPool,
    command_buffers: Vec<vk::CommandBuffer>,
    fence: vk::Fence,
}

impl VulkanTestHarness {
    fn new() -> Result<Self, Error> {
        let entry = ash::Entry::linked();
        // SAFETY: `entry` is valid and linked.
        let available_layers = unsafe { entry.enumerate_instance_layer_properties() }
            .map_err(|e| anyhow!("enumerate_instance_layer_properties failed: {e:?}"))?;
        let has_validation = available_layers.iter().any(|layer| {
            // SAFETY: `layer_name` is a NUL-terminated fixed-size C char array.
            unsafe { CStr::from_ptr(layer.layer_name.as_ptr()) == VALIDATION_LAYER_NAME }
        });
        assert!(
            has_validation,
            "VK_LAYER_KHRONOS_validation must be packaged in diagnostic_overlay_vulkan_tests"
        );

        let app_info = vk::ApplicationInfo::default()
            .application_name(c"diagnostic_overlay_vulkan_tests")
            .application_version(vk::make_api_version(0, 1, 0, 0))
            .api_version(vk::make_api_version(0, 1, 1, 0));

        let layer_name = CString::new(VALIDATION_LAYER_NAME.to_bytes())?;
        let layer_ptrs = [layer_name.as_ptr()];
        let ext_ptrs = [vk::EXT_DEBUG_UTILS_NAME.as_ptr()];
        let mut validation_errors = Box::new(AtomicUsize::new(0));
        let mut messenger_info = vk::DebugUtilsMessengerCreateInfoEXT::default()
            .message_severity(
                vk::DebugUtilsMessageSeverityFlagsEXT::ERROR
                    | vk::DebugUtilsMessageSeverityFlagsEXT::WARNING,
            )
            .message_type(
                vk::DebugUtilsMessageTypeFlagsEXT::GENERAL
                    | vk::DebugUtilsMessageTypeFlagsEXT::VALIDATION
                    | vk::DebugUtilsMessageTypeFlagsEXT::PERFORMANCE,
            )
            .pfn_user_callback(Some(vulkan_debug_callback))
            .user_data((&mut *validation_errors as *mut AtomicUsize).cast());

        let create_info = vk::InstanceCreateInfo::default()
            .push_next(&mut messenger_info)
            .application_info(&app_info)
            .enabled_layer_names(&layer_ptrs)
            .enabled_extension_names(&ext_ptrs);

        // SAFETY: `create_info` and all referenced pointers/strings remain valid across
        // `create_instance`.
        let instance = unsafe { entry.create_instance(&create_info, None) }
            .map_err(|e| anyhow!("vkCreateInstance failed: {e:?}"))?;
        let debug_utils = ash::ext::debug_utils::Instance::new(&entry, &instance);
        // SAFETY: `instance` is valid and `messenger_info.user_data` points to heap-boxed
        // `validation_errors` destroyed after `destroy_debug_utils_messenger`.
        let debug_messenger = unsafe {
            debug_utils
                .create_debug_utils_messenger(&messenger_info, None)
                .map_err(|e| anyhow!("create_debug_utils_messenger failed: {e:?}"))?
        };

        // SAFETY: `instance` is valid.
        let pds = unsafe { instance.enumerate_physical_devices() }
            .map_err(|e| anyhow!("enumerate_physical_devices failed: {e:?}"))?;
        let (physical_device, queue_family_index) = pds
            .into_iter()
            .find_map(|pd| {
                // SAFETY: `pd` is a valid physical device on `instance`.
                let qfs = unsafe { instance.get_physical_device_queue_family_properties(pd) };
                let qfi = qfs.iter().position(|qf| {
                    qf.queue_count > 0 && qf.queue_flags.contains(vk::QueueFlags::GRAPHICS)
                })? as u32;
                // SAFETY: `pd` is a valid physical device on `instance`.
                let fmt_props = unsafe {
                    instance.get_physical_device_format_properties(pd, vk::Format::R8G8B8A8_UNORM)
                };
                let required = vk::FormatFeatureFlags::TRANSFER_SRC
                    | vk::FormatFeatureFlags::BLIT_SRC
                    | vk::FormatFeatureFlags::TRANSFER_DST
                    | vk::FormatFeatureFlags::BLIT_DST;
                if fmt_props.optimal_tiling_features.contains(required) {
                    Some((pd, qfi))
                } else {
                    None
                }
            })
            .ok_or_else(|| anyhow!("no suitable Vulkan physical device found"))?;

        let priorities = [1.0_f32];
        let queue_info = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(queue_family_index)
            .queue_priorities(&priorities)];
        let device_info = vk::DeviceCreateInfo::default().queue_create_infos(&queue_info);
        // SAFETY: `physical_device` and `queue_info` are valid on `instance`.
        let device = unsafe { instance.create_device(physical_device, &device_info, None) }
            .map_err(|e| anyhow!("vkCreateDevice failed: {e:?}"))?;
        // SAFETY: `device` was created with 1 queue at `(queue_family_index, 0)`.
        let queue = unsafe { device.get_device_queue(queue_family_index, 0) };

        let pool_info = vk::CommandPoolCreateInfo::default()
            .queue_family_index(queue_family_index)
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER);
        // SAFETY: `device` is a live `ash::Device`.
        let command_pool = unsafe { device.create_command_pool(&pool_info, None) }
            .map_err(|e| anyhow!("vkCreateCommandPool failed: {e:?}"))?;
        let cb_info = vk::CommandBufferAllocateInfo::default()
            .command_pool(command_pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(2);
        // SAFETY: `command_pool` is valid on `device`.
        let command_buffers = unsafe { device.allocate_command_buffers(&cb_info) }
            .map_err(|e| anyhow!("vkAllocateCommandBuffers failed: {e:?}"))?;
        let fence_info = vk::FenceCreateInfo::default();
        // SAFETY: `device` is a live `ash::Device`.
        let fence = unsafe { device.create_fence(&fence_info, None) }
            .map_err(|e| anyhow!("vkCreateFence failed: {e:?}"))?;

        Ok(Self {
            _entry: entry,
            instance,
            debug_utils,
            debug_messenger,
            validation_errors,
            physical_device,
            queue_family_index,
            device,
            queue,
            command_pool,
            command_buffers,
            fence,
        })
    }
}

impl Drop for VulkanTestHarness {
    fn drop(&mut self) {
        // SAFETY: All test GPU work completes and destroys child objects before `self` drops;
        // `debug_messenger` is destroyed before `validation_errors` and `instance`.
        unsafe {
            let _ = self.device.device_wait_idle();
            self.device.destroy_fence(self.fence, None);
            self.device.free_command_buffers(self.command_pool, &self.command_buffers);
            self.device.destroy_command_pool(self.command_pool, None);
            self.device.destroy_device(None);
            self.debug_utils.destroy_debug_utils_messenger(self.debug_messenger, None);
            self.instance.destroy_instance(None);
        }
    }
}

#[fuchsia::test]
fn test_debug_font_vulkan_upload_and_blit_with_validation() {
    let harness = VulkanTestHarness::new().expect("create Vulkan test harness");
    // SAFETY: `harness.instance` and `harness.physical_device` are live handles.
    let mem_props =
        unsafe { harness.instance.get_physical_device_memory_properties(harness.physical_device) };

    let mut font = DebugFont::new(
        &harness.device,
        &mem_props,
        harness.queue,
        harness.command_buffers[0],
        harness.fence,
    )
    .expect("DebugFont::new with Vulkan validation layers");

    const DST_W: u32 = 64;
    const DST_H: u32 = 32;
    let dst_image_info = vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(vk::Format::R8G8B8A8_UNORM)
        .extent(vk::Extent3D { width: DST_W, height: DST_H, depth: 1 })
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::OPTIMAL)
        .usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::TRANSFER_SRC)
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
        .initial_layout(vk::ImageLayout::UNDEFINED);
    // SAFETY: `harness.device` is live and `dst_image_info` is valid.
    let dst_image = unsafe { harness.device.create_image(&dst_image_info, None) }
        .expect("create destination image");
    // SAFETY: `dst_image` is alive on `harness.device`.
    let dst_reqs = unsafe { harness.device.get_image_memory_requirements(dst_image) };
    let dst_mem_type = find_memory_type_index(
        &mem_props,
        dst_reqs.memory_type_bits,
        vk::MemoryPropertyFlags::DEVICE_LOCAL,
    )
    .or_else(|| {
        find_memory_type_index(
            &mem_props,
            dst_reqs.memory_type_bits,
            vk::MemoryPropertyFlags::empty(),
        )
    })
    .expect("destination image memory type");
    let dst_alloc = vk::MemoryAllocateInfo::default()
        .allocation_size(dst_reqs.size)
        .memory_type_index(dst_mem_type);
    // SAFETY: `dst_alloc` is valid on `harness.device`.
    let dst_memory =
        unsafe { harness.device.allocate_memory(&dst_alloc, None) }.expect("alloc dst memory");
    // SAFETY: `dst_image` and `dst_memory` are unbound handles on `harness.device`.
    unsafe { harness.device.bind_image_memory(dst_image, dst_memory, 0) }
        .expect("bind dst image memory");

    let readback_size = (DST_W * DST_H * 4) as vk::DeviceSize;
    let readback_info = vk::BufferCreateInfo::default()
        .size(readback_size)
        .usage(vk::BufferUsageFlags::TRANSFER_DST)
        .sharing_mode(vk::SharingMode::EXCLUSIVE);
    // SAFETY: `harness.device` is live and `readback_info` is valid.
    let readback_buf = unsafe { harness.device.create_buffer(&readback_info, None) }
        .expect("create readback buffer");
    // SAFETY: `readback_buf` is alive on `harness.device`.
    let readback_reqs = unsafe { harness.device.get_buffer_memory_requirements(readback_buf) };
    let readback_mem_type = find_memory_type_index(
        &mem_props,
        readback_reqs.memory_type_bits,
        vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
    )
    .expect("host-visible readback memory type");
    let readback_alloc = vk::MemoryAllocateInfo::default()
        .allocation_size(readback_reqs.size)
        .memory_type_index(readback_mem_type);
    // SAFETY: `readback_alloc` is valid on `harness.device`.
    let readback_memory = unsafe { harness.device.allocate_memory(&readback_alloc, None) }
        .expect("alloc readback memory");
    // SAFETY: `readback_buf` and `readback_memory` are unbound handles on `harness.device`.
    unsafe { harness.device.bind_buffer_memory(readback_buf, readback_memory, 0) }
        .expect("bind readback buffer");

    let mut regions = Vec::new();
    DebugFont::append_rect_blit(&mut regions, 4, 4, 10, 8, Color::AccentOrange);
    DebugFont::append_text_blit_regions(
        &mut regions,
        "A",
        vk::Offset2D { x: 20, y: 8 },
        1,
        1,
        Color::White,
        Color::BodyBg,
    );

    let to_dst = vk::ImageMemoryBarrier::default()
        .src_access_mask(vk::AccessFlags::empty())
        .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
        .old_layout(vk::ImageLayout::UNDEFINED)
        .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .image(dst_image)
        .subresource_range(vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
        });
    let dst_to_src = vk::ImageMemoryBarrier::default()
        .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
        .dst_access_mask(vk::AccessFlags::TRANSFER_READ)
        .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
        .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .image(dst_image)
        .subresource_range(vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
        });
    let copy_to_host = vk::BufferImageCopy::default()
        .image_subresource(vk::ImageSubresourceLayers {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            mip_level: 0,
            base_array_layer: 0,
            layer_count: 1,
        })
        .image_extent(vk::Extent3D { width: DST_W, height: DST_H, depth: 1 });

    let cb = harness.command_buffers[1];
    let clear_color =
        vk::ClearColorValue { float32: Color::BodyBg.rgba().map(|c| c as f32 / 255.0) };
    let begin_info =
        vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
    let cbs = [cb];
    let submit_info = [vk::SubmitInfo::default().command_buffers(&cbs)];

    // SAFETY: All Vulkan handles are valid on `harness.device`, `harness.fence` is unsignaled,
    // and image layouts transition cleanly from `UNDEFINED` -> `TRANSFER_DST_OPTIMAL` ->
    // `TRANSFER_SRC_OPTIMAL`.
    unsafe {
        harness.device.begin_command_buffer(cb, &begin_info).expect("begin cb");
        harness.device.cmd_pipeline_barrier(
            cb,
            vk::PipelineStageFlags::TOP_OF_PIPE,
            vk::PipelineStageFlags::TRANSFER,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            &[to_dst],
        );
        harness.device.cmd_clear_color_image(
            cb,
            dst_image,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            &clear_color,
            &[to_dst.subresource_range],
        );
        font.submit_blit_regions(&harness.device, cb, dst_image, &regions);
        harness.device.cmd_pipeline_barrier(
            cb,
            vk::PipelineStageFlags::TRANSFER,
            vk::PipelineStageFlags::TRANSFER,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            &[dst_to_src],
        );
        harness.device.cmd_copy_image_to_buffer(
            cb,
            dst_image,
            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
            readback_buf,
            &[copy_to_host],
        );
        harness.device.end_command_buffer(cb).expect("end cb");
        harness
            .device
            .queue_submit(harness.queue, &submit_info, harness.fence)
            .expect("submit blit test");
        harness
            .device
            .wait_for_fences(&[harness.fence], true, FENCE_WAIT_TIMEOUT_NS)
            .expect("wait blit fence");
    }

    // SAFETY: `readback_memory` is host-visible/coherent and GPU copy completed above.
    let ptr = unsafe {
        harness
            .device
            .map_memory(readback_memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())
            .expect("map readback memory") as *const u8
    };
    let pixel = |x: u32, y: u32| -> [u8; 4] {
        let idx = ((y * DST_W + x) * 4) as usize;
        // SAFETY: `idx + 4 <= readback_size` for `x < DST_W` and `y < DST_H`.
        unsafe { [*ptr.add(idx), *ptr.add(idx + 1), *ptr.add(idx + 2), *ptr.add(idx + 3)] }
    };
    assert_eq!(pixel(0, 0), Color::BodyBg.rgba());
    assert_eq!(pixel(6, 6), Color::AccentOrange.rgba());
    // `'A'` at `(20, 8)`: inner glyph at `(21..26, 9..14)`, top apex at `(23, 9)` is `White`.
    assert_eq!(pixel(23, 9), Color::White.rgba());
    assert_eq!(pixel(21, 9), Color::BodyBg.rgba());

    // SAFETY: `readback_memory` is currently mapped and all GPU work completed above.
    unsafe {
        harness.device.unmap_memory(readback_memory);
        harness.device.destroy_buffer(readback_buf, None);
        harness.device.free_memory(readback_memory, None);
        harness.device.destroy_image(dst_image, None);
        harness.device.free_memory(dst_memory, None);
        font.destroy(&harness.device);
    }

    let _ = (ATLAS_WIDTH, harness.queue_family_index);
    assert_eq!(
        harness.validation_errors.load(Ordering::SeqCst),
        0,
        "expected zero Vulkan validation errors"
    );
}
