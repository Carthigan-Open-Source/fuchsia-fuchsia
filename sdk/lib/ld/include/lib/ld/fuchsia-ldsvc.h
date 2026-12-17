// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef LIB_LD_FUCHSIA_LDSVC_H_
#define LIB_LD_FUCHSIA_LDSVC_H_

#include <fidl/fuchsia.ldsvc/cpp/markers.h>
#include <lib/elfldltl/diagnostics.h>
#include <lib/elfldltl/fidl.h>
#include <lib/elfldltl/soname.h>
#include <lib/elfldltl/vmo.h>
#include <lib/elfldltl/zircon.h>
#include <lib/fit/defer.h>
#include <lib/fit/result.h>
#include <lib/zx/channel.h>
#include <lib/zx/result.h>
#include <lib/zx/vmo.h>
#include <zircon/types.h>

#include <array>
#include <bit>
#include <cassert>
#include <concepts>
#include <cstddef>
#include <cstdint>
#include <memory>
#include <new>
#include <string>
#include <string_view>
#include <type_traits>
#include <utility>

namespace ld {

// Sends a fuchsia.ldsvc.Loader/Config message.  This message is treated as
// effectively one-way, though the protocol does give it a reply.  The request
// is always sent with a fixed txid that LoaderServiceObjectReply() recognizes
// later to discard the reply.  Returns ZX_ERR_INVALID_ARGS if `name` exceeds
// the FIDL length limit.
zx::result<> LoaderServiceConfig(  //
    zx::unowned_channel channel, std::string_view name);

// Sends a fuchsia.ldsvc.Loader/LoadObject request asynchronously.  `index` is
// a caller-chosen correlation tag echoed back by LoaderServiceObjectReply() so
// replies arriving out of order can be matched to their requests; the caller
// must ensure no two simultaneously in-flight requests share an `index`.
// Returns ZX_ERR_INVALID_ARGS if `name` exceeds the FIDL length limit.
zx::result<> LoaderServiceObjectRequest(  //
    zx::unowned_channel channel, uint8_t index, std::string_view name);

// Makes a fuchsia.ldsvc.Loader/LoadObject call synchronously.  The error
// result is for a transport or encoding error (including ZX_ERR_INVALID_ARGS
// if `name` exceeds the FIDL length limit).  The success result's inner result
// is the error or success reported by the service.
zx::result<zx::result<zx::vmo>> LoaderServiceObjectCall(  //
    zx::unowned_channel channel, std::string_view name);

// Makes a fuchsia.ldsvc.Loader/Clone call synchronously, creating a new
// channel pair and sending the server end to `channel`.  The error result is
// for a channel creation, transport, or encoding error (including
// ZX_ERR_IO_INVALID on protocol violation).  The success result's inner result
// is the error or success reported by the service, returning the new client
// channel on success.
zx::result<zx::result<zx::channel>> LoaderServiceClone(zx::unowned_channel channel);

// Blocks for a reply to a previous LoaderServiceObjectRequest() call.  An
// error result is a transport error meaning the channel as a whole failed.  A
// reply for a previous LoaderServiceConfig() call will be read and ignored.
// Success results give the index passed to LoaderServiceObjectRequest() and
// the VMO or error from the service returned for that single request.  This
// takes the channel by reference and will drop the handle if the FIDL service
// violates protocol, producing an (outer) ZX_ERR_IO_INVALID error result.
zx::result<std::pair<uint8_t, zx::result<zx::vmo>>> LoaderServiceObjectReply(zx::channel& channel);

// The ld::LoaderServiceClient object handles all aspects of managing the
// fuchsia.ldsvc.Loader connection.  Its template parameter can be a class
// reference type or a proxy object class type, implementing these methods.
// This type is the module argument to the prefetch and fetch functions it
// supplies for use with <lib/ld/fetch.h> API consumers.  It's moved into the
// client object by prefetch and then consumed / destroyed by fetch.
template <typename Module>
concept LoaderServiceClientModule = requires(  // Any Diagnostics type will do.
    Module module, decltype(elfldltl::TrapDiagnostics()) diag) {
  requires(!std::is_rvalue_reference_v<Module>);
  requires std::move_constructible<Module>;

  // The name to request from the loader service.
  { module.prefetch_name() } -> std::same_as<std::string_view>;

  // Store the prefetched VMO.
  { module.set_prefetch_vmo(zx::vmo{}) } -> std::same_as<void>;

  // Take the VMO stored via set_prefetch_vmo().
  { module.take_prefetch_vmo() } -> std::convertible_to<zx::vmo>;

  // Report a loader service failure for this module, returning whether to
  // keep going (true) or bail out immediately (false).
  { module.PrefetchFailure(diag, zx_status_t{}) } -> std::convertible_to<bool>;
};

// Internal non-template base for LoaderServiceClient<Module, MaxPending> (its
// only derived class).  LoaderServiceClient is an ephemeral stack object that
// owns the fuchsia.ldsvc.Loader channel for one dynamic linking session: call
// Finish() to recover the channel (after Abort() if prefetch requests are still
// in flight), or let the destructor close it and abandon pending requests.
//
// Only the channel state, Init()/Finish(), and out-of-line FIDL I/O methods
// live in this non-template base so they are compiled once in fuchsia-ldsvc.cc;
// the deducing-this methods still instantiate per LoaderServiceClient
// specialization.
class LoaderServiceClientBase {
 public:
  LoaderServiceClientBase(const LoaderServiceClientBase&) = delete;
  LoaderServiceClientBase& operator=(const LoaderServiceClientBase&) = delete;

