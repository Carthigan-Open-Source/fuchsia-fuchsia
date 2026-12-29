// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#[cfg(test)]
mod fscrypt_test {
    use fscrypt_shared::{
        FscryptOutput, fscrypt_add_key_arg, fscrypt_key_specifier, fscrypt_remove_key_arg,
    };
    use linux_uapi::{
        __FSCRYPT_ADD_KEY_FLAG_HW_WRAPPED, FS_IOC_ADD_ENCRYPTION_KEY, FS_IOC_ENABLE_VERITY,
        FS_IOC_GET_ENCRYPTION_POLICY, FS_IOC_GET_ENCRYPTION_POLICY_EX, FS_IOC_MEASURE_VERITY,
        FS_IOC_REMOVE_ENCRYPTION_KEY, FS_IOC_SET_ENCRYPTION_POLICY, FS_VERITY_HASH_ALG_SHA256,
        FSCRYPT_KEY_SPEC_TYPE_DESCRIPTOR, FSCRYPT_KEY_SPEC_TYPE_IDENTIFIER, FSCRYPT_MAX_KEY_SIZE,
        FSCRYPT_MODE_AES_256_CTS, FSCRYPT_MODE_AES_256_HCTR2, FSCRYPT_MODE_AES_256_XTS,
        FSCRYPT_POLICY_FLAG_IV_INO_LBLK_32, FSCRYPT_POLICY_FLAG_IV_INO_LBLK_64,
        FSCRYPT_POLICY_FLAGS_PAD_16, fscrypt_get_policy_ex_arg, fscrypt_policy_v1,
        fscrypt_policy_v2, fsverity_digest, fsverity_enable_arg,
    };
    use serial_test::serial;
    use std::env::VarError;
    use std::ffi::OsString;
    use std::io::{ErrorKind, Read};
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};
    use zerocopy::{FromBytes, IntoBytes};

    fn add_encryption_key(root_dir: &std::fs::File) -> (i32, Vec<u8>) {
        let key_spec =
            fscrypt_key_specifier { type_: FSCRYPT_KEY_SPEC_TYPE_IDENTIFIER, ..Default::default() };
        let arg = fscrypt_add_key_arg { key_spec: key_spec, raw_size: 64, ..Default::default() };
        let mut arg_vec = arg.as_bytes().to_vec();
        let mut random_vector: [u8; 64] = [0; 64];
        for i in 0..64 {
            let rand_u8: u8 = rand::random();
            random_vector[i] = rand_u8;
        }
        arg_vec.extend(random_vector);

        let ret = unsafe {
            libc::ioctl(
                root_dir.as_raw_fd(),
                FS_IOC_ADD_ENCRYPTION_KEY.try_into().unwrap(),
                arg_vec.as_mut_ptr(),
            )
        };
        (ret, arg_vec)
    }

    fn add_encryption_key_with_key_bytes(
        root_dir: &std::fs::File,
        raw_key: &[u8],
    ) -> (i32, Vec<u8>) {
        let key_spec =
            fscrypt_key_specifier { type_: FSCRYPT_KEY_SPEC_TYPE_IDENTIFIER, ..Default::default() };
        let arg = fscrypt_add_key_arg { key_spec: key_spec, raw_size: 64, ..Default::default() };
        let mut arg_vec = arg.as_bytes().to_vec();
        arg_vec.extend(raw_key);

        let ret = unsafe {
            libc::ioctl(
                root_dir.as_raw_fd(),
                FS_IOC_ADD_ENCRYPTION_KEY.try_into().unwrap(),
                arg_vec.as_mut_ptr(),
            )
        };
        (ret, arg_vec)
    }

    fn set_encryption_policy(dir: &std::fs::File, identifier: [u8; 16]) -> i32 {
        set_encryption_policy_with_flags(dir, identifier, FSCRYPT_POLICY_FLAGS_PAD_16 as u8)
    }

    fn set_encryption_policy_with_mode_and_flags(
        dir: &std::fs::File,
        identifier: [u8; 16],
        filenames_mode: u8,
        flags: u8,
    ) -> i32 {
        let policy = fscrypt_policy_v2 {
            version: 2,
            contents_encryption_mode: FSCRYPT_MODE_AES_256_XTS as u8,
            filenames_encryption_mode: filenames_mode,
            flags,
            master_key_identifier: identifier,
            ..Default::default()
        };
        // SAFETY:
        // - `dir` is an open `File`, so `dir.as_raw_fd()` is a valid fd.
        // - `&policy` is a valid pointer to a correctly initialized `fscrypt_policy_v2`.
        // - The `ioctl` command accepts a pointer to a `fscrypt_policy_v2` struct.
        unsafe {
            libc::ioctl(dir.as_raw_fd(), FS_IOC_SET_ENCRYPTION_POLICY.try_into().unwrap(), &policy)
        }
    }

    fn set_encryption_policy_with_flags(
        dir: &std::fs::File,
        identifier: [u8; 16],
        flags: u8,
    ) -> i32 {
        set_encryption_policy_with_mode_and_flags(
            dir,
            identifier,
            FSCRYPT_MODE_AES_256_CTS as u8,
            flags,
        )
    }

    fn set_encryption_policy_hctr2(dir: &std::fs::File, identifier: [u8; 16]) -> i32 {
        set_encryption_policy_hctr2_with_flags(dir, identifier, FSCRYPT_POLICY_FLAGS_PAD_16 as u8)
    }

    fn set_encryption_policy_hctr2_with_flags(
        dir: &std::fs::File,
        identifier: [u8; 16],
        flags: u8,
    ) -> i32 {
        set_encryption_policy_with_mode_and_flags(
            dir,
            identifier,
            FSCRYPT_MODE_AES_256_HCTR2 as u8,
            flags,
        )
    }

    fn get_encryption_policy_v2(dir: &std::fs::File) -> fscrypt_policy_v2 {
        let v2_size = std::mem::size_of::<fscrypt_policy_v2>() as u64;
        let mut ex_arg = fscrypt_get_policy_ex_arg { policy_size: v2_size, ..Default::default() };
        // SAFETY: `dir` is an open `File` and `&mut ex_arg` points to a valid
        // `fscrypt_get_policy_ex_arg` whose `policy_size` matches `fscrypt_policy_v2`.
        let ret = unsafe {
            libc::ioctl(
                dir.as_raw_fd(),
                FS_IOC_GET_ENCRYPTION_POLICY_EX.try_into().unwrap(),
                &mut ex_arg,
            )
        };
        assert_eq!(ret, 0, "GET_ENCRYPTION_POLICY_EX failed");
        assert_eq!(
            ex_arg.policy_size, v2_size,
            "unexpected policy_size from GET_ENCRYPTION_POLICY_EX"
        );
        // SAFETY: The ioctl succeeded with `v2_size` bytes on a v2-encrypted directory.
        unsafe { ex_arg.policy.v2 }
    }

    fn remove_encryption_key(root_dir: &std::fs::File, identifier: [u8; 16]) -> i32 {
        let ret = unsafe {
            let mut key_spec = fscrypt_key_specifier {
                type_: FSCRYPT_KEY_SPEC_TYPE_IDENTIFIER,
                ..Default::default()
            };
            key_spec.u.identifier.value = identifier;
            let mut remove_arg =
                fscrypt_remove_key_arg { key_spec: key_spec, ..Default::default() };

            libc::ioctl(
                root_dir.as_raw_fd(),
                FS_IOC_REMOVE_ENCRYPTION_KEY.try_into().unwrap(),
                &mut remove_arg,
            )
        };
        ret
    }

    fn get_root_path() -> Option<String> {
        // TODO(https://fxbug.dev/317285180): Once host syscall tests can be run in CQ with root
        // access, define MUTABLE_STORAGE for host tests.
        match std::env::var("MUTABLE_STORAGE") {
            Ok(root_path) => Some(root_path),
            Err(e) if e == VarError::NotPresent => None,
            Err(e) => panic!("fetching env var MUTABLE_STORAGE failed with {:?}", e),
        }
    }

    #[test]
    #[serial]
    fn remove_key_that_was_never_added() {
        let Some(root_path) = get_root_path() else { return };
        let root_dir = std::fs::File::open(&root_path).expect("open failed");
        let mut random_vector: [u8; 16] = [0; 16];
        for i in 0..16 {
            let rand_u8: u8 = rand::random();
            random_vector[i] = rand_u8;
        }
        let ret = remove_encryption_key(&root_dir, random_vector);
        assert!(
            ret != 0,
            "remove encryption key ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );
    }

    fn get_child_binary_path() -> std::path::PathBuf {
        std::path::PathBuf::from("data/fscrypt_test")
    }

    #[test]
    #[serial]
    fn remove_key_added_by_different_user_non_root() {
        let Some(_) = get_root_path() else { return };
        let child_binary_path = get_child_binary_path();

        let output = std::process::Command::new(child_binary_path)
            .args(["--uid", "1000", "add"])
            .output()
            .expect("add encryption key failed");
        let output_str = String::from_utf8_lossy(&output.stdout);
        let fscrypt_output: FscryptOutput = serde_json::from_str(&output_str).unwrap();
        assert!(output.status.success(), "{:#?}", output.status);

        let child_binary_path = get_child_binary_path();
        let output = std::process::Command::new(child_binary_path)
            .args([
                "--uid",
                "2000",
                "remove",
                "--identifier",
                &hex::encode(fscrypt_output.identifier),
                "--should-fail",
                "true",
            ])
            .output()
            .expect("remove encryption key failed");
        assert!(output.status.success(), "{:#?}", output.status);

        // Cleanup
        let child_binary_path = get_child_binary_path();
        let output = std::process::Command::new(child_binary_path)
            .args([
                "--uid",
                "1000",
                "remove",
                "--identifier",
                &hex::encode(fscrypt_output.identifier),
                "--should-fail",
                "false",
            ])
            .output()
            .expect("remove encryption key failed");
        assert!(output.status.success(), "{:#?}", output.status);
    }

    #[test]
    #[serial]
    fn remove_key_added_by_different_user_root() {
        let Some(_) = get_root_path() else { return };
        let child_binary_path = get_child_binary_path();

        let output = std::process::Command::new(child_binary_path)
            .args(["--uid", "1000", "add"])
            .output()
            .expect("add encryption key failed");
        let output_str = String::from_utf8_lossy(&output.stdout);
        let fscrypt_output: FscryptOutput = serde_json::from_str(&output_str).unwrap();
        assert!(output.status.success(), "{:#?}", output.status);
        let root_dir =
            std::fs::File::open(&std::env::var("MUTABLE_STORAGE").unwrap()).expect("open failed");
        let ret = remove_encryption_key(&root_dir, fscrypt_output.identifier);

        assert!(
            ret != 0,
            "remove encryption key ioctl should have failed: {:?}",
            std::io::Error::last_os_error()
        );

        // Cleanup
        let child_binary_path = get_child_binary_path();
        let output = std::process::Command::new(child_binary_path)
            .args([
                "--uid",
                "1000",
                "remove",
                "--identifier",
                &hex::encode(fscrypt_output.identifier),
                "--should-fail",
                "false",
            ])
            .output()
            .expect("remove encryption key failed");
        assert!(output.status.success(), "{:#?}", output.status);
    }

    #[test]
    #[ignore] // TODO(https://fxbug.dev/359885449) use expectations
    #[serial]
    // TODO(https://fxbug.dev/358420498) Purge the key manager on FS_IOC_REMOVE_ENCRYPTION_KEY
    fn user_reads_directory_unlocked_by_different_user() {
        let Some(root_path) = get_root_path() else { return };
        let dir_path = std::path::Path::new(&root_path).join("my_dir");
        std::fs::create_dir_all(dir_path.clone()).unwrap();

        let child_binary_path = get_child_binary_path();

        std::os::unix::fs::chown(dir_path.clone(), Some(1000), Some(1000)).expect("chown failed");
        let output = std::process::Command::new(child_binary_path)
            .args(["--uid", "1000", "add"])
            .output()
            .expect("set encryption policy failed");
        let output_str = String::from_utf8_lossy(&output.stdout);
        let fscrypt_output: FscryptOutput = serde_json::from_str(&output_str).unwrap();
        assert!(output.status.success(), "{:#?}", output.status);

        let child_binary_path = get_child_binary_path();
        let output = std::process::Command::new(child_binary_path)
            .args([
                "--uid",
                "1000",
                "set",
                "--should-fail",
                "false",
                "--identifier",
                &hex::encode(fscrypt_output.identifier),
            ])
            .output()
            .expect("set encryption policy failed");
        assert!(output.status.success(), "{:#?}", output.status);
        std::fs::create_dir(dir_path.join("subdir")).unwrap();

        let child_binary_path = get_child_binary_path();
        let output = std::process::Command::new(child_binary_path)
            .args(["--uid", "2000", "read", "--locked", "false"])
            .output()
            .expect("set encryption policy failed");
        assert!(output.status.success(), "{:#?}", output.status);

        let child_binary_path = get_child_binary_path();
        let output = std::process::Command::new(child_binary_path)
            .args([
                "--uid",
                "1000",
                "remove",
                "--identifier",
                &hex::encode(fscrypt_output.identifier),
                "--should-fail",
                "false",
            ])
            .output()
            .expect("remove encryption key failed");
        assert!(output.status.success(), "{:#?}", output.status);

        let child_binary_path = get_child_binary_path();
        let output = std::process::Command::new(child_binary_path)
            .args(["--uid", "2000", "read", "--locked", "true"])
            .output()
            .expect("set encryption policy failed");
        assert!(output.status.success(), "{:#?}", output.status);
        std::fs::remove_dir_all(dir_path).expect("failed to remove my_dir");
    }

    #[test]
    #[ignore] // TODO(https://fxbug.dev/359885449) use expectations
    #[serial]
    // TODO(https://fxbug.dev/358420498) Purge the key manager on FS_IOC_REMOVE_ENCRYPTION_KEY
    fn readdir_encrypted_directory_name() {
        let Some(root_path) = get_root_path() else { return };
        let root_dir = std::fs::File::open(&root_path).expect("open failed");
        let dir_path = std::path::Path::new(&root_path).join("my_dir");
        std::fs::create_dir_all(dir_path.clone()).unwrap();
        let dir = std::fs::File::open(dir_path.clone()).unwrap();
        let (ret, arg_vec) = add_encryption_key(&root_dir);
        assert!(ret == 0, "add encryption key ioctl failed: {:?}", std::io::Error::last_os_error());
        let (arg_struct_bytes, _) = arg_vec.split_at(std::mem::size_of::<fscrypt_add_key_arg>());
        let arg_struct = fscrypt_add_key_arg::read_from_bytes(arg_struct_bytes).unwrap();
        let ret = unsafe { set_encryption_policy(&dir, arg_struct.key_spec.u.identifier.value) };
        assert!(
            ret == 0,
            "set encryption policy ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );
        std::fs::create_dir_all(dir_path.clone().join("subdir/subsubdir"))
            .expect("failed to create subdir");

        drop(dir);
        let ret =
            unsafe { remove_encryption_key(&root_dir, arg_struct.key_spec.u.identifier.value) };
        assert!(
            ret == 0,
            "remove encryption key ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );
        let entries = std::fs::read_dir(dir_path.clone()).expect("readdir failed");
        let mut count = 0;
        let mut encrypted_dir_name = OsString::new();
        for entry in entries {
            let entry = entry.expect("invalid entry");
            assert!(entry.file_name() != "subdir");
            encrypted_dir_name = entry.file_name();
            count += 1;
        }
        assert_eq!(count, 1);

        std::fs::read_dir(dir_path.clone().join("subdir")).expect_err(
            "should not be able to readdir locked encrypted directory
                    with its plaintext filename",
        );

        let entries = std::fs::read_dir(dir_path.join(encrypted_dir_name))
            .expect("readdir of encrypted subdir failed");
        let mut count = 0;
        for entry in entries {
            let entry = entry.expect("invalid entry");
            assert!(entry.file_name() != "subsubdir");
            count += 1;
        }
        assert_eq!(count, 1);
        std::fs::remove_dir_all(dir_path).expect("failed to remove my_dir");
    }

    #[test]
    #[ignore] // TODO(https://fxbug.dev/359885449) use expectations
    #[serial]
    // TODO(https://fxbug.dev/358420498) Purge the key manager on FS_IOC_REMOVE_ENCRYPTION_KEY
    fn read_file_contents_from_handle_created_before_remove_encryption_key() {
        let Some(root_path) = get_root_path() else { return };
        let root_dir = std::fs::File::open(&root_path).expect("open failed");
        let dir_path = std::path::Path::new(&root_path).join("my_dir");
        std::fs::create_dir_all(dir_path.clone()).unwrap();
        let dir = std::fs::File::open(dir_path.clone()).unwrap();
        let (ret, arg_vec) = add_encryption_key(&root_dir);
        assert!(ret == 0, "add encryption key ioctl failed: {:?}", std::io::Error::last_os_error());
        let (arg_struct_bytes, _) = arg_vec.split_at(std::mem::size_of::<fscrypt_add_key_arg>());
        let arg_struct = fscrypt_add_key_arg::read_from_bytes(arg_struct_bytes).unwrap();
        let ret = unsafe { set_encryption_policy(&dir, arg_struct.key_spec.u.identifier.value) };
        assert!(
            ret == 0,
            "set encryption policy ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );
        std::fs::write(dir_path.clone().join("file.txt"), "file_contents")
            .expect("create or write failed on file.txt");
        let file = std::fs::File::open(dir_path.clone().join("file.txt")).unwrap();
        let ret =
            unsafe { remove_encryption_key(&root_dir, arg_struct.key_spec.u.identifier.value) };

        assert!(
            ret == 0,
            "remove encryption key ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );
        let buf = std::fs::read(dir_path.join("file.txt")).expect("read file failed");
        assert_eq!(buf.as_bytes(), "file_contents".as_bytes());

        drop(file);
        let ret =
            unsafe { remove_encryption_key(&root_dir, arg_struct.key_spec.u.identifier.value) };
        assert!(
            ret == 0,
            "remove encryption key ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );
        std::fs::read(dir_path.join("file.txt"))
            .expect_err("should not be able to read locked file");
        std::fs::remove_dir_all(dir_path).expect("failed to remove my_dir");
    }

    #[test]
    #[ignore] // TODO(https://fxbug.dev/359885449) use expectations
    #[serial]
    // TODO(https://fxbug.dev/358420498) Purge the key manager on FS_IOC_REMOVE_ENCRYPTION_KEY
    fn readdir_locked_directory() {
        let Some(root_path) = get_root_path() else { return };
        let root_dir = std::fs::File::open(&root_path).expect("open failed");
        let dir_path = std::path::Path::new(&root_path).join("my_dir");
        std::fs::create_dir_all(dir_path.clone()).unwrap();
        let dir = std::fs::File::open(dir_path.clone()).unwrap();
        let (ret, arg_vec) = add_encryption_key(&root_dir);
        assert!(ret == 0, "add encryption key ioctl failed: {:?}", std::io::Error::last_os_error());
        let (arg_struct_bytes, _) = arg_vec.split_at(std::mem::size_of::<fscrypt_add_key_arg>());
        let arg_struct = fscrypt_add_key_arg::read_from_bytes(arg_struct_bytes).unwrap();
        let ret = unsafe { set_encryption_policy(&dir, arg_struct.key_spec.u.identifier.value) };
        assert!(
            ret == 0,
            "set encryption policy ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );
        std::fs::create_dir(dir_path.clone().join("subdir")).expect("failed to create subdir");
        let ret =
            unsafe { remove_encryption_key(&root_dir, arg_struct.key_spec.u.identifier.value) };
        assert!(
            ret == 0,
            "remove encryption key ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );
        let entries = std::fs::read_dir(dir_path.clone()).expect("readdir failed");
        let mut count = 0;
        for entry in entries {
            let entry = entry.expect("invalid entry");
            assert!(entry.file_name() == "subdir");
            count += 1;
        }
        assert_eq!(count, 1);

        drop(dir);
        let ret =
            unsafe { remove_encryption_key(&root_dir, arg_struct.key_spec.u.identifier.value) };
        assert!(
            ret == 0,
            "remove encryption key ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );
        let entries = std::fs::read_dir(dir_path.clone()).expect("readdir failed");
        let mut count = 0;
        for entry in entries {
            let entry = entry.expect("invalid entry");
            assert!(entry.file_name() != "subdir");
            count += 1;
        }
        assert_eq!(count, 1);
        std::fs::remove_dir_all(dir_path).expect("failed to remove my_dir");
    }

    #[test]
    #[serial]
    fn set_encryption_policy_with_fake_identifier_non_root() {
        let Some(root_path) = get_root_path() else { return };
        let dir_path = std::path::Path::new(&root_path).join("my_dir");
        std::fs::create_dir_all(dir_path.clone()).unwrap();
        let mut random_vector: [u8; 16] = [0; 16];
        for i in 0..16 {
            let rand_u8: u8 = rand::random();
            random_vector[i] = rand_u8;
        }

        std::os::unix::fs::chown(dir_path.clone(), Some(2000), Some(2000)).expect("chown failed");
        let child_binary_path = get_child_binary_path();
        let output = std::process::Command::new(child_binary_path)
            .args([
                "--uid",
                "2000",
                "set",
                "--should-fail",
                "true",
                "--identifier",
                &hex::encode(random_vector),
            ])
            .output()
            .expect("set encryption policy failed");

        assert!(output.status.success(), "{:#?}", output.status);
        std::fs::remove_dir_all(dir_path).expect("failed to remove my_dir");
    }

    #[test]
    #[ignore] // TODO(https://fxbug.dev/359885449) use expectations
    #[serial]
    // TODO(https://fxbug.dev/358420498) Purge the key manager on FS_IOC_REMOVE_ENCRYPTION_KEY
    fn set_encryption_policy_with_fake_identifier_root() {
        let Some(root_path) = get_root_path() else { return };
        let dir_path = std::path::Path::new(&root_path).join("my_dir");
        std::fs::create_dir_all(dir_path.clone()).unwrap();
        let dir = std::fs::File::open(dir_path.clone()).unwrap();
        let mut random_vector: [u8; 16] = [0; 16];
        for i in 0..16 {
            let rand_u8: u8 = rand::random();
            random_vector[i] = rand_u8;
        }
        let ret = set_encryption_policy(&dir, random_vector);
        assert!(
            ret == 0,
            "set encryption policy ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );
        std::fs::remove_dir_all(dir_path).expect("failed to remove my_dir");
    }

    #[test]
    #[serial]
    fn set_encryption_policy_with_unknown_flags() {
        let Some(root_path) = get_root_path() else { return };
        let root_dir = std::fs::File::open(&root_path).expect("open failed");
        let dir_path = std::path::Path::new(&root_path).join("unknown_flags_dir");
        std::fs::create_dir_all(dir_path.clone()).unwrap();
        let dir = std::fs::File::open(dir_path.clone()).unwrap();

        let (ret, arg_vec) = add_encryption_key(&root_dir);
        assert!(ret == 0, "add encryption key ioctl failed: {:?}", std::io::Error::last_os_error());
        let (arg_struct_bytes, _) = arg_vec.split_at(std::mem::size_of::<fscrypt_add_key_arg>());
        let arg_struct = fscrypt_add_key_arg::read_from_bytes(arg_struct_bytes).unwrap();
        // SAFETY: `arg_struct` was returned by `add_encryption_key`, which initializes `type_` to `FSCRYPT_KEY_SPEC_TYPE_IDENTIFIER`. Therefore, reading `identifier.value` from the union is safe.
        let identifier = unsafe { arg_struct.key_spec.u.identifier.value };

        // 0x80 is not a policy flag defined by Linux, so the policy must be rejected.
        let ret = set_encryption_policy_with_flags(&dir, identifier, 0x80);
        assert_eq!(ret, -1);
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EINVAL));

        // The rejected policy must not have been applied to the directory.
        let ret = set_encryption_policy(&dir, identifier);
        assert!(
            ret == 0,
            "set encryption policy ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );

        let ret = remove_encryption_key(&root_dir, identifier);
        assert!(
            ret == 0,
            "remove encryption key ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );
        std::fs::remove_dir_all(dir_path).expect("failed to remove unknown_flags_dir");
    }

    #[test]
    #[serial]
    fn hard_link_encrypted_file_into_unencrypted_dir() {
        let Some(root_path) = get_root_path() else { return };
        let root_dir = std::fs::File::open(&root_path).expect("open failed");
        let unencrypted_dir_path = std::path::Path::new(&root_path).join("unencrypted");
        std::fs::create_dir_all(unencrypted_dir_path.clone()).unwrap();

        let encrypted_dir_path = std::path::Path::new(&root_path).join("encrypted");
        std::fs::create_dir_all(encrypted_dir_path.clone()).unwrap();

        let dir = std::fs::File::open(encrypted_dir_path.clone()).unwrap();
        let (ret, arg_vec) = add_encryption_key(&root_dir);
        assert!(ret == 0, "add encryption key ioctl failed: {:?}", std::io::Error::last_os_error());
        let (arg_struct_bytes, _) = arg_vec.split_at(std::mem::size_of::<fscrypt_add_key_arg>());
        let arg_struct_1 = fscrypt_add_key_arg::read_from_bytes(arg_struct_bytes).unwrap();

        let ret = unsafe { set_encryption_policy(&dir, arg_struct_1.key_spec.u.identifier.value) };
        assert!(
            ret == 0,
            "set encryption policy ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );
        std::fs::File::create_new(encrypted_dir_path.clone().join("file"))
            .expect("failed to create file in encrypted directory");

        let ret =
            unsafe { remove_encryption_key(&root_dir, arg_struct_1.key_spec.u.identifier.value) };
        assert!(
            ret == 0,
            "remove encryption key ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );

        let entries = std::fs::read_dir(encrypted_dir_path.clone()).expect("readdir failed");
        let mut encrypted_file_name = OsString::new();
        let mut count = 0;
        for entry in entries {
            let entry = entry.expect("invalid entry");
            encrypted_file_name = entry.file_name();
            count += 1;
        }
        assert_eq!(count, 1);

        std::fs::hard_link(
            encrypted_dir_path.join(encrypted_file_name),
            unencrypted_dir_path.clone().join("file"),
        )
        .expect("failed to hard link an encrypted file into an unencrypted directory ");

        let _ =
            std::fs::metadata(unencrypted_dir_path.clone().join("file")).expect("metadata failed");
        std::fs::File::open(unencrypted_dir_path.clone().join("file"))
            .expect_err("opening a locked encrypted file should fail");

        std::fs::remove_dir_all(unencrypted_dir_path).expect("failed to remove unencrypted dir");
        std::fs::remove_dir_all(encrypted_dir_path).expect("failed to remove encrypted dir");
    }

    #[test]
    #[serial]
    fn hard_link_unencrypted_file_into_encrypted_dir() {
        let Some(root_path) = get_root_path() else { return };
        let root_dir = std::fs::File::open(&root_path).expect("open failed");
        let unencrypted_dir_path = std::path::Path::new(&root_path).join("unencrypted");
        std::fs::create_dir_all(unencrypted_dir_path.clone()).unwrap();
        std::fs::File::create_new(unencrypted_dir_path.clone().join("file"))
            .expect("failed to create file in unencrypted directory");

        let encrypted_dir_path = std::path::Path::new(&root_path).join("encrypted");
        std::fs::create_dir_all(encrypted_dir_path.clone()).unwrap();

        let dir = std::fs::File::open(encrypted_dir_path.clone()).unwrap();
        let (ret, arg_vec) = add_encryption_key(&root_dir);
        assert!(ret == 0, "add encryption key ioctl failed: {:?}", std::io::Error::last_os_error());
        let (arg_struct_bytes, _) = arg_vec.split_at(std::mem::size_of::<fscrypt_add_key_arg>());
        let arg_struct_1 = fscrypt_add_key_arg::read_from_bytes(arg_struct_bytes).unwrap();

        let ret = unsafe { set_encryption_policy(&dir, arg_struct_1.key_spec.u.identifier.value) };
        assert!(
            ret == 0,
            "set encryption policy ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );

        std::fs::hard_link(
            unencrypted_dir_path.join("file"),
            encrypted_dir_path.clone().join("subdir"),
        )
        .expect_err(
            "hard linking an unencrypted file into an encrypted directory should fail with EXDEV",
        );

        let ret =
            unsafe { remove_encryption_key(&root_dir, arg_struct_1.key_spec.u.identifier.value) };
        assert!(
            ret == 0,
            "remove encryption key ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );
        std::fs::remove_dir_all(unencrypted_dir_path).expect("failed to remove unencrypted dir");
        std::fs::remove_dir_all(encrypted_dir_path).expect("failed to remove encrypted dir");
    }

    #[test]
    #[serial]
    fn rename_unencrypted_file_into_encrypted_dir() {
        let Some(root_path) = get_root_path() else { return };
        let root_dir = std::fs::File::open(&root_path).expect("open failed");
        let unencrypted_dir_path = std::path::Path::new(&root_path).join("rename_unencrypted");
        std::fs::create_dir_all(unencrypted_dir_path.clone()).unwrap();
        std::fs::File::create_new(unencrypted_dir_path.clone().join("file"))
            .expect("failed to create file in unencrypted directory");

        let encrypted_dir_path = std::path::Path::new(&root_path).join("rename_encrypted");
        std::fs::create_dir_all(encrypted_dir_path.clone()).unwrap();

        let dir = std::fs::File::open(encrypted_dir_path.clone()).unwrap();
        let (ret, arg_vec) = add_encryption_key(&root_dir);
        assert!(ret == 0, "add encryption key failed: {:?}", std::io::Error::last_os_error());
        let (arg_struct_bytes, _) = arg_vec.split_at(std::mem::size_of::<fscrypt_add_key_arg>());
        let arg_struct_1 = fscrypt_add_key_arg::read_from_bytes(arg_struct_bytes).unwrap();

        let ret = set_encryption_policy(&dir, unsafe { arg_struct_1.key_spec.u.identifier.value });
        assert!(
            ret == 0,
            "set encryption policy ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );

        let err =
            std::fs::rename(unencrypted_dir_path.join("file"), encrypted_dir_path.join("file"))
                .expect_err("renaming unencrypted file into encrypted dir should fail with EXDEV");
        assert_eq!(err.raw_os_error(), Some(libc::EXDEV));

        let ret =
            remove_encryption_key(&root_dir, unsafe { arg_struct_1.key_spec.u.identifier.value });
        assert!(
            ret == 0,
            "remove encryption key ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );
        std::fs::remove_dir_all(unencrypted_dir_path).expect("failed to remove unencrypted dir");
        std::fs::remove_dir_all(encrypted_dir_path).expect("failed to remove encrypted dir");
    }

    #[test]
    #[serial]
    fn rename_encrypted_file_into_unencrypted_dir() {
        let Some(root_path) = get_root_path() else { return };
        let root_dir = std::fs::File::open(&root_path).expect("open failed");
        let unencrypted_dir_path = std::path::Path::new(&root_path).join("rename_unencrypted_2");
        std::fs::create_dir_all(unencrypted_dir_path.clone()).unwrap();

        let encrypted_dir_path = std::path::Path::new(&root_path).join("rename_encrypted_2");
        std::fs::create_dir_all(encrypted_dir_path.clone()).unwrap();

        let dir = std::fs::File::open(encrypted_dir_path.clone()).unwrap();
        let (ret, arg_vec) = add_encryption_key(&root_dir);
        assert!(ret == 0, "add encryption key failed: {:?}", std::io::Error::last_os_error());
        let (arg_struct_bytes, _) = arg_vec.split_at(std::mem::size_of::<fscrypt_add_key_arg>());
        let arg_struct_1 = fscrypt_add_key_arg::read_from_bytes(arg_struct_bytes).unwrap();

        let ret = set_encryption_policy(&dir, unsafe { arg_struct_1.key_spec.u.identifier.value });
        assert!(
            ret == 0,
            "set encryption policy ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );
        std::fs::File::create_new(encrypted_dir_path.clone().join("file"))
            .expect("failed to create file in encrypted directory");

        let err =
            std::fs::rename(encrypted_dir_path.join("file"), unencrypted_dir_path.join("file"))
                .expect_err("renaming encrypted file into unencrypted dir should fail with EXDEV");
        assert_eq!(err.raw_os_error(), Some(libc::EXDEV));

        let ret =
            remove_encryption_key(&root_dir, unsafe { arg_struct_1.key_spec.u.identifier.value });
        assert!(
            ret == 0,
            "remove encryption key ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );
        std::fs::remove_dir_all(unencrypted_dir_path).expect("failed to remove unencrypted dir");
        std::fs::remove_dir_all(encrypted_dir_path).expect("failed to remove encrypted dir");
    }

    #[test]
    #[ignore] // TODO(https://fxbug.dev/359885449) use expectations
    #[serial]
    // TODO(https://fxbug.dev/358420498) Purge the key manager on FS_IOC_REMOVE_ENCRYPTION_KEY
    fn hard_link_encrypted_file_into_second_dir_encrypted_with_same_policy() {
        let Some(root_path) = get_root_path() else { return };
        let root_dir = std::fs::File::open(&root_path).expect("open failed");
        let encrypted_1_dir_path = std::path::Path::new(&root_path).join("encrypted_1");
        std::fs::create_dir_all(encrypted_1_dir_path.clone()).unwrap();

        let encrypted_2_dir_path = std::path::Path::new(&root_path).join("encrypted_2");
        std::fs::create_dir_all(encrypted_2_dir_path.clone()).unwrap();

        let (ret, arg_vec) = add_encryption_key(&root_dir);
        assert!(ret == 0, "add encryption key ioctl failed: {:?}", std::io::Error::last_os_error());
        let (arg_struct_bytes, arg_struct_raw_key) =
            arg_vec.split_at(std::mem::size_of::<fscrypt_add_key_arg>());
        let arg_struct_1 = fscrypt_add_key_arg::read_from_bytes(arg_struct_bytes).unwrap();

        let dir_1 = std::fs::File::open(encrypted_1_dir_path.clone()).unwrap();
        let dir_2 = std::fs::File::open(encrypted_2_dir_path.clone()).unwrap();

        let ret =
            unsafe { set_encryption_policy(&dir_1, arg_struct_1.key_spec.u.identifier.value) };
        assert!(
            ret == 0,
            "set encryption policy ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );

        std::fs::File::create_new(encrypted_1_dir_path.clone().join("file"))
            .expect("failed to create file in unencrypted directory");

        let ret =
            unsafe { set_encryption_policy(&dir_2, arg_struct_1.key_spec.u.identifier.value) };
        assert!(
            ret == 0,
            "set encryption policy ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );

        let ret =
            unsafe { remove_encryption_key(&root_dir, arg_struct_1.key_spec.u.identifier.value) };
        assert!(
            ret == 0,
            "remove encryption key ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );

        std::fs::hard_link(
            encrypted_1_dir_path.join("file"),
            encrypted_2_dir_path.clone().join("subdir"),
        )
        .expect_err(
            "hard linking between two directories encrypted with the same policy should fail if
                they are locked",
        );

        let (ret, _) = add_encryption_key_with_key_bytes(&root_dir, arg_struct_raw_key);
        assert!(ret == 0, "add encryption key ioctl failed: {:?}", std::io::Error::last_os_error());

        std::fs::hard_link(
            encrypted_1_dir_path.join("file"),
            encrypted_2_dir_path.clone().join("subdir"),
        )
        .expect(
            "failed to hard link a file from an encrypted directory into another directory
                encrypted with the same policy",
        );

        let ret =
            unsafe { remove_encryption_key(&root_dir, arg_struct_1.key_spec.u.identifier.value) };
        assert!(
            ret == 0,
            "remove encryption key ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );
        std::fs::remove_dir_all(encrypted_1_dir_path).expect("failed to remove unencrypted dir");
        std::fs::remove_dir_all(encrypted_2_dir_path).expect("failed to remove encrypted dir");
    }

    #[test]
    #[ignore] // TODO(https://fxbug.dev/359885449) use expectations
    #[serial]
    // TODO(https://fxbug.dev/358420498) Purge the key manager on FS_IOC_REMOVE_ENCRYPTION_KEY
    fn rename_in_locked_encrypted_directory_fails() {
        let Some(root_path) = get_root_path() else { return };
        let root_dir = std::fs::File::open(&root_path).expect("open failed");
        let encrypted_dir_path = std::path::Path::new(&root_path).join("rename_locked_encrypted");
        std::fs::create_dir_all(encrypted_dir_path.clone()).unwrap();

        let dir = std::fs::File::open(encrypted_dir_path.clone()).unwrap();
        let (ret, arg_vec) = add_encryption_key(&root_dir);
        assert!(ret == 0, "add encryption key failed: {:?}", std::io::Error::last_os_error());
        let (arg_struct_bytes, _) = arg_vec.split_at(std::mem::size_of::<fscrypt_add_key_arg>());
        let arg_struct_1 = fscrypt_add_key_arg::read_from_bytes(arg_struct_bytes).unwrap();

        let ret = set_encryption_policy(&dir, unsafe { arg_struct_1.key_spec.u.identifier.value });
        assert!(
            ret == 0,
            "set encryption policy ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );

        std::fs::File::create_new(encrypted_dir_path.clone().join("file"))
            .expect("failed to create file in encrypted directory");

        let ret =
            remove_encryption_key(&root_dir, unsafe { arg_struct_1.key_spec.u.identifier.value });
        assert!(
            ret == 0,
            "remove encryption key ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );

        let err = std::fs::rename(
            encrypted_dir_path.join("file"),
            encrypted_dir_path.join("file_renamed"),
        )
        .expect_err("renaming inside locked encrypted directory should fail with ENOKEY");
        assert_eq!(err.raw_os_error(), Some(libc::ENOKEY));

        std::fs::remove_dir_all(encrypted_dir_path).expect("failed to remove encrypted dir");
    }

    #[test]
    #[serial]
    fn hard_link_encrypted_file_into_second_dir_encrypted_with_different_policy() {
        let Some(root_path) = get_root_path() else { return };
        let root_dir = std::fs::File::open(&root_path).expect("open failed");
        let encrypted_1_dir_path = std::path::Path::new(&root_path).join("encrypted_1");
        std::fs::create_dir_all(encrypted_1_dir_path.clone()).unwrap();

        let encrypted_2_dir_path = std::path::Path::new(&root_path).join("encrypted_2");
        std::fs::create_dir_all(encrypted_2_dir_path.clone()).unwrap();

        let (ret, arg_vec) = add_encryption_key(&root_dir);
        assert!(ret == 0, "add encryption key ioctl failed: {:?}", std::io::Error::last_os_error());
        let (arg_struct_bytes, _) = arg_vec.split_at(std::mem::size_of::<fscrypt_add_key_arg>());
        let arg_struct_1 = fscrypt_add_key_arg::read_from_bytes(arg_struct_bytes).unwrap();

        let dir_1 = std::fs::File::open(encrypted_1_dir_path.clone()).unwrap();
        let dir_2 = std::fs::File::open(encrypted_2_dir_path.clone()).unwrap();

        let ret =
            unsafe { set_encryption_policy(&dir_1, arg_struct_1.key_spec.u.identifier.value) };
        assert!(
            ret == 0,
            "set encryption policy ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );

        std::fs::File::create_new(encrypted_1_dir_path.clone().join("file"))
            .expect("failed to create file in unencrypted directory");

        let ret = unsafe {
            set_encryption_policy_hctr2(&dir_2, arg_struct_1.key_spec.u.identifier.value)
        };
        assert!(
            ret == 0,
            "set encryption policy ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );

        std::fs::hard_link(
            encrypted_1_dir_path.join("file"),
            encrypted_2_dir_path.clone().join("subdir"),
        )
        .expect(
            "hard linking a file in encrypted directory into a second encrypted directory with a
                different policy should fail",
        );

        let ret =
            unsafe { remove_encryption_key(&root_dir, arg_struct_1.key_spec.u.identifier.value) };
        assert!(
            ret == 0,
            "remove encryption key ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );
        std::fs::remove_dir_all(encrypted_1_dir_path).expect("failed to remove unencrypted dir");
        std::fs::remove_dir_all(encrypted_2_dir_path).expect("failed to remove encrypted dir");
    }

    #[test]
    #[serial]
    fn set_encryption_policy_on_directory_encrypted_with_different_policy() {
        let Some(root_path) = get_root_path() else { return };
        let root_dir = std::fs::File::open(&root_path).expect("open failed");
        let dir_path = std::path::Path::new(&root_path).join("my_dir");
        std::fs::create_dir_all(dir_path.clone()).unwrap();

        let dir = std::fs::File::open(dir_path.clone()).unwrap();
        let (ret, arg_vec) = add_encryption_key(&root_dir);
        assert!(ret == 0, "add encryption key ioctl failed: {:?}", std::io::Error::last_os_error());
        let (arg_struct_bytes, _) = arg_vec.split_at(std::mem::size_of::<fscrypt_add_key_arg>());
        let arg_struct_1 = fscrypt_add_key_arg::read_from_bytes(arg_struct_bytes).unwrap();

        let ret = unsafe { set_encryption_policy(&dir, arg_struct_1.key_spec.u.identifier.value) };

        assert!(
            ret == 0,
            "set encryption policy ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );

        let (ret, arg_vec) = add_encryption_key(&root_dir);
        assert!(ret == 0, "add encryption key ioctl failed: {:?}", std::io::Error::last_os_error());
        let (arg_struct_bytes, _) = arg_vec.split_at(std::mem::size_of::<fscrypt_add_key_arg>());
        let arg_struct_2 = fscrypt_add_key_arg::read_from_bytes(arg_struct_bytes).unwrap();
        let ret = unsafe { set_encryption_policy(&dir, arg_struct_2.key_spec.u.identifier.value) };

        assert!(
            ret != 0,
            "set encryption policy ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );

        // Cleanup
        let ret =
            unsafe { remove_encryption_key(&root_dir, arg_struct_1.key_spec.u.identifier.value) };
        assert!(
            ret == 0,
            "remove encryption key ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );

        let ret =
            unsafe { remove_encryption_key(&root_dir, arg_struct_2.key_spec.u.identifier.value) };
        assert!(
            ret == 0,
            "remove encryption key ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );
        std::fs::remove_dir_all(dir_path).expect("failed to remove my_dir");
    }

    #[test]
    #[serial]
    fn set_encryption_policy_on_directory_encrypted_with_same_policy() {
        let Some(root_path) = get_root_path() else { return };
        let root_dir = std::fs::File::open(&root_path).expect("open failed");
        let dir_path = std::path::Path::new(&root_path).join("same_policy_dir");
        std::fs::create_dir_all(dir_path.clone()).unwrap();

        let dir = std::fs::File::open(dir_path.clone()).unwrap();
        let (ret, arg_vec) = add_encryption_key(&root_dir);
        assert!(ret == 0, "add encryption key ioctl failed: {:?}", std::io::Error::last_os_error());
        let (arg_struct_bytes, _) = arg_vec.split_at(std::mem::size_of::<fscrypt_add_key_arg>());
        let arg_struct = fscrypt_add_key_arg::read_from_bytes(arg_struct_bytes).unwrap();

        let ret = unsafe { set_encryption_policy(&dir, arg_struct.key_spec.u.identifier.value) };
        assert!(
            ret == 0,
            "set encryption policy ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );

        // Setting the policy again on the same open directory must succeed with the same policy.
        let ret = unsafe { set_encryption_policy(&dir, arg_struct.key_spec.u.identifier.value) };
        assert!(
            ret == 0,
            "re-setting same encryption policy ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );

        // Reopen the directory and verify setting the policy again still succeeds.
        drop(dir);
        let reopened_dir = std::fs::File::open(dir_path.clone()).unwrap();
        let ret =
            unsafe { set_encryption_policy(&reopened_dir, arg_struct.key_spec.u.identifier.value) };
        assert!(
            ret == 0,
            "setting same encryption policy on reopened dir failed: {:?}",
            std::io::Error::last_os_error()
        );

        // Cleanup
        let ret =
            unsafe { remove_encryption_key(&root_dir, arg_struct.key_spec.u.identifier.value) };
        assert!(
            ret == 0,
            "remove encryption key ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );
        std::fs::remove_dir_all(dir_path).expect("failed to remove same_policy_dir");
    }

    #[test]
    #[serial]
    fn set_encryption_policy_on_directory_encrypted_with_different_flags() {
        let Some(root_path) = get_root_path() else { return };
        let root_dir = std::fs::File::open(&root_path).expect("open failed");
        let dir_path = std::path::Path::new(&root_path).join("different_flags_dir");
        std::fs::create_dir_all(dir_path.clone()).unwrap();
        let dir = std::fs::File::open(dir_path.clone()).unwrap();

        let (ret, arg_vec) = add_encryption_key(&root_dir);
        assert!(ret == 0, "add encryption key ioctl failed: {:?}", std::io::Error::last_os_error());
        let (arg_struct_bytes, _) = arg_vec.split_at(std::mem::size_of::<fscrypt_add_key_arg>());
        let arg_struct = fscrypt_add_key_arg::read_from_bytes(arg_struct_bytes).unwrap();
        // SAFETY: `arg_struct` was returned by `add_encryption_key`, which initializes `type_` to `FSCRYPT_KEY_SPEC_TYPE_IDENTIFIER`. Therefore, reading `identifier.value` from the union is safe.
        let identifier = unsafe { arg_struct.key_spec.u.identifier.value };

        let ret = set_encryption_policy(&dir, identifier);
        assert!(
            ret == 0,
            "set encryption policy ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );

        // A policy with the same key but different flags must not match the existing policy.
        let ret = set_encryption_policy_with_flags(
            &dir,
            identifier,
            (FSCRYPT_POLICY_FLAGS_PAD_16 | FSCRYPT_POLICY_FLAG_IV_INO_LBLK_32) as u8,
        );
        assert_eq!(ret, -1);
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EEXIST));

        let ret = remove_encryption_key(&root_dir, identifier);
        assert!(
            ret == 0,
            "remove encryption key ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );
        std::fs::remove_dir_all(dir_path).expect("failed to remove different_flags_dir");
    }

    #[test]
    #[serial]
    fn set_encryption_policy_on_file() {
        let Some(root_path) = get_root_path() else { return };
        let root_dir = std::fs::File::open(&root_path).expect("open failed");
        let dir_path = std::path::Path::new(&root_path).join("my_dir");
        std::fs::create_dir_all(dir_path.clone()).unwrap();
        let (ret, arg_vec) = add_encryption_key(&root_dir);
        assert!(ret == 0, "add encryption key ioctl failed: {:?}", std::io::Error::last_os_error());
        let (arg_struct_bytes, _) = arg_vec.split_at(std::mem::size_of::<fscrypt_add_key_arg>());
        let arg_struct = fscrypt_add_key_arg::read_from_bytes(arg_struct_bytes).unwrap();

        let file =
            std::fs::File::create_new(dir_path.join("file.txt")).expect("create file failed");
        let ret = unsafe { set_encryption_policy(&file, arg_struct.key_spec.u.identifier.value) };
        assert!(
            ret != 0,
            "set encryption policy ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );
        std::fs::remove_dir_all(dir_path).expect("failed to remove my_dir");
    }

    #[test]
    #[serial]
    fn set_encryption_policy_on_non_empty_directory() {
        let Some(root_path) = get_root_path() else { return };
        let root_dir = std::fs::File::open(&root_path).expect("open failed");
        let dir_path = std::path::Path::new(&root_path).join("my_dir");
        std::fs::create_dir_all(dir_path.clone()).unwrap();
        let dir = std::fs::File::open(dir_path.clone()).unwrap();
        let (ret, arg_vec) = add_encryption_key(&root_dir);
        assert!(ret == 0, "add encryption key ioctl failed: {:?}", std::io::Error::last_os_error());
        let (arg_struct_bytes, _) = arg_vec.split_at(std::mem::size_of::<fscrypt_add_key_arg>());
        let arg_struct = fscrypt_add_key_arg::read_from_bytes(arg_struct_bytes).unwrap();
        std::fs::create_dir(dir_path.join("subdir")).expect("create dir failed");
        let ret = unsafe { set_encryption_policy(&dir, arg_struct.key_spec.u.identifier.value) };
        assert!(
            ret != 0,
            "set encryption policy ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );
        std::fs::remove_dir_all(dir_path).expect("failed to remove my_dir");
    }

    #[test]
    #[serial]
    fn set_encryption_key_on_directory_owned_by_different_user() {
        let Some(root_path) = get_root_path() else { return };
        let dir_path = std::path::Path::new(&root_path).join("my_dir");
        std::fs::create_dir_all(dir_path.clone()).unwrap();

        let child_binary_path = get_child_binary_path();

        std::os::unix::fs::chown(dir_path.clone(), Some(1000), Some(1000)).expect("chown failed");
        let output = std::process::Command::new(child_binary_path)
            .args(["--uid", "1000", "add"])
            .output()
            .expect("set encryption policy failed");
        let output_str = String::from_utf8_lossy(&output.stdout);
        let fscrypt_output: FscryptOutput = serde_json::from_str(&output_str).unwrap();
        assert!(output.status.success(), "{:#?}", output.status);

        let child_binary_path = get_child_binary_path();
        std::os::unix::fs::chown(dir_path.clone(), Some(2000), Some(2000)).expect("chown failed");
        let output = std::process::Command::new(child_binary_path)
            .args([
                "--uid",
                "1000",
                "set",
                "--should-fail",
                "true",
                "--identifier",
                &hex::encode(fscrypt_output.identifier),
            ])
            .output()
            .expect("set encryption policy failed");
        assert!(output.status.success(), "{:#?}", output.status);
        std::fs::remove_dir_all(dir_path).expect("failed to remove my_dir");
    }

    #[test]
    #[serial]
    fn set_encryption_policy_with_encryption_key_added_by_different_user() {
        let Some(root_path) = get_root_path() else { return };
        let dir_path = std::path::Path::new(&root_path).join("my_dir");
        std::fs::create_dir_all(dir_path.clone()).unwrap();

        let child_binary_path = get_child_binary_path();

        std::os::unix::fs::chown(dir_path.clone(), Some(1000), Some(1000)).expect("chown failed");
        let output = std::process::Command::new(child_binary_path)
            .args(["--uid", "1000", "add"])
            .output()
            .expect("set encryption policy failed");
        let output_str = String::from_utf8_lossy(&output.stdout);
        let fscrypt_output: FscryptOutput = serde_json::from_str(&output_str).unwrap();
        assert!(output.status.success(), "{:#?}", output.status);

        std::os::unix::fs::chown(dir_path.clone(), Some(2000), Some(2000)).expect("chown failed");
        let child_binary_path = get_child_binary_path();
        let output = std::process::Command::new(child_binary_path)
            .args([
                "--uid",
                "2000",
                "set",
                "--should-fail",
                "true",
                "--identifier",
                &hex::encode(fscrypt_output.identifier),
            ])
            .output()
            .expect("set encryption policy failed");
        assert!(output.status.success(), "{:#?}", output.status);
        std::fs::remove_dir_all(dir_path).expect("failed to remove my_dir");
    }

    #[test]
    #[ignore] // TODO(https://fxbug.dev/359885449) use expectations
    #[serial]
    // TODO(https://fxbug.dev/358420498) Purge the key manager on FS_IOC_REMOVE_ENCRYPTION_KEY
    fn stat_encrypted_symlink() {
        let Some(root_path) = get_root_path() else { return };
        let root_dir = std::fs::File::open(&root_path).expect("open failed");
        let dir_path = std::path::Path::new(&root_path).join("my_dir");
        std::fs::create_dir_all(dir_path.clone()).unwrap();
        let dir = std::fs::File::open(dir_path.clone()).unwrap();
        let (ret, arg_vec) = add_encryption_key(&root_dir);
        assert!(ret == 0, "add encryption key ioctl failed: {:?}", std::io::Error::last_os_error());
        let (arg_struct_bytes, _) = arg_vec.split_at(std::mem::size_of::<fscrypt_add_key_arg>());
        let arg_struct = fscrypt_add_key_arg::read_from_bytes(arg_struct_bytes).unwrap();
        let ret = unsafe { set_encryption_policy(&dir, arg_struct.key_spec.u.identifier.value) };
        assert!(
            ret == 0,
            "set encryption policy ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );
        let target_path = dir_path.clone().join("foo.txt");
        let link = dir_path.clone().join("blah.txt");
        {
            let _ = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .open(&target_path)
                .unwrap();
        }
        std::os::unix::fs::symlink(target_path, &link).expect("failed to create symlink");
        drop(dir);
        let ret =
            unsafe { remove_encryption_key(&root_dir, arg_struct.key_spec.u.identifier.value) };
        assert!(
            ret == 0,
            "remove encryption key ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );

        let entries = std::fs::read_dir(dir_path.clone()).expect("readdir failed");
        for entry in entries {
            let entry = entry.expect("invalid entry");
            if entry.file_type().unwrap().is_symlink() {
                let encrypted_target_path =
                    std::fs::read_link(entry.path()).expect("read_link failed");
                let encrypted_target_len = encrypted_target_path.as_path().to_str().unwrap().len();
                let symlink_met = std::fs::symlink_metadata(entry.path())
                    .expect("failed to read metadata of symlink");
                assert_eq!(encrypted_target_len as u64, symlink_met.len());
                std::fs::metadata(encrypted_target_path)
                    .expect_err("there should be no existing directory at this gibberish path");
            }
        }
        std::fs::remove_dir_all(dir_path).expect("failed to remove my_dir");
    }

    #[test]
    #[ignore] // TODO(https://fxbug.dev/359885449) use expectations
    #[serial]
    // TODO(https://fxbug.dev/358420498) Purge the key manager on FS_IOC_REMOVE_ENCRYPTION_KEY
    fn create_symlink_in_locked_directory_fails() {
        let Some(root_path) = get_root_path() else { return };
        let root_dir = std::fs::File::open(&root_path).expect("open failed");
        let dir_path = std::path::Path::new(&root_path).join("my_dir");
        std::fs::create_dir_all(dir_path.clone()).unwrap();
        let dir = std::fs::File::open(dir_path.clone()).unwrap();
        let (ret, arg_vec) = add_encryption_key(&root_dir);
        assert!(ret == 0, "add encryption key ioctl failed: {:?}", std::io::Error::last_os_error());
        let (arg_struct_bytes, _) = arg_vec.split_at(std::mem::size_of::<fscrypt_add_key_arg>());
        let arg_struct = fscrypt_add_key_arg::read_from_bytes(arg_struct_bytes).unwrap();
        let ret = unsafe { set_encryption_policy(&dir, arg_struct.key_spec.u.identifier.value) };
        assert!(
            ret == 0,
            "set encryption policy ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );
        let target_path = dir_path.clone().join("foo.txt");
        let link = dir_path.clone().join("blah.txt");
        {
            let _ = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .open(&target_path)
                .unwrap();
        }

        drop(dir);
        let ret =
            unsafe { remove_encryption_key(&root_dir, arg_struct.key_spec.u.identifier.value) };
        assert!(
            ret == 0,
            "remove encryption key ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );
        std::os::unix::fs::symlink(target_path, &link)
            .expect_err("creating a symlink in locked directory should fail");
        std::fs::remove_dir_all(dir_path).expect("failed to remove my_dir");
    }

    #[test]
    #[ignore] // TODO(https://fxbug.dev/359885449) use expectations
    #[serial]
    // TODO(https://fxbug.dev/358420498) Purge the key manager on FS_IOC_REMOVE_ENCRYPTION_KEY
    fn stat_locked_file() {
        let Some(root_path) = get_root_path() else { return };
        let root_dir = std::fs::File::open(&root_path).expect("open failed");
        let dir_path = std::path::Path::new(&root_path).join("my_dir");
        std::fs::create_dir_all(dir_path.clone()).unwrap();
        let dir = std::fs::File::open(dir_path.clone()).unwrap();
        let (ret, arg_vec) = add_encryption_key(&root_dir);
        assert!(ret == 0, "add encryption key ioctl failed: {:?}", std::io::Error::last_os_error());
        let (arg_struct_bytes, arg_struct_raw_key) =
            arg_vec.split_at(std::mem::size_of::<fscrypt_add_key_arg>());
        let arg_struct = fscrypt_add_key_arg::read_from_bytes(arg_struct_bytes).unwrap();
        let ret = unsafe { set_encryption_policy(&dir, arg_struct.key_spec.u.identifier.value) };
        assert!(
            ret == 0,
            "set encryption policy ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );
        {
            let _ = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .open(dir_path.clone().join("foo.txt"))
                .unwrap();
        }
        drop(dir);

        let ret =
            unsafe { remove_encryption_key(&root_dir, arg_struct.key_spec.u.identifier.value) };
        assert!(
            ret == 0,
            "remove encryption key ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );

        let entries = std::fs::read_dir(dir_path.clone()).expect("readdir failed");
        let mut encrypted_file_name = None;
        for entry in entries {
            let entry = entry.expect("invalid entry");
            if entry.file_type().unwrap().is_file() {
                eprintln!("file name is {:?}", entry.file_name());
                encrypted_file_name = Some(entry.file_name());
                break;
            }
        }

        let _ = std::fs::metadata(dir_path.clone().join(encrypted_file_name.clone().unwrap()))
            .expect("metadata failed");

        let (ret, _) = add_encryption_key_with_key_bytes(&root_dir, arg_struct_raw_key);
        assert!(ret == 0, "add encryption key ioctl failed: {:?}", std::io::Error::last_os_error());

        std::fs::metadata(dir_path.clone().join(encrypted_file_name.unwrap()))
            .expect_err("metadata should fail on an encrypted path for an unlocked directory");
        std::fs::remove_dir_all(dir_path).expect("failed to remove my_dir");
    }

    #[test]
    #[ignore] // TODO(https://fxbug.dev/359885449) use expectations
    #[serial]
    // TODO(https://fxbug.dev/358420498) Purge the key manager on FS_IOC_REMOVE_ENCRYPTION_KEY
    fn one_user_adds_the_same_encryption_key_twice() {
        let Some(root_path) = get_root_path() else { return };
        let dir_path = std::path::Path::new(&root_path).join("my_dir");
        std::fs::create_dir_all(dir_path.clone()).unwrap();

        let child_binary_path = get_child_binary_path();
        let wrapping_key: [u8; 64] = [2; 64];
        let output = std::process::Command::new(child_binary_path)
            .args(["--uid", "1000", "add", "--key", &hex::encode(wrapping_key)])
            .output()
            .expect("set encryption policy failed");
        assert!(output.status.success(), "{:#?}", output.status);
        let child_binary_path = get_child_binary_path();

        let output = std::process::Command::new(child_binary_path)
            .args(["--uid", "1000", "add", "--key", &hex::encode(wrapping_key)])
            .output()
            .expect("set encryption policy failed");
        let output_str = String::from_utf8_lossy(&output.stdout);
        let fscrypt_output: FscryptOutput = serde_json::from_str(&output_str).unwrap();
        assert!(output.status.success(), "{:#?}", output.status);

        let child_binary_path = get_child_binary_path();
        let output = std::process::Command::new(child_binary_path)
            .args([
                "--uid",
                "1000",
                "remove",
                "--identifier",
                &hex::encode(fscrypt_output.identifier),
                "--should-fail",
                "false",
            ])
            .output()
            .expect("remove encryption key failed");
        assert!(output.status.success(), "{:#?}", output.status);
        std::fs::remove_dir_all(dir_path).expect("failed to remove my_dir");
    }

    #[test]
    #[ignore] // TODO(https://fxbug.dev/359885449) use expectations
    #[serial]
    // TODO(https://fxbug.dev/358420498) Purge the key manager on FS_IOC_REMOVE_ENCRYPTION_KEY
    fn different_user_add_the_same_encryption_key() {
        let Some(root_path) = get_root_path() else { return };
        let dir_path = std::path::Path::new(&root_path).join("my_dir");
        std::fs::create_dir_all(dir_path.clone()).unwrap();
        let dir = std::fs::File::open(dir_path.clone()).unwrap();

        let child_binary_path = get_child_binary_path();
        let wrapping_key: [u8; 64] = [2; 64];
        let output = std::process::Command::new(child_binary_path)
            .args(["--uid", "1000", "add", "--key", &hex::encode(wrapping_key)])
            .output()
            .expect("set encryption policy failed");
        eprintln!("std err is {:?}", String::from_utf8_lossy(&output.stderr));
        assert!(output.status.success(), "{:#?}", output.status);
        let child_binary_path = get_child_binary_path();

        let output = std::process::Command::new(child_binary_path)
            .args(["--uid", "2000", "add", "--key", &hex::encode(wrapping_key)])
            .output()
            .expect("set encryption policy failed");
        let output_str = String::from_utf8_lossy(&output.stdout);
        let fscrypt_output: FscryptOutput = serde_json::from_str(&output_str).unwrap();
        assert!(output.status.success(), "{:#?}", output.status);

        let child_binary_path = get_child_binary_path();
        std::os::unix::fs::chown(dir_path.clone(), Some(1000), Some(1000)).expect("chown failed");
        let output = std::process::Command::new(child_binary_path)
            .args([
                "--uid",
                "1000",
                "set",
                "--should-fail",
                "false",
                "--identifier",
                &hex::encode(fscrypt_output.identifier),
            ])
            .output()
            .expect("set encryption policy failed");
        assert!(output.status.success(), "{:#?}", output.status);

        std::fs::create_dir(dir_path.join("subdir")).unwrap();
        drop(dir);

        let child_binary_path = get_child_binary_path();
        let output = std::process::Command::new(child_binary_path)
            .args([
                "--uid",
                "1000",
                "remove",
                "--identifier",
                &hex::encode(fscrypt_output.identifier),
                "--should-fail",
                "false",
            ])
            .output()
            .expect("remove encryption key failed");
        assert!(output.status.success(), "{:#?}", output.status);

        let entries = std::fs::read_dir(dir_path.clone()).expect("readdir failed");
        let mut count = 0;
        for entry in entries {
            let entry = entry.expect("invalid entry");
            assert!(entry.file_name() == "subdir");
            count += 1;
        }
        assert_eq!(count, 1);

        let child_binary_path = get_child_binary_path();
        let output = std::process::Command::new(child_binary_path)
            .args([
                "--uid",
                "2000",
                "remove",
                "--identifier",
                &hex::encode(fscrypt_output.identifier),
                "--should-fail",
                "false",
            ])
            .output()
            .expect("remove encryption key failed");
        assert!(output.status.success(), "{:#?}", output.status);
        let entries = std::fs::read_dir(dir_path.clone()).expect("readdir failed");
        let mut count = 0;
        for entry in entries {
            let entry = entry.expect("invalid entry");
            assert!(entry.file_name() != "subdir");
            count += 1;
        }
        assert_eq!(count, 1);
        std::fs::remove_dir_all(dir_path).expect("failed to remove my_dir");
    }

    #[test]
    #[serial]
    fn root_sets_encryption_policy_on_a_directory_it_does_not_own() {
        let Some(root_path) = get_root_path() else { return };
        let root_dir = std::fs::File::open(&root_path).expect("open failed");
        let dir_path = std::path::Path::new(&root_path).join("my_dir");
        std::fs::create_dir_all(dir_path.clone()).unwrap();
        let dir = std::fs::File::open(dir_path.clone()).unwrap();

        let (ret, arg_vec) = add_encryption_key(&root_dir);
        assert!(ret == 0, "add encryption key ioctl failed: {:?}", std::io::Error::last_os_error());
        let (arg_struct_bytes, _) = arg_vec.split_at(std::mem::size_of::<fscrypt_add_key_arg>());
        let arg_struct = fscrypt_add_key_arg::read_from_bytes(arg_struct_bytes).unwrap();

        std::os::unix::fs::chown(dir_path.clone(), Some(1000), Some(1000)).expect("chown failed");
        let ret = unsafe { set_encryption_policy(&dir, arg_struct.key_spec.u.identifier.value) };
        assert!(
            ret == 0,
            "set encryption policy ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );
        let ret =
            unsafe { remove_encryption_key(&root_dir, arg_struct.key_spec.u.identifier.value) };
        assert!(
            ret == 0,
            "remove encryption key ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );
        std::fs::remove_dir_all(dir_path).expect("failed to remove my_dir");
    }

    #[test]
    #[ignore] // TODO(https://fxbug.dev/359885449) use expectations
    #[serial]
    // TODO(https://fxbug.dev/358420498) Purge the key manager on FS_IOC_REMOVE_ENCRYPTION_KEY
    fn unlink_locked_empty_encrypted_directory() {
        let Some(root_path) = get_root_path() else { return };
        let root_dir = std::fs::File::open(&root_path).expect("open failed");
        let dir_path = std::path::Path::new(&root_path).join("my_dir");
        std::fs::create_dir_all(dir_path.clone()).unwrap();
        let dir = std::fs::File::open(dir_path.clone()).unwrap();

        let (ret, arg_vec) = add_encryption_key(&root_dir);
        assert!(ret == 0, "add encryption key ioctl failed: {:?}", std::io::Error::last_os_error());
        let (arg_struct_bytes, _) = arg_vec.split_at(std::mem::size_of::<fscrypt_add_key_arg>());
        let arg_struct = fscrypt_add_key_arg::read_from_bytes(arg_struct_bytes).unwrap();

        let ret = unsafe { set_encryption_policy(&dir, arg_struct.key_spec.u.identifier.value) };
        assert!(
            ret == 0,
            "set encryption policy ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );

        std::fs::create_dir(dir_path.join("subdir")).unwrap();
        drop(dir);

        let ret =
            unsafe { remove_encryption_key(&root_dir, arg_struct.key_spec.u.identifier.value) };
        assert!(
            ret == 0,
            "remove encryption key ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );

        let entries = std::fs::read_dir(dir_path.clone()).expect("readdir failed");
        let mut encrypted_dir_name = OsString::new();
        let mut count = 0;
        for entry in entries {
            let entry = entry.expect("invalid entry");
            encrypted_dir_name = entry.file_name();
            count += 1;
        }
        assert_eq!(count, 1);

        std::fs::remove_dir(dir_path.clone().join(encrypted_dir_name)).expect("remove dir failed");
        let entries = std::fs::read_dir(dir_path.clone()).expect("readdir failed");
        let mut count = 0;
        for _ in entries {
            count += 1;
        }
        assert_eq!(count, 0);
        std::fs::remove_dir(dir_path).expect("failed to remove my_dir");
    }

    #[test]
    #[ignore] // TODO(https://fxbug.dev/359885449) use expectations
    #[serial]
    // TODO(https://fxbug.dev/358420498) Purge the key manager on FS_IOC_REMOVE_ENCRYPTION_KEY
    fn unlink_locked_encrypted_file() {
        let Some(root_path) = get_root_path() else { return };
        let root_dir = std::fs::File::open(&root_path).expect("open failed");
        let dir_path = std::path::Path::new(&root_path).join("my_dir");
        std::fs::create_dir_all(dir_path.clone()).unwrap();
        let dir = std::fs::File::open(dir_path.clone()).unwrap();

        let (ret, arg_vec) = add_encryption_key(&root_dir);
        assert!(ret == 0, "add encryption key ioctl failed: {:?}", std::io::Error::last_os_error());
        let (arg_struct_bytes, _) = arg_vec.split_at(std::mem::size_of::<fscrypt_add_key_arg>());
        let arg_struct = fscrypt_add_key_arg::read_from_bytes(arg_struct_bytes).unwrap();

        let ret = unsafe { set_encryption_policy(&dir, arg_struct.key_spec.u.identifier.value) };
        assert!(
            ret == 0,
            "set encryption policy ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );
        {
            let _ = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .open(dir_path.clone().join("foo.txt"))
                .unwrap();
        }

        drop(dir);
        let ret =
            unsafe { remove_encryption_key(&root_dir, arg_struct.key_spec.u.identifier.value) };
        assert!(
            ret == 0,
            "remove encryption key ioctl failed: {:?}",
            std::io::Error::last_os_error()
        );

        let entries = std::fs::read_dir(dir_path.clone()).expect("readdir failed");
        let mut encrypted_file_name = OsString::new();
        let mut count = 0;
        for entry in entries {
            let entry = entry.expect("invalid entry");
            encrypted_file_name = entry.file_name();
            count += 1;
        }
        assert_eq!(count, 1);

        std::fs::remove_file(dir_path.clone().join(encrypted_file_name))
            .expect("remove file failed");
        let entries = std::fs::read_dir(dir_path.clone()).expect("readdir failed");
        let mut count = 0;
        for _ in entries {
            count += 1;
        }
        assert_eq!(count, 0);
        std::fs::remove_dir(dir_path).expect("failed to remove my_dir");
    }

    #[test]
    #[serial]
    fn get_encryption_policy_ex_on_locked_directory() {
        let Some(root_path) = get_root_path() else { return };
        let root_dir = std::fs::File::open(&root_path).expect("open failed");
        let dir_path = std::path::Path::new(&root_path).join("policy_ex_dir");
        std::fs::create_dir_all(&dir_path).unwrap();
        let dir = std::fs::File::open(&dir_path).unwrap();

        // Unencrypted directory returns ENODATA for both GET_ENCRYPTION_POLICY and
        // GET_ENCRYPTION_POLICY_EX.
        let mut v1_policy = fscrypt_policy_v1::default();
        let ret = unsafe {
            libc::ioctl(
                dir.as_raw_fd(),
                FS_IOC_GET_ENCRYPTION_POLICY.try_into().unwrap(),
                &mut v1_policy,
            )
        };
        assert_eq!(ret, -1);
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::ENODATA));

        let mut ex_arg = fscrypt_get_policy_ex_arg {
            policy_size: std::mem::size_of::<fscrypt_policy_v2>() as u64,
            ..Default::default()
        };
        let ret = unsafe {
            libc::ioctl(
                dir.as_raw_fd(),
                FS_IOC_GET_ENCRYPTION_POLICY_EX.try_into().unwrap(),
                &mut ex_arg,
            )
        };
        assert_eq!(ret, -1);
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::ENODATA));

        // Add key and set LBLK64 + PAD_16 policy.
        let (ret, arg_vec) = add_encryption_key(&root_dir);
        assert_eq!(ret, 0);
        let (arg_struct_bytes, _) = arg_vec.split_at(std::mem::size_of::<fscrypt_add_key_arg>());
        let arg_struct = fscrypt_add_key_arg::read_from_bytes(arg_struct_bytes).unwrap();
        let identifier = unsafe { arg_struct.key_spec.u.identifier.value };

        let expected_flags =
            (FSCRYPT_POLICY_FLAGS_PAD_16 | FSCRYPT_POLICY_FLAG_IV_INO_LBLK_64) as u8;
        let policy = fscrypt_policy_v2 {
            version: 2,
            contents_encryption_mode: FSCRYPT_MODE_AES_256_XTS as u8,
            filenames_encryption_mode: FSCRYPT_MODE_AES_256_CTS as u8,
            flags: expected_flags,
            master_key_identifier: identifier,
            ..Default::default()
        };
        let ret = unsafe {
            libc::ioctl(dir.as_raw_fd(), FS_IOC_SET_ENCRYPTION_POLICY.try_into().unwrap(), &policy)
        };
        assert_eq!(ret, 0);

        std::fs::create_dir(dir_path.join("subdir")).expect("failed to create subdir");
        drop(dir);

        // Lock the directory by removing the wrapping key.
        let ret = remove_encryption_key(&root_dir, identifier);
        assert_eq!(ret, 0);

        // Reopen the locked directory and verify FS_IOC_GET_ENCRYPTION_POLICY_EX returns the exact
        // policy, and returns EOVERFLOW when policy_size is smaller than sizeof(fscrypt_policy_v2).
        let locked_dir = std::fs::File::open(&dir_path).expect("open locked dir failed");
        let v2_size = std::mem::size_of::<fscrypt_policy_v2>() as u64;
        for small_size in [0, 1, 2, v2_size - 1] {
            let mut ex_arg =
                fscrypt_get_policy_ex_arg { policy_size: small_size, ..Default::default() };
            let ret = unsafe {
                libc::ioctl(
                    locked_dir.as_raw_fd(),
                    FS_IOC_GET_ENCRYPTION_POLICY_EX.try_into().unwrap(),
                    &mut ex_arg,
                )
            };
            assert_eq!(ret, -1, "expected EOVERFLOW for policy_size={small_size}");
            assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EOVERFLOW));
            assert_eq!(ex_arg.policy_size, small_size);
        }

        let mut ex_arg =
            fscrypt_get_policy_ex_arg { policy_size: v2_size + 16, ..Default::default() };
        let ret = unsafe {
            libc::ioctl(
                locked_dir.as_raw_fd(),
                FS_IOC_GET_ENCRYPTION_POLICY_EX.try_into().unwrap(),
                &mut ex_arg,
            )
        };
        assert_eq!(ret, 0, "GET_ENCRYPTION_POLICY_EX failed on locked dir");
        assert_eq!(ex_arg.policy_size, v2_size);
        let returned_v2 = unsafe { ex_arg.policy.v2 };
        assert_eq!(returned_v2.version, 2);
        assert_eq!(returned_v2.contents_encryption_mode, FSCRYPT_MODE_AES_256_XTS as u8);
        assert_eq!(returned_v2.filenames_encryption_mode, FSCRYPT_MODE_AES_256_CTS as u8);
        assert_eq!(returned_v2.flags, expected_flags);
        assert_eq!(returned_v2.master_key_identifier, identifier);

        std::fs::remove_dir_all(dir_path).expect("failed to remove policy_ex_dir");
    }

    #[test]
    #[serial]
    fn hctr2_lblk64_policy_and_operations() {
        let Some(root_path) = get_root_path() else { return };

        let root_dir = std::fs::File::open(&root_path).expect("open root_path failed");
        let dir_path = PathBuf::from(&root_path).join("hctr2_lblk64_dir");
        let _ = std::fs::remove_dir_all(&dir_path);
        std::fs::create_dir(&dir_path).expect("create_dir failed");
        let dir = std::fs::File::open(&dir_path).expect("open dir failed");

        let (ret, arg_vec) = add_encryption_key(&root_dir);
        assert_eq!(ret, 0);
        let (arg_struct, raw_key) = fscrypt_add_key_arg::read_from_prefix(&arg_vec).unwrap();
        // SAFETY: `add_encryption_key` uses `FSCRYPT_KEY_SPEC_TYPE_IDENTIFIER`, so the kernel
        // populated `u.identifier` on success (`ret == 0`).
        let identifier = unsafe { arg_struct.key_spec.u.identifier.value };

        let expected_flags =
            (FSCRYPT_POLICY_FLAGS_PAD_16 | FSCRYPT_POLICY_FLAG_IV_INO_LBLK_64) as u8;
        assert_eq!(
            set_encryption_policy_hctr2_with_flags(&dir, identifier, expected_flags),
            0,
            "SET_ENCRYPTION_POLICY with HCTR2+LBLK64 failed"
        );

        // Re-setting the same policy succeeds; changing filenames_encryption_mode to CTS fails
        // with EEXIST.
        assert_eq!(
            set_encryption_policy_hctr2_with_flags(&dir, identifier, expected_flags),
            0,
            "re-setting identical HCTR2+LBLK64 policy failed"
        );

        let ret = set_encryption_policy_with_flags(&dir, identifier, expected_flags);
        assert_eq!(ret, -1);
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EEXIST));

        // Create a file, subdirectory, nested file, and symlink under the HCTR2 directory.
        std::fs::write(dir_path.join("hello.txt"), "hctr2-contents").expect("write file failed");
        let subdir_path = dir_path.join("subdir");
        std::fs::create_dir(&subdir_path).expect("create subdir failed");
        std::fs::write(subdir_path.join("nested.txt"), "nested-contents")
            .expect("write nested failed");
        std::os::unix::fs::symlink("some/target/path", dir_path.join("link"))
            .expect("create symlink failed");
        drop(dir);

        // Lock the directory and verify GET_ENCRYPTION_POLICY_EX still reports AES_256_HCTR2 on
        // the locked parent directory.
        assert_eq!(remove_encryption_key(&root_dir, identifier), 0);
        std::fs::write("/proc/sys/vm/drop_caches", "2").expect("drop_caches failed");

        let locked_dir = std::fs::File::open(&dir_path).expect("open locked dir failed");
        let returned_v2 = get_encryption_policy_v2(&locked_dir);
        assert_eq!(returned_v2.filenames_encryption_mode, FSCRYPT_MODE_AES_256_HCTR2 as u8);
        assert_eq!(returned_v2.flags, expected_flags);
        assert_eq!(returned_v2.master_key_identifier, identifier);
        drop(locked_dir);

        // Re-add the key and verify file, inherited subdir, and symlink all decrypt cleanly.
        assert_eq!(add_encryption_key_with_key_bytes(&root_dir, raw_key).0, 0);
        assert_eq!(std::fs::read_to_string(dir_path.join("hello.txt")).unwrap(), "hctr2-contents");
        assert_eq!(
            std::fs::read_to_string(subdir_path.join("nested.txt")).unwrap(),
            "nested-contents"
        );
        assert_eq!(
            std::fs::read_link(dir_path.join("link")).unwrap(),
            PathBuf::from("some/target/path")
        );
        let child_dir = std::fs::File::open(&subdir_path).expect("open unlocked subdir failed");
        let child_v2 = get_encryption_policy_v2(&child_dir);
        assert_eq!(child_v2.filenames_encryption_mode, FSCRYPT_MODE_AES_256_HCTR2 as u8);
        assert_eq!(child_v2.flags, expected_flags);
        drop(child_dir);

        std::fs::remove_dir_all(dir_path).expect("failed to remove hctr2_lblk64_dir");
        assert_eq!(remove_encryption_key(&root_dir, identifier), 0);
    }

    #[test]
    #[serial]
    fn unlock_reopen_rename_across_nokey_and_plaintext_fds() {
        let Some(root_path) = get_root_path() else { return };

        let root_dir = std::fs::File::open(&root_path).expect("open root_path failed");
        let dir_path = PathBuf::from(&root_path).join("unlock_reopen_rename_dir");
        let _ = std::fs::remove_dir_all(&dir_path);
        std::fs::create_dir_all(&dir_path).expect("create_dir_all failed");
        std::fs::set_permissions(&dir_path, std::fs::Permissions::from_mode(0o1755))
            .expect("set sticky bit failed");

        let (ret, arg_vec) = add_encryption_key(&root_dir);
        assert_eq!(ret, 0, "add encryption key failed: {:?}", std::io::Error::last_os_error());
        let (arg_struct, raw_key) = fscrypt_add_key_arg::read_from_prefix(&arg_vec).unwrap();
        // SAFETY: `add_encryption_key` sets `key_spec.type_` to `FSCRYPT_KEY_SPEC_TYPE_IDENTIFIER`.
        let identifier = unsafe { arg_struct.key_spec.u.identifier.value };

        let dir = std::fs::File::open(&dir_path).expect("open dir failed");
        assert_eq!(set_encryption_policy(&dir, identifier), 0);
        drop(dir);

        let sub_path = dir_path.join("sub");
        std::fs::create_dir(&sub_path).expect("create sub failed");
        std::fs::write(sub_path.join("src"), "updated").expect("write src failed");
        std::fs::write(sub_path.join("dst"), "initial").expect("write dst failed");
        std::fs::write(sub_path.join("leaf"), "leaf").expect("write leaf failed");
        std::fs::create_dir(sub_path.join("child_dir")).expect("create child_dir failed");

        // Lock `dir_path`, drop caches so unwrapped keys are evicted, and open `sub` via its
        // ciphertext no-key name so Starnix allocates an uncached `DirEntry`.
        assert_eq!(remove_encryption_key(&root_dir, identifier), 0);
        std::fs::write("/proc/sys/vm/drop_caches", "2").expect("drop_caches failed");
        let mut nokey_entries = std::fs::read_dir(&dir_path).expect("read_dir while locked failed");
        let nokey_sub_entry = nokey_entries.next().unwrap().unwrap();
        assert!(nokey_entries.next().is_none());
        assert_ne!(nokey_sub_entry.file_name(), "sub");
        let nokey_sub_dir =
            std::fs::File::open(nokey_sub_entry.path()).expect("open no-key subdir failed");

        // Re-add the same wrapping key, cache a direct child (`leaf`) through the unspliced
        // `nokey_sub_dir`, then open `sub` via its plaintext name so it splices in place.
        assert_eq!(add_encryption_key_with_key_bytes(&root_dir, raw_key).0, 0);
        let nokey_sub_fd = PathBuf::from(format!("/proc/self/fd/{}", nokey_sub_dir.as_raw_fd()));
        assert_eq!(std::fs::read_to_string(nokey_sub_fd.join("leaf")).unwrap(), "leaf");

        let plain_sub_dir = std::fs::File::open(&sub_path).expect("open plaintext subdir failed");
        let _ = std::fs::File::open(sub_path.join("src")).expect("open plaintext src failed");

        let plain_sub_fd = PathBuf::from(format!("/proc/self/fd/{}", plain_sub_dir.as_raw_fd()));

        // Unlinking `leaf` through the spliced plaintext path must invalidate the direct child
        // cached pre-splice under `nokey_sub_dir`.
        std::fs::remove_file(sub_path.join("leaf")).expect("unlink leaf failed");
        assert_eq!(
            std::fs::metadata(nokey_sub_fd.join("leaf")).unwrap_err().kind(),
            ErrorKind::NotFound,
        );

        std::fs::rename(nokey_sub_fd.join("src"), plain_sub_fd.join("dst"))
            .expect("rename across no-key and plaintext directory fds failed");
        assert_eq!(std::fs::read_to_string(sub_path.join("dst")).unwrap(), "updated");
        assert!(!sub_path.join("src").exists());

        // Renaming across two hard links to the same file via the two handles is a no-op.
        std::fs::hard_link(sub_path.join("dst"), sub_path.join("dst_link")).unwrap();
        std::fs::rename(nokey_sub_fd.join("dst"), plain_sub_fd.join("dst_link")).unwrap();
        assert!(sub_path.join("dst").exists() && sub_path.join("dst_link").exists());

        // Moving `sub` into itself via `nokey_sub_dir` must fail with `EINVAL`, and moving a child
        // directory over its ancestor `sub` must fail with `ENOTEMPTY`.
        assert_eq!(
            std::fs::rename(&sub_path, nokey_sub_fd.join("into_self")).unwrap_err().kind(),
            ErrorKind::InvalidInput,
        );
        assert_eq!(
            std::fs::rename(nokey_sub_fd.join("child_dir"), &sub_path).unwrap_err().kind(),
            ErrorKind::DirectoryNotEmpty,
        );

        drop((plain_sub_dir, nokey_sub_dir));
        std::fs::remove_dir_all(&dir_path).expect("remove_dir_all failed");
        assert_eq!(remove_encryption_key(&root_dir, identifier), 0);
    }

    /// Regression test for b/577058351: when a directory is opened or bind-mounted via its
    /// fscrypt no-key name before the wrapping key is added, unlocking and accessing the
    /// directory via its plaintext name must splice onto the existing `DirEntry` rather than
    /// creating a disconnected second `DirEntry` tree.
    #[test]
    #[serial]
    fn bind_mount_locked_dir_and_unlock_single_tree() {
        let Some(root_path) = get_root_path() else { return };
        let root_dir = std::fs::File::open(&root_path).expect("open root failed");
        let base_dir = std::path::Path::new(&root_path).join("bind_splice_test");
        let _ = std::fs::remove_dir_all(&base_dir);
        let enc_dir_path = base_dir.join("enc");
        let mount_target = base_dir.join("bind_target");
        std::fs::create_dir_all(&enc_dir_path).unwrap();
        std::fs::create_dir_all(&mount_target).unwrap();

        let dst_c = std::ffi::CString::new(mount_target.as_os_str().as_bytes()).unwrap();
        struct Cleanup {
            root_dir: std::fs::File,
            key_identifier: Option<[u8; 16]>,
            mounted: bool,
            mount_target: std::ffi::CString,
            base_dir: std::path::PathBuf,
        }
        impl Drop for Cleanup {
            fn drop(&mut self) {
                if self.mounted {
                    // SAFETY: `self.mount_target` is a valid NUL-terminated CString.
                    unsafe { libc::umount2(self.mount_target.as_ptr(), libc::MNT_DETACH) };
                }
                let _ = std::fs::remove_dir_all(&self.base_dir);
                if let Some(identifier) = self.key_identifier {
                    let _ = remove_encryption_key(&self.root_dir, identifier);
                }
            }
        }
        let mut cleanup = Cleanup {
            root_dir: root_dir.try_clone().expect("clone root_dir"),
            key_identifier: None,
            mounted: false,
            mount_target: dst_c.clone(),
            base_dir: base_dir.clone(),
        };

        let enc_dir = std::fs::File::open(&enc_dir_path).unwrap();
        let (ret, arg_vec) = add_encryption_key(&root_dir);
        assert_eq!(ret, 0, "add encryption key failed: {:?}", std::io::Error::last_os_error());
        let (arg_struct_bytes, arg_struct_raw_key) =
            arg_vec.split_at(std::mem::size_of::<fscrypt_add_key_arg>());
        let arg_struct = fscrypt_add_key_arg::read_from_bytes(arg_struct_bytes).unwrap();
        // SAFETY: `add_encryption_key` initializes `key_spec.type_` to
        // `FSCRYPT_KEY_SPEC_TYPE_IDENTIFIER`, which populates the `identifier` union variant.
        let identifier = unsafe { arg_struct.key_spec.u.identifier.value };
        cleanup.key_identifier = Some(identifier);
        assert_eq!(set_encryption_policy(&enc_dir, identifier), 0);

        let plaintext_subdir = enc_dir_path.join("com.example.app");
        std::fs::create_dir(&plaintext_subdir).expect("create com.example.app");
        drop(enc_dir);

        // Lock the encrypted directory by removing the wrapping key and dropping caches so the
        // subsequent lookup resolves the directory via its fscrypt no-key name.
        assert_eq!(remove_encryption_key(&root_dir, identifier), 0);
        cleanup.key_identifier = None;
        std::fs::write("/proc/sys/vm/drop_caches", b"2").expect("drop_caches");

        // Locate the no-key directory entry, pin it via an open fd, and bind-mount it (matching
        // Direct Boot app data isolation) so the NO_KEY DirEntry outlives unlock.
        let mut no_key_name = None;
        for entry in std::fs::read_dir(&enc_dir_path).expect("readdir locked enc dir") {
            let entry = entry.expect("entry");
            if entry.file_type().expect("file_type").is_dir() {
                no_key_name = Some(entry.file_name());
                break;
            }
        }
        let no_key_name = no_key_name.expect("missing encrypted subdir");
        assert_ne!(no_key_name, OsString::from("com.example.app"));
        let no_key_path = enc_dir_path.join(&no_key_name);
        let no_key_fd = std::fs::File::open(&no_key_path).expect("open no-key subdir");

        let src_c = std::ffi::CString::new(no_key_path.as_os_str().as_bytes()).unwrap();
        // SAFETY: `src_c` and `dst_c` are valid NUL-terminated CStrings and `MS_BIND` ignores
        // `filesystemtype` and `data` (both passed as null).
        let mount_ret = unsafe {
            libc::mount(
                src_c.as_ptr(),
                dst_c.as_ptr(),
                std::ptr::null(),
                libc::MS_BIND,
                std::ptr::null(),
            )
        };
        assert_eq!(mount_ret, 0, "bind mount failed: {:?}", std::io::Error::last_os_error());
        cleanup.mounted = true;

        // Re-add the wrapping key (unlock).
        let (ret, _) = add_encryption_key_with_key_bytes(&root_dir, arg_struct_raw_key);
        assert_eq!(ret, 0, "unlock failed: {:?}", std::io::Error::last_os_error());
        cleanup.key_identifier = Some(identifier);

        // Operations through the plaintext tree and the Direct-Boot bind mount must share one
        // directory cache and serialization: create via plaintext, unlink via bind mount, then
        // re-create with O_CREAT|O_EXCL via plaintext (which would fail with stale EEXIST across
        // split DirEntry trees), and vice versa.
        let via_plaintext = plaintext_subdir.join("shared.xml");
        let via_bind = mount_target.join("shared.xml");
        std::fs::write(&via_plaintext, b"v1").expect("create via plaintext");
        assert_eq!(std::fs::read(&via_bind).expect("read via bind"), b"v1");
        std::fs::remove_file(&via_bind).expect("unlink via bind mount");
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&via_plaintext)
            .expect("create_new via plaintext after unlink via bind mount should succeed");
        std::fs::remove_file(&via_plaintext).expect("unlink via plaintext");
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&via_bind)
            .expect("create_new via bind mount after unlink via plaintext should succeed");
        std::fs::remove_file(&via_bind).expect("cleanup shared.xml");

        // After unlock + plaintext access, /proc/self/fd/<no_key_fd> reflects the plaintext
        // directory name rather than remaining stuck on the no-key name.
        let fd_link = std::fs::read_link(format!("/proc/self/fd/{}", no_key_fd.as_raw_fd()))
            .expect("readlink /proc/self/fd");
        assert!(
            fd_link.ends_with("com.example.app"),
            "expected fd path to resolve to com.example.app, got {fd_link:?}"
        );

        drop(no_key_fd);
    }

    #[test]
    #[serial]
    fn rename_nokey_name_and_concurrent_unlock() {
        let Some(root_path) = get_root_path() else { return };

        let root_dir = std::fs::File::open(&root_path).expect("open root_path failed");
        let unenc_dir = PathBuf::from(&root_path).join("nokey_rename_unenc");
        let enc_dir = PathBuf::from(&root_path).join("nokey_rename_enc");
        let _ = std::fs::remove_dir_all(&unenc_dir);
        let _ = std::fs::remove_dir_all(&enc_dir);
        std::fs::create_dir_all(&unenc_dir).expect("create unenc_dir failed");
        std::fs::create_dir_all(&enc_dir).expect("create enc_dir failed");

        let unenc_src = unenc_dir.join("src");
        std::fs::write(&unenc_src, "unenc").expect("write unenc_src failed");

        let (ret, arg_vec) = add_encryption_key(&root_dir);
        assert_eq!(ret, 0, "add encryption key failed: {:?}", std::io::Error::last_os_error());
        let (arg_struct, raw_key) = fscrypt_add_key_arg::read_from_prefix(&arg_vec).unwrap();
        // SAFETY: `add_encryption_key` sets `key_spec.type_` to `FSCRYPT_KEY_SPEC_TYPE_IDENTIFIER`.
        let identifier = unsafe { arg_struct.key_spec.u.identifier.value };

        let dir = std::fs::File::open(&enc_dir).expect("open enc_dir failed");
        assert_eq!(set_encryption_policy(&dir, identifier), 0);
        drop(dir);

        let plain_a = enc_dir.join("a");
        let plain_b = enc_dir.join("b");
        std::fs::write(&plain_a, "file_a").expect("write plain_a failed");
        std::fs::write(&plain_b, "file_b").expect("write plain_b failed");
        let ino_a = std::fs::metadata(&plain_a).expect("stat plain_a failed").ino();
        let ino_b = std::fs::metadata(&plain_b).expect("stat plain_b failed").ino();

        // Lock `enc_dir` and map each file's inode number to its ciphertext no-key path.
        assert_eq!(remove_encryption_key(&root_dir, identifier), 0);
        std::fs::write("/proc/sys/vm/drop_caches", "2").expect("drop_caches failed");

        let mut nokey_a = None;
        let mut nokey_b = None;
        for entry in std::fs::read_dir(&enc_dir).expect("read_dir while locked failed") {
            let entry = entry.expect("dir entry failed");
            let path = entry.path();
            let ino = std::fs::metadata(&path).expect("stat nokey entry failed").ino();
            if ino == ino_a {
                nokey_a = Some(path);
            } else if ino == ino_b {
                nokey_b = Some(path);
            }
        }
        let nokey_a = nokey_a.expect("missing ciphertext entry for a");
        let nokey_b = nokey_b.expect("missing ciphertext entry for b");

        // While locked, renames involving ciphertext no-key names fail with `ENOKEY`.
        assert_eq!(
            std::fs::rename(&nokey_a, enc_dir.join("new_name")).unwrap_err().raw_os_error(),
            Some(libc::ENOKEY),
        );
        assert_eq!(
            std::fs::rename(&nokey_a, &nokey_b).unwrap_err().raw_os_error(),
            Some(libc::ENOKEY)
        );
        assert_eq!(
            std::fs::rename(&unenc_src, &nokey_b).unwrap_err().raw_os_error(),
            Some(libc::ENOKEY),
        );

        // Once unlocked before lookup, stale ciphertext source/unlink paths fail with `ENOENT`,
        // while renaming an unencrypted file to a ciphertext name in the unlocked directory treats
        // the destination as a missing plaintext name and fails with `EXDEV`.
        assert_eq!(add_encryption_key_with_key_bytes(&root_dir, raw_key).0, 0);
        assert_eq!(std::fs::remove_file(&nokey_a).unwrap_err().raw_os_error(), Some(libc::ENOENT));
        assert_eq!(
            std::fs::rename(&nokey_a, enc_dir.join("new_name")).unwrap_err().raw_os_error(),
            Some(libc::ENOENT),
        );
        assert_eq!(
            std::fs::rename(&nokey_a, &nokey_b).unwrap_err().raw_os_error(),
            Some(libc::ENOENT)
        );
        assert_eq!(
            std::fs::rename(&unenc_src, &nokey_b).unwrap_err().raw_os_error(),
            Some(libc::EXDEV),
        );
        assert!(plain_a.exists() && plain_b.exists());

        struct SetOnDrop<'a>(&'a AtomicBool);
        impl Drop for SetOnDrop<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }

        // Race `rename(&unenc_src, &nokey_b)` (into an existing file in `enc_dir`) against a
        // concurrent `FS_IOC_ADD_ENCRYPTION_KEY`: if `nokey_b` is looked up while `enc_dir` is
        // locked, the rename must fail with `ENOKEY` (never `ENOENT`), transitioning to `EXDEV`
        // once `enc_dir` is unlocked before target lookup.
        for round in 0..32usize {
            assert_eq!(remove_encryption_key(&root_dir, identifier), 0);
            std::fs::write("/proc/sys/vm/drop_caches", "2").expect("drop_caches failed");

            let renamer_hot = AtomicBool::new(false);
            let unlocked = AtomicBool::new(false);
            let stop = AtomicBool::new(false);
            let unlocker_done = AtomicBool::new(false);
            std::thread::scope(|s| {
                s.spawn(|| {
                    let _done_on_drop = SetOnDrop(&unlocker_done);
                    while !renamer_hot.load(Ordering::Acquire) {
                        if stop.load(Ordering::Acquire) {
                            return;
                        }
                        std::thread::yield_now();
                    }
                    let delay = Duration::from_micros((round as u64 % 16) * 20);
                    let start = Instant::now();
                    while start.elapsed() < delay && !stop.load(Ordering::Acquire) {
                        std::hint::spin_loop();
                    }
                    assert_eq!(add_encryption_key_with_key_bytes(&root_dir, raw_key).0, 0);
                    unlocked.store(true, Ordering::Release);
                });

                let _stop_on_drop = SetOnDrop(&stop);
                let warmup_calls = (round % 4) + 1;
                let mut calls = 0usize;
                loop {
                    let was_unlocked = unlocked.load(Ordering::Acquire);
                    let done_without_unlock =
                        unlocker_done.load(Ordering::Acquire) && !unlocked.load(Ordering::Acquire);
                    let err = std::fs::rename(&unenc_src, &nokey_b)
                        .expect_err("cross-policy rename must fail");
                    let code = err.raw_os_error();
                    assert!(
                        code == Some(libc::ENOKEY) || code == Some(libc::EXDEV),
                        "round {round}: expected ENOKEY or EXDEV during concurrent unlock, got {err:?}",
                    );
                    calls += 1;
                    if calls == warmup_calls {
                        renamer_hot.store(true, Ordering::Release);
                    }
                    if (was_unlocked && code == Some(libc::EXDEV)) || done_without_unlock {
                        break;
                    }
                }
            });
        }

        assert_eq!(std::fs::read_to_string(&plain_a).unwrap(), "file_a");
        assert_eq!(std::fs::read_to_string(&plain_b).unwrap(), "file_b");
        assert_eq!(std::fs::read_to_string(&unenc_src).unwrap(), "unenc");

        std::fs::remove_dir_all(&unenc_dir).expect("remove unenc_dir failed");
        std::fs::remove_dir_all(&enc_dir).expect("remove enc_dir failed");
        assert_eq!(remove_encryption_key(&root_dir, identifier), 0);
    }

    /// Two contiguous anonymous pages where the first page is RW and the second page is
    /// `PROT_NONE`, allowing an `fscrypt_add_key_arg` to sit immediately before the guard page so
    /// any read of `raw[]` faults with `EFAULT`.
    struct GuardedAddKeyBuf {
        base: *mut u8,
        page_size: usize,
    }

    impl GuardedAddKeyBuf {
        fn new() -> Self {
            // SAFETY: `sysconf(_SC_PAGESIZE)` has no preconditions.
            let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
            assert!(page_size > 0, "invalid page size: {page_size}");
            let page_size = page_size as usize;

            // SAFETY: Mapping two anonymous private pages with a null hint address is valid.
            let ptr = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    page_size * 2,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                    -1,
                    0,
                )
            };
            assert_ne!(ptr, libc::MAP_FAILED, "mmap failed: {:?}", std::io::Error::last_os_error());

            // SAFETY: `ptr` points to two contiguous mapped pages; protecting the second page as
            // `PROT_NONE` stays within that mapping.
            let ret = unsafe {
                libc::mprotect(ptr.cast::<u8>().add(page_size).cast(), page_size, libc::PROT_NONE)
            };
            assert_eq!(ret, 0, "mprotect failed: {:?}", std::io::Error::last_os_error());

            Self { base: ptr.cast::<u8>(), page_size }
        }

        fn write_arg_at_guard(&mut self, arg: &fscrypt_add_key_arg) -> usize {
            self.write_flush_at_guard(arg, &[])
        }

        fn write_flush_at_guard(&mut self, arg: &fscrypt_add_key_arg, raw_key: &[u8]) -> usize {
            let arg_size = std::mem::size_of::<fscrypt_add_key_arg>();
            let total_size = arg_size.checked_add(raw_key.len()).expect("size overflow");
            assert!(total_size <= self.page_size);
            let offset = self.page_size - total_size;
            // SAFETY: `offset + total_size == self.page_size`, so `arg_ptr` lies within `self`'s
            // RW page and `total_size` writable bytes end flush at the start of the `PROT_NONE`
            // guard page. Neither `arg` nor `raw_key` overlaps the mapped RW page.
            unsafe {
                let arg_ptr = self.base.add(offset);
                std::ptr::copy_nonoverlapping(arg.as_bytes().as_ptr(), arg_ptr, arg_size);
                if !raw_key.is_empty() {
                    std::ptr::copy_nonoverlapping(
                        raw_key.as_ptr(),
                        arg_ptr.add(arg_size),
                        raw_key.len(),
                    );
                }
            }
            offset
        }

        fn ioctl_add_key(&mut self, dir: &std::fs::File, offset: usize) -> std::io::Result<()> {
            let end = offset
                .checked_add(std::mem::size_of::<fscrypt_add_key_arg>())
                .expect("fscrypt_add_key_arg offset overflow");
            assert!(end <= self.page_size, "offset {offset} out of bounds for RW page");
            // SAFETY: `end <= self.page_size` guarantees `offset..end` lies within `self`'s RW
            // page, `self` is uniquely borrowed (`&mut self`) while the kernel reads the header
            // (plus any payload up to the guard page) and writes back `key_spec.u.identifier`, and
            // `dir` is open.
            let ret = unsafe {
                let arg_ptr = self.base.add(offset);
                libc::ioctl(dir.as_raw_fd(), FS_IOC_ADD_ENCRYPTION_KEY.try_into().unwrap(), arg_ptr)
            };
            if ret == 0 {
                Ok(())
            } else {
                assert_eq!(ret, -1);
                Err(std::io::Error::last_os_error())
            }
        }

        fn read_arg(&self, offset: usize) -> fscrypt_add_key_arg {
            let mut bytes = [0u8; std::mem::size_of::<fscrypt_add_key_arg>()];
            let end = offset.checked_add(bytes.len()).expect("fscrypt_add_key_arg offset overflow");
            assert!(end <= self.page_size, "offset {offset} out of bounds for RW page");
            // SAFETY: `end <= self.page_size` guarantees `offset..end` lies within `self`'s
            // readable RW page and does not overlap `bytes`.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    self.base.add(offset),
                    bytes.as_mut_ptr(),
                    bytes.len(),
                );
            }
            fscrypt_add_key_arg::read_from_bytes(&bytes).unwrap()
        }

        fn add_key_at_guard_expect_err(
            &mut self,
            dir: &std::fs::File,
            arg: &fscrypt_add_key_arg,
            expected_errno: i32,
            label: &str,
        ) {
            let offset = self.write_arg_at_guard(arg);
            let err = self
                .ioctl_add_key(dir, offset)
                .expect_err(&format!("expected failure for {label}"));
            assert_eq!(
                err.raw_os_error(),
                Some(expected_errno),
                "expected errno {expected_errno} for {label}",
            );
        }

        fn add_key_flush_ok(
            &mut self,
            dir: &std::fs::File,
            arg: &fscrypt_add_key_arg,
            raw_key: &[u8],
        ) -> fscrypt_add_key_arg {
            let offset = self.write_flush_at_guard(arg, raw_key);
            self.ioctl_add_key(dir, offset).unwrap_or_else(|e| {
                panic!("expected valid raw_size={} to succeed: {e:?}", raw_key.len())
            });
            self.read_arg(offset)
        }
    }

    impl Drop for GuardedAddKeyBuf {
        fn drop(&mut self) {
            // SAFETY: `self.base` and `self.page_size * 2` match the original `mmap` call.
            unsafe {
                libc::munmap(self.base.cast(), self.page_size * 2);
            }
        }
    }

    #[test]
    #[serial]
    fn add_encryption_key_bounds_and_reserved_fields_reject_before_reading_payload() {
        let Some(root_path) = get_root_path() else { return };
        let root_dir = std::fs::File::open(&root_path).expect("open root_path failed");
        let mut guarded = GuardedAddKeyBuf::new();

        const FSCRYPT_MIN_KEY_SIZE: u32 = 16;
        const FSCRYPT_MAX_HW_WRAPPED_KEY_SIZE: u32 = 128;

        let base_arg = || fscrypt_add_key_arg {
            key_spec: fscrypt_key_specifier {
                type_: FSCRYPT_KEY_SPEC_TYPE_IDENTIFIER,
                ..Default::default()
            },
            raw_size: FSCRYPT_MAX_KEY_SIZE,
            ..Default::default()
        };

        // Undersized and oversized `raw_size` must return EINVAL before touching the guard page.
        for raw_size in [
            0u32,
            1,
            FSCRYPT_MIN_KEY_SIZE - 1,
            FSCRYPT_MAX_KEY_SIZE + 1,
            FSCRYPT_MAX_HW_WRAPPED_KEY_SIZE,
            4096,
            1 << 20,
            u32::MAX,
        ] {
            let mut arg = base_arg();
            arg.raw_size = raw_size;
            guarded.add_key_at_guard_expect_err(
                &root_dir,
                &arg,
                libc::EINVAL,
                &format!("raw_size={raw_size}"),
            );
        }

        // Invalid reserved fields, flags, key_spec fields, and mutually exclusive key_id+raw_size
        // must fail with EINVAL before reading the payload.
        let mut bad_reserved_first = base_arg();
        bad_reserved_first.__reserved[0] = 1;
        let mut bad_reserved_last = base_arg();
        bad_reserved_last.__reserved[6] = 1;
        let mut bad_spec_reserved = base_arg();
        bad_spec_reserved.key_spec.__reserved = 1;
        let mut bad_spec_union_first = base_arg();
        bad_spec_union_first.key_spec.u.__reserved = std::array::from_fn(|i| u8::from(i == 0));
        let mut bad_spec_union_last = base_arg();
        bad_spec_union_last.key_spec.u.__reserved = std::array::from_fn(|i| u8::from(i == 31));
        let mut unknown_flag = base_arg();
        unknown_flag.__flags = 0x2;
        let mut hw_wrapped_too_small = base_arg();
        hw_wrapped_too_small.__flags = __FSCRYPT_ADD_KEY_FLAG_HW_WRAPPED;
        hw_wrapped_too_small.raw_size = FSCRYPT_MIN_KEY_SIZE - 1;
        let mut hw_wrapped_too_large = base_arg();
        hw_wrapped_too_large.__flags = __FSCRYPT_ADD_KEY_FLAG_HW_WRAPPED;
        hw_wrapped_too_large.raw_size = FSCRYPT_MAX_HW_WRAPPED_KEY_SIZE + 1;
        let mut hw_wrapped_oversized = base_arg();
        hw_wrapped_oversized.__flags = __FSCRYPT_ADD_KEY_FLAG_HW_WRAPPED;
        hw_wrapped_oversized.raw_size = 4096;
        let mut hw_wrapped_descriptor = base_arg();
        hw_wrapped_descriptor.__flags = __FSCRYPT_ADD_KEY_FLAG_HW_WRAPPED;
        hw_wrapped_descriptor.key_spec.type_ = FSCRYPT_KEY_SPEC_TYPE_DESCRIPTOR;
        let mut bad_type = base_arg();
        bad_type.key_spec.type_ = 99;
        let mut key_id_with_raw = base_arg();
        key_id_with_raw.key_id = 1;
        let mut key_id_with_oversized_raw = base_arg();
        key_id_with_oversized_raw.key_id = 1;
        key_id_with_oversized_raw.raw_size = 4096;

        for (label, arg) in [
            ("__reserved[0]", bad_reserved_first),
            ("__reserved[6]", bad_reserved_last),
            ("key_spec.__reserved", bad_spec_reserved),
            ("key_spec.u.__reserved[0]", bad_spec_union_first),
            ("key_spec.u.__reserved[31]", bad_spec_union_last),
            ("unknown __flags", unknown_flag),
            ("hw_wrapped undersized", hw_wrapped_too_small),
            ("hw_wrapped too large", hw_wrapped_too_large),
            ("hw_wrapped raw_size=4096", hw_wrapped_oversized),
            ("hw_wrapped with descriptor", hw_wrapped_descriptor),
            ("invalid key_spec.type_", bad_type),
            ("key_id with non-zero raw_size", key_id_with_raw),
            ("key_id with oversized raw_size", key_id_with_oversized_raw),
        ] {
            guarded.add_key_at_guard_expect_err(&root_dir, &arg, libc::EINVAL, label);
        }

        // Valid `__FSCRYPT_ADD_KEY_FLAG_HW_WRAPPED` arguments on a mount without inlinecrypt
        // return ENOTSUP before touching the guard page.
        for raw_size in [FSCRYPT_MAX_KEY_SIZE, FSCRYPT_MAX_HW_WRAPPED_KEY_SIZE] {
            let mut hw_wrapped_unsupported = base_arg();
            hw_wrapped_unsupported.__flags = __FSCRYPT_ADD_KEY_FLAG_HW_WRAPPED;
            hw_wrapped_unsupported.raw_size = raw_size;
            guarded.add_key_at_guard_expect_err(
                &root_dir,
                &hw_wrapped_unsupported,
                libc::ENOTSUP,
                &format!("hw_wrapped raw_size={raw_size}"),
            );
        }

        // Control: valid `raw_size` values bordering the guard page DO attempt to read `raw[]` and
        // therefore fail with EFAULT.
        for raw_size in [FSCRYPT_MIN_KEY_SIZE, FSCRYPT_MAX_KEY_SIZE] {
            let mut arg = base_arg();
            arg.raw_size = raw_size;
            guarded.add_key_at_guard_expect_err(
                &root_dir,
                &arg,
                libc::EFAULT,
                &format!("guard page control raw_size={raw_size}"),
            );
        }

        // Boundary check: valid 16-byte and 64-byte keys placed flush against the guard page
        // succeed without over-reading past `raw_size`.
        for raw_size in [FSCRYPT_MIN_KEY_SIZE, FSCRYPT_MAX_KEY_SIZE] {
            let mut arg = base_arg();
            arg.raw_size = raw_size;
            let raw_key: Vec<u8> = (0..raw_size).map(|i| (i as u8).wrapping_add(0x5A)).collect();
            let arg_struct = guarded.add_key_flush_ok(&root_dir, &arg, &raw_key);
            // SAFETY: `FS_IOC_ADD_ENCRYPTION_KEY` populated `key_spec.u.identifier` for
            // `FSCRYPT_KEY_SPEC_TYPE_IDENTIFIER`.
            let identifier = unsafe { arg_struct.key_spec.u.identifier.value };
            assert_eq!(remove_encryption_key(&root_dir, identifier), 0);
        }
    }

    #[test]
    #[serial]
    fn remove_encryption_key_validates_fields_and_clears_status_flags() {
        let Some(root_path) = get_root_path() else { return };
        let root_dir = std::fs::File::open(&root_path).expect("open root_path failed");

        let (ret, arg_vec) = add_encryption_key(&root_dir);
        assert_eq!(ret, 0, "add_encryption_key failed: {:?}", std::io::Error::last_os_error());
        let (arg_struct_bytes, _) = arg_vec.split_at(std::mem::size_of::<fscrypt_add_key_arg>());
        let arg_struct = fscrypt_add_key_arg::read_from_bytes(arg_struct_bytes).unwrap();
        // SAFETY: `FS_IOC_ADD_ENCRYPTION_KEY` populated `key_spec.u.identifier` for
        // `FSCRYPT_KEY_SPEC_TYPE_IDENTIFIER`.
        let identifier = unsafe { arg_struct.key_spec.u.identifier.value };

        let ioctl_remove_key = |arg: &mut fscrypt_remove_key_arg| -> std::io::Result<()> {
            // SAFETY: `root_dir` is open and `arg` points to a valid mutable
            // `fscrypt_remove_key_arg`.
            let ret = unsafe {
                libc::ioctl(
                    root_dir.as_raw_fd(),
                    FS_IOC_REMOVE_ENCRYPTION_KEY.try_into().unwrap(),
                    arg,
                )
            };
            if ret == 0 {
                Ok(())
            } else {
                assert_eq!(ret, -1);
                Err(std::io::Error::last_os_error())
            }
        };

        let base_remove_arg = || {
            let mut arg = fscrypt_remove_key_arg {
                key_spec: fscrypt_key_specifier {
                    type_: FSCRYPT_KEY_SPEC_TYPE_IDENTIFIER,
                    ..Default::default()
                },
                ..Default::default()
            };
            arg.key_spec.u.identifier.value = identifier;
            arg
        };

        const SENTINEL_FLAGS: u32 = 0xDEAD_BEEF;

        let mut bad_reserved_first = base_remove_arg();
        bad_reserved_first.__reserved[0] = 1;
        let mut bad_reserved_last = base_remove_arg();
        bad_reserved_last.__reserved[4] = 1;
        let mut bad_spec_reserved = base_remove_arg();
        bad_spec_reserved.key_spec.__reserved = 1;
        let mut bad_type = base_remove_arg();
        bad_type.key_spec.type_ = 99;
        let mut descriptor_with_reserved = fscrypt_remove_key_arg {
            key_spec: fscrypt_key_specifier {
                type_: FSCRYPT_KEY_SPEC_TYPE_DESCRIPTOR,
                ..Default::default()
            },
            ..Default::default()
        };
        descriptor_with_reserved.__reserved[0] = 1;

        for (label, mut arg) in [
            ("__reserved[0]", bad_reserved_first),
            ("__reserved[4]", bad_reserved_last),
            ("key_spec.__reserved", bad_spec_reserved),
            ("invalid key_spec.type_", bad_type),
            ("descriptor with non-zero __reserved", descriptor_with_reserved),
        ] {
            arg.removal_status_flags = SENTINEL_FLAGS;
            let err =
                ioctl_remove_key(&mut arg).expect_err(&format!("expected failure for {label}"));
            assert_eq!(err.raw_os_error(), Some(libc::EINVAL), "expected EINVAL for {label}");
            assert_eq!(
                arg.removal_status_flags, SENTINEL_FLAGS,
                "expected flags unmodified on EINVAL for {label}",
            );
        }

        // Valid removal succeeds, clears `removal_status_flags`, and forgets the key.
        let mut valid_arg = base_remove_arg();
        valid_arg.removal_status_flags = SENTINEL_FLAGS;
        ioctl_remove_key(&mut valid_arg).unwrap_or_else(|e| {
            panic!("expected valid FS_IOC_REMOVE_ENCRYPTION_KEY to succeed: {e:?}")
        });
        assert_eq!(valid_arg.removal_status_flags, 0);

        // Repeating the removal confirms the key was actually forgotten and leaves
        // `removal_status_flags` unmodified on ENOKEY.
        valid_arg.removal_status_flags = SENTINEL_FLAGS;
        let err = ioctl_remove_key(&mut valid_arg)
            .expect_err("expected repeat removal to fail with ENOKEY");
        assert_eq!(err.raw_os_error(), Some(libc::ENOKEY));
        assert_eq!(valid_arg.removal_status_flags, SENTINEL_FLAGS);
    }

    #[repr(C)]
    struct FsverityDigestSha256 {
        header: fsverity_digest,
        digest: [u8; 32],
    }

    fn enable_verity(file: &std::fs::File) -> Result<(), std::io::Error> {
        let arg = fsverity_enable_arg {
            version: 1,
            hash_algorithm: FS_VERITY_HASH_ALG_SHA256,
            block_size: 4096,
            ..Default::default()
        };
        // SAFETY: `file` is an open `File` and `&arg` points to a valid `fsverity_enable_arg`.
        let ret = unsafe {
            libc::ioctl(file.as_raw_fd(), FS_IOC_ENABLE_VERITY.try_into().unwrap(), &arg)
        };
        if ret != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    fn measure_verity(file: &std::fs::File) -> Result<[u8; 32], std::io::Error> {
        assert_eq!(
            std::mem::offset_of!(FsverityDigestSha256, digest),
            std::mem::size_of::<fsverity_digest>()
        );
        let mut arg = FsverityDigestSha256 {
            header: fsverity_digest { digest_size: 32, ..Default::default() },
            digest: [0u8; 32],
        };
        // SAFETY: `file` is an open `File` and `&mut arg` points to a `fsverity_digest` header
        // immediately followed by 32 bytes for the SHA-256 digest.
        let ret = unsafe {
            libc::ioctl(file.as_raw_fd(), FS_IOC_MEASURE_VERITY.try_into().unwrap(), &mut arg)
        };
        if ret != 0 {
            return Err(std::io::Error::last_os_error());
        }
        assert_eq!(arg.header.digest_algorithm, FS_VERITY_HASH_ALG_SHA256 as u16);
        assert_eq!(arg.header.digest_size, 32);
        Ok(arg.digest)
    }

    /// Regression test for b/594985851: an fs-verity file inside a software-fscrypt directory must
    /// still be stat-able and unlink-able by its ciphertext no-key name after removing the
    /// wrapping key and evicting caches, and readable with intact verity metadata after unlocking.
    #[test]
    #[serial]
    fn locked_fsverity_file_stat_unlock_and_unlink() {
        let Some(root_path) = get_root_path() else { return };
        let root_dir = std::fs::File::open(&root_path).expect("open root failed");
        let dir_path = PathBuf::from(&root_path).join("locked_fsverity_dir");
        let _ = std::fs::remove_dir_all(&dir_path);
        std::fs::create_dir_all(&dir_path).expect("create_dir_all failed");

        struct Cleanup {
            root_dir: std::fs::File,
            key_identifier: Option<[u8; 16]>,
            dir_path: PathBuf,
        }
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.dir_path);
                if let Some(identifier) = self.key_identifier {
                    let _ = remove_encryption_key(&self.root_dir, identifier);
                }
            }
        }
        let mut cleanup = Cleanup {
            root_dir: root_dir.try_clone().expect("clone root_dir failed"),
            key_identifier: None,
            dir_path: dir_path.clone(),
        };

        let (ret, arg_vec) = add_encryption_key(&root_dir);
        assert_eq!(ret, 0, "add encryption key failed: {:?}", std::io::Error::last_os_error());
        let (arg_struct, raw_key) = fscrypt_add_key_arg::read_from_prefix(&arg_vec).unwrap();
        // SAFETY: `add_encryption_key` sets `key_spec.type_` to `FSCRYPT_KEY_SPEC_TYPE_IDENTIFIER`.
        let identifier = unsafe { arg_struct.key_spec.u.identifier.value };
        cleanup.key_identifier = Some(identifier);

        let dir = std::fs::File::open(&dir_path).expect("open dir failed");
        assert_eq!(
            set_encryption_policy(&dir, identifier),
            0,
            "set encryption policy failed: {:?}",
            std::io::Error::last_os_error()
        );
        drop(dir);

        let plain_path = dir_path.join("verity_state.xml");
        let payload: Vec<u8> = (0..(8192 + 123)).map(|i| (i % 251) as u8).collect();
        std::fs::write(&plain_path, &payload).expect("write verity file failed");

        let ro_file = std::fs::File::open(&plain_path).expect("open ro failed");
        enable_verity(&ro_file).expect("enable_verity failed");
        let expected_digest = measure_verity(&ro_file).expect("measure_verity failed");
        drop(ro_file);

        let orig_meta = std::fs::metadata(&plain_path).expect("stat plaintext failed");
        let orig_ino = orig_meta.ino();
        let orig_size = orig_meta.len();

        // Lock the directory and evict Starnix + Fxfs caches so the next lookup reloads the
        // locked fs-verity object without its fscrypt wrapping key.
        assert_eq!(remove_encryption_key(&root_dir, identifier), 0);
        cleanup.key_identifier = None;
        std::fs::write("/proc/sys/vm/drop_caches", "2").expect("drop_caches failed");

        let single_entry_in = |dir: &PathBuf| {
            let mut entries = std::fs::read_dir(dir).expect("readdir locked dir failed");
            let entry =
                entries.next().expect("missing locked file entry").expect("dir entry failed");
            assert!(entries.next().is_none(), "expected single entry in locked dir");
            entry
        };

        let entry = single_entry_in(&dir_path);
        assert_ne!(entry.file_name(), "verity_state.xml");
        let nokey_path = entry.path();

        let lstat_meta =
            std::fs::symlink_metadata(&nokey_path).expect("lstat on locked fsverity file failed");
        assert!(lstat_meta.is_file());
        assert_eq!(lstat_meta.ino(), orig_ino);
        assert_eq!(lstat_meta.len(), orig_size);

        let stat_meta =
            std::fs::metadata(&nokey_path).expect("stat on locked fsverity file failed");
        assert!(stat_meta.is_file());
        assert_eq!(stat_meta.ino(), orig_ino);

        let open_err = std::fs::File::open(&nokey_path)
            .expect_err("opening locked fsverity file must fail with ENOKEY");
        assert_eq!(open_err.raw_os_error(), Some(libc::ENOKEY));

        // Unlock without dropping caches and verify file contents, verity measurement, and write
        // protection still work.
        assert_eq!(add_encryption_key_with_key_bytes(&root_dir, raw_key).0, 0);
        cleanup.key_identifier = Some(identifier);

        let mut unlocked_file =
            std::fs::File::open(&plain_path).expect("open unlocked fsverity file failed");
        let mut read_back = Vec::new();
        unlocked_file.read_to_end(&mut read_back).expect("read unlocked fsverity file failed");
        assert_eq!(read_back, payload);
        assert_eq!(
            measure_verity(&unlocked_file).expect("measure_verity after unlock failed"),
            expected_digest
        );
        drop(unlocked_file);

        let write_err = std::fs::OpenOptions::new()
            .write(true)
            .open(&plain_path)
            .expect_err("opening fsverity file for write must fail with EACCES");
        assert_eq!(write_err.raw_os_error(), Some(libc::EACCES));

        // Lock and evict caches again, then stat and unlink the locked fs-verity file and its
        // parent directory (matching vold_prepare_subdirs destroy).
        assert_eq!(remove_encryption_key(&root_dir, identifier), 0);
        cleanup.key_identifier = None;
        std::fs::write("/proc/sys/vm/drop_caches", "2").expect("drop_caches failed");

        let nokey_path = single_entry_in(&dir_path).path();

        std::fs::symlink_metadata(&nokey_path)
            .expect("lstat before unlink on locked fsverity file failed");
        std::fs::remove_file(&nokey_path).expect("unlink locked fsverity file failed");
        std::fs::remove_dir(&dir_path).expect("rmdir locked dir failed");
        assert!(!dir_path.exists());
    }

    #[test]
    #[serial]
    fn set_encryption_policy_on_readonly_bind_mount_returns_erofs() {
        let Some(root_path) = get_root_path() else { return };
        let root_dir = std::fs::File::open(&root_path).expect("open root failed");
        let base_dir = std::path::Path::new(&root_path).join("ro_set_policy_test");
        let _ = std::fs::remove_dir_all(&base_dir);
        let target_dir = base_dir.join("target");
        let mount_target = base_dir.join("bind_target");
        std::fs::create_dir_all(&target_dir).unwrap();
        std::fs::create_dir_all(&mount_target).unwrap();

        let src_c = std::ffi::CString::new(target_dir.as_os_str().as_bytes()).unwrap();
        let dst_c = std::ffi::CString::new(mount_target.as_os_str().as_bytes()).unwrap();
        struct Cleanup {
            root_dir: std::fs::File,
            key_identifier: Option<[u8; 16]>,
            mounted: bool,
            mount_target: std::ffi::CString,
            base_dir: std::path::PathBuf,
        }
        impl Drop for Cleanup {
            fn drop(&mut self) {
                if self.mounted {
                    // SAFETY: `self.mount_target` is a valid NUL-terminated CString.
                    unsafe { libc::umount2(self.mount_target.as_ptr(), libc::MNT_DETACH) };
                }
                let _ = std::fs::remove_dir_all(&self.base_dir);
                if let Some(identifier) = self.key_identifier {
                    let _ = remove_encryption_key(&self.root_dir, identifier);
                }
            }
        }
        let mut cleanup = Cleanup {
            root_dir: root_dir.try_clone().expect("clone root_dir"),
            key_identifier: None,
            mounted: false,
            mount_target: dst_c.clone(),
            base_dir: base_dir.clone(),
        };

        let (ret, arg_vec) = add_encryption_key(&root_dir);
        assert_eq!(ret, 0, "add encryption key failed: {:?}", std::io::Error::last_os_error());
        let (arg_struct_bytes, _) = arg_vec.split_at(std::mem::size_of::<fscrypt_add_key_arg>());
        let arg_struct = fscrypt_add_key_arg::read_from_bytes(arg_struct_bytes).unwrap();
        // SAFETY: `add_encryption_key` populates the `identifier` union variant.
        let identifier = unsafe { arg_struct.key_spec.u.identifier.value };
        cleanup.key_identifier = Some(identifier);

        // SAFETY: `src_c` and `dst_c` are valid NUL-terminated CStrings.
        let bind_ret = unsafe {
            libc::mount(
                src_c.as_ptr(),
                dst_c.as_ptr(),
                std::ptr::null(),
                libc::MS_BIND,
                std::ptr::null(),
            )
        };
        assert_eq!(bind_ret, 0, "bind mount failed: {:?}", std::io::Error::last_os_error());
        cleanup.mounted = true;

        // SAFETY: `dst_c` is a valid NUL-terminated CString.
        let ro_ret = unsafe {
            libc::mount(
                std::ptr::null(),
                dst_c.as_ptr(),
                std::ptr::null(),
                libc::MS_BIND | libc::MS_REMOUNT | libc::MS_RDONLY,
                std::ptr::null(),
            )
        };
        assert_eq!(ro_ret, 0, "ro bind remount failed: {:?}", std::io::Error::last_os_error());

        let ro_dir = std::fs::File::open(&mount_target).expect("open ro bind target");

        // Argument read and policy flag validation precede EROFS.
        // SAFETY: passing null pointer intentionally tests EFAULT handling.
        let fault_ret = unsafe {
            libc::ioctl(
                ro_dir.as_raw_fd(),
                FS_IOC_SET_ENCRYPTION_POLICY.try_into().unwrap(),
                std::ptr::null::<fscrypt_policy_v2>(),
            )
        };
        assert_eq!(fault_ret, -1);
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EFAULT));

        assert_eq!(set_encryption_policy_with_flags(&ro_dir, identifier, 0xff), -1);
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EINVAL));

        assert_eq!(set_encryption_policy(&ro_dir, identifier), -1);
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EROFS));
    }

    struct EncryptedTestDir {
        root_dir: std::fs::File,
        dir_path: PathBuf,
        raw_key: Vec<u8>,
        identifier: [u8; 16],
        key_installed: bool,
    }

    impl EncryptedTestDir {
        fn new(root_path: &str, name: &str) -> Self {
            let root_dir = std::fs::File::open(root_path).expect("open root_path failed");
            let dir_path = PathBuf::from(root_path).join(name);
            let _ = std::fs::remove_dir_all(&dir_path);
            std::fs::create_dir_all(&dir_path).expect("create_dir_all failed");

            let (ret, arg_vec) = add_encryption_key(&root_dir);
            assert_eq!(ret, 0, "add encryption key failed: {:?}", std::io::Error::last_os_error());
            let (arg_struct, raw_key) = fscrypt_add_key_arg::read_from_prefix(&arg_vec).unwrap();
            // SAFETY: `add_encryption_key` sets `key_spec.type_` to
            // `FSCRYPT_KEY_SPEC_TYPE_IDENTIFIER`.
            let identifier = unsafe { arg_struct.key_spec.u.identifier.value };

            let dir = std::fs::File::open(&dir_path).expect("open encrypted dir failed");
            assert_eq!(
                set_encryption_policy(&dir, identifier),
                0,
                "set_encryption_policy failed: {:?}",
                std::io::Error::last_os_error()
            );
            drop(dir);

            Self { root_dir, dir_path, raw_key: raw_key.to_vec(), identifier, key_installed: true }
        }

        fn lock_without_drop_caches(&mut self) {
            assert_eq!(
                remove_encryption_key(&self.root_dir, self.identifier),
                0,
                "remove_encryption_key failed: {:?}",
                std::io::Error::last_os_error()
            );
            self.key_installed = false;
        }

        fn lock_and_drop_caches(&mut self) {
            self.lock_without_drop_caches();
            // Work around https://fxbug.dev/358420498 (not required on Linux, where
            // FS_IOC_REMOVE_ENCRYPTION_KEY evicts cached keys immediately): dropping caches forces
            // Fxfs to evict its cached unwrapped keys so it enters locked mode immediately rather
            // than waiting for background key cache expiration. Note that this also purges
            // Starnix's dcache (including any negative dentries cached prior to this call).
            std::fs::write("/proc/sys/vm/drop_caches", "2").expect("drop_caches failed");
        }

        fn unlock(&mut self) {
            let (ret, _) = add_encryption_key_with_key_bytes(&self.root_dir, &self.raw_key);
            assert_eq!(
                ret,
                0,
                "re-add encryption key failed: {:?}",
                std::io::Error::last_os_error()
            );
            self.key_installed = true;
        }
    }

    impl Drop for EncryptedTestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir_path);
            if self.key_installed {
                let _ = remove_encryption_key(&self.root_dir, self.identifier);
            }
        }
    }

    #[test]
    #[serial]
    fn negative_cache_locked_plaintext_lookup_visible_after_unlock() {
        let Some(root_path) = get_root_path() else { return };
        let mut env = EncryptedTestDir::new(&root_path, "neg_cache_locked_plaintext_dir");

        let file_path = env.dir_path.join("secret.txt");
        std::fs::write(&file_path, "payload").expect("write secret.txt failed");

        // Lock and clear Fxfs's cached key *before* the locked-phase lookups. Because
        // `drop_caches` is not called again after those lookups, succeeding after unlock proves
        // the locked-phase `ENOENT` did not seed a Starnix negative entry under `"secret.txt"`.
        env.lock_and_drop_caches();
        for _ in 0..2 {
            assert_eq!(
                std::fs::metadata(&file_path)
                    .expect_err("plaintext lookup while locked must fail with ENOENT")
                    .kind(),
                ErrorKind::NotFound,
            );
        }

        env.unlock();
        assert_eq!(
            std::fs::read_to_string(&file_path)
                .expect("plaintext file must be visible immediately after unlock"),
            "payload",
        );
    }

    #[test]
    #[serial]
    fn negative_cache_unlocked_miss_across_lock_unlock_and_create() {
        let Some(root_path) = get_root_path() else { return };
        let mut env = EncryptedTestDir::new(&root_path, "neg_cache_miss_lock_unlock_create_dir");

        // 1. Direct miss -> create -> stat while unlocked proves create invalidates a cached
        // negative entry in an unlocked encrypted directory.
        let direct_path = env.dir_path.join("created_direct.txt");
        assert_eq!(std::fs::metadata(&direct_path).unwrap_err().kind(), ErrorKind::NotFound);
        std::fs::write(&direct_path, "direct").expect("create over cached negative failed");
        assert_eq!(std::fs::read_to_string(&direct_path).unwrap(), "direct");

        // 2. Miss while unlocked, bare Starnix lock/unlock (no `drop_caches`, so any Starnix
        // negative cached before lock is exercised across REMOVE/ADD), create, and stat.
        let bare_cycle_path = env.dir_path.join("created_after_bare_cycle.txt");
        assert_eq!(std::fs::metadata(&bare_cycle_path).unwrap_err().kind(), ErrorKind::NotFound);
        env.lock_without_drop_caches();
        env.unlock();
        std::fs::write(&bare_cycle_path, "bare_cycle").expect("create after bare cycle failed");
        assert_eq!(std::fs::read_to_string(&bare_cycle_path).unwrap(), "bare_cycle");

        // 3. Miss while unlocked, full Fxfs lock via `drop_caches` (which also purges Starnix
        // negatives cached prior to lock), locked miss (proving locked lookup does not seed a
        // negative), unlock, create, and stat.
        let full_cycle_path = env.dir_path.join("created_after_full_cycle.txt");
        assert_eq!(std::fs::metadata(&full_cycle_path).unwrap_err().kind(), ErrorKind::NotFound);
        env.lock_and_drop_caches();
        assert_eq!(std::fs::metadata(&full_cycle_path).unwrap_err().kind(), ErrorKind::NotFound);
        env.unlock();
        std::fs::write(&full_cycle_path, "full_cycle").expect("create after full cycle failed");
        assert_eq!(std::fs::read_to_string(&full_cycle_path).unwrap(), "full_cycle");
    }

    #[test]
    #[serial]
    fn negative_cache_locked_nokey_unlink_does_not_hide_same_plaintext_name() {
        let Some(root_path) = get_root_path() else { return };
        let mut env = EncryptedTestDir::new(&root_path, "neg_cache_nokey_unlink_dir");

        let original_path = env.dir_path.join("original.txt");
        std::fs::write(&original_path, "before").expect("write original.txt failed");

        // Lock and drop caches so Fxfs enters locked mode and learn the exact ciphertext no-key
        // name `N` of `original.txt`.
        env.lock_and_drop_caches();
        let mut entries = std::fs::read_dir(&env.dir_path).expect("read_dir while locked failed");
        let nokey_entry = entries.next().expect("expected one encrypted entry").unwrap();
        assert!(entries.next().is_none(), "expected single entry");
        let nokey_name = nokey_entry.file_name();
        assert_ne!(nokey_name, OsString::from("original.txt"));

        // Unlock and create a second plaintext file literally named `N` so that `N` is an
        // existing plaintext entry after unlock.
        env.unlock();
        let literal_plaintext_path = env.dir_path.join(&nokey_name);
        std::fs::write(&literal_plaintext_path, "literal_nokey_plaintext")
            .expect("create plaintext file literally named like no-key string failed");

        // Lock and drop caches again *before* unlinking `dir/N` in locked mode (which resolves
        // and unlinks `original.txt` by its no-key name). Because `drop_caches` is not called
        // after `remove_file`, reading the existing plaintext file `dir/N` immediately after
        // unlock fails with ENOENT if the locked no-key unlink wrongly seeded a negative under `N`.
        env.lock_and_drop_caches();
        std::fs::remove_file(&literal_plaintext_path).expect("unlink by no-key name failed");

        env.unlock();
        assert_eq!(std::fs::metadata(&original_path).unwrap_err().kind(), ErrorKind::NotFound);
        assert_eq!(
            std::fs::read_to_string(&literal_plaintext_path).expect(
                "existing plaintext file literally named N must remain visible after unlock"
            ),
            "literal_nokey_plaintext",
        );
    }
}
