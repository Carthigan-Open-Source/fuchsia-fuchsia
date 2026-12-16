// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/elfldltl/note.h>
#include <lib/fit/defer.h>
#include <lib/zxdump/task.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <zircon/assert.h>
#include <zircon/syscalls/object.h>
#include <zircon/syscalls/resource.h>

#include <algorithm>
#include <bit>
#include <charconv>
#include <forward_list>
#include <limits>
#include <map>
#include <set>
#include <string_view>
#include <variant>
#include <vector>

#include <rapidjson/document.h>

#ifdef __Fuchsia__
#include <lib/zx/job.h>
#include <lib/zx/process.h>
#include <zircon/status.h>
#endif

#include "core.h"
#include "dump-file.h"
#include "job-archive.h"
#include "live-memory-cache.h"
#include "rights.h"

namespace zxdump {

using namespace internal;

namespace {

// The result of parsing an archive member header.  The name view may point
// into the original header buffer, so this must live no longer than that.
struct MemberHeader {
  std::string_view name;
  time_t date;
  size_t size;
};

std::string_view TrimSpaces(std::string_view string) {
  auto pos = string.find_last_not_of(' ');
  if (pos == std::string_view::npos) {
    return {};
  }
  return string.substr(0, pos + 1);
}

template <typename T>
bool ParseHeaderInteger(std::string_view field, T& value) {
  field = TrimSpaces(field);
  if (field.empty()) {
    // Some special members can have wholly blank integer fields and that's OK.
    value = 0;
    return true;
  }
  const char* first = field.data();
  const char* last = first + field.size();
  auto result = std::from_chars(first, last, value);
  return result.ptr == last && result.ec != std::errc::result_out_of_range;
}

// Parse the basic archive header.  The name may need additional decoding.
fit::result<Error, MemberHeader> ParseArchiveHeader(ByteView header) {
  if (header.size() < sizeof(ar_hdr)) {
    return fit::error(Error{"truncated archive", ZX_ERR_OUT_OF_RANGE});
  }
  static_assert(alignof(ar_hdr) == 1);
  auto ar = reinterpret_cast<const ar_hdr*>(header.data());
  if (!ar->valid()) {
    return CorruptedDump();
  }
  MemberHeader member{TrimSpaces({ar->ar_name, sizeof(ar->ar_name)}), 0, 0};
  if (!ParseHeaderInteger({ar->ar_date, sizeof(ar->ar_date)}, member.date) ||
      !ParseHeaderInteger({ar->ar_size, sizeof(ar->ar_size)}, member.size)) {
    return CorruptedDump();
  }
  return fit::ok(member);
}

// Update member.name if it's an encoded reference to the long name table.
bool HandleLongName(std::string_view name_table, MemberHeader& member) {
  if (member.name.starts_with(ar_hdr::kLongNamePrefix)) {
    const std::string_view offset_str = member.name.substr(ar_hdr::kLongNamePrefix.size());
    size_t name_offset = std::string_view::npos;
    if (offset_str.empty() || !ParseHeaderInteger(offset_str, name_offset) ||
        name_offset >= name_table.size()) {
      return false;
    }
    member.name = name_table.substr(name_offset);
    size_t end = member.name.find(ar_hdr::kNameTableTerminator);
    if (end == 0 || end == std::string_view::npos) {
      return false;
    }
    member.name = member.name.substr(0, end);
  }
  return true;
}

// If name starts with match, then parse it as a note and store it in the map.
// The successful return value is false if the name didn't match or true if it
// was a valid note that wasn't already in the map.
template <typename Key>
fit::result<Error, std::optional<Key>> JobNoteName(std::string_view match, std::string_view name) {
  if (name.size() > match.size() && name[match.size()] == '.' && name.starts_with(match)) {
    name.remove_prefix(match.size() + 1);
    if (name.empty()) {
      return CorruptedDump();
    }
    Key key = 0;
    if (ParseHeaderInteger(name, key)) {
      return fit::ok(key);
    }
  }
  return fit::ok(std::nullopt);
}

// Add a note to an info_ or properties_ map.  Duplicates are not allowed.
template <typename Key>
fit::result<Error> AddNote(std::map<Key, ByteView>& map, Key key, ByteView data) {
  auto [it, unique] = map.insert({key, data});
  if (!unique) {
    return fit::error(Error{
        "duplicate note name in dump",
        ZX_ERR_IO_DATA_INTEGRITY,
    });
  }
  return fit::ok();
}

// rapidjson's built-in features require NUL-terminated strings.
// Modeled on rapidjson::StringBuffer from <rapidjson/stringbuffer.h>.
class StringViewStream {
 public:
  using Ch = char;

  explicit StringViewStream(std::string_view data) : data_(data) {}

  Ch Peek() const { return data_.empty() ? '\0' : data_.front(); }

  Ch Take() {
    if (data_.empty()) {
      return '\0';
    }
    Ch c = data_.front();
    data_.remove_prefix(1);
    return c;
  }

  size_t Tell() const { return data_.size(); }

  Ch* PutBegin() {
    RAPIDJSON_ASSERT(false);
    return 0;
  }
  void Put(Ch) { RAPIDJSON_ASSERT(false); }
  void Flush() { RAPIDJSON_ASSERT(false); }
  size_t PutEnd(Ch*) {
    RAPIDJSON_ASSERT(false);
    return 0;
  }

 private:
  std::string_view data_;
};

template <class TaskType>
struct LiveTaskHandle {
  using type = LiveHandle;
};

template <class TaskType>
using LiveTask = typename LiveTaskHandle<TaskType>::type;

#ifdef __Fuchsia__
template <>
struct LiveTaskHandle<Job> {
  using type = zx::job;
};

template <>
struct LiveTaskHandle<Process> {
  using type = zx::process;
};

template <>
struct LiveTaskHandle<Thread> {
  using type = zx::thread;
};
#endif

using InsertChild = std::variant<std::monostate, Job, Process, Thread, Resource>;

}  // namespace

// This is the real guts of the zxdump::TaskHolder class.
class TaskHolder::JobTree {
 public:
  Job& root_job() const { return root_job_; }

  Resource& info_resource() { return info_resource_; }

  size_t memory_cache_limit() const { return live_memory_cache_.cache_limit(); }

  void set_memory_cache_limit(size_t limit) { live_memory_cache_.set_cache_limit(limit); }

  LiveMemoryCache& live_memory_cache() { return live_memory_cache_; }

  // Insert any number of dumps by reading a core file or an archive.
  fit::result<Error> Insert(fbl::unique_fd fd, bool read_memory) {
    auto old_front = dumps_.begin();
    if (auto result = DumpFile::Open(std::move(fd)); result.is_error()) {
      return result.take_error();
    } else {
      dumps_.push_front(std::move(result).value());
    }
    auto& file = *dumps_.front();
    auto result = Read(file, read_memory, {.offset = 0, .size = file.size()});
    // Shrink and prune any newly pushed DumpFiles (including streaming
    // decompressors pushed ahead of the underlying file) in reverse creation
    // order so decompressors release their parent reference before empty
    // underlying files are erased.
    for (auto prev = dumps_.before_begin(), it = dumps_.begin(); it != old_front;) {
      if (!read_memory) {
        (*it)->shrink_to_fit();
      }
      if ((*it)->size() == 0) {
        it = dumps_.erase_after(prev);
      } else {
        prev = it++;
      }
    }
    return result;
  }

  // This implements Job::children(), Job::processes(), and Process::threads().
  // In a live task, populate any children not yet enumerated (even if some
  // live orphans were already adopted into the map by ReifyChildren).
  template <zx_object_info_topic_t KoidListTopic, auto KoidMapMember, class Parent>
  auto GetChildren(Parent& parent)
      -> fit::result<Error, decltype(std::ref(parent.*KoidMapMember))> {
    using Child = typename std::decay_t<decltype(parent.*KoidMapMember)>::mapped_type;

    if (parent.live() && !enumerated_children_.contains({parent.koid(), KoidListTopic})) {
      // The first time called on a live task (or on repeated calls iff the
      // first time there were no children), populate the whole list.
      // Start by fetching a fresh list of child KOIDs.
      auto koids = parent.template get_info<KoidListTopic>(true);
      if (koids.is_error()) {
        return koids.take_error();
      }

      for (zx_koid_t koid : *koids) {
        if (koid == ZX_KOID_INVALID) {
          continue;
        }
        if (auto it = (parent.*KoidMapMember).find(koid);
            it != (parent.*KoidMapMember).end() && it->second.live()) {
          continue;
        }

        auto live_child = GetLiveChild(parent, koid, kGetChildRights<Child>);
        if (live_child.is_error()) {
          if (live_child.error_value().status_ == ZX_ERR_NOT_FOUND) {
            // It's not an error if the child died since we collected the list.
            continue;
          }
          return live_child.take_error();
        }

        auto result = PlaceLiveChild<KoidMapMember>(parent, *std::move(live_child), std::nullopt,
                                                    /*adopt_live_orphan=*/true);
        if (result.is_error()) {
          return result.take_error();
        }
      }
      if (!(parent.*KoidMapMember).empty()) {
        enumerated_children_.emplace(parent.koid(), KoidListTopic);
      }
    }
    return fit::ok(std::ref(parent.*KoidMapMember));
  }

  template <class Parent, auto KoidMapMember>
  using ChildType =
      typename std::decay_t<decltype(std::declval<Parent>().*KoidMapMember)>::mapped_type;

