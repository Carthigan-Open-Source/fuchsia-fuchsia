// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#[cfg(test)]
mod btf_test {
    use linux_uapi::bpf_attr;
    use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
    use zerocopy::{FromBytes, IntoBytes};

    macro_rules! root_required {
        () => {
            // SAFETY: `geteuid()` has no safety preconditions.
            if unsafe { libc::geteuid() } != 0 {
                if std::env::var_os("TEST_REQUIRE_PRIVILEGES").is_some() {
                    panic!("eBPF tests require root privileges (TEST_REQUIRE_PRIVILEGES is set)");
                }
                eprintln!("eBPF tests require root privileges, skipping");
                return;
            }
        };
    }

    fn zero_bpf_attr() -> bpf_attr {
        bpf_attr::read_from_bytes(&[0; std::mem::size_of::<bpf_attr>()])
            .expect("Failed to create bpf_attr")
    }

    unsafe fn bpf(
        command: linux_uapi::bpf_cmd,
        attr: &mut bpf_attr,
    ) -> Result<i32, std::io::Error> {
        // SAFETY: Caller guarantees `attr` and any embedded user pointers are valid for `command`.
        let result = unsafe {
            libc::syscall(
                linux_uapi::__NR_bpf.into(),
                command,
                attr as *mut bpf_attr,
                std::mem::size_of_val(attr),
            )
        };
        (result >= 0).then_some(result as i32).ok_or_else(std::io::Error::last_os_error)
    }

    fn kernel_release() -> Option<String> {
        let mut uts = std::mem::MaybeUninit::<libc::utsname>::uninit();
        // SAFETY: `uts` points to valid writable storage for `uname`.
        if unsafe { libc::uname(uts.as_mut_ptr()) } != 0 {
            return None;
        }
        // SAFETY: `uname` succeeded and initialized `uts` with NUL-terminated fields.
        let uts = unsafe { uts.assume_init() };
        // SAFETY: `uts.release` is a NUL-terminated string.
        unsafe { std::ffi::CStr::from_ptr(uts.release.as_ptr()) }.to_str().ok().map(str::to_owned)
    }

    fn is_kernel_version_at_least(min_major: u32, min_minor: u32) -> bool {
        let Some(release) = kernel_release() else {
            return false;
        };
        let mut parts = release.split(|c: char| !c.is_ascii_digit());
        let (Some(major), Some(minor)) = (parts.next(), parts.next()) else {
            return false;
        };
        match (major.parse::<u32>(), minor.parse::<u32>()) {
            (Ok(maj), Ok(min)) => (maj, min) >= (min_major, min_minor),
            _ => false,
        }
    }

    struct BtfBuilder {
        types: Vec<u8>,
        strings: Vec<u8>,
        next_id: u32,
    }

    impl BtfBuilder {
        fn new() -> Self {
            Self { types: Vec::new(), strings: vec![0], next_id: 1 }
        }

        fn add_str(&mut self, s: &str) -> u32 {
            let off = self.strings.len() as u32;
            self.strings.extend_from_slice(s.as_bytes());
            self.strings.push(0);
            off
        }

        const fn make_info(kind: u32, vlen: u32, kflag: bool) -> u32 {
            ((kflag as u32) << 31) | ((kind & 0x1f) << 24) | (vlen & 0xffff)
        }

        fn push_raw_type(&mut self, name_off: u32, info: u32, size_or_type: u32) -> u32 {
            self.types.extend_from_slice(&name_off.to_ne_bytes());
            self.types.extend_from_slice(&info.to_ne_bytes());
            self.types.extend_from_slice(&size_or_type.to_ne_bytes());
            let id = self.next_id;
            self.next_id += 1;
            id
        }

        fn add_int(&mut self, name: &str, size: u32, encoding: u32, bits: u32) -> u32 {
            let name_off = self.add_str(name);
            let id = self.push_raw_type(
                name_off,
                Self::make_info(linux_uapi::BTF_KIND_INT, 0, false),
                size,
            );
            let word = (encoding << 24) | bits;
            self.types.extend_from_slice(&word.to_ne_bytes());
            id
        }