  // Install the channel on a default-constructed (or empty) client.  Must not
  // be called if a channel is already installed or has already failed.
  void Init(zx::channel channel);

  // The channel should not be used again until all pending replies have come
  // in, so later uses don't see spurious messages.  If a Config() reply is
  // still unread (e.g. after a synchronous LoadObject call), Finish() drains
  // and validates it before returning the channel.  Returns an invalid channel
  // if no channel was installed, if the channel failed, or if draining an
  // outstanding Config() reply fails.
  zx::channel Finish() &&;

  // Drains and ignores all in-flight replies (including any outstanding
  // Config() reply, reporting any transport/protocol error to `diag`, which
  // Finish() does not take) so the channel is left idle and Finish() can
  // recover it after aborting with prefetch requests already in flight.
  bool Abort(this auto& self, auto& diag) {
    auto fail = fit::defer([&self] { self.FailChannel(); });
    while (self.has_channel() && self.active_ != 0) {
      auto result = self.ReadObjectReply();
      if (result.is_error()) [[unlikely]] {
        return CannotReadReply(diag, result.error_value());
      }
      const auto& [index, reply] = *result;
      if (index >= self.kMaxPending || !self.IsActive(index)) [[unlikely]] {
        return InvalidReplyTxid(diag);
      }
      self.ClearSlot(index);
    }
    if (self.has_channel() && self.config_pending()) {
      if (auto result = self.DrainConfigReply(); result.is_error()) [[unlikely]] {
        return CannotReadReply(diag, result.error_value());
      }
    }
    fail.cancel();
    return true;
  }

  // This returns the function for the <lib/ld/fetch.h> prefetch API.  This
  // overload says nothing about the service's configuration: requests are made
  // in whatever configuration state the channel is already in, as when an
  // earlier session on the same channel has already configured it.
  template <class Self>
  constexpr auto prefetch_function(this Self& self) {
    using Module = Self::ModuleType;
    return [&self]<class Elf>(auto& diag, elfldltl::Soname<Elf> soname,  //
                              Module module, bool more) -> bool {
      assert(soname.str() == module.prefetch_name());
      return self.Prefetch(diag, std::forward<Module>(module), more);
    };
  }