  template <class Parent>
  using GetChildRef =
      std::reference_wrapper<std::conditional_t<std::is_same_v<Parent, Process>, Thread, Task>>;

  template <class Parent>
  using GetChildResult = fit::result<Error, GetChildRef<Parent>>;

  template <auto... KoidMapMember, class Parent>
  GetChildResult<Parent> GetChild(Parent& parent, zx_koid_t koid) {
    GetChildResult<Parent> result = kChildNotFound;

    auto find = [&](auto children) -> bool {
      auto found = (parent.*children).find(koid);
      if (found == (parent.*children).end()) {
        return false;
      }
      result = fit::ok(std::ref(found->second));
      return true;
    };

    if (!(find(KoidMapMember) || ...) && parent.live()) {
      result = PlaceLiveChild<KoidMapMember...>(parent, koid);
    }

    return result;
  }

  fit::result<Error, std::reference_wrapper<Task>> FindChild(Job& job, zx_koid_t koid) {
    if (auto parent = parent_map_.find(koid); parent != parent_map_.end()) {
      // This is a known KOID.  Verify that its parent lies within this job's
      // subtree (including superroot_, which confirms the parent is not
      // detached) before asking its parent for it.
      Task& parent_task = parent->second.get();
      if (IsAncestor(job, parent_task)) {
        auto found = parent_task.get_child(koid);
        if (found.is_ok()) {
          return fit::ok(std::ref(static_cast<Task&>(found->get())));
        }
        if (found.error_value().status_ != ZX_ERR_NOT_FOUND || parent_task.live()) {
          return found.take_error();
        }
      }
      // Fall through to search live subtrees if the recorded parent lies
      // outside this job, or if it is a non-live dump whose child table does
      // not contain `koid`.
    }

    // The superroot or a dumped parent job might have live descendants.
    // Otherwise, if there are no live tasks in the holder, a dumped job will
    // not have any new children to find.
    if (!has_live_tasks_ && &job != &superroot_) {
      return kChildNotFound;
    }

    // First check this job itself for a direct child.
    // Ignore the error of just not finding it, but not other errors.
    auto result = job.get_child(koid);
    if (result.is_ok() || result.error_value().status_ != ZX_ERR_NOT_FOUND) {
      return result;
    }

    auto check_children = [koid, &result](auto list, std::vector<zx_koid_t>& visited) -> bool {
      if (list.is_error()) {
        result = list.take_error();
        return true;
      }
      // Snapshot unvisited child KOIDs before recursing and re-verify map
      // membership on each step: live discovery inside find(koid) may displace
      // or re-parent siblings out of `map` (invalidating active iterators or
      // detaching stale subtrees) or rescue live descendants into `superroot_`.
      auto& map = list->get();
      std::vector<zx_koid_t> pending;
      for (auto& [child_koid, child] : map) {
        if (child_koid == koid) {
          result = fit::ok(std::ref(child));
          return true;
        }
        if (!std::ranges::binary_search(visited, child_koid)) {
          pending.push_back(child_koid);
        }
      }
      if (pending.empty()) {
        return false;
      }
      visited.insert(visited.end(), pending.begin(), pending.end());
      std::ranges::sort(visited);
      for (zx_koid_t child_koid : pending) {
        auto it = map.find(child_koid);
        if (it == map.end()) {
          continue;
        }
        result = it->second.find(koid);
        if (result.is_ok() || result.error_value().status_ != ZX_ERR_NOT_FOUND) {
          return true;
        }
      }
      return false;
    };

    // Check all the processes first, in case this is a thread KOID.
    // Finally, recurse on all child jobs.  When searching superroot_, repeat
    // if live displacement rescued additional tasks into superroot_.
    std::vector<zx_koid_t> visited_procs;
    std::vector<zx_koid_t> visited_jobs;
    for (;;) {
      const size_t seen = visited_procs.size() + visited_jobs.size();
      if (check_children(job.processes(), visited_procs) ||
          check_children(job.children(), visited_jobs)) {
        return result;
      }
      if (&job != &superroot_ || visited_procs.size() + visited_jobs.size() == seen) {
        break;
      }
    }

    return result;
  }

  // A live parent is looking for a direct child by KOID.
  // Fetch the live child handle and then place it in the parent.
  template <auto... KoidMapMember, class Parent>
  GetChildResult<Parent> PlaceLiveChild(Parent& parent, zx_koid_t koid) {
    constexpr zx_rights_t kRights = (kGetChildRights<ChildType<Parent, KoidMapMember>> | ...);

    auto live_child = GetLiveChild(parent, koid, kRights);
    if (live_child.is_error()) {
      return live_child.take_error();
    }

    return PlaceLiveChild<KoidMapMember...>(parent, *std::move(live_child), std::nullopt,
                                            /*adopt_live_orphan=*/true);
  }

  // A parent has a new live child to consider.  Make sure the handle is kosher
  // for one of the parent's lists, and place the new child.
  template <auto... KoidMapMember, class Parent>
  GetChildResult<Parent> PlaceLiveChild(Parent& parent, LiveHandle live,
                                        std::optional<zx_info_handle_basic_t> info = std::nullopt,
                                        bool adopt_live_orphan = false) {
    if (!info) {
      info.emplace();
      zx_status_t status =
          live.get_info(ZX_INFO_HANDLE_BASIC, &*info, sizeof(*info), nullptr, nullptr);
      if (status != ZX_OK) {
        return fit::error(Error{"invalid live task", status});
      }
    }

    GetChildResult<Parent> result = kWrongType;

    auto place = [&](auto member) -> bool {
      auto& children = parent.*member;
      using Child = typename std::decay_t<decltype(children)>::mapped_type;

      if (info->type != kObjType<Child>) {
        return false;
      }

      if constexpr (std::is_same_v<Parent, Job>) {
        if (adopt_live_orphan && &parent != &superroot_) {
          auto& superroot_children = superroot_.*member;
          if (auto found = superroot_children.find(info->koid);
              found != superroot_children.end() && found->second.live()) {
            // If this live task was previously inserted as an orphan under
            // superroot_ (for example spawned after its live parent was
            // inserted), adopt it into its real parent while preserving the
            // existing Task object and any references to it.
            if (HasKoidAncestor(info->koid, parent)) {
              result = fit::error{Error{
                  .op_ = "live task KOID conflicts with ancestor; corrupted dump?",
                  .status_ = ZX_ERR_IO_DATA_INTEGRITY,
              }};
              return true;
            }
            auto node = superroot_children.extract(found);
            auto res = children.insert(std::move(node));
            ZX_DEBUG_ASSERT(res.inserted);
            parent_map_.insert_or_assign(info->koid, parent);
            Reroot();
            result = fit::ok(std::ref(res.position->second));
            return true;
          }
        }
      }

      if (auto displaced = DisplaceExisting(info->koid, parent); displaced.is_error()) {
        result = displaced.take_error();
        return true;
      }

      // Reject live children whose KOID still matches an ancestor in
      // parent_map_ (for example a non-displaceable stale dumped ancestor) so
      // parent_map_ stays complete and acyclic.
      if (HasKoidAncestor(info->koid, parent)) {
        result = fit::error{Error{
            .op_ = "live task KOID conflicts with ancestor; corrupted dump?",
            .status_ = ZX_ERR_IO_DATA_INTEGRITY,
        }};
        return true;
      }

      auto [it, unique] = children.try_emplace(info->koid, *this);
      ZX_DEBUG_ASSERT(unique);
      Child& child = it->second;

      // Keep parent_map_ complete for dynamically discovered live children so
      // ancestry checks in FindChild work for their descendants too.
      parent_map_.insert_or_assign(info->koid, parent);

      // Record the time of the first sample from this task.
      child.date_ = time(nullptr);

      // Store the basic info we already collected.
      auto buffer = GetBuffer(sizeof(*info));
      memcpy(buffer, &*info, sizeof(*info));
      ByteView data{buffer, sizeof(*info)};
      child.info_.insert_or_assign(ZX_INFO_HANDLE_BASIC, data);

      child.live_ = std::move(live);
      has_live_tasks_ = true;
      ReifyTask(child, parent);

      result = fit::ok(std::ref(child));
      return true;
    };

    (place(KoidMapMember) || ...);

    return result;
  }

  template <class Parent>
  static fit::result<Error, LiveHandle> GetLiveChild(Parent& parent, zx_koid_t koid,
                                                     zx_rights_t rights) {
    // Use a momentary move to get the object into the right type.  This
    // has the same in effect as using zx::unowned_* types but doesn't
    // require the non-Fuchsia LiveHandle stub to have unowned support.
    LiveTask<Parent> live_parent(std::move(parent.live()));
    auto restore_live =
        fit::defer([&parent, &live_parent]() { parent.live() = std::move(live_parent); });
    LiveHandle live_child;
    zx_status_t status = live_parent.get_child(koid, rights, &live_child);
    if (status != ZX_OK) {
      return fit::error(Error{"zx_object_get_child", status});
    }
    return fit::ok(std::move(live_child));
  }

  fit::result<Error, std::reference_wrapper<Object>> Insert(LiveHandle live) {
    zx_info_handle_basic_t info;
    if (zx_status_t status =
            live.get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr, nullptr);
        status != ZX_OK) {
      return fit::error(Error{"invalid live handle", status});
    }