        fn build(&self) -> Vec<u8> {
            let header = linux_uapi::btf_header {
                magic: linux_uapi::BTF_MAGIC as u16,
                version: linux_uapi::BTF_VERSION as u8,
                flags: 0,
                hdr_len: std::mem::size_of::<linux_uapi::btf_header>() as u32,
                type_off: 0,
                type_len: self.types.len() as u32,
                str_off: self.types.len() as u32,
                str_len: self.strings.len() as u32,
            };
            let mut out = Vec::with_capacity(
                std::mem::size_of::<linux_uapi::btf_header>()
                    + self.types.len()
                    + self.strings.len(),
            );
            out.extend_from_slice(header.as_bytes());
            out.extend_from_slice(&self.types);
            out.extend_from_slice(&self.strings);
            out
        }
    }

    fn bpf_btf_load_raw(raw: &[u8]) -> Result<OwnedFd, std::io::Error> {
        let mut attr = zero_bpf_attr();
        // SAFETY: `attr` is zeroed, so accessing the `BPF_BTF_LOAD` union variant is valid.
        let btf_attr = unsafe { &mut attr.__bindgen_anon_7 };
        btf_attr.btf = if raw.is_empty() { 0 } else { raw.as_ptr() as u64 };
        btf_attr.btf_size = raw.len() as u32;
        // SAFETY: `raw` remains alive and valid for `btf_size` bytes across the syscall.
        let fd = unsafe { bpf(linux_uapi::bpf_cmd_BPF_BTF_LOAD, &mut attr) }?;
        // SAFETY: `bpf(BPF_BTF_LOAD)` returns a newly owned FD on success.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    /// Calls `BPF_OBJ_GET_INFO_BY_FD` for a BTF FD, updating `info` in place and returning the
    /// written `info_len`.
    ///
    /// # Safety
    /// Any non-zero output buffer pointers in `info` (such as `btf` or `name`) must reference valid
    /// writable memory for at least `btf_size` / `name_len` bytes.
    unsafe fn bpf_btf_get_info_by_fd_with_info(
        btf_fd: BorrowedFd<'_>,
        info: &mut linux_uapi::bpf_btf_info,
    ) -> Result<u32, std::io::Error> {
        // SAFETY: `info` is valid writable storage, and the caller upholds any embedded pointers.
        unsafe { bpf_btf_get_info_raw(btf_fd, info.as_mut_bytes()) }
    }

    /// Calls `BPF_OBJ_GET_INFO_BY_FD` with a raw byte buffer, returning the updated `info_len`.
    ///
    /// # Safety
    /// Any embedded output buffer pointers and lengths in `buf` must be zero or reference valid
    /// writable memory.
    unsafe fn bpf_btf_get_info_raw(
        btf_fd: BorrowedFd<'_>,
        buf: &mut [u8],
    ) -> Result<u32, std::io::Error> {
        let mut attr = zero_bpf_attr();
        // SAFETY: `attr` is zeroed, so accessing the `info` union variant is valid.
        let info_attr = unsafe { &mut attr.info };
        info_attr.bpf_fd = btf_fd.as_raw_fd() as u32;
        info_attr.info_len = buf.len() as u32;
        info_attr.info = buf.as_mut_ptr() as u64;
        // SAFETY: `buf` is valid writable memory and the caller upholds any embedded pointers.
        let r = unsafe { bpf(linux_uapi::bpf_cmd_BPF_OBJ_GET_INFO_BY_FD, &mut attr) }?;
        assert_eq!(r, 0);
        // SAFETY: `attr.info` was initialized above and updated by the syscall.
        Ok(unsafe { attr.info.info_len })
    }

    fn bpf_btf_get_info_by_fd(
        btf_fd: BorrowedFd<'_>,
    ) -> Result<linux_uapi::bpf_btf_info, std::io::Error> {
        let mut info = linux_uapi::bpf_btf_info::default();
        // SAFETY: `info` is zeroed, so all embedded output buffer pointers and lengths are `0`.
        let info_len = unsafe { bpf_btf_get_info_by_fd_with_info(btf_fd, &mut info) }?;
        assert_eq!(info_len as usize, std::mem::size_of_val(&info));
        Ok(info)
    }

    fn build_valid_int_btf() -> Vec<u8> {
        let mut b = BtfBuilder::new();
        b.add_int("int", 4, linux_uapi::BTF_INT_SIGNED, 32);
        b.build()
    }

    fn patch_btf_header(raw: &[u8], f: impl FnOnce(&mut linux_uapi::btf_header)) -> Vec<u8> {
        let mut out = raw.to_vec();
        let hdr_len = std::mem::size_of::<linux_uapi::btf_header>();
        let mut hdr =
            linux_uapi::btf_header::read_from_bytes(&out[..hdr_len]).expect("read header");
        f(&mut hdr);
        out[..hdr_len].copy_from_slice(hdr.as_bytes());
        out
    }

    #[test]
    fn ebpf_btf_load_validation_and_obj_info() {
        root_required!();

        let valid = build_valid_int_btf();
        let hdr_len = std::mem::size_of::<linux_uapi::btf_header>();
        let valid_hdr =
            linux_uapi::btf_header::read_from_bytes(&valid[..hdr_len]).expect("read header");
        let str_start = valid_hdr.hdr_len as usize + valid_hdr.str_off as usize;

        // Empty and truncated payloads.
        assert_eq!(bpf_btf_load_raw(&[]).unwrap_err().raw_os_error(), Some(libc::EINVAL));
        assert_eq!(
            bpf_btf_load_raw(&valid[..hdr_len - 1]).unwrap_err().raw_os_error(),
            Some(libc::EINVAL)
        );

        // Header and string-section errors.
        let bad_cases = [
            patch_btf_header(&valid, |h| h.magic ^= 1),
            patch_btf_header(&valid, |h| h.hdr_len = (hdr_len - 4) as u32),
            patch_btf_header(&valid, |h| h.str_len = 0),
            patch_btf_header(&valid, |h| h.type_len = 4),
            {
                let mut bad = valid.clone();
                bad[str_start] = b'x';
                bad
            },
            {
                let mut bad = valid.clone();
                *bad.last_mut().unwrap() = b'x';
                bad
            },
        ];
        for bad in &bad_cases {
            assert_eq!(bpf_btf_load_raw(bad).unwrap_err().raw_os_error(), Some(libc::EINVAL));
        }

        // Extended btf_header with a non-zero trailing byte fails with E2BIG.
        let mut extended = Vec::with_capacity(valid.len() + 4);
        extended.extend_from_slice(&valid[..hdr_len]);
        extended.extend_from_slice(&[0, 0, 0, 1]);
        extended.extend_from_slice(&valid[hdr_len..]);
        let extended = patch_btf_header(&extended, |h| h.hdr_len = (hdr_len + 4) as u32);
        assert_eq!(bpf_btf_load_raw(&extended).unwrap_err().raw_os_error(), Some(libc::E2BIG));

        // Invalid btf pointer with non-zero btf_size fails with EFAULT.
        let mut bad_ptr_attr = zero_bpf_attr();
        {
            // SAFETY: `bad_ptr_attr` is zeroed, so accessing `__bindgen_anon_7` is valid.
            let btf_attr = unsafe { &mut bad_ptr_attr.__bindgen_anon_7 };
            btf_attr.btf = 1;
            btf_attr.btf_size = valid.len() as u32;
        }
        // SAFETY: Intentionally passing an invalid pointer to verify the kernel returns EFAULT.
        assert_eq!(
            unsafe { bpf(linux_uapi::bpf_cmd_BPF_BTF_LOAD, &mut bad_ptr_attr) }
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EFAULT)
        );

        // Unsupported header version and non-zero flags fail with EINVAL on Starnix and
        // kernel-internal errno 524 on Linux.
        const LINUX_ENOTSUPP: i32 = 524;
        for bad in
            [patch_btf_header(&valid, |h| h.version = 2), patch_btf_header(&valid, |h| h.flags = 1)]
        {
            let err = bpf_btf_load_raw(&bad).unwrap_err().raw_os_error();
            assert!(matches!(err, Some(libc::EINVAL | LINUX_ENOTSUPP)), "got {err:?}");
        }

        // Typedef cycle (1 -> 2 -> 1) fails with EEXIST.
        let mut cyclic = BtfBuilder::new();
        let a_name = cyclic.add_str("a");
        let b_name = cyclic.add_str("b");
        cyclic.push_raw_type(
            a_name,
            BtfBuilder::make_info(linux_uapi::BTF_KIND_TYPEDEF, 0, false),
            2,
        );
        cyclic.push_raw_type(
            b_name,
            BtfBuilder::make_info(linux_uapi::BTF_KIND_TYPEDEF, 0, false),
            1,
        );
        assert_eq!(
            bpf_btf_load_raw(&cyclic.build()).unwrap_err().raw_os_error(),
            Some(libc::EEXIST)
        );

        // Unsupported btf_flags is rejected with EINVAL. Before Linux 6.9 (which ignores
        // btf_token_fd unless BPF_F_TOKEN_FD is set), a non-zero btf_token_fd also fails.
        let mut flag_cases = vec![(1u32 << 31, 0i32)];
        if !is_kernel_version_at_least(6, 9) {
            flag_cases.push((0u32, 1i32));
        }
        for (flags, token_fd) in flag_cases {
            let mut attr = zero_bpf_attr();
            // SAFETY: `attr` is zeroed, so accessing `__bindgen_anon_7` is valid.
            let btf_attr = unsafe { &mut attr.__bindgen_anon_7 };
            btf_attr.btf = valid.as_ptr() as u64;
            btf_attr.btf_size = valid.len() as u32;
            btf_attr.btf_flags = flags;
            btf_attr.btf_token_fd = token_fd;
            // SAFETY: `valid` remains alive for `btf_size` bytes across the syscall.
            assert_eq!(
                unsafe { bpf(linux_uapi::bpf_cmd_BPF_BTF_LOAD, &mut attr) }
                    .unwrap_err()
                    .raw_os_error(),
                Some(libc::EINVAL)
            );
        }

        // Valid BTF load (read-only FD) and BPF_OBJ_GET_INFO_BY_FD.
        let fd = bpf_btf_load_raw(&valid).expect("load valid BTF");
        assert_eq!(
            std::fs::read_link(format!("/proc/self/fd/{}", fd.as_raw_fd())).expect("read fd link"),
            std::path::Path::new("anon_inode:btf")
        );
        // SAFETY: `fd` is a valid open file descriptor.
        let fl = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
        assert_eq!(fl & libc::O_ACCMODE, libc::O_RDONLY);
        let byte = 0u8;
        // SAFETY: `fd` is valid and `byte` is a readable 1-byte buffer.
        assert_eq!(unsafe { libc::write(fd.as_raw_fd(), (&byte as *const u8).cast(), 1) }, -1);
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EBADF));

        let info = bpf_btf_get_info_by_fd(fd.as_fd()).expect("get BTF info");
        assert!(info.id > 0);
        assert_eq!(info.btf_size as usize, valid.len());
        assert_eq!(info.name_len, 0);
        assert_eq!(info.kernel_btf, 0);
        let id = info.id;

        // Full raw BTF read.
        let mut raw_out = vec![0x55u8; valid.len()];
        let mut info = linux_uapi::bpf_btf_info {
            btf: raw_out.as_mut_ptr() as u64,
            btf_size: raw_out.len() as u32,
            ..Default::default()
        };
        // SAFETY: `raw_out` is writable for `btf_size` bytes.
        unsafe { bpf_btf_get_info_by_fd_with_info(fd.as_fd(), &mut info) }.expect("read raw BTF");
        assert_eq!(info.id, id);
        assert_eq!(info.btf_size as usize, valid.len());
        assert_eq!(raw_out, valid);

        // Truncated raw BTF read leaves trailing bytes untouched.
        const PARTIAL_LEN: usize = 8;
        let mut partial_out = vec![0xaau8; PARTIAL_LEN + 4];
        let mut info = linux_uapi::bpf_btf_info {
            btf: partial_out.as_mut_ptr() as u64,
            btf_size: PARTIAL_LEN as u32,
            ..Default::default()
        };
        // SAFETY: `partial_out` is writable for at least `PARTIAL_LEN` bytes.
        unsafe { bpf_btf_get_info_by_fd_with_info(fd.as_fd(), &mut info) }
            .expect("read partial raw BTF");
        assert_eq!(info.btf_size as usize, valid.len());
        assert_eq!(&partial_out[..PARTIAL_LEN], &valid[..PARTIAL_LEN]);
        assert_eq!(partial_out[PARTIAL_LEN], 0xaa);

        // Null output buffer with non-zero length returns EFAULT.
        let mut info =
            linux_uapi::bpf_btf_info { btf: 0, btf_size: valid.len() as u32, ..Default::default() };
        // SAFETY: Intentionally passing null with non-zero length to verify kernel returns EFAULT.
        assert_eq!(
            unsafe { bpf_btf_get_info_by_fd_with_info(fd.as_fd(), &mut info) }
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EFAULT)
        );

        // Mismatched name/name_len fails with EINVAL, invalid address fails with EFAULT, and a
        // valid buffer receives a NUL terminator for the empty user-loaded BTF name.
        let mut name_buf = [0x55u8; 4];
        let name_addr = name_buf.as_mut_ptr() as u64;
        for (name, name_len, expected) in [
            (name_addr, 0u32, libc::EINVAL),
            (0u64, name_buf.len() as u32, libc::EINVAL),
            (1u64, name_buf.len() as u32, libc::EFAULT),
        ] {
            let mut info = linux_uapi::bpf_btf_info { name, name_len, ..Default::default() };
            // SAFETY: Callers pass intentionally invalid combinations to check EINVAL/EFAULT.
            assert_eq!(
                unsafe { bpf_btf_get_info_by_fd_with_info(fd.as_fd(), &mut info) }
                    .unwrap_err()
                    .raw_os_error(),
                Some(expected)
            );
        }
        let mut info = linux_uapi::bpf_btf_info {
            name: name_addr,
            name_len: name_buf.len() as u32,
            ..Default::default()
        };
        // SAFETY: `name_buf` is writable for `name_len` bytes.
        unsafe { bpf_btf_get_info_by_fd_with_info(fd.as_fd(), &mut info) }.expect("read BTF name");
        assert_eq!(info.name_len, 0);
        assert_eq!(name_buf[0], 0);
        assert_eq!(name_buf[1], 0x55);

        // Shorter info_len (16 bytes) writes btf/btf_size/id and leaves trailing bytes intact.
        const SHORT_INFO_LEN: usize = 16;
        let full_len = std::mem::size_of::<linux_uapi::bpf_btf_info>();
        assert_eq!(std::mem::offset_of!(linux_uapi::bpf_btf_info, btf_size), 8);
        assert_eq!(std::mem::offset_of!(linux_uapi::bpf_btf_info, id), 12);
        assert!(full_len > SHORT_INFO_LEN);
        let mut short_buf = vec![0x5au8; full_len];
        short_buf[..SHORT_INFO_LEN].fill(0);
        // SAFETY: `short_buf[..SHORT_INFO_LEN]` is zeroed and writable.
        let short_len =
            unsafe { bpf_btf_get_info_raw(fd.as_fd(), &mut short_buf[..SHORT_INFO_LEN]) }
                .expect("get short BTF info");
        assert_eq!(short_len as usize, SHORT_INFO_LEN);
        assert_eq!(u64::from_ne_bytes(short_buf[0..8].try_into().unwrap()), 0);
        assert_eq!(u32::from_ne_bytes(short_buf[8..12].try_into().unwrap()) as usize, valid.len());
        assert_eq!(u32::from_ne_bytes(short_buf[12..16].try_into().unwrap()), id);
        assert!(short_buf[SHORT_INFO_LEN..].iter().all(|&b| b == 0x5a));

        // Oversized info_len succeeds with a zeroed tail (clamping info_len) and fails with E2BIG
        // when the tail contains a non-zero byte.
        let mut big_buf = vec![0u8; full_len + 8];
        // SAFETY: `big_buf` is zeroed and writable.
        let big_len = unsafe { bpf_btf_get_info_raw(fd.as_fd(), &mut big_buf) }
            .expect("get oversized BTF info");
        assert_eq!(big_len as usize, full_len);
        let big_info =
            linux_uapi::bpf_btf_info::read_from_bytes(&big_buf[..full_len]).expect("read btf_info");
        assert_eq!(big_info.id, id);
        assert_eq!(big_info.btf_size as usize, valid.len());
        assert!(big_buf[full_len..].iter().all(|&b| b == 0));

        big_buf.fill(0);
        big_buf[full_len + 7] = 1;
        // SAFETY: `big_buf` is zeroed across `bpf_btf_info` fields and writable.
        assert_eq!(
            unsafe { bpf_btf_get_info_raw(fd.as_fd(), &mut big_buf) }.unwrap_err().raw_os_error(),
            Some(libc::E2BIG)
        );
    }

    #[test]
    fn ebpf_btf_load_log_behavior() {
        root_required!();

        const BPF_LOG_LEVEL1: u32 = 1 << 0;
        const BPF_LOG_LEVEL2: u32 = 1 << 1;
        const BPF_LOG_STATS: u32 = 1 << 2;
        const BPF_LOG_FIXED: u32 = 1 << 3;
        const BPF_LOG_MAX_SIZE: u32 = u32::MAX >> 2;
        const STALE_TRUE_SIZE: u32 = 0x1234_5678;

        let valid = build_valid_int_btf();
        let invalid = patch_btf_header(&valid, |h| h.magic ^= 1);
        let check_6_4 = is_kernel_version_at_least(6, 4);
        let initial_true_size = if check_6_4 { STALE_TRUE_SIZE } else { 0 };

        let run_btf_load = |attr: &mut bpf_attr, attr_size: usize| -> (Result<OwnedFd, i32>, u32) {
            // SAFETY: Callers supply a valid `attr` and either valid user pointers or pointers
            // intended to trigger EINVAL/EFAULT.
            let result = unsafe {
                libc::syscall(
                    linux_uapi::__NR_bpf.into(),
                    linux_uapi::bpf_cmd_BPF_BTF_LOAD,
                    attr as *mut bpf_attr,
                    attr_size,
                )
            };
            let res = if result >= 0 {
                // SAFETY: `bpf(BPF_BTF_LOAD)` returns a newly owned FD on success.
                Ok(unsafe { OwnedFd::from_raw_fd(result as i32) })
            } else {
                Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(0))
            };
            // SAFETY: `attr` is initialized by the caller.
            let true_size = unsafe { attr.__bindgen_anon_7.btf_log_true_size };
            (res, true_size)
        };

        let try_load_raw = |btf: u64,
                            btf_size: u32,
                            buf: u64,
                            size: u32,
                            level: u32,
                            attr_size: usize|
         -> (Result<OwnedFd, i32>, u32) {
            let mut attr = zero_bpf_attr();
            // SAFETY: `attr` is zeroed, so accessing `__bindgen_anon_7` is valid.
            let btf_attr = unsafe { &mut attr.__bindgen_anon_7 };
            btf_attr.btf = btf;
            btf_attr.btf_size = btf_size;
            btf_attr.btf_log_buf = buf;
            btf_attr.btf_log_size = size;
            btf_attr.btf_log_level = level;
            btf_attr.btf_log_true_size = initial_true_size;
            run_btf_load(&mut attr, attr_size)
        };

        let try_load = |payload: &[u8], buf: u64, size: u32, level: u32| {
            try_load_raw(
                payload.as_ptr() as u64,
                payload.len() as u32,
                buf,
                size,
                level,
                std::mem::size_of::<bpf_attr>(),
            )
        };

        let mut log_buf = [0u8; 1024];
        let log_len = log_buf.len() as u32;

        // Invalid log flag / buffer / size combinations fail with EINVAL.
        let log_addr = log_buf.as_mut_ptr() as u64;
        for (buf, size, level) in [
            (log_addr, 0, BPF_LOG_LEVEL1),
            (0, log_len, BPF_LOG_LEVEL1),
            (log_addr, log_len, 0),
            (log_addr, log_len, 1 << 4),
            (0, 0, 1 << 4),
            (log_addr, log_len, 0x100),
            (log_addr, u32::MAX, BPF_LOG_LEVEL1),
            (log_addr, BPF_LOG_MAX_SIZE + 1, BPF_LOG_LEVEL1),
        ] {
            let (res, true_size) = try_load(&valid, buf, size, level);
            assert_eq!(res.unwrap_err(), libc::EINVAL);
            if check_6_4 {
                assert_eq!(true_size, STALE_TRUE_SIZE);
            }
        }

        let null_query_sizes = if check_6_4 {
            // Reused `bpf_attr` structs get `btf_log_true_size` cleared to 0 when `btf_log_level`
            // is 0 (both on success and on validation failure).
            let (res, true_size) = try_load(&valid, 0, 0, 0);
            assert!(res.is_ok());
            assert_eq!(true_size, 0);
            let (res, true_size) = try_load(&invalid, 0, 0, 0);
            assert_eq!(res.unwrap_err(), libc::EINVAL);
            assert_eq!(true_size, 0);

            // Linux 6.4+ allows querying `btf_log_true_size` with a null/zero-sized buffer without
            // returning ENOSPC, and accepts STATS/FIXED without LEVEL1 or LEVEL2.
            let (res, valid_query_true_size) = try_load(&valid, 0, 0, BPF_LOG_LEVEL1);
            assert!(res.is_ok());
            assert!(valid_query_true_size > 1);
            let (res, invalid_query_true_size) = try_load(&invalid, 0, 0, BPF_LOG_LEVEL1);
            assert_eq!(res.unwrap_err(), libc::EINVAL);
            assert!(invalid_query_true_size > 1);
            for level in [BPF_LOG_STATS, BPF_LOG_FIXED] {
                let log_addr = log_buf.as_mut_ptr() as u64;
                assert!(try_load(&valid, log_addr, log_len, level).0.is_ok());
            }
            Some((valid_query_true_size, invalid_query_true_size))
        } else {
            None
        };
        assert!(
            try_load(&valid, log_buf.as_mut_ptr() as u64, log_len, BPF_LOG_LEVEL1 | BPF_LOG_STATS)
                .0
                .is_ok()
        );

        let cstr_len = |buf: &[u8]| buf.iter().position(|&b| b == 0).expect("NUL-terminated log");

        // LEVEL1 on success yields a non-empty NUL-terminated log.
        log_buf.fill(b'Z');
        let (res, true_size) =
            try_load(&valid, log_buf.as_mut_ptr() as u64, log_len, BPF_LOG_LEVEL1);
        assert!(res.is_ok());
        let l1_len = cstr_len(&log_buf);
        assert!(l1_len > 0);
        if let Some((valid_query_true_size, _)) = null_query_sizes {
            assert_eq!(true_size as usize, l1_len + 1);
            assert_eq!(valid_query_true_size as usize, l1_len + 1);
        }

        // LEVEL1 on failure populates diagnostics.
        log_buf.fill(0);
        let (res, true_size) =
            try_load(&invalid, log_buf.as_mut_ptr() as u64, log_len, BPF_LOG_LEVEL1);
        assert_eq!(res.unwrap_err(), libc::EINVAL);
        let msg_len = cstr_len(&log_buf);
        assert!(msg_len >= 8);
        let full_err_log = log_buf[..msg_len].to_vec();
        if let Some((_, invalid_query_true_size)) = null_query_sizes {
            assert_eq!(true_size as usize, msg_len + 1);
            assert_eq!(invalid_query_true_size as usize, msg_len + 1);
        }

        if check_6_4 {
            // Linux 6.4+ lifts the 128-byte minimum verifier log buffer size, reports
            // `btf_log_true_size`, and supports rolling (suffix) vs `BPF_LOG_FIXED` (prefix)
            // overflow retention.
            let mut tiny_buf = [b'Z'; 8];
            let copy_len = tiny_buf.len() - 1;
            assert_ne!(&full_err_log[..copy_len], &full_err_log[full_err_log.len() - copy_len..]);
            let (res, tiny_true_size) = try_load(
                &invalid,
                tiny_buf.as_mut_ptr() as u64,
                tiny_buf.len() as u32,
                BPF_LOG_LEVEL1,
            );
            assert_eq!(res.unwrap_err(), libc::ENOSPC);
            assert_eq!(tiny_buf[copy_len], 0);
            assert_eq!(tiny_true_size as usize, full_err_log.len() + 1);
            assert_eq!(&tiny_buf[..copy_len], &full_err_log[full_err_log.len() - copy_len..]);

            tiny_buf.fill(b'Z');
            let (res, fixed_true_size) = try_load(
                &invalid,
                tiny_buf.as_mut_ptr() as u64,
                tiny_buf.len() as u32,
                BPF_LOG_LEVEL1 | BPF_LOG_FIXED,
            );
            assert_eq!(res.unwrap_err(), libc::ENOSPC);
            assert_eq!(tiny_buf[copy_len], 0);
            assert_eq!(fixed_true_size as usize, full_err_log.len() + 1);
            assert_eq!(&tiny_buf[..copy_len], &full_err_log[..copy_len]);

            // Boundary retry checks at `true_size - 1` (ENOSPC) and `true_size` (exact fit,
            // leaving trailing sentinel bytes untouched) for both rolling and BPF_LOG_FIXED modes.
            let expected_true_size = full_err_log.len() + 1;
            let mut retry_buf = vec![b'Z'; expected_true_size + 4];
            for (level, fixed) in [(BPF_LOG_LEVEL1, false), (BPF_LOG_LEVEL1 | BPF_LOG_FIXED, true)]
            {
                let short_len = expected_true_size - 1;
                let short_copy = short_len - 1;
                retry_buf.fill(b'Z');
                let (res, true_size) =
                    try_load(&invalid, retry_buf.as_mut_ptr() as u64, short_len as u32, level);
                assert_eq!(res.unwrap_err(), libc::ENOSPC);
                assert_eq!(true_size as usize, expected_true_size);
                let expected_short = if fixed {
                    &full_err_log[..short_copy]
                } else {
                    &full_err_log[full_err_log.len() - short_copy..]
                };
                assert_eq!(&retry_buf[..short_copy], expected_short);
                assert_eq!(retry_buf[short_copy], 0);
                assert!(retry_buf[short_len..].iter().all(|&b| b == b'Z'));

                retry_buf.fill(b'Z');
                let (res, true_size) = try_load(
                    &invalid,
                    retry_buf.as_mut_ptr() as u64,
                    expected_true_size as u32,
                    level,
                );
                assert_eq!(res.unwrap_err(), libc::EINVAL);
                assert_eq!(true_size as usize, expected_true_size);
                assert_eq!(&retry_buf[..full_err_log.len()], full_err_log.as_slice());
                assert_eq!(retry_buf[full_err_log.len()], 0);
                assert!(retry_buf[expected_true_size..].iter().all(|&b| b == b'Z'));
            }

            // A 28-byte `attr_size` stops before `btf_log_true_size` and must leave it untouched.
            let short_attr_size =
                std::mem::offset_of!(linux_uapi::bpf_attr__bindgen_ty_12, btf_log_true_size);
            assert_eq!(short_attr_size, 28);
            for (use_buf, level) in [(false, 0), (true, BPF_LOG_LEVEL1)] {
                log_buf.fill(b'Z');
                let (buf, size) =
                    if use_buf { (log_buf.as_mut_ptr() as u64, log_len) } else { (0, 0) };
                let (res, true_size) = try_load_raw(
                    valid.as_ptr() as u64,
                    valid.len() as u32,
                    buf,
                    size,
                    level,
                    short_attr_size,
                );
                assert!(res.is_ok());
                assert_eq!(true_size, STALE_TRUE_SIZE);
                if use_buf {
                    assert!(cstr_len(&log_buf) > 0);
                }
            }
        }

        // LEVEL2 on success populates verbose log, and on Linux 6.4+ overflows with ENOSPC for a
        // 1-byte buffer.
        log_buf.fill(0);
        let (res, true_size) =
            try_load(&valid, log_buf.as_mut_ptr() as u64, log_len, BPF_LOG_LEVEL2);
        assert!(res.is_ok());
        let verbose_len = cstr_len(&log_buf);
        assert!(verbose_len > 0);
        if check_6_4 {
            assert_eq!(true_size as usize, verbose_len + 1);

            let mut one_byte_buf = [b'Z'; 1];
            let (res, one_byte_true_size) = try_load(
                &valid,
                one_byte_buf.as_mut_ptr() as u64,
                one_byte_buf.len() as u32,
                BPF_LOG_LEVEL2,
            );
            assert_eq!(res.unwrap_err(), libc::ENOSPC);
            assert_eq!(one_byte_buf[0], 0);
            assert!(one_byte_true_size > 1);
        }

        // Invalid `btf` pointer returns EFAULT and clears `btf_log_true_size` to 0.
        for (use_buf, level) in [(false, 0), (true, BPF_LOG_LEVEL1)] {
            let (buf, size) = if use_buf { (log_buf.as_mut_ptr() as u64, log_len) } else { (0, 0) };
            let (res, true_size) = try_load_raw(
                1,
                valid.len() as u32,
                buf,
                size,
                level,
                std::mem::size_of::<bpf_attr>(),
            );
            assert_eq!(res.unwrap_err(), libc::EFAULT);
            if check_6_4 {
                assert_eq!(true_size, 0);
            }
        }

        if check_6_4 {
            // Linux 6.4+ returns EFAULT on an invalid log buffer pointer while still reporting the
            // full log size.
            let (res, true_size) = try_load(&invalid, 1, log_len, BPF_LOG_LEVEL1);
            assert_eq!(res.unwrap_err(), libc::EFAULT);
            assert_eq!(true_size as usize, full_err_log.len() + 1);
            let (res, true_size) = try_load(&valid, 1, log_len, BPF_LOG_LEVEL1);
            assert_eq!(res.unwrap_err(), libc::EFAULT);
            assert_eq!(true_size as usize, l1_len + 1);
        }
    }
}
