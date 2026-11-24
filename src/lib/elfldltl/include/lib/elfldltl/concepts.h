// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_LIB_ELFLDLTL_INCLUDE_LIB_ELFLDLTL_CONCEPTS_H_
#define SRC_LIB_ELFLDLTL_INCLUDE_LIB_ELFLDLTL_CONCEPTS_H_

#include "internal/concepts.h"

namespace elfldltl {

// A helper concept: `InvocableAs<T, F>` is `std::invocable<T, Args...>` for
// the argument signature of F.
template <typename T, typename F>
concept InvocableAs =
    internal::SignatureOf<F>::template Arguments<internal::InvocableOn<T>::template type>::value;

// Another helper concept: `InvocableAsR<T, F>` is like `InvocableAs<T, F>`,
// but also requires that the return value be convertible to the return type
// of F, as for `std::is_invocable_r`.  Unlike `std::is_invocable_r`, if F
// returns void then T must return void too, rather than having its return
// value silently ignored.
template <typename T, typename F>
concept InvocableAsR =
    internal::SignatureOf<F>::template Invoke<internal::InvocableROn<T>::template type>::value;

}  // namespace elfldltl

#endif  // SRC_LIB_ELFLDLTL_INCLUDE_LIB_ELFLDLTL_CONCEPTS_H_