  // This overload instead states the configuration that the session's requests
  // use, where the empty string means the default configuration.  If `config`
  // is empty, the channel must not already be configured for a non-default
  // configuration.  The configuration is applied lazily before the first
  // request is sent, so nothing is sent if no request is ever made.  The string
  // must remain valid for as long as the function object is in use.  That
  // object is stateful and move-only (moving clears the source's pending
  // configuration string), so the Config() RPC cannot be sent more than once.
  template <class Self>
  constexpr auto prefetch_function(this Self& self, std::string_view config) {
    using Module = Self::ModuleType;
    return [&self, pending = PendingConfig{config}]<class Elf>(  //
               auto& diag, elfldltl::Soname<Elf> soname,         //
               Module module, bool more) mutable -> bool {
      assert(soname.str() == module.prefetch_name());
      if (!pending.config.empty()) [[unlikely]] {
        // This is only ever attempted once, whether or not it works.
        const bool keep_going = self.Config(diag, std::exchange(pending.config, {}));
        if (!keep_going || !self.has_channel()) [[unlikely]] {
          // Either diagnostics said to bail out or the channel has failed
          // (already reported), so the request is not attempted.
          return keep_going;
        }
      }
      return self.Prefetch(diag, std::forward<Module>(module), more);
    };
  }

  template <class Self>
  constexpr auto fetch_function(this Self& self) {
    using Module = Self::ModuleType;
    return [&self]<class Elf>(auto& diag, elfldltl::Soname<Elf> soname, Module module) {
      assert(soname.str() == module.prefetch_name());
      return self.Fetch(diag, module);
    };
  }

 protected:
  constexpr LoaderServiceClientBase() = default;
  explicit LoaderServiceClientBase(zx::channel channel);
  ~LoaderServiceClientBase();

  bool IsActive(uint8_t index) const { return (active_ & ActiveBit(index)) != 0; }
  void ClearActive(uint8_t index) { active_ &= ~ActiveBit(index); }
  uint32_t active() const { return active_; }
  void ClearAllActive() { active_ = 0; }

 private:
  // Move-only wrapper for the pending configuration string captured by
  // prefetch_function(std::string_view).  Moving clears the source so moving
  // the function object cannot send the Config() RPC more than once.
  struct PendingConfig {
    constexpr explicit PendingConfig(std::string_view config) : config(config) {}
    PendingConfig(const PendingConfig&) = delete;
    constexpr PendingConfig(PendingConfig&& other) noexcept
        : config(std::exchange(other.config, {})) {}
    PendingConfig& operator=(const PendingConfig&) = delete;
    PendingConfig& operator=(PendingConfig&&) = delete;

    std::string_view config;
  };

  // RAII wrapper encoding four channel states in one 32-bit zx_handle_t using
  // the Zircon guarantee that every valid handle has all
  // ZX_HANDLE_FIXED_BITS_MASK (0x3) bits set:
  //  * ZX_HANDLE_INVALID (0, low bits 00): no channel installed / taken
  //  * kFailed (1, low bits 01): failed (diagnostic already reported)
  //  * low bits 10 (kConfigPendingBits): live handle with unread Config reply
  //  * low bits 11: live handle with no unread Config reply
  // Raw masked bits are never exposed outside this class.
  class ChannelHandle {
   public:
    constexpr ChannelHandle() = default;
    explicit ChannelHandle(zx::channel channel);
    ChannelHandle(const ChannelHandle&) = delete;
    ChannelHandle& operator=(const ChannelHandle&) = delete;
    ~ChannelHandle();

    bool is_valid() const { return bits_ != ZX_HANDLE_INVALID && bits_ != kFailed; }
    bool is_empty() const { return bits_ == ZX_HANDLE_INVALID; }
    bool is_failed() const { return bits_ == kFailed; }
    bool config_pending() const {
      return (bits_ & ZX_HANDLE_FIXED_BITS_MASK) == kConfigPendingBits;
    }

    zx::unowned_channel borrow() const {
      assert(is_valid());
      return zx::unowned_channel{bits_ | ZX_HANDLE_FIXED_BITS_MASK};
    }

    zx::channel take() {
      assert(is_valid());
      return zx::channel{std::exchange(bits_, ZX_HANDLE_INVALID) | ZX_HANDLE_FIXED_BITS_MASK};
    }

    void emplace(zx::channel channel, bool pending = false) {
      assert(is_empty());
      const zx_handle_t raw = channel.release();
      assert(raw == ZX_HANDLE_INVALID || IsValidLive(raw));
      assert(!pending || raw != ZX_HANDLE_INVALID);
      bits_ = pending ? (raw & ~kConfigPendingBit) : raw;
    }

