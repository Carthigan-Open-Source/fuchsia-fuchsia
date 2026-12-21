// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::mm::PAGE_SIZE;
use crate::vfs::{FsStr, FsString};
use smallvec::SmallVec;
use starnix_types::user_buffer::{UserBuffer, UserBuffers};
use starnix_uapi::errors::Errno;
use starnix_uapi::user_address::{UserAddress, UserCString, UserRef};
use starnix_uapi::user_value::UserValue;
use starnix_uapi::{PATH_MAX, UIO_MAXIOV, errno, error, uapi};
use std::ffi::CStr;
use std::mem::MaybeUninit;
use usercopy::slice_to_maybe_uninit_mut;
use zerocopy::{FromBytes, Immutable, IntoBytes};

pub type IOVecPtr = UserRef<uapi::iovec>;

pub trait MemoryAccessor {
    /// Reads exactly `bytes.len()` bytes of memory from `addr` into `bytes`.
    ///
    /// In case of success, the number of bytes read will always be `bytes.len()`.
    ///
    /// Consider using `MemoryAccessorExt::read_memory_to_*` methods if you do not require control
    /// over the allocation.
    fn read_memory<'a>(
        &self,
        addr: UserAddress,
        bytes: &'a mut [MaybeUninit<u8>],
    ) -> Result<&'a mut [u8], Errno>;

    /// Reads bytes starting at `addr`, continuing until either a null byte is read, `bytes.len()`
    /// bytes have been read or no more bytes can be read from the target.
    ///
    /// This is used, for example, to read null-terminated strings where the exact length is not
    /// known, only the maximum length is.
    ///
    /// Returns the bytes that have been read to on success.
    fn read_memory_partial_until_null_byte<'a>(
        &self,
        addr: UserAddress,
        bytes: &'a mut [MaybeUninit<u8>],
    ) -> Result<&'a mut [u8], Errno>;

    /// Reads bytes starting at `addr`, continuing until either `bytes.len()` bytes have been read
    /// or no more bytes can be read from the target.
    ///
    /// This is used, for example, to read null-terminated strings where the exact length is not
    /// known, only the maximum length is.
    ///
    /// Consider using `MemoryAccessorExt::read_memory_partial_to_*` methods if you do not require
    /// control over the allocation.
    fn read_memory_partial<'a>(
        &self,
        addr: UserAddress,
        bytes: &'a mut [MaybeUninit<u8>],
    ) -> Result<&'a mut [u8], Errno>;

    /// Writes the provided bytes to `addr`.
    ///
    /// In case of success, the number of bytes written will always be `bytes.len()`.
    ///
    /// # Parameters
    /// - `addr`: The address to write to.
    /// - `bytes`: The bytes to write from.
    fn write_memory(&self, addr: UserAddress, bytes: &[u8]) -> Result<usize, Errno>;

    /// Writes bytes starting at `addr`, continuing until either `bytes.len()` bytes have been
    /// written or no more bytes can be written.
    ///
    /// # Parameters
    /// - `addr`: The address to write to.
    /// - `bytes`: The bytes to write from.
    fn write_memory_partial(&self, addr: UserAddress, bytes: &[u8]) -> Result<usize, Errno>;

    /// Writes zeros starting at `addr` and continuing for `length` bytes.
    ///
    /// Returns the number of bytes that were zeroed.
    fn zero(&self, addr: UserAddress, length: usize) -> Result<usize, Errno>;
}

/// Whether user-space memory is being accessed for reading or writing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MappingAccess {
    ForReading,
    ForWriting,
}

pub trait TaskMemoryAccessor: MemoryAccessor {
    /// Returns the maximum valid address for this memory accessor.
    fn maximum_valid_address(&self) -> Option<UserAddress>;

    /// Ensures that any mappings in `buffers` are mapped in the user VMAR with the permissions
    /// needed for `access`.
    fn ensure_buffers_mapped_in_user_vmar(
        &self,
        buffers: &[UserBuffer],
        access: MappingAccess,
    ) -> Result<(), Errno>;
}

