// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#[cfg(test)]
mod ebpf_test {
    use ebpf_loader::{MapDefinition, ProgramDefinition};
    use libc::{
        self, IPPROTO_TCP, IPPROTO_UDP, SO_COOKIE, SO_MARK, SO_SNDBUF, SOCK_DGRAM, SOCK_STREAM,
        SOL_SOCKET,
    };
    use linux_uapi::{bpf_attr, bpf_map_type_BPF_MAP_TYPE_SK_STORAGE};
    use serial_test::serial;
    use std::ffi::CString;
    use std::fs::{File, OpenOptions};
    use std::io::Write as _;
    use std::net::UdpSocket;
    use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
    use std::os::unix::net::UnixStream;
    use std::ptr::null_mut;
    use std::time::Duration;
    use test_case::test_case;
    use zerocopy::{FromBytes, Immutable, IntoBytes};

    macro_rules! root_required {
        () => {
            // SAFETY: geteuid() is always safe.
            let euid = unsafe { libc::geteuid() };
            if euid != 0 {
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
        // SAFETY: Caller guarantees `attr` and any embedded user pointers are valid for `command`;
        // passing `*mut bpf_attr` permits commands such as `BPF_OBJ_GET_INFO_BY_FD` to write back
        // into `attr`.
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

    fn gettid() -> linux_uapi::pid_t {
        // SAFETY: gettid syscall is always safe.
        unsafe { libc::syscall(linux_uapi::__NR_gettid.into()) as linux_uapi::pid_t }
    }

    fn bpf_map_create_with_btf(
        map_def: &ebpf_loader::MapDefinition,
        btf: Option<(BorrowedFd<'_>, u32, u32)>,
    ) -> Result<OwnedFd, std::io::Error> {
        let mut attr = zero_bpf_attr();

        // SAFETY: `attr` is zeroed, so it's safe to access any union variant.
        let create_map_attr = unsafe { &mut attr.__bindgen_anon_1 };
        create_map_attr.map_type = map_def.schema.map_type;
        create_map_attr.key_size = map_def.schema.key_size;
        create_map_attr.value_size = map_def.schema.value_size;
        create_map_attr.max_entries = map_def.schema.max_entries;
        create_map_attr.map_flags = map_def.schema.flags.bits();

        if let Some((btf_fd, key_type_id, value_type_id)) = btf {
            create_map_attr.btf_fd = btf_fd.as_raw_fd() as u32;
            create_map_attr.btf_key_type_id = key_type_id;
            create_map_attr.btf_value_type_id = value_type_id;
        }

        // If we have a name then copy it to the 0-terminated buffer, cropping
        // it to fit if necessary.
        if let Some(name) = map_def.name.as_ref() {
            let name_len = std::cmp::min(name.len(), create_map_attr.map_name.len() - 1);
            let name_bytes = create_map_attr.map_name.as_mut_bytes();
            name_bytes[..name_len].copy_from_slice(&name[..name_len]);
            name_bytes[name_len] = 0;
        }

        // SAFETY: `bpf()` syscall with valid arguments.
        let result = unsafe { bpf(linux_uapi::bpf_cmd_BPF_MAP_CREATE, &mut attr) };

        // SAFETY: result is an FD when non-negative.
        result.map(|fd| unsafe { OwnedFd::from_raw_fd(fd) })
    }

    fn bpf_map_create(map_def: &ebpf_loader::MapDefinition) -> Result<OwnedFd, std::io::Error> {
        bpf_map_create_with_btf(map_def, None)
    }

    fn bpf_btf_load(btf: &[u8]) -> Result<OwnedFd, std::io::Error> {
        let mut attr = zero_bpf_attr();
        // SAFETY: `attr` is zeroed, so it's safe to access any union variant.
        let btf_attr = unsafe { &mut attr.__bindgen_anon_7 };
        btf_attr.btf = btf.as_ptr() as u64;
        btf_attr.btf_size = btf.len() as u32;

        // SAFETY: `bpf()` syscall with valid arguments.
        let result = unsafe { bpf(linux_uapi::bpf_cmd_BPF_BTF_LOAD, &mut attr) };

        // SAFETY: result is an FD when non-negative.
        result.map(|fd| unsafe { OwnedFd::from_raw_fd(fd) })
    }

    fn bpf_map_update_elem<K: IntoBytes + Immutable, V: IntoBytes + Immutable>(
        map_fd: BorrowedFd<'_>,
        key: K,
        value: V,
    ) -> Result<(), std::io::Error> {
        let mut attr = zero_bpf_attr();

        // SAFETY: `attr` is zeroed, so it's safe to access any union variant.
        let update_elem_attr = unsafe { &mut attr.__bindgen_anon_2 };
        update_elem_attr.map_fd = map_fd.as_raw_fd() as u32;
        update_elem_attr.key = key.as_bytes().as_ptr() as u64;

        // SAFETY: `attr` is zeroed, so it's safe to access any union variant.
        let value_field = &mut update_elem_attr.__bindgen_anon_1;
        value_field.value = value.as_bytes().as_ptr() as u64;

        // SAFETY: `bpf()` syscall with valid arguments.
        unsafe { bpf(linux_uapi::bpf_cmd_BPF_MAP_UPDATE_ELEM, &mut attr) }.map(|r| {
            assert!(r == 0);
        })
    }

    fn bpf_map_lookup_elem<K: IntoBytes + Immutable, T: FromBytes>(
        map_fd: BorrowedFd<'_>,
        key: K,
    ) -> Result<T, std::io::Error> {
        let mut attr = zero_bpf_attr();

        // SAFETY: `attr` is zeroed, so it's safe to access any union variant.
        let update_elem_attr = unsafe { &mut attr.__bindgen_anon_2 };
        update_elem_attr.map_fd = map_fd.as_raw_fd() as u32;
        update_elem_attr.key = key.as_bytes().as_ptr() as u64;

        let mut value = vec![0; std::mem::size_of::<T>()];

        // SAFETY: `attr` is zeroed, so it's safe to access any union variant.
        let value_field = &mut update_elem_attr.__bindgen_anon_1;
        value_field.value = value.as_mut_ptr() as u64;

        // SAFETY: `bpf()` syscall with valid arguments.
        unsafe { bpf(linux_uapi::bpf_cmd_BPF_MAP_LOOKUP_ELEM, &mut attr) }.map(|r| {
            assert!(r == 0);
            T::read_from_bytes(&value).expect("Failed to convert lookup result")
        })
    }

    fn bpf_prog_load(
        code: Vec<ebpf::EbpfInstruction>,
        prog_type: linux_uapi::bpf_prog_type,
        expected_attach_type: linux_uapi::bpf_attach_type,
    ) -> Result<OwnedFd, std::io::Error> {
        let mut attr = zero_bpf_attr();

        let license = b"N/A\0";

        // SAFETY: `attr` is zeroed, so it's safe to access any union variant.
        let load_prog_attr = unsafe { &mut attr.__bindgen_anon_3 };
        load_prog_attr.prog_type = prog_type;
        load_prog_attr.insns = code.as_ptr() as u64;
        load_prog_attr.insn_cnt = code.len() as u32;
        load_prog_attr.expected_attach_type = expected_attach_type;
        load_prog_attr.log_level = 0;
        load_prog_attr.log_size = 0;
        load_prog_attr.log_buf = 0;
        load_prog_attr.license = license.as_ptr() as u64;

        // SAFETY: `bpf()` syscall with valid arguments.
        let result = unsafe { bpf(linux_uapi::bpf_cmd_BPF_PROG_LOAD, &mut attr) };

        // SAFETY: result is an FD when non-negative.
        result.map(|fd| unsafe { OwnedFd::from_raw_fd(fd) })
    }

    fn bpf_prog_attach(
        attach_type: linux_uapi::bpf_attach_type,
        attach_target: BorrowedFd<'_>,
        prog_fd: BorrowedFd<'_>,
    ) -> Result<(), std::io::Error> {
        let mut attr = zero_bpf_attr();

        // SAFETY: `attr` is zeroed, so it's safe to access any union variant.
        let attach_prog_attr = unsafe { &mut attr.__bindgen_anon_5 };
        attach_prog_attr.attach_bpf_fd = prog_fd.as_raw_fd() as u32;
        attach_prog_attr.attach_type = attach_type;
        attach_prog_attr.__bindgen_anon_1.target_fd = attach_target.as_raw_fd() as u32;

        // SAFETY: `bpf()` syscall with valid arguments.
        unsafe { bpf(linux_uapi::bpf_cmd_BPF_PROG_ATTACH, &mut attr) }.map(|r| {
            assert!(r == 0);
        })
    }

    fn bpf_prog_detach(
        attach_type: linux_uapi::bpf_attach_type,
        attach_target: BorrowedFd<'_>,
    ) -> Result<(), std::io::Error> {
        let mut attr = zero_bpf_attr();

        // SAFETY: `attr` is zeroed, so it's safe to access any union variant.
        let attach_prog_attr = unsafe { &mut attr.__bindgen_anon_5 };
        attach_prog_attr.attach_type = attach_type;
        attach_prog_attr.__bindgen_anon_1.target_fd = attach_target.as_raw_fd() as u32;

        // SAFETY: `bpf()` syscall with valid arguments.
        unsafe { bpf(linux_uapi::bpf_cmd_BPF_PROG_DETACH, &mut attr) }.map(|r| {
            assert!(r == 0);
            ()
        })
    }

    fn pollfd(
        fd: BorrowedFd<'_>,
        events: libc::c_short,
        timeout: Duration,
    ) -> Result<Option<libc::c_short>, std::io::Error> {
        let mut fds = [libc::pollfd { fd: fd.as_raw_fd(), events, revents: 0 }];

        // If the specified timeout is greater than i32::MAX milliseconds then
        // pass -1 to `poll()` to wait indefinitely.
        let timeout_ms = timeout.as_millis().try_into().unwrap_or(-1);

        // SAFETY: poll is safe to call with a valid pollfd array.
        let result = unsafe { libc::poll(fds.as_mut_ptr(), 1, timeout_ms) };

        if result < 0 {
            Err(std::io::Error::last_os_error())
        } else if result > 0 {
            Ok(Some(fds[0].revents))
        } else {
            Ok(None)
        }
    }

    fn get_socket_cookie(fd: BorrowedFd<'_>) -> Result<u64, std::io::Error> {
        let mut value: u64 = 0;
        let mut value_len: libc::socklen_t = std::mem::size_of_val(&value) as u32;
        // SAFETY: `getsockopt()` call with valid arguments.
        let result = unsafe {
            libc::getsockopt(
                fd.as_raw_fd(),
                SOL_SOCKET,
                SO_COOKIE,
                &mut value as *mut u64 as *mut libc::c_void,
                &mut value_len,
            )
        };

        if result < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            assert!(value_len == std::mem::size_of_val(&value) as u32);
            Ok(value)
        }
    }

    fn setsockopt(
        fd: BorrowedFd<'_>,
        level: libc::c_int,
        optname: libc::c_int,
        value: &[u8],
    ) -> Result<(), std::io::Error> {
        // SAFETY: `setsockopt()` call with valid arguments.
        let result = unsafe {
            libc::setsockopt(
                fd.as_raw_fd(),
                level,
                optname,
                value.as_ptr() as *mut libc::c_void,
                value.len() as libc::socklen_t,
            )
        };

        (result >= 0).then_some(()).ok_or_else(|| std::io::Error::last_os_error())
    }

    fn getsockopt(
        fd: BorrowedFd<'_>,
        level: libc::c_int,
        optname: libc::c_int,
        buffer_size: usize,
    ) -> Result<Vec<u8>, std::io::Error> {
        let mut buf = vec![0; buffer_size];
        let mut optlen = buffer_size as libc::socklen_t;
        // SAFETY: `setsockopt()` call with valid arguments.
        let result = unsafe {
            libc::getsockopt(
                fd.as_raw_fd(),
                level,
                optname,
                buf.as_mut_ptr() as *mut libc::c_void,
                &mut optlen as *mut libc::socklen_t,
            )
        };

        (result >= 0)
            .then(|| {
                buf.resize(optlen as usize, 0);
                buf
            })
            .ok_or_else(|| std::io::Error::last_os_error())
    }

    fn getpagesize() -> usize {
        // SAFETY: `sysconf()` is safe to call.
        unsafe { libc::sysconf(libc::_SC_PAGESIZE) as usize }
    }

    // Names of the eBPF maps defined in `ebpf_test_progs.c`.
    const RINGBUF_MAP_NAME: &str = "ringbuf";
    const TARGET_COOKIE_MAP_NAME: &str = "target_cookie";
    const COUNT_MAP_NAME: &str = "count";
    const TEST_RESULT_MAP_NAME: &str = "test_result";
    const SK_LOOKUP_INPUT_MAP_NAME: &str = "sk_lookup_input_map";
    const SK_LOOKUP_RESULT_MAP_NAME: &str = "sk_lookup_result_map";
    const RO_ARRAY_MAP_NAME: &str = "ro_array_map";
    const RO_HASH_MAP_NAME: &str = "ro_hash_map";
    const RO_MMAP_MAP_NAME: &str = "ro_mmap_map";
    const SK_STORAGE_MAP_NAME: &str = "sk_storage_map";
    const SPIN_LOCK_MAP_NAME: &str = "spin_lock_map";

    // LINT.IfChange
    #[repr(C)]
    #[derive(Debug, Immutable, FromBytes)]
    struct TestResult {
        uid_gid: u64,
        pid_tgid: u64,

        optlen: u64,
        optval_size: u64,
        retval: i32,
        get_retval: i32,

        ether_type: u32,
        ifindex: u32,
        mark: u32,

        sockaddr_family: u32,
        sockaddr_port: u32,
        sockaddr_ip: [u32; 4],

        sk_type: u32,
        sk_protocol: u32,
        sk_family: u32,
        sk_state: u32,
        socket_uid: u32,
        pkt_type: u32,
        _padding: u32,
    }

    #[repr(C)]
    #[derive(Debug, Immutable, FromBytes)]
    struct GlobalVariables {
        global_counter1: u64,
        global_counter2: u64,
    }

    const TEST_SOCK_OPT: libc::c_int = 12345;

    #[repr(C)]
    #[derive(Debug, Immutable, IntoBytes, FromBytes)]
    struct SkLookupInput {
        is_tcp: u32,
        is_ipv6: u32,
        tuple: [u8; 36],
    }

    #[repr(C)]
    #[derive(Debug, Default, PartialEq, Eq, Immutable, FromBytes)]
    struct SkLookupResult {
        found: u32,
        release_ret: i32,
        family: u32,
        type_: u32,
        protocol: u32,
        state: u32,
        src_port: u32,
        dst_port: u32,
        src_ip4: u32,
        dst_ip4: u32,
        src_ip6: [u32; 4],
        dst_ip6: [u32; 4],
    }

    #[repr(C)]
    #[derive(Debug, Default, PartialEq, Eq, Immutable, IntoBytes, FromBytes)]
    struct SpinLockValue {
        counter: u32,
        lock: u32,
    }
    // LINT.ThenChange(//src/starnix/tests/syscalls/rust/data/ebpf/ebpf_test_progs.c)

    #[derive(Default, Debug)]
    struct MapSet {
        maps: Vec<(MapDefinition, OwnedFd)>,
    }

    impl MapSet {
        fn new() -> Self {
            Self { maps: vec![] }
        }

        fn insert(&mut self, def: MapDefinition, fd: OwnedFd) {
            self.maps.push((def, fd));
        }

        fn find_or_insert(&mut self, new_def: MapDefinition) -> BorrowedFd<'_> {
            let index = match self.maps.iter().position(|(def, _fd)| def.name == new_def.name) {
                Some(index) => {
                    assert_eq!(self.maps[index].0, new_def);
                    index
                }
                None => {
                    let fd = bpf_map_create(&new_def).expect("Failed to create map");
                    self.maps.push((new_def, fd));
                    self.maps.len() - 1
                }
            };
            self.maps[index].1.as_fd()
        }

        fn find(&self, name: &str, expected_type: linux_uapi::bpf_map_type) -> BorrowedFd<'_> {
            let (def, fd) = self
                .maps
                .iter()
                .find(|(def, _fd)| {
                    def.name.as_ref().map(|x| x == bstr::BStr::new(name)).unwrap_or(false)
                })
                .unwrap_or_else(|| panic!("Failed to find map {}", name));
            assert!(def.schema.map_type == expected_type, "Invalid map type for map {}", name);
            fd.as_fd()
        }

        fn rss(&self) -> BorrowedFd<'_> {
            let (def, fd) = self
                .maps
                .iter()
                .find(|(def, _fd)| def.name.is_none())
                .unwrap_or_else(|| panic!("Failed to find rss map"));
            assert!(
                def.schema.map_type == linux_uapi::bpf_map_type_BPF_MAP_TYPE_ARRAY,
                "Invalid map type for map rss"
            );
            fd.as_fd()
        }

        fn ringbuf(&self) -> BorrowedFd<'_> {
            self.find(RINGBUF_MAP_NAME, linux_uapi::bpf_map_type_BPF_MAP_TYPE_RINGBUF)
        }