    void set_config_pending() {
      assert(is_valid());
      assert(!config_pending());
      bits_ &= ~kConfigPendingBit;
    }

    void reset();
    void mark_failed();

   private:
    static_assert(ZX_HANDLE_FIXED_BITS_MASK == 0x3);
    static constexpr zx_handle_t kFailed = 1;
    static constexpr zx_handle_t kConfigPendingBit = 1;
    static constexpr zx_handle_t kConfigPendingBits =
        ZX_HANDLE_FIXED_BITS_MASK & ~kConfigPendingBit;
    static_assert(kFailed != ZX_HANDLE_INVALID);
    static_assert((kFailed & ZX_HANDLE_FIXED_BITS_MASK) != ZX_HANDLE_FIXED_BITS_MASK);
    static_assert(kConfigPendingBits != ZX_HANDLE_INVALID);
    static_assert(kConfigPendingBits != kFailed);

    static constexpr bool IsValidLive(zx_handle_t h) {
      return h != ZX_HANDLE_INVALID && (h & ZX_HANDLE_FIXED_BITS_MASK) == ZX_HANDLE_FIXED_BITS_MASK;
    }

    zx_handle_t bits_ = ZX_HANDLE_INVALID;
  };
  static_assert(sizeof(ChannelHandle) == sizeof(zx_handle_t));

  static constexpr uint32_t ActiveBit(uint8_t index) {
    assert(index < 32);
    return uint32_t{1} << index;
  }

  void SetActive(uint8_t index) { active_ |= ActiveBit(index); }

  uint8_t TakeNextIndex(this auto& self) {
    const auto index = static_cast<uint8_t>(std::countr_one(self.active_));
    assert(index < self.kMaxPending);
    self.SetActive(index);
    return index;
  }

  bool has_channel() const { return handle_.is_valid(); }
  bool channel_failed() const { return handle_.is_failed(); }
  bool config_pending() const { return handle_.config_pending(); }

  // Out-of-line channel I/O wrappers around the free LoaderService* functions.
  void FailChannelHandle();
  zx::result<> SendConfig(std::string_view conf);
  zx::result<> SendObjectRequest(uint8_t index, std::string_view name);
  zx::result<zx::result<zx::vmo>> SyncObjectCall(std::string_view name);
  zx::result<std::pair<uint8_t, zx::result<zx::vmo>>> ReadObjectReply();
  zx::result<> DrainConfigReply();

  using Protocol = fuchsia_ldsvc::Loader;

  static bool CannotReadReply(auto& diag, zx_status_t status) {
    return diag.SystemError(
        [] { return "cannot read " + elfldltl::FidlProtocolName<Protocol>() + " reply: "; },
        elfldltl::ZirconError{status});
  }

  static bool InvalidReplyTxid(auto& diag) {
    return diag.SystemError([] {
      return "invalid transaction ID in " + elfldltl::FidlProtocolName<Protocol>() + " reply";
    });
  }

  static bool CannotSendRequest(auto& diag, zx_status_t status) {
    return diag.SystemError(
        [] { return "cannot send " + elfldltl::FidlProtocolName<Protocol>() + " request: "; },
        elfldltl::ZirconError{status});
  }

  static bool NameTooLong(auto& diag, std::string_view name) {
    return diag.FormatError("object name \"", name, [] {
      return "\" too long for " + elfldltl::FidlProtocolName<Protocol>();
    });
  }

  void FailChannel(this auto& self) {
    self.FailChannelHandle();
    self.ClearAllSlots();
  }

  bool NoChannel(this auto& self, auto& diag) {
    if (self.channel_failed()) {
      return false;
    }
    self.FailChannel();
    return diag.SystemError(
        [] { return "no " + elfldltl::FidlProtocolName<Protocol>() + " channel"; });
  }