// TODO(https://fxbug.dev/42079727): replace this with MaybeUninit::as_bytes_mut.
#[inline]
fn object_as_mut_bytes<T: FromBytes + Sized>(
    object: &mut MaybeUninit<T>,
) -> &mut [MaybeUninit<u8>] {
    // SAFETY: T is FromBytes, which means that any bit pattern is valid. Interpreting
    // MaybeUninit<T> as [MaybeUninit<u8>] is safe because T's alignment requirements
    // are larger than u8.
    unsafe {
        std::slice::from_raw_parts_mut(
            object.as_mut_ptr() as *mut MaybeUninit<u8>,
            std::mem::size_of::<T>(),
        )
    }
}

// TODO(https://fxbug.dev/42079727): replace this with MaybeUninit::slice_as_bytes_mut.
#[inline]
fn slice_as_mut_bytes<T: FromBytes + Sized>(
    slice: &mut [MaybeUninit<T>],
) -> &mut [MaybeUninit<u8>] {
    // SAFETY: T is FromBytes, which means that any bit pattern is valid. Interpreting T as u8
    // is safe because T's alignment requirements are larger than u8.
    unsafe {
        std::slice::from_raw_parts_mut(
            slice.as_mut_ptr() as *mut MaybeUninit<u8>,
            slice.len() * std::mem::size_of::<T>(),
        )
    }
}

/// Holds the number of _elements_ read by the callback to [`read_to_vec`].
///
/// Used to make it clear to callers that the callback should return the number
/// of elements read and not the number of bytes read.
pub struct NumberOfElementsRead(pub usize);

/// Performs a read into a `Vec` using the provided read function.
///
/// The read function returns the number of elements of type `T` read. Returns `ENOMEM` if
/// reserving capacity for `max_len` elements fails.
///
/// # Safety
///
/// The read function must only return `Ok(n)` if `n` holds the number of elements of type `T`
/// read starting from the beginning of the slice.
#[inline]
pub unsafe fn read_to_vec<T: FromBytes, E: From<Errno>>(
    max_len: usize,
    read_fn: impl FnOnce(&mut [MaybeUninit<T>]) -> Result<NumberOfElementsRead, E>,
) -> Result<Vec<T>, E> {
    let mut buffer = Vec::new();
    buffer.try_reserve_exact(max_len).map_err(|_| errno!(ENOMEM).into())?;
    // We can't just pass `spare_capacity_mut` because `Vec::try_reserve_exact`
    // returns a `Vec` with _at least_ the requested capacity.
    let NumberOfElementsRead(read_elements) = read_fn(&mut buffer.spare_capacity_mut()[..max_len])?;
    debug_assert!(read_elements <= max_len, "read_elements={read_elements}, max_len={max_len}");
    // SAFETY: The new length is equal to the number of elements successfully
    // initialized (since `read_fn` returned successfully).
    unsafe { buffer.set_len(read_elements) }
    Ok(buffer)
}

/// Performs a read into an array using the provided read function.
///
//
/// The read function returns `Ok(())` if the buffer was fully read to.
///
/// # Safety
///
/// The read function must only return `Ok(())` if all the bytes were read to.
#[inline]
pub unsafe fn read_to_array<T: FromBytes, E, const N: usize>(
    read_fn: impl FnOnce(&mut [MaybeUninit<T>]) -> Result<(), E>,
) -> Result<[T; N], E> {
    // TODO(https://fxbug.dev/129314): replace with MaybeUninit::uninit_array.
    let buffer: MaybeUninit<[MaybeUninit<T>; N]> = MaybeUninit::uninit();
    // SAFETY: We are converting from an uninitialized array to an array
    // of uninitialized elements which is the same. See
    // https://doc.rust-lang.org/std/mem/union.MaybeUninit.html#initializing-an-array-element-by-element.
    let mut buffer = unsafe { buffer.assume_init() };
    read_fn(&mut buffer)?;
    // SAFETY: This is safe because we have initialized all the elements in
    // the array (since `read_fn` returned successfully).
    //
    // TODO(https://fxbug.deb/129309): replace with MaybeUninit::array_assume_init.
    let buffer = buffer.map(|a| unsafe { a.assume_init() });
    Ok(buffer)
}