        fn set_target_cookie(&self, cookie: u64) {
            let target_cookie_fd =
                self.find(TARGET_COOKIE_MAP_NAME, linux_uapi::bpf_map_type_BPF_MAP_TYPE_ARRAY);
            bpf_map_update_elem(target_cookie_fd, 0u32, cookie)
                .expect("Failed to set target_cookie");
        }

        fn get_count(&self) -> u32 {
            let count_map_fd =
                self.find(COUNT_MAP_NAME, linux_uapi::bpf_map_type_BPF_MAP_TYPE_ARRAY);
            bpf_map_lookup_elem(count_map_fd, 0u32).expect("Failed to get count")
        }

        fn get_test_result(&self) -> TestResult {
            let test_result_map_fd =
                self.find(TEST_RESULT_MAP_NAME, linux_uapi::bpf_map_type_BPF_MAP_TYPE_ARRAY);
            bpf_map_lookup_elem(test_result_map_fd, 0u32).expect("Failed to test_result")
        }

        fn get_global_variables(&self) -> GlobalVariables {
            let rss_map_fd = self.rss();
            bpf_map_lookup_elem(rss_map_fd, 0u32).expect("Failed to test_result")
        }

        fn set_sk_lookup_input(&self, input: SkLookupInput) {
            let fd =
                self.find(SK_LOOKUP_INPUT_MAP_NAME, linux_uapi::bpf_map_type_BPF_MAP_TYPE_ARRAY);
            bpf_map_update_elem(fd, 0u32, input).expect("Failed to set sk_lookup_input");
        }