  bool Config(this auto& self, auto& diag, std::string_view conf) {
    if (!self.has_channel()) [[unlikely]] {
      return self.NoChannel(diag);
    }
    if (self.config_pending()) [[unlikely]] {
      // Receive and deliver any active LoadObject replies first (which may
      // also consume the pending Config reply) so an in-flight LoadObject
      // reply cannot arrive ahead of the Config reply expected by
      // DrainConfigReply().
      while (self.active_ != 0) {
        if (auto result = self.HandleReply(diag); result.is_error()) {
          return result.error_value();
        }
      }
      if (self.config_pending()) {
        if (auto result = self.DrainConfigReply(); result.is_error()) [[unlikely]] {
          self.FailChannel();
          return CannotReadReply(diag, result.error_value());
        }
      }
    }
    auto result = self.SendConfig(conf);
    if (result.is_ok()) [[likely]] {
      return true;
    }
    self.FailChannel();
    return CannotSendRequest(diag, result.error_value());
  }

  template <class Self>
  bool Prefetch(this Self& self, auto& diag, auto&& module, bool more) {
    using Module = Self::ModuleType;
    if (!self.has_channel()) [[unlikely]] {
      return self.NoChannel(diag);
    }
    if (!more && self.active_ == 0) {
      // Nothing else is already pending and the next fetch will be immediate.
      // So just do a synchronous call for this one.
      return self.Call(diag, std::forward<Module>(module));
    }
    // If all the pending_ slots are in use, wait for a reply right now.
    while (self.active_ == self.kAllActive) {
      if (auto result = self.HandleReply(diag); result.is_error()) {
        return result.error_value();
      }
    }
    // Send the request and store the Module object in the next slot.
    const uint8_t index = self.TakeNextIndex();
    auto result = self.SendObjectRequest(index, module.prefetch_name());
    if (result.is_error()) [[unlikely]] {
      self.ClearActive(index);
      if (result.error_value() == ZX_ERR_INVALID_ARGS) {
        return NameTooLong(diag, module.prefetch_name());
      }
      self.FailChannel();
      return CannotSendRequest(diag, result.error_value());
    }
    self.EmplaceSlot(index, std::forward<Module>(module));
    return true;
  }

  template <class Diagnostics>
  fit::result<bool, elfldltl::VmoFile<Diagnostics>> Fetch(  //
      this auto& self, Diagnostics& diag, auto& module) {
    zx::vmo vmo;
    while (!(vmo = module.take_prefetch_vmo())) {
      if (!self.has_channel()) [[unlikely]] {
        return fit::error{false};
      }
      if (self.active_ == 0) [[unlikely]] {
        return fit::error{true};
      }
      if (auto result = self.HandleReply(diag); result.is_error()) {
        return result.take_error();
      }
    }
    return fit::ok(elfldltl::VmoFile<Diagnostics>{std::move(vmo), diag});
  }

  // Reads the next LoadObject reply, delivers its VMO or service error to the
  // corresponding waiting module slot, and releases that slot.
  fit::result<bool> HandleReply(this auto& self, auto& diag) {
    auto result = self.ReadObjectReply();
    if (result.is_error()) [[unlikely]] {
      self.FailChannel();
      return fit::error{CannotReadReply(diag, result.error_value())};
    }
    auto& [index, reply] = *result;
    if (index >= self.kMaxPending || !self.IsActive(index)) [[unlikely]] {
      self.FailChannel();
      return fit::error{InvalidReplyTxid(diag)};
    }
    auto cleanup = fit::defer([&self, index] { self.ClearSlot(index); });
    if (reply.is_error()) [[unlikely]] {
      if (!self.SlotModule(index).PrefetchFailure(diag, reply.error_value())) {
        return fit::error{false};
      }
      return fit::ok();
    }
    self.SlotModule(index).set_prefetch_vmo(*std::move(reply));
    return fit::ok();
  }

  bool Call(this auto& self, auto& diag, auto&& module) {
    auto result = self.SyncObjectCall(module.prefetch_name());
    if (result.is_error()) [[unlikely]] {
      if (result.error_value() == ZX_ERR_INVALID_ARGS) {
        return NameTooLong(diag, module.prefetch_name());
      }
      self.FailChannel();
      return diag.SystemError(
          [] { return "cannot make " + elfldltl::FidlProtocolName<Protocol>() + " call: "; },
          elfldltl::ZirconError{result.error_value()});
    }
    if ((*result).is_error()) [[unlikely]] {
      return module.PrefetchFailure(diag, (*result).error_value());
    }
    module.set_prefetch_vmo(**std::move(result));
    return true;
  }