    switch (info.type) {
      case ZX_OBJ_TYPE_RESOURCE:
        return InsertLiveResource(std::move(live), info);

      case ZX_OBJ_TYPE_JOB:
      case ZX_OBJ_TYPE_PROCESS:
        return InsertLiveTask(std::move(live), info);

      default:
        return kWrongType;
    }
  }

  fit::result<Error, std::reference_wrapper<Resource>> InsertLiveResource(
      LiveHandle live, const zx_info_handle_basic_t& info) {
    zx_info_resource_t resource;
    if (zx_status_t status =
            live.get_info(ZX_INFO_RESOURCE, &resource, sizeof(resource), nullptr, nullptr);
        status != ZX_OK) {
      return fit::error(Error{"invalid resource handle", status});
    }

    if (resource.kind != ZX_RSRC_KIND_SYSTEM || resource.base != ZX_RSRC_SYSTEM_INFO_BASE) {
      return fit::error{Error{
          .op_ = "only info resource supported",
          .status_ = ZX_ERR_NOT_SUPPORTED,
      }};
    }

    if (info_resource_.live()) {
      // There's already a live info resource attached.
      return fit::error{Error{
          "live info resource handle already inserted",
          ZX_ERR_ALREADY_EXISTS,
      }};
    }

    // Clear out any old data from dumps and inject the basic data we have now.
    info_resource_.info_.clear();
    info_resource_.properties_.clear();

    auto inject = [this](zx_object_info_topic_t topic, auto& info) {
      auto buffer = GetBuffer(sizeof(info));
      memcpy(buffer, &info, sizeof(info));
      info_resource_.info_.emplace(topic, ByteView{buffer, sizeof(info)});
    };

    inject(ZX_INFO_HANDLE_BASIC, info);
    inject(ZX_INFO_RESOURCE, resource);

    info_resource_.live_ = std::move(live);

    return fit::ok(std::ref(info_resource_));
  }

  fit::result<Error, std::reference_wrapper<Task>> InsertLiveTask(
      LiveHandle live, const zx_info_handle_basic_t& info) {
    auto place = EnterChild(info.koid);
    auto& [is_new, parent] = place;

    if (!is_new && &parent != &superroot_) {
      if (parent.type() != ZX_OBJ_TYPE_JOB) {
        if (parent.live()) {
          // A live process already owns this KOID as a thread.
          return fit::error{Error{
              .op_ = "live handle matches dangling thread KOID; corrupted dump?",
              .status_ = ZX_ERR_IO_DATA_INTEGRITY,
          }};
        }
        // A stale dump listed this KOID as a thread; displace it and place the
        // fresher live job or process under the superroot.
        return PlaceLiveChild<&Job::children_, &Job::processes_>(superroot_, std::move(live), info);
      }
      if (HasKoidAncestor(info.koid, parent)) {
        return PlaceLiveChild<&Job::children_, &Job::processes_>(superroot_, std::move(live), info);
      }
    }

    Job& job = static_cast<Job&>(parent);
    return PlaceLiveChild<&Job::children_, &Job::processes_>(job, std::move(live), info);
  }

  std::pair<bool, Task&> EnterChild(zx_koid_t koid) {
    // If this is a known KOID, find its expectant parent.
    // Otherwise, it will be adopted by the superroot.
    auto [it, unique] = parent_map_.try_emplace(koid, superroot_);
    auto& [parent_koid, parent] = *it;
    ZX_DEBUG_ASSERT(parent_koid == koid);
    return {unique, parent};
  }

  template <auto KoidMapMember, class Child>
  fit::result<Error> PlaceDump(Child&& child) {
    using ChildType = std::decay_t<Child>;
    zx_koid_t koid = child.koid();

    auto place = EnterChild(koid);
    auto& [new_child, parent_task] = place;

    if (!new_child && &parent_task != &superroot_ && parent_task.type() != ZX_OBJ_TYPE_JOB) {
      return fit::error{Error{
          .op_ = "dumped task KOID matches dangling thread KOID; corrupted dump?",
          .status_ = ZX_ERR_IO_DATA_INTEGRITY,
      }};
    }
    Job& parent_job = static_cast<Job&>(parent_task);

    // Live tasks and live parents supersede stale dumps: ignore a dumped child
    // whose parent is already live, or that collides with an already-live task
    // under superroot_ or a dumped parent, rather than shadowing live state or
    // failing with a duplicate error.  If this is a job archive, also discard
    // any non-live embedded children that ReadArchive already placed under
    // superroot_ before calling PlaceDump on the archive's job.
    auto has_live_entry = [koid](const auto& map) {
      auto it = map.find(koid);
      return it != map.end() && it->second.is_live();
    };
    if (parent_job.live() || has_live_entry(parent_job.*KoidMapMember) ||
        has_live_entry(parent_job.*kOtherMap<ChildType>)) {
      if constexpr (std::is_same_v<ChildType, Job>) {
        DiscardStaleDumpedChildren(child, parent_job);
      }
      return fit::ok();
    }

    // Reject duplicate KOIDs that already exist with a different task type.
    if ((parent_job.*kOtherMap<ChildType>).contains(koid)) {
      return kDuplicate<ChildType>;
    }

    // Place the new Child into the parent's (children or processes) list.
    // This constructs a fresh Child in place because only that constructor is
    // public.  Then we can move the pending data into the placed object via
    // the private move-assignment operator.
    auto [it, unique] = (parent_job.*KoidMapMember).try_emplace(koid, *this);
    Child& placed_child = it->second;
    if (!unique) {
      return kDuplicate<ChildType>;
    }
    placed_child = std::forward<Child>(child);

    // Reify the task so parent_map_ lists all its children.
    ReifyTask(placed_child, parent_job);

    return fit::ok();
  }

  bool IsSuperroot(const Object& object) const { return &object == &superroot_; }

  void AssertIsSuperroot(const Object& object) const { ZX_DEBUG_ASSERT(IsSuperroot(object)); }

  // Unlike generic get_info, the view is always fully aligned for casting.
  fit::result<Error, ByteView> GetSuperrootInfo(zx_object_info_topic_t topic) {
    auto children_koid_list = [this](auto children, SuperrootInfoCache& cache) {
      if (!cache.data) {
        // No value cached.
        cache.count = (superroot_.*children).size();
        zx_koid_t* p = new zx_koid_t[cache.count];
        cache.data.reset(p);
        for (const auto& [koid, child] : superroot_.*children) {
          *p++ = koid;
        }
      }
      return fit::ok(ByteView{
          reinterpret_cast<const std::byte*>(cache.data.get()),
          cache.count * sizeof(zx_koid_t),
      });
    };

    switch (topic) {
      case ZX_INFO_JOB_CHILDREN:
        return children_koid_list(&Job::children_, superroot_info_children_);

      case ZX_INFO_JOB_PROCESSES:
        return children_koid_list(&Job::processes_, superroot_info_processes_);

      default:
        return fit::error(Error{.op_ = "fake root job info", .status_ = ZX_ERR_NOT_SUPPORTED});
    }
  }

  // Allocate a buffer saved for the life of this holder.
  std::byte* GetBuffer(size_t size) {
    std::byte* buffer = new std::byte[size];
    buffers_.emplace_front(buffer);
    return buffer;
  }

  void TakeBuffer(std::unique_ptr<std::byte[]> owned_buffer) {
    buffers_.push_front(std::move(owned_buffer));
  }

  template <typename T>
  T GetSystemData(const char* key) const;

  uint64_t system_get_page_size() const;

#ifdef __Fuchsia__
  fit::result<Error> InsertSystem() {
    std::string_view version = zx_system_get_version_string();
    auto version_string = rapidjson::StringRef(version.data(), version.size());
    system_.SetObject()
        .AddMember("version_string", version_string, system_.GetAllocator())
        .AddMember("dcache_line_size", zx_system_get_dcache_line_size(), system_.GetAllocator())
        .AddMember("num_cpus", zx_system_get_num_cpus(), system_.GetAllocator())
        .AddMember("page_size", zx_system_get_page_size(), system_.GetAllocator())
        .AddMember("physmem", zx_system_get_physmem(), system_.GetAllocator());
    return fit::ok();
  }
#endif

 private:
  using ParentMap = std::map<zx_koid_t, std::reference_wrapper<Task>>;

  template <class Child>
  static constexpr auto kOtherMap = [] {
    if constexpr (std::is_same_v<Child, Job>) {
      return &Job::processes_;
    } else {
      return &Job::children_;
    }
  }();

  template <class Child>
  static constexpr auto kDuplicate =
      fit::error(Error{"duplicate job KOID", ZX_ERR_IO_DATA_INTEGRITY});

  template <>
  constexpr fit::error<Error> kDuplicate<Process> =
      fit::error(Error{"duplicate process KOID", ZX_ERR_IO_DATA_INTEGRITY});

  static constexpr auto kChildNotFound = fit::error{Error{"zx_object_get_child", ZX_ERR_NOT_FOUND}};

  static constexpr auto kWrongType =
      fit::error{Error{"live handle has wrong type", ZX_ERR_WRONG_TYPE}};

  template <class Child>
  static constexpr zx_rights_t kGetChildRights = kChildRights;

  template <>
  constexpr zx_rights_t kGetChildRights<Thread> = kThreadRights;

  template <class ObjectType>
  static constexpr zx_obj_type_t kObjType = ZX_OBJ_TYPE_NONE;

  template <>
  constexpr zx_obj_type_t kObjType<Job> = ZX_OBJ_TYPE_JOB;

  template <>
  constexpr zx_obj_type_t kObjType<Process> = ZX_OBJ_TYPE_PROCESS;

