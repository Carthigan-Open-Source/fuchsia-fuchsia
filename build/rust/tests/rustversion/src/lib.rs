// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#[cfg(test)]
mod tests {
    #[rustversion::since(1.80)]
    fn since_1_80() -> bool {
        true
    }

    #[rustversion::before(1.80)]
    fn since_1_80() -> bool {
        false
    }

    #[rustversion::before(1.9999)]
    fn before_1_9999() -> bool {
        true
    }

    #[rustversion::since(1.9999)]
    fn before_1_9999() -> bool {
        false
    }

    #[rustversion::attr(since(1.80), const)]
    fn const_since_1_80() -> u32 {
        42
    }

    #[test]
    fn version_bounds_evaluate_against_real_compiler() {
        assert!(since_1_80());
        assert!(before_1_9999());

        assert!(rustversion::cfg!(since(1.80)));
        assert!(!rustversion::cfg!(before(1.80)));
        assert!(rustversion::cfg!(before(1.9999)));
        assert!(!rustversion::cfg!(since(1.9999)));

        assert!(rustversion::cfg!(all(since(1.80), before(1.9999))));
        assert!(rustversion::cfg!(any(stable, beta, nightly)));
        assert_eq!(rustversion::cfg!(not(nightly)), !rustversion::cfg!(nightly));

        let matching_channels = usize::from(rustversion::cfg!(stable))
            + usize::from(rustversion::cfg!(beta))
            + usize::from(rustversion::cfg!(nightly));
        assert_eq!(matching_channels, 1);

        const VALUE: u32 = const_since_1_80();
        assert_eq!(VALUE, 42);
    }

    #[test]
    fn nightly_date_bounds_work() {
        // On stable/beta, date bounds are always false. On nightly and dev,
        // a past date is always true; a far-future date is false on dated
        // nightly and true on dev, so check complementarity without assuming
        // dated nightly vs. dev.
        assert_eq!(rustversion::cfg!(nightly), rustversion::cfg!(since(2020 - 01 - 01)));
        assert_eq!(rustversion::cfg!(nightly), !rustversion::cfg!(before(2020 - 01 - 01)));
        assert_eq!(
            rustversion::cfg!(since(2999 - 01 - 01)),
            !rustversion::cfg!(before(2999 - 01 - 01))
        );
        assert!(!rustversion::cfg!(nightly(2020 - 01 - 01)));
    }
}