  ChannelHandle handle_;
  uint32_t active_ = 0;
};

// ld::LoaderServiceClient is an ephemeral object that is meant to live on the
// stack during a single dynamic linking session.  The object takes ownership
// of the FIDL channel for fuchsia.ldsvc.Loader, which must not have any
// outstanding requests that produce messages this object is not expecting.
// The Finish() method must be used to return the channel to good state before
// it can be used again; the Abort() method can be used first to safely clean
// up pending asynchronous requests and ignore their results.  If the object is
// destroyed without calling Finish(), the channel is closed and any
// outstanding requests are abandoned.
template <LoaderServiceClientModule Module, uint8_t MaxPending = 16>
  requires(MaxPending > 0 && MaxPending <= 32)
class LoaderServiceClient : public LoaderServiceClientBase {
 public:
  static constexpr bool kReference = std::is_reference_v<Module>;
  static constexpr bool kTrivial = kReference || std::is_trivially_destructible_v<Module>;

  // Default-constructing leaves the client without a channel; Init() may be
  // called at most once before any requests are made to install a channel.
  constexpr LoaderServiceClient() = default;
  LoaderServiceClient(const LoaderServiceClient&) = delete;
  LoaderServiceClient& operator=(const LoaderServiceClient&) = delete;

  // The client takes ownership of the channel while using it.  To recover the
  // channel for later uses, use Finish() at the end of the client's lifetime.
  // An invalid channel is allowed when no requests will be made; attempting a
  // request without a channel reports a single SystemError.
  explicit LoaderServiceClient(zx::channel channel) : LoaderServiceClientBase{std::move(channel)} {}

  ~LoaderServiceClient()
    requires kTrivial
  = default;
  ~LoaderServiceClient()
    requires(!kTrivial)
  {
    ClearAllSlots();
  }

 private:
  friend class LoaderServiceClientBase;

  using ModuleType = Module;
  static constexpr uint8_t kMaxPending = MaxPending;
  static constexpr uint32_t kAllActive =
      MaxPending == 32 ? ~uint32_t{0} : ((uint32_t{1} << MaxPending) - 1);

  // Unions cannot hold references, so store a pointer when Module is a
  // reference type.
  using StoredModule = std::conditional_t<kReference, std::remove_reference_t<Module>*, Module>;

  // Uninitialized slot storage for in-flight requests, simulating an array of
  // std::optional<StoredModule> whose occupancy flags are packed into the
  // base class's 32-bit `active_` bitmask.  This avoids per-slot alignment
  // padding on the stack, enables O(1) free-slot lookup via std::countr_one,
  // and lets the non-template base check `active_ == 0` out-of-line.
  union Storage {
    constexpr Storage() : bytes{} {}
    constexpr ~Storage() {}

    std::array<std::byte, sizeof(StoredModule)> bytes;
    StoredModule module;
  };

  void EmplaceSlot(uint8_t index, Module module) {
    if constexpr (kReference) {
      pending_[index].module = &module;
    } else {
      std::construct_at(&pending_[index].module, std::move(module));
    }
  }

  Module& SlotModule(uint8_t index) {
    if constexpr (kReference) {
      return *pending_[index].module;
    } else {
      return *std::launder(&pending_[index].module);
    }
  }

  void ClearSlot(uint8_t index) {
    assert(IsActive(index));
    if constexpr (!kTrivial) {
      std::destroy_at(&SlotModule(index));
    }
    ClearActive(index);
  }

  void ClearAllSlots() {
    if constexpr (!kTrivial) {
      while (active() != 0) {
        ClearSlot(static_cast<uint8_t>(std::countr_zero(active())));
      }
    } else {
      ClearAllActive();
    }
  }

  std::array<Storage, MaxPending> pending_;
};

}  // namespace ld

#endif  // LIB_LD_FUCHSIA_LDSVC_H_