  template <>
  constexpr zx_obj_type_t kObjType<Thread> = ZX_OBJ_TYPE_THREAD;

  // This is the actual reader, implemented below.
  fit::result<Error> Read(DumpFile& file, bool read_memory, FileRange where, time_t date = 0);
  fit::result<Error> ReadElf(DumpFile& file, FileRange where, time_t date, ByteView header,
                             bool read_memory);
  fit::result<Error> ReadArchive(DumpFile& file, FileRange archive, ByteView header,
                                 bool read_memory);

  fit::result<Error> ReadSystemNote(ByteView data);
  const rapidjson::Value* GetSystemJsonData(const char* key) const;

  // Reify a freshly-inserted task.  This populates parent_map_ with all its
  // child KOIDs.  Threads have nothing to do.

  void ReifyTask(Thread& thread, Process& parent) {
    // This handles a new live thread.  For a thread in a dump (from ReadElf),
    // the parent object will be moved so this pointer will become invalid.
    // ReifyTask<Process> below will fix these up.
    thread.process_ = &parent;
  }

  void ReifyTask(Process& process, Job& parent) {
    ReifyChildren<ZX_INFO_PROCESS_THREADS, &Process::threads_>(process);

    // Now that the Process has been moved into its final place, the
    // Thread::process_ back-pointers can be set properly.
    for (auto& [koid, thread] : process.threads_) {
      thread.process_ = &process;
    }

#ifdef __Fuchsia__
    if (process.live()) {
      process.dump_machine_ = elfldltl::ElfMachine::kNative;

      // Fix the proper page size even before any memory is actually read.
      // The dumper relies on this to do layout alignment.  When reading
      // from a previous dump to dump again, it's always set by observed
      // PT_LOAD p_align fields or by a system note--and in a dump where
      // neither system notes nor any PT_LOAD segments are present (i.e. a
      // process with no memory at all, since they are present for all
      // mappings whether or not that memory is in the dump) nobody cares
      // what the value is since there is no memory to contemplate anyway.
      process.dump_page_size_ = zx_system_get_page_size();
    }
#endif

    if (&parent == &superroot_) {
      Reroot();
    }
  }

  // Returns true if `ancestor` is `descendant` or an ancestor of `descendant`
  // according to `parent_map_`.  `parent_map_` is maintained as an acyclic
  // forest rooted at `superroot_`; bound the walk by `parent_map_.size()` as a
  // defense-in-depth guarantee of termination.
  bool IsAncestor(const Task& ancestor, const Task& descendant) const {
    const Task* current = &descendant;
    size_t remaining = parent_map_.size();
    while (current != &ancestor) {
      if (current == &superroot_) {
        return false;
      }
      auto it = parent_map_.find(current->koid());
      if (it == parent_map_.end() || remaining-- == 0) {
        return false;
      }
      current = &it->second.get();
    }
    return true;
  }

  // Returns true if `koid` appears on the ancestor chain of `descendant`
  // (including `descendant` itself) in `parent_map_`.
  bool HasKoidAncestor(zx_koid_t koid, const Task& descendant) const {
    const Task* current = &descendant;
    size_t remaining = parent_map_.size();
    while (current != &superroot_) {
      if (current->koid() == koid) {
        return true;
      }
      auto it = parent_map_.find(current->koid());
      if (it == parent_map_.end()) {
        return false;
      }
      if (remaining-- == 0) {
        return true;
      }
      current = &it->second.get();
    }
    return false;
  }

  void ReifyTask(Job& job, Job& parent) {
    // Reify both lists.  Displacing a stale dumped orphan erases its subtree
    // from parent_map_ and may rescue live descendants back to superroot_, so
    // repeat whenever any orphan is displaced so earlier KOIDs in either list
    // are re-recorded and re-parented.
    bool displaced;
    do {
      displaced = ReifyChildren<ZX_INFO_JOB_CHILDREN, &Job::children_>(job);
      displaced |= ReifyChildren<ZX_INFO_JOB_PROCESSES, &Job::processes_>(job);
    } while (displaced);

    // That might have moved some child tasks out of the superroot if they were
    // inserted before the new job.  The new job might also be the sole child
    // of the superroot so it should become the new root.
    Reroot();
  }

  template <zx_object_info_topic_t Topic, auto KoidMapMember, class Parent>
  bool ReifyChildren(Parent& parent) {
    auto children = parent.template get_info<Topic>();
    if (children.is_error()) {
      return false;
    }

    bool displaced = false;
    auto displace_node = [&](auto& displaced_map, auto node) {
      DetachDisplacedSubtree(node.mapped());
      displaced = true;
      displaced_map.insert(std::move(node));
    };

    for (zx_koid_t koid : *children) {
      if (koid == ZX_KOID_INVALID || HasKoidAncestor(koid, parent)) {
        continue;
      }
      // Put each child's KOID into the parent map so that it can be matched
      // up when PlaceLiveChild or PlaceDump encounters the same task.
      auto [it, unique] = parent_map_.try_emplace(koid, parent);

      // If it was already there, the child has already been seen.  If it's
      // actually already reified in a different parent, that's a bogus
      // situation but harmless enough to ignore.  More likely it was reified
      // as child of the superroot when it was seen as an orphan.  Move it
      // from the superroot's child list to the proper parent's list (or
      // displace a stale non-live orphan when claimed by a live parent).
      if constexpr (Topic == ZX_INFO_PROCESS_THREADS) {
        continue;
      } else {
        if (unique || &it->second.get() != &superroot_) {
          continue;
        }
        using Child = ChildType<Parent, KoidMapMember>;
        auto& parent_children = parent.*KoidMapMember;
        auto& superroot_children = superroot_.*KoidMapMember;
        auto& same_displaced = [&] -> auto& {
          if constexpr (Topic == ZX_INFO_JOB_CHILDREN) {
            return displaced_jobs_;
          } else {
            return displaced_processes_;
          }
        }();
        auto& other_displaced = [&] -> auto& {
          if constexpr (Topic == ZX_INFO_JOB_CHILDREN) {
            return displaced_processes_;
          } else {
            return displaced_jobs_;
          }
        }();

        if (auto found = superroot_children.find(koid); found != superroot_children.end()) {
          auto node = superroot_children.extract(found);
          if (parent.live() && !node.mapped().live()) {
            // Live parent supersedes a stale dumped orphan: splice the dumped
            // node into the displaced multimap so existing references remain
            // valid while keeping parent's child map clean for live
            // enumeration.
            displace_node(same_displaced, std::move(node));
          } else if (auto res = parent_children.insert(std::move(node)); !res.inserted) {
            // Defense in depth: retain any uninserted node in displaced_*_ so
            // previously held references stay valid.
            displace_node(same_displaced, std::move(res.node));
          }
          parent_map_.insert_or_assign(koid, parent);
        } else if (parent.live()) {
          // If a stale dump held this KOID under superroot_ with the other
          // task type (e.g. a dumped process colliding with a live child job),
          // displace it too.
          auto& superroot_other = superroot_.*kOtherMap<Child>;
          if (auto other = superroot_other.find(koid);
              other != superroot_other.end() && !other->second.live()) {
            displace_node(other_displaced, superroot_other.extract(other));
            parent_map_.insert_or_assign(koid, parent);
          }
        }
      }
    }
    return displaced;
  }

  // Displace any non-live orphan children of a discarded dumped job that
  // ReadArchive placed under superroot_ before PlaceDump saw that the job's
  // parent is already live.
  void DiscardStaleDumpedChildren(Job& job, const Job& parent_job) {
    bool changed = false;
    auto discard_from = [this, &changed](zx_koid_t koid, auto& superroot_map, auto& displaced_map) {
      auto found = superroot_map.find(koid);
      if (found == superroot_map.end() || found->second.live()) {
        return;
      }
      auto node = superroot_map.extract(found);
      DetachDisplacedSubtree(node.mapped());
      displaced_map.insert(std::move(node));
      if (auto it = parent_map_.find(koid);
          it != parent_map_.end() && &it->second.get() == &superroot_) {
        parent_map_.erase(it);
      }
      changed = true;
    };
    auto discard_topic = [&]<zx_object_info_topic_t Topic> {
      auto children = job.get_info<Topic>();
      if (children.is_error()) {
        return;
      }
      for (zx_koid_t koid : *children) {
        if (koid == ZX_KOID_INVALID || HasKoidAncestor(koid, parent_job)) {
          continue;
        }
        discard_from(koid, superroot_.children_, displaced_jobs_);
        discard_from(koid, superroot_.processes_, displaced_processes_);
      }
    };
    discard_topic.operator()<ZX_INFO_JOB_CHILDREN>();
    discard_topic.operator()<ZX_INFO_JOB_PROCESSES>();
    if (changed) {
      Reroot();
    }
  }

  // Remove parent_map_ entries whose parent is `node` (or any non-live
  // descendant of `node`) so a displaced subtree becomes unreachable via
  // FindChild/root_job while its Task objects remain valid in memory inside
  // displaced_*_.  Any live descendants previously placed under a displaced
  // dumped job are rescued back to superroot_ so ReifyChildren can re-parent
  // them onto their real live parent without losing or duplicating live tasks.
  void DetachDisplacedSubtree(Thread&) {}

  void DetachDisplacedSubtree(Process& process) {
    std::erase_if(parent_map_,
                  [&process](const auto& entry) { return &entry.second.get() == &process; });
  }

