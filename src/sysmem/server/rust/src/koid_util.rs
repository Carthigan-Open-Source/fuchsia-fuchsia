// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Kernel object ID (koid) helpers for Zircon handles.

/// Koids for both ends of a peered Zircon handle (e.g. a channel or eventpair).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct HandleKoids {
    pub this_end: zx::Koid,
    pub that_end: zx::Koid,
}

/// Queries the koid and related koid of `this_end`, verifying that its kernel object type matches
/// `expected_type`.
pub fn get_handle_koids(
    this_end: zx::HandleRef<'_>,
    expected_type: zx::ObjectType,
) -> Result<HandleKoids, zx::Status> {
    let basic_info = this_end.basic_info().map_err(|status| {
        log::warn!("this_end.basic_info failed: {status}");
        status
    })?;
    if basic_info.object_type != expected_type {
        log::warn!(
            "basic_info.object_type ({:?}) != expected_type ({:?})",
            basic_info.object_type,
            expected_type
        );
        return Err(zx::Status::WRONG_TYPE);
    }
    debug_assert_ne!(basic_info.koid.raw_koid(), 0);
    // We only care about channel and eventpair so far, but more could be added as needed.
    debug_assert!(
        basic_info.related_koid.raw_koid() != 0
            || (expected_type != zx::ObjectType::CHANNEL
                && expected_type != zx::ObjectType::EVENTPAIR)
    );
    Ok(HandleKoids { this_end: basic_info.koid, that_end: basic_info.related_koid })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[fuchsia::test]
    fn channel_koids_match_peer() {
        let (c0, c1) = zx::Channel::create();
        let k0 = get_handle_koids(c0.as_handle_ref(), zx::ObjectType::CHANNEL).unwrap();
        let k1 = get_handle_koids(c1.as_handle_ref(), zx::ObjectType::CHANNEL).unwrap();
        assert_eq!(k0.this_end, k1.that_end);
        assert_eq!(k0.that_end, k1.this_end);
        assert_eq!(c0.koid().unwrap(), k0.this_end);

        // Wrong expected type returns WRONG_TYPE.
        assert_eq!(
            get_handle_koids(c0.as_handle_ref(), zx::ObjectType::EVENTPAIR),
            Err(zx::Status::WRONG_TYPE)
        );
    }

    #[fuchsia::test]
    fn eventpair_and_vmo_koids() {
        let (ep0, ep1) = zx::EventPair::create();
        let k0 = get_handle_koids(ep0.as_handle_ref(), zx::ObjectType::EVENTPAIR).unwrap();
        let k1 = get_handle_koids(ep1.as_handle_ref(), zx::ObjectType::EVENTPAIR).unwrap();
        assert_eq!(k0.this_end, k1.that_end);

        let vmo = zx::Vmo::create(zx::system_get_page_size() as u64).unwrap();
        let kv = get_handle_koids(vmo.as_handle_ref(), zx::ObjectType::VMO).unwrap();
        assert_ne!(kv.this_end.raw_koid(), 0);
        assert_eq!(kv.that_end.raw_koid(), 0);
    }
}