/// Performs a read into an object using the provided read function.
///
/// The read function returns `Ok(())` if the buffer was fully read to.
///
/// # Safety
///
/// The read function must only return `Ok(())` if all the bytes were read to.
#[inline]
pub unsafe fn read_to_object_as_bytes<T: FromBytes, E>(
    read_fn: impl FnOnce(&mut [MaybeUninit<u8>]) -> Result<(), E>,
) -> Result<T, E> {
    // Over-align the object to 8 bytes (a `T` with a larger alignment keeps it), the size of the
    // words that `hermetic_copy` copies. When the user address is also 8-byte aligned, as it
    // typically is for objects read from user memory, this lets every word access be aligned on
    // both sides: arm64 aligns the user pointer and accesses the kernel buffer as is, and x64 and
    // riscv64 only use their word loop when both pointers have the same alignment. A larger
    // alignment would not change any access, since aligned 8-byte accesses never straddle a cache
    // line.
    #[repr(C, align(8))]
    struct Aligned<T>(MaybeUninit<T>);
    let mut object = Aligned(MaybeUninit::uninit());
    read_fn(object_as_mut_bytes(&mut object.0))?;
    // SAFETY: The call to `read_fn` succeeded so we know that `object`
    // has been initialized.
    let object = unsafe { object.0.assume_init() };
    Ok(object)
}

pub trait MemoryAccessorExt: MemoryAccessor {
    /// Reads exactly `bytes.len()` bytes of memory from `addr` into `bytes`.
    ///
    /// In case of success, the number of bytes read will always be `bytes.len()`.
    ///
    /// Consider using `MemoryAccessorExt::read_memory_to_*` methods if you do not require control
    /// over the allocation.
    fn read_memory_to_slice(&self, addr: UserAddress, bytes: &mut [u8]) -> Result<(), Errno> {
        let bytes_len = bytes.len();
        self.read_memory(addr, slice_to_maybe_uninit_mut(bytes))
            .map(|bytes_read| debug_assert_eq!(bytes_read.len(), bytes_len))
    }

    /// Read exactly `len` bytes of memory, returning them as a a Vec.
    fn read_memory_to_vec(&self, addr: UserAddress, len: usize) -> Result<Vec<u8>, Errno> {
        // SAFETY: `self.read_memory` only returns `Ok` if all bytes were read to.
        unsafe {
            read_to_vec::<u8, _>(len, |buf| {
                self.read_memory(addr, buf).map(|bytes_read| {
                    debug_assert_eq!(bytes_read.len(), len);
                    NumberOfElementsRead(len)
                })
            })
        }
    }

    /// Read up to `max_len` bytes from `addr`, returning them as a Vec.
    fn read_memory_partial_to_vec(
        &self,
        addr: UserAddress,
        max_len: usize,
    ) -> Result<Vec<u8>, Errno> {
        // SAFETY: `self.read_memory_partial` returns the bytes read.
        unsafe {
            read_to_vec::<u8, _>(max_len, |buf| {
                self.read_memory_partial(addr, buf)
                    .map(|bytes_read| NumberOfElementsRead(bytes_read.len()))
            })
        }
    }

    /// Read exactly `N` bytes from `addr`, returning them as an array.
    fn read_memory_to_array<const N: usize>(&self, addr: UserAddress) -> Result<[u8; N], Errno> {
        // SAFETY: `self.read_memory` only returns `Ok` if all bytes were read to.
        unsafe {
            read_to_array(|buf| {
                self.read_memory(addr, buf).map(|bytes_read| debug_assert_eq!(bytes_read.len(), N))
            })
        }
    }

    /// Read the contents of `buffer`, returning them as a Vec.
    fn read_buffer(&self, buffer: &UserBuffer) -> Result<Vec<u8>, Errno> {
        self.read_memory_to_vec(buffer.address, buffer.length)
    }

    /// Read an instance of T from `user`.
    fn read_object<T: FromBytes>(&self, user: UserRef<T>) -> Result<T, Errno> {
        // SAFETY: `self.read_memory` only returns `Ok` if all bytes were read to.
        unsafe {
            read_to_object_as_bytes(|buf| {
                self.read_memory(user.addr(), buf)
                    .map(|bytes_read| debug_assert_eq!(bytes_read.len(), std::mem::size_of::<T>()))
            })
        }
    }