  void DetachDisplacedSubtree(Job& root_job) {
    std::vector<const Task*> detached;
    std::vector<Job*> stack = {&root_job};
    bool rescued = false;
    while (!stack.empty()) {
      Job* job = stack.back();
      stack.pop_back();
      detached.push_back(job);
      for (auto it = job->children_.begin(); it != job->children_.end();) {
        if (it->second.live()) {
          auto next = std::next(it);
          auto node = job->children_.extract(it);
          const zx_koid_t koid = node.key();
          if (auto res = superroot_.children_.insert(std::move(node)); res.inserted) {
            parent_map_.insert_or_assign(koid, superroot_);
            rescued = true;
          } else {
            auto displaced = displaced_jobs_.insert(std::move(res.node));
            stack.push_back(&displaced->second);
          }
          it = next;
        } else {
          stack.push_back(&it->second);
          ++it;
        }
      }
      for (auto it = job->processes_.begin(); it != job->processes_.end();) {
        if (it->second.live()) {
          auto next = std::next(it);
          auto node = job->processes_.extract(it);
          const zx_koid_t koid = node.key();
          if (auto res = superroot_.processes_.insert(std::move(node)); res.inserted) {
            parent_map_.insert_or_assign(koid, superroot_);
            rescued = true;
          } else {
            auto displaced = displaced_processes_.insert(std::move(res.node));
            detached.push_back(&displaced->second);
          }
          it = next;
        } else {
          detached.push_back(&it->second);
          ++it;
        }
      }
    }
    std::ranges::sort(detached);
    std::erase_if(parent_map_, [&detached](const auto& entry) {
      return std::ranges::binary_search(detached, &entry.second.get());
    });
    if (rescued) {
      Reroot();
    }
  }

  template <auto KoidMapMember, class Container, class DisplacedMap>
  fit::result<Error> DisplaceFromMap(Container& container, DisplacedMap& displaced, zx_koid_t koid,
                                     const Task& target_parent) {
    auto& map = container.*KoidMapMember;
    auto found = map.find(koid);
    if (found == map.end()) {
      return fit::ok();
    }
    if (found->second.live()) {
      return fit::error{Error{
          .op_ = "same live task inserted twice",
          .status_ = ZX_ERR_ALREADY_EXISTS,
      }};
    }
    if (IsAncestor(found->second, target_parent)) {
      return fit::ok();
    }
    auto node = map.extract(found);
    DetachDisplacedSubtree(node.mapped());
    displaced.insert(std::move(node));
    if constexpr (std::is_same_v<Container, Job>) {
      if (&container == &superroot_) {
        Reroot();
      }
    }
    return fit::ok();
  }

  fit::result<Error> DisplaceExisting(zx_koid_t koid, Task& target_parent) {
    auto displace_from_task = [&](Task& container) -> fit::result<Error> {
      if (&container != &superroot_ && container.type() == ZX_OBJ_TYPE_PROCESS) {
        return DisplaceFromMap<&Process::threads_>(static_cast<Process&>(container),
                                                   displaced_threads_, koid, target_parent);
      }
      Job& job = static_cast<Job&>(container);
      if (auto res = DisplaceFromMap<&Job::children_>(job, displaced_jobs_, koid, target_parent);
          res.is_error()) {
        return res;
      }
      return DisplaceFromMap<&Job::processes_>(job, displaced_processes_, koid, target_parent);
    };

    if (auto it = parent_map_.find(koid); it != parent_map_.end()) {
      if (auto res = displace_from_task(it->second.get()); res.is_error()) {
        return res;
      }
    }
    if (auto res = displace_from_task(target_parent); res.is_error()) {
      return res;
    }
    if (&target_parent != &superroot_) {
      if (auto res = displace_from_task(superroot_); res.is_error()) {
        return res;
      }
    }
    return fit::ok();
  }

  // Snap the root job pointer to the sole job or back to the superroot.
  // Retire any cached get_info lists so they'll be regenerated on demand
  // while keeping previously returned spans valid for the holder's lifetime.
  void Reroot() {
    if (superroot_.processes_.empty() && superroot_.children_.size() == 1) {
      auto& [koid, job] = *superroot_.children_.begin();
      root_job_ = std::ref(job);
    } else {
      root_job_ = std::ref(superroot_);
    }
    auto retire = [this](SuperrootInfoCache& cache) {
      if (cache.data) {
        retired_superroot_info_.push_front(std::move(cache.data));
        cache.count = 0;
      }
    };
    retire(superroot_info_children_);
    retire(superroot_info_processes_);
  }

  fit::result<Error> ReadKernelNote(zx_object_info_topic_t topic, ByteView data) {
    info_resource_.info_.try_emplace(topic, data);
    return fit::ok();
  }

  std::forward_list<std::unique_ptr<DumpFile>> dumps_;
  std::forward_list<std::unique_ptr<std::byte[]>> buffers_;

  rapidjson::Document system_;

  // The superroot holds all the orphaned jobs and processes that haven't been
  // claimed by a parent job.
  Job superroot_{*this};

  // Non-live tasks displaced by fresher live tasks with the same KOID.  Nodes
  // are spliced directly from parent std::map containers via extract() into
  // the matching std::multimap so existing Task references remain valid in
  // memory for the lifetime of the TaskHolder without extra wrapper
  // allocations; displaced subtrees are detached from parent_map_, so lookups
  // through displaced jobs are not supported.
  std::multimap<zx_koid_t, Job> displaced_jobs_;
  std::multimap<zx_koid_t, Process> displaced_processes_;
  std::multimap<zx_koid_t, Thread> displaced_threads_;

  // This records task KOID ever encountered: either a task that's already in
  // the holder; or a task whose KOID was listed on its (presumed) parent's
  // children, processes, or threads list, but is not yet in the holder.  Each
  // KOID is associated with the parent Job or Process that has this KOID on
  // one of its lists.
  ParentMap parent_map_;

  // Live (parent KOID, child-list topic) pairs whose full child list has
  // already been enumerated by GetChildren.  Tracked separately from
  // map.empty() so adopting a live orphan via ReifyChildren does not suppress
  // enumeration of remaining live siblings.
  std::set<std::pair<zx_koid_t, zx_object_info_topic_t>> enumerated_children_;

  // These are the buffers for the synthetic ZX_INFO_JOB_CHILDREN and
  // ZX_INFO_JOB_PROCESSES results returned by get_info calls on the superroot.
  // Each cache stores its own element count alongside its allocation so a
  // returned span never outruns the buffer; caches are regenerated on demand
  // when new tasks are inserted, with prior arrays retained in
  // retired_superroot_info_ so returned spans stay valid.
  struct SuperrootInfoCache {
    std::unique_ptr<zx_koid_t[]> data;
    size_t count = 0;
  };
  SuperrootInfoCache superroot_info_children_, superroot_info_processes_;
  std::forward_list<std::unique_ptr<zx_koid_t[]>> retired_superroot_info_;

  // The root job is either the superroot or its only child.
  std::reference_wrapper<Job> root_job_{superroot_};

  // The only resource we hold is the info resource.
  Resource info_resource_{*this};

  // Shared cache of pages read from process memory (see live-memory-cache.h).
  LiveMemoryCache live_memory_cache_;

  // Set once any live task has been placed in the holder, so FindChild knows
  // a non-live dumped job may still have live descendants to search.
  bool has_live_tasks_ = false;
};

// JobTree is an incomplete type outside this translation unit.  Some methods
// on TaskHolder et al need to access tree_, so they are defined here.

TaskHolder::TaskHolder() { tree_ = std::make_unique<JobTree>(); }

TaskHolder::~TaskHolder() = default;

Job& TaskHolder::root_job() const { return tree_->root_job(); }

Resource& TaskHolder::info_resource() const { return tree_->info_resource(); }

size_t TaskHolder::memory_cache_limit() const { return tree_->memory_cache_limit(); }

void TaskHolder::set_memory_cache_limit(size_t limit) { tree_->set_memory_cache_limit(limit); }

Resource& Object::info_resource() { return tree().info_resource(); }

fit::result<Error> TaskHolder::Insert(fbl::unique_fd fd, bool read_memory) {
  return tree_->Insert(std::move(fd), read_memory);
}

fit::result<Error, std::reference_wrapper<Object>> TaskHolder::Insert(LiveHandle obj) {
  return tree_->Insert(std::move(obj));
}

Object::~Object() = default;

Task::~Task() = default;

Job::~Job() = default;

Process::~Process() = default;

Thread::~Thread() = default;

Resource::~Resource() = default;

fit::result<Error, std::reference_wrapper<zxdump::Job::JobMap>> Job::children() {
  return tree().GetChildren<ZX_INFO_JOB_CHILDREN, &Job::children_>(*this);
}

fit::result<Error, std::reference_wrapper<zxdump::Job::ProcessMap>> Job::processes() {
  return tree().GetChildren<ZX_INFO_JOB_PROCESSES, &Job::processes_>(*this);
}

fit::result<Error, std::reference_wrapper<zxdump::Process::ThreadMap>> Process::threads() {
  return tree().GetChildren<ZX_INFO_PROCESS_THREADS, &Process::threads_>(*this);
}

std::byte* Object::GetBuffer(size_t size) { return tree().GetBuffer(size); }

void Object::TakeBuffer(std::unique_ptr<std::byte[]> buffer) {
  tree().TakeBuffer(std::move(buffer));
}