        fn get_sk_lookup_result(&self) -> SkLookupResult {
            let fd =
                self.find(SK_LOOKUP_RESULT_MAP_NAME, linux_uapi::bpf_map_type_BPF_MAP_TYPE_ARRAY);
            bpf_map_lookup_elem(fd, 0u32).expect("Failed to get sk_lookup_result")
        }
    }

    #[derive(Debug)]
    struct LoadedProgram {
        prog_fd: OwnedFd,
        attach_type: linux_uapi::bpf_attach_type,
    }

    impl LoadedProgram {
        fn try_new(
            name: &str,
            prog_type: linux_uapi::bpf_prog_type,
            attach_type: linux_uapi::bpf_attach_type,
            maps: &mut MapSet,
        ) -> Result<Self, std::io::Error> {
            let ProgramDefinition { mut code, maps: map_defs } =
                ebpf_loader::load_ebpf_program("data/ebpf_test_progs.o", ".text", name)
                    .expect("Failed to load program");

            let map_fds: Vec<_> = map_defs
                .into_iter()
                .map(|map_def| maps.find_or_insert(map_def).as_raw_fd())
                .collect();

            // Replace map indices with FDs.
            for inst in code.iter_mut() {
                if inst.code() == ebpf::BPF_LDDW && inst.src_reg() == ebpf::BPF_PSEUDO_MAP_IDX {
                    let map_index = inst.imm() as usize;
                    inst.set_src_reg(ebpf::BPF_PSEUDO_MAP_FD);
                    inst.set_imm(map_fds[map_index]);
                }
                if inst.code() == ebpf::BPF_LDDW && inst.src_reg() == ebpf::BPF_PSEUDO_MAP_IDX_VALUE
                {
                    let map_index = inst.imm() as usize;
                    inst.set_src_reg(ebpf::BPF_PSEUDO_MAP_VALUE);
                    inst.set_imm(map_fds[map_index]);
                }
            }

            let prog_fd = bpf_prog_load(code, prog_type, attach_type)?;

            Ok(Self { prog_fd, attach_type })
        }

        fn new(
            name: &str,
            prog_type: linux_uapi::bpf_prog_type,
            attach_type: linux_uapi::bpf_attach_type,
            maps: &mut MapSet,
        ) -> Self {
            Self::try_new(name, prog_type, attach_type, maps)
                .unwrap_or_else(|e| panic!("Failed to load program {name}: {e:?}"))
        }

        fn attach(&self) -> AttachedProgram {
            let cgroup = File::open("/sys/fs/cgroup").expect("Failed to open cgroup");
            bpf_prog_attach(self.attach_type, cgroup.as_fd(), self.prog_fd.as_fd())
                .expect("Failed to attach program");
            AttachedProgram { attach_type: self.attach_type, cgroup }
        }
    }

    struct AttachedProgram {
        attach_type: linux_uapi::bpf_attach_type,
        cgroup: File,
    }

    impl Drop for AttachedProgram {
        fn drop(&mut self) {
            let Self { attach_type, cgroup } = self;
            bpf_prog_detach(*attach_type, cgroup.as_fd()).expect("Failed to detach program");
        }
    }

    #[derive(Copy, Clone, Debug, PartialEq, Eq)]
    enum IpFamily {
        V4,
        V6,
    }

    impl IpFamily {
        fn any_addr(&self) -> std::net::SocketAddr {
            match self {
                IpFamily::V4 => "0.0.0.0:0".parse().unwrap(),
                IpFamily::V6 => "[::]:0".parse().unwrap(),
            }
        }

        fn localhost_addr(&self) -> std::net::SocketAddr {
            match self {
                IpFamily::V4 => "127.0.0.1:0".parse().unwrap(),
                IpFamily::V6 => "[::1]:0".parse().unwrap(),
            }
        }

        fn multicast_addr(&self) -> std::net::SocketAddr {
            match self {
                IpFamily::V4 => "224.1.2.3:0".parse().unwrap(),
                IpFamily::V6 => "[ff0e::1]:0".parse().unwrap(),
            }
        }

        fn ether_type(&self) -> u16 {
            match self {
                IpFamily::V4 => libc::ETH_P_IP as u16,
                IpFamily::V6 => libc::ETH_P_IPV6 as u16,
            }
        }

        fn family(&self) -> libc::c_int {
            match self {
                IpFamily::V4 => libc::AF_INET,
                IpFamily::V6 => libc::AF_INET6,
            }
        }
    }

    fn get_loopback_ifindex() -> u32 {
        let lo_index = unsafe { libc::if_nametoindex(b"lo\0".as_ptr() as *const libc::c_char) };
        assert!(lo_index > 0, "Failed to get loopback interface index");
        lo_index
    }

    fn make_ifreq(name: &std::ffi::CStr) -> libc::ifreq {
        // SAFETY: zeroed() is valid for libc::ifreq as all fields are primitive integer/array types.
        let mut ifr: libc::ifreq = unsafe { std::mem::zeroed() };
        let bytes = name.to_bytes_with_nul();
        assert!(bytes.len() <= std::mem::size_of_val(&ifr.ifr_name));
        for (dst, src) in ifr.ifr_name.iter_mut().zip(bytes) {
            *dst = *src as libc::c_char;
        }
        ifr
    }

    /// A temporary non-loopback network interface (TAP device) with assigned IPv4
    /// and IPv6 addresses used to test multicast loopback traffic.
    ///
    /// When multicast packets are sent over the loopback interface (`lo`), Netstack3
    /// delivers the original packet directly to loopback without invoking the
    /// `IP_MULTICAST_LOOP` packet duplication path. Using a non-loopback interface
    /// forces Netstack3 to transmit the original packet out of the interface while
    /// creating a duplicate looped-back copy for local delivery, verifying that
    /// packet marks and metadata are properly preserved across the duplication.
    struct TestInterface {
        _tun: Option<File>,
        ifindex: u32,
        name: CString,
        ipv4_addr: std::net::Ipv4Addr,
    }

    static TAP_COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

    impl TestInterface {
        fn new() -> Self {
            use libc::ioctl;

            let tun_file = OpenOptions::new()
                .read(true)
                .write(true)
                .open("/dev/tun")
                .or_else(|_| OpenOptions::new().read(true).write(true).open("/dev/net/tun"))
                .expect("Failed to open tun device");

            let pid = std::process::id();
            let count = TAP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let mut raw_name = format!("ebpf{pid:x}_{count}");
            raw_name.truncate(libc::IFNAMSIZ - 1);
            let name = CString::new(raw_name.as_str()).expect("Invalid CString");

            // Create a TAP device.
            let mut ifr = make_ifreq(&name);
            // SAFETY: Setting ifru_flags and calling TUNSETIFF ioctl on the
            // open tun device file descriptor.
            let ret = unsafe {
                ifr.ifr_ifru.ifru_flags =
                    (linux_uapi::IFF_TAP | linux_uapi::IFF_NO_PI) as libc::c_short;
                ioctl(tun_file.as_raw_fd(), linux_uapi::TUNSETIFF as libc::c_ulong, &mut ifr)
            };
            assert_eq!(ret, 0, "ioctl(TUNSETIFF) failed: {:?}", std::io::Error::last_os_error());

            let sock = UdpSocket::bind("0.0.0.0:0").expect("Failed to create UDP socket");

            // Wait for the interface to appear before configuring sysctls and bringing it up.
            let mut flags_ifr = make_ifreq(&name);
            for _ in 0..50 {
                // SAFETY: SIOCGIFFLAGS takes an open socket and a pointer to an
                // ifreq with ifr_name set.
                if unsafe { ioctl(sock.as_raw_fd(), libc::SIOCGIFFLAGS, &mut flags_ifr) } == 0 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }

            let write_ipv6_sysctl_if_present = |sysctl: &str, value: &str| {
                let path = format!("/proc/sys/net/ipv6/conf/{raw_name}/{sysctl}");
                // Open without `O_CREAT`: `std::fs::write` passes `O_CREAT`, for which
                // Starnix procfs returns `EROFS` instead of `ENOENT` on absent entries.
                let mut file = match OpenOptions::new().write(true).open(&path) {
                    Ok(file) => file,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
                    Err(e) => panic!("Failed to open {path} for writing: {e:?}"),
                };
                file.write_all(value.as_bytes())
                    .unwrap_or_else(|e| panic!("Failed to write {value:?} to {path}: {e:?}"));
            };

            // Ensure IPv6 is enabled and disable Duplicate Address Detection (DAD)
            // before setting `IFF_UP` so Linux does not keep added addresses in the
            // Tentative state (which causes immediate `sendto` calls to fail with
            // EADDRNOTAVAIL). On Starnix `accept_dad` is absent (ENOENT is ignored)
            // and `dad_transmits` is used instead.
            write_ipv6_sysctl_if_present("disable_ipv6", "0");
            write_ipv6_sysctl_if_present("accept_dad", "0");
            write_ipv6_sysctl_if_present("dad_transmits", "0");

            // Bring the interface up.
            // SAFETY: flags_ifr is a valid ifreq with ifr_name set;
            // SIOCSIFFLAGS sets the interface flags.
            let ret = unsafe {
                flags_ifr.ifr_ifru.ifru_flags |=
                    (libc::IFF_UP | libc::IFF_RUNNING | libc::IFF_MULTICAST) as libc::c_short;
                ioctl(sock.as_raw_fd(), libc::SIOCSIFFLAGS, &flags_ifr)
            };
            assert_eq!(ret, 0, "SIOCSIFFLAGS failed: {:?}", std::io::Error::last_os_error());

            // Assign an IPv4 address.
            let octet = (1 + (count % 200)) as u8;
            let ipv4_addr = std::net::Ipv4Addr::new(192, 168, 42, octet);
            let mut addr_ifr = make_ifreq(&name);
            // SAFETY: sockaddr_in and ifru_addr (sockaddr) have matching
            // layouts. We initialize the sockaddr_in with the IPv4 address and
            // call SIOCSIFADDR to assign it to the interface.
            let ret = unsafe {
                let sin = &mut addr_ifr.ifr_ifru.ifru_addr as *mut libc::sockaddr
                    as *mut libc::sockaddr_in;
                *sin = libc::sockaddr_in {
                    sin_family: libc::AF_INET as libc::sa_family_t,
                    sin_port: 0,
                    sin_addr: libc::in_addr { s_addr: u32::from_ne_bytes(ipv4_addr.octets()) },
                    sin_zero: [0; 8],
                };
                ioctl(sock.as_raw_fd(), libc::SIOCSIFADDR, &addr_ifr)
            };
            assert_eq!(ret, 0, "SIOCSIFADDR failed: {:?}", std::io::Error::last_os_error());

            // SAFETY: name is a valid null-terminated C string.
            let ifindex = unsafe { libc::if_nametoindex(name.as_ptr()) };
            assert!(ifindex > 0, "if_nametoindex failed");

            // Re-assert `disable_ipv6` and `dad_transmits` after bringing the link up
            // (in case a background manager toggled IPv6 after IPv4 configuration or
            // Starnix exposed the sysctl after `IFF_UP`).
            write_ipv6_sysctl_if_present("disable_ipv6", "0");
            write_ipv6_sysctl_if_present("dad_transmits", "0");

            let ipv6_addr = std::net::Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, octet as u16);
            Self::add_ipv6_addr(ifindex, ipv6_addr.octets());

            TestInterface { _tun: Some(tun_file), ifindex, name, ipv4_addr }
        }

        /// Assigns an IPv6 address to the interface using a Netlink `RTM_NEWADDR` request.
        fn add_ipv6_addr(ifindex: u32, addr: [u8; 16]) {
            // SAFETY: Creating an AF_NETLINK raw socket for route configuration.
            let fd = unsafe { libc::socket(libc::AF_NETLINK, libc::SOCK_RAW, libc::NETLINK_ROUTE) };
            assert!(fd >= 0, "socket(AF_NETLINK) failed: {:?}", std::io::Error::last_os_error());
            // SAFETY: `fd` is valid and non-negative.
            let nl_sock = unsafe { OwnedFd::from_raw_fd(fd) };

            #[repr(C)]
            struct NlMsg {
                nlh: linux_uapi::nlmsghdr,
                ifa: linux_uapi::ifaddrmsg,
                nla_addr: linux_uapi::nlattr,
                addr: [u8; 16],
                nla_local: linux_uapi::nlattr,
                local: [u8; 16],
            }

            let msg = NlMsg {
                nlh: linux_uapi::nlmsghdr {
                    nlmsg_len: std::mem::size_of::<NlMsg>() as u32,
                    nlmsg_type: linux_uapi::RTM_NEWADDR as u16,
                    nlmsg_flags: (linux_uapi::NLM_F_REQUEST
                        | linux_uapi::NLM_F_ACK
                        | linux_uapi::NLM_F_CREATE) as u16,
                    nlmsg_seq: 1,
                    nlmsg_pid: 0,
                },
                ifa: linux_uapi::ifaddrmsg {
                    ifa_family: libc::AF_INET6 as u8,
                    ifa_prefixlen: 64,
                    ifa_flags: (linux_uapi::IFA_F_PERMANENT | linux_uapi::IFA_F_NODAD) as u8,
                    ifa_scope: 0,
                    ifa_index: ifindex,
                },
                nla_addr: linux_uapi::nlattr {
                    nla_len: (std::mem::size_of::<linux_uapi::nlattr>() + 16) as u16,
                    nla_type: linux_uapi::IFA_ADDRESS as u16,
                },
                addr,
                nla_local: linux_uapi::nlattr {
                    nla_len: (std::mem::size_of::<linux_uapi::nlattr>() + 16) as u16,
                    nla_type: linux_uapi::IFA_LOCAL as u16,
                },
                local: addr,
            };

            let msg_ptr = &msg as *const _ as *const libc::c_void;
            // SAFETY: Sending the NlMsg buffer to the valid netlink socket descriptor.
            let ret = unsafe {
                libc::send(nl_sock.as_raw_fd(), msg_ptr, std::mem::size_of::<NlMsg>(), 0)
            };
            assert_eq!(ret, std::mem::size_of::<NlMsg>() as isize, "send(nl_sock) failed");

            let mut buf = [0u8; 4096];
            // SAFETY: Receiving netlink reply into a valid, appropriately-sized stack buffer.
            let len = unsafe {
                libc::recv(nl_sock.as_raw_fd(), buf.as_mut_ptr() as *mut libc::c_void, buf.len(), 0)
            };
            assert!(len > 0, "recv(nl_sock) failed");

            let (nlh, rest) = linux_uapi::nlmsghdr::read_from_prefix(&buf[..len as usize])
                .expect("Failed to parse nlmsghdr");
            assert_eq!(nlh.nlmsg_type, linux_uapi::NLMSG_ERROR as u16);
            let (err_msg, _) =
                linux_uapi::nlmsgerr::read_from_prefix(rest).expect("Failed to parse nlmsgerr");
            assert_eq!(err_msg.error, 0, "netlink RTM_NEWADDR failed with error {}", err_msg.error);
        }

        /// Binds the given socket to this interface using `SO_BINDTODEVICE`.
        fn bind_socket_to_device(&self, fd: BorrowedFd<'_>) {
            setsockopt(fd, SOL_SOCKET, libc::SO_BINDTODEVICE, self.name.as_bytes_with_nul())
                .expect("Failed to set SO_BINDTODEVICE");
        }
    }

    impl Drop for TestInterface {
        fn drop(&mut self) {
            // Closing the TUN/TAP file destroys the device in the kernel.
            drop(self._tun.take());
            // Wait for the device to finish unregistering.
            for _ in 0..50 {
                // SAFETY: self.name is a valid null-terminated C string.
                if unsafe { libc::if_nametoindex(self.name.as_ptr()) } == 0 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }

    #[derive(Copy, Clone, Debug, PartialEq, Eq)]
    enum SocketTestKind {
        Udp,
        UdpMulticast,
        TcpListener,
        TcpConnected,
    }

    impl SocketTestKind {
        fn sk_type(&self) -> u32 {
            match self {
                SocketTestKind::Udp | SocketTestKind::UdpMulticast => SOCK_DGRAM as u32,
                SocketTestKind::TcpListener | SocketTestKind::TcpConnected => SOCK_STREAM as u32,
            }
        }

        fn protocol(&self) -> u32 {
            match self {
                SocketTestKind::Udp | SocketTestKind::UdpMulticast => IPPROTO_UDP as u32,
                SocketTestKind::TcpListener | SocketTestKind::TcpConnected => IPPROTO_TCP as u32,
            }
        }
    }

    fn tcp_connect_with_mark(addr: std::net::SocketAddr, mark: u32) -> std::net::TcpStream {
        let sin;
        let sin6;
        let (domain, sockaddr_ptr, addrlen): (_, *const libc::sockaddr, _) = match addr {
            std::net::SocketAddr::V4(v4) => {
                sin = libc::sockaddr_in {
                    sin_family: libc::AF_INET as u16,
                    sin_port: v4.port().to_be(),
                    sin_addr: libc::in_addr { s_addr: u32::from_ne_bytes(v4.ip().octets()) },
                    sin_zero: [0; 8],
                };
                (
                    libc::AF_INET,
                    &sin as *const _ as *const libc::sockaddr,
                    std::mem::size_of_val(&sin) as libc::socklen_t,
                )
            }
            std::net::SocketAddr::V6(v6) => {
                sin6 = libc::sockaddr_in6 {
                    sin6_family: libc::AF_INET6 as u16,
                    sin6_port: v6.port().to_be(),
                    sin6_flowinfo: v6.flowinfo(),
                    sin6_addr: libc::in6_addr { s6_addr: v6.ip().octets() },
                    sin6_scope_id: v6.scope_id(),
                };
                (
                    libc::AF_INET6,
                    &sin6 as *const _ as *const libc::sockaddr,
                    std::mem::size_of_val(&sin6) as libc::socklen_t,
                )
            }
        };

        // SAFETY: Creating a TCP socket with valid domain, type, and protocol.
        let fd = unsafe { libc::socket(domain, SOCK_STREAM, 0) };
        assert!(fd >= 0, "Failed to create TCP socket: {:?}", std::io::Error::last_os_error());
        // SAFETY: `fd` is valid and non-negative.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        setsockopt(fd.as_fd(), SOL_SOCKET, SO_MARK, &mark.to_ne_bytes())
            .expect("Failed to set SO_MARK");

        // SAFETY: `sockaddr_ptr` points to a valid sockaddr_in or sockaddr_in6 of length `addrlen`.
        let res = unsafe { libc::connect(fd.as_raw_fd(), sockaddr_ptr, addrlen) };
        assert_eq!(res, 0, "Failed to connect TCP socket: {:?}", std::io::Error::last_os_error());
        std::net::TcpStream::from(fd)
    }

    #[test_case(IpFamily::V4, IpFamily::V4, SocketTestKind::Udp; "udp_ipv4")]
    #[test_case(IpFamily::V4, IpFamily::V4, SocketTestKind::UdpMulticast; "udp_ipv4_multicast")]
    #[test_case(IpFamily::V6, IpFamily::V4, SocketTestKind::Udp; "udp_dual_stack_ipv4")]
    #[test_case(IpFamily::V6, IpFamily::V4, SocketTestKind::UdpMulticast; "udp_dual_stack_ipv4_multicast")]
    #[test_case(IpFamily::V6, IpFamily::V6, SocketTestKind::Udp; "udp_dual_stack_ipv6")]
    #[test_case(IpFamily::V6, IpFamily::V6, SocketTestKind::UdpMulticast; "udp_dual_stack_ipv6_multicast")]
    #[test_case(IpFamily::V4, IpFamily::V4, SocketTestKind::TcpConnected; "tcp_ipv4")]
    #[test_case(IpFamily::V6, IpFamily::V4, SocketTestKind::TcpConnected; "tcp_dual_stack_ipv4")]
    #[test_case(IpFamily::V6, IpFamily::V6, SocketTestKind::TcpConnected; "tcp_dual_stack_ipv6")]
    #[serial]
    fn ebpf_egress(socket_family: IpFamily, packet_family: IpFamily, kind: SocketTestKind) {
        root_required!();

        let mut maps = MapSet::new();
        let program = LoadedProgram::new(
            "skb_test_prog",
            linux_uapi::bpf_prog_type_BPF_PROG_TYPE_CGROUP_SKB,
            linux_uapi::bpf_attach_type_BPF_CGROUP_INET_EGRESS,
            &mut maps,
        );

        // Check that the ring buffer is not signalled initially.
        let signaled = pollfd(maps.ringbuf(), libc::POLLIN, Duration::ZERO)
            .expect("Failed to poll ringbuffer FD");
        assert!(signaled == None);

        let _attached = program.attach();

        const MARK: u32 = 100;
        let (_sockets, expected_ifindex): (Box<dyn std::any::Any>, _) = match kind {
            SocketTestKind::Udp => {
                let socket =
                    UdpSocket::bind(socket_family.any_addr()).expect("Failed to create UDP socket");
                setsockopt(socket.as_fd(), SOL_SOCKET, SO_MARK, &MARK.to_ne_bytes())
                    .expect("Failed to set SO_MARK");
                let cookie = get_socket_cookie(socket.as_fd()).expect("Failed to get SO_COOKIE");
                maps.set_target_cookie(cookie);

                // Send a UDP packet.
                socket
                    .send_to(&[1, 2, 3], (packet_family.localhost_addr().ip(), 12345))
                    .expect("Failed to send UDP packet");
                (Box::new(socket), get_loopback_ifindex())
            }
            SocketTestKind::UdpMulticast => {
                let test_if = TestInterface::new();
                let socket =
                    UdpSocket::bind(socket_family.any_addr()).expect("Failed to create UDP socket");
                setsockopt(socket.as_fd(), libc::SOL_SOCKET, libc::SO_MARK, &MARK.to_ne_bytes())
                    .expect("Failed to set SO_MARK");
                test_if.bind_socket_to_device(socket.as_fd());
                let cookie = get_socket_cookie(socket.as_fd()).expect("Failed to get SO_COOKIE");
                maps.set_target_cookie(cookie);

                // Send a UDP packet.
                socket
                    .send_to(&[1, 2, 3], (packet_family.multicast_addr().ip(), 12345))
                    .expect("Failed to send UDP packet");
                let ifindex = test_if.ifindex;
                (Box::new((socket, test_if)), ifindex)
            }
            SocketTestKind::TcpConnected => {
                let listener = std::net::TcpListener::bind(socket_family.any_addr())
                    .expect("Failed to create TCP listener");
                let listener_addr = listener.local_addr().expect("Failed to get listener addr");
                let connect_addr = std::net::SocketAddr::new(
                    packet_family.localhost_addr().ip(),
                    listener_addr.port(),
                );
                let client =
                    std::net::TcpStream::connect(connect_addr).expect("Failed to connect TCP");
                let (mut accepted, _) = listener.accept().expect("Failed to accept TCP");
                setsockopt(accepted.as_fd(), SOL_SOCKET, SO_MARK, &MARK.to_ne_bytes())
                    .expect("Failed to set SO_MARK");
                let cookie = get_socket_cookie(accepted.as_fd()).expect("Failed to get SO_COOKIE");
                maps.set_target_cookie(cookie);

                accepted.write_all(&[1, 2, 3]).expect("Failed to send TCP packet");
                (Box::new((listener, client, accepted)), get_loopback_ifindex())
            }
            SocketTestKind::TcpListener => unreachable!(),
        };

        // The ring buffer FD should be signalled by the program.
        let signaled = pollfd(maps.ringbuf(), libc::POLLIN, Duration::MAX)
            .expect("Failed to poll ringbuffer FD");
        assert!(signaled == Some(libc::POLLIN));

        let test_result = maps.get_test_result();
        assert_eq!(test_result.ether_type, u16::to_be(packet_family.ether_type() as u16) as u32);
        assert_eq!(test_result.ifindex, expected_ifindex);
        assert_eq!(test_result.mark, MARK);
        assert_eq!(test_result.sk_type, kind.sk_type());
        assert_eq!(test_result.sk_protocol, kind.protocol());
        assert_eq!(test_result.sk_family, socket_family.family() as u32);
        assert_eq!(test_result.pkt_type, linux_uapi::PACKET_HOST);

        // SAFETY: `getuid()` is always safe to call.
        let uid = unsafe { libc::getuid() };
        assert_eq!(test_result.socket_uid, uid);
    }

    // TODO(https://fxbug.dev/371573022): Add `udp_multicast_dual_stack_ipv4` once
    // Netstack3 implements support for IPv4 multicast in dual-stack sockets.
    #[test_case(IpFamily::V4, IpFamily::V4, SocketTestKind::Udp; "udp_ipv4")]
    #[test_case(IpFamily::V4, IpFamily::V4, SocketTestKind::UdpMulticast; "udp_multicast_ipv4")]
    #[test_case(IpFamily::V6, IpFamily::V4, SocketTestKind::Udp; "udp_dual_stack_ipv4")]
    #[test_case(IpFamily::V6, IpFamily::V6, SocketTestKind::Udp; "udp_dual_stack_ipv6")]
    #[test_case(IpFamily::V6, IpFamily::V6, SocketTestKind::UdpMulticast; "udp_multicast_dual_stack_ipv6")]
    #[test_case(IpFamily::V4, IpFamily::V4, SocketTestKind::TcpListener; "tcp_listener_ipv4")]
    #[test_case(IpFamily::V6, IpFamily::V4, SocketTestKind::TcpListener; "tcp_listener_dual_stack_ipv4")]
    #[test_case(IpFamily::V6, IpFamily::V6, SocketTestKind::TcpListener; "tcp_listener_dual_stack_ipv6")]
    #[test_case(IpFamily::V4, IpFamily::V4, SocketTestKind::TcpConnected; "tcp_connected_ipv4")]
    #[test_case(IpFamily::V6, IpFamily::V4, SocketTestKind::TcpConnected; "tcp_connected_dual_stack_ipv4")]
    #[test_case(IpFamily::V6, IpFamily::V6, SocketTestKind::TcpConnected; "tcp_connected_dual_stack_ipv6")]
    #[serial]
    fn ebpf_ingress(socket_family: IpFamily, packet_family: IpFamily, kind: SocketTestKind) {
        root_required!();

        let mut maps = MapSet::new();
        let program = LoadedProgram::new(
            "skb_test_prog",
            linux_uapi::bpf_prog_type_BPF_PROG_TYPE_CGROUP_SKB,
            linux_uapi::bpf_attach_type_BPF_CGROUP_INET_INGRESS,
            &mut maps,
        );

        let _attached = program.attach();

        const SEND_MARK: u32 = 100;
        const RECV_MARK: u32 = 200;

        let (_sockets, expected_ifindex): (Box<dyn std::any::Any>, _) = match kind {
            SocketTestKind::Udp => {
                // Setup a listening UDP socket with RECV_MARK.
                let recv_socket =
                    UdpSocket::bind(socket_family.any_addr()).expect("Failed to create UDP socket");
                setsockopt(recv_socket.as_fd(), SOL_SOCKET, SO_MARK, &RECV_MARK.to_ne_bytes())
                    .expect("Failed to set SO_MARK");
                let recv_addr = recv_socket.local_addr().expect("Failed to get local socket addr");

                let cookie =
                    get_socket_cookie(recv_socket.as_fd()).expect("Failed to get SO_COOKIE");
                maps.set_target_cookie(cookie);

                // Send a UDP packet with SEND_MARK.
                let send_socket = UdpSocket::bind(packet_family.localhost_addr())
                    .expect("Failed to create UDP socket");
                setsockopt(send_socket.as_fd(), SOL_SOCKET, SO_MARK, &SEND_MARK.to_ne_bytes())
                    .expect("Failed to set SO_MARK");
                let send_to_addr = std::net::SocketAddr::new(
                    packet_family.localhost_addr().ip(),
                    recv_addr.port(),
                );
                send_socket.send_to(&[1, 2, 3], send_to_addr).expect("Failed to send UDP packet");
                (Box::new((recv_socket, send_socket)), get_loopback_ifindex())
            }
            SocketTestKind::UdpMulticast => {
                let test_if = TestInterface::new();
                let recv_socket =
                    UdpSocket::bind(socket_family.any_addr()).expect("Failed to create UDP socket");
                setsockopt(recv_socket.as_fd(), SOL_SOCKET, SO_MARK, &RECV_MARK.to_ne_bytes())
                    .expect("Failed to set SO_MARK");
                let recv_addr = recv_socket.local_addr().expect("Failed to get local socket addr");

                let mcast_ip = packet_family.multicast_addr().ip();
                match mcast_ip {
                    std::net::IpAddr::V4(mcast_v4) => {
                        recv_socket
                            .join_multicast_v4(&mcast_v4, &test_if.ipv4_addr)
                            .expect("Failed to join multicast v4");
                    }
                    std::net::IpAddr::V6(mcast_v6) => {
                        recv_socket
                            .join_multicast_v6(&mcast_v6, test_if.ifindex)
                            .expect("Failed to join multicast v6");
                    }
                }

                let cookie =
                    get_socket_cookie(recv_socket.as_fd()).expect("Failed to get SO_COOKIE");
                maps.set_target_cookie(cookie);

                // Send a UDP packet with SEND_MARK.
                let send_socket =
                    UdpSocket::bind(packet_family.any_addr()).expect("Failed to create UDP socket");
                setsockopt(send_socket.as_fd(), SOL_SOCKET, SO_MARK, &SEND_MARK.to_ne_bytes())
                    .expect("Failed to set SO_MARK");
                test_if.bind_socket_to_device(send_socket.as_fd());
                let send_to_addr = std::net::SocketAddr::new(mcast_ip, recv_addr.port());
                send_socket.send_to(&[1, 2, 3], send_to_addr).expect("Failed to send UDP packet");
                let ifindex = test_if.ifindex;
                (Box::new((recv_socket, send_socket, test_if)), ifindex)
            }
            SocketTestKind::TcpListener => {
                // Setup a listening TCP socket with RECV_MARK.
                let listener = std::net::TcpListener::bind(socket_family.any_addr())
                    .expect("Failed to create TCP listener");
                setsockopt(listener.as_fd(), SOL_SOCKET, SO_MARK, &RECV_MARK.to_ne_bytes())
                    .expect("Failed to set SO_MARK");
                let recv_addr = listener.local_addr().expect("Failed to get local socket addr");

                let cookie = get_socket_cookie(listener.as_fd()).expect("Failed to get SO_COOKIE");
                maps.set_target_cookie(cookie);

                // Connect to the listener from a client socket with SEND_MARK.
                let connect_addr = std::net::SocketAddr::new(
                    packet_family.localhost_addr().ip(),
                    recv_addr.port(),
                );
                let client = tcp_connect_with_mark(connect_addr, SEND_MARK);
                (Box::new((listener, client)), get_loopback_ifindex())
            }
            SocketTestKind::TcpConnected => {
                let listener = std::net::TcpListener::bind(socket_family.any_addr())
                    .expect("Failed to create TCP listener");
                let recv_addr = listener.local_addr().expect("Failed to get local socket addr");
                let connect_addr = std::net::SocketAddr::new(
                    packet_family.localhost_addr().ip(),
                    recv_addr.port(),
                );
                let mut client =
                    std::net::TcpStream::connect(connect_addr).expect("Failed to connect TCP");
                let (accepted, _) = listener.accept().expect("Failed to accept TCP");

                setsockopt(accepted.as_fd(), SOL_SOCKET, SO_MARK, &RECV_MARK.to_ne_bytes())
                    .expect("Failed to set SO_MARK");
                setsockopt(client.as_fd(), SOL_SOCKET, SO_MARK, &SEND_MARK.to_ne_bytes())
                    .expect("Failed to set SO_MARK");

                let cookie = get_socket_cookie(accepted.as_fd()).expect("Failed to get SO_COOKIE");
                maps.set_target_cookie(cookie);

                client.write_all(&[1, 2, 3]).expect("Failed to send TCP packet");
                (Box::new((listener, client, accepted)), get_loopback_ifindex())
            }
        };

        // The ring buffer FD should be signalled by the program.
        let signaled = pollfd(maps.ringbuf(), libc::POLLIN, Duration::MAX)
            .expect("Failed to poll ringbuffer FD");
        assert!(signaled == Some(libc::POLLIN));

        let test_result = maps.get_test_result();
        assert_eq!(test_result.ether_type, u16::to_be(packet_family.ether_type() as u16) as u32);
        assert_eq!(test_result.ifindex, expected_ifindex);
        // On loopback ingress, __sk_buff.mark should reflect the packet's SO_MARK (SEND_MARK)
        // rather than being overwritten by the destination socket's SO_MARK (RECV_MARK).
        assert_eq!(test_result.mark, SEND_MARK);
        assert_eq!(test_result.sk_type, kind.sk_type());
        assert_eq!(test_result.sk_protocol, kind.protocol());
        assert_eq!(test_result.sk_family, socket_family.family() as u32);
        let expected_pkt_type = match kind {
            SocketTestKind::UdpMulticast => linux_uapi::PACKET_LOOPBACK,
            SocketTestKind::Udp | SocketTestKind::TcpListener | SocketTestKind::TcpConnected => {
                linux_uapi::PACKET_HOST
            }
        };
        assert_eq!(test_result.pkt_type, expected_pkt_type);

        // SAFETY: `getuid()` is always safe to call.
        let uid = unsafe { libc::getuid() };
        assert_eq!(test_result.socket_uid, uid);
    }

    #[test]
    #[serial]
    fn ebpf_sock_create() {
        root_required!();

        let mut maps = MapSet::new();
        let program = LoadedProgram::new(
            "sock_create_prog",
            linux_uapi::bpf_prog_type_BPF_PROG_TYPE_CGROUP_SOCK,
            linux_uapi::bpf_attach_type_BPF_CGROUP_INET_SOCK_CREATE,
            &mut maps,
        );
        let _attached = program.attach();

        // Verify that the counter is incremented when a new socket is created.
        let last_count = maps.get_count();
        let initial_variable = maps.get_global_variables();

        let _socket = UdpSocket::bind("0.0.0.0:0").expect("Failed to create UDP socket");

        let new_count = maps.get_count();
        let end_variable = maps.get_global_variables();

        assert!(new_count - last_count >= 1);
        let test_result = maps.get_test_result();
        assert_eq!(test_result.sk_type, SOCK_DGRAM as u32);
        assert_eq!(test_result.sk_protocol, IPPROTO_UDP as u32);
        assert_eq!(test_result.sk_family, libc::AF_INET as u32);
        assert_eq!(test_result.sk_state, linux_uapi::BPF_TCP_CLOSE);
        assert!(end_variable.global_counter1 - initial_variable.global_counter1 >= 1);
        assert!(end_variable.global_counter2 - initial_variable.global_counter2 >= 2);
        assert!(initial_variable.global_counter2 >= 2 * initial_variable.global_counter1);
        assert!(end_variable.global_counter2 >= 2 * end_variable.global_counter1);
    }

    // This test assumes that `close()` will destroy the corresponding object
    // before returning. This assumption may be violated if another threads
    // forks the current process (as in that case the socket FD gets duped to
    // the new process). The test is marked `serial` to workaround this issue.
    #[test]
    #[serial]
    fn sock_release_prog() {
        root_required!();

        let mut maps = MapSet::new();
        let program = LoadedProgram::new(
            "sock_release_prog",
            linux_uapi::bpf_prog_type_BPF_PROG_TYPE_CGROUP_SOCK,
            linux_uapi::bpf_attach_type_BPF_CGROUP_INET_SOCK_RELEASE,
            &mut maps,
        );

        let socket = UdpSocket::bind("0.0.0.0:0").expect("Failed to create UDP socket");
        let cookie = get_socket_cookie(socket.as_fd()).expect("Failed to get SO_COOKIE");
        maps.set_target_cookie(cookie);

        let _attached = program.attach();

        // Verify that the counter is incremented when a new socket is released.
        let last_count = maps.get_count();
        std::mem::drop(socket);
        let new_count = maps.get_count();
        assert_eq!(new_count, last_count + 1);

        let test_result = maps.get_test_result();
        assert_eq!(test_result.sk_type, SOCK_DGRAM as u32);
        assert_eq!(test_result.sk_protocol, IPPROTO_UDP as u32);
        assert_eq!(test_result.sk_family, libc::AF_INET as u32);
        assert_eq!(test_result.sk_state, linux_uapi::BPF_TCP_CLOSE);

        // SAFETY: These libc functions are safe to call.
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        assert_eq!(test_result.uid_gid & 0xFFFFFFFF, uid as u64);
        assert_eq!(test_result.uid_gid >> 32, gid as u64);

        assert_eq!(test_result.pid_tgid & 0xFFFFFFFF, gettid() as u64);
        assert_eq!(test_result.pid_tgid >> 32, std::process::id() as u64);
    }

    #[test]
    #[serial]
    fn ebpf_setsockopt() {
        root_required!();

        let mut maps = MapSet::new();
        let program = LoadedProgram::new(
            "setsockopt_prog",
            linux_uapi::bpf_prog_type_BPF_PROG_TYPE_CGROUP_SOCKOPT,
            linux_uapi::bpf_attach_type_BPF_CGROUP_SETSOCKOPT,
            &mut maps,
        );
        let _attached = program.attach();

        let (socket, _peer) = UnixStream::pair().expect("Failed to create UNIX socket");

        let set_test_sock_opt =
            |optval| setsockopt(socket.as_fd(), SOL_SOCKET, TEST_SOCK_OPT, optval);

        // Set TEST_SOCK_OPT.
        let optval = vec![0; 10000];
        assert!(set_test_sock_opt(&optval).is_ok());

        // Since the `optval` is larger than one page the program will get
        // only the first page.
        let test_result = maps.get_test_result();
        assert_eq!(test_result.optlen, 10000);
        assert_eq!(test_result.optval_size, getpagesize() as u64);
        assert_eq!(test_result.sk_type, SOCK_STREAM as u32);
        assert_eq!(test_result.sk_protocol, 0);
        assert_eq!(test_result.sk_family, libc::AF_UNIX as u32);
        assert_eq!(test_result.sk_state, linux_uapi::BPF_TCP_ESTABLISHED);

        // Verify setsockopt on a listening TCP socket.
        let listener =
            std::net::TcpListener::bind("127.0.0.1:0").expect("Failed to bind TCP listener");
        assert!(setsockopt(listener.as_fd(), SOL_SOCKET, TEST_SOCK_OPT, &optval).is_ok());
        let test_result = maps.get_test_result();
        assert_eq!(test_result.sk_type, SOCK_STREAM as u32);
        assert_eq!(test_result.sk_protocol, IPPROTO_TCP as u32);
        assert_eq!(test_result.sk_family, libc::AF_INET as u32);
        assert_eq!(test_result.sk_state, linux_uapi::BPF_TCP_LISTEN);

        // Verify setsockopt on a connected TCP socket.
        let stream = std::net::TcpStream::connect(listener.local_addr().unwrap())
            .expect("Failed to connect TCP stream");
        assert!(setsockopt(stream.as_fd(), SOL_SOCKET, TEST_SOCK_OPT, &optval).is_ok());
        let test_result = maps.get_test_result();
        assert_eq!(test_result.sk_type, SOCK_STREAM as u32);
        assert_eq!(test_result.sk_protocol, IPPROTO_TCP as u32);
        assert_eq!(test_result.sk_family, libc::AF_INET as u32);
        assert!(test_result.sk_state == linux_uapi::BPF_TCP_ESTABLISHED);

        // Verify setsockopt on an accepted TCP socket.
        let (accepted_stream, _peer_addr) = listener.accept().expect("Failed to accept TCP stream");
        assert!(setsockopt(accepted_stream.as_fd(), SOL_SOCKET, TEST_SOCK_OPT, &optval).is_ok());
        let test_result = maps.get_test_result();
        assert_eq!(test_result.sk_type, SOCK_STREAM as u32);
        assert_eq!(test_result.sk_protocol, IPPROTO_TCP as u32);
        assert_eq!(test_result.sk_family, libc::AF_INET as u32);
        assert_eq!(test_result.sk_state, linux_uapi::BPF_TCP_ESTABLISHED);

        // Try again with the `optval[0]=1`. The program will set `optlen`
        // above buffer size, which should result in `EFAULT`.
        let optval = vec![1; 10];
        let err = set_test_sock_opt(&optval).expect_err("setsockopt expected to fail");
        assert_eq!(err.raw_os_error(), Some(libc::EFAULT));

        // The program rejects calls with `optval[0]=2`. `EPERM` is expected.
        let optval = vec![2; 10];
        let err = set_test_sock_opt(&optval).expect_err("setsockopt expected to fail");
        assert_eq!(err.raw_os_error(), Some(libc::EPERM));

        let set_sndbuf = |optval| setsockopt(socket.as_fd(), SOL_SOCKET, SO_SNDBUF, optval);

        let get_rcvbuf = || {
            let v =
                getsockopt(socket.as_fd(), SOL_SOCKET, SO_SNDBUF, 4).expect("getsockopt failed");
            libc::socklen_t::read_from_bytes(&v).expect("getsockopt returned invalid result")
        };

        // Try setting an option that's not handled by the program.
        let buffer_size: libc::socklen_t = 4096;
        assert!(set_sndbuf(buffer_size.as_bytes()).is_ok());
        assert_eq!(get_rcvbuf(), buffer_size * 2);

        // Try the same option with a larger buffer.
        let mut large_optval = vec![0; 10000];
        large_optval[0..4].copy_from_slice(buffer_size.as_bytes());
        assert!(set_sndbuf(&large_optval).is_ok());
        assert_eq!(get_rcvbuf(), buffer_size * 2);

        // The test program overrides rcvbuf=55555 with rcvbuf=66666.
        let buffer_size: libc::socklen_t = 55555;
        assert!(set_sndbuf(buffer_size.as_bytes()).is_ok());
        assert_eq!(get_rcvbuf(), 66666 * 2);
    }

    #[test]
    #[serial]
    fn ebpf_getsockopt() {
        root_required!();

        let mut maps = MapSet::new();
        let program = LoadedProgram::new(
            "getsockopt_prog",
            linux_uapi::bpf_prog_type_BPF_PROG_TYPE_CGROUP_SOCKOPT,
            linux_uapi::bpf_attach_type_BPF_CGROUP_GETSOCKOPT,
            &mut maps,
        );
        let _attached = program.attach();

        let (socket, _peer) = UnixStream::pair().expect("Failed to create UNIX socket");

        let get_test_sock_opt =
            |optlen| getsockopt(socket.as_fd(), SOL_SOCKET, TEST_SOCK_OPT, optlen);

        // If the syscall fails and eBPF doesn't change `retval` then the
        // original error is returned.
        let err = get_test_sock_opt(2).expect_err("getsockopt expected to fail");
        assert_eq!(err.raw_os_error(), Some(libc::ENOPROTOOPT));

        // Verify that `bpf_sockopt.retval` is set correctly and
        // `bpf_get_retval()` returns the same value.
        let test_result = maps.get_test_result();
        assert_eq!(test_result.retval, -libc::ENOPROTOOPT);
        assert_eq!(test_result.get_retval, -libc::ENOPROTOOPT);
        assert_eq!(test_result.sk_type, SOCK_STREAM as u32);
        assert_eq!(test_result.sk_protocol, 0);
        assert_eq!(test_result.sk_family, libc::AF_UNIX as u32);
        assert_eq!(test_result.sk_state, linux_uapi::BPF_TCP_ESTABLISHED);

        // The original error is still returned if the program returns 0.
        let err = get_test_sock_opt(3).expect_err("getsockopt expected to fail");
        assert_eq!(err.raw_os_error(), Some(libc::ENOPROTOOPT));

        // eBPF program can override the result.
        let result = get_test_sock_opt(4).expect("getsockopt failed");
        assert_eq!(result, vec![42, 0, 0, 0]);

        // `optlen` cannot be set to -1.
        let err = get_test_sock_opt(5).expect_err("getsockopt expected to fail");
        assert_eq!(err.raw_os_error(), Some(libc::ENOPROTOOPT));

        let get_rcvbuf = |optlen| getsockopt(socket.as_fd(), SOL_SOCKET, SO_SNDBUF, optlen);

        // Verify that eBPF program can override the returned value.
        let result = get_rcvbuf(55).expect("getsockopt failed");
        assert_eq!(result.len(), 8);
        assert_eq!(u64::from_ne_bytes(result.try_into().unwrap()), 0x1234567890abcdef);

        // EPERM is returned if the program rejects the call by returning 0.
        let err = get_rcvbuf(56).expect_err("getsockopt expected to fail");
        assert_eq!(err.raw_os_error(), Some(libc::EPERM));

        // EFAULT is returned to the user if the program set `optlen` to -1.
        let err = get_rcvbuf(57).expect_err("getsockopt expected to fail");
        assert_eq!(err.raw_os_error(), Some(libc::EFAULT));

        // If the program changes retval then it's returned to the userspace.
        let err = get_rcvbuf(58).expect_err("getsockopt expected to fail");
        assert_eq!(err.raw_os_error(), Some(5));

        // Retval set by `bpf_set_retval` should be returned to the caller.
        let err = get_rcvbuf(59).expect_err("getsockopt expected to fail");
        assert_eq!(err.raw_os_error(), Some(5));

        // Set SO_SNDBUF for the two tests below.
        let buf_size: u32 = 65536;
        setsockopt(socket.as_fd(), SOL_SOCKET, SO_SNDBUF, &buf_size.to_ne_bytes())
            .expect("setsockopt(SO_SNDBUF)");

        // Original value returned if program just returns 1.
        let result = get_rcvbuf(60).expect("getsockopt failed");
        assert_eq!(result, (buf_size * 2).to_ne_bytes());

        // Original value returned if program sets `optlen = 0`.
        let result = get_rcvbuf(61).expect("getsockopt failed");
        assert_eq!(result, (buf_size * 2).to_ne_bytes());
    }

    #[test]
    #[serial]
    fn ebpf_udp_recv() {
        root_required!();

        let mut maps = MapSet::new();
        let program = LoadedProgram::new(
            "udprecv6_prog",
            linux_uapi::bpf_prog_type_BPF_PROG_TYPE_CGROUP_SOCK_ADDR,
            linux_uapi::bpf_attach_type_BPF_CGROUP_UDP6_RECVMSG,
            &mut maps,
        );

        let recv_socket = UdpSocket::bind("[::]:0").expect("Failed to create UPD socket");
        let cookie = get_socket_cookie(recv_socket.as_fd()).expect("Failed to get SO_COOKIE");
        maps.set_target_cookie(cookie);

        let mut attached_prog = Some(program.attach());

        let send_socket = UdpSocket::bind("127.0.0.1:0").expect("Failed to create UPD socket");

        // Send an IPv4 packet and receive it via `recv()` (`recvfrom` with a null
        // source address). On Linux, `BPF_CGROUP_UDP6_RECVMSG` is not invoked when
        // the source address pointer is null.
        let dst_port = recv_socket.local_addr().expect("Failed to get local ip").port();
        send_socket
            .send_to(&[1, 2, 3], ("127.0.0.1", dst_port))
            .expect("Failed to send UDP packet");

        assert_eq!(maps.get_count(), 0);

        let mut buf = [0; 10];
        let n = recv_socket.recv(&mut buf).expect("Failed to receive a UDP packet");
        assert_eq!(&buf[..n], &[1, 2, 3]);
        assert_eq!(maps.get_count(), 0);

        // Send a second IPv4 packet and receive it with `recv_from` (non-null
        // source address), which invokes `BPF_CGROUP_UDP6_RECVMSG` with
        // `::ffff:127.0.0.1`.
        send_socket
            .send_to(&[4, 5, 6], ("127.0.0.1", dst_port))
            .expect("Failed to send second UDP packet");

        let (n, src_addr) =
            recv_socket.recv_from(&mut buf).expect("Failed to receive second UDP packet");
        assert_eq!(&buf[..n], &[4, 5, 6]);

        assert_eq!(maps.get_count(), 1);
        let test_result = maps.get_test_result();
        let src_port = send_socket.local_addr().expect("Failed to get local ip").port();
        assert_eq!(src_addr.port(), src_port);
        assert_eq!(test_result.sockaddr_port, src_port.to_be() as u32);
        assert_eq!(test_result.sockaddr_family, linux_uapi::AF_INET6);
        assert_eq!(test_result.sockaddr_ip, [0, 0, 0xffff0000, 0x0100007F]);
        assert_eq!(test_result.sk_type, SOCK_DGRAM as u32);
        assert_eq!(test_result.sk_protocol, IPPROTO_UDP as u32);
        assert_eq!(test_result.sk_family, linux_uapi::AF_INET6);
        assert_eq!(test_result.sk_state, linux_uapi::BPF_TCP_CLOSE);

        // Unlike `recvfrom`, `recvmsg()` on Linux invokes `BPF_CGROUP_UDP6_RECVMSG`
        // even when `msg_name` is null.
        let recvmsg_raw = |fd: libc::c_int,
                           with_name: bool,
                           name_len: libc::socklen_t,
                           flags: libc::c_int|
         -> Result<Vec<u8>, std::io::Error> {
            let mut msg_buf = [0u8; 64];
            let mut iov =
                libc::iovec { iov_base: msg_buf.as_mut_ptr().cast(), iov_len: msg_buf.len() };
            // SAFETY: `sockaddr_storage` and `msghdr` are plain C structs safe to zero-initialize.
            let mut addr: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
            let mut hdr: libc::msghdr = unsafe { std::mem::zeroed() };
            hdr.msg_iov = &mut iov;
            hdr.msg_iovlen = 1;
            if with_name {
                hdr.msg_name = (&mut addr as *mut libc::sockaddr_storage).cast();
            }
            hdr.msg_namelen = name_len;
            // SAFETY: `fd` is a valid open socket FD and `hdr` references live buffers for the
            // duration of the syscall.
            let n = unsafe { libc::recvmsg(fd, &mut hdr, flags) };
            if n < 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(msg_buf[..n as usize].to_vec())
            }
        };
        let recvfrom_raw =
            |fd: libc::c_int, mut addr_len: libc::socklen_t| -> Result<usize, std::io::Error> {
                let mut msg_buf = [0u8; 64];
                // SAFETY: `sockaddr_storage` is a plain C struct safe to zero-initialize.
                let mut addr: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
                // SAFETY: `fd` is a valid open socket FD and `msg_buf`, `addr`, and `addr_len`
                // are valid writable buffers for the duration of the syscall.
                let n = unsafe {
                    libc::recvfrom(
                        fd,
                        msg_buf.as_mut_ptr().cast(),
                        msg_buf.len(),
                        0,
                        (&mut addr as *mut libc::sockaddr_storage).cast(),
                        &mut addr_len,
                    )
                };
                if n < 0 { Err(std::io::Error::last_os_error()) } else { Ok(n as usize) }
            };
        let addr_storage_len = std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;

        send_socket
            .send_to(&[7, 8], ("127.0.0.1", dst_port))
            .expect("Failed to send third UDP packet");
        assert_eq!(recvmsg_raw(recv_socket.as_raw_fd(), false, 0, 0).unwrap(), vec![7, 8]);
        assert_eq!(maps.get_count(), 2);

        send_socket
            .send_to(&[9, 10], ("127.0.0.1", dst_port))
            .expect("Failed to send fourth UDP packet");
        assert_eq!(
            recvmsg_raw(recv_socket.as_raw_fd(), true, addr_storage_len, 0).unwrap(),
            vec![9, 10]
        );
        assert_eq!(maps.get_count(), 3);

        // `recvmsg` with non-null `msg_name` and negative `msg_namelen` (`> i32::MAX`)
        // returns `EINVAL` before dequeuing the packet or invoking the hook.
        send_socket
            .send_to(&[11, 12], ("127.0.0.1", dst_port))
            .expect("Failed to send fifth UDP packet");
        let err = recvmsg_raw(recv_socket.as_raw_fd(), true, u32::MAX, 0).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
        assert_eq!(maps.get_count(), 3);

        // When `msg_name` is null, `msg_namelen` is ignored, so the queued packet is
        // still delivered and invokes the hook.
        assert_eq!(recvmsg_raw(recv_socket.as_raw_fd(), false, u32::MAX, 0).unwrap(), vec![11, 12]);
        assert_eq!(maps.get_count(), 4);

        // Empty queue with non-null `msg_name` and negative `msg_namelen` also fails
        // with `EINVAL` rather than `EAGAIN`.
        let err =
            recvmsg_raw(recv_socket.as_raw_fd(), true, u32::MAX, libc::MSG_DONTWAIT).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
        assert_eq!(maps.get_count(), 4);

        // Unlike `recvmsg`, `recvfrom` with non-null `src_addr` and negative `*addrlen`
        // dequeues the packet and runs the hook before failing with `EINVAL`.
        send_socket
            .send_to(&[13, 14], ("127.0.0.1", dst_port))
            .expect("Failed to send sixth UDP packet");
        let err = recvfrom_raw(recv_socket.as_raw_fd(), u32::MAX).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
        assert_eq!(maps.get_count(), 5);
        recv_socket.set_nonblocking(true).expect("Failed to set nonblocking");
        assert_eq!(recv_socket.recv(&mut buf).unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
        recv_socket.set_nonblocking(false).expect("Failed to restore blocking");

        // A zero-length UDP datagram still carries a peer address and invokes the hook.
        send_socket
            .send_to(&[], ("127.0.0.1", dst_port))
            .expect("Failed to send zero-length UDP packet");
        assert_eq!(
            recvmsg_raw(recv_socket.as_raw_fd(), true, addr_storage_len, 0).unwrap(),
            Vec::<u8>::new()
        );
        assert_eq!(maps.get_count(), 6);

        // Non-UDP IPv6 datagram sockets (ICMPv6 ping) must not invoke the UDP hook.
        {
            const PING_GROUP_RANGE_PATH: &str = "/proc/sys/net/ipv4/ping_group_range";
            struct PingGroupRangeGuard(String);
            impl Drop for PingGroupRangeGuard {
                fn drop(&mut self) {
                    if let Ok(mut f) = OpenOptions::new().write(true).open(PING_GROUP_RANGE_PATH) {
                        let _ = f.write_all(self.0.as_bytes());
                    }
                }
            }
            let orig_range = std::fs::read_to_string(PING_GROUP_RANGE_PATH)
                .expect("Failed to read ping_group_range");
            let _guard = PingGroupRangeGuard(orig_range);
            OpenOptions::new()
                .write(true)
                .open(PING_GROUP_RANGE_PATH)
                .expect("Failed to open ping_group_range")
                .write_all(b"0 2147483647")
                .expect("Failed to write ping_group_range");

            // SAFETY: Creating an ICMPv6 datagram socket.
            let ping_raw =
                unsafe { libc::socket(libc::AF_INET6, libc::SOCK_DGRAM, libc::IPPROTO_ICMPV6) };
            assert!(ping_raw >= 0, "socket(ICMPV6) failed: {:?}", std::io::Error::last_os_error());
            // SAFETY: `ping_raw` is a newly created valid FD.
            let ping_fd = unsafe { OwnedFd::from_raw_fd(ping_raw) };
            let ping_cookie =
                get_socket_cookie(ping_fd.as_fd()).expect("Failed to get ping cookie");
            maps.set_target_cookie(ping_cookie);

            // SAFETY: `sockaddr_in6` is a plain C struct safe to zero-initialize.
            let mut dst: libc::sockaddr_in6 = unsafe { std::mem::zeroed() };
            dst.sin6_family = libc::AF_INET6 as libc::sa_family_t;
            dst.sin6_addr = libc::in6_addr { s6_addr: std::net::Ipv6Addr::LOCALHOST.octets() };
            let echo_req: [u8; 8] = [128, 0, 0, 0, 0, 0, 0, 1];
            // SAFETY: `ping_fd` is valid and `echo_req`/`dst` are readable for the syscall.
            let sent = unsafe {
                libc::sendto(
                    ping_fd.as_raw_fd(),
                    echo_req.as_ptr().cast(),
                    echo_req.len(),
                    0,
                    (&dst as *const libc::sockaddr_in6).cast(),
                    std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t,
                )
            };
            assert_eq!(sent as usize, echo_req.len(), "sendto(ICMPV6) failed");
            let recvd = recvfrom_raw(ping_fd.as_raw_fd(), addr_storage_len)
                .expect("recvfrom(ICMPV6) failed");
            assert!(recvd >= echo_req.len());
            assert_eq!(maps.get_count(), 6);
        }

        // `SHUT_RD` and `SHUT_RDWR` EOF must return 0 without failing or invoking the hook,
        // both with and without an attached eBPF program.
        for with_hook in [true, false] {
            if !with_hook {
                assert!(attached_prog.take().is_some());
            }
            for how in [libc::SHUT_RD, libc::SHUT_RDWR] {
                let s = UdpSocket::bind("[::]:0").expect("Failed to bind EOF UDP socket");
                // Connect first so `shutdown` succeeds on UDP rather than returning `ENOTCONN`.
                s.connect("[::1]:12345").expect("Failed to connect EOF UDP socket");
                let s_cookie = get_socket_cookie(s.as_fd()).expect("Failed to get SO_COOKIE");
                maps.set_target_cookie(s_cookie);
                // SAFETY: `s` is a valid open socket FD.
                let ret = unsafe { libc::shutdown(s.as_raw_fd(), how) };
                assert_eq!(ret, 0, "shutdown(how={how}) failed");
                assert_eq!(
                    recvmsg_raw(s.as_raw_fd(), true, addr_storage_len, 0)
                        .expect("recvmsg on shutdown socket failed"),
                    Vec::<u8>::new()
                );
                assert_eq!(
                    recvfrom_raw(s.as_raw_fd(), addr_storage_len)
                        .expect("recvfrom on shutdown socket failed"),
                    0
                );
                assert_eq!(maps.get_count(), 6);
            }
        }
    }

    // The following tests both attach eBPF programs to
    // `BPF_CGROUP_UDP4_SENDMSG`, so they have to be marked as `serial` to
    // avoid conflicts.
    #[test]
    #[serial]
    fn ebpf_udp_send() {
        root_required!();

        let mut maps = MapSet::new();
        let program = LoadedProgram::new(
            "udpsend4_prog",
            linux_uapi::bpf_prog_type_BPF_PROG_TYPE_CGROUP_SOCK_ADDR,
            linux_uapi::bpf_attach_type_BPF_CGROUP_UDP4_SENDMSG,
            &mut maps,
        );

        let _attached = program.attach();

        let send_socket = UdpSocket::bind("127.0.0.1:0").expect("Failed to create UDP socket");

        let dst_port = 65535;

        // sendto() should still succeed.
        send_socket
            .send_to(&[1, 2, 3], ("127.0.0.1", dst_port))
            .expect("Failed to send UDP packet");

        // sendto() should be blocked once we set target socket cookie.
        let cookie = get_socket_cookie(send_socket.as_fd()).expect("Failed to get SO_COOKIE");
        maps.set_target_cookie(cookie);

        let err = send_socket
            .send_to(&[1, 2, 3], ("127.0.0.1", 65535))
            .expect_err("sendto expected to fail");
        assert_eq!(err.raw_os_error(), Some(libc::EPERM));

        assert_eq!(maps.get_count(), 1);
        let test_result = maps.get_test_result();
        assert_eq!(test_result.sockaddr_port, dst_port.to_be() as u32);
        assert_eq!(test_result.sockaddr_family, linux_uapi::AF_INET);
        assert_eq!(test_result.sockaddr_ip[0], 0x0100007F);
        assert_eq!(test_result.sk_type, SOCK_DGRAM as u32);
        assert_eq!(test_result.sk_protocol, IPPROTO_UDP as u32);
        assert_eq!(test_result.sk_family, libc::AF_INET as u32);
        assert_eq!(test_result.sk_state, linux_uapi::BPF_TCP_CLOSE);
    }

    #[test]
    #[serial]
    fn ebpf_udp_send_connected() {
        root_required!();

        let mut maps = MapSet::new();
        let program = LoadedProgram::new(
            "udpsend4_prog",
            linux_uapi::bpf_prog_type_BPF_PROG_TYPE_CGROUP_SOCK_ADDR,
            linux_uapi::bpf_attach_type_BPF_CGROUP_UDP4_SENDMSG,
            &mut maps,
        );

        let _attached = program.attach();

        let recv_socket = UdpSocket::bind("127.0.0.1:0").expect("Failed to create UDP socket");
        let dst_port = recv_socket.local_addr().expect("Failed to get local ip").port();

        let send_socket = UdpSocket::bind("127.0.0.1:0").expect("Failed to create UDP socket");
        send_socket.connect(("127.0.0.1", dst_port)).expect("Failed to connect");

        let cookie = get_socket_cookie(send_socket.as_fd()).expect("Failed to get SO_COOKIE");
        maps.set_target_cookie(cookie);

        // `send()` should still succeed - the program is invoked only for
        // `sendmsg()` and `sendto()`.
        send_socket.send(&[1, 2, 3]).expect("Failed to send UDP packet");
    }

    fn load_sk_storage_int_btf() -> OwnedFd {
        const TYPE_LEN: u32 = (4 * std::mem::size_of::<u32>()) as u32;
        const STRINGS: &[u8] = b"\0int\0";
        let header = linux_uapi::btf_header {
            magic: linux_uapi::BTF_MAGIC as u16,
            version: linux_uapi::BTF_VERSION as u8,
            flags: 0,
            hdr_len: std::mem::size_of::<linux_uapi::btf_header>() as u32,
            type_off: 0,
            type_len: TYPE_LEN,
            str_off: TYPE_LEN,
            str_len: STRINGS.len() as u32,
        };
        let int_type: [u32; 4] = [
            1,
            linux_uapi::BTF_KIND_INT << 24,
            std::mem::size_of::<i32>() as u32,
            (linux_uapi::BTF_INT_SIGNED << 24) | 32,
        ];
        let mut payload =
            Vec::with_capacity(std::mem::size_of_val(&header) + TYPE_LEN as usize + STRINGS.len());
        payload.extend_from_slice(header.as_bytes());
        payload.extend_from_slice(int_type.as_bytes());
        payload.extend_from_slice(STRINGS);
        bpf_btf_load(&payload).expect("Failed to load int BTF")
    }

    fn sk_storage_map_def(name: &str, flags: ebpf::MapFlags) -> MapDefinition {
        MapDefinition {
            name: Some(name.into()),
            schema: ebpf::MapSchema {
                map_type: bpf_map_type_BPF_MAP_TYPE_SK_STORAGE,
                key_size: std::mem::size_of::<i32>() as u32,
                value_size: std::mem::size_of::<u32>() as u32,
                max_entries: 0,
                flags,
            },
        }
    }

    #[test]
    #[serial]
    fn ebpf_sk_storage() {
        root_required!();

        let mut maps = MapSet::new();
        let btf_fd = load_sk_storage_int_btf();
        let sk_map_def = sk_storage_map_def(SK_STORAGE_MAP_NAME, ebpf::MapFlags::NoPrealloc);
        let sk_map_fd = bpf_map_create_with_btf(&sk_map_def, Some((btf_fd.as_fd(), 1, 1)))
            .expect("Failed to create sk_storage map");
        maps.insert(sk_map_def, sk_map_fd);
        let sock_create_program = LoadedProgram::new(
            "sock_create_sk_storage_prog",
            linux_uapi::bpf_prog_type_BPF_PROG_TYPE_CGROUP_SOCK,
            linux_uapi::bpf_attach_type_BPF_CGROUP_INET_SOCK_CREATE,
            &mut maps,
        );
        let _attached = sock_create_program.attach();

        let setsockopt_program = LoadedProgram::new(
            "setsockopt_sk_storage_prog",
            linux_uapi::bpf_prog_type_BPF_PROG_TYPE_CGROUP_SOCKOPT,
            linux_uapi::bpf_attach_type_BPF_CGROUP_SETSOCKOPT,
            &mut maps,
        );
        let _attached = setsockopt_program.attach();

        let connect_program = LoadedProgram::new(
            "connect_sk_storage_prog",
            linux_uapi::bpf_prog_type_BPF_PROG_TYPE_CGROUP_SOCK_ADDR,
            linux_uapi::bpf_attach_type_BPF_CGROUP_INET4_CONNECT,
            &mut maps,
        );
        let _attached = connect_program.attach();

        let socket = UdpSocket::bind("127.0.0.1:0").expect("Failed to create UDP socket");

        // Trigger setsockopt.
        assert!(setsockopt(socket.as_fd(), SOL_SOCKET, TEST_SOCK_OPT, &[0; 4]).is_ok());

        // Trigger connect.
        socket.connect("127.0.0.1:12345").expect("udp connect failed");

        let sk_storage_map_fd =
            maps.find(SK_STORAGE_MAP_NAME, bpf_map_type_BPF_MAP_TYPE_SK_STORAGE);
        let value: i32 = bpf_map_lookup_elem(sk_storage_map_fd, socket.as_raw_fd())
            .expect("Failed to test_result");

        // The final value should be 1 + 2 + 4 = 7.
        const EXPECTED_VALUE: i32 = 7;
        assert_eq!(value, EXPECTED_VALUE);
    }

    #[test]
    #[serial]
    fn ebpf_ringbuf_reserve_overflow() {
        root_required!();

        let mut maps = MapSet::new();
        let program = LoadedProgram::new(
            "test_ringbuf_reserve_overflow_sock",
            linux_uapi::bpf_prog_type_BPF_PROG_TYPE_CGROUP_SOCK,
            linux_uapi::bpf_attach_type_BPF_CGROUP_INET_SOCK_CREATE,
            &mut maps,
        );

        let _attached = program.attach();

        let _socket = UdpSocket::bind("0.0.0.0:0").expect("Failed to create UDP socket");

        let test_result = maps.get_test_result();

        // The program is expected to set retval to 1, indicating that
        // ringbuf_reserve failed as expected.
        assert_eq!(test_result.retval, 1);
    }

    #[test]
    #[serial]
    fn ebpf_sk_storage_clone() {
        root_required!();

        let btf_fd = load_sk_storage_int_btf();
        let clone_map_fd = bpf_map_create_with_btf(
            &sk_storage_map_def(
                "sk_storage_clone_map",
                ebpf::MapFlags::Clone | ebpf::MapFlags::NoPrealloc,
            ),
            Some((btf_fd.as_fd(), 1, 1)),
        )
        .expect("Failed to create clone map");

        let no_clone_map_fd = bpf_map_create_with_btf(
            &sk_storage_map_def("sk_storage_no_clone_map", ebpf::MapFlags::NoPrealloc),
            Some((btf_fd.as_fd(), 1, 1)),
        )
        .expect("Failed to create no-clone map");

        let listener =
            std::net::TcpListener::bind("127.0.0.1:0").expect("Failed to bind TCP listener");
        let listener_addr = listener.local_addr().expect("Failed to get local addr");

        bpf_map_update_elem(clone_map_fd.as_fd(), listener.as_raw_fd(), 42u32)
            .expect("Failed to update clone map");
        bpf_map_update_elem(no_clone_map_fd.as_fd(), listener.as_raw_fd(), 100u32)
            .expect("Failed to update no-clone map");

        let _client = std::net::TcpStream::connect(listener_addr).expect("Failed to connect");
        let (accepted_socket, _) = listener.accept().expect("Failed to accept");

        // The clone map should have the value cloned from the listener.
        let val: u32 = bpf_map_lookup_elem(clone_map_fd.as_fd(), accepted_socket.as_raw_fd())
            .expect("Failed to lookup clone map elem");
        assert_eq!(val, 42);

        // The no-clone map should not have an entry for the accepted socket.
        assert!(
            bpf_map_lookup_elem::<_, u32>(no_clone_map_fd.as_fd(), accepted_socket.as_raw_fd())
                .is_err()
        );

        // Mutating the accepted socket's storage should not affect the listener.
        bpf_map_update_elem(clone_map_fd.as_fd(), accepted_socket.as_raw_fd(), 43u32)
            .expect("Failed to update clone map on accepted socket");
        let listener_val: u32 = bpf_map_lookup_elem(clone_map_fd.as_fd(), listener.as_raw_fd())
            .expect("Failed to lookup clone map on listener");
        assert_eq!(listener_val, 42);
        let accepted_val: u32 =
            bpf_map_lookup_elem(clone_map_fd.as_fd(), accepted_socket.as_raw_fd())
                .expect("Failed to lookup clone map on accepted");
        assert_eq!(accepted_val, 43);
    }

    #[test]
    #[serial]
    fn ebpf_read_only_prog_map() {
        root_required!();

        let mut maps = MapSet::new();

        // Program calling bpf_map_update_elem on read-only map must fail
        // verification.
        let err = LoadedProgram::try_new(
            "test_read_only_prog_map_update",
            linux_uapi::bpf_prog_type_BPF_PROG_TYPE_SOCKET_FILTER,
            0,
            &mut maps,
        )
        .expect_err("update on read-only map must fail verification");
        assert_eq!(err.raw_os_error(), Some(libc::EACCES));

        // Program storing into lookup pointer of read-only map must fail
        // verification.
        let err = LoadedProgram::try_new(
            "test_read_only_prog_map_store",
            linux_uapi::bpf_prog_type_BPF_PROG_TYPE_SOCKET_FILTER,
            0,
            &mut maps,
        )
        .expect_err("store into read-only map must fail verification");
        assert_eq!(err.raw_os_error(), Some(libc::EACCES));

        // Program reading from lookup pointer of read-only map must pass
        // verification.
        let _read_prog = LoadedProgram::try_new(
            "test_read_only_prog_map_read",
            linux_uapi::bpf_prog_type_BPF_PROG_TYPE_SOCKET_FILTER,
            0,
            &mut maps,
        )
        .expect("reading from read-only map must pass verification");

        // Program passing read-only map pointer to a helper that writes memory
        // must fail verification.
        let err = LoadedProgram::try_new(
            "test_read_only_prog_map_helper_write",
            linux_uapi::bpf_prog_type_BPF_PROG_TYPE_SOCKET_FILTER,
            0,
            &mut maps,
        )
        .expect_err("helper write into read-only map must fail verification");
        assert_eq!(err.raw_os_error(), Some(libc::EACCES));

        // Program modifying read-only global variable (.rodata) must fail
        // verification.
        let err = LoadedProgram::try_new(
            "test_read_only_prog_global_write",
            linux_uapi::bpf_prog_type_BPF_PROG_TYPE_SOCKET_FILTER,
            0,
            &mut maps,
        )
        .expect_err("write into read-only global must fail verification");
        assert_eq!(err.raw_os_error(), Some(libc::EACCES));

        // Program reading from read-only global variable (.rodata) must pass
        // verification.
        let _global_read_prog = LoadedProgram::try_new(
            "test_read_only_prog_global_read",
            linux_uapi::bpf_prog_type_BPF_PROG_TYPE_SOCKET_FILTER,
            0,
            &mut maps,
        )
        .expect("reading from read-only global must pass verification");

        // Userspace write (update) should succeed on ProgReadOnly map.
        let ro_map_fd = maps.find(RO_ARRAY_MAP_NAME, linux_uapi::bpf_map_type_BPF_MAP_TYPE_ARRAY);
        let key = 0u32;
        let value = [0x55u8; 64];
        bpf_map_update_elem(ro_map_fd, key, value).expect("Userspace update should succeed");

        // Userspace read (lookup) should succeed and match the written value.
        let read_value: [u8; 64] =
            bpf_map_lookup_elem(ro_map_fd, key).expect("Userspace lookup should succeed");
        assert_eq!(value, read_value);

        // Program using a read-only hash map should also succeed.
        let _hash_prog = LoadedProgram::try_new(
            "test_read_only_prog_hash_map_read",
            linux_uapi::bpf_prog_type_BPF_PROG_TYPE_SOCKET_FILTER,
            0,
            &mut maps,
        )
        .expect("program using read-only hash map must load successfully");
        let _ro_hash_fd = maps.find(RO_HASH_MAP_NAME, linux_uapi::bpf_map_type_BPF_MAP_TYPE_HASH);
    }

    #[test]
    #[serial]
    fn ebpf_read_only_prog_mmap() {
        root_required!();

        let mut maps = MapSet::new();
        let _mmap_prog = LoadedProgram::try_new(
            "test_read_only_prog_mmap",
            linux_uapi::bpf_prog_type_BPF_PROG_TYPE_SOCKET_FILTER,
            0,
            &mut maps,
        )
        .expect("program using mmapable read-only map must load successfully");

        let map_fd = maps.find(RO_MMAP_MAP_NAME, linux_uapi::bpf_map_type_BPF_MAP_TYPE_ARRAY);
        let page_size = getpagesize();

        // SAFETY: Calling mmap() with valid arguments.
        let call_mmap = |prot| unsafe {
            libc::mmap(null_mut(), page_size, prot, libc::MAP_SHARED, map_fd.as_raw_fd(), 0)
        };

        // 1. Writable mmap should fail with EACCES.
        let res = call_mmap(libc::PROT_READ | libc::PROT_WRITE);
        assert_eq!(res, libc::MAP_FAILED);
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EACCES));

        // 2. Read-only mmap should succeed.
        let addr = call_mmap(libc::PROT_READ);
        assert_ne!(addr, libc::MAP_FAILED);

        // 3. mprotect to writable should fail with EACCES.
        // SAFETY: Calling mprotect() with valid arguments.
        let mprotect_res =
            unsafe { libc::mprotect(addr, page_size, libc::PROT_READ | libc::PROT_WRITE) };
        assert_eq!(mprotect_res, -1);
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EACCES));

        // SAFETY: Calling munmap() with valid arguments.
        let munmap_res = unsafe { libc::munmap(addr, page_size) };
        assert_eq!(munmap_res, 0);
    }

    #[test]
    #[serial]
    fn ebpf_read_only_prog_map_invalid_types() {
        root_required!();

        // SK_STORAGE with BPF_F_RDONLY_PROG should fail with EINVAL. Pass integer BTF metadata so
        // the call exercises BPF_F_RDONLY_PROG rejection rather than missing-BTF EINVAL.
        let btf_fd = load_sk_storage_int_btf();
        let invalid_sk_result = bpf_map_create_with_btf(
            &sk_storage_map_def(
                "invalid_ro_sk",
                ebpf::MapFlags::ProgReadOnly | ebpf::MapFlags::NoPrealloc,
            ),
            Some((btf_fd.as_fd(), 1, 1)),
        );
        assert_eq!(invalid_sk_result.unwrap_err().raw_os_error(), Some(libc::EINVAL));

        // RINGBUF with BPF_F_RDONLY_PROG should fail with EINVAL.
        let invalid_ringbuf_result = bpf_map_create(&MapDefinition {
            name: Some("invalid_ro_ringbuf".into()),
            schema: ebpf::MapSchema {
                map_type: linux_uapi::bpf_map_type_BPF_MAP_TYPE_RINGBUF,
                key_size: 0,
                value_size: 0,
                max_entries: 4096,
                flags: ebpf::MapFlags::ProgReadOnly,
            },
        });
        assert_eq!(invalid_ringbuf_result.unwrap_err().raw_os_error(), Some(libc::EINVAL));
    }

    /// Calls `BPF_OBJ_GET_INFO_BY_FD` with caller-initialized `info`, updating `info` in place.
    ///
    /// # Safety
    /// Any non-zero output buffer pointers stored in `info` (such as `xlated_prog_insns` or
    /// `jited_prog_insns`) must reference valid writable memory for at least the corresponding
    /// `*_len` byte count.
    unsafe fn bpf_prog_get_info_by_fd_with_info(
        prog_fd: BorrowedFd<'_>,
        info: &mut linux_uapi::bpf_prog_info,
    ) -> Result<(), std::io::Error> {
        let mut attr = zero_bpf_attr();

        // SAFETY: `attr` is zeroed, so accessing the `info` union variant is valid.
        let info_attr = unsafe { &mut attr.info };
        info_attr.bpf_fd = prog_fd.as_raw_fd() as u32;
        info_attr.info_len = std::mem::size_of_val(info) as u32;
        info_attr.info = info as *mut linux_uapi::bpf_prog_info as u64;

        // SAFETY: `bpf()` syscall with a valid mutable `attr` and `info`; the caller upholds
        // validity of any embedded output buffer pointers in `info`.
        let r = unsafe { bpf(linux_uapi::bpf_cmd_BPF_OBJ_GET_INFO_BY_FD, &mut attr) }?;
        assert_eq!(r, 0);
        Ok(())
    }

    fn bpf_prog_get_info_by_fd(
        prog_fd: BorrowedFd<'_>,
    ) -> Result<linux_uapi::bpf_prog_info, std::io::Error> {
        let mut info = linux_uapi::bpf_prog_info::default();
        // SAFETY: `info` is zeroed, so all embedded output buffer pointers and lengths are `0`.
        unsafe { bpf_prog_get_info_by_fd_with_info(prog_fd, &mut info) }?;
        Ok(info)
    }

    struct ScopedBpfJitEnable(Vec<u8>);

    impl ScopedBpfJitEnable {
        const PATH: &'static str = "/proc/sys/net/core/bpf_jit_enable";

        fn enable() -> Self {
            let prev = std::fs::read(Self::PATH).expect("read bpf_jit_enable");
            std::fs::write(Self::PATH, b"1\n").expect("enable bpf_jit_enable");
            Self(prev)
        }
    }

    impl Drop for ScopedBpfJitEnable {
        fn drop(&mut self) {
            std::fs::write(Self::PATH, &self.0).expect("restore bpf_jit_enable");
        }
    }

    #[test]
    #[serial]
    fn ebpf_prog_get_info_by_fd() {
        root_required!();
        // Ensure BPF JIT is enabled when running against a Linux kernel with `CONFIG_BPF_JIT=y`,
        // restoring the previous sysctl value when the test exits.
        let _jit_guard = ScopedBpfJitEnable::enable();

        let short_code = vec![
            ebpf::EbpfInstruction::new(ebpf::BPF_ALU64 | ebpf::BPF_MOV | ebpf::BPF_K, 0, 0, 0, 1),
            ebpf::EbpfInstruction::new(ebpf::BPF_JMP | ebpf::BPF_EXIT, 0, 0, 0, 0),
        ];
        let long_code = vec![
            ebpf::EbpfInstruction::new(ebpf::BPF_ALU64 | ebpf::BPF_MOV | ebpf::BPF_K, 0, 0, 0, 0),
            ebpf::EbpfInstruction::new(ebpf::BPF_ALU64 | ebpf::BPF_ADD | ebpf::BPF_K, 0, 0, 0, 1),
            ebpf::EbpfInstruction::new(ebpf::BPF_ALU64 | ebpf::BPF_ADD | ebpf::BPF_K, 0, 0, 0, 2),
            ebpf::EbpfInstruction::new(ebpf::BPF_ALU64 | ebpf::BPF_ADD | ebpf::BPF_K, 0, 0, 0, 3),
            ebpf::EbpfInstruction::new(ebpf::BPF_ALU64 | ebpf::BPF_ADD | ebpf::BPF_K, 0, 0, 0, 4),
            ebpf::EbpfInstruction::new(ebpf::BPF_JMP | ebpf::BPF_EXIT, 0, 0, 0, 0),
        ];

        let expected_short_xlated = [u64::from(short_code[0]), u64::from(short_code[1])];
        let short_fd =
            bpf_prog_load(short_code, linux_uapi::bpf_prog_type_BPF_PROG_TYPE_SOCKET_FILTER, 0)
                .expect("load short socket filter");
        let long_fd =
            bpf_prog_load(long_code, linux_uapi::bpf_prog_type_BPF_PROG_TYPE_SOCKET_FILTER, 0)
                .expect("load long socket filter");

        // 1. Query `BPF_OBJ_GET_INFO_BY_FD` immediately after `BPF_PROG_LOAD`, verifying
        //    `xlated_prog_len`, `jited_prog_len`, and `xlated_prog_insns` readback.
        let short_info = bpf_prog_get_info_by_fd(short_fd.as_fd()).expect("short prog info");
        let long_info = bpf_prog_get_info_by_fd(long_fd.as_fd()).expect("long prog info");
        assert_eq!(short_info.type_, linux_uapi::bpf_prog_type_BPF_PROG_TYPE_SOCKET_FILTER);
        assert!(short_info.id > 0);
        assert_eq!(short_info.xlated_prog_len, 16);
        assert_eq!(long_info.xlated_prog_len, 48);
        if ebpf::jit::IS_SUPPORTED {
            assert!(short_info.jited_prog_len > 0);
            assert!(long_info.jited_prog_len > short_info.jited_prog_len);
        } else {
            assert_eq!(short_info.jited_prog_len, 0);
            assert_eq!(long_info.jited_prog_len, 0);
        }

        let mut xlated_insns = [0u64; 2];
        let mut xlated_query = linux_uapi::bpf_prog_info::default();
        xlated_query.xlated_prog_len = std::mem::size_of_val(&xlated_insns) as u32;
        xlated_query.xlated_prog_insns = xlated_insns.as_mut_ptr() as u64;
        // SAFETY: `xlated_prog_insns` points to writable `xlated_insns` of `xlated_prog_len` bytes.
        unsafe { bpf_prog_get_info_by_fd_with_info(short_fd.as_fd(), &mut xlated_query) }
            .expect("query xlated_prog_insns");
        assert_eq!(xlated_query.xlated_prog_len, 16);
        assert_eq!(xlated_insns, expected_short_xlated);

        // Standard two-pass callers allocate buffers for every non-zero length reported in the
        // first pass (`jited_prog_len` as well as `xlated_prog_len`); verify that passing both
        // buffers succeeds even when raw JIT image dumping is unimplemented.
        let mut jited_buf = vec![0u8; short_info.jited_prog_len as usize];
        let mut two_pass_xlated = [0u64; 2];
        let mut two_pass_query = linux_uapi::bpf_prog_info::default();
        two_pass_query.jited_prog_len = jited_buf.len() as u32;
        if !jited_buf.is_empty() {
            two_pass_query.jited_prog_insns = jited_buf.as_mut_ptr() as u64;
        }
        two_pass_query.xlated_prog_len = std::mem::size_of_val(&two_pass_xlated) as u32;
        two_pass_query.xlated_prog_insns = two_pass_xlated.as_mut_ptr() as u64;
        // SAFETY: `jited_prog_insns` and `xlated_prog_insns` point to writable buffers matching
        // `jited_prog_len` and `xlated_prog_len`.
        unsafe { bpf_prog_get_info_by_fd_with_info(short_fd.as_fd(), &mut two_pass_query) }
            .expect("two-pass query with jited and xlated buffers");
        assert_eq!(two_pass_query.xlated_prog_len, 16);
        assert_eq!(two_pass_xlated, expected_short_xlated);

        // Partial `xlated_prog_len` writes only the requested byte count while reporting the full
        // `xlated_prog_len`, leaving trailing buffer bytes untouched.
        const SENTINEL: u64 = 0xdead_beef_cafe_babe;
        let mut partial_insns = [0u64, SENTINEL];
        let mut partial_query = linux_uapi::bpf_prog_info::default();
        partial_query.xlated_prog_len = std::mem::size_of::<u64>() as u32;
        partial_query.xlated_prog_insns = partial_insns.as_mut_ptr() as u64;
        // SAFETY: `xlated_prog_insns` points to writable `partial_insns` (16 bytes >= 8 bytes).
        unsafe { bpf_prog_get_info_by_fd_with_info(short_fd.as_fd(), &mut partial_query) }
            .expect("query partial xlated_prog_insns");
        assert_eq!(partial_query.xlated_prog_len, 16);
        assert_eq!(partial_insns, [expected_short_xlated[0], SENTINEL]);

        // Non-zero `xlated_prog_len` with a null `xlated_prog_insns` pointer must fail with EFAULT.
        let mut null_insns_query = linux_uapi::bpf_prog_info::default();
        null_insns_query.xlated_prog_len = 16;
        null_insns_query.xlated_prog_insns = 0;
        // SAFETY: Testing that the kernel rejects a null `xlated_prog_insns` pointer with `EFAULT`.
        let err =
            unsafe { bpf_prog_get_info_by_fd_with_info(short_fd.as_fd(), &mut null_insns_query) }
                .expect_err("null xlated_prog_insns must fail");
        assert_eq!(err.raw_os_error(), Some(libc::EFAULT));

        // Passing `info_len > PAGE_SIZE` must fail with `E2BIG` rather than allocating an
        // unbounded buffer in the kernel.
        let mut oversized_attr = zero_bpf_attr();
        // SAFETY: `oversized_attr` is zeroed, so accessing the `info` union variant is valid.
        let oversized_info = unsafe { &mut oversized_attr.info };
        oversized_info.bpf_fd = short_fd.as_raw_fd() as u32;
        oversized_info.info_len = u32::MAX;
        oversized_info.info = &mut xlated_query as *mut linux_uapi::bpf_prog_info as u64;
        // SAFETY: `bpf()` syscall with valid `oversized_attr`; kernel rejects `info_len > PAGE_SIZE`
        // before reading beyond `oversized_info.info`.
        let err = unsafe { bpf(linux_uapi::bpf_cmd_BPF_OBJ_GET_INFO_BY_FD, &mut oversized_attr) }
            .expect_err("oversized info_len must fail");
        assert_eq!(err.raw_os_error(), Some(libc::E2BIG));

        // 2. Verify that an unprivileged caller (without `CAP_BPF` or `CAP_SYS_ADMIN`) receives
        //    zeroed `jited_prog_len` and `xlated_prog_len`, matching Linux behavior.
        // SAFETY: `fork` is called in a `#[serial]` test; the child only calls `setresuid`,
        // `bpf_prog_get_info_by_fd`, and `_exit`.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork failed: {:?}", std::io::Error::last_os_error());
        if pid == 0 {
            // SAFETY: Dropping privileges to UID 65534 (`nobody`) clears effective capabilities.
            if unsafe { libc::setresuid(65534, 65534, 65534) } != 0 {
                // SAFETY: Terminating the forked child immediately without running destructors.
                unsafe { libc::_exit(1) };
            }
            let Ok(unpriv_info) = bpf_prog_get_info_by_fd(short_fd.as_fd()) else {
                // SAFETY: Terminating the forked child immediately without running destructors.
                unsafe { libc::_exit(2) };
            };
            let ok = unpriv_info.type_ == linux_uapi::bpf_prog_type_BPF_PROG_TYPE_SOCKET_FILTER
                && unpriv_info.id == short_info.id
                && unpriv_info.jited_prog_len == 0
                && unpriv_info.xlated_prog_len == 0;
            // SAFETY: Terminating the forked child immediately without running destructors.
            unsafe { libc::_exit(if ok { 0 } else { 3 }) };
        }
        let mut status: libc::c_int = 0;
        // SAFETY: Waiting on valid child `pid` with a valid `status` out-pointer.
        let waited = unsafe { libc::waitpid(pid, &mut status, 0) };
        assert_eq!(waited, pid);
        assert!(
            libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
            "unprivileged child check failed with status={status:#x}"
        );
    }

    #[derive(Copy, Clone, Debug, PartialEq, Eq)]
    enum SkLookupAddressMode {
        Ipv4,
        Ipv6,
        DualStackIpv4Mapped,
    }

    impl SkLookupAddressMode {
        fn lookup_family(&self) -> IpFamily {
            match self {
                Self::Ipv4 | Self::DualStackIpv4Mapped => IpFamily::V4,
                Self::Ipv6 => IpFamily::V6,
            }
        }

        fn socket_family(&self) -> libc::c_int {
            match self {
                Self::Ipv4 => libc::AF_INET,
                Self::Ipv6 | Self::DualStackIpv4Mapped => libc::AF_INET6,
            }
        }

        fn bind_addr(&self) -> std::net::SocketAddr {
            match self {
                Self::Ipv4 => "127.0.0.1:0".parse().unwrap(),
                Self::Ipv6 => "[::1]:0".parse().unwrap(),
                Self::DualStackIpv4Mapped => "[::ffff:127.0.0.1]:0".parse().unwrap(),
            }
        }
    }

    #[derive(Copy, Clone, Debug, PartialEq, Eq)]
    enum SkLookupTestKind {
        TcpListener,
        TcpConnected,
        Udp,
        UdpConnected,
        Miss,
    }

    fn ipv6_to_u32_words(ip: std::net::Ipv6Addr) -> [u32; 4] {
        zerocopy::transmute!(ip.octets())
    }

    fn encode_sk_lookup_tuple(family: IpFamily, src_port: u16, dst_port: u16) -> [u8; 36] {
        let mut tuple = [0u8; 36];
        match family {
            IpFamily::V4 => {
                let lo: u32 = zerocopy::transmute!(std::net::Ipv4Addr::LOCALHOST.octets());
                let v4 = linux_uapi::bpf_sock_tuple__bindgen_ty_1__bindgen_ty_1 {
                    saddr: lo,
                    daddr: lo,
                    sport: src_port.to_be(),
                    dport: dst_port.to_be(),
                };
                v4.write_to_prefix(&mut tuple).unwrap();
            }
            IpFamily::V6 => {
                let lo = ipv6_to_u32_words(std::net::Ipv6Addr::LOCALHOST);
                let v6 = linux_uapi::bpf_sock_tuple__bindgen_ty_1__bindgen_ty_2 {
                    saddr: lo,
                    daddr: lo,
                    sport: src_port.to_be(),
                    dport: dst_port.to_be(),
                };
                v6.write_to(&mut tuple).unwrap();
            }
        }
        tuple
    }

    #[test_case(SkLookupAddressMode::Ipv4, SkLookupTestKind::TcpListener; "tcp_listener_ipv4")]
    #[test_case(SkLookupAddressMode::Ipv6, SkLookupTestKind::TcpListener; "tcp_listener_ipv6")]
    #[test_case(SkLookupAddressMode::DualStackIpv4Mapped, SkLookupTestKind::TcpListener; "tcp_listener_dual_stack")]
    #[test_case(SkLookupAddressMode::Ipv4, SkLookupTestKind::TcpConnected; "tcp_connected_ipv4")]
    #[test_case(SkLookupAddressMode::Ipv6, SkLookupTestKind::TcpConnected; "tcp_connected_ipv6")]
    #[test_case(SkLookupAddressMode::DualStackIpv4Mapped, SkLookupTestKind::TcpConnected; "tcp_connected_dual_stack")]
    #[test_case(SkLookupAddressMode::Ipv4, SkLookupTestKind::Udp; "udp_ipv4")]
    #[test_case(SkLookupAddressMode::Ipv6, SkLookupTestKind::Udp; "udp_ipv6")]
    #[test_case(SkLookupAddressMode::DualStackIpv4Mapped, SkLookupTestKind::Udp; "udp_dual_stack")]
    #[test_case(SkLookupAddressMode::Ipv4, SkLookupTestKind::UdpConnected; "udp_connected_ipv4")]
    #[test_case(SkLookupAddressMode::Ipv6, SkLookupTestKind::UdpConnected; "udp_connected_ipv6")]
    #[test_case(SkLookupAddressMode::DualStackIpv4Mapped, SkLookupTestKind::UdpConnected; "udp_connected_dual_stack")]
    #[test_case(SkLookupAddressMode::Ipv4, SkLookupTestKind::Miss; "miss_ipv4")]
    #[test_case(SkLookupAddressMode::Ipv6, SkLookupTestKind::Miss; "miss_ipv6")]
    #[serial]
    fn ebpf_cgroup_skb_sk_lookup(addr_mode: SkLookupAddressMode, kind: SkLookupTestKind) {
        root_required!();

        let mut maps = MapSet::new();
        let program = LoadedProgram::new(
            "skb_sk_lookup_test_prog",
            linux_uapi::bpf_prog_type_BPF_PROG_TYPE_CGROUP_SKB,
            linux_uapi::bpf_attach_type_BPF_CGROUP_INET_EGRESS,
            &mut maps,
        );
        let _attached = program.attach();

        let lookup_family = addr_mode.lookup_family();
        let v4_lo: u32 = zerocopy::transmute!(std::net::Ipv4Addr::LOCALHOST.octets());
        let (expected_v4_lo, expected_v6_lo) = match addr_mode {
            SkLookupAddressMode::Ipv4 => (v4_lo, [0; 4]),
            SkLookupAddressMode::Ipv6 => (0, ipv6_to_u32_words(std::net::Ipv6Addr::LOCALHOST)),
            SkLookupAddressMode::DualStackIpv4Mapped => {
                (v4_lo, ipv6_to_u32_words(std::net::Ipv4Addr::LOCALHOST.to_ipv6_mapped()))
            }
        };

        let (_sockets, input, expected): (Box<dyn std::any::Any>, SkLookupInput, SkLookupResult) =
            match kind {
                SkLookupTestKind::TcpListener => {
                    let listener = std::net::TcpListener::bind(addr_mode.bind_addr())
                        .expect("Failed to bind TCP listener");
                    let port = listener.local_addr().unwrap().port();
                    let input = SkLookupInput {
                        is_tcp: 1,
                        is_ipv6: u32::from(lookup_family == IpFamily::V6),
                        tuple: encode_sk_lookup_tuple(lookup_family, 40000, port),
                    };
                    let expected = SkLookupResult {
                        found: 1,
                        release_ret: 0,
                        family: addr_mode.socket_family() as u32,
                        type_: SOCK_STREAM as u32,
                        protocol: IPPROTO_TCP as u32,
                        state: linux_uapi::BPF_TCP_LISTEN,
                        src_port: u32::from(port),
                        dst_port: 0,
                        src_ip4: expected_v4_lo,
                        dst_ip4: 0,
                        src_ip6: expected_v6_lo,
                        dst_ip6: [0; 4],
                    };
                    (Box::new(listener), input, expected)
                }
                SkLookupTestKind::TcpConnected => {
                    let listener = std::net::TcpListener::bind(addr_mode.bind_addr())
                        .expect("Failed to bind TCP listener");
                    let server_port = listener.local_addr().unwrap().port();
                    let connect_addr =
                        std::net::SocketAddr::new(lookup_family.localhost_addr().ip(), server_port);
                    let client = std::net::TcpStream::connect(connect_addr)
                        .expect("Failed to connect TCP stream");
                    let (accepted, _) = listener.accept().expect("Failed to accept TCP stream");
                    let client_port = client.local_addr().unwrap().port();
                    let input = SkLookupInput {
                        is_tcp: 1,
                        is_ipv6: u32::from(lookup_family == IpFamily::V6),
                        tuple: encode_sk_lookup_tuple(lookup_family, client_port, server_port),
                    };
                    let expected = SkLookupResult {
                        found: 1,
                        release_ret: 0,
                        family: addr_mode.socket_family() as u32,
                        type_: SOCK_STREAM as u32,
                        protocol: IPPROTO_TCP as u32,
                        state: linux_uapi::BPF_TCP_ESTABLISHED,
                        src_port: u32::from(server_port),
                        dst_port: u32::from(client_port.to_be()),
                        src_ip4: expected_v4_lo,
                        dst_ip4: expected_v4_lo,
                        src_ip6: expected_v6_lo,
                        dst_ip6: expected_v6_lo,
                    };
                    (Box::new((listener, client, accepted)), input, expected)
                }
                SkLookupTestKind::Udp => {
                    let socket =
                        UdpSocket::bind(addr_mode.bind_addr()).expect("Failed to bind UDP socket");
                    let port = socket.local_addr().unwrap().port();
                    let input = SkLookupInput {
                        is_tcp: 0,
                        is_ipv6: u32::from(lookup_family == IpFamily::V6),
                        tuple: encode_sk_lookup_tuple(lookup_family, 40001, port),
                    };
                    let expected = SkLookupResult {
                        found: 1,
                        release_ret: 0,
                        family: addr_mode.socket_family() as u32,
                        type_: SOCK_DGRAM as u32,
                        protocol: IPPROTO_UDP as u32,
                        state: linux_uapi::BPF_TCP_CLOSE,
                        src_port: u32::from(port),
                        dst_port: 0,
                        src_ip4: expected_v4_lo,
                        dst_ip4: 0,
                        src_ip6: expected_v6_lo,
                        dst_ip6: [0; 4],
                    };
                    (Box::new(socket), input, expected)
                }
                SkLookupTestKind::UdpConnected => {
                    let socket =
                        UdpSocket::bind(addr_mode.bind_addr()).expect("Failed to bind UDP socket");
                    let server_port = socket.local_addr().unwrap().port();
                    let peer = UdpSocket::bind(lookup_family.localhost_addr())
                        .expect("Failed to bind peer UDP socket");
                    let peer_port = peer.local_addr().unwrap().port();
                    let connect_addr =
                        std::net::SocketAddr::new(addr_mode.bind_addr().ip(), peer_port);
                    socket.connect(connect_addr).expect("Failed to connect UDP socket");
                    let input = SkLookupInput {
                        is_tcp: 0,
                        is_ipv6: u32::from(lookup_family == IpFamily::V6),
                        tuple: encode_sk_lookup_tuple(lookup_family, peer_port, server_port),
                    };
                    let expected = SkLookupResult {
                        found: 1,
                        release_ret: 0,
                        family: addr_mode.socket_family() as u32,
                        type_: SOCK_DGRAM as u32,
                        protocol: IPPROTO_UDP as u32,
                        state: linux_uapi::BPF_TCP_ESTABLISHED,
                        src_port: u32::from(server_port),
                        dst_port: u32::from(peer_port.to_be()),
                        src_ip4: expected_v4_lo,
                        dst_ip4: expected_v4_lo,
                        src_ip6: expected_v6_lo,
                        dst_ip6: expected_v6_lo,
                    };
                    (Box::new((socket, peer)), input, expected)
                }
                SkLookupTestKind::Miss => {
                    let input = SkLookupInput {
                        is_tcp: 1,
                        is_ipv6: u32::from(lookup_family == IpFamily::V6),
                        tuple: encode_sk_lookup_tuple(lookup_family, 40002, 1),
                    };
                    (Box::new(()), input, SkLookupResult::default())
                }
            };

        maps.set_sk_lookup_input(input);

        let trigger = UdpSocket::bind(lookup_family.localhost_addr())
            .expect("Failed to create trigger UDP socket");
        let trigger_cookie =
            get_socket_cookie(trigger.as_fd()).expect("Failed to get trigger SO_COOKIE");
        maps.set_target_cookie(trigger_cookie);
        trigger
            .send_to(&[1, 2, 3], (lookup_family.localhost_addr().ip(), 12345))
            .expect("Failed to send trigger UDP packet");

        let signaled = pollfd(maps.ringbuf(), libc::POLLIN, Duration::MAX)
            .expect("Failed to poll ringbuffer FD");
        assert_eq!(signaled, Some(libc::POLLIN));

        let mut actual = maps.get_sk_lookup_result();
        if actual.found != 0 {
            // In Linux, `bpf_sock.{src,dst}_ip4` and `{src,dst}_ip6` read the
            // underlying `sock_common` fields directly, so the inactive address
            // family's fields may hold internal Linux values (e.g.
            // `LOOPBACK4_IPV6` = 127.0.0.6 for AF_INET6 sockets, or
            // IPv4-mapped IPv6 addresses for connected AF_INET TCP sockets).
            match addr_mode {
                SkLookupAddressMode::Ipv4 => {
                    actual.src_ip6 = [0; 4];
                    actual.dst_ip6 = [0; 4];
                }
                SkLookupAddressMode::Ipv6 => {
                    actual.src_ip4 = 0;
                    actual.dst_ip4 = 0;
                }
                SkLookupAddressMode::DualStackIpv4Mapped => {}
            }
        }
        assert_eq!(actual, expected);
    }

    #[test]
    #[serial]
    fn ebpf_spin_lock() {
        root_required!();

        // Build minimal BTF describing:
        //   type 1: u32
        //   type 2: struct bpf_spin_lock { u32 val; };
        //   type 3: struct spin_lock_value { u32 counter; struct bpf_spin_lock lock; };
        //
        // Starnix does not parse or validate BTF yet (see https://fxbug.dev/598215434),
        // but this test also runs on Linux, where the BPF verifier requires BTF on any
        // map whose value contains `struct bpf_spin_lock`. Providing BTF here keeps the
        // test passing on Linux and ready for full BTF/spinlock support in Starnix.
        #[repr(C)]
        #[derive(IntoBytes, Immutable)]
        struct BtfHeader {
            magic: u16,
            version: u8,
            flags: u8,
            hdr_len: u32,
            type_off: u32,
            type_len: u32,
            str_off: u32,
            str_len: u32,
        }
        #[repr(C)]
        #[derive(IntoBytes, Immutable)]
        struct BtfType {
            name_off: u32,
            info: u32,
            size_or_type: u32,
        }
        #[repr(C)]
        #[derive(IntoBytes, Immutable)]
        struct BtfMember {
            name_off: u32,
            type_id: u32,
            offset: u32,
        }
        #[repr(C)]
        #[derive(IntoBytes, Immutable)]
        struct SpinLockBtf {
            header: BtfHeader,
            u32_type: BtfType,
            u32_encoding: u32,
            spin_lock_type: BtfType,
            spin_lock_val_member: BtfMember,
            value_type: BtfType,
            value_counter_member: BtfMember,
            value_lock_member: BtfMember,
            str_section: [u8; 52],
        }

        const BTF_MAGIC: u16 = 0xeb9f;
        const BTF_KIND_INT: u32 = 1;
        const BTF_KIND_STRUCT: u32 = 4;
        const TYPE_LEN: u32 = (std::mem::size_of::<BtfType>() * 3
            + std::mem::size_of::<u32>()
            + std::mem::size_of::<BtfMember>() * 3) as u32;
        const STR_SECTION: [u8; 52] =
            *b"\0u32\0bpf_spin_lock\0val\0spin_lock_value\0counter\0lock\0";

        let btf = SpinLockBtf {
            header: BtfHeader {
                magic: BTF_MAGIC,
                version: 1,
                flags: 0,
                hdr_len: std::mem::size_of::<BtfHeader>() as u32,
                type_off: 0,
                type_len: TYPE_LEN,
                str_off: TYPE_LEN,
                str_len: STR_SECTION.len() as u32,
            },
            u32_type: BtfType { name_off: 1, info: BTF_KIND_INT << 24, size_or_type: 4 },
            u32_encoding: 32,
            spin_lock_type: BtfType {
                name_off: 5,
                info: (BTF_KIND_STRUCT << 24) | 1,
                size_or_type: 4,
            },
            spin_lock_val_member: BtfMember { name_off: 19, type_id: 1, offset: 0 },
            value_type: BtfType {
                name_off: 23,
                info: (BTF_KIND_STRUCT << 24) | 2,
                size_or_type: 8,
            },
            value_counter_member: BtfMember { name_off: 39, type_id: 1, offset: 0 },
            value_lock_member: BtfMember { name_off: 47, type_id: 2, offset: 32 },
            str_section: STR_SECTION,
        };

        let btf_fd = bpf_btf_load(btf.as_bytes()).expect("Failed to load BTF");

        let map_def = MapDefinition {
            name: Some(SPIN_LOCK_MAP_NAME.into()),
            schema: ebpf::MapSchema {
                map_type: linux_uapi::bpf_map_type_BPF_MAP_TYPE_HASH,
                key_size: std::mem::size_of::<u32>() as u32,
                value_size: std::mem::size_of::<SpinLockValue>() as u32,
                max_entries: 10,
                flags: ebpf::MapFlags::empty(),
            },
        };
        let map_fd = bpf_map_create_with_btf(&map_def, Some((btf_fd.as_fd(), 1, 3)))
            .expect("Failed to create spin_lock_map");

        let mut maps = MapSet::new();
        maps.insert(map_def, map_fd);

        let program = LoadedProgram::new(
            "spin_lock_test_prog",
            linux_uapi::bpf_prog_type_BPF_PROG_TYPE_CGROUP_SKB,
            linux_uapi::bpf_attach_type_BPF_CGROUP_INET_EGRESS,
            &mut maps,
        );
        let _attached = program.attach();

        let spin_lock_map =
            maps.find(SPIN_LOCK_MAP_NAME, linux_uapi::bpf_map_type_BPF_MAP_TYPE_HASH);
        bpf_map_update_elem(spin_lock_map, 1u32, SpinLockValue { counter: 41, lock: 0 })
            .expect("Failed to insert initial value");

        let trigger = UdpSocket::bind(IpFamily::V4.localhost_addr())
            .expect("Failed to create trigger UDP socket");
        let trigger_cookie =
            get_socket_cookie(trigger.as_fd()).expect("Failed to get trigger SO_COOKIE");
        maps.set_target_cookie(trigger_cookie);
        trigger
            .send_to(&[1, 2, 3], (IpFamily::V4.localhost_addr().ip(), 12345))
            .expect("Failed to send trigger UDP packet");

        let signaled = pollfd(maps.ringbuf(), libc::POLLIN, Duration::MAX)
            .expect("Failed to poll ringbuffer FD");
        assert_eq!(signaled, Some(libc::POLLIN));

        let value: SpinLockValue =
            bpf_map_lookup_elem(spin_lock_map, 1u32).expect("Failed to lookup value");
        assert_eq!(value.counter, 42);
    }
}