    /// Reads the first `partial` bytes of an object, leaving any remainder 0-filled.
    ///
    /// This is used for reading size-versioned structures where the user can specify an older
    /// version of the structure with a smaller size.
    ///
    /// Returns EINVAL if the input size is larger than the object (assuming the input size is from
    /// the user who has specified something we don't support).
    fn read_object_partial<T: FromBytes>(
        &self,
        user: UserRef<T>,
        partial_size: usize,
    ) -> Result<T, Errno> {
        let full_size = std::mem::size_of::<T>();
        if partial_size > full_size {
            return error!(EINVAL);
        }

        // This implementation involves an extra memcpy compared to read_object but avoids unsafe
        // code. This isn't currently called very often.
        let mut object = MaybeUninit::uninit();
        let (to_read, to_zero) = object_as_mut_bytes(&mut object).split_at_mut(partial_size);
        self.read_memory(user.addr(), to_read)?;

        // Zero pad out to the correct size.
        to_zero.fill(MaybeUninit::new(0));

        // SAFETY: `T` implements `FromBytes` so any bit pattern is valid and all
        // bytes of `object` have been initialized.
        Ok(unsafe { object.assume_init() })
    }

    /// Read exactly `objects.len()` objects into `objects` from `user`.
    fn read_objects<'a, T: FromBytes>(
        &self,
        user: UserRef<T>,
        objects: &'a mut [MaybeUninit<T>],
    ) -> Result<&'a mut [T], Errno> {
        let objects_len = objects.len();
        self.read_memory(user.addr(), slice_as_mut_bytes(objects)).map(|bytes_read| {
            debug_assert_eq!(bytes_read.len(), objects_len * std::mem::size_of::<T>());
            // SAFETY: `T` implements `FromBytes` and all bytes have been initialized.
            unsafe {
                std::slice::from_raw_parts_mut(bytes_read.as_mut_ptr() as *mut T, objects_len)
            }
        })
    }

    /// Read exactly `objects.len()` objects into `objects` from `user`.
    fn read_objects_to_slice<T: FromBytes>(
        &self,
        user: UserRef<T>,
        objects: &mut [T],
    ) -> Result<(), Errno> {
        let objects_len = objects.len();
        self.read_objects(user, slice_to_maybe_uninit_mut(objects))
            .map(|objects_read| debug_assert_eq!(objects_read.len(), objects_len))
    }

    /// Read exactly `len` objects from `user`, returning them as a Vec.
    fn read_objects_to_vec<T: FromBytes>(
        &self,
        user: UserRef<T>,
        len: usize,
    ) -> Result<Vec<T>, Errno> {
        // SAFETY: `self.read_objects` only returns `Ok` if all bytes were read to.
        unsafe {
            read_to_vec::<T, _>(len, |buf| {
                self.read_objects(user, buf).map(|objects_read| {
                    debug_assert_eq!(objects_read.len(), len);
                    NumberOfElementsRead(len)
                })
            })
        }
    }

    /// Read exactly `len` objects from `user`, returning them as a SmallVec.
    fn read_objects_to_smallvec<T: Clone + FromBytes, const N: usize>(
        &self,
        user: UserRef<T>,
        len: usize,
    ) -> Result<SmallVec<[T; N]>, Errno> {
        if len > N {
            Ok(SmallVec::<[T; N]>::from_vec(self.read_objects_to_vec(user, len)?))
        } else {
            let mut buffer: [MaybeUninit<T>; N] = [const { MaybeUninit::uninit() }; N];

            self.read_objects(user, &mut buffer[..len])?;

            // TODO(https://github.com/rust-lang/rust/issues/96097) use MaybeUninit::transpose
            // SAFETY: MaybeUninit<[T; N]> and [MaybeUninit<T>; N] have the same layout.
            let buffer: MaybeUninit<[T; N]> = unsafe { std::mem::transmute_copy(&buffer) };

            // SAFETY: `read_objects` guarantees that the first `len` entries are initialized.
            Ok(unsafe { SmallVec::from_buf_and_len_unchecked(buffer, len) })
        }
    }

    /// Read exactly `N` objects from `user`, returning them as an array.
    fn read_objects_to_array<T: Copy + FromBytes, const N: usize>(
        &self,
        user: UserRef<T>,
    ) -> Result<[T; N], Errno> {
        // SAFETY: `self.read_objects` only returns `Ok` if all bytes were read to.
        unsafe {
            read_to_array(|buf| {
                self.read_objects(user, buf).map(|objects_read| {
                    debug_assert_eq!(objects_read.len(), N);
                })
            })
        }
    }

    /// Read exactly `iovec_count` `UserBuffer`s from `iovec_addr`.
    ///
    /// Fails if `iovec_count` is greater than `UIO_MAXIOV`.
    fn read_iovec<T: Copy + Eq + IntoBytes + FromBytes + Immutable + TryInto<usize>>(
        &self,
        iovec_addr: IOVecPtr,
        iovec_count: UserValue<T>,
    ) -> Result<UserBuffers, Errno> {
        let iovec_count = iovec_count.raw().try_into().map_err(|_| errno!(EINVAL))?;
        if iovec_count > UIO_MAXIOV as usize {
            return error!(EINVAL);
        }

        self.read_objects_to_smallvec(iovec_addr.addr().into(), iovec_count)
    }

    /// Reads up to `max_size` bytes from `string`, stopping at the first discovered null byte and
    /// returning the bytes before it as an `FsString`.
    ///
    /// Returns `ENAMETOOLONG` if no null byte is found within `max_size` bytes, or `EFAULT` if
    /// reading faults before `max_size` bytes are read.
    fn read_c_string_to_vec(
        &self,
        string: UserCString,
        max_size: usize,
    ) -> Result<FsString, Errno> {
        let mut chunk_size = std::cmp::min(*PAGE_SIZE as usize, max_size);

        let mut buf = Vec::with_capacity(chunk_size);
        loop {
            // This operation should never overflow: we should fail to read before that.
            let addr = string.addr().checked_add(buf.len()).ok_or_else(|| errno!(EFAULT))?;
            let read = self.read_memory_partial_until_null_byte(
                addr,
                &mut buf.spare_capacity_mut()[..chunk_size],
            )?;
            let read_len = read.len();
            let found_null = read.last() == Some(&0);
            let initialized_len = if found_null { read_len - 1 } else { read_len };

            // SAFETY: `read_memory_partial_until_null_byte` initialized `read_len` bytes of
            // `buf.spare_capacity_mut()[..chunk_size]`, and `initialized_len <= read_len`.
            unsafe {
                buf.set_len(buf.len() + initialized_len);
            }
            if found_null {
                debug_assert!(buf.len() < max_size);
                return Ok(buf.into());
            }

            if buf.len() >= max_size {
                return error!(ENAMETOOLONG);
            }
            if read_len < chunk_size {
                // The read stopped short before `max_size` without finding a null byte because
                // the following page is unmapped or unreadable.
                return error!(EFAULT);
            }

            // Clamp the next chunk to the remaining budget so we never read past `max_size`.
            chunk_size = std::cmp::min(*PAGE_SIZE as usize, max_size - buf.len());
            buf.reserve(chunk_size);
        }
    }

    /// Read a path from `path`, returning it as a `FsString`.
    ///
    /// A convenience function that enforces the path length limit.
    fn read_path(&self, path: UserCString) -> Result<FsString, Errno> {
        self.read_c_string_to_vec(path, PATH_MAX as usize)
    }

    /// Read a path from `path`, returning it as a `FsString`, if the path is non-null.
    ///
    /// A convenience function that enforces the path length limit.
    fn read_path_if_non_null(&self, path: UserCString) -> Result<FsString, Errno> {
        if path.is_null() {
            Ok(Default::default())
        } else {
            self.read_c_string_to_vec(path, PATH_MAX as usize)
        }
    }

    /// Read `len` bytes from `start` and parse the region as null-delimited CStrings, for example
    /// how `argv` is stored.
    ///
    /// There can be an arbitrary number of null bytes in between `start` and `end`.
    fn read_nul_delimited_c_string_list(
        &self,
        start: UserAddress,
        len: usize,
    ) -> Result<Vec<FsString>, Errno> {
        let buf = self.read_memory_to_vec(start, len)?;
        let mut buf = &buf[..];

        let mut list = vec![];
        while !buf.is_empty() {
            let len_consumed = match CStr::from_bytes_until_nul(buf) {
                Ok(segment) => {
                    // Return the string without the null to match our other APIs, but advance the
                    // "cursor" of the buf variable past the null byte.
                    list.push(segment.to_bytes().into());
                    segment.to_bytes_with_nul().len()
                }
                Err(_) => {
                    // If we didn't find a null byte, then the whole rest of the buffer is the
                    // last string.
                    list.push(buf.into());
                    buf.len()
                }
            };
            buf = &buf[len_consumed..];
        }

        Ok(list)
    }

    /// Reads up to `buffer.len()` bytes from `string`, stopping at the first discovered null byte
    /// and returning the bytes before it as an `&FsStr`.
    ///
    /// Returns `ENAMETOOLONG` if no null byte is found within `buffer.len()` bytes, or `EFAULT` if
    /// reading faults before `buffer.len()` bytes are read.
    ///
    /// Consider using `read_c_string_to_vec` if you do not require control over the allocation.
    fn read_c_string<'a>(
        &self,
        string: UserCString,
        buffer: &'a mut [MaybeUninit<u8>],
    ) -> Result<&'a FsStr, Errno> {
        let max_len = buffer.len();
        let buffer = self.read_memory_partial_until_null_byte(string.addr(), buffer)?;
        // Make sure the last element holds the null byte.
        if let Some((null_byte, buffer)) = buffer.split_last() {
            if null_byte == &0 {
                return Ok(buffer.into());
            }
        }

        if buffer.len() < max_len { error!(EFAULT) } else { error!(ENAMETOOLONG) }
    }

    /// Returns a default initialized string if `addr` is null, otherwise
    /// behaves as `read_c_string`.
    fn read_c_string_if_non_null<'a>(
        &self,
        addr: UserCString,
        buffer: &'a mut [MaybeUninit<u8>],
    ) -> Result<&'a FsStr, Errno> {
        if addr.is_null() { Ok(Default::default()) } else { self.read_c_string(addr, buffer) }
    }

    fn write_object<T: IntoBytes + Immutable>(
        &self,
        user: UserRef<T>,
        object: &T,
    ) -> Result<usize, Errno> {
        self.write_memory(user.addr(), object.as_bytes())
    }

    fn write_objects<T: IntoBytes + Immutable>(
        &self,
        user: UserRef<T>,
        objects: &[T],
    ) -> Result<usize, Errno> {
        self.write_memory(user.addr(), objects.as_bytes())
    }
}