fit::result<Error, ByteView> Object::GetSuperrootInfo(zx_object_info_topic_t topic) {
  if (this == &(tree().info_resource())) {
    return fit::error{
        Error{"no kernel information recorded", ZX_ERR_NOT_SUPPORTED},
    };
  }
  tree_.get().AssertIsSuperroot(*this);
  return tree_.get().GetSuperrootInfo(topic);
}

fit::result<Error, ByteView> Object::get_info_aligned(  //
    zx_object_info_topic_t topic, size_t record_size, size_t align, bool refresh_live) {
  ByteView bytes;
  if (auto result = get_info(topic, refresh_live, record_size); result.is_error()) {
    return result.take_error();
  } else {
    bytes = result.value();
  }

  if (bytes.empty()) {
    return fit::ok(ByteView{});
  }

  void* ptr = const_cast<void*>(static_cast<const void*>(bytes.data()));
  size_t space = bytes.size();
  if (std::align(align, space, ptr, space)) {
    // It's already aligned.
    return fit::ok(bytes);
  }

  // Allocate a buffer with alignment slop and make the holder hold onto it.
  space = bytes.size() + align - 1;
  ptr = tree_.get().GetBuffer(space);

  // Copy the data into the buffer with the right alignment.
  void* aligned_ptr = std::align(align, bytes.size(), ptr, space);
  memcpy(aligned_ptr, bytes.data(), bytes.size());

  // Return the aligned data in the buffer now held in the holder and replace
  // the cached data with the aligned copy for the next lookup to find.
  ByteView copy{static_cast<std::byte*>(aligned_ptr), bytes.size()};
  info_[topic] = copy;
  return fit::ok(copy);
}

fit::result<Error> TaskHolder::JobTree::Read(DumpFile& real_file, bool read_memory, FileRange where,
                                             time_t date) {
  // If the file is compressed, this will iterate with the decompressed file.
  for (DumpFile* file = &real_file; where.size > 0;
       // Read the whole uncompressed file as a stream.  Its size is unknown.
       where = FileRange::Unbounded()) {
    const size_t probe_size = std::min<uint64_t>(where.size, kHeaderProbeSize);
    ByteView header;
    if (auto result = file->ReadProbe(where / probe_size); result.is_error()) {
      return result.take_error();
    } else {
      header = result.value();
    }
    if (header.size() < sizeof(uint32_t)) {
      break;
    }

    if (uint32_t word; memcpy(&word, header.data(), sizeof(word)), word == Elf::Ehdr::kMagic) {
      return ReadElf(*file, where, date, header, read_memory);
    }

    std::string_view header_string{
        reinterpret_cast<const char*>(header.data()),
        header.size(),
    };
    if (header_string.starts_with(kArchiveMagic)) {
      return ReadArchive(*file, where, header, read_memory);
    }

    // If it's not a compressed file, we don't grok it.
    if (!DumpFile::IsCompressed(header)) {
      break;
    }

    // Start streaming decompression to deliver the uncompressed dump file.
    // Then iterate to read that (streaming) file.
    auto result = file->Decompress(where, header);
    if (result.is_error()) {
      return result.take_error();
    }
    file = result.value().get();
    dumps_.push_front(std::move(result).value());
  }
  return fit::error(Error{.op_ = "not an ELF or archive file", .status_ = ZX_ERR_NOT_FILE});
}

