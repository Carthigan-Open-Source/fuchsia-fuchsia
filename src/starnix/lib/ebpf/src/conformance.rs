// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#[cfg(test)]
mod test {
    #![allow(
        clippy::undocumented_unsafe_blocks,
        reason = "Force documented unsafe blocks in Starnix"
    )]
    use crate::{
        BpfValue, CallingContext, DataWidth, EbpfHelperImpl, EbpfProgramContext, FieldDescriptor,
        FieldType, FromBpfValue, FunctionSignatureBuilder, HelperDefinition, MapFlags,
        MapReference, MapSchema, MapTypeFilter, MemoryId, MemoryParameterSize, NullVerifierLogger,
        Packet, PointerOrigin, ProgramArgument, StructDescriptor, Type, link_program_dynamic,
        new_memory_id, static_helper_set, verify_program,
    };
    use ebpf_asm::{Expected, TestCase};
    use std::collections::HashMap;
    use std::sync::LazyLock;
    use test_case::test_case;

    /// Index of the test map whose value can be obtained with the
    /// `map_lookup_value` helper. Must match the position of the map in the
    /// `CallingContext` used by `test_ebpf_conformance`.
    const TEST_MAP_INDEX_WITH_VALUE: usize = 2;

    /// Size of the value of the test map at index `TEST_MAP_INDEX_WITH_VALUE`.
    const TEST_MAP_VALUE_SIZE: usize = 16;

    #[repr(C)]
    #[derive(Default)]
    struct TestStruct {
        data: u64,
        data_end: u64,
        mutable_field: u32,
        _padding: u32,
    }

    struct TestEbpfRunContext {
        buffer_size: usize,
        /// Storage for the value returned by the `map_lookup_value` helper.
        /// Stored as `u64` to guarantee 8-byte alignment.
        map_value: [u64; TEST_MAP_VALUE_SIZE / std::mem::size_of::<u64>()],
        test_struct: TestStruct,
    }

    const DATA_OFFSET: usize = 8;

    // The pointer to the buffer passed to the test as an argument.
    #[derive(Clone, Copy)]
    struct TestBuffer {
        ptr: *const u8,
        size: usize,
    }

    impl TestBuffer {
        fn new(memory: &mut Option<Vec<u8>>) -> Self {
            match memory {
                Some(data) => Self { ptr: data.as_mut_ptr(), size: data.len() },
                None => Self { ptr: std::ptr::null(), size: 0 },
            }
        }
    }

    impl From<TestBuffer> for BpfValue {
        fn from(v: TestBuffer) -> Self {
            (v.ptr as u64).into()
        }
    }

    static TEST_ARG_MEMORY_ID: LazyLock<MemoryId> = LazyLock::new(|| new_memory_id());

    impl ProgramArgument for TestBuffer {
        fn get_type() -> &'static Type {
            // Shouldn't be called - argument types are checked dynamically, see
            // `link_program_dynamic`.
            unreachable!();
        }

        fn get_value_type(&self) -> Type {
            if self.ptr.is_null() {
                Type::from(0)
            } else {
                Type::PtrToMemory {
                    id: TEST_ARG_MEMORY_ID.clone(),
                    offset: 0.into(),
                    buffer_size: self.size as u64,
                    origin: PointerOrigin::KernelWritable,
                }
            }
        }
    }

    impl Packet for TestBuffer {
        fn load(&self, offset: i32, width: DataWidth) -> Option<BpfValue> {
            let TestBuffer { ptr: packet_ptr, size: packet_size } = self;
            if offset < 0 || offset as usize + width.bytes() > *packet_size {
                return None;
            }
            // SAFETY: Packet size is checked above.
            let addr = unsafe { packet_ptr.add(DATA_OFFSET + offset as usize) };
            let value = match width {
                DataWidth::U8 => BpfValue::from(unsafe { *addr }),
                DataWidth::U16 => {
                    BpfValue::from(unsafe { std::ptr::read_unaligned(addr as *const u16) })
                }
                DataWidth::U32 => {
                    BpfValue::from(unsafe { std::ptr::read_unaligned(addr as *const u32) })
                }
                DataWidth::U64 => {
                    BpfValue::from(unsafe { std::ptr::read_unaligned(addr as *const u64) })
                }
            };
            Some(value)
        }
    }

    impl FromBpfValue<TestEbpfRunContext> for TestBuffer {
        unsafe fn from_bpf_value(context: &mut TestEbpfRunContext, v: BpfValue) -> Self {
            Self { ptr: v.as_ptr::<u8>(), size: context.buffer_size }
        }
    }

    #[derive(Clone, Copy)]
    struct TestMap {
        pub schema: MapSchema,
    }

    impl MapReference for TestMap {
        fn schema(&self) -> &MapSchema {
            &self.schema
        }

        fn as_bpf_value(&self) -> BpfValue {
            BpfValue::from(0)
        }

        fn get_data_ptr(&self) -> Option<BpfValue> {
            None
        }
    }

    struct TestEbpfProgramContext {}

    impl EbpfProgramContext for TestEbpfProgramContext {
        type RunContext<'a> = TestEbpfRunContext;
        type Packet<'a> = TestBuffer;
        type Arg1<'a> = TestBuffer;
        type Arg2<'a> = usize;
        type Arg3<'a> = ();
        type Arg4<'a> = ();
        type Arg5<'a> = ();
        type Map = TestMap;
    }

    static_helper_set!(
        TestEbpfProgramContext,
        HELPER_DEFS.iter().map(|(def, impl_)| (def.index, impl_.clone())).collect()
    );

    static MALLOC_ID: LazyLock<MemoryId> = LazyLock::new(|| new_memory_id());
    static TEST_STRUCT_ID: LazyLock<MemoryId> = LazyLock::new(new_memory_id);
    static TEST_ARRAY_ID: LazyLock<MemoryId> = LazyLock::new(new_memory_id);
    static TEST_STRUCT_DESCRIPTOR: LazyLock<Box<StructDescriptor>> = LazyLock::new(|| {
        Box::new(StructDescriptor {
            fields: vec![
                FieldDescriptor {
                    offset: std::mem::offset_of!(TestStruct, data),
                    field_type: FieldType::PtrToArray {
                        is_32_bit: false,
                        id: TEST_ARRAY_ID.clone(),
                    },
                },
                FieldDescriptor {
                    offset: std::mem::offset_of!(TestStruct, data_end),
                    field_type: FieldType::PtrToEndArray {
                        is_32_bit: false,
                        id: TEST_ARRAY_ID.clone(),
                    },
                },
                FieldDescriptor {
                    offset: std::mem::offset_of!(TestStruct, mutable_field),
                    field_type: FieldType::MutableScalar { size: 4 },
                },
            ],
        })
    });

    static HELPER_DEFS: LazyLock<Vec<(HelperDefinition, EbpfHelperImpl<TestEbpfProgramContext>)>> =
        LazyLock::new(|| {
            vec![
                (
                    HelperDefinition {
                        index: 0,
                        name: "gather_bytes",
                        signature: FunctionSignatureBuilder {
                            args: vec![
                                Type::ScalarValueParameter,
                                Type::ScalarValueParameter,
                                Type::ScalarValueParameter,
                                Type::ScalarValueParameter,
                                Type::ScalarValueParameter,
                            ],
                            return_value: Type::UNKNOWN_SCALAR,
                            invalidate_array_bounds: false,
                        }
                        .build(),
                    },
                    EbpfHelperImpl::<TestEbpfProgramContext>(gather_bytes),
                ),
                (
                    HelperDefinition {
                        index: 1,
                        name: "memfrob",
                        signature: FunctionSignatureBuilder {
                            args: vec![
                                Type::MemoryParameter {
                                    size: MemoryParameterSize::Reference { index: 1 },
                                    input: true,
                                    output: true,
                                },
                                Type::ScalarValueParameter,
                            ],
                            return_value: Type::MemoryParameter {
                                size: MemoryParameterSize::Reference { index: 1 },
                                input: true,
                                output: true,
                            },
                            invalidate_array_bounds: false,
                        }
                        .build(),
                    },
                    EbpfHelperImpl::<TestEbpfProgramContext>(memfrob),
                ),
                (
                    HelperDefinition {
                        index: 2,
                        name: "trash_registers",
                        signature: FunctionSignatureBuilder {
                            args: vec![],
                            return_value: Type::UNKNOWN_SCALAR,
                            invalidate_array_bounds: false,
                        }
                        .build(),
                    },
                    EbpfHelperImpl::<TestEbpfProgramContext>(get_zero),
                ),
                (
                    HelperDefinition {
                        index: 3,
                        name: "sqrti",
                        signature: FunctionSignatureBuilder {
                            args: vec![Type::ScalarValueParameter],
                            return_value: Type::UNKNOWN_SCALAR,
                            invalidate_array_bounds: false,
                        }
                        .build(),
                    },
                    EbpfHelperImpl::<TestEbpfProgramContext>(sqrti),
                ),
                (
                    HelperDefinition {
                        index: 4,
                        name: "strcmp_ext",
                        signature: FunctionSignatureBuilder {
                            // Args cannot be correctly verified as the verifier cannot check the string
                            // are correctly 0 terminated.
                            args: vec![],
                            return_value: Type::UNKNOWN_SCALAR,
                            invalidate_array_bounds: false,
                        }
                        .build(),
                    },
                    EbpfHelperImpl::<TestEbpfProgramContext>(strcmp_ext),
                ),
                (
                    HelperDefinition {
                        index: 100,
                        name: "null_or",
                        signature: FunctionSignatureBuilder {
                            args: vec![Type::MemoryParameter {
                                size: MemoryParameterSize::Value(8),
                                input: true,
                                output: true,
                            }],
                            return_value: Type::NullOrParameter(Box::new(Type::MemoryParameter {
                                size: MemoryParameterSize::Value(8),
                                input: true,
                                output: true,
                            })),
                            invalidate_array_bounds: false,
                        }
                        .build(),
                    },
                    EbpfHelperImpl::<TestEbpfProgramContext>(null_or),
                ),
                (
                    HelperDefinition {
                        index: 101,
                        name: "read_only",
                        signature: FunctionSignatureBuilder {
                            args: vec![Type::MemoryParameter {
                                size: MemoryParameterSize::Value(8),
                                input: true,
                                output: false,
                            }],
                            return_value: Type::UNKNOWN_SCALAR,
                            invalidate_array_bounds: false,
                        }
                        .build(),
                    },
                    EbpfHelperImpl::<TestEbpfProgramContext>(read_only),
                ),
                (
                    HelperDefinition {
                        index: 102,
                        name: "write_only",
                        signature: FunctionSignatureBuilder {
                            args: vec![
                                Type::MemoryParameter {
                                    size: MemoryParameterSize::Value(8),
                                    input: false,
                                    output: true,
                                },
                                Type::ScalarValueParameter,
                            ],
                            return_value: Type::UNKNOWN_SCALAR,
                            invalidate_array_bounds: false,
                        }
                        .build(),
                    },
                    EbpfHelperImpl::<TestEbpfProgramContext>(write_only),
                ),
                (
                    HelperDefinition {
                        index: 103,
                        name: "malloc",
                        signature: FunctionSignatureBuilder {
                            args: vec![Type::ScalarValueParameter],
                            return_value: Type::NullOrParameter(Box::new(
                                Type::ReleasableParameter {
                                    id: MALLOC_ID.clone(),
                                    inner: Box::new(Type::MemoryParameter {
                                        size: MemoryParameterSize::Reference { index: 0 },
                                        input: true,
                                        output: true,
                                    }),
                                },
                            )),
                            invalidate_array_bounds: false,
                        }
                        .build(),
                    },
                    EbpfHelperImpl::<TestEbpfProgramContext>(malloc),
                ),
                (
                    HelperDefinition {
                        index: 104,
                        name: "free",
                        signature: FunctionSignatureBuilder {
                            args: vec![Type::ReleaseParameter { id: MALLOC_ID.clone() }],
                            return_value: Type::UNKNOWN_SCALAR,
                            invalidate_array_bounds: false,
                        }
                        .build(),
                    },
                    EbpfHelperImpl::<TestEbpfProgramContext>(free),
                ),
                (
                    HelperDefinition {
                        index: 105,
                        name: "maps_sk_storage_get",
                        signature: FunctionSignatureBuilder {
                            args: vec![Type::ConstPtrToMapParameter {
                                filter: MapTypeFilter::AllowList(vec![
                                    linux_uapi::bpf_map_type_BPF_MAP_TYPE_SK_STORAGE,
                                ]),
                                must_be_writable: false,
                            }],
                            return_value: Type::UNKNOWN_SCALAR,
                            invalidate_array_bounds: false,
                        }
                        .build(),
                    },
                    EbpfHelperImpl::<TestEbpfProgramContext>(get_zero),
                ),
                (
                    HelperDefinition {
                        index: 106,
                        name: "map_lookup",
                        signature: FunctionSignatureBuilder {
                            args: vec![Type::ConstPtrToMapParameter {
                                filter: MapTypeFilter::DenyList(vec![
                                    linux_uapi::bpf_map_type_BPF_MAP_TYPE_SK_STORAGE,
                                ]),
                                must_be_writable: false,
                            }],
                            return_value: Type::UNKNOWN_SCALAR,
                            invalidate_array_bounds: false,
                        }
                        .build(),
                    },
                    EbpfHelperImpl::<TestEbpfProgramContext>(get_zero),
                ),
                (
                    HelperDefinition {
                        index: 108,
                        name: "map_update",
                        signature: FunctionSignatureBuilder {
                            args: vec![Type::ConstPtrToMapParameter {
                                filter: MapTypeFilter::DenyList(vec![
                                    linux_uapi::bpf_map_type_BPF_MAP_TYPE_SK_STORAGE,
                                ]),
                                must_be_writable: true,
                            }],
                            return_value: Type::UNKNOWN_SCALAR,
                            invalidate_array_bounds: false,
                        }
                        .build(),
                    },
                    EbpfHelperImpl::<TestEbpfProgramContext>(get_zero),
                ),
                (
                    HelperDefinition {
                        index: 109,
                        name: "map_lookup_value",
                        signature: FunctionSignatureBuilder {
                            args: vec![
                                Type::ConstPtrToMapParameter {
                                    filter: MapTypeFilter::DenyList(vec![
                                        linux_uapi::bpf_map_type_BPF_MAP_TYPE_SK_STORAGE,
                                    ]),
                                    must_be_writable: false,
                                },
                                Type::MapKeyParameter { map_ptr_index: 0 },
                            ],
                            return_value: Type::NullOrParameter(Box::new(
                                Type::MapValueParameter { map_ptr_index: 0 },
                            )),
                            invalidate_array_bounds: false,
                        }
                        .build(),
                    },
                    EbpfHelperImpl::<TestEbpfProgramContext>(map_lookup_value),
                ),
                (
                    HelperDefinition {
                        index: 110,
                        name: "map_update_elem",
                        signature: FunctionSignatureBuilder {
                            args: vec![
                                Type::ConstPtrToMapParameter {
                                    filter: MapTypeFilter::DenyList(vec![
                                        linux_uapi::bpf_map_type_BPF_MAP_TYPE_SK_STORAGE,
                                    ]),
                                    must_be_writable: true,
                                },
                                Type::MapKeyParameter { map_ptr_index: 0 },
                                Type::MapValueParameter { map_ptr_index: 0 },
                            ],
                            return_value: Type::UNKNOWN_SCALAR,
                            invalidate_array_bounds: false,
                        }
                        .build(),
                    },
                    EbpfHelperImpl::<TestEbpfProgramContext>(get_zero),
                ),
                (
                    HelperDefinition {
                        index: 111,
                        name: "map_null_or_value",
                        signature: FunctionSignatureBuilder {
                            args: vec![
                                Type::ConstPtrToMapParameter {
                                    filter: MapTypeFilter::DenyList(vec![
                                        linux_uapi::bpf_map_type_BPF_MAP_TYPE_SK_STORAGE,
                                    ]),
                                    must_be_writable: true,
                                },
                                Type::NullOrParameter(Box::new(Type::MapValueParameter {
                                    map_ptr_index: 0,
                                })),
                            ],
                            return_value: Type::UNKNOWN_SCALAR,
                            invalidate_array_bounds: false,
                        }
                        .build(),
                    },
                    EbpfHelperImpl::<TestEbpfProgramContext>(get_zero),
                ),
                (
                    HelperDefinition {
                        index: 107,
                        name: "with_context",
                        signature: FunctionSignatureBuilder {
                            args: vec![Type::ContextParameter { parameter_index: 0 }],
                            return_value: Type::UNKNOWN_SCALAR,
                            invalidate_array_bounds: false,
                        }
                        .build(),
                    },
                    EbpfHelperImpl::<TestEbpfProgramContext>(get_zero),
                ),
                (
                    HelperDefinition {
                        index: 112,
                        name: "take_any",
                        signature: FunctionSignatureBuilder {
                            args: vec![Type::AnyParameter],
                            return_value: Type::UNKNOWN_SCALAR,
                            invalidate_array_bounds: false,
                        }
                        .build(),
                    },
                    EbpfHelperImpl::<TestEbpfProgramContext>(get_zero),
                ),
                (
                    HelperDefinition {
                        index: 200,
                        name: "mock_sk_storage_get",
                        signature: FunctionSignatureBuilder {
                            args: vec![Type::StructParameter { id: MemoryId::from_raw(4) }],
                            return_value: Type::UNKNOWN_SCALAR,
                            invalidate_array_bounds: false,
                        }
                        .build(),
                    },
                    EbpfHelperImpl::<TestEbpfProgramContext>(get_zero),
                ),
                (
                    HelperDefinition {
                        index: 201,
                        name: "mock_get_ptr",
                        signature: FunctionSignatureBuilder {
                            args: vec![],
                            return_value: Type::MemoryParameter {
                                size: MemoryParameterSize::Value(100),
                                input: true,
                                output: true,
                            },
                            invalidate_array_bounds: false,
                        }
                        .build(),
                    },
                    EbpfHelperImpl::<TestEbpfProgramContext>(get_zero),
                ),
                (
                    HelperDefinition {
                        index: 202,
                        name: "get_test_struct",
                        signature: FunctionSignatureBuilder {
                            args: vec![],
                            return_value: Type::PtrToStruct {
                                id: TEST_STRUCT_ID.clone(),
                                offset: 0.into(),
                                descriptor: TEST_STRUCT_DESCRIPTOR.clone(),
                            },
                            invalidate_array_bounds: false,
                        }
                        .build(),
                    },
                    EbpfHelperImpl::<TestEbpfProgramContext>(get_test_struct),
                ),
                (
                    HelperDefinition {
                        index: 203,
                        name: "alloc_test_struct",
                        signature: FunctionSignatureBuilder {
                            args: vec![],
                            return_value: Type::NullOrParameter(Box::new(
                                Type::ReleasableParameter {
                                    id: MALLOC_ID.clone(),
                                    inner: Box::new(Type::PtrToStruct {
                                        id: TEST_STRUCT_ID.clone(),
                                        offset: 0.into(),
                                        descriptor: TEST_STRUCT_DESCRIPTOR.clone(),
                                    }),
                                },
                            )),
                            invalidate_array_bounds: false,
                        }
                        .build(),
                    },
                    EbpfHelperImpl::<TestEbpfProgramContext>(alloc_test_struct),
                ),
                (
                    HelperDefinition {
                        index: 204,
                        name: "cast_test_struct",
                        signature: FunctionSignatureBuilder {
                            args: vec![Type::StructParameter { id: TEST_STRUCT_ID.clone() }],
                            return_value: Type::NullOrParameter(Box::new(Type::ArgParameter {
                                arg_index: 0,
                            })),
                            invalidate_array_bounds: false,
                        }
                        .build(),
                    },
                    EbpfHelperImpl::<TestEbpfProgramContext>(cast_test_struct),
                ),
            ]
        });

    extern "C" fn gather_bytes(
        _context: &mut TestEbpfRunContext,
        a: BpfValue,
        b: BpfValue,
        c: BpfValue,
        d: BpfValue,
        e: BpfValue,
    ) -> BpfValue {
        let a = u64::from(a) & 0xff;
        let b = u64::from(b) & 0xff;
        let c = u64::from(c) & 0xff;
        let d = u64::from(d) & 0xff;
        let e = u64::from(e) & 0xff;
        BpfValue::from((a << 32) | (b << 24) | (c << 16) | (d << 8) | e)
    }

    extern "C" fn memfrob(
        _context: &mut TestEbpfRunContext,
        ptr: BpfValue,
        n: BpfValue,
        _: BpfValue,
        _: BpfValue,
        _: BpfValue,
    ) -> BpfValue {
        let n = n.as_usize();
        let slice = unsafe { std::slice::from_raw_parts_mut(ptr.as_ptr::<u8>(), n) };
        for c in slice.iter_mut() {
            *c ^= 42;
        }
        slice.as_mut_ptr().into()
    }

    extern "C" fn get_zero(
        _context: &mut TestEbpfRunContext,
        _: BpfValue,
        _: BpfValue,
        _: BpfValue,
        _: BpfValue,
        _: BpfValue,
    ) -> BpfValue {
        0.into()
    }

    extern "C" fn sqrti(
        _context: &mut TestEbpfRunContext,
        v: BpfValue,
        _: BpfValue,
        _: BpfValue,
        _: BpfValue,
        _: BpfValue,
    ) -> BpfValue {
        BpfValue::from((u64::from(v) as f64).sqrt() as u64)
    }

    extern "C" fn strcmp_ext(
        _context: &mut TestEbpfRunContext,
        s1: BpfValue,
        s2: BpfValue,
        _: BpfValue,
        _: BpfValue,
        _: BpfValue,
    ) -> BpfValue {
        let mut s1 = s1.as_ptr::<u8>();
        let mut s2 = s2.as_ptr::<u8>();
        loop {
            let c1 = unsafe { *s1 };
            let c2 = unsafe { *s2 };
            if c1 != c2 {
                if c2 > c1 {
                    return 1.into();
                } else {
                    return u64::MAX.into();
                }
            }
            if c1 == 0 {
                return 0.into();
            }
            s1 = unsafe { s1.offset(1) };
            s2 = unsafe { s2.offset(1) };
        }
    }

    extern "C" fn null_or(
        _context: &mut TestEbpfRunContext,
        s1: BpfValue,
        _: BpfValue,
        _: BpfValue,
        _: BpfValue,
        _: BpfValue,
    ) -> BpfValue {
        s1
    }

    extern "C" fn read_only(
        _context: &mut TestEbpfRunContext,
        s1: BpfValue,
        _: BpfValue,
        _: BpfValue,
        _: BpfValue,
        _: BpfValue,
    ) -> BpfValue {
        let s1 = s1.as_ptr::<u64>();
        let v1 = unsafe { *s1 };
        v1.into()
    }

    extern "C" fn write_only(
        _context: &mut TestEbpfRunContext,
        s1: BpfValue,
        s2: BpfValue,
        _: BpfValue,
        _: BpfValue,
        _: BpfValue,
    ) -> BpfValue {
        let s1 = s1.as_ptr::<u64>();
        unsafe { *s1 = s2.into() };
        0.into()
    }

    extern "C" fn malloc(
        _context: &mut TestEbpfRunContext,
        size: BpfValue,
        _: BpfValue,
        _: BpfValue,
        _: BpfValue,
        _: BpfValue,
    ) -> BpfValue {
        unsafe { libc::malloc(usize::from(size) as libc::size_t) }.into()
    }

    extern "C" fn free(
        _context: &mut TestEbpfRunContext,
        ptr: BpfValue,
        _: BpfValue,
        _: BpfValue,
        _: BpfValue,
        _: BpfValue,
    ) -> BpfValue {
        unsafe { libc::free(usize::from(ptr) as *mut libc::c_void) };
        0.into()
    }

    extern "C" fn map_lookup_value(
        context: &mut TestEbpfRunContext,
        _map: BpfValue,
        _key: BpfValue,
        _: BpfValue,
        _: BpfValue,
        _: BpfValue,
    ) -> BpfValue {
        (context.map_value.as_mut_ptr() as u64).into()
    }

    extern "C" fn get_test_struct(
        context: &mut TestEbpfRunContext,
        _: BpfValue,
        _: BpfValue,
        _: BpfValue,
        _: BpfValue,
        _: BpfValue,
    ) -> BpfValue {
        (std::ptr::from_mut(&mut context.test_struct) as u64).into()
    }

    extern "C" fn alloc_test_struct(
        _context: &mut TestEbpfRunContext,
        _: BpfValue,
        _: BpfValue,
        _: BpfValue,
        _: BpfValue,
        _: BpfValue,
    ) -> BpfValue {
        // SAFETY: `calloc` has no preconditions. It may return null, which the `NullOrParameter`
        // return type of this helper forces programs to check before using the result.
        unsafe { libc::calloc(1, std::mem::size_of::<TestStruct>()) }.into()
    }

    extern "C" fn cast_test_struct(
        _context: &mut TestEbpfRunContext,
        arg1: BpfValue,
        _: BpfValue,
        _: BpfValue,
        _: BpfValue,
        _: BpfValue,
    ) -> BpfValue {
        arg1
    }

    struct TestData {
        content: &'static str,
        check_error_message: bool,
    }

    macro_rules! ubpf_test_data {
        ($file_name:tt) => {
            TestData {
                content: include_str!(concat!(
                    "../../../../../third_party/ubpf/src/tests/",
                    $file_name
                )),
                // Upstream uBPF test files expect uBPF-specific error strings.
                check_error_message: false,
            }
        };
    }

    macro_rules! local_test_data {
        ($file_name:tt) => {
            TestData {
                content: include_str!(concat!("tests/", $file_name)),
                check_error_message: true,
            }
        };
    }

    #[test_case(ubpf_test_data!("add64.data"))]
    #[test_case(ubpf_test_data!("add.data"))]
    #[test_case(ubpf_test_data!("alu64-arith.data"))]
    #[test_case(ubpf_test_data!("alu64-bit.data"))]
    #[test_case(ubpf_test_data!("alu64.data"))]
    #[test_case(ubpf_test_data!("alu-arith.data"))]
    #[test_case(ubpf_test_data!("alu-bit.data"))]
    #[test_case(ubpf_test_data!("alu.data"))]
    #[test_case(ubpf_test_data!("arsh32-high-shift.data"))]
    #[test_case(ubpf_test_data!("arsh64.data"))]
    #[test_case(ubpf_test_data!("arsh.data"))]
    #[test_case(ubpf_test_data!("arsh-reg.data"))]
    #[test_case(ubpf_test_data!("be16.data"))]
    #[test_case(ubpf_test_data!("be16-high.data"))]
    #[test_case(ubpf_test_data!("be32.data"))]
    #[test_case(ubpf_test_data!("be32-high.data"))]
    #[test_case(ubpf_test_data!("be64.data"))]
    #[test_case(ubpf_test_data!("call.data"))]
    #[test_case(ubpf_test_data!("call-memfrob.data"))]
    #[test_case(ubpf_test_data!("call-save.data"))]
    // `call_unwind.data` and `call_unwind_fail.data` are omitted because they test a
    // uBPF-specific unwind extension not present in Linux eBPF.
    #[test_case(ubpf_test_data!("div32-by-zero-reg.data"))]
    #[test_case(ubpf_test_data!("div32-high-divisor.data"))]
    #[test_case(ubpf_test_data!("div32-imm.data"))]
    #[test_case(ubpf_test_data!("div32-reg.data"))]
    // `div64-by-zero-imm.data` and `div-by-zero-imm.data` are omitted because uBPF executes
    // immediate division by zero at runtime, whereas the Linux verifier rejects it at load time.
    #[test_case(ubpf_test_data!("div64-by-zero-reg.data"))]
    #[test_case(ubpf_test_data!("div64-imm.data"))]
    #[test_case(ubpf_test_data!("div64-negative-imm.data"))]
    #[test_case(ubpf_test_data!("div64-negative-reg.data"))]
    #[test_case(ubpf_test_data!("div64-reg.data"))]
    #[test_case(ubpf_test_data!("div-by-zero-reg.data"))]
    #[test_case(ubpf_test_data!("early-exit.data"))]
    #[test_case(ubpf_test_data!("err-call-bad-imm.data"))]
    #[test_case(ubpf_test_data!("err-call-unreg.data"))]
    #[test_case(ubpf_test_data!("err-endian-size.data"))]
    #[test_case(ubpf_test_data!("err-incomplete-lddw2.data"))]
    #[test_case(ubpf_test_data!("err-incomplete-lddw.data"))]
    #[test_case(ubpf_test_data!("err-infinite-loop.data"))]
    #[test_case(ubpf_test_data!("err-invalid-reg-dst.data"))]
    #[test_case(ubpf_test_data!("err-invalid-reg-src.data"))]
    #[test_case(ubpf_test_data!("err-jmp-lddw.data"))]
    #[test_case(ubpf_test_data!("err-jmp-out.data"))]
    #[test_case(ubpf_test_data!("err-lddw-invalid-src.data"))]
    #[test_case(ubpf_test_data!("err-stack-oob.data"))]
    #[test_case(ubpf_test_data!("err-too-many-instructions.data"))]
    #[test_case(ubpf_test_data!("err-unknown-opcode.data"))]
    #[test_case(ubpf_test_data!("exit.data"))]
    #[test_case(ubpf_test_data!("exit-not-last.data"))]
    #[test_case(ubpf_test_data!("ja.data"))]
    #[test_case(ubpf_test_data!("jeq-imm.data"))]
    #[test_case(ubpf_test_data!("jeq-reg.data"))]
    #[test_case(ubpf_test_data!("jge-imm.data"))]
    #[test_case(ubpf_test_data!("jgt-imm.data"))]
    #[test_case(ubpf_test_data!("jgt-reg.data"))]
    #[test_case(ubpf_test_data!("jit-bounce.data"))]
    #[test_case(ubpf_test_data!("jle-imm.data"))]
    #[test_case(ubpf_test_data!("jle-reg.data"))]
    #[test_case(ubpf_test_data!("jlt-imm.data"))]
    #[test_case(ubpf_test_data!("jlt-reg.data"))]
    #[test_case(ubpf_test_data!("jmp.data"))]
    #[test_case(ubpf_test_data!("jne-reg.data"))]
    #[test_case(ubpf_test_data!("jset-imm.data"))]
    #[test_case(ubpf_test_data!("jset-reg.data"))]
    #[test_case(ubpf_test_data!("jsge-imm.data"))]
    #[test_case(ubpf_test_data!("jsge-reg.data"))]
    #[test_case(ubpf_test_data!("jsgt-imm.data"))]
    #[test_case(ubpf_test_data!("jsgt-reg.data"))]
    #[test_case(ubpf_test_data!("jsle-imm.data"))]
    #[test_case(ubpf_test_data!("jsle-reg.data"))]
    #[test_case(ubpf_test_data!("jslt-imm.data"))]
    #[test_case(ubpf_test_data!("jslt-reg.data"))]
    #[test_case(ubpf_test_data!("lddw2.data"))]
    #[test_case(ubpf_test_data!("lddw.data"))]
    #[test_case(ubpf_test_data!("ldxb-all.data"))]
    #[test_case(ubpf_test_data!("ldxb.data"))]
    #[test_case(ubpf_test_data!("ldx.data"))]
    #[test_case(ubpf_test_data!("ldxdw.data"))]
    #[test_case(ubpf_test_data!("ldxh-all2.data"))]
    #[test_case(ubpf_test_data!("ldxh-all.data"))]
    #[test_case(ubpf_test_data!("ldxh.data"))]
    #[test_case(ubpf_test_data!("ldxh-same-reg.data"))]
    #[test_case(ubpf_test_data!("ldxw-all.data"))]
    #[test_case(ubpf_test_data!("ldxw.data"))]
    #[test_case(ubpf_test_data!("le16.data"))]
    #[test_case(ubpf_test_data!("le32.data"))]
    #[test_case(ubpf_test_data!("le64.data"))]
    #[test_case(ubpf_test_data!("lsh-reg.data"))]
    #[test_case(ubpf_test_data!("mem-len.data"))]
    #[test_case(ubpf_test_data!("mod32.data"))]
    // `mod64-by-zero-imm.data` and `mod-by-zero-imm.data` are omitted because uBPF executes
    // immediate modulo by zero at runtime, whereas the Linux verifier rejects it at load time.
    #[test_case(ubpf_test_data!("mod64-by-zero-reg.data"))]
    #[test_case(ubpf_test_data!("mod64.data"))]
    #[test_case(ubpf_test_data!("mod-by-zero-reg.data"))]
    #[test_case(ubpf_test_data!("mod.data"))]
    #[test_case(ubpf_test_data!("mov64-sign-extend.data"))]
    #[test_case(ubpf_test_data!("mov.data"))]
    #[test_case(ubpf_test_data!("mul32-imm.data"))]
    #[test_case(ubpf_test_data!("mul32-reg.data"))]
    #[test_case(ubpf_test_data!("mul32-reg-overflow.data"))]
    #[test_case(ubpf_test_data!("mul64-imm.data"))]
    #[test_case(ubpf_test_data!("mul64-reg.data"))]
    #[test_case(ubpf_test_data!("mul-loop.data"))]
    // `mul-loop-memory-iterations.data` is omitted because it loops on a counter loaded from
    // memory, which the static verifier rejects as a potentially unbounded loop.
    #[test_case(ubpf_test_data!("neg64.data"))]
    #[test_case(ubpf_test_data!("neg.data"))]
    #[test_case(ubpf_test_data!("prime.data"))]
    // `reload.data` and `unload_reload.data` are omitted because they test uBPF's C VM
    // reload API rather than eBPF program verification or execution.
    #[test_case(ubpf_test_data!("rsh32.data"))]
    #[test_case(ubpf_test_data!("rsh-reg.data"))]
    #[test_case(ubpf_test_data!("stack2.data"))]
    #[test_case(ubpf_test_data!("stack3.data"))]
    #[test_case(ubpf_test_data!("stack.data"))]
    #[test_case(ubpf_test_data!("stb.data"))]
    #[test_case(ubpf_test_data!("st.data"))]
    #[test_case(ubpf_test_data!("stdw.data"))]
    #[test_case(ubpf_test_data!("sth.data"))]
    #[test_case(ubpf_test_data!("string-stack.data"))]
    #[test_case(ubpf_test_data!("stw.data"))]
    #[test_case(ubpf_test_data!("stxb-all2.data"))]
    #[test_case(ubpf_test_data!("stxb-all.data"))]
    #[test_case(ubpf_test_data!("stxb-chain.data"))]
    #[test_case(ubpf_test_data!("stxb.data"))]
    #[test_case(ubpf_test_data!("stx.data"))]
    #[test_case(ubpf_test_data!("stxdw.data"))]
    #[test_case(ubpf_test_data!("stxh.data"))]
    #[test_case(ubpf_test_data!("stxw.data"))]
    #[test_case(ubpf_test_data!("subnet.data"))]
    #[test_case(local_test_data!("access_with_check.data"))]
    #[test_case(local_test_data!("any_parameter_scalar.data"))]
    #[test_case(local_test_data!("arg_parameter_non_releasable.data"))]
    #[test_case(local_test_data!("arg_parameter_release_alias.data"))]
    #[test_case(local_test_data!("arg_parameter_valid.data"))]
    #[test_case(local_test_data!("ashr_fully_unknown_u64_stays_unbounded.data"))]
    #[test_case(local_test_data!("atomic_aligned.data"))]
    #[test_case(local_test_data!("bounded_loop_counter_access.data"))]
    #[test_case(local_test_data!("context_parameter.data"))]
    #[test_case(local_test_data!("datadep_call_oob.data"))]
    #[test_case(local_test_data!("datadep_store_oob.data"))]
    #[test_case(local_test_data!("diamond_branching_pruned.data"))]
    #[test_case(local_test_data!("branch_ptr_gt_zero_prunes_live.data"))]
    #[test_case(local_test_data!("branch_ptr_jsgt_zero_keeps_live.data"))]
    #[test_case(local_test_data!("branch_zero_jgt_ptr_prunes_live.data"))]
    #[test_case(local_test_data!("cmpxchg_both_outcomes.data"))]
    #[test_case(local_test_data!("cmpxchg_prune_point.data"))]
    #[test_case(local_test_data!("compare_with_r10.data"))]
    #[test_case(local_test_data!("div_by_range_with_zero.data"))]
    #[test_case(local_test_data!("err_any_parameter_partial_uninitialized.data"))]
    #[test_case(local_test_data!("err_any_parameter_ptr_leak.data"))]
    #[test_case(local_test_data!("err_any_parameter_uninitialized.data"))]
    #[test_case(local_test_data!("err_any_parameter_use_after_free.data"))]
    #[test_case(local_test_data!("err_arg_parameter_alias_double_free.data"))]
    #[test_case(local_test_data!("err_arg_parameter_alias_use_after_free.data"))]
    #[test_case(local_test_data!("err_arg_parameter_double_free.data"))]
    #[test_case(local_test_data!("err_arg_parameter_free_non_releasable.data"))]
    #[test_case(local_test_data!("err_arg_parameter_leak_on_null.data"))]
    #[test_case(local_test_data!("err_arg_parameter_use_after_free.data"))]
    #[test_case(local_test_data!("err_arg_parameter_use_after_free_null_check.data"))]
    #[test_case(local_test_data!("err_atomic_misaligned32.data"))]
    #[test_case(local_test_data!("err_atomic_misaligned64.data"))]
    #[test_case(local_test_data!("err_atomic_misaligned_stack.data"))]
    #[test_case(local_test_data!("err_atomic_not_map_value.data"))]
    #[test_case(local_test_data!("err_atomic_spilled_ptr_stack.data"))]
    #[test_case(local_test_data!("err_atomic_variable_offset.data"))]
    #[test_case(local_test_data!("err_atomic_xchg_non_scalar_src.data"))]
    #[test_case(local_test_data!("err_bounded_loop_oob_last_iteration.data"))]
    #[test_case(local_test_data!("err_cmpxchg_both_outcomes.data"))]
    #[test_case(local_test_data!("err_cmpxchg_uninit_src_stack.data"))]
    #[test_case(local_test_data!("err_context_parameter.data"))]
    #[test_case(local_test_data!("err_context_parameter_releasable_alias.data"))]
    #[test_case(local_test_data!("err_infinite_loop_counter.data"))]
    #[test_case(local_test_data!("err_infinite_loop_same_state.data"))]
    #[test_case(local_test_data!("err_jump_before_pc_zero.data"))]
    #[test_case(local_test_data!("err_lddw_punning.data"))]
    #[test_case(local_test_data!("err_loop_jmp_seq_limit.data"))]
    #[test_case(local_test_data!("err_loop_path_depth_limit.data"))]
    #[test_case(local_test_data!("err_map_ptr_jeq_zero_dce.data"))]
    #[test_case(local_test_data!("err_mem_load_u64_max_wraparound.data"))]
    #[test_case(local_test_data!("err_memory_id_collision.data"))]
    #[test_case(local_test_data!("err_mixed_struct_and_mem_store.data"))]
    #[test_case(local_test_data!("err_mixed_struct_and_stack_load.data"))]
    #[test_case(local_test_data!("err_offset_overflow.data"))]
    #[test_case(local_test_data!("err_packet_load_exit_path_prune.data"))]
    #[test_case(local_test_data!("err_packet_load_ind_offset.data"))]
    #[test_case(local_test_data!("err_packet_load_infinite_loop.data"))]
    #[test_case(local_test_data!("err_packet_load_r0_dep.data"))]
    #[test_case(local_test_data!("err_packet_load_scalar_src.data"))]
    #[test_case(local_test_data!("err_packet_oob.data"))]
    #[test_case(local_test_data!("err_prune_atomic_map_ptr_leak.data"))]
    #[test_case(local_test_data!("err_prune_call_map_value_ptr_leak.data"))]
    #[test_case(local_test_data!("err_prune_call_null_or_stack_uninit.data"))]
    #[test_case(local_test_data!("err_prune_dead_stack_atomic.data"))]
    #[test_case(local_test_data!("err_prune_dead_stack_load.data"))]
    #[test_case(local_test_data!("err_prune_partial_non_scalar_stack_store.data"))]
    #[test_case(local_test_data!("err_prune_partial_stack_store.data"))]
    #[test_case(local_test_data!("err_prune_partial_stack_store_src_dep.data"))]
    #[test_case(local_test_data!("err_prune_point_dependency_chain.data"))]
    #[test_case(local_test_data!("err_prune_stack_store_dst_reg.data"))]
    #[test_case(local_test_data!("err_prune_uninit_partial_stack_store.data"))]
    #[test_case(local_test_data!("err_ptr_jset_null_or.data"))]
    #[test_case(local_test_data!("err_ptr_jset_pkt_end.data"))]
    #[test_case(local_test_data!("err_ptr_jset_same_region.data"))]
    #[test_case(local_test_data!("err_ptr_jset_zero.data"))]
    #[test_case(local_test_data!("err_ptr_to_array_negative_offset.data"))]
    #[test_case(local_test_data!("err_ptr_wrap_jgt_dce.data"))]
    #[test_case(local_test_data!("err_read_only_helper.data"))]
    #[test_case(local_test_data!("err_signed_ptr_jsgt_fold.data"))]
    #[test_case(local_test_data!("err_unchecked_malloc_leak.data"))]
    #[test_case(local_test_data!("err_unreachable_lddw_invalid_map.data"))]
    #[test_case(local_test_data!("err_unreachable_lddw_map_fd.data"))]
    #[test_case(local_test_data!("err_unreachable_pseudo_call.data"))]
    #[test_case(local_test_data!("err_write_r10.data"))]
    #[test_case(local_test_data!("exponential_verification.data"))]
    #[test_case(local_test_data!("forget_release.data"))]
    #[test_case(local_test_data!("forget_release_multiple.data"))]
    #[test_case(local_test_data!("jeq32_disjoint_known_bits.data"))]
    #[test_case(local_test_data!("jeq64_disjoint_known_bits.data"))]
    #[test_case(local_test_data!("jeq64_known_bits_above_umax.data"))]
    #[test_case(local_test_data!("jump_to_pc_zero.data"))]
    #[test_case(local_test_data!("malloc_double_free.data"))]
    #[test_case(local_test_data!("malloc_multiple_use_free.data"))]
    #[test_case(local_test_data!("malloc_null_check_jeq.data"))]
    #[test_case(local_test_data!("malloc_null_check_jgt_jle.data"))]
    #[test_case(local_test_data!("malloc_use_free.data"))]
    #[test_case(local_test_data!("map_read_only_allowed.data"))]
    #[test_case(local_test_data!("map_read_only_prohibited.data"))]
    #[test_case(local_test_data!("map_type_allowed.data"))]
    #[test_case(local_test_data!("map_type_prohibited.data"))]
    #[test_case(local_test_data!("mem_oob_underflow.data"))]
    #[test_case(local_test_data!("min_max_known.data"))]
    #[test_case(local_test_data!("null_checks_multiple.data"))]
    #[test_case(local_test_data!("null_checks_propagated.data"))]
    #[test_case(local_test_data!("packet_access.data"))]
    #[test_case(local_test_data!("packet_load_prune.data"))]
    #[test_case(local_test_data!("ptr_sub_ptr_offset.data"))]
    #[test_case(local_test_data!("ptr_to_end_array_eq_symmetric.data"))]
    #[test_case(local_test_data!("range_narrowing_with_conditional_jump.data"))]
    #[test_case(local_test_data!("read_only_helper.data"))]
    #[test_case(local_test_data!("releasable_compare.data"))]
    #[test_case(local_test_data!("releasable_compare_variable_offset.data"))]
    #[test_case(local_test_data!("releasable_free_offset.data"))]
    #[test_case(local_test_data!("releasable_sub_ptrs.data"))]
    #[test_case(local_test_data!("releasable_use_after_free_compare.data"))]
    #[test_case(local_test_data!("releasable_use_after_free_helper.data"))]
    #[test_case(local_test_data!("releasable_use_after_free_offset.data"))]
    #[test_case(local_test_data!("releasable_use_after_free_offset_helper.data"))]
    #[test_case(local_test_data!("repro_bpf_mod_mismatch.data"))]
    #[test_case(local_test_data!("scalar_sub_ptr_alu32_offset.data"))]
    #[test_case(local_test_data!("scalar_sub_ptr_and_zero.data"))]
    #[test_case(local_test_data!("scalar_sub_ptr_mask.data"))]
    #[test_case(local_test_data!("scalar_sub_ptr_offset.data"))]
    #[test_case(local_test_data!("scalar_sub_ptr_or_all.data"))]
    #[test_case(local_test_data!("scalar_sub_ptr_rsh_offset.data"))]
    #[test_case(local_test_data!("shifts.data"))]
    #[test_case(local_test_data!("stack_access.data"))]
    #[test_case(local_test_data!("stack_boundary_valid.data"))]
    #[test_case(local_test_data!("stack_oob_off_by_one.data"))]
    #[test_case(local_test_data!("subtract_distinct_pointers.data"))]
    #[test_case(local_test_data!("write_only_helper.data"))]
    fn test_ebpf_conformance(test_data: TestData) {
        let mut test_case = TestCase::parse(test_data.content);
        let Some(expected) = test_case.expected.take() else {
            // Special case that only tests the assembler.
            assert!(test_case.has_asm_and_raw, "missing `-- result` or `-- error` section");
            return;
        };

        let mut jit_memory = test_case.memory.clone();

        let test_memory = TestBuffer::new(&mut test_case.memory);
        let args = vec![test_memory.get_value_type(), Type::from(test_memory.size as u64)];
        let packet_type = test_case.memory.is_some().then_some(test_memory.get_value_type());
        let helpers: HashMap<u32, &'static HelperDefinition> =
            HELPER_DEFS.iter().map(|(def, _)| (def.index, def)).collect();

        let maps = vec![
            MapSchema {
                map_type: linux_uapi::bpf_map_type_BPF_MAP_TYPE_SK_STORAGE,
                key_size: 4,
                value_size: 4,
                max_entries: 0,
                flags: MapFlags::NoPrealloc,
            },
            MapSchema {
                map_type: linux_uapi::bpf_map_type_BPF_MAP_TYPE_ARRAY,
                key_size: 4,
                value_size: 4,
                max_entries: 1,
                flags: MapFlags::ProgReadOnly,
            },
            MapSchema {
                map_type: linux_uapi::bpf_map_type_BPF_MAP_TYPE_ARRAY,
                key_size: 4,
                value_size: TEST_MAP_VALUE_SIZE as u32,
                max_entries: 1,
                flags: MapFlags::empty(),
            },
        ];
        assert_eq!(maps[TEST_MAP_INDEX_WITH_VALUE].value_size as usize, TEST_MAP_VALUE_SIZE);

        let verified_program = verify_program(
            test_case.code,
            CallingContext { maps, helpers, args, packet_type, allow_ptr_leaks: false },
            &mut NullVerifierLogger,
        );

        let value = match expected {
            Expected::Result(value) => value,
            Expected::Error(expected_error) => {
                let err = verified_program.expect_err("program must be rejected by verifier");
                if test_data.check_error_message {
                    assert_eq!(err.to_string(), expected_error);
                }
                return;
            }
        };

        let verified_program = verified_program.expect("program must be loadable");
        let make_maps = || {
            verified_program
                .maps()
                .iter()
                .map(|schema| TestMap { schema: *schema })
                .collect::<Vec<_>>()
        };
        let run_program =
            |program: &crate::EbpfProgram<TestEbpfProgramContext, crate::DynamicTypeChecker>,
             buffer: TestBuffer| {
                let data = if buffer.ptr.is_null() {
                    std::ptr::NonNull::<u8>::dangling().as_ptr() as u64
                } else {
                    buffer.ptr as u64
                };
                let data_end = data.wrapping_add(buffer.size as u64);
                let mut context = TestEbpfRunContext {
                    buffer_size: buffer.size,
                    map_value: Default::default(),
                    test_struct: TestStruct { data, data_end, mutable_field: 0, _padding: 0 },
                };
                let result = program.run_with_2_arguments(&mut context, buffer, buffer.size);
                (result, context.map_value, context.test_struct.mutable_field)
            };

        let program =
            link_program_dynamic::<TestEbpfProgramContext>(&verified_program, make_maps())
                .expect("failed to link a test program");
        let (result, map_value, mutable_field) = run_program(&program, test_memory);
        assert_eq!(result, value);

        if crate::jit::IS_SUPPORTED {
            let jit_test_memory = TestBuffer::new(&mut jit_memory);
            let jit_program = crate::program::test::link_program_jit_for_test::<
                TestEbpfProgramContext,
                crate::DynamicTypeChecker,
            >(&verified_program, make_maps())
            .expect("failed to JIT-link test program");

            let (jit_result, jit_map_value, jit_mutable_field) =
                run_program(&jit_program, jit_test_memory);
            assert_eq!(jit_result, value);
            assert_eq!(jit_map_value, map_value);
            assert_eq!(jit_mutable_field, mutable_field);
            assert_eq!(jit_memory, test_case.memory);
        }
    }
}