impl MemoryAccessorExt for dyn MemoryAccessor + '_ {}
impl<T: MemoryAccessor> MemoryAccessorExt for T {}

#[cfg(test)]
mod tests {
    use super::*;

    #[::fuchsia::test]
    fn read_to_vec_zero_len_skips_allocation() {
        // SAFETY: The callback returns 0 elements initialized for a 0-length slice.
        let result = unsafe {
            read_to_vec::<u8, Errno>(0, |buf| {
                assert!(buf.is_empty());
                Ok(NumberOfElementsRead(0))
            })
        }
        .expect("zero-length read_to_vec");
        assert!(result.is_empty());
        assert_eq!(result.capacity(), 0);
    }

    #[::fuchsia::test]
    fn read_to_vec_unfulfillable_allocation_returns_enomem() {
        // SAFETY: The callback panics instead of returning `Ok`.
        let u8_res = unsafe {
            read_to_vec::<u8, Errno>(usize::MAX, |_| {
                panic!("read_fn must not run when reservation fails");
            })
        };
        assert_eq!(u8_res, Err(errno!(ENOMEM)));

        let max_u64 = usize::MAX / std::mem::size_of::<u64>();
        // SAFETY: The callback panics instead of returning `Ok`.
        let u64_res = unsafe {
            read_to_vec::<u64, Errno>(max_u64, |_| {
                panic!("read_fn must not run when reservation fails");
            })
        };
        assert_eq!(u64_res, Err(errno!(ENOMEM)));
    }
}