fit::result<Error> TaskHolder::JobTree::ReadElf(DumpFile& file, FileRange where, time_t date,
                                                ByteView header, bool read_memory) {
  Elf::Ehdr ehdr;
  if (header.size() < sizeof(ehdr)) {
    return TruncatedDump();
  }
  memcpy(&ehdr, header.data(), sizeof(ehdr));
  if (!ehdr.Valid() || ehdr.phentsize() != sizeof(Elf::Phdr) ||
      ehdr.type != elfldltl::ElfType::kCore) {
    return fit::error(
        Error{.op_ = "ELF file is not a Zircon core dump", .status_ = ZX_ERR_IO_DATA_INTEGRITY});
  }

  // Get the count of program headers.  Large counts use a special encoding
  // marked by PN_XNUM.  The 0th section header's sh_info is the real count.
  size_t phnum = ehdr.phnum;
  if (phnum == Elf::Ehdr::kPnXnum) {
    Elf::Shdr shdr;
    if (ehdr.shoff < sizeof(ehdr) || ehdr.shnum() == 0 || ehdr.shentsize() != sizeof(shdr)) {
      return fit::error(Error{
          .op_ = "invalid ELF section headers for PN_XNUM",
          .status_ = ZX_ERR_IO_DATA_INTEGRITY,
      });
    }
    if (ehdr.shoff > where.size || where.size - ehdr.shoff < sizeof(shdr)) {
      return TruncatedDump();
    }
    auto result = file.ReadEphemeral(where / FileRange{ehdr.shoff, sizeof(shdr)});
    if (result.is_error()) {
      return result.take_error();
    }
    if (result.value().size() < sizeof(shdr)) {
      return TruncatedDump();
    }
    memcpy(&shdr, result.value().data(), sizeof(shdr));
    phnum = shdr.info;
  }

  // Read the program headers.  A core dump must have at least a note segment.
  if (phnum == 0) {
    return CorruptedDump();
  }
  ByteView phdrs_bytes;
  if (ehdr.phoff > where.size || (where.size - ehdr.phoff) / sizeof(Elf::Phdr) < phnum) {
    return TruncatedDump();
  } else {
    const size_t phdrs_size_bytes = phnum * sizeof(Elf::Phdr);
    auto result = file.ReadEphemeral(where / FileRange{ehdr.phoff, phdrs_size_bytes});
    if (result.is_error()) {
      return result.take_error();
    } else {
      phdrs_bytes = result.value();
    }
    if (phdrs_bytes.size() < phdrs_size_bytes) {
      // If it doesn't have all the phdrs, it won't have anything after them.
      return TruncatedDump();
    }
  }

  // Parse the program headers.  Note they occupy the ephemeral buffer
  // throughout the parsing loop, so it cannot use ReadEphemeral at all.

  // Process-wide notes will accumulate in the Process.
  Process process(*this);
  bool has_date_note = false;
  if (read_memory) {
    // The back-pointer is needed by Process::ReadMemoryImpl.
    process.dump_ = &file;
  }

  // Per-thread notes will accumulate in the thread until a new thread's first
  // note is seen.
  std::optional<Thread> thread;

  auto reify_thread = [this, &process, &thread]() {
    if (thread) {
      zx_koid_t koid = thread->koid();
      // Construct a new empty thread since only that constructor is public.
      // Then we can use the private move-assignment operator on it.
      auto it = process.threads_.emplace_hint(process.threads_.end(), koid, *this);
      auto& [thread_koid, placed_thread] = *it;
      ZX_DEBUG_ASSERT(thread_koid == koid);
      // Ignore duplicates here since they do no real harm.
      if (placed_thread.empty()) {
        placed_thread = *std::move(thread);
      }
    }
  };

  // Parse a note segment.  A note segment starting past EOF is an error,
  // while truncated note contents within the file do not cause an error.
  auto parse_notes = [&](FileRange notes) -> fit::result<Error> {
    if (notes.offset > where.size) {
      return TruncatedDump();
    }
    // Cap the segment size to what's available in the file.
    notes.size = std::min(notes.size, where.size - notes.offset);

    // Read the whole segment and keep it forever.
    Elf::NoteSegment segment;
    if (auto result = file.ReadPermanent(where / notes); result.is_error()) {
      return result.take_error();
    } else {
      segment = result.value();
    }

    // Iterate through the notes.
    for (auto [name, desc, type] : segment) {
      // All valid note names end with a NUL terminator.
      if (name.empty() || name.back() != '\0') {
        // Ignore bogus notes.  Could make them an error?
        continue;
      }
      name.remove_suffix(1);

      // Check for a system note.
      if (name == kSystemNoteName) {
        auto result = ReadSystemNote(desc);
        if (result.is_error()) {
          return result.take_error();
        }
        continue;
      }

      // Check for a kernel note.
      if (name == std::string_view{kKernelInfoNoteName}) {
        auto result = ReadKernelNote(type, desc);
        if (result.is_error()) {
          return result.take_error();
        }
        continue;
      }

      // Check for a dump date note.
      if (name == kDateNoteName) {
        if (desc.size() < sizeof(process.date_)) {
          return CorruptedDump();
        }
        memcpy(&process.date_, desc.data(), sizeof(process.date_));
        has_date_note = true;
        continue;
      }

      // Check for dump remarks.
      if (name.starts_with(kRemarkNotePrefix)) {
        process.remarks_.emplace_back(name.substr(kRemarkNotePrefix.size()), desc);
        continue;
      }

      // Check for a process info note.
      if (name == kProcessInfoNoteName) {
        if (type == ZX_INFO_HANDLE_BASIC) {
          zx_info_handle_basic_t info;
          if (desc.size() < sizeof(info)) {
            return CorruptedDump();
          }
          memcpy(&info, desc.data(), sizeof(info));

          // Validate the type because it's used for static_cast validation.
          if (info.type != ZX_OBJ_TYPE_PROCESS) {
            return CorruptedDump();
          }
        }
        auto result = AddNote(process.info_, type, desc);
        if (result.is_error()) {
          return result.take_error();
        }
        continue;
      }

      // Not a process info note.  Check for a process property note.
      if (name == kProcessPropertyNoteName) {
        auto result = AddNote(process.properties_, type, desc);
        if (result.is_error()) {
          return result.take_error();
        }
        continue;
      }

      // Not any kind of process note.  Check for a thread info note.
      if (name == kThreadInfoNoteName) {
        if (type == ZX_INFO_HANDLE_BASIC) {
          // This marks the first note of a new thread.  Reify the last one.
          reify_thread();

          zx_info_handle_basic_t info;
          if (desc.size() < sizeof(info)) {
            return CorruptedDump();
          }
          memcpy(&info, desc.data(), sizeof(info));

          // Validate the type because it's used for static_cast validation.
          if (info.type != ZX_OBJ_TYPE_THREAD) {
            return CorruptedDump();
          }

          // Start recording a new thread.  This is the only place that
          // constructs new Thread objects, so every extant Thread has the
          // basic info.  But we don't validate that the KOID is not zero or a
          // duplicate.  Such bogons don't really do harm.  They will be
          // visible in the threads() list or to get_child calls using their
          // bogus KOIDs, even if they are never in the ZX_INFO_PROCESS_THREADS
          // list.  That behavior is inconsistent with a real live process but
          // it's consistent with the way the dump was actually written.
          thread.emplace(*this);
        } else if (!thread) {
          return fit::error(Error{
              "first thread info note is not ZX_INFO_HANDLE_BASIC",
              ZX_ERR_IO_DATA_INTEGRITY,
          });
        }

        auto result = AddNote(thread->info_, type, desc);
        if (result.is_error()) {
          return result.take_error();
        }
        continue;
      }

      // Not a thread info note.  Check for a thread property note.
      if (name == kThreadPropertyNoteName) {
        if (!thread) {
          return fit::error(Error{
              "thread property note before thread ZX_INFO_HANDLE_BASIC note",
              ZX_ERR_IO_DATA_INTEGRITY,
          });
        }

        auto result = AddNote(thread->properties_, type, desc);
        if (result.is_error()) {
          return result.take_error();
        }
        continue;
      }

      // Not a thread property note.  Check for a thread state note.
      if (name == kThreadStateNoteName) {
        if (!thread) {
          return fit::error(Error{
              "thread state note before thread ZX_INFO_HANDLE_BASIC note",
              ZX_ERR_IO_DATA_INTEGRITY,
          });
        }

        auto result = AddNote(thread->state_, type, desc);
        if (result.is_error()) {
          return result.take_error();
        }
        continue;
      }

      // Ignore unrecognized notes.  Could make them an error?
    }

    return fit::ok();
  };

  // Validate a memory segment and add it to the memory map.
  auto add_segment = [where, &process](uint64_t vaddr,
                                       Process::Segment segment)  //
      -> fit::result<Error> {
    if (vaddr % process.dump_page_size() != 0) {
      return fit::error(Error{
          "ELF core file PT_LOAD segment p_vaddr not page-aligned",
          ZX_ERR_IO_DATA_INTEGRITY,
      });
    }
    if (segment.offset % process.dump_page_size() != 0) {
      return fit::error(Error{
          "ELF core file PT_LOAD segment p_offset not page-aligned",
          ZX_ERR_IO_DATA_INTEGRITY,
      });
    }
    ZX_DEBUG_ASSERT(segment.memsz > 0);
    if (segment.filesz > segment.memsz) {
      return fit::error(Error{
          .op_ = "ELF core file PT_LOAD p_filesz exceeds p_memsz",
          .status_ = ZX_ERR_IO_DATA_INTEGRITY,
      });
    }
    if (segment.memsz > std::numeric_limits<uint64_t>::max() - vaddr) {
      return fit::error(Error{
          .op_ = "ELF core file PT_LOAD segment overflows address space",
          .status_ = ZX_ERR_IO_DATA_INTEGRITY,
      });
    }
    if (!process.memory_.empty()) {
      const auto& [last_vaddr, last_segment] = *process.memory_.crbegin();
      ZX_DEBUG_ASSERT(last_segment.memsz > 0);
      if (vaddr <= last_vaddr) {
        return fit::error(Error{
            .op_ = "ELF core file PT_LOAD segments not in ascending address order",
            .status_ = ZX_ERR_IO_DATA_INTEGRITY,
        });
      }
      if (vaddr - last_vaddr < last_segment.memsz) {
        return fit::error(Error{
            .op_ = "ELF core file PT_LOAD segments overlap",
            .status_ = ZX_ERR_IO_DATA_INTEGRITY,
        });
      }
    }

    // Adjust the offset to place it within the archive, if any.
    if (where.size < segment.offset) {
      return fit::error(Error{
          "ELF core file PT_LOAD p_offset past end of file",
          ZX_ERR_IO_DATA_INTEGRITY,
      });
    }
    if (where.size - segment.offset < segment.filesz) {
      return fit::error(Error{
          "ELF core file PT_LOAD p_filesz past end of file",
          ZX_ERR_IO_DATA_INTEGRITY,
      });
    }
    segment.offset += where.offset;

    process.memory_.emplace_hint(process.memory_.end(), vaddr, segment);
    return fit::ok();
  };

  while (!phdrs_bytes.empty()) {
    Elf::Phdr phdr;
    if (phdrs_bytes.size() < sizeof(phdr)) {
      return TruncatedDump();
    }
    memcpy(&phdr, phdrs_bytes.data(), sizeof(phdr));
    phdrs_bytes = phdrs_bytes.subspan(sizeof(phdr));
    if (phdr.type == elfldltl::ElfPhdrType::kNote && phdr.memsz() == 0 && phdr.filesz > 0) {
      // A non-allocated note segment should hold core notes.
      auto result = parse_notes({phdr.offset, phdr.filesz});
      if (result.is_error()) {
        return result.take_error();
      }
    } else if (phdr.type == elfldltl::ElfPhdrType::kLoad && phdr.memsz > 0) {
      const uint64_t align = phdr.align;
      if (align > 0 && !std::has_single_bit(align)) {
        return fit::error(Error{
            .op_ = "ELF core file PT_LOAD p_align not a power of two",
            .status_ = ZX_ERR_IO_DATA_INTEGRITY,
        });
      }
      process.dump_page_size_ = std::max<uint64_t>(process.dump_page_size_, align);
      if (read_memory) {
        const Process::Segment segment{phdr.offset, phdr.filesz, phdr.memsz};
        auto result = add_segment(phdr.vaddr, segment);
        if (result.is_error()) {
          return result.take_error();
        }
      }
    }
  }

  if (process.koid() == 0) {  // There was no ZX_INFO_HANDLE_BASIC note.
    return CorruptedDump();
  }

  if (!has_date_note) {
    process.date_ = date;
  }

  // In case there was system info in this or another process or job dump but
  // no PT_LOADs, use that to set the page size.
  if (process.dump_page_size_ == 1) {
    if (uint64_t page_size = system_get_page_size()) {
      if (!std::has_single_bit(page_size)) {
        return fit::error(Error{
            "system page size not a power of two",
            ZX_ERR_IO_DATA_INTEGRITY,
        });
      }
      process.dump_page_size_ = std::max(process.dump_page_size_, page_size);
    }
  }

  if (process.dump_machine_ == elfldltl::ElfMachine::kNone) {
    process.dump_machine_ = ehdr.machine;
  }

  // Looks like a valid dump.  Finish out the last pending thread.
  reify_thread();
  return PlaceDump<&Job::processes_>(std::move(process));
}

