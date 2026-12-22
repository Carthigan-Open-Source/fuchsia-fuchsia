// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#[cfg(test)]
mod device_mapper_test {
    use linux_uapi::{
        DM_ACTIVE_PRESENT_FLAG, DM_BUFFER_FULL_FLAG, DM_DEV_CREATE, DM_DEV_REMOVE, DM_DEV_STATUS,
        DM_DEV_SUSPEND, DM_INACTIVE_PRESENT_FLAG, DM_LIST_DEVICES, DM_LIST_VERSIONS,
        DM_MAX_TYPE_NAME, DM_NAME_LEN, DM_READONLY_FLAG, DM_STATUS_TABLE_FLAG, DM_SUSPEND_FLAG,
        DM_TABLE_LOAD, DM_TABLE_STATUS, DM_UEVENT_GENERATED_FLAG, DM_UUID_LEN, DM_VERSION_MAJOR,
        DM_VERSION_MINOR, DM_VERSION_PATCHLEVEL, LOOP_CLR_FD, LOOP_CONFIGURE, LOOP_CTL_GET_FREE,
        LOOP_GET_STATUS64, LOOP_SET_FD, dm_ioctl, loop_info64,
    };
    use serial_test::serial;
    use sha2::{Digest, Sha256};
    use std::collections::HashSet;
    use std::fs::OpenOptions;
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{FileExt, OpenOptionsExt};
    use test_case::test_case;
    use zerocopy::{FromBytes, IntoBytes};

    const DM_VERSION0: u32 = 4;
    const DM_VERSION1: u32 = 0;
    const DM_VERSION2: u32 = 0;
    const DM_IOCTL_DATA_SIZE_MIN: u32 = std::mem::offset_of!(dm_ioctl, data) as u32;
    const SECTOR_SIZE: u64 = 512;
    const LOOP_MAJOR: u32 = 7;
    const DATA_BLOCK_SIZE: usize = 4096;
    const HASH_BLOCK_SIZE: usize = 4096;
    const SHA256_ALGORITHM: &str = "sha256";
    const SHA512_ALGORITHM: &str = "sha512";

    // Based on observable Linux kernel behavior from Kernel: Linux 6.6.15-2rodete2-amd64
    const DM_VERITY_VERSION_MAJOR: u32 = 1;
    const DM_VERITY_VERSION_MINOR: u32 = 9;
    const DM_VERITY_VERSION_PATCHLEVEL: u32 = 0;

    fn init_io(io: &mut dm_ioctl, name: Vec<std::ffi::c_char>) {
        io.version[0] = DM_VERSION0;
        io.version[1] = DM_VERSION1;
        io.version[2] = DM_VERSION2;
        io.data_size = std::mem::size_of::<linux_uapi::dm_ioctl>() as u32;
        io.data_start = 0;
        if name.len() > 0 {
            io.name[0..name.len()].copy_from_slice(&name);
        }
    }

    fn check_io(io: &dm_ioctl, name: [std::ffi::c_char; 128], uuid: [std::ffi::c_char; 129]) {
        assert_eq!(io.name, name);
        assert_eq!(io.uuid, uuid);
        assert_eq!(io.version[0], DM_VERSION_MAJOR);
        assert_eq!(io.version[1], DM_VERSION_MINOR);
        assert_eq!(io.version[2], DM_VERSION_PATCHLEVEL);
        // Based on observable Linux kernel behavior from Kernel: Linux 6.6.15-2rodete2-amd64.
        assert_eq!(io.data_size, 305);
        assert_eq!(io.data_start, 0);
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum VerityTargetState {
        // A valid dm-verity target. Both the Merkle tree and the data blocks are valid, and the
        // root hash matches. Tests that normal reads succeed.
        Valid,
        // The hash tree and root hash matches, but does not match the data blocks. The load should
        // succeed, but reads should fail. Tests read-time failure.
        CorruptedTreeWithMatchingRoot,
        // The hash tree is valid, but the root hash passed at load time does not match the tree.
        // The load should fail immediately. Tests load-time failure.
        ValidTreeWithMismatchedRoot,
    }

    fn create_verity_target_two_loop_devices_internal(
        state: VerityTargetState,
        hash_algorithm: &str,
    ) -> (String, linux_uapi::dm_target_spec, Vec<u8>) {
        let mut ext4_image_file =
            OpenOptions::new().read(true).open("data/device_mapper_ext4.img").unwrap();

        let mut ext4_image = vec![];
        ext4_image_file.read_to_end(&mut ext4_image).expect("failed to read ext4 image");
        let image_size = ext4_image.len();

        let hashtree_file = match state {
            VerityTargetState::Valid | VerityTargetState::ValidTreeWithMismatchedRoot => {
                OpenOptions::new()
                    .read(true)
                    .open(format!("data/hashtree_{hash_algorithm}.txt"))
                    .unwrap()
            }
            VerityTargetState::CorruptedTreeWithMatchingRoot => OpenOptions::new()
                .read(true)
                .open(format!("data/corrupted_hashtree_{hash_algorithm}.txt"))
                .unwrap(),
        };

        let root_hash = match state {
            VerityTargetState::Valid => {
                let mut root_hash_file = OpenOptions::new()
                    .read(true)
                    .open(format!("data/root_hash_{hash_algorithm}.txt"))
                    .unwrap();
                let mut hash = String::new();
                root_hash_file.read_to_string(&mut hash).expect("failed to read the root_hash");
                hash.trim().to_string()
            }
            VerityTargetState::CorruptedTreeWithMatchingRoot => {
                let mut root_hash_file = OpenOptions::new()
                    .read(true)
                    .open(format!("data/corrupted_root_hash_{hash_algorithm}.txt"))
                    .unwrap();
                let mut hash = String::new();
                root_hash_file
                    .read_to_string(&mut hash)
                    .expect("failed to read the corrupted_tree_valid_root_hash");
                hash.trim().to_string()
            }
            VerityTargetState::ValidTreeWithMismatchedRoot => {
                if hash_algorithm == SHA256_ALGORITHM { "0".repeat(64) } else { "0".repeat(128) }
            }
        };

        let loop_control_device =
            OpenOptions::new().read(true).write(true).open("/dev/loop-control").unwrap();
        let image_device_num = unsafe {
            libc::ioctl(loop_control_device.as_raw_fd(), LOOP_CTL_GET_FREE.try_into().unwrap())
        };
        assert!(
            image_device_num >= 0,
            "loop ctl get free ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );
        let image_loop_device = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&format!("/dev/loop{image_device_num}"))
            .unwrap();

        let config = linux_uapi::loop_config {
            fd: ext4_image_file.as_raw_fd() as u32,
            block_size: 4096,
            ..Default::default()
        };
        let ret = unsafe {
            libc::ioctl(image_loop_device.as_raw_fd(), LOOP_CONFIGURE.try_into().unwrap(), &config)
        };
        assert!(ret == 0, "loop configure ioctl failed: {:?}", std::io::Error::last_os_error());

        let hashtree_device_num = unsafe {
            libc::ioctl(loop_control_device.as_raw_fd(), LOOP_CTL_GET_FREE.try_into().unwrap())
        };
        assert!(
            hashtree_device_num >= 0,
            "loop ctl get free ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );
        let hashtree_loop_device = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&format!("/dev/loop{hashtree_device_num}"))
            .unwrap();

        let config = linux_uapi::loop_config {
            fd: hashtree_file.as_raw_fd() as u32,
            block_size: 4096,
            ..Default::default()
        };
        let ret = unsafe {
            libc::ioctl(
                hashtree_loop_device.as_raw_fd(),
                LOOP_CONFIGURE.try_into().unwrap(),
                &config,
            )
        };
        assert!(ret == 0, "loop configure ioctl failed: {:?}", std::io::Error::last_os_error());

        let parameter_string = format!(
            "1 {LOOP_MAJOR}:{image_device_num} {LOOP_MAJOR}:{hashtree_device_num} {DATA_BLOCK_SIZE} {HASH_BLOCK_SIZE} {:?} 0 {hash_algorithm} {root_hash} ffffffffffffffff 1 ignore_zero_blocks",
            image_size / DATA_BLOCK_SIZE
        );
        let target_type_cstr = std::ffi::CString::new("verity").unwrap();
        let target_type = target_type_cstr
            .as_bytes_with_nul()
            .iter()
            .map(|v| *v as std::ffi::c_char)
            .collect::<Vec<std::ffi::c_char>>();
        let mut padding = 0;
        if (parameter_string.len() + 1 + std::mem::size_of::<linux_uapi::dm_target_spec>()) % 8 != 0
        {
            padding = 8
                - ((parameter_string.len()
                    + 1
                    + std::mem::size_of::<linux_uapi::dm_target_spec>())
                    % 8);
        }

        let mut target_spec = linux_uapi::dm_target_spec {
            sector_start: 0,
            length: (image_size / 512) as u64,
            next: (parameter_string.len()
                + 1
                + std::mem::size_of::<linux_uapi::dm_target_spec>()
                + padding) as u32,
            ..Default::default()
        };

        target_spec.target_type[..target_type.len()].copy_from_slice(&target_type);

        let mut target_vec = target_spec.as_bytes().to_vec();
        target_vec
            .extend(std::ffi::CString::new(parameter_string.clone()).unwrap().as_bytes_with_nul());

        for _ in 0..padding {
            target_vec.push(0);
        }

        (parameter_string, target_spec, target_vec)
    }

    fn create_verity_target_two_loop_devices_sha256(
        state: VerityTargetState,
    ) -> (String, linux_uapi::dm_target_spec, Vec<u8>) {
        create_verity_target_two_loop_devices_internal(state, SHA256_ALGORITHM)
    }

    fn create_verity_target_two_loop_devices_sha512(
        state: VerityTargetState,
    ) -> (String, linux_uapi::dm_target_spec, Vec<u8>) {
        create_verity_target_two_loop_devices_internal(state, SHA512_ALGORITHM)
    }

    fn create_verity_target_shared_loop_device(
        state: VerityTargetState,
    ) -> (String, linux_uapi::dm_target_spec, Vec<u8>) {
        let mut ext4_image_with_hashtree_file = match state {
            VerityTargetState::Valid | VerityTargetState::ValidTreeWithMismatchedRoot => {
                OpenOptions::new()
                    .read(true)
                    .open(format!("data/valid_image_with_hashtree_{SHA256_ALGORITHM}.txt"))
                    .unwrap()
            }
            VerityTargetState::CorruptedTreeWithMatchingRoot => OpenOptions::new()
                .read(true)
                .open(format!("data/valid_image_with_corrupted_hashtree_{SHA256_ALGORITHM}.txt"))
                .unwrap(),
        };

        let mut ext4_image_with_hashtree = vec![];
        ext4_image_with_hashtree_file
            .read_to_end(&mut ext4_image_with_hashtree)
            .expect("failed to read ext4 image");
        // The hashtree has is 4096 bytes.
        let image_size = ext4_image_with_hashtree.len() - 4096;

        let root_hash = match state {
            VerityTargetState::Valid => {
                let mut root_hash_file = OpenOptions::new()
                    .read(true)
                    .open(format!("data/root_hash_{SHA256_ALGORITHM}.txt"))
                    .unwrap();
                let mut root_hash = String::new();
                let _ = root_hash_file
                    .read_to_string(&mut root_hash)
                    .expect("failed to read the root_hash");
                root_hash.trim().to_string()
            }
            VerityTargetState::CorruptedTreeWithMatchingRoot => {
                let mut root_hash_file = OpenOptions::new()
                    .read(true)
                    .open(format!("data/corrupted_root_hash_{SHA256_ALGORITHM}.txt"))
                    .unwrap();
                let mut hash = String::new();
                root_hash_file
                    .read_to_string(&mut hash)
                    .expect("failed to read the corrupted_tree_valid_root_hash");
                hash.trim().to_string()
            }
            VerityTargetState::ValidTreeWithMismatchedRoot => "0".repeat(64),
        };

        let loop_control_device =
            OpenOptions::new().read(true).write(true).open("/dev/loop-control").unwrap();
        let device_num = unsafe {
            libc::ioctl(loop_control_device.as_raw_fd(), LOOP_CTL_GET_FREE.try_into().unwrap())
        };
        assert!(
            device_num >= 0,
            "loop ctl get free ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );
        let image_and_hashtree_loop_device = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&format!("/dev/loop{device_num}"))
            .unwrap();

        let config = linux_uapi::loop_config {
            fd: ext4_image_with_hashtree_file.as_raw_fd() as u32,
            block_size: 4096,
            ..Default::default()
        };
        let ret = unsafe {
            libc::ioctl(
                image_and_hashtree_loop_device.as_raw_fd(),
                LOOP_CONFIGURE.try_into().unwrap(),
                &config,
            )
        };
        assert!(ret == 0, "loop configure ioctl failed: {:?}", std::io::Error::last_os_error());

        let parameter_string = format!(
            "1 {LOOP_MAJOR}:{device_num} {LOOP_MAJOR}:{device_num} {DATA_BLOCK_SIZE} {HASH_BLOCK_SIZE} {:?} {:?} {SHA256_ALGORITHM} {root_hash} ffffffffffffffff 1 ignore_zero_blocks",
            image_size / DATA_BLOCK_SIZE,
            image_size / HASH_BLOCK_SIZE
        );
        let target_type_cstr = std::ffi::CString::new("verity").unwrap();
        let target_type = target_type_cstr
            .as_bytes_with_nul()
            .iter()
            .map(|v| *v as std::ffi::c_char)
            .collect::<Vec<std::ffi::c_char>>();

        let mut padding = 0;
        if (parameter_string.len() + 1 + std::mem::size_of::<linux_uapi::dm_target_spec>()) % 8 != 0
        {
            padding = 8
                - ((parameter_string.len()
                    + 1
                    + std::mem::size_of::<linux_uapi::dm_target_spec>())
                    % 8);
        }

        let mut target_spec = linux_uapi::dm_target_spec {
            sector_start: 0,
            length: (image_size / 512) as u64,
            next: (parameter_string.len()
                + 1
                + std::mem::size_of::<linux_uapi::dm_target_spec>()
                + padding) as u32,
            ..Default::default()
        };

        target_spec.target_type[..target_type.len()].copy_from_slice(&target_type);

        let mut target_vec = target_spec.as_bytes().to_vec();
        target_vec
            .extend(std::ffi::CString::new(parameter_string.clone()).unwrap().as_bytes_with_nul());

        for _ in 0..padding {
            target_vec.push(b'\0');
        }

        (parameter_string, target_spec, target_vec)
    }

    fn open_dm_control() -> std::fs::File {
        OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/mapper/control")
            .expect("open /dev/mapper/control failed")
    }

    struct DmDeviceGuard<'a> {
        dm_control: &'a std::fs::File,
        name: Vec<std::ffi::c_char>,
    }

    impl<'a> DmDeviceGuard<'a> {
        fn new(dm_control: &'a std::fs::File, name: Vec<std::ffi::c_char>) -> Self {
            Self { dm_control, name }
        }

        fn remove(self) -> dm_ioctl {
            let mut this = std::mem::ManuallyDrop::new(self);
            this.remove_internal()
        }

        fn disarm(self) {
            let mut this = std::mem::ManuallyDrop::new(self);
            drop(std::mem::take(&mut this.name));
        }

        fn remove_internal(&mut self) -> dm_ioctl {
            let mut io: dm_ioctl = linux_uapi::dm_ioctl { ..Default::default() };
            init_io(&mut io, std::mem::take(&mut self.name));
            // SAFETY: `dm_control` is a valid open file descriptor and `io` is a valid
            // initialized `dm_ioctl` struct.
            let ret = unsafe {
                libc::ioctl(self.dm_control.as_raw_fd(), DM_DEV_REMOVE.try_into().unwrap(), &mut io)
            };
            if !std::thread::panicking() {
                assert!(
                    ret == 0,
                    "dm dev remove ioctl failed: {:?}",
                    std::io::Error::last_os_error()
                );
            }
            io
        }
    }

