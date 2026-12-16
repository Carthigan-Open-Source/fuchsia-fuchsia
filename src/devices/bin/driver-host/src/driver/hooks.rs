// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::loader::Library;
use crate::modules::ModulesAndSymbols;
use crate::utils::{basename, get_program_objvec, get_program_string, get_program_strvec};
use fidl_fuchsia_data as fdata;
use fidl_fuchsia_driver_framework as fidl_fdf;
use std::ffi::c_char;
use std::ptr::NonNull;
use zx::Status;

unsafe extern "C" {
    fn driver_host_find_symbol(
        passive_abi: u64,
        so_name: *const c_char,
        so_name_len: usize,
        symbol_name: *const c_char,
        symbol_name_len: usize,
    ) -> u64;
}

pub struct LoadedDriver(pub u64);

impl LoadedDriver {
    pub fn get_hooks(&self, module_name: &str) -> Result<Hooks, Status> {
        const SYMBOL: &str = "__fuchsia_driver_registration__";
        // SAFETY: `self.0` is the passive ABI handle provided by the loader, and `module_name` and
        // `SYMBOL` are valid UTF-8 slices whose lengths are passed alongside their pointers.
        let registration_addr = unsafe {
            driver_host_find_symbol(
                self.0,
                module_name.as_ptr() as *const c_char,
                module_name.len(),
                SYMBOL.as_ptr() as *const c_char,
                SYMBOL.len(),
            )
        };
        if registration_addr == 0 {
            return Err(Status::NOT_FOUND);
        }
        Hooks::new(registration_addr as *mut _)
    }

    pub fn get_symbols(
        &self,
        program: &fdata::Dictionary,
    ) -> Result<Vec<fidl_fdf::NodeSymbol>, Status> {
        let default = Vec::new();
        let modules = get_program_objvec(program, "modules")?.unwrap_or(&default);

        let mut symbols = Vec::new();

        for module in modules {
            let mut module_name = get_program_string(module, "module_name")?;
            // Special case for compat. The syntax could allow more generic references to other
            // fields, but we don't need that for now, so we hardcode support for one specific
            // field.
            if module_name == "#program.compat" {
                module_name = get_program_string(program, "compat")?;
            }
            let so_name = basename(module_name);

            // Lookup symbols specific to this module.
            let module_symbols = get_program_strvec(module, "symbols")?.ok_or(Status::NOT_FOUND)?;
            for symbol in module_symbols {
                // SAFETY: `self.0` is the passive ABI handle provided by the loader, and `so_name`
                // and `symbol` are valid UTF-8 slices with matching lengths.
                let address = unsafe {
                    driver_host_find_symbol(
                        self.0,
                        so_name.as_ptr() as *const c_char,
                        so_name.len(),
                        symbol.as_ptr() as *const c_char,
                        symbol.len(),
                    )
                };
                if address == 0 {
                    return Err(Status::INVALID_ARGS);
                }
                symbols.push(fidl_fdf::NodeSymbol {
                    name: Some(symbol.to_string()),
                    address: Some(address),
                    module_name: Some(module_name.to_string()),
                    ..Default::default()
                });
            }
        }

        Ok(symbols)
    }
}

#[derive(Debug)]
pub struct Hooks(NonNull<fdf_sys::DriverRegistration>);
/// SAFETY: These hooks are just static pointers to code and therefore have no thread local state.
unsafe impl Send for Hooks {}
/// SAFETY: These hooks are valid on every thread after they are loaded.
unsafe impl Sync for Hooks {}

impl Hooks {
    pub fn new(registration: *mut fdf_sys::DriverRegistration) -> Result<Hooks, Status> {
        if registration.is_null() {
            log::error!("__fuchsia_driver_registration__ symbol not available in driver");
        }
        let registration: NonNull<fdf_sys::DriverRegistration> =
            NonNull::new(registration.cast()).ok_or(Status::NOT_FOUND)?;
        // SAFETY: The symbol is valid as long as the shared library is not closed. So its
        // lifetime must track that of |library| from above. We also do a null check to ensure
        // it's a valid pointer.
        let hooks = unsafe { registration.as_ref() };
        let version = hooks.version;
        if version < 1 || version > fdf_sys::DRIVER_REGISTRATION_VERSION_MAX {
            log::error!("Failed to start driver, unknown driver registration version: {version}");
            return Err(Status::WRONG_TYPE);
        }
        if hooks.v1.initialize.is_none() || hooks.v1.destroy.is_none() {
            log::error!("Failed to start driver, missing methods");
            return Err(Status::WRONG_TYPE);
        }
        Ok(Hooks(registration))
    }

    pub fn new_from_library(library: &Library) -> Result<Hooks, Status> {
        // SAFETY: The symbol is valid as long as the shared library is not closed. So its
        // lifetime must track that of |library| from above. We also do a null check to ensure
        // it's a valid pointer.
        Hooks::new(unsafe {
            libc::dlsym(library.ptr.as_ptr(), c"__fuchsia_driver_registration__".as_ptr())
        } as *mut _)
    }

    pub fn initialize(&self, channel_handle: fdf::DriverHandle) -> Token {
        // SAFETY: We know there are 0 other references to this. This is ref-safe because we know
        // the underlying memory is valid for the lifetime of the DriverInner object.
        let hooks = unsafe { self.0.as_ref() };
        let initialize_func = hooks.v1.initialize.unwrap();
        // SAFETY: We know it's safe to call initialize from the initial dispatcher.
        Token(unsafe { initialize_func(channel_handle.into_raw().get()) }.addr())
    }

    /// # Threading
    ///
    /// Must be called in the same sequence as initialize was called.
    pub fn destroy(&self, token: Token) {
        // SAFETY: We know there are 0 other references to this. This is ref-safe because we know
        // the underlying memory is valid for the lifetime of the DriverInner object.
        let hooks = unsafe { self.0.as_ref() };
        let destroy_func = hooks.v1.destroy.unwrap();
        // SAFETY: We need to call destroy if we've called initialize. This will be
        // synchronized with initialize to occur when the driver is destroyed in the shutdown
        // observer for the dispatcher.
        unsafe { destroy_func(token.0 as *mut _) };
    }
}

#[derive(Debug)]
pub struct Token(usize);

#[derive(Debug)]
pub struct LegacyDynamicallyLinkedState {
    #[allow(unused)]
    pub library: Library,

    // Modules listed in the program's module section.
    #[allow(unused)]
    pub modules_and_symbols: ModulesAndSymbols,
}