fit::result<Error> TaskHolder::JobTree::ReadArchive(DumpFile& file, FileRange archive,
                                                    ByteView header, bool read_memory) {
  // The first member's header comes immediately after kArchiveMagic.
  const bool unbounded = archive.size == FileRange::Unbounded().size;
  archive %= kArchiveMagic.size();
  header = header.subspan(kArchiveMagic.size());

  if (archive.empty()) {
    return fit::ok();
  }
  if (header.empty()) {
    if (unbounded) {
      return fit::ok();
    }
    return TruncatedDump();
  }

  // This holds the current member's details.
  MemberHeader member{};
  FileRange contents{};

  // This parses the header into member and contents, and consumes them from
  // archive.
  auto parse = [&archive, &member, &contents](ByteView header)  //
      -> fit::result<Error, bool> {
    if (auto result = ParseArchiveHeader(header); result.is_error()) {
      return result.take_error();
    } else {
      member = result.value();
    }
    archive %= sizeof(ar_hdr);
    if (member.size > archive.size) {
      return TruncatedDump();
    }
    contents = archive / member.size;
    const size_t pad = member.size % 2;
    if (pad > archive.size - member.size) {
      return TruncatedDump();
    }
    archive %= member.size + pad;
    return fit::ok(true);
  };

  // This reads and parses the next header, consuming the member from archive.
  auto next = [&](bool probe = false) -> fit::result<Error, bool> {
    const size_t read_size = std::min<uint64_t>(archive.size, sizeof(ar_hdr));
    ByteView header;
    if (auto result = file.ReadProbe(archive / read_size); result.is_error()) {
      return result.take_error();
    } else {
      header = result.value();
    }
    if (probe && unbounded && header.empty()) {
      return fit::ok(false);
    }
    if (header.size() < sizeof(ar_hdr)) {
      return TruncatedDump();
    }
    return parse(header);
  };

  // Parse the first member header.
  if (auto result = parse(header); result.is_error()) {
    return result.take_error();
  }

  if (member.name == ar_hdr::kSymbolTableName) {
    // An archive symbol table was created by `ar`.  `gcore` won't add one.
    // Ignore it and read the next member.
    if (archive.empty()) {
      return fit::ok();
    }
    if (auto result = next(); result.is_error()) {
      return result.take_error();
    }
  }

  std::string_view name_table;
  if (member.name == ar_hdr::kNameTableName) {
    // The special first member (or second member, if there was a symbol table)
    // is the long name table.
    if (auto result = file.ReadPermanent(contents); result.is_error()) {
      return result.take_error();
    } else {
      name_table = {
          reinterpret_cast<const char*>(result.value().data()),
          result.value().size(),
      };
    }
    if (archive.empty()) {
      return fit::ok();
    }
    if (auto result = next(); result.is_error()) {
      return result.take_error();
    }
  }

  // Any note members will collect in this Job.
  Job job{*this};

  // Process one normal member.  It might be a note or an embedded dump file.
  auto handle_member = [&]() -> fit::result<Error> {
    // Check for an info note.
    if (auto info = JobNoteName<zx_object_info_topic_t>(kJobInfoName, member.name);
        info.is_error()) {
      return info.take_error();
    } else if (info.value()) {
      const zx_object_info_topic_t topic = *info.value();
      ByteView bytes;
      if (auto result = file.ReadPermanent(contents); result.is_error()) {
        return result.take_error();
      } else {
        bytes = result.value();
      }
      if (topic == ZX_INFO_HANDLE_BASIC) {
        zx_info_handle_basic_t basic_info;
        if (bytes.size() < sizeof(basic_info)) {
          return CorruptedDump();
        }
        memcpy(&basic_info, bytes.data(), sizeof(basic_info));

        // Validate the type because it's used for static_cast validation.
        if (basic_info.type != ZX_OBJ_TYPE_JOB) {
          return CorruptedDump();
        }
      }
      if (job.date_ == 0) {
        job.date_ = member.date;
      }
      return AddNote(job.info_, topic, bytes);
    }

    // Not an info note.  Check for a property note.
    if (auto property = JobNoteName<uint32_t>(kJobPropertyName, member.name); property.is_error()) {
      return property.take_error();
    } else if (property.value()) {
      auto result = file.ReadPermanent(contents);
      if (result.is_error()) {
        return result.take_error();
      }
      return AddNote(job.properties_, *property.value(), result.value());
    }

    // Check for a system note.
    if (member.name == kSystemNoteName) {
      auto result = file.ReadEphemeral(contents);
      if (result.is_error()) {
        return result.take_error();
      }
      return ReadSystemNote(result.value());
    }

    // Check for a kernel note.
    if (auto kernel = JobNoteName<uint32_t>(kKernelInfoNoteName, member.name); kernel.is_error()) {
      return kernel.take_error();
    } else if (kernel.value()) {
      auto result = file.ReadPermanent(contents);
      if (result.is_error()) {
        return result.take_error();
      }
      return ReadKernelNote(*kernel.value(), result.value());
    }

    // Check for dump remarks.
    if (member.name.starts_with(kRemarkNotePrefix)) {
      auto result = file.ReadPermanent(contents);
      if (result.is_error()) {
        return result.take_error();
      }
      job.remarks_.emplace_back(member.name.substr(kRemarkNotePrefix.size()), result.value());
      return fit::ok();
    }

    // This member file is not a job note.  It's an embedded dump file.
    return Read(file, read_memory, contents, member.date);
  };

  // Iterate through the normal members.
  while (true) {
    // Specially-encoded member names are actually indices into the name table.
    if (!HandleLongName(name_table, member)) {
      return CorruptedDump();
    }

    if (auto result = handle_member(); result.is_error()) {
      return result.take_error();
    }

    if (archive.empty()) {
      break;
    }

    auto result = next(true);
    if (result.is_error()) {
      return result.take_error();
    }
    if (!result.value()) {
      break;
    }
  }

  // End of the archive.  Reify the job.
  if (job.koid() != ZX_KOID_INVALID) {
    // Looks like a valid job.
    return PlaceDump<&Job::children_>(std::move(job));
  }

  if (job.info_.empty() && job.properties_.empty()) {
    // This was just a plain archive, not actually a job archive at all.
    // If there were any dump remarks, attach them to the superroot.
    std::move(job.remarks_.begin(), job.remarks_.end(),
              std::back_inserter(root_job_.get().remarks_));
    return fit::ok();
  }

  // This job archive had some notes but no ZX_INFO_HANDLE_BASIC note.
  return CorruptedDump();
}

fit::result<Error> TaskHolder::JobTree::ReadSystemNote(ByteView data) {
  // If it's already been collected, then ignore new data.
  if (system_.IsObject()) {
    return fit::ok();
  }

  std::string_view sv{reinterpret_cast<const char*>(data.data()), data.size()};
  StringViewStream stream{sv};
  system_.ParseStream(stream);

  return fit::ok();
}

const rapidjson::Value* TaskHolder::JobTree::GetSystemJsonData(const char* key) const {
  if (system_.IsObject()) {
    auto it = system_.FindMember(key);
    if (it != system_.MemberEnd()) {
      return &it->value;
    }
  }
  return nullptr;
}

template <>
std::string_view TaskHolder::JobTree::GetSystemData<std::string_view>(const char* key) const {
  const rapidjson::Value* value = GetSystemJsonData(key);
  if (!value || !value->IsString()) {
    return {};
  }
  return {value->GetString(), value->GetStringLength()};
}

template <>
uint32_t TaskHolder::JobTree::GetSystemData<uint32_t>(const char* key) const {
  const rapidjson::Value* value = GetSystemJsonData(key);
  if (!value) {
    return 0;
  }
  if (value->IsUint()) {
    return value->GetUint();
  }
  if (value->IsNumber()) {
    const double d = value->GetDouble();
    if (d >= 0.0 && d <= static_cast<double>(std::numeric_limits<uint32_t>::max())) {
      return static_cast<uint32_t>(d);
    }
  }
  return 0;
}

template <>
uint64_t TaskHolder::JobTree::GetSystemData<uint64_t>(const char* key) const {
  const rapidjson::Value* value = GetSystemJsonData(key);
  if (!value) {
    return 0;
  }
  if (value->IsUint64()) {
    return value->GetUint64();
  }
  if (value->IsNumber()) {
    const double d = value->GetDouble();
    if (d >= 0.0 && d < 0x1p64) {
      return static_cast<uint64_t>(d);
    }
  }
  return 0;
}

std::string_view TaskHolder::system_get_version_string() const {
  return tree_->GetSystemData<std::string_view>("version_string");
}

uint32_t TaskHolder::system_get_dcache_line_size() const {
  return tree_->GetSystemData<uint32_t>("dcache_line_size");
}

uint32_t TaskHolder::system_get_num_cpus() const {
  return tree_->GetSystemData<uint32_t>("num_cpus");
}

uint64_t TaskHolder::JobTree::system_get_page_size() const {
  return GetSystemData<uint64_t>("page_size");
}

uint64_t TaskHolder::system_get_page_size() const { return tree_->system_get_page_size(); }

uint64_t TaskHolder::system_get_physmem() const {
  return tree_->GetSystemData<uint64_t>("physmem");
}

#ifdef __Fuchsia__
fit::result<Error> TaskHolder::InsertSystem() { return tree_->InsertSystem(); }
#endif

fit::result<Error, Buffer<>> Process::ReadLiveMemory(uint64_t vaddr, size_t size,
                                                     ReadMemorySize size_mode) {
  if (!live_memory_) {
    live_memory_ = std::make_unique<LiveMemory>(tree().live_memory_cache());
  }
  return live_memory_->ReadLiveMemory(vaddr, size, size_mode, live(), tree().live_memory_cache());
}

fit::result<Error, std::reference_wrapper<Object>> Object::get_child(zx_koid_t koid) {
  if (tree().IsSuperroot(*this)) {
    return static_cast<Job*>(this)->get_child(koid);
  }
  switch (type()) {
    case ZX_OBJ_TYPE_JOB:
      return static_cast<Job*>(this)->get_child(koid);
    case ZX_OBJ_TYPE_PROCESS:
      return static_cast<Process*>(this)->get_child(koid);
    default:
      return fit::error{Error{.op_ = "zx_object_get_child", .status_ = ZX_ERR_NOT_FOUND}};
  }
}

fit::result<Error, std::reference_wrapper<Object>> Object::find(zx_koid_t match) {
  if (koid() == match) {
    return fit::ok(std::ref(*this));
  }
  if (tree().IsSuperroot(*this)) {
    return static_cast<Job*>(this)->find(match);
  }
  switch (type()) {
    case ZX_OBJ_TYPE_JOB:
      return static_cast<Job*>(this)->find(match);
    case ZX_OBJ_TYPE_PROCESS:
      return static_cast<Process*>(this)->find(match);
    default:
      return fit::error{Error{.op_ = "task KOID not found", .status_ = ZX_ERR_NOT_FOUND}};
  }
}

fit::result<Error, std::reference_wrapper<Task>> Job::get_child(zx_koid_t koid) {
  return tree().GetChild<&Job::children_, &Job::processes_>(*this, koid);
}

fit::result<Error, std::reference_wrapper<Thread>> Process::get_child(zx_koid_t koid) {
  return tree().GetChild<&Process::threads_>(*this, koid);
}

fit::result<Error, std::reference_wrapper<Task>> Job::find(zx_koid_t match) {
  if (koid() == match) {
    return fit::ok(std::ref(*this));
  }

  return tree().FindChild(*this, match);
}

}  // namespace zxdump