    impl Drop for DmDeviceGuard<'_> {
        fn drop(&mut self) {
            self.remove_internal();
        }
    }

    #[test]
    #[serial]
    fn create_dm_device() {
        let dm_control = open_dm_control();
        let mut io: dm_ioctl = linux_uapi::dm_ioctl { ..Default::default() };

        let name = std::ffi::CString::new("test-device").unwrap();
        let name_slice = name
            .as_bytes_with_nul()
            .iter()
            .map(|v| *v as std::ffi::c_char)
            .collect::<Vec<std::ffi::c_char>>();
        let uuid = std::ffi::CString::new(vec![b'a'; 37]).unwrap();
        let uuid_slice = uuid
            .as_bytes_with_nul()
            .iter()
            .map(|v| *v as std::ffi::c_char)
            .collect::<Vec<std::ffi::c_char>>();

        init_io(&mut io, name_slice.clone());
        io.uuid[0..uuid_slice.len()].copy_from_slice(&uuid_slice);

        let mut expected_name = [0; DM_NAME_LEN as usize];
        let mut expected_uuid = [0; DM_UUID_LEN as usize];
        expected_name[0..name_slice.len()].copy_from_slice(&name_slice);
        expected_uuid[0..uuid_slice.len()].copy_from_slice(&uuid_slice);

        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_DEV_CREATE.try_into().unwrap(), &mut io)
        };
        assert!(ret == 0, "dm dev create ioctl failed: {:?}", std::io::Error::last_os_error());
        let _dm_device_guard = DmDeviceGuard::new(&dm_control, name_slice.clone());

        let mut io = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut io, name_slice);
        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_DEV_STATUS.try_into().unwrap(), &mut io)
        };
        assert!(ret == 0, "dm dev suspend ioctl failed: {:?}", std::io::Error::last_os_error());

        check_io(&io, expected_name, expected_uuid);
        assert_eq!(io.flags, 0);
        assert_eq!(io.target_count, 0);
        assert_eq!(io.open_count, 0);
    }

    #[test]
    #[serial]
    fn create_dm_device_no_name() {
        let dm_control = open_dm_control();
        let mut io: dm_ioctl = linux_uapi::dm_ioctl { ..Default::default() };

        let uuid = std::ffi::CString::new(vec![b'a'; 37]).unwrap();
        let uuid_slice = uuid
            .as_bytes_with_nul()
            .iter()
            .map(|v| *v as std::ffi::c_char)
            .collect::<Vec<std::ffi::c_char>>();

        init_io(&mut io, vec![]);
        io.uuid[0..uuid_slice.len()].copy_from_slice(&uuid_slice);

        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_DEV_CREATE.try_into().unwrap(), &mut io)
        };
        assert!(ret != 0, "dm dev create ioctl failed: {:?}", std::io::Error::last_os_error());
    }

    #[test]
    #[serial]
    fn create_dm_device_no_version() {
        let dm_control = open_dm_control();
        let mut io: dm_ioctl = linux_uapi::dm_ioctl { ..Default::default() };

        let name = std::ffi::CString::new("test-device").unwrap();
        let name_slice = name
            .as_bytes_with_nul()
            .iter()
            .map(|v| *v as std::ffi::c_char)
            .collect::<Vec<std::ffi::c_char>>();
        let uuid = std::ffi::CString::new(vec![b'a'; 37]).unwrap();
        let uuid_slice = uuid
            .as_bytes_with_nul()
            .iter()
            .map(|v| *v as std::ffi::c_char)
            .collect::<Vec<std::ffi::c_char>>();

        init_io(&mut io, name_slice.clone());
        io.uuid[0..uuid_slice.len()].copy_from_slice(&uuid_slice);
        io.version = [0; 3];

        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_DEV_CREATE.try_into().unwrap(), &mut io)
        };
        assert!(ret != 0, "dm dev create ioctl failed: {:?}", std::io::Error::last_os_error());
    }

    #[test]
    #[serial]
    fn dm_dev_status() {
        let dm_control = open_dm_control();
        let mut io: dm_ioctl = linux_uapi::dm_ioctl { ..Default::default() };

        let name = std::ffi::CString::new("test-device").unwrap();
        let name_slice = name
            .as_bytes_with_nul()
            .iter()
            .map(|v| *v as std::ffi::c_char)
            .collect::<Vec<std::ffi::c_char>>();
        let uuid = std::ffi::CString::new(vec![b'a'; 37]).unwrap();
        let uuid_slice = uuid
            .as_bytes_with_nul()
            .iter()
            .map(|v| *v as std::ffi::c_char)
            .collect::<Vec<std::ffi::c_char>>();

        init_io(&mut io, name_slice.clone());
        io.uuid[0..uuid_slice.len()].copy_from_slice(&uuid_slice);

        let mut expected_name = [0; DM_NAME_LEN as usize];
        let mut expected_uuid = [0; DM_UUID_LEN as usize];
        expected_name[0..name_slice.len()].copy_from_slice(&name_slice);
        expected_uuid[0..uuid_slice.len()].copy_from_slice(&uuid_slice);

        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_DEV_CREATE.try_into().unwrap(), &mut io)
        };
        assert!(ret == 0, "dm dev create ioctl failed: {:?}", std::io::Error::last_os_error());
        let _dm_device_guard = DmDeviceGuard::new(&dm_control, name_slice.clone());
        let dev = io.dev;

        // Only one of name, uuid, and dev should be set in the input dm_ioctl.
        let mut io = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut io, name_slice.clone());
        io.dev = dev;
        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_DEV_STATUS.try_into().unwrap(), &mut io)
        };
        assert!(ret != 0, "dm dev suspend ioctl failed: {:?}", std::io::Error::last_os_error());

        let mut io = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut io, name_slice.clone());
        io.uuid[0..uuid_slice.len()].copy_from_slice(&uuid_slice);
        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_DEV_STATUS.try_into().unwrap(), &mut io)
        };
        assert!(ret != 0, "dm dev suspend ioctl failed: {:?}", std::io::Error::last_os_error());

        let mut io = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut io, vec![]);
        io.dev = dev;
        io.uuid[0..uuid_slice.len()].copy_from_slice(&uuid_slice);
        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_DEV_STATUS.try_into().unwrap(), &mut io)
        };
        assert!(ret != 0, "dm dev suspend ioctl failed: {:?}", std::io::Error::last_os_error());

        let mut io = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut io, vec![]);
        io.uuid[0..uuid_slice.len()].copy_from_slice(&uuid_slice);
        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_DEV_STATUS.try_into().unwrap(), &mut io)
        };
        assert!(ret == 0, "dm dev suspend ioctl failed: {:?}", std::io::Error::last_os_error());

        let mut io = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut io, name_slice);
        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_DEV_STATUS.try_into().unwrap(), &mut io)
        };
        assert!(ret == 0, "dm dev suspend ioctl failed: {:?}", std::io::Error::last_os_error());

        let mut io = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut io, vec![]);
        io.dev = dev;
        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_DEV_STATUS.try_into().unwrap(), &mut io)
        };
        assert!(ret == 0, "dm dev suspend ioctl failed: {:?}", std::io::Error::last_os_error());

        check_io(&io, expected_name, expected_uuid);
        assert_eq!(io.flags, 0);
        assert_eq!(io.target_count, 0);
        assert_eq!(io.open_count, 0);
    }

    #[test_case(create_verity_target_shared_loop_device)]
    #[test_case(create_verity_target_two_loop_devices_sha256)]
    #[test_case(create_verity_target_two_loop_devices_sha512)]
    #[serial]
    fn read_loaded_and_resumed_dm_device(
        create_verity_target: fn(
            VerityTargetState,
        ) -> (String, linux_uapi::dm_target_spec, Vec<u8>),
    ) {
        let dm_control = open_dm_control();
        let mut io = linux_uapi::dm_ioctl { ..Default::default() };

        let name = std::ffi::CString::new("test-device-1").unwrap();
        let name_slice = name
            .as_bytes_with_nul()
            .iter()
            .map(|v| *v as std::ffi::c_char)
            .collect::<Vec<std::ffi::c_char>>();
        let uuid = std::ffi::CString::new(vec![b'a'; 37]).unwrap();
        let uuid_slice = uuid
            .as_bytes_with_nul()
            .iter()
            .map(|v| *v as std::ffi::c_char)
            .collect::<Vec<std::ffi::c_char>>();

        init_io(&mut io, name_slice.clone());
        io.uuid[0..uuid_slice.len()].copy_from_slice(&uuid_slice);

        let mut expected_name = [0; DM_NAME_LEN as usize];
        let mut expected_uuid = [0; DM_UUID_LEN as usize];
        expected_name[0..name_slice.len()].copy_from_slice(&name_slice);
        expected_uuid[0..uuid_slice.len()].copy_from_slice(&uuid_slice);

        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_DEV_CREATE.try_into().unwrap(), &mut io)
        };
        assert!(ret == 0, "dm dev create ioctl failed: {:?}", std::io::Error::last_os_error());
        let dm_device_guard = DmDeviceGuard::new(&dm_control, name_slice.clone());
        let dm_minor = ((io.dev >> 12 & 0xffffff00) | (io.dev & 0xff)) as u32;

        let (_, target_spec, target_vec) = create_verity_target(VerityTargetState::Valid);

        let mut io = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut io, name_slice.clone());
        io.target_count = 1;
        io.flags |= DM_READONLY_FLAG;
        io.data_start = std::mem::size_of::<linux_uapi::dm_ioctl>() as u32;
        io.data_size = (std::mem::size_of::<linux_uapi::dm_ioctl>() + target_vec.len()) as u32;

        let mut io_vec = io.as_bytes().to_vec();
        io_vec.extend(target_vec);

        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_TABLE_LOAD.try_into().unwrap(), io_vec.as_ptr())
        };
        assert!(ret == 0, "dm table load ioctl failed: {:?}", std::io::Error::last_os_error());
        let (io_struct_bytes, _) = io_vec.split_at(std::mem::size_of::<linux_uapi::dm_ioctl>());
        let io_struct = linux_uapi::dm_ioctl::read_from_bytes(io_struct_bytes).unwrap();
        assert_eq!(io_struct.flags, DM_INACTIVE_PRESENT_FLAG);
        assert_eq!(io_struct.target_count, 0);

        let mut io = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut io, name_slice.clone());
        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_DEV_STATUS.try_into().unwrap(), &mut io)
        };
        assert!(ret == 0, "dm dev suspend ioctl failed: {:?}", std::io::Error::last_os_error());

        check_io(&io, expected_name, expected_uuid);
        assert_eq!(io.flags, DM_INACTIVE_PRESENT_FLAG);
        assert_eq!(io.target_count, 0);
        assert_eq!(io.open_count, 0);

        let mut io = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut io, name_slice.clone());
        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_DEV_SUSPEND.try_into().unwrap(), &mut io)
        };
        assert!(ret == 0, "dm dev suspend ioctl failed: {:?}", std::io::Error::last_os_error());
        assert_eq!(io.flags, DM_READONLY_FLAG | DM_ACTIVE_PRESENT_FLAG | DM_UEVENT_GENERATED_FLAG);

        let mut io = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut io, name_slice);
        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_DEV_STATUS.try_into().unwrap(), &mut io)
        };
        assert!(ret == 0, "dm dev suspend ioctl failed: {:?}", std::io::Error::last_os_error());

        check_io(&io, expected_name, expected_uuid);
        assert_eq!(io.flags, DM_READONLY_FLAG | DM_ACTIVE_PRESENT_FLAG);
        assert_eq!(io.target_count, 1);
        assert_eq!(io.open_count, 0);

        // Perform verified read
        {
            let path = format!("/dev/dm-{:?}", dm_minor);
            let mut dm_device = OpenOptions::new().read(true).open(&path).unwrap();

            let mut buf = vec![0; (target_spec.length * SECTOR_SIZE) as usize];
            let bytes_read = dm_device.read(&mut buf).expect("failed to read the dm-device");
            assert_eq!(bytes_read, (target_spec.length * SECTOR_SIZE) as usize);
        }

        // Do cleanup after the test
        let io_remove = dm_device_guard.remove();
        assert_eq!(io_remove.flags, DM_UEVENT_GENERATED_FLAG);
    }

    #[test]
    #[serial]
    fn remove_dm_device_in_scope() {
        let dm_control = open_dm_control();
        let mut io = linux_uapi::dm_ioctl { ..Default::default() };

        let name = std::ffi::CString::new("test-device-1").unwrap();
        let name_slice = name
            .as_bytes_with_nul()
            .iter()
            .map(|v| *v as std::ffi::c_char)
            .collect::<Vec<std::ffi::c_char>>();
        let uuid = std::ffi::CString::new(vec![b'a'; 37]).unwrap();
        let uuid_slice = uuid
            .as_bytes_with_nul()
            .iter()
            .map(|v| *v as std::ffi::c_char)
            .collect::<Vec<std::ffi::c_char>>();

        init_io(&mut io, name_slice.clone());
        io.uuid[0..uuid_slice.len()].copy_from_slice(&uuid_slice);

        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_DEV_CREATE.try_into().unwrap(), &mut io)
        };
        assert!(ret == 0, "dm dev create ioctl failed: {:?}", std::io::Error::last_os_error());
        let dm_device_guard = DmDeviceGuard::new(&dm_control, name_slice.clone());
        let dm_minor = ((io.dev >> 12 & 0xffffff00) | (io.dev & 0xff)) as u32;

        let (_, _, target_vec) =
            create_verity_target_two_loop_devices_sha256(VerityTargetState::Valid);

        let mut io = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut io, name_slice.clone());
        io.target_count = 1;
        io.flags |= DM_READONLY_FLAG;
        io.data_start = std::mem::size_of::<linux_uapi::dm_ioctl>() as u32;
        io.data_size = (std::mem::size_of::<linux_uapi::dm_ioctl>() + target_vec.len()) as u32;

        let mut io_vec = io.as_bytes().to_vec();
        io_vec.extend(target_vec);

        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_TABLE_LOAD.try_into().unwrap(), io_vec.as_ptr())
        };
        assert!(ret == 0, "dm table load ioctl failed: {:?}", std::io::Error::last_os_error());

        let mut io = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut io, name_slice.clone());
        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_DEV_SUSPEND.try_into().unwrap(), &mut io)
        };
        assert!(ret == 0, "dm dev suspend ioctl failed: {:?}", std::io::Error::last_os_error());

        let dm_device =
            OpenOptions::new().read(true).open(&format!("/dev/dm-{:?}", dm_minor)).unwrap();

        // DM_DEV_REMOVE fails with an open device handle.
        let mut io: dm_ioctl = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut io, name_slice);
        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_DEV_REMOVE.try_into().unwrap(), &mut io)
        };
        assert!(ret != 0, "dm dev remove ioctl failed: {:?}", std::io::Error::last_os_error());

        drop(dm_device);
        dm_device_guard.remove();
    }

    #[test]
    #[serial]
    fn remove_dm_device_cached_handle_in_scope() {
        let dm_control = open_dm_control();
        let mut io = linux_uapi::dm_ioctl { ..Default::default() };

        let name = std::ffi::CString::new("test-device-1").unwrap();
        let name_slice = name
            .as_bytes_with_nul()
            .iter()
            .map(|v| *v as std::ffi::c_char)
            .collect::<Vec<std::ffi::c_char>>();
        let uuid = std::ffi::CString::new(vec![b'a'; 37]).unwrap();
        let uuid_slice = uuid
            .as_bytes_with_nul()
            .iter()
            .map(|v| *v as std::ffi::c_char)
            .collect::<Vec<std::ffi::c_char>>();

        init_io(&mut io, name_slice.clone());
        io.uuid[0..uuid_slice.len()].copy_from_slice(&uuid_slice);

        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_DEV_CREATE.try_into().unwrap(), &mut io)
        };
        assert!(ret == 0, "dm dev create ioctl failed: {:?}", std::io::Error::last_os_error());
        let dm_device_guard = DmDeviceGuard::new(&dm_control, name_slice.clone());
        let dm_minor = ((io.dev >> 12 & 0xffffff00) | (io.dev & 0xff)) as u32;

        let (_, _, target_vec) =
            create_verity_target_two_loop_devices_sha256(VerityTargetState::Valid);

        let mut io = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut io, name_slice.clone());
        io.target_count = 1;
        io.flags |= DM_READONLY_FLAG;
        io.data_start = std::mem::size_of::<linux_uapi::dm_ioctl>() as u32;
        io.data_size = (std::mem::size_of::<linux_uapi::dm_ioctl>() + target_vec.len()) as u32;

        let mut io_vec = io.as_bytes().to_vec();
        io_vec.extend(target_vec);

        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_TABLE_LOAD.try_into().unwrap(), io_vec.as_ptr())
        };
        assert!(ret == 0, "dm table load ioctl failed: {:?}", std::io::Error::last_os_error());

        let mut io = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut io, name_slice.clone());
        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_DEV_SUSPEND.try_into().unwrap(), &mut io)
        };
        assert!(ret == 0, "dm dev suspend ioctl failed: {:?}", std::io::Error::last_os_error());

        let dm_device =
            OpenOptions::new().read(true).open(&format!("/dev/dm-{:?}", dm_minor)).unwrap();

        let dm_device_2 =
            OpenOptions::new().read(true).open(&format!("/dev/dm-{:?}", dm_minor)).unwrap();
        drop(dm_device);

        // DM_DEV_REMOVE fails with an open device handle.
        let mut io: dm_ioctl = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut io, name_slice);
        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_DEV_REMOVE.try_into().unwrap(), &mut io)
        };
        assert!(ret != 0, "dm dev remove ioctl failed: {:?}", std::io::Error::last_os_error());

        drop(dm_device_2);
        dm_device_guard.remove();
    }

    #[test_case(create_verity_target_shared_loop_device)]
    #[test_case(create_verity_target_two_loop_devices_sha256)]
    #[test_case(create_verity_target_two_loop_devices_sha512)]
    #[serial]
    fn read_corrupted_dm_verity_device(
        create_verity_target: fn(
            VerityTargetState,
        ) -> (String, linux_uapi::dm_target_spec, Vec<u8>),
    ) {
        let dm_control = open_dm_control();
        let mut io = linux_uapi::dm_ioctl { ..Default::default() };

        let name = std::ffi::CString::new("test-device-1").unwrap();
        let name_slice = name
            .as_bytes_with_nul()
            .iter()
            .map(|v| *v as std::ffi::c_char)
            .collect::<Vec<std::ffi::c_char>>();
        let uuid = std::ffi::CString::new(vec![b'a'; 37]).unwrap();
        let uuid_slice = uuid
            .as_bytes_with_nul()
            .iter()
            .map(|v| *v as std::ffi::c_char)
            .collect::<Vec<std::ffi::c_char>>();

        init_io(&mut io, name_slice.clone());
        io.uuid[0..uuid_slice.len()].copy_from_slice(&uuid_slice);

        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_DEV_CREATE.try_into().unwrap(), &mut io)
        };
        assert!(ret == 0, "dm dev create ioctl failed: {:?}", std::io::Error::last_os_error());
        let _dm_device_guard = DmDeviceGuard::new(&dm_control, name_slice.clone());
        let dm_minor = ((io.dev >> 12 & 0xffffff00) | (io.dev & 0xff)) as u32;

        let (_, target_spec, target_vec) =
            create_verity_target(VerityTargetState::CorruptedTreeWithMatchingRoot);

        let mut io = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut io, name_slice.clone());
        io.target_count = 1;
        io.flags |= DM_READONLY_FLAG;
        io.data_start = std::mem::size_of::<linux_uapi::dm_ioctl>() as u32;
        io.data_size = (std::mem::size_of::<linux_uapi::dm_ioctl>() + target_vec.len()) as u32;

        let mut io_vec = io.as_bytes().to_vec();
        io_vec.extend(target_vec);

        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_TABLE_LOAD.try_into().unwrap(), io_vec.as_ptr())
        };
        assert!(ret == 0, "dm table load ioctl failed: {:?}", std::io::Error::last_os_error());

        let mut io = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut io, name_slice);
        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_DEV_SUSPEND.try_into().unwrap(), &mut io)
        };
        assert!(ret == 0, "dm dev suspend ioctl failed: {:?}", std::io::Error::last_os_error());

        // Perform verified read
        {
            let mut dm_device =
                OpenOptions::new().read(true).open(&format!("/dev/dm-{:?}", dm_minor)).unwrap();
            let mut buf = vec![0; (target_spec.length * SECTOR_SIZE) as usize];
            dm_device.read(&mut buf).expect_err("unexpectedly passed reading dm-device");
        }
    }

    #[test_case(create_verity_target_shared_loop_device)]
    #[test_case(create_verity_target_two_loop_devices_sha256)]
    #[test_case(create_verity_target_two_loop_devices_sha512)]
    #[serial]
    fn test_dm_table_load_invalid_root_hash(
        create_verity_target: fn(
            VerityTargetState,
        ) -> (String, linux_uapi::dm_target_spec, Vec<u8>),
    ) {
        let dm_control = open_dm_control();
        let mut io = linux_uapi::dm_ioctl { ..Default::default() };

        let name = std::ffi::CString::new("test-device-invalid-root").unwrap();
        let name_slice = name
            .as_bytes_with_nul()
            .iter()
            .map(|v| *v as std::ffi::c_char)
            .collect::<Vec<std::ffi::c_char>>();
        let uuid = std::ffi::CString::new(vec![b'a'; 37]).unwrap();
        let uuid_slice = uuid
            .as_bytes_with_nul()
            .iter()
            .map(|v| *v as std::ffi::c_char)
            .collect::<Vec<std::ffi::c_char>>();

        init_io(&mut io, name_slice.clone());
        io.uuid[0..uuid_slice.len()].copy_from_slice(&uuid_slice);

        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_DEV_CREATE.try_into().unwrap(), &mut io)
        };
        assert!(ret == 0, "dm dev create ioctl failed: {:?}", std::io::Error::last_os_error());
        let _dm_device_guard = DmDeviceGuard::new(&dm_control, name_slice.clone());

        let (_, _target_spec, target_vec) =
            create_verity_target(VerityTargetState::ValidTreeWithMismatchedRoot);

        let mut io = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut io, name_slice);
        io.target_count = 1;
        io.flags |= DM_READONLY_FLAG;
        io.data_start = std::mem::size_of::<linux_uapi::dm_ioctl>() as u32;
        io.data_size = (std::mem::size_of::<linux_uapi::dm_ioctl>() + target_vec.len()) as u32;

        let mut io_vec = io.as_bytes().to_vec();
        io_vec.extend(target_vec);

        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_TABLE_LOAD.try_into().unwrap(), io_vec.as_ptr())
        };
        assert!(
            ret != 0,
            "dm table load succeeded but should have failed due to invalid root hash"
        );
        let errno = std::io::Error::last_os_error().raw_os_error().unwrap();
        assert_eq!(errno, libc::EINVAL);
    }

    #[test]
    #[serial]
    fn read_dm_device_no_active_table() {
        let dm_control = open_dm_control();
        let mut io = linux_uapi::dm_ioctl { ..Default::default() };

        let name = std::ffi::CString::new("test-device-1").unwrap();
        let name_slice = name
            .as_bytes_with_nul()
            .iter()
            .map(|v| *v as std::ffi::c_char)
            .collect::<Vec<std::ffi::c_char>>();
        let uuid = std::ffi::CString::new(vec![b'a'; 37]).unwrap();
        let uuid_slice = uuid
            .as_bytes_with_nul()
            .iter()
            .map(|v| *v as std::ffi::c_char)
            .collect::<Vec<std::ffi::c_char>>();

        init_io(&mut io, name_slice.clone());
        io.uuid[0..uuid_slice.len()].copy_from_slice(&uuid_slice);

        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_DEV_CREATE.try_into().unwrap(), &mut io)
        };
        assert!(ret == 0, "dm dev create ioctl failed: {:?}", std::io::Error::last_os_error());
        let dm_device_guard = DmDeviceGuard::new(&dm_control, name_slice.clone());
        let dm_minor = ((io.dev >> 12 & 0xffffff00) | (io.dev & 0xff)) as u32;

        let (_, target_spec, target_vec) =
            create_verity_target_two_loop_devices_sha256(VerityTargetState::Valid);

        let mut io = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut io, name_slice.clone());
        io.target_count = 1;
        io.flags |= DM_READONLY_FLAG;
        io.data_start = std::mem::size_of::<linux_uapi::dm_ioctl>() as u32;
        io.data_size = (std::mem::size_of::<linux_uapi::dm_ioctl>() + target_vec.len()) as u32;

        let mut io_vec = io.as_bytes().to_vec();
        io_vec.extend(target_vec);

        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_TABLE_LOAD.try_into().unwrap(), io_vec.as_ptr())
        };
        assert!(ret == 0, "dm table load ioctl failed: {:?}", std::io::Error::last_os_error());

        let mut io = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut io, name_slice);
        io.flags |= DM_SUSPEND_FLAG;
        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_DEV_SUSPEND.try_into().unwrap(), &mut io)
        };
        assert!(ret == 0, "dm dev suspend ioctl failed: {:?}", std::io::Error::last_os_error());
        assert_eq!(io.flags, DM_INACTIVE_PRESENT_FLAG | DM_SUSPEND_FLAG);

        // Perform verified read
        {
            let mut dm_device =
                OpenOptions::new().read(true).open(&format!("/dev/dm-{:?}", dm_minor)).unwrap();
            let mut buf = vec![0; (target_spec.length * SECTOR_SIZE) as usize];
            let bytes_read = dm_device.read(&mut buf).expect("failed to read the dm-device");
            assert_eq!(bytes_read, 0);
        }

        let io_remove = dm_device_guard.remove();
        assert_eq!(io_remove.flags, DM_UEVENT_GENERATED_FLAG | DM_INACTIVE_PRESENT_FLAG);
    }

    #[test]
    #[serial]
    fn suspend_and_resume_dm_device() {
        let dm_control = open_dm_control();
        let mut io = linux_uapi::dm_ioctl { ..Default::default() };

        let name = std::ffi::CString::new("test-device-1").unwrap();
        let name_slice = name
            .as_bytes_with_nul()
            .iter()
            .map(|v| *v as std::ffi::c_char)
            .collect::<Vec<std::ffi::c_char>>();
        let uuid = std::ffi::CString::new(vec![b'a'; 37]).unwrap();
        let uuid_slice = uuid
            .as_bytes_with_nul()
            .iter()
            .map(|v| *v as std::ffi::c_char)
            .collect::<Vec<std::ffi::c_char>>();

        init_io(&mut io, name_slice.clone());
        io.uuid[0..uuid_slice.len()].copy_from_slice(&uuid_slice);

        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_DEV_CREATE.try_into().unwrap(), &mut io)
        };
        assert!(ret == 0, "dm dev create ioctl failed: {:?}", std::io::Error::last_os_error());
        let dm_device_guard = DmDeviceGuard::new(&dm_control, name_slice.clone());

        let (_, _, target_vec) =
            create_verity_target_two_loop_devices_sha256(VerityTargetState::Valid);

        let mut io = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut io, name_slice.clone());
        io.target_count = 1;
        io.flags |= DM_READONLY_FLAG;
        io.data_start = std::mem::size_of::<linux_uapi::dm_ioctl>() as u32;
        io.data_size = (std::mem::size_of::<linux_uapi::dm_ioctl>() + target_vec.len()) as u32;

        let mut io_vec = io.as_bytes().to_vec();
        io_vec.extend(target_vec);

        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_TABLE_LOAD.try_into().unwrap(), io_vec.as_ptr())
        };
        assert!(ret == 0, "dm table load ioctl failed: {:?}", std::io::Error::last_os_error());

        // Suspend an inactive table.
        let mut io = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut io, name_slice.clone());
        io.flags |= DM_SUSPEND_FLAG;
        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_DEV_SUSPEND.try_into().unwrap(), &mut io)
        };
        assert!(ret == 0, "dm dev suspend ioctl failed: {:?}", std::io::Error::last_os_error());
        assert_eq!(io.flags, DM_INACTIVE_PRESENT_FLAG | DM_SUSPEND_FLAG);

        // Activate the table.
        let mut io = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut io, name_slice.clone());
        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_DEV_SUSPEND.try_into().unwrap(), &mut io)
        };
        assert!(ret == 0, "dm dev suspend ioctl failed: {:?}", std::io::Error::last_os_error());
        assert_eq!(io.flags, DM_ACTIVE_PRESENT_FLAG | DM_READONLY_FLAG | DM_UEVENT_GENERATED_FLAG);

        // Suspending an active table leaves it in the active table slot.
        let mut io = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut io, name_slice.clone());
        io.flags |= DM_SUSPEND_FLAG;
        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_DEV_SUSPEND.try_into().unwrap(), &mut io)
        };
        assert!(ret == 0, "dm dev suspend ioctl failed: {:?}", std::io::Error::last_os_error());
        assert_eq!(io.flags, DM_ACTIVE_PRESENT_FLAG | DM_SUSPEND_FLAG | DM_READONLY_FLAG);

        // While the first table is active and suspended, load a second table.
        let (_, _, target_vec) =
            create_verity_target_two_loop_devices_sha256(VerityTargetState::Valid);

        let mut io = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut io, name_slice.clone());
        io.target_count = 1;
        io.flags |= DM_READONLY_FLAG;
        io.data_start = std::mem::size_of::<linux_uapi::dm_ioctl>() as u32;
        io.data_size = (std::mem::size_of::<linux_uapi::dm_ioctl>() + target_vec.len()) as u32;

        let mut io_vec = io.as_bytes().to_vec();
        io_vec.extend(target_vec);

        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_TABLE_LOAD.try_into().unwrap(), io_vec.as_ptr())
        };
        assert!(ret == 0, "dm table load ioctl failed: {:?}", std::io::Error::last_os_error());
        let (io_struct_bytes, _) = io_vec.split_at(std::mem::size_of::<linux_uapi::dm_ioctl>());
        let io_struct = linux_uapi::dm_ioctl::read_from_bytes(io_struct_bytes).unwrap();
        assert_eq!(
            io_struct.flags,
            DM_INACTIVE_PRESENT_FLAG | DM_ACTIVE_PRESENT_FLAG | DM_SUSPEND_FLAG | DM_READONLY_FLAG
        );

        // The inactive table now replaces the active table.
        let mut io = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut io, name_slice);
        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_DEV_SUSPEND.try_into().unwrap(), &mut io)
        };
        assert!(ret == 0, "dm dev suspend ioctl failed: {:?}", std::io::Error::last_os_error());
        assert_eq!(io.flags, DM_ACTIVE_PRESENT_FLAG | DM_READONLY_FLAG | DM_UEVENT_GENERATED_FLAG);

        let io_remove = dm_device_guard.remove();
        assert_eq!(io_remove.flags, DM_UEVENT_GENERATED_FLAG);
    }

    #[test]
    #[serial]
    fn list_devices_buffer_full() {
        let dm_control = open_dm_control();
        let mut io = linux_uapi::dm_ioctl { ..Default::default() };

        let name = std::ffi::CString::new("test-device-1").unwrap();
        let name_slice = name
            .as_bytes_with_nul()
            .iter()
            .map(|v| *v as std::ffi::c_char)
            .collect::<Vec<std::ffi::c_char>>();
        let uuid = std::ffi::CString::new(vec![b'a'; 37]).unwrap();
        let uuid_slice = uuid
            .as_bytes_with_nul()
            .iter()
            .map(|v| *v as std::ffi::c_char)
            .collect::<Vec<std::ffi::c_char>>();

        init_io(&mut io, name_slice.clone());
        io.uuid[0..uuid_slice.len()].copy_from_slice(&uuid_slice);

        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_DEV_CREATE.try_into().unwrap(), &mut io)
        };
        assert!(ret == 0, "dm dev create ioctl failed: {:?}", std::io::Error::last_os_error());
        let _dm_device_guard = DmDeviceGuard::new(&dm_control, name_slice);

        let mut io: dm_ioctl = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut io, vec![]);
        io.data_start = std::mem::size_of::<linux_uapi::dm_ioctl>() as u32;
        // Do not create space for the name, event_nr, or flags following the dm_name_list.
        io.data_size = std::mem::size_of::<linux_uapi::dm_ioctl>() as u32
            + std::mem::size_of::<linux_uapi::dm_name_list>() as u32;
        let mut io_vec = io.as_bytes().to_vec();
        io_vec.extend(vec![0; std::mem::size_of::<linux_uapi::dm_name_list>()]);

        let ret = unsafe {
            libc::ioctl(
                dm_control.as_raw_fd(),
                DM_LIST_DEVICES.try_into().unwrap(),
                io_vec.as_ptr(),
            )
        };
        assert!(ret == 0, "dm list devices ioctl failed: {:?}", std::io::Error::last_os_error());
        let (io_struct_bytes, _) = io_vec.split_at(std::mem::size_of::<linux_uapi::dm_ioctl>());
        let io_struct = linux_uapi::dm_ioctl::read_from_bytes(io_struct_bytes).unwrap();
        assert_eq!(io_struct.flags, DM_BUFFER_FULL_FLAG);
    }

    #[test]
    #[serial]
    fn dm_list_devices() {
        let dm_control = open_dm_control();
        let mut io = linux_uapi::dm_ioctl { ..Default::default() };
        let name = std::ffi::CString::new("test-device-1").unwrap();
        let name_slice_1 = name
            .as_bytes_with_nul()
            .iter()
            .map(|v| *v as std::ffi::c_char)
            .collect::<Vec<std::ffi::c_char>>();
        let uuid = std::ffi::CString::new(vec![b'a'; 37]).unwrap();
        let uuid_slice = uuid
            .as_bytes_with_nul()
            .iter()
            .map(|v| *v as std::ffi::c_char)
            .collect::<Vec<std::ffi::c_char>>();

        init_io(&mut io, name_slice_1.clone());
        io.uuid[0..uuid_slice.len()].copy_from_slice(&uuid_slice);

        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_DEV_CREATE.try_into().unwrap(), &mut io)
        };
        assert!(ret == 0, "dm dev create ioctl failed: {:?}", std::io::Error::last_os_error());
        let _dm_device_guard_1 = DmDeviceGuard::new(&dm_control, name_slice_1);
        let dev_1 = io.dev;

        let mut io = linux_uapi::dm_ioctl { ..Default::default() };
        let name = std::ffi::CString::new("test-device-2").unwrap();
        let name_slice_2 = name
            .as_bytes_with_nul()
            .iter()
            .map(|v| *v as std::ffi::c_char)
            .collect::<Vec<std::ffi::c_char>>();
        let uuid = std::ffi::CString::new(vec![b'b'; 37]).unwrap();
        let uuid_slice = uuid
            .as_bytes_with_nul()
            .iter()
            .map(|v| *v as std::ffi::c_char)
            .collect::<Vec<std::ffi::c_char>>();

        init_io(&mut io, name_slice_2.clone());
        io.uuid[0..uuid_slice.len()].copy_from_slice(&uuid_slice);

        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_DEV_CREATE.try_into().unwrap(), &mut io)
        };
        assert!(ret == 0, "dm dev create ioctl failed: {:?}", std::io::Error::last_os_error());
        let _dm_device_guard_2 = DmDeviceGuard::new(&dm_control, name_slice_2);
        let dev_2 = io.dev;

        let mut expected_devs: HashSet<(String, u64)> = HashSet::new();
        expected_devs.insert((String::from("test-device-1"), dev_1));
        expected_devs.insert((String::from("test-device-2"), dev_2));

        let mut observed_devs: HashSet<(String, u64)> = HashSet::new();

        let mut io: dm_ioctl = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut io, vec![]);
        io.data_start = std::mem::size_of::<linux_uapi::dm_ioctl>() as u32;
        let per_device_metadata_size =
            std::mem::size_of::<linux_uapi::dm_name_list>() as u32 + DM_NAME_LEN;
        let per_device_aligned_metadata_size =
            per_device_metadata_size + (8 - per_device_metadata_size % 8);
        // 4 because Linux has 2 dm-devices already on the system.
        io.data_size = std::mem::size_of::<linux_uapi::dm_ioctl>() as u32
            + 4 * per_device_aligned_metadata_size;

        let mut io_vec = io.as_bytes().to_vec();
        io_vec.extend(vec![0; 4 * per_device_aligned_metadata_size as usize]);

        let ret = unsafe {
            libc::ioctl(
                dm_control.as_raw_fd(),
                DM_LIST_DEVICES.try_into().unwrap(),
                io_vec.as_ptr(),
            )
        };
        assert!(ret == 0, "dm list devices ioctl failed: {:?}", std::io::Error::last_os_error());

        let (io_struct_bytes, data_bytes) =
            io_vec.split_at(std::mem::size_of::<linux_uapi::dm_ioctl>());
        let io_struct = linux_uapi::dm_ioctl::read_from_bytes(io_struct_bytes).unwrap();
        let mut next = 0;
        let mut data_size = io_struct.data_size as usize
            - std::cmp::min(
                io_struct.data_size as usize,
                std::mem::size_of::<linux_uapi::dm_ioctl>(),
            );
        while data_size > 0 {
            let name_list = linux_uapi::dm_name_list::read_from_bytes(
                &data_bytes[next..next + std::mem::size_of::<linux_uapi::dm_name_list>()],
            )
            .unwrap();
            let name_list_bytes = name_list.as_bytes();
            // Based on Linux behavior -- the kernel starts writing the name of the device in the
            // padding of the dm_name_list struct.
            let name_prefix = &name_list_bytes[name_list_bytes.len() - 4..];
            let name_suffix = std::ffi::CStr::from_bytes_until_nul(
                &data_bytes[next + std::mem::size_of::<linux_uapi::dm_name_list>()..],
            )
            .unwrap()
            .to_bytes();
            let name = format!(
                "{}{}",
                String::from_utf8(name_prefix.to_vec()).unwrap(),
                String::from_utf8(name_suffix.to_vec()).unwrap()
            );
            assert!(name.len() <= DM_NAME_LEN as usize);
            if name.contains("test-device") {
                observed_devs.insert((name, name_list.dev));
            }
            data_size -= name_list.next as usize;
            if name_list.next == 0 {
                break;
            }
            next += name_list.next as usize;
        }
        assert_eq!(observed_devs, expected_devs);
    }

    #[test]
    #[serial]
    fn list_versions_buffer_full() {
        let dm_control = open_dm_control();

        let mut io: dm_ioctl = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut io, vec![]);
        io.data_start = std::mem::size_of::<linux_uapi::dm_ioctl>() as u32;
        // No space allocated for the target type following the dm_target_versions struct.
        io.data_size = std::mem::size_of::<linux_uapi::dm_ioctl>() as u32
            + std::mem::size_of::<linux_uapi::dm_target_versions>() as u32;

        let mut io_vec = io.as_bytes().to_vec();
        io_vec.extend(vec![0; std::mem::size_of::<linux_uapi::dm_target_versions>()]);

        let ret = unsafe {
            libc::ioctl(
                dm_control.as_raw_fd(),
                DM_LIST_VERSIONS.try_into().unwrap(),
                io_vec.as_ptr(),
            )
        };
        assert!(ret == 0, "dm list versions ioctl failed: {:?}", std::io::Error::last_os_error());
        let (io_struct_bytes, _) = io_vec.split_at(std::mem::size_of::<linux_uapi::dm_ioctl>());
        let io_struct = linux_uapi::dm_ioctl::read_from_bytes(io_struct_bytes).unwrap();
        assert_eq!(io_struct.flags, DM_BUFFER_FULL_FLAG);
    }

    #[test]
    #[serial]
    fn dm_list_versions() {
        let dm_control = open_dm_control();

        let mut observed_devs: HashSet<(String, [u32; 3])> = HashSet::new();

        let ioctl_size = std::mem::size_of::<linux_uapi::dm_ioctl>() as u32;
        let mut overflow_io: dm_ioctl = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut overflow_io, vec![]);
        overflow_io.data_start = ioctl_size;
        overflow_io.data_size = DM_IOCTL_DATA_SIZE_MIN;
        let mut overflow_buf = vec![0u8; ioctl_size as usize];
        overflow_buf.copy_from_slice(overflow_io.as_bytes());
        let overflow_ret = unsafe {
            libc::ioctl(
                dm_control.as_raw_fd(),
                DM_LIST_VERSIONS.try_into().unwrap(),
                overflow_buf.as_mut_ptr(),
            )
        };
        assert_eq!(
            overflow_ret,
            0,
            "dm list versions overflow failed: {:?}",
            std::io::Error::last_os_error()
        );
        let full_io = linux_uapi::dm_ioctl::read_from_bytes(&overflow_buf).unwrap();
        assert_ne!(full_io.flags & DM_BUFFER_FULL_FLAG, 0);
        assert_eq!(full_io.data_size, DM_IOCTL_DATA_SIZE_MIN);

        let mut io: dm_ioctl = full_io;
        let per_device_metadata_size =
            std::mem::size_of::<linux_uapi::dm_target_versions>() as u32 + DM_MAX_TYPE_NAME;
        let per_device_aligned_metadata_size =
            per_device_metadata_size + (8 - per_device_metadata_size % 8);
        // 4 because Linux returns versions for 4 different target types.
        io.data_size = ioctl_size + 4 * per_device_aligned_metadata_size;

        let mut io_vec = io.as_bytes().to_vec();
        io_vec.extend(vec![0; 4 * per_device_aligned_metadata_size as usize]);

        let ret = unsafe {
            libc::ioctl(
                dm_control.as_raw_fd(),
                DM_LIST_VERSIONS.try_into().unwrap(),
                io_vec.as_ptr(),
            )
        };
        assert!(ret == 0, "dm list versions ioctl failed: {:?}", std::io::Error::last_os_error());
        let (io_struct_bytes, data_bytes) =
            io_vec.split_at(std::mem::size_of::<linux_uapi::dm_ioctl>());
        let io_struct = linux_uapi::dm_ioctl::read_from_bytes(io_struct_bytes).unwrap();
        assert_eq!(io_struct.flags & DM_BUFFER_FULL_FLAG, 0);
        assert_eq!(io_struct.data_start, ioctl_size);
        let mut next = 0;
        let mut data_size = io_struct.data_size as usize
            - std::cmp::min(
                io_struct.data_size as usize,
                std::mem::size_of::<linux_uapi::dm_ioctl>(),
            );
        while data_size > 0 {
            let target_versions = linux_uapi::dm_target_versions::read_from_bytes(
                &data_bytes[next..next + std::mem::size_of::<linux_uapi::dm_target_versions>()],
            )
            .unwrap();
            let name_cstr = std::ffi::CStr::from_bytes_until_nul(
                &data_bytes[next + std::mem::size_of::<linux_uapi::dm_target_versions>()..],
            )
            .unwrap()
            .to_bytes();
            let name = String::from_utf8(name_cstr.to_vec()).unwrap();
            assert!(name.len() <= DM_MAX_TYPE_NAME as usize);
            observed_devs.insert((name, target_versions.version));
            data_size -= target_versions.next as usize;
            if target_versions.next == 0 {
                break;
            }
            next += target_versions.next as usize;
        }
        assert!(observed_devs.contains(&(
            String::from("verity"),
            [DM_VERITY_VERSION_MAJOR, DM_VERITY_VERSION_MINOR, DM_VERITY_VERSION_PATCHLEVEL],
        )));
    }

    #[test]
    #[serial]
    fn dm_table_status_buffer_full() {
        let dm_control = open_dm_control();
        let mut io = linux_uapi::dm_ioctl { ..Default::default() };

        let name = std::ffi::CString::new("test-device-1").unwrap();
        let name_slice = name
            .as_bytes_with_nul()
            .iter()
            .map(|v| *v as std::ffi::c_char)
            .collect::<Vec<std::ffi::c_char>>();
        let uuid = std::ffi::CString::new(vec![b'a'; 37]).unwrap();
        let uuid_slice = uuid
            .as_bytes_with_nul()
            .iter()
            .map(|v| *v as std::ffi::c_char)
            .collect::<Vec<std::ffi::c_char>>();

        init_io(&mut io, name_slice.clone());
        io.uuid[0..uuid_slice.len()].copy_from_slice(&uuid_slice);

        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_DEV_CREATE.try_into().unwrap(), &mut io)
        };
        assert!(ret == 0, "dm dev create ioctl failed: {:?}", std::io::Error::last_os_error());
        let _dm_device_guard = DmDeviceGuard::new(&dm_control, name_slice.clone());

        let (_, _, target_vec) =
            create_verity_target_two_loop_devices_sha256(VerityTargetState::Valid);

        let mut io = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut io, name_slice.clone());
        io.target_count = 1;
        io.flags |= DM_READONLY_FLAG;
        io.data_start = std::mem::size_of::<linux_uapi::dm_ioctl>() as u32;
        io.data_size = (std::mem::size_of::<linux_uapi::dm_ioctl>() + target_vec.len()) as u32;

        let mut io_vec = io.as_bytes().to_vec();
        io_vec.extend(target_vec);

        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_TABLE_LOAD.try_into().unwrap(), io_vec.as_ptr())
        };
        assert!(ret == 0, "dm table load ioctl failed: {:?}", std::io::Error::last_os_error());

        let mut io = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut io, name_slice.clone());
        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_DEV_SUSPEND.try_into().unwrap(), &mut io)
        };
        assert!(ret == 0, "dm dev resume ioctl failed: {:?}", std::io::Error::last_os_error());

        let mut io: dm_ioctl = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut io, name_slice);
        io.data_start = std::mem::size_of::<linux_uapi::dm_ioctl>() as u32;
        // No space for the status string following the dm_target_spec struct.
        io.data_size = std::mem::size_of::<linux_uapi::dm_ioctl>() as u32
            + std::mem::size_of::<linux_uapi::dm_target_spec>() as u32;
        let mut io_vec = io.as_bytes().to_vec();
        io_vec.extend(vec![0; std::mem::size_of::<linux_uapi::dm_target_spec>() as usize]);

        let ret = unsafe {
            libc::ioctl(
                dm_control.as_raw_fd(),
                DM_TABLE_STATUS.try_into().unwrap(),
                io_vec.as_ptr(),
            )
        };
        assert!(ret == 0, "dm table status ioctl failed: {:?}", std::io::Error::last_os_error());

        let (io_struct_bytes, _) = io_vec.split_at(std::mem::size_of::<linux_uapi::dm_ioctl>());
        let io_struct = linux_uapi::dm_ioctl::read_from_bytes(io_struct_bytes).unwrap();
        assert_eq!(
            io_struct.flags,
            DM_BUFFER_FULL_FLAG | DM_ACTIVE_PRESENT_FLAG | DM_READONLY_FLAG
        );
    }

    #[test]
    #[serial]
    fn dm_table_status_no_active_table() {
        let dm_control = open_dm_control();
        let mut io = linux_uapi::dm_ioctl { ..Default::default() };

        let name = std::ffi::CString::new("test-device-1").unwrap();
        let name_slice = name
            .as_bytes_with_nul()
            .iter()
            .map(|v| *v as std::ffi::c_char)
            .collect::<Vec<std::ffi::c_char>>();
        let uuid = std::ffi::CString::new(vec![b'a'; 37]).unwrap();
        let uuid_slice = uuid
            .as_bytes_with_nul()
            .iter()
            .map(|v| *v as std::ffi::c_char)
            .collect::<Vec<std::ffi::c_char>>();

        init_io(&mut io, name_slice.clone());
        io.uuid[0..uuid_slice.len()].copy_from_slice(&uuid_slice);

        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_DEV_CREATE.try_into().unwrap(), &mut io)
        };
        assert!(ret == 0, "dm dev create ioctl failed: {:?}", std::io::Error::last_os_error());
        let _dm_device_guard = DmDeviceGuard::new(&dm_control, name_slice.clone());

        let (_, _, target_vec) =
            create_verity_target_two_loop_devices_sha256(VerityTargetState::Valid);

        let mut io = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut io, name_slice.clone());
        io.target_count = 1;
        io.flags |= DM_READONLY_FLAG;
        io.data_start = std::mem::size_of::<linux_uapi::dm_ioctl>() as u32;
        io.data_size = (std::mem::size_of::<linux_uapi::dm_ioctl>() + target_vec.len()) as u32;

        let mut io_vec = io.as_bytes().to_vec();
        io_vec.extend(target_vec);

        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_TABLE_LOAD.try_into().unwrap(), io_vec.as_ptr())
        };
        assert!(ret == 0, "dm table load ioctl failed: {:?}", std::io::Error::last_os_error());

        let mut io: dm_ioctl = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut io, name_slice);
        io.data_start = std::mem::size_of::<linux_uapi::dm_ioctl>() as u32;
        io.data_size = std::mem::size_of::<linux_uapi::dm_ioctl>() as u32
            + 2 * std::mem::size_of::<linux_uapi::dm_target_spec>() as u32;
        let mut io_vec = io.as_bytes().to_vec();
        io_vec.extend(vec![0; 2 * std::mem::size_of::<linux_uapi::dm_target_spec>() as usize]);

        let ret = unsafe {
            libc::ioctl(
                dm_control.as_raw_fd(),
                DM_TABLE_STATUS.try_into().unwrap(),
                io_vec.as_ptr(),
            )
        };
        assert!(ret == 0, "dm table status ioctl failed: {:?}", std::io::Error::last_os_error());
        // DM_TABLE_STATUS will return no target metadata if there is no active table.
        let (io_struct_bytes, _) = io_vec.split_at(std::mem::size_of::<linux_uapi::dm_ioctl>());
        let io_struct = linux_uapi::dm_ioctl::read_from_bytes(io_struct_bytes).unwrap();
        assert_eq!(io_struct.data_size, 305);
        assert_eq!(io_struct.data_start, std::mem::size_of::<linux_uapi::dm_ioctl>() as u32);
        assert_eq!(io_struct.flags, DM_INACTIVE_PRESENT_FLAG);
    }

    #[test_case(create_verity_target_shared_loop_device)]
    #[test_case(create_verity_target_two_loop_devices_sha256)]
    #[test_case(create_verity_target_two_loop_devices_sha512)]
    #[serial]
    fn dm_table_status_corrupt(
        create_verity_target: fn(
            VerityTargetState,
        ) -> (String, linux_uapi::dm_target_spec, Vec<u8>),
    ) {
        let dm_control = open_dm_control();
        let mut io = linux_uapi::dm_ioctl { ..Default::default() };

        let name = std::ffi::CString::new("test-device-1").unwrap();
        let name_slice = name
            .as_bytes_with_nul()
            .iter()
            .map(|v| *v as std::ffi::c_char)
            .collect::<Vec<std::ffi::c_char>>();
        let uuid = std::ffi::CString::new(vec![b'a'; 37]).unwrap();
        let uuid_slice = uuid
            .as_bytes_with_nul()
            .iter()
            .map(|v| *v as std::ffi::c_char)
            .collect::<Vec<std::ffi::c_char>>();

        init_io(&mut io, name_slice.clone());
        io.uuid[0..uuid_slice.len()].copy_from_slice(&uuid_slice);

        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_DEV_CREATE.try_into().unwrap(), &mut io)
        };
        assert!(ret == 0, "dm dev create ioctl failed: {:?}", std::io::Error::last_os_error());
        let _dm_device_guard = DmDeviceGuard::new(&dm_control, name_slice.clone());
        let dm_minor = ((io.dev >> 12 & 0xffffff00) | (io.dev & 0xff)) as u32;

        let (_, target_spec, target_vec) =
            create_verity_target(VerityTargetState::CorruptedTreeWithMatchingRoot);

        let mut io = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut io, name_slice.clone());
        io.target_count = 1;
        io.flags |= DM_READONLY_FLAG;
        io.data_start = std::mem::size_of::<linux_uapi::dm_ioctl>() as u32;
        io.data_size = (std::mem::size_of::<linux_uapi::dm_ioctl>() + target_vec.len()) as u32;

        let mut io_vec = io.as_bytes().to_vec();
        io_vec.extend(target_vec);

        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_TABLE_LOAD.try_into().unwrap(), io_vec.as_ptr())
        };
        assert!(ret == 0, "dm table load ioctl failed: {:?}", std::io::Error::last_os_error());

        let mut io = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut io, name_slice.clone());
        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_DEV_SUSPEND.try_into().unwrap(), &mut io)
        };
        assert!(ret == 0, "dm dev resume ioctl failed: {:?}", std::io::Error::last_os_error());

        // Ensure read of corrupted device fails.
        {
            let mut dm_device =
                OpenOptions::new().read(true).open(&format!("/dev/dm-{:?}", dm_minor)).unwrap();
            let mut buf = vec![0; (target_spec.length * SECTOR_SIZE) as usize];
            let _bytes_read =
                dm_device.read(&mut buf).expect_err("succeeded to read the corrupt dm-device");
        }

        let mut observed_table_statuses: HashSet<(u64, u64, i32, String, Option<String>)> =
            HashSet::new();

        let mut io: dm_ioctl = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut io, name_slice);
        io.data_start = std::mem::size_of::<linux_uapi::dm_ioctl>() as u32;
        io.data_size = std::mem::size_of::<linux_uapi::dm_ioctl>() as u32
            + 2 * std::mem::size_of::<linux_uapi::dm_target_spec>() as u32;
        let mut io_vec = io.as_bytes().to_vec();
        io_vec.extend(vec![0; 2 * std::mem::size_of::<linux_uapi::dm_target_spec>() as usize]);

        let ret = unsafe {
            libc::ioctl(
                dm_control.as_raw_fd(),
                DM_TABLE_STATUS.try_into().unwrap(),
                io_vec.as_ptr(),
            )
        };
        assert!(ret == 0, "dm table status ioctl failed: {:?}", std::io::Error::last_os_error());

        let (io_struct_bytes, rest) = io_vec.split_at(std::mem::size_of::<linux_uapi::dm_ioctl>());
        let io_struct = linux_uapi::dm_ioctl::read_from_bytes(io_struct_bytes).unwrap();
        let mut next = 0;
        let mut data_size = io_struct.data_size as usize
            - std::cmp::min(
                io_struct.data_size as usize,
                std::mem::size_of::<linux_uapi::dm_ioctl>(),
            );
        while data_size > 0 {
            let target_specs = linux_uapi::dm_target_spec::read_from_bytes(
                &rest[next..next + std::mem::size_of::<linux_uapi::dm_target_spec>()],
            )
            .unwrap();
            let data = if target_specs.next as usize
                > next + std::mem::size_of::<linux_uapi::dm_target_spec>()
            {
                let data_c_str = std::ffi::CStr::from_bytes_until_nul(
                    &rest[next + std::mem::size_of::<linux_uapi::dm_target_spec>()
                        ..target_specs.next as usize],
                )
                .unwrap()
                .to_bytes();
                Some(String::from_utf8(data_c_str.to_vec()).unwrap())
            } else {
                None
            };
            let target_type =
                target_specs.target_type.iter().map(|v| *v as u8).collect::<Vec<u8>>();
            let target_type_c_str = std::ffi::CStr::from_bytes_until_nul(target_type.as_bytes())
                .unwrap()
                .to_bytes()
                .to_vec();
            observed_table_statuses.insert((
                target_specs.sector_start,
                target_specs.length,
                target_specs.status,
                String::from_utf8(target_type_c_str).unwrap(),
                data,
            ));
            if target_specs.next as usize - next > data_size {
                break;
            }
            data_size -= target_specs.next as usize - next;
            next = target_specs.next as usize;
        }
        assert!(observed_table_statuses.contains(&(
            target_spec.sector_start,
            target_spec.length,
            target_spec.status,
            String::from("verity"),
            Some(String::from("C")),
        )));
    }

    #[test]
    #[serial]
    fn dm_table_status_valid() {
        let dm_control = open_dm_control();
        let mut io = linux_uapi::dm_ioctl { ..Default::default() };

        let name = std::ffi::CString::new("test-device-1").unwrap();
        let name_slice = name
            .as_bytes_with_nul()
            .iter()
            .map(|v| *v as std::ffi::c_char)
            .collect::<Vec<std::ffi::c_char>>();
        let uuid = std::ffi::CString::new(vec![b'a'; 37]).unwrap();
        let uuid_slice = uuid
            .as_bytes_with_nul()
            .iter()
            .map(|v| *v as std::ffi::c_char)
            .collect::<Vec<std::ffi::c_char>>();

        init_io(&mut io, name_slice.clone());
        io.uuid[0..uuid_slice.len()].copy_from_slice(&uuid_slice);

        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_DEV_CREATE.try_into().unwrap(), &mut io)
        };
        assert!(ret == 0, "dm dev create ioctl failed: {:?}", std::io::Error::last_os_error());
        let _dm_device_guard = DmDeviceGuard::new(&dm_control, name_slice.clone());

        let (_, target_spec, target_vec) =
            create_verity_target_two_loop_devices_sha256(VerityTargetState::Valid);

        let mut io = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut io, name_slice.clone());
        io.target_count = 1;
        io.flags |= DM_READONLY_FLAG;
        io.data_start = std::mem::size_of::<linux_uapi::dm_ioctl>() as u32;
        io.data_size = (std::mem::size_of::<linux_uapi::dm_ioctl>() + target_vec.len()) as u32;

        let mut io_vec = io.as_bytes().to_vec();
        io_vec.extend(target_vec);

        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_TABLE_LOAD.try_into().unwrap(), io_vec.as_ptr())
        };
        assert!(ret == 0, "dm table load ioctl failed: {:?}", std::io::Error::last_os_error());

        let mut io = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut io, name_slice.clone());
        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_DEV_SUSPEND.try_into().unwrap(), &mut io)
        };
        assert!(ret == 0, "dm dev resume ioctl failed: {:?}", std::io::Error::last_os_error());

        let mut observed_table_statuses: HashSet<(u64, u64, i32, String, Option<String>)> =
            HashSet::new();

        let mut io: dm_ioctl = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut io, name_slice);
        io.data_start = std::mem::size_of::<linux_uapi::dm_ioctl>() as u32;
        io.data_size = std::mem::size_of::<linux_uapi::dm_ioctl>() as u32
            + 2 * std::mem::size_of::<linux_uapi::dm_target_spec>() as u32;
        let mut io_vec = io.as_bytes().to_vec();
        io_vec.extend(vec![0; 2 * std::mem::size_of::<linux_uapi::dm_target_spec>() as usize]);

        let ret = unsafe {
            libc::ioctl(
                dm_control.as_raw_fd(),
                DM_TABLE_STATUS.try_into().unwrap(),
                io_vec.as_ptr(),
            )
        };
        assert!(ret == 0, "dm table status ioctl failed: {:?}", std::io::Error::last_os_error());

        let (io_struct_bytes, rest) = io_vec.split_at(std::mem::size_of::<linux_uapi::dm_ioctl>());
        let io_struct = linux_uapi::dm_ioctl::read_from_bytes(io_struct_bytes).unwrap();
        let mut next = 0;
        let mut data_size = io_struct.data_size as usize
            - std::cmp::min(
                io_struct.data_size as usize,
                std::mem::size_of::<linux_uapi::dm_ioctl>(),
            );
        while data_size > 0 {
            let target_specs = linux_uapi::dm_target_spec::read_from_bytes(
                &rest[next..next + std::mem::size_of::<linux_uapi::dm_target_spec>()],
            )
            .unwrap();
            let data = if target_specs.next as usize
                > next + std::mem::size_of::<linux_uapi::dm_target_spec>()
            {
                let data_c_str = std::ffi::CStr::from_bytes_until_nul(
                    &rest[next + std::mem::size_of::<linux_uapi::dm_target_spec>()
                        ..target_specs.next as usize],
                )
                .unwrap()
                .to_bytes();
                Some(String::from_utf8(data_c_str.to_vec()).unwrap())
            } else {
                None
            };
            let target_type =
                target_specs.target_type.iter().map(|v| *v as u8).collect::<Vec<u8>>();
            let target_type_c_str = std::ffi::CStr::from_bytes_until_nul(target_type.as_bytes())
                .unwrap()
                .to_bytes()
                .to_vec();
            observed_table_statuses.insert((
                target_specs.sector_start,
                target_specs.length,
                target_specs.status,
                String::from_utf8(target_type_c_str).unwrap(),
                data,
            ));
            if target_specs.next as usize - next > data_size {
                break;
            }
            data_size -= target_specs.next as usize - next;
            next = target_specs.next as usize;
        }
        assert!(observed_table_statuses.contains(&(
            target_spec.sector_start,
            target_spec.length,
            target_spec.status,
            String::from("verity"),
            Some(String::from("V")),
        )));
    }

    #[test]
    #[serial]
    fn dm_table_status_flag() {
        let dm_control = open_dm_control();
        let mut io = linux_uapi::dm_ioctl { ..Default::default() };

        let name = std::ffi::CString::new("test-device-1").unwrap();
        let name_slice = name
            .as_bytes_with_nul()
            .iter()
            .map(|v| *v as std::ffi::c_char)
            .collect::<Vec<std::ffi::c_char>>();
        let uuid = std::ffi::CString::new(vec![b'a'; 37]).unwrap();
        let uuid_slice = uuid
            .as_bytes_with_nul()
            .iter()
            .map(|v| *v as std::ffi::c_char)
            .collect::<Vec<std::ffi::c_char>>();

        init_io(&mut io, name_slice.clone());
        io.uuid[0..uuid_slice.len()].copy_from_slice(&uuid_slice);

        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_DEV_CREATE.try_into().unwrap(), &mut io)
        };
        assert!(ret == 0, "dm dev create ioctl failed: {:?}", std::io::Error::last_os_error());
        let _dm_device_guard = DmDeviceGuard::new(&dm_control, name_slice.clone());

        let (param_str, target_spec, target_vec) =
            create_verity_target_two_loop_devices_sha256(VerityTargetState::Valid);

        let mut io = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut io, name_slice.clone());
        io.target_count = 1;
        io.flags |= DM_READONLY_FLAG;
        io.data_start = std::mem::size_of::<linux_uapi::dm_ioctl>() as u32;
        io.data_size = (std::mem::size_of::<linux_uapi::dm_ioctl>() + target_vec.len()) as u32;

        let mut io_vec = io.as_bytes().to_vec();
        io_vec.extend(target_vec);

        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_TABLE_LOAD.try_into().unwrap(), io_vec.as_ptr())
        };
        assert!(ret == 0, "dm table load ioctl failed: {:?}", std::io::Error::last_os_error());

        let mut io = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut io, name_slice.clone());
        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_DEV_SUSPEND.try_into().unwrap(), &mut io)
        };
        assert!(ret == 0, "dm dev resume ioctl failed: {:?}", std::io::Error::last_os_error());

        let mut observed_table_statuses: HashSet<(u64, u64, i32, String, Option<String>)> =
            HashSet::new();

        let mut io: dm_ioctl = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut io, name_slice);
        io.data_start = std::mem::size_of::<linux_uapi::dm_ioctl>() as u32;
        io.data_size = std::mem::size_of::<linux_uapi::dm_ioctl>() as u32
            + 2 * (std::mem::size_of::<linux_uapi::dm_target_spec>() + param_str.len() + 1) as u32;
        io.flags |= DM_STATUS_TABLE_FLAG;
        let mut io_vec = io.as_bytes().to_vec();
        io_vec.extend(vec![
            0;
            2 * (std::mem::size_of::<linux_uapi::dm_target_spec>()
                + param_str.len()
                + 1)
        ]);

        let ret = unsafe {
            libc::ioctl(
                dm_control.as_raw_fd(),
                DM_TABLE_STATUS.try_into().unwrap(),
                io_vec.as_ptr(),
            )
        };
        assert!(ret == 0, "dm table status ioctl failed: {:?}", std::io::Error::last_os_error());

        let (io_struct_bytes, rest) = io_vec.split_at(std::mem::size_of::<linux_uapi::dm_ioctl>());
        let io_struct = linux_uapi::dm_ioctl::read_from_bytes(io_struct_bytes).unwrap();
        let mut next = 0;
        let mut data_size = io_struct.data_size as usize
            - std::cmp::min(
                io_struct.data_size as usize,
                std::mem::size_of::<linux_uapi::dm_ioctl>(),
            );
        while data_size > 0 {
            let target_specs = linux_uapi::dm_target_spec::read_from_bytes(
                &rest[next..next + std::mem::size_of::<linux_uapi::dm_target_spec>()],
            )
            .unwrap();
            let data = if target_specs.next as usize
                > next + std::mem::size_of::<linux_uapi::dm_target_spec>()
            {
                let data_c_str = std::ffi::CStr::from_bytes_until_nul(
                    &rest[next + std::mem::size_of::<linux_uapi::dm_target_spec>()
                        ..target_specs.next as usize],
                )
                .unwrap()
                .to_bytes();
                Some(String::from_utf8(data_c_str.to_vec()).unwrap())
            } else {
                None
            };
            let target_type =
                target_specs.target_type.iter().map(|v| *v as u8).collect::<Vec<u8>>();
            let target_type_c_str = std::ffi::CStr::from_bytes_until_nul(target_type.as_bytes())
                .unwrap()
                .to_bytes()
                .to_vec();
            observed_table_statuses.insert((
                target_specs.sector_start,
                target_specs.length,
                target_specs.status,
                String::from_utf8(target_type_c_str).unwrap(),
                data,
            ));
            if target_specs.next as usize - next > data_size {
                break;
            }
            data_size -= target_specs.next as usize - next;
            next = target_specs.next as usize;
        }
        assert!(observed_table_statuses.contains(&(
            target_spec.sector_start,
            target_spec.length,
            target_spec.status,
            String::from("verity"),
            Some(param_str),
        )));
    }

    fn make_c_name(name: &str) -> Vec<std::ffi::c_char> {
        std::ffi::CString::new(name)
            .unwrap()
            .as_bytes_with_nul()
            .iter()
            .map(|&b| b as std::ffi::c_char)
            .collect()
    }

    fn create_dm_device_with_name<'a>(
        dm_control: &'a std::fs::File,
        name: &str,
    ) -> (Vec<std::ffi::c_char>, DmDeviceGuard<'a>) {
        let name_slice = make_c_name(name);
        let mut io = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut io, name_slice.clone());
        // SAFETY: `dm_control` is a valid open file descriptor and `io` is an initialized
        // `dm_ioctl` struct.
        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_DEV_CREATE.try_into().unwrap(), &mut io)
        };
        assert_eq!(
            ret,
            0,
            "DM_DEV_CREATE failed for {name}: {:?}",
            std::io::Error::last_os_error()
        );
        let guard = DmDeviceGuard::new(dm_control, name_slice.clone());
        (name_slice, guard)
    }

    fn build_target_payload(
        sector_start: u64,
        length: u64,
        target_type: &str,
        params: &str,
        next_override: Option<u32>,
    ) -> Vec<u8> {
        let param_bytes = std::ffi::CString::new(params).unwrap().into_bytes_with_nul();
        let spec_size = std::mem::size_of::<linux_uapi::dm_target_spec>();
        let aligned_len = (spec_size + param_bytes.len()).next_multiple_of(8);

        let mut target_spec = linux_uapi::dm_target_spec {
            sector_start,
            length,
            status: 0,
            next: next_override.unwrap_or(aligned_len as u32),
            ..Default::default()
        };
        for (dst, &src) in target_spec.target_type.iter_mut().zip(target_type.as_bytes().iter()) {
            *dst = src as std::ffi::c_char;
        }

        let mut payload = target_spec.as_bytes().to_vec();
        payload.extend_from_slice(&param_bytes);
        payload.resize(aligned_len, 0);
        payload
    }

    struct ConfiguredLoopDevice {
        file: std::fs::File,
        _backing_file: std::fs::File,
        minor: i32,
    }

    impl ConfiguredLoopDevice {
        fn with_file(backing_file: std::fs::File) -> Self {
            let loop_control_device =
                OpenOptions::new().read(true).write(true).open("/dev/loop-control").unwrap();
            // SAFETY: `loop_control_device` is a valid open `/dev/loop-control` file descriptor.
            let minor = unsafe {
                libc::ioctl(loop_control_device.as_raw_fd(), LOOP_CTL_GET_FREE.try_into().unwrap())
            };
            assert!(
                minor >= 0,
                "loop ctl get free ioctl failed: {:?}",
                std::io::Error::last_os_error()
            );
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&format!("/dev/loop{minor}"))
                .unwrap();
            let config = linux_uapi::loop_config {
                fd: backing_file.as_raw_fd() as u32,
                block_size: 4096,
                ..Default::default()
            };
            // SAFETY: `file` is a valid loop device file descriptor and `config` is initialized.
            let ret = unsafe {
                libc::ioctl(file.as_raw_fd(), LOOP_CONFIGURE.try_into().unwrap(), &config)
            };
            assert_eq!(
                ret,
                0,
                "loop configure ioctl failed: {:?}",
                std::io::Error::last_os_error()
            );
            Self { file, _backing_file: backing_file, minor }
        }

        fn with_image(image_path: &str) -> Self {
            let backing_file = OpenOptions::new().read(true).open(image_path).unwrap();
            Self::with_file(backing_file)
        }

        fn with_bytes(bytes: &[u8]) -> Self {
            static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "dm_verity_test_{}_{}.img",
                std::process::id(),
                id
            ));
            let mut backing_file =
                OpenOptions::new().read(true).write(true).create_new(true).open(&path).unwrap();
            let _ = std::fs::remove_file(&path);
            backing_file.write_all(bytes).unwrap();
            backing_file.seek(SeekFrom::Start(0)).unwrap();
            Self::with_file(backing_file)
        }

        fn dev_str(&self) -> String {
            format!("{LOOP_MAJOR}:{}", self.minor)
        }
    }

    fn build_sha256_merkle_tree(data: &[u8], block_size: usize, salt: &[u8]) -> (Vec<u8>, String) {
        assert!(data.len() > block_size && data.len().is_multiple_of(block_size));
        let hash_block = |block: &[u8]| -> [u8; 32] {
            let mut hasher = Sha256::new();
            hasher.update(salt);
            hasher.update(block);
            hasher.finalize().into()
        };
        let hash_level = |input: &[u8]| -> Vec<u8> {
            let mut level = Vec::new();
            for chunk in input.chunks(block_size) {
                level.extend_from_slice(&hash_block(chunk));
            }
            let padded_len = level.len().next_multiple_of(block_size);
            level.resize(padded_len, 0);
            level
        };

        let mut levels = vec![hash_level(data)];
        while levels.last().unwrap().len() > block_size {
            levels.push(hash_level(levels.last().unwrap()));
        }

        let root_hash = hash_block(levels.last().unwrap());
        let mut tree = Vec::new();
        for level in levels.iter().rev() {
            tree.extend_from_slice(level);
        }
        (tree, hex::encode(root_hash))
    }

    impl Drop for ConfiguredLoopDevice {
        fn drop(&mut self) {
            // SAFETY: `self.file` is a valid open loop device file descriptor.
            unsafe {
                libc::ioctl(self.file.as_raw_fd(), LOOP_CLR_FD.try_into().unwrap());
            }
        }
    }

    fn build_table_load_buf(
        name: &[std::ffi::c_char],
        flags: u32,
        target_count: u32,
        data_start: u32,
        data_size_override: Option<u32>,
        payload: &[u8],
    ) -> Vec<u8> {
        let ioctl_size = std::mem::size_of::<linux_uapi::dm_ioctl>();
        let payload_offset = std::cmp::max(data_start as usize, ioctl_size);
        let default_data_size = payload_offset + payload.len();

        let mut io = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut io, name.to_vec());
        io.flags = flags;
        io.target_count = target_count;
        io.data_start = data_start;
        io.data_size = data_size_override.unwrap_or(default_data_size as u32);

        let mut buf = vec![0u8; default_data_size];
        buf[..ioctl_size].copy_from_slice(io.as_bytes());
        if !payload.is_empty() {
            buf[payload_offset..payload_offset + payload.len()].copy_from_slice(payload);
        }
        buf
    }

    fn dm_table_load(dm_control: &std::fs::File, buf: &mut [u8]) -> Result<(), i32> {
        // SAFETY: `dm_control` is a valid open file descriptor and `buf` holds at least one
        // `dm_ioctl` struct plus any declared inline payload.
        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_TABLE_LOAD.try_into().unwrap(), buf.as_mut_ptr())
        };
        if ret == 0 { Ok(()) } else { Err(std::io::Error::last_os_error().raw_os_error().unwrap()) }
    }

    fn dm_dev_status_by_name(dm_control: &std::fs::File, name: &[std::ffi::c_char]) -> dm_ioctl {
        let mut io = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut io, name.to_vec());
        // SAFETY: `dm_control` is a valid open file descriptor and `io` is an initialized
        // `dm_ioctl` struct.
        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_DEV_STATUS.try_into().unwrap(), &mut io)
        };
        assert_eq!(ret, 0, "DM_DEV_STATUS failed: {:?}", std::io::Error::last_os_error());
        io
    }

    fn read_root_hash_sha256() -> String {
        let mut root_hash_file =
            OpenOptions::new().read(true).open("data/root_hash_sha256.txt").unwrap();
        let mut root_hash = String::new();
        root_hash_file.read_to_string(&mut root_hash).expect("failed to read the root_hash");
        root_hash.trim().to_string()
    }

    #[test]
    #[serial]
    fn dm_table_load_empty_and_error_targets() {
        let dm_control = open_dm_control();
        let (name, _guard) = create_dm_device_with_name(&dm_control, "dm-test-empty-and-error");
        let ioctl_size = std::mem::size_of::<linux_uapi::dm_ioctl>() as u32;

        // Loading an empty table (target_count == 0) is rejected with EINVAL (with non-empty
        // payload so header size bounds do not short-circuit before the zero-target check).
        let empty_table_payload = build_target_payload(0, 8, "error", "", None);
        let mut empty_buf =
            build_table_load_buf(&name, 0, 0, ioctl_size, None, &empty_table_payload);
        assert_eq!(dm_table_load(&dm_control, &mut empty_buf), Err(libc::EINVAL));

        // Loading a single "error" target succeeds with flags = 0 or DM_READONLY_FLAG, aligned
        // next, an aligned data_start larger than the header, target.next == 0, arbitrary
        // target.next values (ignored on the final target), and sector lengths up to u64::MAX.
        let max_valid_sectors = (i64::MAX as u64) / SECTOR_SIZE;
        for (label, length, flags, next_override, data_start) in [
            ("aligned_next_rw", 8u64, 0u32, None, ioctl_size),
            ("aligned_next", 8u64, DM_READONLY_FLAG, None, ioctl_size),
            ("aligned_offset_data_start", 8u64, DM_READONLY_FLAG, None, ioctl_size + 8),
            ("zero_next", 8u64, DM_READONLY_FLAG, Some(0), ioctl_size),
            ("small_unaligned_next", 8u64, DM_READONLY_FLAG, Some(1), ioctl_size),
            ("small_aligned_next", 8u64, DM_READONLY_FLAG, Some(8), ioctl_size),
            ("oversized_next", 8u64, DM_READONLY_FLAG, Some(4096), ioctl_size),
            ("max_valid_sector_length", max_valid_sectors, DM_READONLY_FLAG, None, ioctl_size),
            ("above_max_valid_sectors", max_valid_sectors + 1, DM_READONLY_FLAG, None, ioctl_size),
            ("u64_max", u64::MAX, DM_READONLY_FLAG, None, ioctl_size),
        ] {
            let payload = build_target_payload(0, length, "error", "", next_override);
            let mut buf = build_table_load_buf(&name, flags, 1, data_start, None, &payload);
            assert_eq!(dm_table_load(&dm_control, &mut buf), Ok(()), "failed for {label}");
            let loaded_io =
                linux_uapi::dm_ioctl::read_from_bytes(&buf[..ioctl_size as usize]).unwrap();
            assert_eq!(loaded_io.flags, DM_INACTIVE_PRESENT_FLAG, "failed for {label}");
            assert_eq!(loaded_io.target_count, 0, "failed for {label}");
        }

        // Resuming a read-write (`flags = 0`) and read-only (`DM_READONLY_FLAG`) error target
        // must expose active `target_count == 1`, `DM_ACTIVE_PRESENT_FLAG`, and matching
        // `DM_READONLY_FLAG` state on both Linux and Starnix.
        for expected_ro_flag in [0u32, DM_READONLY_FLAG] {
            let payload = build_target_payload(0, 8, "error", "", None);
            let mut load_buf =
                build_table_load_buf(&name, expected_ro_flag, 1, ioctl_size, None, &payload);
            assert_eq!(dm_table_load(&dm_control, &mut load_buf), Ok(()));

            let mut resume_io = linux_uapi::dm_ioctl { ..Default::default() };
            init_io(&mut resume_io, name.clone());
            // SAFETY: `dm_control` is a valid open file descriptor and `resume_io` is an
            // initialized `dm_ioctl` struct.
            let ret = unsafe {
                libc::ioctl(
                    dm_control.as_raw_fd(),
                    DM_DEV_SUSPEND.try_into().unwrap(),
                    &mut resume_io,
                )
            };
            assert_eq!(ret, 0, "DM_DEV_SUSPEND failed: {:?}", std::io::Error::last_os_error());
            assert_eq!(
                resume_io.flags,
                DM_ACTIVE_PRESENT_FLAG | DM_UEVENT_GENERATED_FLAG | expected_ro_flag
            );
            assert_eq!(resume_io.target_count, 1);

            let status = dm_dev_status_by_name(&dm_control, &name);
            assert_eq!(status.flags, DM_ACTIVE_PRESENT_FLAG | expected_ro_flag);
            assert_eq!(status.target_count, 1);
        }
    }

    #[test]
    #[serial]
    fn dm_table_load_malformed_bounds_and_specs() {
        let dm_control = open_dm_control();
        let (name, _guard) = create_dm_device_with_name(&dm_control, "dm-test-bounds");
        let ioctl_size = std::mem::size_of::<linux_uapi::dm_ioctl>() as u32;
        let spec_size = std::mem::size_of::<linux_uapi::dm_target_spec>();
        let error_payload = build_target_payload(0, 8, "error", "", None);

        let error_data_size = ioctl_size + error_payload.len() as u32;
        let truncated_spec = vec![0u8; spec_size - 4];

        // Malformed header bounds (including data_size < sizeof(dm_ioctl) on a missing device,
        // which fails before device lookup) and truncated target specs must fail with EINVAL.
        let missing_name = make_c_name("dm-test-nonexistent-bounds");
        for (label, target_name, data_start, data_size_override, payload) in [
            ("data_size_lt_dm_ioctl", &name, ioctl_size, Some(ioctl_size - 8), &[][..]),
            (
                "missing_device_data_size_lt_dm_ioctl",
                &missing_name,
                ioctl_size,
                Some(ioctl_size - 8),
                &[][..],
            ),
            ("data_start_eq_data_size", &name, ioctl_size, Some(ioctl_size), &[][..]),
            ("data_start_lt_dm_ioctl", &name, 0, None, error_payload.as_slice()),
            ("unaligned_data_start", &name, ioctl_size + 1, None, error_payload.as_slice()),
            (
                "data_start_gt_data_size",
                &name,
                error_data_size + 8,
                Some(error_data_size),
                error_payload.as_slice(),
            ),
            ("truncated_target_spec", &name, ioctl_size, None, truncated_spec.as_slice()),
        ] {
            let mut buf = build_table_load_buf(
                target_name,
                DM_READONLY_FLAG,
                1,
                data_start,
                data_size_override,
                payload,
            );
            assert_eq!(
                dm_table_load(&dm_control, &mut buf),
                Err(libc::EINVAL),
                "expected EINVAL for {label}"
            );
        }

        // Non-zero sector_start and zero length on "error" target.
        for (label, sector_start, length) in [("nonzero_start", 1u64, 8u64), ("zero_len", 0, 0)] {
            let payload = build_target_payload(sector_start, length, "error", "", None);
            let mut buf =
                build_table_load_buf(&name, DM_READONLY_FLAG, 1, ioctl_size, None, &payload);
            assert_eq!(
                dm_table_load(&dm_control, &mut buf),
                Err(libc::EINVAL),
                "expected EINVAL for {label}"
            );
        }

        // Failed table loads must leave device status clean without setting DM_READONLY_FLAG or
        // DM_INACTIVE_PRESENT_FLAG.
        let status = dm_dev_status_by_name(&dm_control, &name);
        assert_eq!(status.flags, 0);
        assert_eq!(status.target_count, 0);
    }

    #[test]
    #[serial]
    fn dm_table_load_malformed_verity_bounds() {
        let loop_dev =
            ConfiguredLoopDevice::with_image("data/valid_image_with_hashtree_sha256.txt");
        let dev = loop_dev.dev_str();
        let dm_control = open_dm_control();
        let (name, _guard) = create_dm_device_with_name(&dm_control, "dm-test-verity-bounds");
        let ioctl_size = std::mem::size_of::<linux_uapi::dm_ioctl>() as u32;
        let root_hash = read_root_hash_sha256();
        let baseline_sectors = 68u64 * (DATA_BLOCK_SIZE as u64 / SECTOR_SIZE);
        let verity_params =
            format!("1 {dev} {dev} 4096 4096 68 68 sha256 {root_hash} ffffffffffffffff");

        // Verity targets without DM_READONLY_FLAG must fail with EINVAL.
        {
            let payload = build_target_payload(0, baseline_sectors, "verity", &verity_params, None);
            let mut buf = build_table_load_buf(&name, 0, 1, ioctl_size, None, &payload);
            assert_eq!(dm_table_load(&dm_control, &mut buf), Err(libc::EINVAL));
        }

        // Unaligned target length, target length exceeding verity data size (68 blocks = 544
        // sectors), or overflowing `(i64::MAX as u64) / SECTOR_SIZE` on "verity" targets.
        for (label, length) in [
            ("verity_unaligned_length", baseline_sectors - 1),
            ("verity_exceeds_data_blocks", baseline_sectors + 8),
            ("verity_above_max_sectors", (i64::MAX as u64) / SECTOR_SIZE + 1),
            ("verity_u64_max", u64::MAX),
        ] {
            let payload = build_target_payload(0, length, "verity", &verity_params, None);
            let mut buf =
                build_table_load_buf(&name, DM_READONLY_FLAG, 1, ioctl_size, None, &payload);
            assert_eq!(
                dm_table_load(&dm_control, &mut buf),
                Err(libc::EINVAL),
                "expected EINVAL for {label}"
            );
        }

        // Failed table loads must leave device status clean without setting DM_READONLY_FLAG or
        // DM_INACTIVE_PRESENT_FLAG.
        let status = dm_dev_status_by_name(&dm_control, &name);
        assert_eq!(status.flags, 0);
        assert_eq!(status.target_count, 0);

        // Verify the unmodified baseline loads cleanly so RootHashMismatch never masks the
        // read-only or target-length checks above.
        let baseline_payload =
            build_target_payload(0, baseline_sectors, "verity", &verity_params, None);
        let mut baseline_buf =
            build_table_load_buf(&name, DM_READONLY_FLAG, 1, ioctl_size, None, &baseline_payload);
        assert_eq!(dm_table_load(&dm_control, &mut baseline_buf), Ok(()));
    }

    #[test]
    #[serial]
    fn dm_verity_empty_salt_and_table_status_round_trip() {
        // Use 2 distinct data blocks so Merkle tree verification hashes multiple leaves with the
        // empty salt rather than bypassing salt via a 0-level single-block tree.
        let mut data = vec![0x11u8; DATA_BLOCK_SIZE];
        data.extend_from_slice(&[0x22u8; DATA_BLOCK_SIZE]);
        let (tree, root_hex) = build_sha256_merkle_tree(&data, DATA_BLOCK_SIZE, b"");

        let data_loop = ConfiguredLoopDevice::with_bytes(&data);
        let hash_loop = ConfiguredLoopDevice::with_bytes(&tree);
        let data_dev = data_loop.dev_str();
        let hash_dev = hash_loop.dev_str();

        let dm_control = open_dm_control();
        let (name, _guard) = create_dm_device_with_name(&dm_control, "dm-test-empty-salt");
        let ioctl_size = std::mem::size_of::<linux_uapi::dm_ioctl>() as u32;
        let num_blocks = (data.len() / DATA_BLOCK_SIZE) as u64;
        let sectors = num_blocks * (DATA_BLOCK_SIZE as u64 / SECTOR_SIZE);

        // Supplying a non-empty salt against the empty-salt Merkle tree must fail verification.
        let wrong_salt_params = format!(
            "1 {data_dev} {hash_dev} {DATA_BLOCK_SIZE} {HASH_BLOCK_SIZE} {num_blocks} 0 sha256 {root_hex} aaff"
        );
        let wrong_payload = build_target_payload(0, sectors, "verity", &wrong_salt_params, None);
        let mut wrong_buf =
            build_table_load_buf(&name, DM_READONLY_FLAG, 1, ioctl_size, None, &wrong_payload);
        assert_eq!(dm_table_load(&dm_control, &mut wrong_buf), Err(libc::EINVAL));

        // Load with an uppercase root digest and "-" empty salt, then resume.
        let load_params = format!(
            "1 {data_dev} {hash_dev} {DATA_BLOCK_SIZE} {HASH_BLOCK_SIZE} {num_blocks} 0 sha256 {} -",
            root_hex.to_ascii_uppercase()
        );
        let payload = build_target_payload(0, sectors, "verity", &load_params, None);
        let mut load_buf =
            build_table_load_buf(&name, DM_READONLY_FLAG, 1, ioctl_size, None, &payload);
        assert_eq!(dm_table_load(&dm_control, &mut load_buf), Ok(()));

        let mut resume_io = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut resume_io, name.clone());
        // SAFETY: `dm_control` is a valid open file descriptor and `resume_io` is an initialized
        // `dm_ioctl` struct.
        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_DEV_SUSPEND.try_into().unwrap(), &mut resume_io)
        };
        assert_eq!(ret, 0, "DM_DEV_SUSPEND failed: {:?}", std::io::Error::last_os_error());
        let dm_minor = ((resume_io.dev >> 12 & 0xffffff00) | (resume_io.dev & 0xff)) as u32;

        // Read both verified blocks through `/dev/dm-{minor}` and close the handle before drop.
        {
            let mut dm_file =
                OpenOptions::new().read(true).open(format!("/dev/dm-{dm_minor}")).unwrap();
            let mut read_back = vec![0u8; data.len()];
            dm_file.read_exact(&mut read_back).expect("verified read of empty-salt dm-verity");
            assert_eq!(read_back, data);
        }

        let query_table_status = |flags: u32| -> (linux_uapi::dm_target_spec, String) {
            let buf_size = ioctl_size as usize + 4096;
            let mut io = linux_uapi::dm_ioctl { ..Default::default() };
            init_io(&mut io, name.clone());
            io.flags = flags;
            io.data_start = ioctl_size;
            io.data_size = buf_size as u32;

            let mut buf = vec![0u8; buf_size];
            buf[..ioctl_size as usize].copy_from_slice(io.as_bytes());
            // SAFETY: `dm_control` is a valid open file descriptor and `buf` holds a `dm_ioctl`
            // header followed by 4096 bytes of inline response space.
            let ret = unsafe {
                libc::ioctl(
                    dm_control.as_raw_fd(),
                    DM_TABLE_STATUS.try_into().unwrap(),
                    buf.as_mut_ptr(),
                )
            };
            assert_eq!(ret, 0, "DM_TABLE_STATUS failed: {:?}", std::io::Error::last_os_error());

            let out_io =
                linux_uapi::dm_ioctl::read_from_bytes(&buf[..ioctl_size as usize]).unwrap();
            assert_eq!(out_io.flags & DM_BUFFER_FULL_FLAG, 0);

            let start = out_io.data_start as usize;
            let end = out_io.data_size as usize;
            let spec_size = std::mem::size_of::<linux_uapi::dm_target_spec>();
            assert!(end > start + spec_size);
            let spec = linux_uapi::dm_target_spec::read_from_bytes(&buf[start..start + spec_size])
                .unwrap();
            let status_bytes = std::ffi::CStr::from_bytes_until_nul(&buf[start + spec_size..end])
                .unwrap()
                .to_bytes();
            let status_str = String::from_utf8(status_bytes.to_vec()).unwrap();
            (spec, status_str)
        };

        // `DM_TABLE_STATUS` with `DM_STATUS_TABLE_FLAG` round-trips the normalized lowercase root
        // digest and "-" empty salt.
        let (table_spec, table_str) = query_table_status(DM_STATUS_TABLE_FLAG);
        assert_eq!(table_spec.sector_start, 0);
        assert_eq!(table_spec.length, sectors);
        let target_type = std::ffi::CStr::from_bytes_until_nul(table_spec.target_type.as_bytes())
            .unwrap()
            .to_str()
            .unwrap();
        assert_eq!(target_type, "verity");
        assert_eq!(
            table_str,
            format!(
                "1 {data_dev} {hash_dev} {DATA_BLOCK_SIZE} {HASH_BLOCK_SIZE} {num_blocks} 0 sha256 {root_hex} -"
            )
        );

        // Non-table status reports valid ("V").
        let (_status_spec, status_str) = query_table_status(0);
        assert_eq!(status_str, "V");
    }

    #[test]
    #[serial]
    fn dm_table_load_malformed_verity_parameters() {
        let loop_dev =
            ConfiguredLoopDevice::with_image("data/valid_image_with_hashtree_sha256.txt");
        let dev = loop_dev.dev_str();
        let dm_control = open_dm_control();
        let (name, _guard) = create_dm_device_with_name(&dm_control, "dm-test-verity-params");
        let ioctl_size = std::mem::size_of::<linux_uapi::dm_ioctl>() as u32;
        let sha256_root = read_root_hash_sha256();
        let sha512_root = "0".repeat(128);
        let baseline_sectors = 68u64 * (DATA_BLOCK_SIZE as u64 / SECTOR_SIZE);
        let baseline_params =
            format!("1 {dev} {dev} 4096 4096 68 68 sha256 {sha256_root} ffffffffffffffff");

        let einval_cases = [
            ("empty_params", String::new()),
            ("single_token", "1".to_string()),
            ("nine_tokens", format!("1 {dev} {dev} 4096 4096 68 68 sha256 {sha256_root}")),
            (
                "nine_tokens_trailing_whitespace",
                format!("1 {dev} {dev} 4096 4096 68 68 sha256 {sha256_root}   "),
            ),
            (
                "invalid_version",
                format!("2 {dev} {dev} 4096 4096 68 68 sha256 {sha256_root} ffffffffffffffff"),
            ),
            (
                "non_numeric_data_block_size",
                format!("1 {dev} {dev} bad 4096 68 68 sha256 {sha256_root} ffffffffffffffff"),
            ),
            (
                "non_numeric_hash_block_size",
                format!("1 {dev} {dev} 4096 bad 68 68 sha256 {sha256_root} ffffffffffffffff"),
            ),
            (
                "non_numeric_num_data_blocks",
                format!("1 {dev} {dev} 4096 4096 bad 68 sha256 {sha256_root} ffffffffffffffff"),
            ),
            (
                "non_numeric_hash_start_block",
                format!("1 {dev} {dev} 4096 4096 68 bad sha256 {sha256_root} ffffffffffffffff"),
            ),
            (
                "zero_data_block_size",
                format!("1 {dev} {dev} 0 4096 68 68 sha256 {sha256_root} ffffffffffffffff"),
            ),
            (
                "zero_hash_block_size",
                format!("1 {dev} {dev} 4096 0 68 68 sha256 {sha256_root} ffffffffffffffff"),
            ),
            (
                "tiny_hash_block_size",
                format!("1 {dev} {dev} 4096 1 68 68 sha256 {sha256_root} ffffffffffffffff"),
            ),
            (
                "hash_block_size_equals_sha256_digest",
                format!("1 {dev} {dev} 4096 32 68 68 sha256 {sha256_root} ffffffffffffffff"),
            ),
            (
                "hash_block_size_equals_sha512_digest",
                format!("1 {dev} {dev} 4096 64 68 68 sha512 {sha512_root} ffffffffffffffff"),
            ),
            (
                "non_power_of_two_data_block_size",
                format!("1 {dev} {dev} 4097 4096 68 68 sha256 {sha256_root} ffffffffffffffff"),
            ),
            (
                "non_power_of_two_hash_block_size",
                format!("1 {dev} {dev} 4096 513 68 68 sha256 {sha256_root} ffffffffffffffff"),
            ),
            (
                "oversized_hash_block_size",
                format!("1 {dev} {dev} 4096 131072 68 68 sha256 {sha256_root} ffffffffffffffff"),
            ),
            (
                "invalid_root_digest_dash",
                format!("1 {dev} {dev} 4096 4096 68 68 sha256 - ffffffffffffffff"),
            ),
            (
                "invalid_root_digest_short",
                format!("1 {dev} {dev} 4096 4096 68 68 sha256 00 ffffffffffffffff"),
            ),
            (
                "invalid_root_digest_sha256_31_bytes",
                format!(
                    "1 {dev} {dev} 4096 4096 68 68 sha256 {} ffffffffffffffff",
                    "01".repeat(31)
                ),
            ),
            (
                "invalid_root_digest_sha256_33_bytes",
                format!(
                    "1 {dev} {dev} 4096 4096 68 68 sha256 {} ffffffffffffffff",
                    "01".repeat(33)
                ),
            ),
            (
                "invalid_root_digest_sha512_32_bytes",
                format!("1 {dev} {dev} 4096 4096 68 68 sha512 {sha256_root} ffffffffffffffff"),
            ),
            (
                "invalid_root_digest_sha512_65_bytes",
                format!(
                    "1 {dev} {dev} 4096 4096 68 68 sha512 {} ffffffffffffffff",
                    "02".repeat(65)
                ),
            ),
            (
                "invalid_salt_odd_length",
                format!("1 {dev} {dev} 4096 4096 68 68 sha256 {sha256_root} abc"),
            ),
            (
                "invalid_salt_non_hex",
                format!("1 {dev} {dev} 4096 4096 68 68 sha256 {sha256_root} zzzz"),
            ),
            (
                "zero_num_data_blocks",
                format!("1 {dev} {dev} 4096 4096 0 68 sha256 {sha256_root} ffffffffffffffff"),
            ),
            (
                "huge_num_data_blocks_u64_max",
                format!(
                    "1 {dev} {dev} 4096 4096 18446744073709551615 68 sha256 {sha256_root} ffffffffffffffff"
                ),
            ),
            (
                "huge_hash_start_block",
                format!(
                    "1 {dev} {dev} 4096 4096 68 18446744073709551615 sha256 {sha256_root} ffffffffffffffff"
                ),
            ),
            (
                "missing_optional_arg",
                format!("1 {dev} {dev} 4096 4096 68 68 sha256 {sha256_root} ffffffffffffffff 1"),
            ),
            (
                "short_optional_args",
                format!(
                    "1 {dev} {dev} 4096 4096 68 68 sha256 {sha256_root} ffffffffffffffff 2 ignore_zero_blocks"
                ),
            ),
            (
                "trailing_token_after_zero_opt_args",
                format!(
                    "1 {dev} {dev} 4096 4096 68 68 sha256 {sha256_root} ffffffffffffffff 0 extra"
                ),
            ),
            (
                "non_numeric_opt_arg_count",
                format!(
                    "1 {dev} {dev} 4096 4096 68 68 sha256 {sha256_root} ffffffffffffffff bad ignore_zero_blocks"
                ),
            ),
        ];

        for (label, params) in &einval_cases {
            let payload = build_target_payload(0, baseline_sectors, "verity", params, None);
            let mut buf =
                build_table_load_buf(&name, DM_READONLY_FLAG, 1, ioctl_size, None, &payload);
            assert_eq!(
                dm_table_load(&dm_control, &mut buf),
                Err(libc::EINVAL),
                "expected EINVAL for {label}"
            );
        }

        // Non-block, missing, or malformed device identifiers must fail cleanly without panicking.
        let path_error_cases = [
            (
                "invalid_major_minor_non_numeric",
                format!("1 7:bad {dev} 4096 4096 68 68 sha256 {sha256_root} ffffffffffffffff"),
            ),
            (
                "invalid_major_minor_extra_colon",
                format!("1 7:0:1 {dev} 4096 4096 68 68 sha256 {sha256_root} ffffffffffffffff"),
            ),
            (
                "invalid_major_minor_missing_major",
                format!("1 :0 {dev} 4096 4096 68 68 sha256 {sha256_root} ffffffffffffffff"),
            ),
            (
                "invalid_major_minor_missing_minor",
                format!("1 7: {dev} 4096 4096 68 68 sha256 {sha256_root} ffffffffffffffff"),
            ),
            (
                "dev_null",
                format!(
                    "1 /dev/null /dev/null 4096 4096 68 68 sha256 {sha256_root} ffffffffffffffff"
                ),
            ),
            (
                "dev_loop_no_minor",
                format!(
                    "1 /dev/loop /dev/loop 4096 4096 68 68 sha256 {sha256_root} ffffffffffffffff"
                ),
            ),
            (
                "dev_loop_bad_minor",
                format!(
                    "1 /dev/loopbad /dev/loopbad 4096 4096 68 68 sha256 {sha256_root} ffffffffffffffff"
                ),
            ),
        ];

        for (label, params) in &path_error_cases {
            let payload = build_target_payload(0, baseline_sectors, "verity", params, None);
            let mut buf =
                build_table_load_buf(&name, DM_READONLY_FLAG, 1, ioctl_size, None, &payload);
            let err = match dm_table_load(&dm_control, &mut buf) {
                Ok(()) => panic!("expected failure for {label}"),
                Err(err) => err,
            };
            assert!(
                matches!(
                    err,
                    libc::EINVAL | libc::ENOENT | libc::ENOTBLK | libc::ENXIO | libc::ENODEV
                ),
                "unexpected errno {err} for {label}"
            );
        }

        let status = dm_dev_status_by_name(&dm_control, &name);
        assert_eq!(status.flags, 0);
        assert_eq!(status.target_count, 0);

        // Verify the unmodified baseline loads cleanly so RootHashMismatch never masks parameter
        // or optional-argument checks above.
        let baseline_payload =
            build_target_payload(0, baseline_sectors, "verity", &baseline_params, None);
        let mut baseline_buf =
            build_table_load_buf(&name, DM_READONLY_FLAG, 1, ioctl_size, None, &baseline_payload);
        assert_eq!(dm_table_load(&dm_control, &mut baseline_buf), Ok(()));
    }

    fn dm_ioctl_req(
        dm_control: &std::fs::File,
        request: u32,
        io: &mut dm_ioctl,
    ) -> Result<(), i32> {
        // SAFETY: `dm_control` is a valid open file descriptor and `io` is an initialized
        // `dm_ioctl` struct.
        let ret = unsafe { libc::ioctl(dm_control.as_raw_fd(), request.try_into().unwrap(), io) };
        if ret == 0 { Ok(()) } else { Err(std::io::Error::last_os_error().raw_os_error().unwrap()) }
    }

    #[test]
    #[serial]
    fn dm_dev_create_name_and_uuid_validation() {
        let dm_control = open_dm_control();

        // Name starting with NUL followed by non-zero bytes must fail with EINVAL.
        let mut nul_prefix = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut nul_prefix, vec![]);
        nul_prefix.name[0] = 0;
        nul_prefix.name[1] = b'a' as std::ffi::c_char;
        assert_eq!(dm_ioctl_req(&dm_control, DM_DEV_CREATE, &mut nul_prefix), Err(libc::EINVAL));

        // Names containing '/' or matching reserved entries must fail with EINVAL.
        for bad_name in ["a/b", "control", ".", ".."] {
            let mut bad_io = linux_uapi::dm_ioctl { ..Default::default() };
            init_io(&mut bad_io, make_c_name(bad_name));
            assert_eq!(
                dm_ioctl_req(&dm_control, DM_DEV_CREATE, &mut bad_io),
                Err(libc::EINVAL),
                "expected EINVAL for bad_name={bad_name:?}"
            );
        }

        // Non-NUL-terminated name succeeds and truncates the final byte to NUL (matching Linux).
        {
            let mut non_nul_name = linux_uapi::dm_ioctl { ..Default::default() };
            init_io(&mut non_nul_name, vec![]);
            non_nul_name.name = [b'x' as std::ffi::c_char; DM_NAME_LEN as usize];
            assert_eq!(dm_ioctl_req(&dm_control, DM_DEV_CREATE, &mut non_nul_name), Ok(()));
            let mut expected_name = [b'x' as std::ffi::c_char; DM_NAME_LEN as usize];
            expected_name[DM_NAME_LEN as usize - 1] = 0;
            let _trunc_name_guard = DmDeviceGuard::new(&dm_control, expected_name.to_vec());
            assert_eq!(non_nul_name.name, expected_name);

            // Subsequent DM_DEV_STATUS lookup with non-NUL-terminated name must also match.
            let mut query = linux_uapi::dm_ioctl { ..Default::default() };
            init_io(&mut query, vec![]);
            query.name = [b'x' as std::ffi::c_char; DM_NAME_LEN as usize];
            assert_eq!(dm_ioctl_req(&dm_control, DM_DEV_STATUS, &mut query), Ok(()));
            assert_eq!(query.name, expected_name);
        }

        // Non-NUL-terminated uuid succeeds and truncates the final byte to NUL (matching Linux).
        {
            let trunc_uuid_name = make_c_name("dm-test-trunc-uuid");
            let mut non_nul_uuid = linux_uapi::dm_ioctl { ..Default::default() };
            init_io(&mut non_nul_uuid, trunc_uuid_name.clone());
            non_nul_uuid.uuid = [b'u' as std::ffi::c_char; DM_UUID_LEN as usize];
            assert_eq!(dm_ioctl_req(&dm_control, DM_DEV_CREATE, &mut non_nul_uuid), Ok(()));
            let _trunc_uuid_guard = DmDeviceGuard::new(&dm_control, trunc_uuid_name);
            let mut expected_uuid = [b'u' as std::ffi::c_char; DM_UUID_LEN as usize];
            expected_uuid[DM_UUID_LEN as usize - 1] = 0;
            assert_eq!(non_nul_uuid.uuid, expected_uuid);

            // Subsequent DM_DEV_STATUS lookup by non-NUL uuid must also match.
            let mut query = linux_uapi::dm_ioctl { ..Default::default() };
            init_io(&mut query, vec![]);
            query.uuid = [b'u' as std::ffi::c_char; DM_UUID_LEN as usize];
            assert_eq!(dm_ioctl_req(&dm_control, DM_DEV_STATUS, &mut query), Ok(()));
            assert_eq!(query.uuid, expected_uuid);
        }

        // Valid NUL-terminated name and uuid with non-zero trailing garbage after NUL succeed
        // and store only the NUL-terminated prefix; subsequent lookups with trailing garbage also
        // succeed, while duplicate names or non-empty UUIDs fail with EBUSY.
        let clean_name = make_c_name("dm-test-clean-create");
        let clean_uuid = make_c_name("clean-uuid-create");
        let mut trailing_create = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut trailing_create, clean_name.clone());
        trailing_create.name[clean_name.len()] = b'X' as std::ffi::c_char;
        trailing_create.uuid[..clean_uuid.len()].copy_from_slice(&clean_uuid);
        trailing_create.uuid[clean_uuid.len()] = b'Y' as std::ffi::c_char;
        let dirty_name = trailing_create.name;
        let dirty_uuid = trailing_create.uuid;
        assert_eq!(dm_ioctl_req(&dm_control, DM_DEV_CREATE, &mut trailing_create), Ok(()));
        let _guard = DmDeviceGuard::new(&dm_control, clean_name.clone());

        let status = dm_dev_status_by_name(&dm_control, &clean_name);
        let mut expected_name = [0 as std::ffi::c_char; DM_NAME_LEN as usize];
        expected_name[..clean_name.len()].copy_from_slice(&clean_name);
        let mut expected_uuid = [0 as std::ffi::c_char; DM_UUID_LEN as usize];
        expected_uuid[..clean_uuid.len()].copy_from_slice(&clean_uuid);
        assert_eq!(status.name, expected_name);
        assert_eq!(status.uuid, expected_uuid);

        // Sending non-zero trailing garbage after NUL in name/uuid still finds the device on
        // DM_DEV_STATUS. On Linux, `DM_DEV_STATUS` copies up to the first NUL byte without
        // zero-padding trailing bytes, so verify the NUL-terminated prefix and the other field.
        {
            let mut query_name = linux_uapi::dm_ioctl { ..Default::default() };
            init_io(&mut query_name, vec![]);
            query_name.name = dirty_name;
            assert_eq!(dm_ioctl_req(&dm_control, DM_DEV_STATUS, &mut query_name), Ok(()));
            assert_eq!(
                std::ffi::CStr::from_bytes_until_nul(query_name.name.as_bytes()).unwrap(),
                std::ffi::CStr::from_bytes_until_nul(clean_name.as_bytes()).unwrap()
            );
            assert_eq!(query_name.uuid, expected_uuid);

            let mut query_uuid = linux_uapi::dm_ioctl { ..Default::default() };
            init_io(&mut query_uuid, vec![]);
            query_uuid.uuid = dirty_uuid;
            assert_eq!(dm_ioctl_req(&dm_control, DM_DEV_STATUS, &mut query_uuid), Ok(()));
            assert_eq!(
                std::ffi::CStr::from_bytes_until_nul(query_uuid.uuid.as_bytes()).unwrap(),
                std::ffi::CStr::from_bytes_until_nul(clean_uuid.as_bytes()).unwrap()
            );
            assert_eq!(query_uuid.name, expected_name);
        }

        // Incompatible versions must fail with EINVAL before creation or device lookup across
        // all guarded single-device control ioctls.
        {
            let missing_name = make_c_name("dm-test-missing-bad-version");
            for name in [&clean_name, &missing_name] {
                for bad_version in [[0, 0, 0], [DM_VERSION0 + 1, 0, 0], [DM_VERSION0, u32::MAX, 0]]
                {
                    for req in
                        [DM_DEV_CREATE, DM_TABLE_LOAD, DM_DEV_SUSPEND, DM_DEV_STATUS, DM_DEV_REMOVE]
                    {
                        let mut bad_io = linux_uapi::dm_ioctl { ..Default::default() };
                        init_io(&mut bad_io, name.clone());
                        bad_io.version = bad_version;
                        assert_eq!(
                            dm_ioctl_req(&dm_control, req, &mut bad_io),
                            Err(libc::EINVAL),
                            "expected EINVAL for req={req:#x} version={bad_version:?}"
                        );
                    }
                }
            }
            let _ = dm_dev_status_by_name(&dm_control, &clean_name);
            let mut missing_status = linux_uapi::dm_ioctl { ..Default::default() };
            init_io(&mut missing_status, missing_name);
            assert_eq!(
                dm_ioctl_req(&dm_control, DM_DEV_STATUS, &mut missing_status),
                Err(libc::ENXIO)
            );
        }

        // Duplicate name or duplicate non-empty uuid must fail with EBUSY.
        {
            let mut dup_name = linux_uapi::dm_ioctl { ..Default::default() };
            init_io(&mut dup_name, clean_name.clone());
            let other_uuid = make_c_name("other-uuid-create");
            dup_name.uuid[..other_uuid.len()].copy_from_slice(&other_uuid);
            assert_eq!(dm_ioctl_req(&dm_control, DM_DEV_CREATE, &mut dup_name), Err(libc::EBUSY));

            let other_name = make_c_name("dm-test-other-name");
            let mut dup_uuid = linux_uapi::dm_ioctl { ..Default::default() };
            init_io(&mut dup_uuid, other_name);
            dup_uuid.uuid[..clean_uuid.len()].copy_from_slice(&clean_uuid);
            assert_eq!(dm_ioctl_req(&dm_control, DM_DEV_CREATE, &mut dup_uuid), Err(libc::EBUSY));
        }

        // Two distinct devices both with empty UUID succeed.
        {
            let (_a_name, _guard_a) =
                create_dm_device_with_name(&dm_control, "dm-test-empty-uuid-a");
            let (_b_name, _guard_b) =
                create_dm_device_with_name(&dm_control, "dm-test-empty-uuid-b");
        }

        // Two distinct devices whose `uuid` fields begin with NUL followed by non-zero trailing
        // bytes normalize to empty UUIDs and both succeed. On Linux, `DM_DEV_CREATE` writes only
        // byte 0 = NUL without clearing trailing input bytes, so verify empty CStr prefixes on
        // the outputs and all-zero stored UUIDs via `dm_dev_status_by_name`.
        {
            let name_a = make_c_name("dm-test-nul-uuid-a");
            let mut create_a = linux_uapi::dm_ioctl { ..Default::default() };
            init_io(&mut create_a, name_a.clone());
            create_a.uuid[0] = 0;
            create_a.uuid[1] = b'a' as std::ffi::c_char;
            assert_eq!(dm_ioctl_req(&dm_control, DM_DEV_CREATE, &mut create_a), Ok(()));
            let _guard_a = DmDeviceGuard::new(&dm_control, name_a.clone());
            assert!(
                std::ffi::CStr::from_bytes_until_nul(create_a.uuid.as_bytes()).unwrap().is_empty()
            );

            let name_b = make_c_name("dm-test-nul-uuid-b");
            let mut create_b = linux_uapi::dm_ioctl { ..Default::default() };
            init_io(&mut create_b, name_b.clone());
            create_b.uuid[0] = 0;
            create_b.uuid[1] = b'b' as std::ffi::c_char;
            assert_eq!(dm_ioctl_req(&dm_control, DM_DEV_CREATE, &mut create_b), Ok(()));
            let _guard_b = DmDeviceGuard::new(&dm_control, name_b.clone());
            assert!(
                std::ffi::CStr::from_bytes_until_nul(create_b.uuid.as_bytes()).unwrap().is_empty()
            );

            let status_a = dm_dev_status_by_name(&dm_control, &name_a);
            assert_eq!(status_a.uuid, [0; DM_UUID_LEN as usize]);
            let status_b = dm_dev_status_by_name(&dm_control, &name_b);
            assert_eq!(status_b.uuid, [0; DM_UUID_LEN as usize]);
        }
    }

    #[test]
    #[serial]
    fn dm_control_data_size_bounds() {
        let dm_control = open_dm_control();
        let (existing_name, _guard) =
            create_dm_device_with_name(&dm_control, "dm-test-data-size-bounds");
        let missing_name = make_c_name("dm-test-missing-undersized");

        // Control and load ioctls reject `data_size < DM_IOCTL_DATA_SIZE_MIN` (EINVAL) before
        // device lookup.
        for name in [&existing_name, &missing_name] {
            for req in [DM_DEV_CREATE, DM_TABLE_LOAD, DM_DEV_SUSPEND, DM_DEV_STATUS, DM_DEV_REMOVE]
            {
                let mut undersized = linux_uapi::dm_ioctl { ..Default::default() };
                init_io(&mut undersized, name.clone());
                undersized.data_size = DM_IOCTL_DATA_SIZE_MIN - 1;
                assert_eq!(
                    dm_ioctl_req(&dm_control, req, &mut undersized),
                    Err(libc::EINVAL),
                    "expected EINVAL for data_size = DM_IOCTL_DATA_SIZE_MIN - 1 on req={req:#x}"
                );
            }
        }

        // `data_size == DM_IOCTL_DATA_SIZE_MIN` succeeds across single-device lifecycle ioctls.
        let exact_name = make_c_name("dm-test-exact-min");
        let mut exact_io = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut exact_io, exact_name.clone());
        exact_io.data_size = DM_IOCTL_DATA_SIZE_MIN;
        assert_eq!(dm_ioctl_req(&dm_control, DM_DEV_CREATE, &mut exact_io), Ok(()));
        let exact_guard = DmDeviceGuard::new(&dm_control, exact_name.clone());
        for req in [DM_DEV_SUSPEND, DM_DEV_STATUS, DM_DEV_REMOVE] {
            let mut req_io = linux_uapi::dm_ioctl { ..Default::default() };
            init_io(&mut req_io, exact_name.clone());
            req_io.data_size = DM_IOCTL_DATA_SIZE_MIN;
            assert_eq!(dm_ioctl_req(&dm_control, req, &mut req_io), Ok(()));
        }
        exact_guard.disarm();
    }

    #[test]
    #[serial]
    fn dm_dev_lookup_enxio() {
        let dm_control = open_dm_control();
        let (live_name, _guard) = create_dm_device_with_name(&dm_control, "dm-test-enxio-live");
        let status = dm_dev_status_by_name(&dm_control, &live_name);
        let dm_minor = libc::minor(status.dev);

        // Missing device name -> ENXIO.
        let mut missing_name = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut missing_name, make_c_name("dm-test-nonexistent-name"));
        assert_eq!(dm_ioctl_req(&dm_control, DM_DEV_STATUS, &mut missing_name), Err(libc::ENXIO));

        // Missing UUID -> ENXIO.
        let mut missing_uuid = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut missing_uuid, vec![]);
        let bogus_uuid = make_c_name("dm-test-nonexistent-uuid");
        missing_uuid.uuid[..bogus_uuid.len()].copy_from_slice(&bogus_uuid);
        assert_eq!(dm_ioctl_req(&dm_control, DM_DEV_STATUS, &mut missing_uuid), Err(libc::ENXIO));

        // Empty name + empty uuid with zero `dev` -> ENXIO.
        let mut zero_dev = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut zero_dev, vec![]);
        assert_eq!(dm_ioctl_req(&dm_control, DM_DEV_STATUS, &mut zero_dev), Err(libc::ENXIO));

        // Empty name + empty uuid with non-DM major -> ENXIO.
        let mut non_dm_dev = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut non_dm_dev, vec![]);
        non_dm_dev.dev = libc::makedev(LOOP_MAJOR, dm_minor);
        assert_eq!(dm_ioctl_req(&dm_control, DM_DEV_STATUS, &mut non_dm_dev), Err(libc::ENXIO));

        // Empty name + empty uuid with valid DM major and removed minor -> ENXIO.
        let removed_dev = {
            let (temp_name, _temp_guard) =
                create_dm_device_with_name(&dm_control, "dm-test-enxio-removed");
            dm_dev_status_by_name(&dm_control, &temp_name).dev
        };
        let mut unused_dm_dev = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut unused_dm_dev, vec![]);
        unused_dm_dev.dev = removed_dev;
        assert_eq!(dm_ioctl_req(&dm_control, DM_DEV_STATUS, &mut unused_dm_dev), Err(libc::ENXIO));

        // Live DM major:minor succeeds cleanly.
        let mut valid_dm_dev = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut valid_dm_dev, vec![]);
        valid_dm_dev.dev = status.dev;
        assert_eq!(dm_ioctl_req(&dm_control, DM_DEV_STATUS, &mut valid_dm_dev), Ok(()));
    }

    #[test]
    #[serial]
    fn dm_table_status_and_list_devices_boundary_behavior() {
        let dm_control = open_dm_control();
        let (name, _guard) = create_dm_device_with_name(&dm_control, "dm-test-status-bounds");
        let ioctl_size = std::mem::size_of::<linux_uapi::dm_ioctl>() as u32;
        let spec_size = std::mem::size_of::<linux_uapi::dm_target_spec>() as u32;

        let call_ioctl_sized = |req: u32,
                                dev_name: &[std::ffi::c_char],
                                flags: u32,
                                data_start: u32,
                                data_size: u32|
         -> Result<(linux_uapi::dm_ioctl, Vec<u8>), i32> {
            let mut io = linux_uapi::dm_ioctl { ..Default::default() };
            init_io(&mut io, vec![]);
            assert!(dev_name.len() <= io.name.len());
            io.name[..dev_name.len()].copy_from_slice(dev_name);
            io.flags = flags;
            io.data_start = data_start;
            io.data_size = data_size;
            let mut buf = vec![0xaau8; std::cmp::max(data_size as usize, ioctl_size as usize)];
            buf[..ioctl_size as usize].copy_from_slice(io.as_bytes());
            // SAFETY: `dm_control` is a valid open file descriptor and `buf` holds at least
            // `max(data_size, sizeof(dm_ioctl))` writable bytes.
            let ret = unsafe {
                libc::ioctl(dm_control.as_raw_fd(), req.try_into().unwrap(), buf.as_mut_ptr())
            };
            if ret != 0 {
                return Err(std::io::Error::last_os_error().raw_os_error().unwrap());
            }
            let out_io =
                linux_uapi::dm_ioctl::read_from_bytes(&buf[..ioctl_size as usize]).unwrap();
            Ok((out_io, buf))
        };

        // Incompatible header versions (including high minor versions) must fail with EINVAL
        // across DM_TABLE_STATUS (before device lookup on a missing device), DM_LIST_DEVICES, and
        // DM_LIST_VERSIONS.
        let missing_name = make_c_name("dm-test-status-missing-bounds");
        for (req, target_name) in [
            (DM_TABLE_STATUS, name.as_slice()),
            (DM_TABLE_STATUS, missing_name.as_slice()),
            (DM_LIST_DEVICES, &[][..]),
            (DM_LIST_VERSIONS, &[][..]),
        ] {
            for bad_version in [[0, 0, 0], [DM_VERSION0 + 1, 0, 0], [DM_VERSION0, u32::MAX, 0]] {
                let mut bad_io = linux_uapi::dm_ioctl { ..Default::default() };
                init_io(&mut bad_io, target_name.to_vec());
                bad_io.version = bad_version;
                assert_eq!(
                    dm_ioctl_req(&dm_control, req, &mut bad_io),
                    Err(libc::EINVAL),
                    "expected EINVAL for req={req:#x} version={bad_version:?}"
                );
            }
        }

        // `data_size < DM_IOCTL_DATA_SIZE_MIN` must fail with EINVAL before device lookup for
        // DM_TABLE_STATUS (existing and missing device), DM_LIST_DEVICES, and DM_LIST_VERSIONS;
        // missing-device DM_TABLE_STATUS with `DM_IOCTL_DATA_SIZE_MIN` returns ENXIO.
        for (req, target_name) in [
            (DM_TABLE_STATUS, name.as_slice()),
            (DM_TABLE_STATUS, missing_name.as_slice()),
            (DM_LIST_DEVICES, &[][..]),
            (DM_LIST_VERSIONS, &[][..]),
        ] {
            assert_eq!(
                call_ioctl_sized(req, target_name, 0, 0, DM_IOCTL_DATA_SIZE_MIN - 1).unwrap_err(),
                libc::EINVAL,
                "expected EINVAL for data_size < DM_IOCTL_DATA_SIZE_MIN on req={req:#x}"
            );
        }
        assert_eq!(
            call_ioctl_sized(DM_TABLE_STATUS, &missing_name, 0, 0, DM_IOCTL_DATA_SIZE_MIN)
                .unwrap_err(),
            libc::ENXIO
        );

        // Using `data_size == DM_IOCTL_DATA_SIZE_MIN` (305) immediately before a `PROT_NONE` guard
        // page must succeed without reading or writing past 305 bytes across DM_TABLE_STATUS,
        // DM_LIST_DEVICES, and DM_LIST_VERSIONS.
        {
            struct MmapGuard {
                ptr: *mut libc::c_void,
                len: usize,
            }
            impl Drop for MmapGuard {
                fn drop(&mut self) {
                    // SAFETY: `self.ptr` and `self.len` were returned by a successful `mmap`.
                    unsafe {
                        libc::munmap(self.ptr, self.len);
                    }
                }
            }

            // SAFETY: `sysconf(_SC_PAGESIZE)` has no preconditions.
            let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
            let total_len = 2 * page_size;
            // SAFETY: Anonymous private mapping with valid length and protection flags.
            let base = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    total_len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                    -1,
                    0,
                )
            };
            assert_ne!(
                base,
                libc::MAP_FAILED,
                "mmap failed: {:?}",
                std::io::Error::last_os_error()
            );
            let _mmap_guard = MmapGuard { ptr: base, len: total_len };
            // SAFETY: Second page lies inside the mapping just created.
            let guard_page = unsafe { (base as *mut u8).add(page_size) };
            // SAFETY: Protecting the trailing page as PROT_NONE detects any out-of-bounds access.
            let mprotect_ret = unsafe {
                libc::mprotect(guard_page as *mut libc::c_void, page_size, libc::PROT_NONE)
            };
            assert_eq!(mprotect_ret, 0, "mprotect failed: {:?}", std::io::Error::last_os_error());
            // SAFETY: `boundary_ptr` lies `DM_IOCTL_DATA_SIZE_MIN` bytes before `guard_page`.
            let boundary_ptr = unsafe { guard_page.sub(DM_IOCTL_DATA_SIZE_MIN as usize) };

            for (req, target_name, expect_full) in [
                (DM_TABLE_STATUS, name.as_slice(), false),
                (DM_LIST_DEVICES, &[][..], true),
                (DM_LIST_VERSIONS, &[][..], true),
            ] {
                let mut io = linux_uapi::dm_ioctl { ..Default::default() };
                init_io(&mut io, target_name.to_vec());
                io.data_size = DM_IOCTL_DATA_SIZE_MIN;
                // SAFETY: `boundary_ptr` points to `DM_IOCTL_DATA_SIZE_MIN` writable bytes.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        io.as_bytes().as_ptr(),
                        boundary_ptr,
                        DM_IOCTL_DATA_SIZE_MIN as usize,
                    );
                }
                // SAFETY: `dm_control` is valid and `boundary_ptr` holds `DM_IOCTL_DATA_SIZE_MIN`
                // bytes before a `PROT_NONE` guard page.
                let ret = unsafe {
                    libc::ioctl(dm_control.as_raw_fd(), req.try_into().unwrap(), boundary_ptr)
                };
                assert_eq!(
                    ret,
                    0,
                    "guard-page DM_IOCTL_DATA_SIZE_MIN failed on req={req:#x}: {:?}",
                    std::io::Error::last_os_error()
                );
                let mut out_bytes = [0u8; std::mem::size_of::<linux_uapi::dm_ioctl>()];
                // SAFETY: `boundary_ptr` contains `DM_IOCTL_DATA_SIZE_MIN` readable bytes.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        boundary_ptr,
                        out_bytes.as_mut_ptr(),
                        DM_IOCTL_DATA_SIZE_MIN as usize,
                    );
                }
                let out_io = linux_uapi::dm_ioctl::read_from_bytes(&out_bytes).unwrap();
                assert_eq!((out_io.flags & DM_BUFFER_FULL_FLAG) != 0, expect_full, "req={req:#x}");
                assert_eq!(out_io.data_size, DM_IOCTL_DATA_SIZE_MIN, "req={req:#x}");
                if req == DM_TABLE_STATUS {
                    assert_eq!(out_io.target_count, 0);
                }
            }
        }

        // Load and resume a single "error" target, then verify BUFFER_FULL vs fitting boundary on
        // DM_TABLE_STATUS in both normal status mode and DM_STATUS_TABLE_FLAG mode.
        let payload = build_target_payload(0, 8, "error", "", None);
        let mut load_buf =
            build_table_load_buf(&name, DM_READONLY_FLAG, 1, ioctl_size, None, &payload);
        assert_eq!(dm_table_load(&dm_control, &mut load_buf), Ok(()));

        call_ioctl_sized(DM_DEV_SUSPEND, &name, 0, 0, ioctl_size).unwrap();

        let (small_io, _) =
            call_ioctl_sized(DM_TABLE_STATUS, &name, 0, 0, DM_IOCTL_DATA_SIZE_MIN).unwrap();
        assert_ne!(small_io.flags & DM_BUFFER_FULL_FLAG, 0);
        assert_eq!(small_io.target_count, 1);

        for mode_flags in [0u32, DM_STATUS_TABLE_FLAG] {
            // `data_size == ioctl_size` and `data_size == ioctl_size + spec_size` leave insufficient
            // space for the `"error"` target NUL status -> DM_BUFFER_FULL_FLAG.
            for small_size in [ioctl_size, ioctl_size + spec_size] {
                let (out_io, _) =
                    call_ioctl_sized(DM_TABLE_STATUS, &name, mode_flags, ioctl_size, small_size)
                        .unwrap();
                assert_ne!(
                    out_io.flags & DM_BUFFER_FULL_FLAG,
                    0,
                    "mode_flags={mode_flags:#x}, data_size={small_size}"
                );
                assert_eq!(out_io.target_count, 1);
            }

            // `data_size == ioctl_size + spec_size + 8` provides space with 8-byte alignment room
            // and fits the `"error"` target NUL status without DM_BUFFER_FULL_FLAG on both Linux
            // and Starnix.
            let fit_size = ioctl_size + spec_size + 8;
            let (out_io, buf) =
                call_ioctl_sized(DM_TABLE_STATUS, &name, mode_flags, ioctl_size, fit_size).unwrap();
            assert_eq!(
                out_io.flags & DM_BUFFER_FULL_FLAG,
                0,
                "mode_flags={mode_flags:#x}, data_size={fit_size}"
            );
            assert_eq!(out_io.target_count, 1);
            assert_eq!(out_io.data_size, ioctl_size + spec_size + 1);
            assert_eq!(buf[(ioctl_size + spec_size) as usize], 0);
        }

        // Verify DM_LIST_DEVICES and DM_LIST_VERSIONS overflow (`DM_BUFFER_FULL_FLAG`, reusable
        // `version`, and `data_size == DM_IOCTL_DATA_SIZE_MIN`) followed by header-reuse retry.
        let dev_a = dm_dev_status_by_name(&dm_control, &name).dev;
        let (name_b, _guard_b) = create_dm_device_with_name(&dm_control, "dm-test-list-bounds-2");
        let dev_b = dm_dev_status_by_name(&dm_control, &name_b).dev;
        let name_a_str = "dm-test-status-bounds";
        let name_b_str = "dm-test-list-bounds-2";

        let overflow_and_retry_list =
            |req: u32, small_size: u32| -> (linux_uapi::dm_ioctl, Vec<u8>) {
                let (full_io, _) = call_ioctl_sized(req, &[], 0, ioctl_size, small_size)
                    .expect("list overflow call");
                assert_ne!(
                    full_io.flags & DM_BUFFER_FULL_FLAG,
                    0,
                    "expected DM_BUFFER_FULL_FLAG for req={req:#x} small_size={small_size}"
                );
                assert_eq!(full_io.data_size, DM_IOCTL_DATA_SIZE_MIN);
                assert_eq!(full_io.version[0], DM_VERSION0);

                let mut retry_size = ioctl_size * 2;
                loop {
                    let mut retry_io = full_io;
                    retry_io.data_size = retry_size;
                    let mut retry_buf = vec![0xaau8; retry_size as usize];
                    retry_buf[..ioctl_size as usize].copy_from_slice(retry_io.as_bytes());
                    // SAFETY: `dm_control` is valid and `retry_buf` has `retry_size` writable bytes.
                    let ret = unsafe {
                        libc::ioctl(
                            dm_control.as_raw_fd(),
                            req.try_into().unwrap(),
                            retry_buf.as_mut_ptr(),
                        )
                    };
                    assert_eq!(
                        ret,
                        0,
                        "list retry failed for req={req:#x} retry_size={retry_size}: {:?}",
                        std::io::Error::last_os_error()
                    );
                    let out_io =
                        linux_uapi::dm_ioctl::read_from_bytes(&retry_buf[..ioctl_size as usize])
                            .unwrap();
                    if (out_io.flags & DM_BUFFER_FULL_FLAG) == 0 {
                        assert_eq!(out_io.version, full_io.version);
                        assert_eq!(out_io.data_start, ioctl_size);
                        assert!(out_io.data_size <= retry_size);
                        return (out_io, retry_buf);
                    }
                    assert!(retry_size < 64 * 1024, "retry loop exceeded max buffer size");
                    retry_size *= 2;
                }
            };

        let dm_name_offset = std::mem::offset_of!(linux_uapi::dm_name_list, name);
        let dm_target_versions_size = std::mem::size_of::<linux_uapi::dm_target_versions>();
        for small_size in [DM_IOCTL_DATA_SIZE_MIN, ioctl_size] {
            let (devices_io, devices_buf) = overflow_and_retry_list(DM_LIST_DEVICES, small_size);
            let mut observed_devs = HashSet::new();
            let mut cursor = devices_io.data_start as usize;
            let end = devices_io.data_size as usize;
            assert!(cursor < end, "expected non-empty DM_LIST_DEVICES payload");
            loop {
                let nl = linux_uapi::dm_name_list::read_from_bytes(
                    &devices_buf[cursor..cursor + std::mem::size_of::<linux_uapi::dm_name_list>()],
                )
                .unwrap();
                let dev_name = std::ffi::CStr::from_bytes_until_nul(
                    &devices_buf[cursor + dm_name_offset..end],
                )
                .unwrap()
                .to_str()
                .unwrap()
                .to_string();
                observed_devs.insert((dev_name, nl.dev));
                if nl.next == 0 {
                    break;
                }
                cursor += nl.next as usize;
                assert!(cursor < end);
            }
            assert!(observed_devs.contains(&(name_a_str.to_string(), dev_a)));
            assert!(observed_devs.contains(&(name_b_str.to_string(), dev_b)));

            let (versions_io, versions_buf) = overflow_and_retry_list(DM_LIST_VERSIONS, small_size);
            let mut version_names = Vec::new();
            let mut cursor = versions_io.data_start as usize;
            let end = versions_io.data_size as usize;
            assert!(cursor < end, "expected non-empty DM_LIST_VERSIONS payload");
            loop {
                let tv = linux_uapi::dm_target_versions::read_from_bytes(
                    &versions_buf[cursor..cursor + dm_target_versions_size],
                )
                .unwrap();
                let target_name = std::ffi::CStr::from_bytes_until_nul(
                    &versions_buf[cursor + dm_target_versions_size..end],
                )
                .unwrap()
                .to_str()
                .unwrap()
                .to_string();
                assert!(!target_name.is_empty());
                assert!(target_name.len() <= DM_MAX_TYPE_NAME as usize);
                version_names.push(target_name);
                if tv.next == 0 {
                    break;
                }
                cursor += tv.next as usize;
                assert!(cursor < end);
            }
            assert!(!version_names.is_empty());
        }
    }

    fn load_and_resume_dm_verity<'a>(
        dm_control: &'a std::fs::File,
        name: &str,
        sectors: u64,
        params: &str,
    ) -> (Vec<std::ffi::c_char>, DmDeviceGuard<'a>, u32) {
        let ioctl_size = std::mem::size_of::<linux_uapi::dm_ioctl>() as u32;
        let (c_name, guard) = create_dm_device_with_name(dm_control, name);
        let status = dm_dev_status_by_name(dm_control, &c_name);
        let minor = libc::minor(status.dev);

        let payload = build_target_payload(0, sectors, "verity", params, None);
        let mut load_buf =
            build_table_load_buf(&c_name, DM_READONLY_FLAG, 1, ioctl_size, None, &payload);
        assert_eq!(dm_table_load(dm_control, &mut load_buf), Ok(()));

        let mut resume_io = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut resume_io, c_name.clone());
        // SAFETY: `dm_control` is a valid open file descriptor and `resume_io` is initialized.
        let ret = unsafe {
            libc::ioctl(dm_control.as_raw_fd(), DM_DEV_SUSPEND.try_into().unwrap(), &mut resume_io)
        };
        assert_eq!(
            ret,
            0,
            "DM_DEV_SUSPEND failed for {name}: {:?}",
            std::io::Error::last_os_error()
        );
        (c_name, guard, minor)
    }

    fn sha256_verity_params(data_dev: &str, hash_dev: &str) -> (u64, String) {
        let root_hash = read_root_hash_sha256();
        let sectors = 68u64 * (DATA_BLOCK_SIZE as u64 / SECTOR_SIZE);
        let params = format!(
            "1 {data_dev} {hash_dev} {DATA_BLOCK_SIZE} {HASH_BLOCK_SIZE} 68 0 sha256 {root_hash} ffffffffffffffff 1 ignore_zero_blocks"
        );
        (sectors, params)
    }

    #[test]
    #[serial]
    fn dm_verity_pread_and_misaligned_preserves_valid_status() {
        let image_loop = ConfiguredLoopDevice::with_image("data/device_mapper_ext4.img");
        let hashtree_loop = ConfiguredLoopDevice::with_image("data/hashtree_sha256.txt");
        let dm_control = open_dm_control();
        let (sectors, params_str) =
            sha256_verity_params(&image_loop.dev_str(), &hashtree_loop.dev_str());
        let (c_name, _guard, dm_minor) =
            load_and_resume_dm_verity(&dm_control, "dm-test-pread", sectors, &params_str);

        let expected = std::fs::read("data/device_mapper_ext4.img").expect("read ext4 image");
        let dm_file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECT)
            .open(&format!("/dev/dm-{dm_minor}"))
            .expect("open dm");

        #[repr(C, align(4096))]
        struct PageAlignedBlock([u8; DATA_BLOCK_SIZE]);

        let mut block = PageAlignedBlock([0u8; DATA_BLOCK_SIZE]);
        dm_file.read_exact_at(&mut block.0, 0).expect("pread block 0");
        assert_eq!(&block.0[..], &expected[..DATA_BLOCK_SIZE]);
        dm_file.read_exact_at(&mut block.0, DATA_BLOCK_SIZE as u64).expect("pread block 1");
        assert_eq!(&block.0[..], &expected[DATA_BLOCK_SIZE..2 * DATA_BLOCK_SIZE]);

        // Misaligned pread length and misaligned pread offset both return EINVAL without marking
        // the verity target corrupted.
        assert_eq!(
            dm_file.read_at(&mut block.0[..100], 0).unwrap_err().raw_os_error(),
            Some(libc::EINVAL)
        );
        assert_eq!(
            dm_file.read_at(&mut block.0, SECTOR_SIZE).unwrap_err().raw_os_error(),
            Some(libc::EINVAL)
        );
        drop(dm_file);

        let ioctl_size = std::mem::size_of::<linux_uapi::dm_ioctl>() as u32;
        let spec_size = std::mem::size_of::<linux_uapi::dm_target_spec>() as u32;
        let total = (ioctl_size + spec_size + 8) as usize;
        let mut status_io = linux_uapi::dm_ioctl { ..Default::default() };
        init_io(&mut status_io, c_name);
        status_io.data_start = ioctl_size;
        status_io.data_size = total as u32;
        let mut buf = vec![0u8; total];
        buf[..ioctl_size as usize].copy_from_slice(status_io.as_bytes());
        // SAFETY: `dm_control` is a valid open file descriptor and `buf` is writable.
        let ret = unsafe {
            libc::ioctl(
                dm_control.as_raw_fd(),
                DM_TABLE_STATUS.try_into().unwrap(),
                buf.as_mut_ptr(),
            )
        };
        assert_eq!(ret, 0, "DM_TABLE_STATUS failed: {:?}", std::io::Error::last_os_error());
        let status =
            std::ffi::CStr::from_bytes_until_nul(&buf[(ioctl_size + spec_size) as usize..])
                .unwrap();
        assert_eq!(status.to_str().unwrap(), "V");
    }

    #[test]
    #[serial]
    fn dm_verity_nested_read_and_ioctl_delegation() {
        let image_loop = ConfiguredLoopDevice::with_image("data/device_mapper_ext4.img");
        let hashtree_loop = ConfiguredLoopDevice::with_image("data/hashtree_sha256.txt");
        let hashtree_dev = hashtree_loop.dev_str();
        let dm_control = open_dm_control();
        let (sectors, inner_params) = sha256_verity_params(&image_loop.dev_str(), &hashtree_dev);
        let (_inner_name, _inner_guard, inner_minor) =
            load_and_resume_dm_verity(&dm_control, "dm-test-nested-inner", sectors, &inner_params);

        let expected_image_loop_minor: u32 = image_loop.minor.try_into().unwrap();
        let inner_dev_path = format!("/dev/dm-{inner_minor}");
        let (_, outer_params) = sha256_verity_params(&inner_dev_path, &hashtree_dev);

        let (_outer_name, _outer_guard, outer_minor) =
            load_and_resume_dm_verity(&dm_control, "dm-test-nested-outer", sectors, &outer_params);

        let expected = std::fs::read("data/device_mapper_ext4.img").expect("read ext4 image");
        let outer_file = OpenOptions::new()
            .read(true)
            .open(&format!("/dev/dm-{outer_minor}"))
            .expect("open outer dm");

        let mut actual = vec![0u8; expected.len()];
        outer_file.read_exact_at(&mut actual, 0).expect("nested dm -> dm pread");
        assert_eq!(actual, expected);

        let mut loop_info = loop_info64::default();
        // SAFETY: `outer_file` is a valid block device fd and `loop_info` is writable.
        let ret = unsafe {
            libc::ioctl(
                outer_file.as_raw_fd(),
                LOOP_GET_STATUS64.try_into().unwrap(),
                &mut loop_info,
            )
        };
        assert_eq!(
            ret,
            0,
            "LOOP_GET_STATUS64 delegation failed: {:?}",
            std::io::Error::last_os_error()
        );
        assert_eq!(loop_info.lo_number, expected_image_loop_minor);
    }

    // Note: This test relies on Starnix allowing `DM_TABLE_LOAD` over an unbound loop device
    // and returning `ELOOP` across `dm -> loop -> dm`; Linux rejects loading a verity target
    // over an unbound 0-byte loop device, which future work on https://fxbug.dev/555172047
    // should note.
    #[test]
    #[serial]
    fn dm_verity_loop_cycle_returns_eloop() {
        struct LoopClearGuard<'a>(&'a std::fs::File);
        impl Drop for LoopClearGuard<'_> {
            fn drop(&mut self) {
                // SAFETY: `self.0` is a valid open loop device file descriptor.
                unsafe {
                    libc::ioctl(self.0.as_raw_fd(), LOOP_CLR_FD.try_into().unwrap());
                }
            }
        }

        let hashtree_loop = ConfiguredLoopDevice::with_image("data/hashtree_sha256.txt");
        let dm_control = open_dm_control();

        let loop_control_device =
            OpenOptions::new().read(true).write(true).open("/dev/loop-control").unwrap();
        // SAFETY: `loop_control_device` is a valid open `/dev/loop-control` file descriptor.
        let free_loop_minor = unsafe {
            libc::ioctl(loop_control_device.as_raw_fd(), LOOP_CTL_GET_FREE.try_into().unwrap())
        };
        assert!(
            free_loop_minor >= 0,
            "loop ctl get free ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );
        let loop_path = format!("/dev/loop{free_loop_minor}");
        let loop_file = OpenOptions::new().read(true).write(true).open(&loop_path).unwrap();

        let (cycle_sectors, cycle_params) =
            sha256_verity_params(&loop_path, &hashtree_loop.dev_str());

        let (_cycle_name, _cycle_dm_guard, cycle_minor) = load_and_resume_dm_verity(
            &dm_control,
            "dm-test-loop-cycle",
            cycle_sectors,
            &cycle_params,
        );
        let _loop_clear_guard = LoopClearGuard(&loop_file);
        let dm_cycle_file = OpenOptions::new()
            .read(true)
            .open(&format!("/dev/dm-{cycle_minor}"))
            .expect("open dm cycle device");

        // SAFETY: `loop_file` and `dm_cycle_file` are valid open file descriptors.
        let bind_ret = unsafe {
            libc::ioctl(
                loop_file.as_raw_fd(),
                LOOP_SET_FD.try_into().unwrap(),
                dm_cycle_file.as_raw_fd(),
            )
        };
        assert_eq!(bind_ret, 0, "LOOP_SET_FD failed: {:?}", std::io::Error::last_os_error());

        let mut buf = [0u8; DATA_BLOCK_SIZE];
        assert_eq!(
            dm_cycle_file.read_at(&mut buf, 0).unwrap_err().raw_os_error(),
            Some(libc::ELOOP)
        );
    }
}
